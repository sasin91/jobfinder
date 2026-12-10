//! High-level email workflows built on top of `MailManager` and `MailDriver`:
//!
//! 1. **Application drafts with PDFs attached**: builds the application and résumé/CV PDFs for a
//!    saved match and creates a ready-to-review draft through the active mail driver.
//! 2. **Inbox search for company replies & job alerts**: queries the active driver's inbox using
//!    companies from applied matches and followed companies, common job-alert senders, or a custom
//!    search term, and reads individual messages on demand.
//! 3. **Scan match digests**: formats a concise plain-text digest of high-scoring matches found by
//!    a scan (or on demand) and sends it to the user's configured digest address.

use std::collections::HashSet;

use indexmap::IndexMap;
use serde::{Deserialize, Serialize};
use sqlx::{Row, SqlitePool};

use super::config::{self, MailConfig};
use super::{
    Attachment, DraftOutcome, DriverDescriptor, DriverStatus, InboxQuery, MailDriver, MailError, MailManager,
    MailMessageDetail, MailMessageSummary, OutgoingMessage, SendOutcome,
};
use crate::context::Context;
use crate::job_scan::scan_service::ScanReport;
use crate::matches::application_delivery;
use crate::matches::document_box::{APPLICATION, RESUME};
use crate::matches::{match_score, match_service};
use crate::service_error::{ErrorKind, ServiceError};

const CV_KIND: &str = "cv";
const MAX_COMPANY_QUERIES: usize = 8;
const MAX_INBOX_RESULTS: usize = 30;
const JOB_ALERT_QUERIES: [&str; 5] = ["Jobindex", "Jobnet", "LinkedIn", "Indeed", "jobagent"];

/// Snapshot of email configuration, available drivers, and live driver health.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MailOverview {
    pub config: MailConfig,
    pub resolved_driver: String,
    pub available_drivers: Vec<DriverDescriptor>,
    pub status: DriverStatus,
}

/// Request to create an application email draft for a saved match.
#[derive(Debug, Clone)]
pub struct ApplicationDraftRequest {
    pub match_id: i64,
    pub to: String,
    pub subject: String,
    pub body: String,
    pub edited_application: Option<String>,
    pub edited_resume: Option<String>,
    pub dry_run: bool,
}

/// Which inbox workflow to run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InboxPreset {
    /// Messages mentioning companies you applied to or follow.
    CompanyReplies,
    /// Job alert digests from major job boards (Jobindex, Jobnet, LinkedIn, Indeed, jobagent).
    JobAlerts,
    /// Free-text search across the inbox.
    Custom(String),
}

/// Result of an inbox search.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InboxSearchResult {
    pub driver: String,
    pub heading: String,
    pub note: String,
    pub messages: Vec<MailMessageSummary>,
}

/// Result of generating/sending a digest.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DigestResult {
    pub outcome: SendOutcome,
    pub subject: String,
    pub body: String,
    pub recipient: String,
    pub match_count: usize,
}

/// Reads saved mail settings, resolves the active driver, and runs its health check.
pub async fn overview(context: &Context) -> Result<MailOverview, ServiceError> {
    overview_with_manager(context, &MailManager::with_defaults()).await
}

pub async fn overview_with_manager(context: &Context, manager: &MailManager) -> Result<MailOverview, ServiceError> {
    let cfg = config::load(context.db()).await?;
    let resolved_driver = manager.resolve_driver_name(&cfg);
    let available_drivers = manager.available_drivers();
    let status = match manager.driver(&resolved_driver, &cfg) {
        Ok(driver) => match driver.health_check().await {
            Ok(status) => status,
            Err(err) => DriverStatus {
                driver_id: resolved_driver.clone(),
                driver_label: driver.label().to_string(),
                available: false,
                summary: err.to_string(),
                capabilities: driver.capabilities(),
                accounts: Vec::new(),
            },
        },
        Err(err) => DriverStatus {
            driver_id: resolved_driver.clone(),
            driver_label: resolved_driver.clone(),
            available: false,
            summary: err.to_string(),
            capabilities: Default::default(),
            accounts: Vec::new(),
        },
    };
    Ok(MailOverview {
        config: cfg,
        resolved_driver,
        available_drivers,
        status,
    })
}

