//! Import application receipts from an opt-in Inbox into the existing Jobnet queue.

mod confirmation;
mod tidemail;

use std::sync::Arc;
use std::time::Duration;

use futures_util::TryStreamExt;
use rustls_platform_verifier::BuilderVerifierExt;
use sqlx::{SqliteConnection, SqlitePool};
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::net::TcpStream;
use tokio::time::timeout;
use tokio_rustls::{TlsConnector, client::TlsStream, rustls};
use unicode_normalization::UnicodeNormalization;
use zeroize::Zeroizing;

use crate::account::key_vault::Secret;
use crate::context::Context;
use crate::matches::joblog::{APPLIED_STATUS, NOT_APPLIED};
use crate::matches::match_model::{INBOX_APPLICATION, JOBNET_JOBLOG};
use crate::task_manager::running_work;

use confirmation::Confirmation;

const INBOX_TIMEOUT: Duration = Duration::from_secs(60);
const FETCH_BATCH: usize = 10;
const MAX_PER_SCAN: usize = 100;
/// Read the confirmation and its headers without downloading large trailing attachments.
const MAIL_PREFIX_BYTES: usize = 1_048_576;
const TITLE_MATCH_WINDOW_SECONDS: u64 = 90 * 86_400;
const SECRET: Secret<'static> = Secret::ApplicationInboxPassword;

#[derive(Clone, Debug, Eq, PartialEq, sqlx::FromRow)]
pub struct Account {
    pub host: String,
    pub port: u16,
    pub username: String,
}

#[derive(Clone, Debug)]
pub enum Source {
    Imap(Account),
    TideMail,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct Report {
    pub imported: usize,
    pub missing_title: usize,
    pub more: bool,
}

impl Report {
    pub(crate) fn summary(&self) -> String {
        let mut text = match self.imported {
            0 => "No new applications in the Inbox.".to_string(),
            1 => "Imported 1 application from the Inbox.".to_string(),
            count => format!("Imported {count} applications from the Inbox."),
        };
        if self.missing_title > 0 {
            text.push_str(&format!(
                " Add the job title on Jobnet for {} application(s) whose confirmation lacked it.",
                self.missing_title
            ));
        }
        if self.more {
            text.push_str(" More confirmations will be checked on the next scan.");
        }
        text
    }
}

pub(crate) async fn source(db: &SqlitePool) -> sqlx::Result<Option<Source>> {
    let row: Option<(String, String, u16, String)> =
        sqlx::query_as("SELECT source, host, port, username FROM application_inbox WHERE id = 1")
            .fetch_optional(db)
            .await?;
    Ok(row.map(|(source, host, port, username)| {
        if source == "tidemail" {
            Source::TideMail
        } else {
            Source::Imap(Account { host, port, username })
        }
    }))
}

pub(crate) async fn configured(db: &SqlitePool) -> sqlx::Result<bool> {
    sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM application_inbox)")
        .fetch_one(db)
        .await
}

/// Validate the connection before replacing a stored account. The settings and password are
/// committed together so a scheduled scan can never pair them with a previous account.
pub(crate) async fn connect(context: &Context, account: Account, password: String) -> Result<Account, String> {
    let password = Zeroizing::new(password);
    let account = Account {
        host: account.host.trim().to_ascii_lowercase(),
        port: account.port,
        username: account.username.trim().to_string(),
    };
    if account.host.is_empty()
        || !account
            .host
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'.'))
        || account.port == 0
    {
        return Err("Enter the IMAP server hostname and its TLS port (usually 993).".into());
    }
    let password = if account.host == "imap.gmail.com" {
        // Google displays app passwords as four groups of characters.
        Zeroizing::new(password.split_whitespace().collect::<String>())
    } else {
        password
    };
    if account.username.is_empty()
        || password.is_empty()
        || account.username.chars().chain(password.chars()).any(char::is_control)
    {
        return Err("Enter your mailbox username and app password.".into());
    }

    timeout(INBOX_TIMEOUT, open_inbox(&account, &password))
        .await
        .map_err(|_| "Connecting to the Inbox timed out.")??;

    let mut tx = crate::db::write_transaction(context.db())
        .await
        .map_err(database_error)?;
    let previous: Option<Account> =
        sqlx::query_as("SELECT host, port, username FROM application_inbox WHERE id = 1 AND source = 'imap'")
            .fetch_optional(&mut *tx)
            .await
            .map_err(database_error)?;
    if previous.as_ref() != Some(&account) {
        sqlx::query("REPLACE INTO application_inbox (id, host, port, username) VALUES (1, ?, ?, ?)")
            .bind(&account.host)
            .bind(account.port)
            .bind(&account.username)
            .execute(&mut *tx)
            .await
            .map_err(database_error)?;
    }
    context.key_vault.keep(&mut *tx, &SECRET, &password).await?;
    tx.commit().await.map_err(database_error)?;
    Ok(account)
}

