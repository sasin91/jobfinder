//! Read TideMail's local Inbox through its versioned CLI.

use std::io::ErrorKind;
use std::path::Path;
use std::process::Stdio;

use serde::{Deserialize, de::DeserializeOwned};
use sha2::{Digest, Sha256};
use sqlx::SqlitePool;
use tokio::io::AsyncReadExt;
use tokio::process::{Child, Command};

use super::{MAX_PER_SCAN, Report, confirmation, database_error};
use crate::task_manager::running_work;

const PAGE_SIZE: &str = "50";
const MAX_OUTPUT: u64 = 8 * 1024 * 1024;

#[derive(Deserialize)]
struct Envelope<T> {
    schema_version: u32,
    ok: bool,
    data: Option<T>,
    error: Option<CliError>,
}

#[derive(Deserialize)]
struct CliError {
    code: String,
}

#[derive(Deserialize)]
struct Page {
    items: Vec<Metadata>,
    next_offset: Option<usize>,
}

#[derive(Deserialize)]
struct Metadata {
    cache_id: i64,
    mailbox: String,
    message_id: String,
    date: String,
}

#[derive(Deserialize)]
struct Message {
    #[serde(flatten)]
    metadata: Metadata,
    subject: String,
    text: String,
    body_html: String,
}

impl Message {
    fn confirmation(&self) -> Option<confirmation::Confirmation> {
        let applied_at = chrono::DateTime::parse_from_rfc3339(&self.metadata.date)
            .ok()?
            .timestamp();
        let receipt = confirmation::message_key(Some(&self.metadata.message_id)).unwrap_or_else(|| {
            let mut hash = Sha256::new();
            hash.update(applied_at.to_be_bytes());
            hash.update(self.subject.as_bytes());
            hash.update(b"\0");
            hash.update(self.text.as_bytes());
            format!("tidemail:{:x}", hash.finalize())
        });
        confirmation::decoded(&self.subject, &self.text, Some(&self.body_html), receipt, applied_at)
    }
}

pub(super) async fn check() -> Result<(), String> {
    search(0).await.map(|_| ())
}

pub(super) async fn scan(db: &SqlitePool, report: &mut Report) -> Result<(), String> {
    let mut offset = 0;
    loop {
        running_work::until_resumed().await;
        let page = search(offset).await?;
        for item in page.items {
            if item.cache_id <= 0 || !item.mailbox.eq_ignore_ascii_case("INBOX") {
                continue;
            }
            if let Some(key) = confirmation::message_key(Some(&item.message_id))
                && sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM application_inbox_receipts WHERE receipt = ?)")
                    .bind(key)
                    .fetch_one(db)
                    .await
                    .map_err(database_error)?
            {
                continue;
            }
            if report.imported >= MAX_PER_SCAN {
                report.more = true;
                return Ok(());
            }
            running_work::until_resumed().await;
            let Some(message) = query::<Message>(&["read", &format!("cache:{}", item.cache_id)]).await? else {
                // TideMail may move or remove messages as it syncs.
                continue;
            };
            if message.metadata.cache_id != item.cache_id
                || !message.metadata.mailbox.eq_ignore_ascii_case("INBOX")
                || message.metadata.message_id != item.message_id
                || message.metadata.date != item.date
            {
                continue;
            }
            if let Some(receipt) = message.confirmation() {
                let mut tx = crate::db::write_transaction(db).await.map_err(database_error)?;
                let still_connected: bool =
                    sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM application_inbox WHERE source = 'tidemail')")
                        .fetch_one(&mut *tx)
                        .await
                        .map_err(database_error)?;
                if !still_connected {
                    return Ok(());
                }
                let imported = super::store(&mut tx, &receipt).await.map_err(database_error)?;
                tx.commit().await.map_err(database_error)?;
                if let Some(missing_title) = imported {
                    report.imported += 1;
                    report.missing_title += usize::from(missing_title);
                }
            }
        }
        let Some(next) = page.next_offset.filter(|next| *next > offset) else {
            return Ok(());
        };
        offset = next;
    }
}

