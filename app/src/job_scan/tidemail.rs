//! Import missing applications from the Inbox cache TideMail has already synced.

use std::{collections::HashSet, io::ErrorKind, path::Path, process::Stdio, sync::LazyLock};

use chrono::DateTime;
use regex::Regex;
use scraper::{Html, Selector};
use serde::{Deserialize, de::DeserializeOwned};
use sha2::{Digest, Sha256};
use sqlx::{SqliteConnection, SqlitePool};
use tokio::{io::AsyncReadExt, process::Command};
use unicode_normalization::UnicodeNormalization;

use crate::job_sites::{indeed, jobindex, jobnet, linkedin};
use crate::matches::joblog::{APPLIED_STATUS, NOT_APPLIED};
use crate::matches::match_model::{INBOX_APPLICATION, JOBNET_JOBLOG};
use crate::task_manager::running_work;

static CONFIRMATION: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?im)^[ \t]*din ansøgning(?: til stillingen (?:som )?(?P<title>.+?))? er (?:blevet )?sendt til\b[: \t]*(?P<company>[^\r\n]+)").unwrap()
});
static INLINE_TITLE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)\s+(?:vedrørende|til|om) stillingen (?:som )?").unwrap());
static TITLE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?im)^[ \t]*(?:stilling(?:sbetegnelse)?|jobtitel|job)\s*:[ \t]*([^\r\n]+)").unwrap());
static URL: LazyLock<Regex> = LazyLock::new(|| Regex::new(r#"https?://[^\s<>"\]]+"#).unwrap());
static ANCHOR: LazyLock<Selector> = LazyLock::new(|| Selector::parse("a[href]").unwrap());

const INTEGRATION: &str = "tidemail";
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
    items: Vec<MessageRef>,
    next_offset: Option<usize>,
}

enum Cached<T> {
    Data(T),
    Missing,
    Unavailable,
}

#[derive(Deserialize)]
struct MessageRef {
    cache_id: i64,
    message_id: String,
}

#[derive(Deserialize)]
struct Message {
    #[serde(flatten)]
    reference: MessageRef,
    mailbox: String,
    subject: String,
    date: String,
    text: String,
    body_html: String,
}

struct Receipt {
    id: String,
    company: String,
    title: String,
    link: Option<String>,
    date: i64,
}

impl Receipt {
    fn read(mail: &Message) -> Option<Self> {
        if !mail.mailbox.eq_ignore_ascii_case("INBOX")
            || mail.subject.split_once(':').is_some_and(|(prefix, _)| {
                ["re", "fw", "fwd", "sv", "vs"].contains(&prefix.trim().to_ascii_lowercase().as_str())
            })
        {
            return None;
        }
        let found = CONFIRMATION
            .captures(&mail.subject)
            .or_else(|| CONFIRMATION.captures(&mail.text))?;
        let mut details = INLINE_TITLE.splitn(&found["company"], 2);
        let company = field(details.next()?);
        if company.is_empty() {
            return None;
        }
        let html = Html::parse_document(&mail.body_html);
        let mut links = URL
            .find_iter(&mail.text)
            .map(|m| m.as_str().trim_end_matches(['.', ',', ')']))
            .chain(html.select(&ANCHOR).filter_map(|a| a.value().attr("href")))
            .filter_map(job_link);
        let link = links.next().filter(|first| links.all(|link| link == *first));
        let title = found
            .name("title")
            .map(|m| field(m.as_str()))
            .or_else(|| details.next().map(field))
            .or_else(|| TITLE.captures(&mail.text).map(|m| field(&m[1])))
            .or_else(|| {
                let link = link.as_ref()?;
                html.select(&ANCHOR)
                    .filter(|a| a.value().attr("href").and_then(job_link).as_ref() == Some(link))
                    .map(|a| field(&a.text().collect::<Vec<_>>().join(" ")))
                    .find(|label| {
                        !label.is_empty()
                            && !["se jobbet", "se jobannoncen", "klik her", "læs mere"]
                                .contains(&label.to_lowercase().as_str())
                    })
            })
            .unwrap_or_default();
        let date = DateTime::parse_from_rfc3339(&mail.date).ok()?.timestamp();
        let id = message_key(&mail.reference.message_id).unwrap_or_else(|| {
            let mut hash = Sha256::new();
            hash.update(date.to_be_bytes());
            hash.update(mail.subject.as_bytes());
            hash.update(b"\0");
            hash.update(mail.text.as_bytes());
            format!("tidemail:{:x}", hash.finalize())
        });
        Some(Self {
            id,
            company,
            title,
            link,
            date,
        })
    }
}

fn field(text: &str) -> String {
    text.trim()
        .trim_end_matches('.')
        .trim_matches(['"', '“', '”', '»', '«'])
        .chars()
        .take(255)
        .collect()
}

fn message_key(id: &str) -> Option<String> {
    let id = id.trim().trim_matches(['<', '>']).trim();
    (!id.is_empty()).then(|| format!("id:{:x}", Sha256::digest(id)))
}

fn job_link(url: &str) -> Option<String> {
    jobindex::post_link(url)
        .or_else(|| linkedin::post_link(url))
        .or_else(|| indeed::post_link(url))
        .or_else(|| jobnet::post_id(url).map(|id| format!("https://jobnet.dk/find-job/{id}")))
}

/// The cache is optional. TideMail controls whether its read capabilities are available.
async fn read<T: DeserializeOwned>(args: &[&str]) -> Result<Cached<T>, String> {
    let spawn = |program: &Path| {
        Command::new(program)
            .arg("messages")
            .args(args)
            .args(["--agent", "--json"])
            .kill_on_drop(true)
            .stdin(Stdio::null())
            .stderr(Stdio::null())
            .stdout(Stdio::piped())
            .spawn()
    };
    let child = spawn("tidemail".as_ref()).or_else(|e| {
        if e.kind() == ErrorKind::NotFound
            && let Some(home) = dirs::home_dir()
        {
            return spawn(&home.join(".local/bin/tidemail"));
        }
        Err(e)
    });
    let mut child = match child {
        Ok(child) => child,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(Cached::Unavailable),
        Err(_) => return Err("Couldn't start TideMail.".into()),
    };
    let mut json = Vec::new();
    child
        .stdout
        .take()
        .expect("piped TideMail output")
        .take(MAX_OUTPUT + 1)
        .read_to_end(&mut json)
        .await
        .map_err(|_| "Couldn't read TideMail's response.")?;
    if json.len() as u64 > MAX_OUTPUT {
        return Err("TideMail returned too much data for one Inbox read.".into());
    }
    let status = child
        .wait()
        .await
        .map_err(|_| "Couldn't finish reading from TideMail.")?;
    let result: Envelope<T> = serde_json::from_slice(&json)
        .map_err(|_| "Couldn't read TideMail's Inbox response. Check that TideMail supports scoped CLI search.")?;
    if result.schema_version == 1 && status.success() && result.ok {
        return result
            .data
            .map(Cached::Data)
            .ok_or_else(|| "TideMail returned no Inbox data.".into());
    }
    match result.error.as_ref().map(|error| error.code.as_str()) {
        Some("permission_denied") => Ok(Cached::Unavailable),
        Some("not_found") => Ok(Cached::Missing),
        _ => Err("TideMail couldn't read its local Inbox cache.".into()),
    }
}

pub(super) async fn import(db: &SqlitePool, imported: &mut usize) -> Result<(), String> {
    let mut offset = 0;
    let preview_receipts = preview_receipts(db).await.map_err(|e| e.to_string())?;
    loop {
        running_work::until_resumed().await;
        let page: Cached<Page> = read(&[
            "search",
            "\"din ansøgning\" \"sendt til\"",
            "--exact",
            "--mailbox",
            "INBOX",
            "--limit",
            "50",
            "--offset",
            &offset.to_string(),
        ])
        .await?;
        let Cached::Data(page) = page else {
            return Ok(());
        };
        for item in page.items {
            running_work::until_resumed().await;
            if let Some(key) = message_key(&item.message_id)
                && (preview_receipts.contains(&key) || seen(db, &key).await.map_err(|e| e.to_string())?)
            {
                continue;
            }
            let mail = match read::<Message>(&["read", &format!("cache:{}", item.cache_id)]).await? {
                Cached::Data(mail) => mail,
                Cached::Missing => continue,
                Cached::Unavailable => return Ok(()),
            };
            if mail.reference.cache_id == item.cache_id
                && mail.reference.message_id == item.message_id
                && let Some(receipt) = Receipt::read(&mail)
                && !preview_receipts.contains(&receipt.id)
                && save(db, &receipt).await.map_err(|e| e.to_string())?
            {
                *imported += 1;
            }
        }
        let Some(next) = page.next_offset.filter(|next| *next > offset) else {
            return Ok(());
        };
        offset = next;
    }
}

async fn preview_receipts(db: &SqlitePool) -> sqlx::Result<HashSet<String>> {
    let exists: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE name = 'application_inbox_receipts' AND type = 'table')",
    )
    .fetch_one(db)
    .await?;
    if exists {
        sqlx::query_scalar("SELECT receipt FROM application_inbox_receipts")
            .fetch_all(db)
            .await
            .map(|ids| ids.into_iter().collect())
    } else {
        Ok(HashSet::new())
    }
}