pub(crate) async fn connect_tidemail(context: &Context) -> Result<(), String> {
    timeout(INBOX_TIMEOUT, tidemail::check())
        .await
        .map_err(|_| "Checking the TideMail Inbox timed out.")??;
    let mut tx = crate::db::write_transaction(context.db())
        .await
        .map_err(database_error)?;
    sqlx::query("REPLACE INTO application_inbox (id, host, port, username, source) VALUES (1, '', 0, '', 'tidemail')")
        .execute(&mut *tx)
        .await
        .map_err(database_error)?;
    context.key_vault.forget(&mut *tx, &SECRET).await?;
    tx.commit().await.map_err(database_error)
}

pub(crate) async fn disconnect(context: &Context) -> Result<(), String> {
    let mut tx = crate::db::write_transaction(context.db())
        .await
        .map_err(database_error)?;
    sqlx::query("DELETE FROM application_inbox")
        .execute(&mut *tx)
        .await
        .map_err(database_error)?;
    context.key_vault.forget(&mut *tx, &SECRET).await?;
    tx.commit().await.map_err(database_error)
}

async fn open_inbox(
    account: &Account,
    password: &str,
) -> Result<(async_imap::Session<TlsStream<TcpStream>>, u32), String> {
    let secure = rustls::ClientConfig::builder_with_provider(Arc::new(rustls::crypto::aws_lc_rs::default_provider()))
        .with_safe_default_protocol_versions()
        .and_then(|builder| builder.with_platform_verifier())
        .map_err(|_| "Couldn't load the system's TLS configuration for the Inbox.")?
        .with_no_client_auth();
    let server = rustls::pki_types::ServerName::try_from(account.host.clone())
        .map_err(|_| "The Inbox server hostname is invalid.")?;
    let tcp = TcpStream::connect((account.host.as_str(), account.port))
        .await
        .map_err(|_| "Couldn't reach the Inbox server. Check its hostname and TLS port.")?;
    let stream = TlsConnector::from(Arc::new(secure))
        .connect(server, tcp)
        .await
        .map_err(|_| "Couldn't establish a verified TLS connection to the Inbox.")?;
    examine_inbox(stream, &account.username, password).await
}

async fn examine_inbox<T: AsyncRead + AsyncWrite + Unpin + std::fmt::Debug + Send>(
    stream: T,
    username: &str,
    password: &str,
) -> Result<(async_imap::Session<T>, u32), String> {
    let mut client = async_imap::Client::new(stream);
    if !matches!(client.read_response().await, Ok(Some(_))) {
        return Err("The Inbox server did not send an IMAP greeting.".into());
    }
    // IMAP server responses may contain account or message details. Keep them out of the scan log.
    let mut session = client
        .login(username, password)
        .await
        .map_err(|_| "The Inbox rejected the sign-in. Check the username and app password.")?;
    let mailbox = session
        .examine("INBOX")
        .await
        .map_err(|_| "Couldn't open the Inbox in read-only mode.")?;
    let uid_validity = mailbox
        .uid_validity
        .ok_or("The Inbox server did not identify its message IDs.")?;
    Ok((session, uid_validity))
}

pub(crate) async fn scan(context: &Context, report: &mut Report) -> Result<(), String> {
    Box::pin(running_work::timeout_unpaused(INBOX_TIMEOUT, read(context, report)))
        .await
        .map_err(|_| "Checking the Inbox timed out.".to_string())?
}

