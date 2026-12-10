//! Import application confirmations through the same mail driver as application replies.

use std::{collections::HashSet, sync::LazyLock};

use chrono::DateTime;
use regex::Regex;
use scraper::{Html, Selector};
use sha2::{Digest, Sha256};
use sqlx::{SqliteConnection, SqlitePool};
use unicode_normalization::UnicodeNormalization;

use super::{is_from_self, strip_quoted_reply};
use crate::job_sites::{indeed, jobindex, jobnet, linkedin};
use crate::mail::{InboxQuery, MailDriver, MailMessageDetail};
use crate::matches::joblog::{APPLIED_STATUS, NOT_APPLIED};
use crate::matches::match_model::{INBOX_APPLICATION, JOBNET_JOBLOG};
use crate::service_error::ServiceError;

static CONFIRMATIONS: LazyLock<[Regex; 3]> = LazyLock::new(|| {
    [
        r"(?im)^[ \t]*din ansøgning(?: til stillingen (?:som )?(?P<title>.+?))? er (?:blevet )?sendt til\b[: \t]*(?P<company>[^\r\n]+)",
        r"(?im)^[ \t]*(?:your )?(?:job )?application(?: for (?:(?:the )?(?:position|role) (?:of |as )?)?(?P<title>.+?))? (?:has been |was )?(?:successfully )?(?:sent|submitted) to\b[: \t]*(?P<company>[^\r\n]+)",
        r"(?im)^[ \t]*you (?:have )?(?:successfully )?applied(?: for (?:(?:the )?(?:position|role) (?:of |as )?)?(?P<title>.+?) at| to)\b[: \t]*(?P<company>[^\r\n]+)",
    ]
    .map(|pattern| Regex::new(pattern).unwrap())
});
static INLINE_TITLE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)\s+(?:(?:vedrørende|til|om) stillingen (?:som )?|(?:for|regarding) (?:the )?(?:role|position) (?:of |as )?)").unwrap()
});
static TITLE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?im)^[ \t]*(?:stilling(?:sbetegnelse)?|jobtitel|job(?: title)?|position|role)[ \t]*:[ \t]*([^\r\n]+)")
        .unwrap()
});
static URL: LazyLock<Regex> = LazyLock::new(|| Regex::new(r#"https?://[^\s<>"\]]+"#).unwrap());
static ANCHOR: LazyLock<Selector> = LazyLock::new(|| Selector::parse("a[href]").unwrap());

const INTEGRATION: &str = "tidemail";
const PAGE_SIZE: usize = 50;
const SEARCHES: &[&str] = &[
    "\"din ansøgning\" \"sendt til\"",
    "application \"sent to\"",
    "application \"submitted to\"",
    "\"applied for\"",
    "\"applied to\"",
];

struct Receipt {
    id: String,
    company: String,
    title: String,
    link: Option<String>,
    date: i64,
}

fn confirmation<'a>(subject: &'a str, body: &'a str) -> Option<regex::Captures<'a>> {
    if subject.split_once(':').is_some_and(|(prefix, _)| {
        ["re", "fw", "fwd", "sv", "vs"].contains(&prefix.trim().to_ascii_lowercase().as_str())
    }) {
        return None;
    }
    [subject, body]
        .into_iter()
        .find_map(|text| CONFIRMATIONS.iter().find_map(|pattern| pattern.captures(text)))
}

pub(super) fn is_confirmation(subject: &str, body: &str) -> bool {
    confirmation(subject, body).is_some()
}

impl Receipt {
    fn read(mail: &MailMessageDetail) -> Option<Self> {
        let summary = &mail.summary;
        if !matches!(
            summary.mailbox.trim().to_ascii_lowercase().as_str(),
            "inbox" | "indbakke"
        ) {
            return None;
        }
        let body = strip_quoted_reply(&mail.text_body);
        let found = confirmation(&summary.subject, &body)?;
        let mut details = INLINE_TITLE.splitn(&found["company"], 2);
        let company = field(details.next()?);
        if company.is_empty() {
            return None;
        }
        let html = Html::parse_document(&mail.html_body);
        let mut links = URL
            .find_iter(&body)
            .map(|m| m.as_str().trim_end_matches(['.', ',', ')']))
            .chain(html.select(&ANCHOR).filter_map(|a| a.value().attr("href")))
            .filter_map(job_link);
        let link = links.next().filter(|first| links.all(|link| link == *first));
        let title = found
            .name("title")
            .map(|m| field(m.as_str()))
            .or_else(|| details.next().map(field))
            .or_else(|| TITLE.captures(&body).map(|m| field(&m[1])))
            .or_else(|| {
                let link = link.as_ref()?;
                html.select(&ANCHOR)
                    .filter(|a| a.value().attr("href").and_then(job_link).as_ref() == Some(link))
                    .map(|a| field(&a.text().collect::<Vec<_>>().join(" ")))
                    .find(|label| {
                        !label.is_empty()
                            && ![
                                "se jobbet",
                                "se jobannoncen",
                                "klik her",
                                "læs mere",
                                "view job",
                                "view the job",
                                "view job posting",
                                "click here",
                                "read more",
                            ]
                            .contains(&label.to_lowercase().as_str())
                    })
            })
            .unwrap_or_default();
        let date = DateTime::parse_from_rfc3339(&summary.date).ok()?.timestamp();
        let id = message_key(&summary.message_id).unwrap_or_else(|| {
            let mut hash = Sha256::new();
            hash.update(date.to_be_bytes());
            hash.update(summary.subject.as_bytes());
            hash.update(b"\0");
            hash.update(mail.text_body.as_bytes());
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

/// Search independently of tracked employers so applications made outside JobFinder can be found.
pub(super) async fn import(
    db: &SqlitePool,
    driver: &dyn MailDriver,
    own_emails: &[String],
    imported: &mut usize,
) -> Result<(), ServiceError> {
    let preview_receipts = preview_receipts(db).await?;
    for query in SEARCHES {
        import_search(db, driver, query, own_emails, &preview_receipts, imported).await?;
    }
    Ok(())
}

async fn import_search(
    db: &SqlitePool,
    driver: &dyn MailDriver,
    query: &str,
    own_emails: &[String],
    preview_receipts: &HashSet<String>,
    imported: &mut usize,
) -> Result<(), ServiceError> {
    let mut offset = 0;
    let mut seen_messages = HashSet::new();
    loop {
        let page = driver
            .search_inbox(&InboxQuery {
                query: Some(query.into()),
                mailbox: Some("INBOX".into()),
                offset,
                limit: PAGE_SIZE,
                ..Default::default()
            })
            .await?;
        let page_len = page.len();
        let before = seen_messages.len();
        for msg in page {
            if msg.id.is_empty() || !seen_messages.insert(msg.id.clone()) || is_from_self(&msg.from, own_emails) {
                continue;
            }
            if let Some(key) = message_key(&msg.message_id)
                && (preview_receipts.contains(&key) || seen(db, &key).await?)
            {
                continue;
            }
            let detail = match driver.read_message(&msg.id).await {
                Ok(detail) => detail,
                Err(err) => {
                    crate::log_line!("mail/confirmations: couldn't read {}: {err}", msg.id);
                    continue;
                }
            };
            if detail.summary.id == msg.id
                && detail.summary.account_id == msg.account_id
                && (msg.message_id.is_empty() || detail.summary.message_id == msg.message_id)
                && let Some(receipt) = Receipt::read(&detail)
                && !preview_receipts.contains(&receipt.id)
                && save(db, &receipt).await?
            {
                *imported += 1;
            }
        }
        if page_len < PAGE_SIZE || seen_messages.len() == before {
            return Ok(());
        }
        offset += page_len;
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