async fn seen<'e>(db: impl sqlx::SqliteExecutor<'e>, key: &str) -> sqlx::Result<bool> {
    sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM match_integrations WHERE integration = ? AND external_id = ?)")
        .bind(INTEGRATION)
        .bind(key)
        .fetch_one(db)
        .await
}

#[derive(sqlx::FromRow)]
struct Job {
    id: i64,
    job_url: Option<String>,
    job_title: String,
    company: String,
    date: i64,
    applied: bool,
}

fn normalise(text: &str) -> String {
    text.nfkc()
        .flat_map(char::to_lowercase)
        .collect::<String>()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

/// A canonical job link takes precedence. Without one, use an unambiguous title and employer
/// from the application period, so recurring vacancies at the same employer stay distinct.
async fn existing(db: &mut SqliteConnection, receipt: &Receipt) -> sqlx::Result<Option<Job>> {
    let jobs: Vec<Job> = sqlx::query_as(
        "SELECT m.id, m.job_url, m.job_title, m.company, COALESCE(j.applied_at, m.created_at) AS date,
                (j.applied_at IS NOT NULL OR j.logged_at IS NOT NULL) AS applied
         FROM matches m LEFT JOIN match_integrations j ON j.match_id = m.id AND j.integration = ?
         WHERE m.rejected_at IS NULL OR j.applied_at IS NOT NULL OR j.logged_at IS NOT NULL
         ORDER BY applied DESC, m.id DESC",
    )
    .bind(JOBNET_JOBLOG)
    .fetch_all(db)
    .await?;
    if let Some(link) = &receipt.link
        && let Some(index) = jobs
            .iter()
            .position(|job| job.job_url.as_deref().and_then(job_link).as_ref() == Some(link))
    {
        return Ok(jobs.into_iter().nth(index));
    }
    if receipt.title.is_empty() {
        return Ok(None);
    }
    let (title, company) = (normalise(&receipt.title), normalise(&receipt.company));
    let mut candidates = jobs.into_iter().filter(|job| {
        job.date.abs_diff(receipt.date) <= 90 * 86_400
            && (job.job_url.is_none() || receipt.link.is_none())
            && normalise(&job.job_title) == title
            && normalise(&job.company) == company
    });
    let candidate = candidates.next();
    Ok(candidate.filter(|job| job.applied || candidates.next().is_none()))
}

/// Keep the receipt identity separately from the Jobnet card ID, using the existing
/// integration table. Commit the receipt and application status together.
async fn save(db: &SqlitePool, receipt: &Receipt) -> sqlx::Result<bool> {
    let mut tx = crate::db::write_transaction(db).await?;
    if seen(&mut *tx, &receipt.id).await? {
        return Ok(false);
    }
    let now = chrono::Utc::now().timestamp();
    let id = match existing(&mut tx, receipt).await? {
        Some(job) if job.applied => return Ok(false),
        Some(job) => job.id,
        None => sqlx::query(
            "INSERT INTO matches (job_title, company, job_url, job_text, score, points, max_points, tag, created_at)
             VALUES (?, ?, ?, '', 0, 0, 0, ?, ?)",
        )
        .bind(&receipt.title)
        .bind(&receipt.company)
        .bind(&receipt.link)
        .bind(INBOX_APPLICATION)
        .bind(now)
        .execute(&mut *tx)
        .await?
        .last_insert_rowid(),
    };
    let updated = sqlx::query(
        "INSERT INTO match_integrations (match_id, integration, status, applied_at, created_at, updated_at)
         VALUES (?, ?, ?, ?, ?, ?)
         ON CONFLICT (match_id, integration) DO UPDATE SET
             status = excluded.status, applied_at = excluded.applied_at, updated_at = excluded.updated_at
         WHERE status = ? AND applied_at IS NULL AND logged_at IS NULL",
    )
    .bind(id)
    .bind(JOBNET_JOBLOG)
    .bind(APPLIED_STATUS)
    .bind(receipt.date)
    .bind(now)
    .bind(now)
    .bind(NOT_APPLIED)
    .execute(&mut *tx)
    .await?
    .rows_affected()
        != 0;
    if updated {
        sqlx::query(
            "INSERT INTO match_integrations (match_id, integration, status, external_id, created_at, updated_at)
             VALUES (?, ?, 'imported', ?, ?, ?) ON CONFLICT (match_id, integration) DO NOTHING",
        )
        .bind(id)
        .bind(INTEGRATION)
        .bind(&receipt.id)
        .bind(now)
        .bind(now)
        .execute(&mut *tx)
        .await?;
    }
    tx.commit().await?;
    Ok(updated)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::matches::match_model;

    #[tokio::test]
    async fn applies_only_missing_receipts_and_keeps_existing_jobnet_status() {
        let db = crate::db::open_in_memory().await.unwrap();
        sqlx::query(
            "INSERT INTO matches (id, job_title, company, job_url, job_text, score, points, max_points, tag, created_at)
             VALUES (1, 'Developer', 'Øresund Data', NULL, 'Saved post', .8, 8, 10, 'good', 1794647640),
                    (2, 'Editor', 'North Media', 'https://www.jobindex.dk/jobannonce/h123', '', .8, 8, 10, 'good', 1794647640)",
        ).execute(&db).await.unwrap();
        match_model::save_integration(
            &db,
            2,
            JOBNET_JOBLOG,
            "Samtale",
            true,
            true,
            Some("jobnet-card"),
            1_794_647_640,
        )
        .await
        .unwrap();

        let mut mail = Message {
            reference: MessageRef {
                cache_id: 1,
                message_id: "<first@example.invalid>".into(),
            },
            mailbox: "INBOX".into(),
            subject: "Din ansøgning er blevet sendt til Øresund Data".into(),
            date: "2026-11-14T09:14:00Z".into(),
            text: "Stilling: Developer".into(),
            body_html: String::new(),
        };
        let existing = Receipt::read(&mail).unwrap();
        assert!(save(&db, &existing).await.unwrap());
        assert!(!save(&db, &existing).await.unwrap());

        mail.reference.message_id = "<second@example.invalid>".into();
        mail.subject = "Din ansøgning er blevet sendt til North Media".into();
        mail.text = "Stilling: Editor\nhttps://www.jobindex.dk/vis-job/h123".into();
        assert!(!save(&db, &Receipt::read(&mail).unwrap()).await.unwrap());
        let jobnet = match_model::integration(&db, 2, JOBNET_JOBLOG).await.unwrap().unwrap();
        assert_eq!(jobnet.status, "Samtale");
        assert_eq!(jobnet.external_id.as_deref(), Some("jobnet-card"));

        mail.reference.message_id = "<third@example.invalid>".into();
        mail.subject = "Din ansøgning er blevet sendt til Another Company".into();
        mail.text.clear();
        let new = Receipt::read(&mail).unwrap();
        assert!(save(&db, &new).await.unwrap());
        assert!(!save(&db, &new).await.unwrap());
        let pending = match_model::best_first(&db, 10, "", "not_joblogged").await.unwrap();
        assert_eq!(pending.rows.len(), 2);
        let saved = match_model::find(&db, 1).await.unwrap().unwrap();
        assert_eq!(saved.job_text, "Saved post");
        assert_eq!(saved.jobnet_joblog.unwrap().applied_at, Some(1_794_647_640));

        mail.subject = format!("SV: {}", mail.subject);
        assert!(Receipt::read(&mail).is_none());
    }
}