/// Saves updated mail settings and returns the refreshed overview.
pub async fn save_config(context: &Context, new_config: MailConfig) -> Result<MailOverview, ServiceError> {
    config::save(context.db(), &new_config).await?;
    overview(context).await
}

/// Creates an application email draft for `request.match_id` using the active mail driver.
/// When the active driver supports attachments (such as TideMail), the application PDF and
/// tailored résumé (or CV) PDF are built and attached automatically.
pub async fn create_application_draft(
    context: &Context,
    request: ApplicationDraftRequest,
) -> Result<DraftOutcome, ServiceError> {
    create_application_draft_with_manager(context, request, &MailManager::with_defaults()).await
}

pub async fn create_application_draft_with_manager(
    context: &Context,
    request: ApplicationDraftRequest,
    manager: &MailManager,
) -> Result<DraftOutcome, ServiceError> {
    let cfg = config::load(context.db()).await?;
    let driver = manager.active_driver(&cfg)?;
    let capabilities = driver.capabilities();

    let to = request.to.trim().to_string();
    if to.is_empty() {
        return Err(ServiceError::new(
            ErrorKind::Invalid,
            "Enter a recipient email address first.",
        ));
    }

    let mut attachments = Vec::new();
    if capabilities.attachments {
        let app_text = request
            .edited_application
            .as_deref()
            .filter(|t| !t.trim().is_empty())
            .unwrap_or(request.body.as_str());
        if let Ok(pdf) = match_service::pdf(context, request.match_id, APPLICATION, app_text, None).await {
            attachments.push(Attachment {
                filename: pdf.name,
                content_type: "application/pdf".to_string(),
                bytes: pdf.bytes,
            });
        }

        let resume_text = request.edited_resume.as_deref().unwrap_or("");
        if let Ok(pdf) = match_service::pdf(context, request.match_id, RESUME, resume_text, None).await {
            attachments.push(Attachment {
                filename: pdf.name,
                content_type: "application/pdf".to_string(),
                bytes: pdf.bytes,
            });
        } else if let Ok(pdf) = match_service::pdf(context, request.match_id, CV_KIND, "", None).await {
            attachments.push(Attachment {
                filename: pdf.name,
                content_type: "application/pdf".to_string(),
                bytes: pdf.bytes,
            });
        }
    }

    let message = OutgoingMessage {
        account: None,
        to: vec![to],
        subject: request.subject.trim().to_string(),
        body: request.body,
        attachments,
        dry_run: request.dry_run,
    };
    let outcome = driver.create_draft(&message).await?;
    Ok(outcome)
}

/// Convenience helper for CLI (`jobfinder mail draft <match-id>`): prepares To/Subject/Body from
/// `match_service::application_delivery` and calls `create_application_draft`.
pub async fn create_application_draft_for_match(
    context: &Context,
    match_id: i64,
    dry_run: bool,
) -> Result<DraftOutcome, ServiceError> {
    let delivery = match_service::application_delivery(context, match_id).await?;
    if delivery.by != application_delivery::EMAIL {
        return Err(ServiceError::new(
            ErrorKind::Invalid,
            "This match doesn't list an email address to apply to.",
        ));
    }
    let field_value = |id: &str| {
        delivery
            .fields
            .iter()
            .find(|f| f.id == id)
            .map(|f| f.value.clone())
            .unwrap_or_default()
    };
    create_application_draft(
        context,
        ApplicationDraftRequest {
            match_id,
            to: field_value("delivery-to"),
            subject: field_value("delivery-subject"),
            body: field_value("delivery-body"),
            edited_application: None,
            edited_resume: None,
            dry_run,
        },
    )
    .await
}

/// Searches the inbox using one of the JobFinder presets (company replies, job alerts, or custom).
pub async fn search_inbox(context: &Context, preset: InboxPreset) -> Result<InboxSearchResult, ServiceError> {
    search_inbox_with_manager(context, preset, &MailManager::with_defaults()).await
}