async fn search(offset: usize) -> Result<Page, String> {
    query(&[
        "search",
        "\"din ansøgning\" \"sendt til\"",
        "--exact",
        "--mailbox",
        "INBOX",
        "--sort",
        "date",
        "--limit",
        PAGE_SIZE,
        "--offset",
        &offset.to_string(),
    ])
    .await?
    .ok_or_else(|| "TideMail could not search its Inbox cache.".to_string())
}

async fn query<T: DeserializeOwned>(args: &[&str]) -> Result<Option<T>, String> {
    let mut process = match spawn(Path::new("tidemail"), args) {
        Ok(child) => child,
        Err(error) if error.kind() == ErrorKind::NotFound => {
            let home = dirs::home_dir().ok_or("TideMail is unavailable on this computer.")?;
            spawn(&home.join(".local/bin/tidemail"), args)
                .map_err(|_| "TideMail is unavailable. Install it or add it to JobFinder's PATH.")?
        }
        Err(_) => return Err("JobFinder couldn't start TideMail.".into()),
    };
    let mut json = Vec::new();
    process
        .stdout
        .take()
        .expect("piped TideMail output")
        .take(MAX_OUTPUT + 1)
        .read_to_end(&mut json)
        .await
        .map_err(|_| "Couldn't read the TideMail response.")?;
    if json.len() as u64 > MAX_OUTPUT {
        return Err("TideMail returned too much data for one Inbox read.".into());
    }
    let status = process
        .wait()
        .await
        .map_err(|_| "Couldn't finish reading from TideMail.")?;
    let result: Envelope<T> = serde_json::from_slice(&json)
        .map_err(|_| "TideMail didn't return a supported response. Update TideMail to use its Inbox CLI.")?;
    if result.schema_version != 1 {
        return Err("TideMail returned an unsupported Inbox response version.".into());
    }
    if status.success() && result.ok {
        return result
            .data
            .map(Some)
            .ok_or_else(|| "TideMail returned no Inbox data.".into());
    }
    match result.error.as_ref().map(|error| error.code.as_str()) {
        Some("not_found") => Ok(None),
        Some("permission_denied") => {
            Err("TideMail requires messages.search and messages.read in its agent_permissions settings.".into())
        }
        Some("invalid_arguments") => Err("Update TideMail to a version with scoped Inbox search.".into()),
        _ => Err("TideMail couldn't read its local mail cache. Open TideMail to check its setup.".into()),
    }
}

fn spawn(program: &Path, args: &[&str]) -> std::io::Result<Child> {
    Command::new(program)
        .arg("messages")
        .args(args)
        .args(["--agent", "--json"])
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .stdout(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_tidemails_decoded_bodies_and_deduplicates_an_imap_receipt() {
        let reply: Envelope<Message> = serde_json::from_str(
            r#"{
            "schema_version": 1,
            "ok": true,
            "data": {
                "cache_id": 1,
                "mailbox": "INBOX",
                "message_id": "<receipt@example.test>",
                "subject": "Din ansøgning er blevet sendt til Øresund Data",
                "date": "2026-11-14T09:14:00Z",
                "text": "Se jobbet",
                "body_html": "<a href=\"https://www.jobindex.dk/vis-job/h123\">Backendudvikler</a>"
            }
        }"#,
        )
        .unwrap();
        let receipt = reply.data.unwrap().confirmation().unwrap();
        let imap = confirmation::read(
            "Message-ID: <receipt@example.test>\r\nSubject: Din ansøgning er blevet sendt til Øresund Data\r\n\r\n"
                .as_bytes(),
            1_794_647_640,
        )
        .unwrap();

        assert_eq!(receipt.receipt, imap.receipt);
        assert_eq!(receipt.company, "Øresund Data");
        assert_eq!(receipt.title, "Backendudvikler");
        assert_eq!(receipt.applied_at, 1_794_647_640);
        assert_eq!(receipt.link.as_deref(), Some("https://www.jobindex.dk/jobannonce/h123"));
    }
}