async fn read(context: &Context, report: &mut Report) -> Result<(), String> {
    let db = context.db();
    let mut snapshot = db.begin().await.map_err(database_error)?;
    let row: Option<(String, String, u16, String, u32, u32)> = sqlx::query_as(
        "SELECT source, host, port, username, uid_validity, last_uid FROM application_inbox WHERE id = 1",
    )
    .fetch_optional(&mut *snapshot)
    .await
    .map_err(database_error)?;
    let Some((source, host, port, username, previous_validity, previous_uid)) = row else {
        return Ok(());
    };
    if source == "tidemail" {
        snapshot.commit().await.map_err(database_error)?;
        return tidemail::scan(db, report).await;
    }
    let password = context.key_vault.kept(&mut *snapshot, &SECRET).await?;
    snapshot.commit().await.map_err(database_error)?;
    let password = Zeroizing::new(password.ok_or("Reconnect the Inbox in Settings to restore its app password.")?);
    let account = Account { host, port, username };
    let (mut session, uid_validity) = open_inbox(&account, &password).await?;
    drop(password);

    let last_uid = if uid_validity == previous_validity {
        previous_uid
    } else {
        0
    };
    import(db, &account, &mut session, uid_validity, last_uid, report).await?;
    let _ = timeout(Duration::from_secs(2), session.logout()).await;
    Ok(())
}

async fn import<T: AsyncRead + AsyncWrite + Unpin + std::fmt::Debug + Send>(
    db: &SqlitePool,
    account: &Account,
    session: &mut async_imap::Session<T>,
    uid_validity: u32,
    last_uid: u32,
    report: &mut Report,
) -> Result<(), String> {
    // ASCII search keys work on IMAP servers without UTF-8 search. Verify the full Danish
    // confirmation phrase in the decoded message before importing anything.
    let query = format!(
        "UID {}:* OR SUBJECT \"sendt til\" BODY \"sendt til\"",
        last_uid.saturating_add(1)
    );
    let mut uids: Vec<u32> = session
        .uid_search(query)
        .await
        .map_err(|_| "Couldn't search the Inbox for application confirmations.")?
        .into_iter()
        // IMAP interprets n:* as a reversed range if the last message is below n.
        .filter(|uid| *uid > last_uid)
        .collect();
    uids.sort_unstable();
    report.more = uids.len() > MAX_PER_SCAN;
    uids.truncate(MAX_PER_SCAN);
    for batch in uids.chunks(FETCH_BATCH) {
        running_work::until_resumed().await;
        let sequence = batch.iter().map(u32::to_string).collect::<Vec<_>>().join(",");
        let mut messages: Vec<_> = session
            .uid_fetch(
                &sequence,
                format!("(UID INTERNALDATE BODY.PEEK[]<0.{MAIL_PREFIX_BYTES}>)"),
            )
            .await
            .map_err(|_| "Couldn't read application confirmations from the Inbox.")?
            .try_collect()
            .await
            .map_err(|_| "The Inbox connection ended while reading confirmations.")?;
        // A message may have been deleted after SEARCH. If it is still present but FETCH did
        // not return its body, leave the cursor in place so the next scan can retry it.
        if batch
            .iter()
            .any(|uid| !messages.iter().any(|m| m.uid == Some(*uid) && m.body().is_some()))
        {
            let remaining = session
                .uid_search(format!("UID {sequence}"))
                .await
                .map_err(|_| "Couldn't verify the confirmations read from the Inbox.")?;
            if remaining
                .iter()
                .any(|uid| !messages.iter().any(|m| m.uid == Some(*uid) && m.body().is_some()))
            {
                return Err("The Inbox did not return every requested confirmation. The next scan will retry.".into());
            }
        }
        messages.sort_unstable_by_key(|message| message.uid);
        running_work::until_resumed().await;
        let mut tx = crate::db::write_transaction(db).await.map_err(database_error)?;
        let still_connected = sqlx::query(
            "UPDATE application_inbox SET uid_validity = ?, last_uid = ?
             WHERE id = 1 AND source = 'imap' AND host = ? AND port = ? AND username = ?",
        )
        .bind(uid_validity)
        .bind(batch.last().copied())
        .bind(&account.host)
        .bind(account.port)
        .bind(&account.username)
        .execute(&mut *tx)
        .await
        .map_err(database_error)?
        .rows_affected()
            != 0;
        if !still_connected {
            return Ok(());
        }
        let mut imported = 0;
        let mut missing_title = 0;
        for message in messages {
            if let Some(raw) = message.body()
                && raw.len() <= MAIL_PREFIX_BYTES
                && message.uid.is_some_and(|uid| batch.contains(&uid))
                && let Some(confirmation) = confirmation::read(
                    raw,
                    message
                        .internal_date()
                        .map_or_else(|| chrono::Utc::now().timestamp(), |date| date.timestamp()),
                )
                && let Some(title_missing) = store(&mut tx, &confirmation).await.map_err(database_error)?
            {
                imported += 1;
                missing_title += usize::from(title_missing);
            }
        }
        tx.commit().await.map_err(database_error)?;
        report.imported += imported;
        report.missing_title += missing_title;
    }
    Ok(())
}