pub async fn search_inbox_with_manager(
    context: &Context,
    preset: InboxPreset,
    manager: &MailManager,
) -> Result<InboxSearchResult, ServiceError> {
    let cfg = config::load(context.db()).await?;
    let driver = manager.active_driver(&cfg)?;
    if !driver.capabilities().read_inbox {
        return Err(MailError::Unsupported {
            driver: driver.label().to_string(),
            capability: "reading or searching the inbox",
        }
        .into());
    }

    match preset {
        InboxPreset::CompanyReplies => {
            let companies = tracked_companies(context.db(), MAX_COMPANY_QUERIES).await?;
            if companies.is_empty() {
                return Ok(InboxSearchResult {
                    driver: driver.id().to_string(),
                    heading: "Company replies".to_string(),
                    note: "No applied matches or followed companies yet. Use Custom search to look up any sender or company."
                        .to_string(),
                    messages: Vec::new(),
                });
            }
            let messages = search_tagged_terms(driver.as_ref(), &companies, 6).await?;
            let note = format!("Checked inbox for: {}.", companies.join(", "));
            Ok(InboxSearchResult {
                driver: driver.id().to_string(),
                heading: "Company replies".to_string(),
                note,
                messages,
            })
        }
        InboxPreset::JobAlerts => {
            let queries: Vec<String> = JOB_ALERT_QUERIES.iter().map(|q| (*q).to_string()).collect();
            let mut messages = search_tagged_terms(driver.as_ref(), &queries, 8).await?;
            for msg in &mut messages {
                msg.matched_tag = Some(match &msg.matched_tag {
                    Some(source) => format!("Alert · {source}"),
                    None => "Job alert".to_string(),
                });
            }
            Ok(InboxSearchResult {
                driver: driver.id().to_string(),
                heading: "Job alerts".to_string(),
                note: "Searched cached inbox for Jobindex, Jobnet, LinkedIn, Indeed, and jobagent alerts.".to_string(),
                messages,
            })
        }
        InboxPreset::Custom(raw) => {
            let trimmed = raw.trim().to_string();
            let messages = driver
                .search_inbox(&InboxQuery {
                    query: (!trimmed.is_empty()).then_some(trimmed.clone()),
                    limit: MAX_INBOX_RESULTS,
                    ..Default::default()
                })
                .await?;
            let note = if trimmed.is_empty() {
                "Showing recent cached messages.".to_string()
            } else {
                format!("Showing cached messages matching \"{trimmed}\".")
            };
            Ok(InboxSearchResult {
                driver: driver.id().to_string(),
                heading: if trimmed.is_empty() {
                    "Recent inbox".to_string()
                } else {
                    format!("Search: {trimmed}")
                },
                note,
                messages,
            })
        }
    }
}

/// Searches the inbox specifically for replies related to one saved match (its company name and/or
/// application email address).
pub async fn search_match_replies(context: &Context, match_id: i64) -> Result<InboxSearchResult, ServiceError> {
    search_match_replies_with_manager(context, match_id, &MailManager::with_defaults()).await
}

pub async fn search_match_replies_with_manager(
    context: &Context,
    match_id: i64,
    manager: &MailManager,
) -> Result<InboxSearchResult, ServiceError> {
    let cfg = config::load(context.db()).await?;
    let driver = manager.active_driver(&cfg)?;
    if !driver.capabilities().read_inbox {
        return Err(MailError::Unsupported {
            driver: driver.label().to_string(),
            capability: "reading or searching the inbox",
        }
        .into());
    }

    let row = sqlx::query("SELECT company, job_title FROM matches WHERE id = ?1")
        .bind(match_id)
        .fetch_optional(context.db())
        .await
        .map_err(|e| ServiceError::internal("mail/replies", format!("Couldn't read match {match_id}: {e}")))?;
    let Some(row) = row else {
        return Err(ServiceError::new(
            ErrorKind::NotFound,
            format!("Saved match #{match_id} was not found."),
        ));
    };

    let company: String = row.try_get("company").unwrap_or_default();
    let title: String = row.try_get("job_title").unwrap_or_default();
    let mut terms = Vec::new();
    if !company.trim().is_empty() {
        terms.push(company.trim().to_string());
    }
    if let Ok(delivery) = match_service::application_delivery(context, match_id).await
        && delivery.by == application_delivery::EMAIL
        && let Some(to) = delivery.fields.iter().find(|f| f.id == "delivery-to")
    {
        let addr = to.value.trim();
        if !addr.is_empty() && !terms.iter().any(|t| t.eq_ignore_ascii_case(addr)) {
            terms.push(addr.to_string());
        }
    }
    if terms.is_empty() && !title.trim().is_empty() {
        terms.push(title.trim().to_string());
    }
    let messages = search_tagged_terms(driver.as_ref(), &terms, 10).await?;
    let note = if terms.is_empty() {
        "No company or email address was saved on this match to search for.".to_string()
    } else {
        format!("Searched inbox for: {}.", terms.join(", "))
    };
    Ok(InboxSearchResult {
        driver: driver.id().to_string(),
        heading: format!("Replies for {}", if company.is_empty() { &title } else { &company }),
        note,
        messages,
    })
}