#[derive(sqlx::FromRow)]
struct Job {
    id: i64,
    job_url: Option<String>,
    job_title: String,
    company: String,
    matched_at: i64,
}

async fn existing_job(db: &mut SqliteConnection, receipt: &Confirmation) -> sqlx::Result<Option<Job>> {
    let jobs: Vec<Job> = sqlx::query_as(
        "SELECT m.id, m.job_url, m.job_title, m.company, COALESCE(j.applied_at, m.created_at) AS matched_at
         FROM matches m
         LEFT JOIN match_integrations j ON j.match_id = m.id AND j.integration = ?
         ORDER BY (j.logged_at IS NOT NULL) DESC, (j.applied_at IS NOT NULL) DESC, m.id DESC",
    )
    .bind(JOBNET_JOBLOG)
    .fetch_all(db)
    .await?;
    if let Some(link) = &receipt.link
        && let Some(index) = jobs
            .iter()
            .position(|job| job.job_url.as_deref().and_then(confirmation::post_link).as_ref() == Some(link))
    {
        return Ok(jobs.into_iter().nth(index));
    }
    if receipt.title.is_empty() || receipt.company.is_empty() {
        return Ok(None);
    }
    let title = identity(&receipt.title);
    let company = identity(&receipt.company);
    let mut matches = jobs.into_iter().filter(|job| {
        job.matched_at.abs_diff(receipt.applied_at) <= TITLE_MATCH_WINDOW_SECONDS
            && (job.job_url.is_none() || receipt.link.is_none())
            && identity(&job.job_title) == title
            && identity(&job.company) == company
    });
    let candidate = matches.next();
    Ok(if matches.next().is_none() { candidate } else { None })
}