/// Reads the full plain-text content of one message via the active driver.
pub async fn read_message(context: &Context, id: &str) -> Result<MailMessageDetail, ServiceError> {
    let cfg = config::load(context.db()).await?;
    let manager = MailManager::with_defaults();
    let driver = manager.active_driver(&cfg)?;
    Ok(driver.read_message(id).await?)
}

/// Called automatically after a job scan finishes. Sends a concise digest to the user's configured
/// address when digests are enabled and the scan produced noteworthy matches (or closed jobs).
/// Failures are logged and never fail the scan itself.
pub async fn send_scan_digest(context: &Context, report: &ScanReport, scan_started_at: i64) {
    if let Err(err) = send_scan_digest_inner(context, report, scan_started_at, &MailManager::with_defaults()).await {
        crate::log_line!("mail/digest: {err}");
    }
}

async fn send_scan_digest_inner(
    context: &Context,
    report: &ScanReport,
    scan_started_at: i64,
    manager: &MailManager,
) -> Result<Option<DigestResult>, ServiceError> {
    let cfg = config::load(context.db()).await?;
    if !cfg.digest_enabled {
        return Ok(None);
    }
    let driver = manager.active_driver(&cfg)?;
    if !driver.capabilities().send {
        return Ok(None);
    }

    let matches = recent_digest_matches(context.db(), cfg.digest_min_score, Some(scan_started_at), 15).await?;
    let closed_count = report
        .still_open
        .as_ref()
        .filter(|_| cfg.digest_include_closed)
        .map(|s| s.closed)
        .unwrap_or(0);

    if matches.is_empty() && closed_count == 0 {
        return Ok(None);
    }

    let recipient = resolve_digest_recipient(driver.as_ref(), &cfg).await?;
    let (subject, body) = format_digest(&matches, Some(report), closed_count, cfg.digest_min_score);
    let outcome = driver
        .send(&OutgoingMessage {
            to: vec![recipient.clone()],
            subject: subject.clone(),
            body: body.clone(),
            ..Default::default()
        })
        .await?;
    Ok(Some(DigestResult {
        outcome,
        subject,
        body,
        recipient,
        match_count: matches.len(),
    }))
}

/// Builds and sends (or dry-runs) a digest of top current shortlisted matches right now.
pub async fn send_manual_digest(context: &Context, dry_run: bool) -> Result<DigestResult, ServiceError> {
    send_manual_digest_with_manager(context, dry_run, &MailManager::with_defaults()).await
}

pub async fn send_manual_digest_with_manager(
    context: &Context,
    dry_run: bool,
    manager: &MailManager,
) -> Result<DigestResult, ServiceError> {
    let cfg = config::load(context.db()).await?;
    let driver = manager.active_driver(&cfg)?;
    if !driver.capabilities().send {
        return Err(MailError::Unsupported {
            driver: driver.label().to_string(),
            capability: "sending match digests",
        }
        .into());
    }

    let mut matches = recent_digest_matches(context.db(), cfg.digest_min_score, None, 8).await?;
    if matches.is_empty() {
        matches = recent_digest_matches(context.db(), 0, None, 5).await?;
    }
    let recipient = resolve_digest_recipient(driver.as_ref(), &cfg).await?;
    let (subject, body) = format_digest(&matches, None, 0, cfg.digest_min_score);
    let outcome = driver
        .send(&OutgoingMessage {
            to: vec![recipient.clone()],
            subject: subject.clone(),
            body: body.clone(),
            dry_run,
            ..Default::default()
        })
        .await?;

    Ok(DigestResult {
        outcome,
        subject,
        body,
        recipient,
        match_count: matches.len(),
    })
}

#[derive(Debug, Clone)]
struct DigestMatch {
    job_title: String,
    company: String,
    score_percent: i64,
    job_url: String,
}

async fn recent_digest_matches(
    db: &SqlitePool,
    min_score_percent: i64,
    since_epoch: Option<i64>,
    limit: i64,
) -> Result<Vec<DigestMatch>, ServiceError> {
    let threshold = (min_score_percent.clamp(0, 100) as f64) / 100.0;
    let rows = if let Some(since) = since_epoch {
        sqlx::query(
            "SELECT job_title, company, score, COALESCE(job_url, '') AS job_url
             FROM matches
             WHERE rejected_at IS NULL AND closed_at IS NULL AND created_at >= ?1 AND score >= ?2
             ORDER BY COALESCE(ranking_score, score) DESC, created_at DESC
             LIMIT ?3",
        )
        .bind(since)
        .bind(threshold)
        .bind(limit)
        .fetch_all(db)
        .await
    } else {
        sqlx::query(
            "SELECT job_title, company, score, COALESCE(job_url, '') AS job_url
             FROM matches
             WHERE rejected_at IS NULL AND closed_at IS NULL AND score >= ?1
             ORDER BY COALESCE(ranking_score, score) DESC, created_at DESC
             LIMIT ?2",
        )
        .bind(threshold)
        .bind(limit)
        .fetch_all(db)
        .await
    }
    .map_err(|e| ServiceError::internal("mail/digest", format!("Couldn't query matches for digest: {e}")))?;

    Ok(rows
        .into_iter()
        .map(|row| {
            let score: f64 = row.try_get("score").unwrap_or(0.0);
            DigestMatch {
                job_title: row.try_get("job_title").unwrap_or_default(),
                company: row.try_get("company").unwrap_or_default(),
                score_percent: match_score::percent(score),
                job_url: row.try_get("job_url").unwrap_or_default(),
            }
        })
        .collect())
}

fn format_digest(
    matches: &[DigestMatch],
    report: Option<&ScanReport>,
    closed_count: usize,
    min_score: i64,
) -> (String, String) {
    let subject = match (matches.len(), closed_count) {
        (0, c) if c > 0 => format!("JobFinder: {c} saved job{} closed", if c == 1 { "" } else { "s" }),
        (0, _) => "JobFinder: test digest".to_string(),
        (1, _) => format!(
            "JobFinder: 1 match ({}% · {})",
            matches[0].score_percent, matches[0].job_title
        ),
        (n, _) => format!("JobFinder: {n} matches worth a look"),
    };

    let mut lines = Vec::new();
    if let Some(report) = report {
        lines.push(report.summary());
        lines.push(String::new());
    }
    if matches.is_empty() {
        lines.push(format!("No open matches at or above {min_score}% right now."));
    } else {
        lines.push(format!(
            "Top match{} (threshold {min_score}%):",
            if matches.len() == 1 { "" } else { "es" }
        ));
        lines.push(String::new());
        for item in matches {
            let company = if item.company.trim().is_empty() {
                String::new()
            } else {
                format!(" · {}", item.company.trim())
            };
            lines.push(format!(
                "- [{}%] {}{}",
                item.score_percent,
                item.job_title.trim(),
                company
            ));
            if !item.job_url.trim().is_empty() {
                lines.push(format!("  {}", item.job_url.trim()));
            }
        }
    }
    if closed_count > 0 {
        lines.push(String::new());
        lines.push(format!(
            "{closed_count} saved job{} closed since the last check.",
            if closed_count == 1 { "" } else { "s" }
        ));
    }
    lines.push(String::new());
    lines.push("Sent locally by JobFinder.".to_string());
    (subject, lines.join("\n"))
}

async fn resolve_digest_recipient(driver: &dyn MailDriver, config: &MailConfig) -> Result<String, ServiceError> {
    let configured = config.digest_to.trim();
    if !configured.is_empty() {
        return Ok(configured.to_string());
    }
    if driver.capabilities().accounts {
        let accounts = driver.accounts().await?;
        let preferred = config.driver_option_str(driver.id(), "account");
        let chosen = accounts
            .iter()
            .find(|acc| !preferred.is_empty() && (acc.id == preferred || acc.name.eq_ignore_ascii_case(&preferred)))
            .or_else(|| accounts.iter().find(|acc| acc.is_default))
            .or_else(|| accounts.first());
        if let Some(account) = chosen
            && !account.email.trim().is_empty()
        {
            return Ok(account.email.trim().to_string());
        }
    }
    Err(ServiceError::new(
        ErrorKind::Invalid,
        "Set a digest recipient email address in Settings → Email.",
    ))
}