fn identity(value: &str) -> String {
    value
        .nfkc()
        .flat_map(char::to_lowercase)
        .collect::<String>()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

/// A receipt and its applied status are saved in the same transaction. The first applied day,
/// a newer application status and any already-synced Jobnet card are preserved.
async fn store(db: &mut SqliteConnection, receipt: &Confirmation) -> sqlx::Result<Option<bool>> {
    let inserted = sqlx::query("INSERT INTO application_inbox_receipts (receipt) VALUES (?) ON CONFLICT DO NOTHING")
        .bind(&receipt.receipt)
        .execute(&mut *db)
        .await?
        .rows_affected();
    if inserted == 0 {
        return Ok(None);
    }
    let now = chrono::Utc::now().timestamp();
    let (id, title_missing) = if let Some(existing) = existing_job(db, receipt).await? {
        let missing_title = existing.job_title.trim().is_empty();
        let missing_company = existing.company.trim().is_empty();
        if (missing_title && !receipt.title.is_empty())
            || (missing_company && !receipt.company.is_empty())
            || (existing.job_url.is_none() && receipt.link.is_some())
        {
            sqlx::query(
                "UPDATE matches SET job_title = CASE WHEN ? THEN ? ELSE job_title END,
                 company = CASE WHEN ? THEN ? ELSE company END, job_url = COALESCE(job_url, ?)
                 WHERE id = ?",
            )
            .bind(missing_title)
            .bind(&receipt.title)
            .bind(missing_company)
            .bind(&receipt.company)
            .bind(&receipt.link)
            .bind(existing.id)
            .execute(&mut *db)
            .await?;
        }
        (existing.id, missing_title && receipt.title.is_empty())
    } else {
        let id = sqlx::query(
            "INSERT INTO matches (job_title, company, job_url, job_text, score, points, max_points, tag, created_at)
             VALUES (?, ?, ?, '', 0, 0, 0, ?, ?)",
        )
        .bind(&receipt.title)
        .bind(&receipt.company)
        .bind(&receipt.link)
        .bind(INBOX_APPLICATION)
        .bind(now)
        .execute(&mut *db)
        .await?
        .last_insert_rowid();
        (id, receipt.title.is_empty())
    };
    let changed = sqlx::query(
        "INSERT INTO match_integrations (match_id, integration, status, applied_at, created_at, updated_at)
         VALUES (?, ?, ?, ?, ?, ?)
         ON CONFLICT (match_id, integration) DO UPDATE SET
             status = excluded.status, applied_at = COALESCE(applied_at, excluded.applied_at),
             updated_at = excluded.updated_at
         WHERE status = ?",
    )
    .bind(id)
    .bind(JOBNET_JOBLOG)
    .bind(APPLIED_STATUS)
    .bind(receipt.applied_at)
    .bind(now)
    .bind(now)
    .bind(NOT_APPLIED)
    .execute(&mut *db)
    .await?
    .rows_affected();
    if changed == 0 {
        return Ok(None);
    }

    // A previous "not interested" hides the match from the Jobnet queue. The confirmation says
    // the user applied after all, so restore it like Bring back does.
    sqlx::query("UPDATE matches SET rejected_at = NULL WHERE id = ? AND rejected_at IS NOT NULL")
        .bind(id)
        .execute(&mut *db)
        .await?;
    sqlx::query("DELETE FROM match_rejections WHERE match_id = ?")
        .bind(id)
        .execute(db)
        .await?;
    Ok(Some(title_missing))
}

fn database_error(error: sqlx::Error) -> String {
    crate::log_line!("application_inbox: {error}");
    "Couldn't read or save the Inbox scan in the JobFinder database.".into()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::matches::{joblog, match_model};
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufStream};

    #[tokio::test]
    async fn confirmations_fill_the_existing_jobnet_queue_once_and_preserve_synced_jobs() {
        let db = crate::db::open_in_memory().await.unwrap();
        let raw = concat!(
            "Subject: Din ansøgning er blevet sendt til Danske Data\r\n",
            "Date: Sat, 14 Nov 2026 10:14:00 +0100\r\n",
            "Content-Type: text/plain; charset=UTF-8\r\n\r\n",
            "Stilling: Udvikler\r\n",
            "Jobannonce: https://www.jobindex.dk/vis-job/h123\r\n",
            "Din personlige besked må ikke gemmes som et jobopslag.\r\n",
        );
        let mut receipt = confirmation::read(raw.as_bytes(), 0).unwrap();
        let account = Account {
            host: "imap.example.test".into(),
            port: 993,
            username: "reader".into(),
        };
        sqlx::query(
            "INSERT INTO application_inbox (id, host, port, username, uid_validity, last_uid)
                     VALUES (1, ?, ?, ?, 123, 7)",
        )
        .bind(&account.host)
        .bind(account.port)
        .bind(&account.username)
        .execute(&db)
        .await
        .unwrap();
        let (client, server) = tokio::io::duplex(8192);
        let server = tokio::spawn(async move {
            let mut server = BufStream::new(server);
            server.write_all(b"* OK IMAP ready\r\n").await.unwrap();
            server.flush().await.unwrap();
            let fetch = format!(
                "* 2 FETCH (UID 8 INTERNALDATE \"14-Nov-2026 10:14:00 +0100\" BODY[]<0> {{{}}}\r\n{raw})\r\n",
                raw.len()
            );
            for (expected, reply) in [
                ("LOGIN \"reader\" \"app-password\"", ""),
                (
                    "EXAMINE \"INBOX\"",
                    "* 2 EXISTS\r\n* OK [UIDVALIDITY 123] Mailbox IDs\r\n",
                ),
                (
                    "UID SEARCH UID 8:* OR SUBJECT \"sendt til\" BODY \"sendt til\"",
                    "* SEARCH 7 8\r\n",
                ),
                ("UID FETCH 8 (UID INTERNALDATE BODY.PEEK[]<0.1048576>)", fetch.as_str()),
            ] {
                let mut line = String::new();
                server.read_line(&mut line).await.unwrap();
                let (tag, command) = line.trim_end().split_once(' ').unwrap();
                assert_eq!(command, expected);
                server
                    .write_all(format!("{reply}{tag} OK completed\r\n").as_bytes())
                    .await
                    .unwrap();
                server.flush().await.unwrap();
            }
        });
        let (mut mailbox, validity) = examine_inbox(client, &account.username, "app-password").await.unwrap();
        let mut report = Report::default();
        import(&db, &account, &mut mailbox, validity, 7, &mut report)
            .await
            .unwrap();
        server.await.unwrap();
        assert_eq!(report.imported, 1);
        let cursor: u32 = sqlx::query_scalar("SELECT last_uid FROM application_inbox WHERE id = 1")
            .fetch_one(&db)
            .await
            .unwrap();
        assert_eq!(cursor, 8);
        let mut tx = crate::db::write_transaction(&db).await.unwrap();
        assert_eq!(store(&mut tx, &receipt).await.unwrap(), None);
        tx.commit().await.unwrap();

        let pending = match_model::best_first(&db, 10, "", "not_joblogged").await.unwrap();
        assert_eq!(pending.rows.len(), 1);
        let id = pending.rows[0].id;
        let saved = match_model::find(&db, id).await.unwrap().unwrap();
        assert!(saved.job_text.is_empty());
        assert_eq!(saved.company, "Danske Data");
        assert_eq!(saved.job_title, "Udvikler");
        assert_eq!(
            saved.job_url.as_deref(),
            Some("https://www.jobindex.dk/jobannonce/h123")
        );
        let entry = joblog::read(&saved);
        let field = |name| {
            entry
                .sections
                .iter()
                .flat_map(|section| &section.fields)
                .find(|field| field.name == name)
                .unwrap()
                .value
                .text()
        };
        assert_eq!(field("searchStatus"), "Soegt");
        assert_eq!(field("submissionDate"), "14-11-2026");
        assert_eq!(field("jobType"), "");

        match_model::save_integration(
            &db,
            id,
            JOBNET_JOBLOG,
            "Samtale",
            true,
            true,
            Some("card"),
            1_795_000_000,
        )
        .await
        .unwrap();
        let mut tx = crate::db::write_transaction(&db).await.unwrap();
        receipt.receipt = "a second receipt for the same post".into();
        assert_eq!(store(&mut tx, &receipt).await.unwrap(), None);
        tx.commit().await.unwrap();
        let saved = match_model::find(&db, id)
            .await
            .unwrap()
            .unwrap()
            .jobnet_joblog
            .unwrap();
        assert_eq!(saved.status, "Samtale");
        assert_eq!(saved.external_id.as_deref(), Some("card"));
        assert_eq!(saved.applied_at, Some(receipt.applied_at));
        assert!(
            match_model::best_first(&db, 10, "", "not_joblogged")
                .await
                .unwrap()
                .rows
                .is_empty()
        );
    }

    #[tokio::test]
    async fn receipt_marks_the_same_saved_job_applied_with_its_original_details() {
        let db = crate::db::open_in_memory().await.unwrap();
        let raw = concat!(
            "Subject: Din ansøgning er blevet sendt til Ærø Data\r\n",
            "Content-Type: text/plain; charset=UTF-8\r\n\r\n",
            "Stilling: Backendudvikler\r\n",
        );
        let receipt = confirmation::read(raw.as_bytes(), 1_794_647_640).unwrap();
        sqlx::query("INSERT INTO matches (id, job_title, company, job_text, score, points, max_points, tag, created_at, rejected_at)
                     VALUES (42, 'BACKENDUDVIKLER', 'ÆRØ DATA', 'Saved job post', .8, 8, 10, 'good', ?, ?)")
            .bind(receipt.applied_at - 86_400)
            .bind(receipt.applied_at - 86_400)
            .execute(&db)
            .await
            .unwrap();
        let mut tx = crate::db::write_transaction(&db).await.unwrap();
        assert_eq!(store(&mut tx, &receipt).await.unwrap(), Some(false));
        tx.commit().await.unwrap();
        let pending = match_model::best_first(&db, 10, "", "not_joblogged").await.unwrap();
        assert_eq!(pending.rows.len(), 1);
        assert_eq!(pending.rows[0].id, 42);
        let saved = match_model::find(&db, 42).await.unwrap().unwrap();
        assert_eq!(saved.job_text, "Saved job post");
        assert_eq!(saved.score, 0.8);
        assert_eq!(saved.jobnet_joblog.unwrap().applied_at, Some(receipt.applied_at));
    }
}