async fn tracked_companies(db: &SqlitePool, limit: usize) -> Result<Vec<String>, ServiceError> {
    let mut seen = HashSet::new();
    let mut companies = Vec::new();

    // 1. Companies from applied matches first.
    let applied = sqlx::query(
        "SELECT m.company
         FROM matches m
         INNER JOIN match_integrations mi ON mi.match_id = m.id
         WHERE TRIM(m.company) <> ''
         ORDER BY m.created_at DESC
         LIMIT 20",
    )
    .fetch_all(db)
    .await
    .unwrap_or_default();
    for row in applied {
        push_company(
            &mut seen,
            &mut companies,
            limit,
            row.try_get::<String, _>("company").unwrap_or_default(),
        );
    }

    // 2. Followed companies.
    let followed =
        sqlx::query("SELECT name FROM followed_companies WHERE TRIM(name) <> '' ORDER BY updated_at DESC LIMIT 20")
            .fetch_all(db)
            .await
            .unwrap_or_default();
    for row in followed {
        push_company(
            &mut seen,
            &mut companies,
            limit,
            row.try_get::<String, _>("name").unwrap_or_default(),
        );
    }

    // 3. Recent non-rejected matches as fallback.
    if companies.len() < limit {
        let recent = sqlx::query(
            "SELECT company FROM matches WHERE rejected_at IS NULL AND TRIM(company) <> '' ORDER BY created_at DESC LIMIT 20",
        )
        .fetch_all(db)
        .await
        .unwrap_or_default();
        for row in recent {
            push_company(
                &mut seen,
                &mut companies,
                limit,
                row.try_get::<String, _>("company").unwrap_or_default(),
            );
        }
    }
    Ok(companies)
}

fn push_company(seen: &mut HashSet<String>, companies: &mut Vec<String>, limit: usize, name: String) {
    let clean = name.trim();
    if clean.len() < 2 || companies.len() >= limit {
        return;
    }
    if seen.insert(clean.to_lowercase()) {
        companies.push(clean.to_string());
    }
}

async fn search_tagged_terms(
    driver: &dyn MailDriver,
    terms: &[String],
    per_term_limit: usize,
) -> Result<Vec<MailMessageSummary>, ServiceError> {
    let mut by_id: IndexMap<String, MailMessageSummary> = IndexMap::new();
    for term in terms {
        let found = driver
            .search_inbox(&InboxQuery {
                query: Some(term.clone()),
                limit: per_term_limit,
                ..Default::default()
            })
            .await?;
        for mut msg in found {
            msg.matched_tag = Some(term.clone());
            by_id.entry(msg.id.clone()).or_insert(msg);
            if by_id.len() >= MAX_INBOX_RESULTS {
                break;
            }
        }
        if by_id.len() >= MAX_INBOX_RESULTS {
            break;
        }
    }
    let mut results: Vec<MailMessageSummary> = by_id.into_values().collect();
    results.sort_by(|a, b| b.date.cmp(&a.date));
    Ok(results)
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use super::*;
    use crate::mail::{BoxFuture, DriverCapabilities, MailAccount};

    struct RecordingDriver {
        sent: Arc<Mutex<Vec<OutgoingMessage>>>,
        drafts: Arc<Mutex<Vec<OutgoingMessage>>>,
    }

    impl MailDriver for RecordingDriver {
        fn id(&self) -> &str {
            "mock"
        }
        fn label(&self) -> &str {
            "Mock"
        }
        fn capabilities(&self) -> DriverCapabilities {
            DriverCapabilities {
                create_draft: true,
                attachments: true,
                send: true,
                read_inbox: true,
                accounts: true,
            }
        }
        fn health_check(&self) -> BoxFuture<'_, Result<DriverStatus, MailError>> {
            Box::pin(async {
                Ok(DriverStatus {
                    driver_id: "mock".to_string(),
                    driver_label: "Mock".to_string(),
                    available: true,
                    summary: "Mock ready".to_string(),
                    capabilities: self.capabilities(),
                    accounts: vec![MailAccount {
                        id: "1".to_string(),
                        name: "Main".to_string(),
                        email: "user@example.com".to_string(),
                        is_default: true,
                    }],
                })
            })
        }
        fn accounts(&self) -> BoxFuture<'_, Result<Vec<MailAccount>, MailError>> {
            Box::pin(async {
                Ok(vec![MailAccount {
                    id: "1".to_string(),
                    name: "Main".to_string(),
                    email: "user@example.com".to_string(),
                    is_default: true,
                }])
            })
        }
        fn create_draft(&self, message: &OutgoingMessage) -> BoxFuture<'_, Result<DraftOutcome, MailError>> {
            let msg = message.clone();
            let sink = Arc::clone(&self.drafts);
            Box::pin(async move {
                let attached = msg.attachments.len();
                sink.lock().unwrap().push(msg);
                Ok(DraftOutcome {
                    driver: "mock".to_string(),
                    draft_id: Some("draft:1".to_string()),
                    attachments: attached,
                    summary: "Draft saved".to_string(),
                    opened_uri: None,
                })
            })
        }
        fn send(&self, message: &OutgoingMessage) -> BoxFuture<'_, Result<SendOutcome, MailError>> {
            let msg = message.clone();
            let sink = Arc::clone(&self.sent);
            Box::pin(async move {
                sink.lock().unwrap().push(msg);
                Ok(SendOutcome {
                    driver: "mock".to_string(),
                    message_id: Some("sent:1".to_string()),
                    state: "sent".to_string(),
                    summary: "Sent".to_string(),
                })
            })
        }
        fn search_inbox(&self, query: &InboxQuery) -> BoxFuture<'_, Result<Vec<MailMessageSummary>, MailError>> {
            let q = query.query.clone().unwrap_or_default();
            Box::pin(async move {
                Ok(vec![MailMessageSummary {
                    id: format!("msg:{q}"),
                    message_id: String::new(),
                    account_id: "1".to_string(),
                    account_name: "Main".to_string(),
                    mailbox: "Inbox".to_string(),
                    from: format!("jobs@{}.dk", q.to_lowercase()),
                    to: "user@example.com".to_string(),
                    subject: format!("Update from {q}"),
                    date: "2026-12-07T12:00:00Z".to_string(),
                    read: false,
                    starred: false,
                    has_attachment: false,
                    matched_tag: None,
                }])
            })
        }
    }

    #[tokio::test]
    async fn digest_and_inbox_workflows_use_registered_driver() {
        let pool = crate::db::open_in_memory().await.unwrap();
        let context = Context::new(
            pool,
            Arc::new(crate::taxonomy::Taxonomy::load()),
            crate::account::key_vault::KeyVault::with_key_in_memory(),
        );
        sqlx::query(
            "INSERT INTO matches (job_title, company, job_url, job_text, score, points, max_points, tag, created_at)
             VALUES ('Backend Engineer', 'Nordlys', 'https://nordlys.dk/jobs/1', 'Rust', 0.86, 86, 100, 'top', 1765100000)",
        )
        .execute(context.db())
        .await
        .unwrap();

        let sent = Arc::new(Mutex::new(Vec::new()));
        let drafts = Arc::new(Mutex::new(Vec::new()));
        let mut manager = MailManager::with_defaults();
        let sent_ref = Arc::clone(&sent);
        let drafts_ref = Arc::clone(&drafts);
        manager.extend(
            DriverDescriptor {
                id: "mock".to_string(),
                label: "Mock".to_string(),
                description: "Mock".to_string(),
                capabilities: DriverCapabilities {
                    create_draft: true,
                    attachments: true,
                    send: true,
                    read_inbox: true,
                    accounts: true,
                },
            },
            move |_| {
                Ok(Box::new(RecordingDriver {
                    sent: Arc::clone(&sent_ref),
                    drafts: Arc::clone(&drafts_ref),
                }))
            },
        );

        let cfg = MailConfig {
            driver: "mock".to_string(),
            digest_enabled: true,
            digest_min_score: 75,
            ..Default::default()
        };
        config::save(context.db(), &cfg).await.unwrap();

        let digest = send_manual_digest_with_manager(&context, false, &manager)
            .await
            .unwrap();
        assert_eq!(digest.recipient, "user@example.com");
        assert_eq!(digest.match_count, 1);
        assert!(digest.body.contains("Backend Engineer"));
        assert_eq!(sent.lock().unwrap().len(), 1);

        let replies = search_inbox_with_manager(&context, InboxPreset::CompanyReplies, &manager)
            .await
            .unwrap();
        assert_eq!(replies.messages.len(), 1);
        assert_eq!(replies.messages[0].matched_tag.as_deref(), Some("Nordlys"));
    }
}
