//! Automatic reply outcome detection and status syncing:
//!
//! Imports application confirmations before looking up replies to the saved jobs.
//!
//! 1. Finds active saved matches (applied or open) with a company name.
//! 2. Searches the active mail driver's inbox for replies mentioning those companies (skipping
//!    Sent/Drafts/Trash folders, the user's own sent addresses, and already-processed messages).
//! 3. Strips quoted reply history and classifies the reply in Danish or English into one of
//!    JobFinder's application outcomes (`Afslag`, `Samtale`, or `FaaetJob`).
//! 4. Updates the best-matching job's joblog status via `match_service::save_joblog_status_synced`
//!    (preserving `logged` and leaving `synced = false` so the Jobnet extension queues the status
//!    update) and reports each change through JobFinder's notification system.

use std::collections::{HashMap, HashSet};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use sqlx::{Row, SqlitePool};

use super::config;
use super::{InboxQuery, MailDriver, MailError, MailManager, MailMessageSummary};
use crate::context::Context;
use crate::matches::{joblog, match_service};
use crate::notifications::{self, Kind, Notice};
use crate::service_error::ServiceError;

mod confirmations;

const MAX_COMPANIES_PER_SYNC: usize = 20;
const MESSAGES_PER_COMPANY: usize = 8;
const LEGAL_SUFFIXES: [&str; 12] = [
    "aps", "a/s", "i/s", "k/s", "p/s", "ivs", "gmbh", "inc", "ltd", "llc", "ab", "as",
];

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ReplyOutcome {
    Rejected,
    Interview,
    Offer,
}

impl ReplyOutcome {
    pub const fn joblog_status(self) -> &'static str {
        match self {
            ReplyOutcome::Rejected => "Afslag",
            ReplyOutcome::Interview => "Samtale",
            ReplyOutcome::Offer => "FaaetJob",
        }
    }

    pub const fn label(self) -> &'static str {
        match self {
            ReplyOutcome::Rejected => "Afslag",
            ReplyOutcome::Interview => "Samtale",
            ReplyOutcome::Offer => "Fået job",
        }
    }

    const fn rank(self) -> u8 {
        match self {
            ReplyOutcome::Interview => 2,
            ReplyOutcome::Rejected => 3,
            ReplyOutcome::Offer => 4,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReplyUpdate {
    pub match_id: i64,
    pub job_title: String,
    pub company: String,
    pub previous_status: String,
    pub new_status: String,
    pub new_status_label: String,
    pub message_id: String,
    pub sender: String,
    pub subject: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReplySyncReport {
    pub checked_companies: usize,
    pub checked_messages: usize,
    #[serde(default)]
    pub imported_applications: usize,
    pub updates: Vec<ReplyUpdate>,
}

impl ReplySyncReport {
    pub fn summary(&self) -> String {
        let mut summary = if self.updates.is_empty() {
            format!(
                "Checked {} compan{} ({} new message{}): no new application outcomes to mark.",
                self.checked_companies,
                if self.checked_companies == 1 { "y" } else { "ies" },
                self.checked_messages,
                if self.checked_messages == 1 { "" } else { "s" },
            )
        } else {
            let parts: Vec<String> = self
                .updates
                .iter()
                .map(|u| format!("{} ({}) → {}", u.job_title, u.company, u.new_status_label))
                .collect();
            format!(
                "Updated {} match{} from inbox replies: {}",
                self.updates.len(),
                if self.updates.len() == 1 { "" } else { "es" },
                parts.join("; ")
            )
        };
        if self.imported_applications > 0 {
            summary.push_str(&format!(
                " Imported {} application{} from the Inbox.",
                self.imported_applications,
                if self.imported_applications == 1 { "" } else { "s" },
            ));
        }
        summary
    }
}

#[derive(Debug, Clone)]
struct TrackedMatch {
    id: i64,
    job_title: String,
    company: String,
    company_core: String,
    current_status: String,
    logged: bool,
    has_integration: bool,
    created_at: i64,
}

/// Checks the active mail driver's inbox for replies from tracked companies, automatically marks
/// confident outcomes (`Afslag`, `Samtale`, `Fået job`), and reports every update in
/// JobFinder's notifications.
pub async fn sync_replies(context: &Context) -> Result<ReplySyncReport, ServiceError> {
    sync_replies_with_manager(context, &MailManager::with_defaults()).await
}

/// Best-effort variant for background scans: logs errors and never fails the scan.
pub async fn sync_replies_quietly(context: &Context) {
    match sync_replies(context).await {
        Ok(report) if !report.updates.is_empty() || report.imported_applications > 0 => {
            crate::log_line!("mail/replies: {}", report.summary());
        }
        Ok(_) => {}
        Err(err) => {
            // Unsupported (e.g. mailto driver) or missing binary is normal on setups without inbox access.
            crate::log_line!("mail/replies: {}", err.message);
        }
    }
}

pub async fn sync_replies_with_manager(
    context: &Context,
    manager: &MailManager,
) -> Result<ReplySyncReport, ServiceError> {
    let cfg = config::load(context.db()).await?;
    let driver = manager.active_driver(&cfg)?;
    if !driver.capabilities().read_inbox {
        return Err(MailError::Unsupported {
            driver: driver.label().to_string(),
            capability: "reading or searching the inbox",
        }
        .into());
    }

    let own_emails = own_account_emails(driver.as_ref()).await;
    let mut report = ReplySyncReport::default();
    match Box::pin(tokio::time::timeout(
        Duration::from_secs(60),
        confirmations::import(
            context.db(),
            driver.as_ref(),
            &own_emails,
            &mut report.imported_applications,
        ),
    ))
    .await
    {
        Ok(Ok(())) => {}
        Ok(Err(err)) => crate::log_line!("mail/confirmations: {}", err.message),
        Err(_) => crate::log_line!("mail/confirmations: Checking for application confirmations timed out."),
    }
    if report.imported_applications > 0 {
        notifications::tell(
            context,
            Notice {
                kind: Kind::ApplicationReply,
                title: "Applications imported from the Inbox".into(),
                text: format!("{} added to Applied, not on Jobnet yet.", report.imported_applications),
                link: "match".into(),
                pops_up: true,
            },
        )
        .await;
    }

    let candidates = load_candidate_matches(context.db()).await?;
    if candidates.is_empty() {
        return Ok(report);
    }

    // Group candidate matches by normalized company core name, preserving priority order.
    let mut company_queries: Vec<(String, String)> = Vec::new();
    let mut seen_cores = HashSet::new();
    for m in &candidates {
        if m.company_core.len() < 2 {
            continue;
        }
        if seen_cores.insert(m.company_core.clone()) {
            company_queries.push((m.company.clone(), m.company_core.clone()));
            if company_queries.len() >= MAX_COMPANIES_PER_SYNC {
                break;
            }
        }
    }

    report.checked_companies = company_queries.len();
    let mut seen_messages = HashSet::new();
    let mut latest_status_by_match: HashMap<i64, String> =
        candidates.iter().map(|m| (m.id, m.current_status.clone())).collect();

    for (company_name, core) in &company_queries {
        let query_term = if core.len() >= 3 {
            core.clone()
        } else {
            company_name.clone()
        };
        let found = driver
            .search_inbox(&InboxQuery {
                query: Some(query_term),
                limit: MESSAGES_PER_COMPANY,
                ..Default::default()
            })
            .await?;

        for msg in found {
            if is_ignored_mailbox(&msg.mailbox) || is_from_self(&msg.from, &own_emails) {
                continue;
            }
            let dedupe_key = msg.id.trim().to_string();
            if dedupe_key.is_empty() || !seen_messages.insert(dedupe_key.clone()) {
                continue;
            }
            if already_processed(context.db(), &dedupe_key).await? {
                continue;
            }
            report.checked_messages += 1;

            let detail = match driver.read_message(&dedupe_key).await {
                Ok(detail) => detail,
                Err(err) => {
                    crate::log_line!("mail/replies: couldn't read {}: {err}", dedupe_key);
                    continue;
                }
            };

            let reply_text = strip_quoted_reply(&detail.text_body);
            let combined_check = format!("{} {} {}", msg.from, msg.subject, reply_text).to_lowercase();
            if !combined_check.contains(core.as_str()) {
                continue;
            }

            let outcome = if confirmations::is_confirmation(&msg.subject, &reply_text) {
                None
            } else {
                classify_reply(&msg.subject, &reply_text)
            };
            let Some(outcome) = outcome else {
                // Record neutral/receipt emails so we don't re-read them on every scan.
                record_processed(context.db(), &dedupe_key, None, "", "", &msg.from, &msg.subject).await?;
                continue;
            };

            let Some(best_match) = pick_best_match(&candidates, core, &msg.subject, &reply_text) else {
                record_processed(
                    context.db(),
                    &dedupe_key,
                    None,
                    outcome.joblog_status(),
                    "",
                    &msg.from,
                    &msg.subject,
                )
                .await?;
                continue;
            };

            let current = latest_status_by_match
                .get(&best_match.id)
                .cloned()
                .unwrap_or_else(|| best_match.current_status.clone());
            if !should_transition(&current, outcome) {
                record_processed(
                    context.db(),
                    &dedupe_key,
                    Some(best_match.id),
                    outcome.joblog_status(),
                    "",
                    &msg.from,
                    &msg.subject,
                )
                .await?;
                continue;
            }

            let new_status = outcome.joblog_status();
            match_service::save_joblog_status_synced(
                context,
                best_match.id,
                new_status,
                best_match.logged,
                false,
                None,
            )
            .await?;
            latest_status_by_match.insert(best_match.id, new_status.to_string());
            record_processed(
                context.db(),
                &dedupe_key,
                Some(best_match.id),
                new_status,
                new_status,
                &msg.from,
                &msg.subject,
            )
            .await?;

            let update = ReplyUpdate {
                match_id: best_match.id,
                job_title: best_match.job_title.clone(),
                company: best_match.company.clone(),
                previous_status: current,
                new_status: new_status.to_string(),
                new_status_label: outcome.label().to_string(),
                message_id: dedupe_key,
                sender: msg.from.clone(),
                subject: msg.subject.clone(),
            };
            notifications::tell(context, reply_notice(&update)).await;
            report.updates.push(update);
        }
    }

    Ok(report)
}

/// Builds the notification bell & desktop toast notice for an automatic status update.
pub fn reply_notice(update: &ReplyUpdate) -> Notice {
    let title = format!("Marked as {}: {}", update.new_status_label, update.job_title);
    let subject = update.subject.trim();
    let sender = short_sender(&update.sender);
    let text = if subject.is_empty() {
        format!("{} · Reply from {sender}", update.company)
    } else {
        format!("{} · {sender}: {subject}", update.company)
    };
    Notice {
        kind: Kind::ApplicationReply,
        title,
        text,
        link: format!("match/{}", update.match_id),
        pops_up: true,
    }
}

/// High-precision Danish + English classifier for recruiter/employer replies.
/// Checks Offer -> Rejection -> Interview in order so negative interview sentences like
/// "vi kan desværre ikke indkalde dig til samtale" are always classified as Rejected.
pub fn classify_reply(subject: &str, body: &str) -> Option<ReplyOutcome> {
    let text = format!("{}\n{}", subject, body).to_lowercase();
    let compact: String = text.split_whitespace().collect::<Vec<_>>().join(" ");

    // 1. Job offer
    const OFFER_PHRASES: [&str; 12] = [
        "tilbyde dig stillingen",
        "tilbyde dig jobbet",
        "jobtilbud",
        "ansættelseskontrakt",
        "velkommen på holdet",
        "velkommen til holdet",
        "pleased to offer you",
        "delighted to offer you",
        "happy to offer you",
        "formal job offer",
        "offer of employment",
        "employment contract",
    ];
    if OFFER_PHRASES.iter().any(|p| compact.contains(p)) {
        return Some(ReplyOutcome::Offer);
    }

    // 2. Rejection (Danish & English)
    const STRONG_REJECTION_PHRASES: [&str; 31] = [
        "valgt at gå videre med andre",
        "gå videre med andre kandidater",
        "gå videre med en anden",
        "gået videre med andre",
        "gået videre med en anden",
        "ikke gå videre med din ansøgning",
        "ikke gået videre med din ansøgning",
        "ikke at gå videre med",
        "ikke blevet udvalgt",
        "ikke valgt dig",
        "stillingen er besat",
        "stillingen er nu besat",
        "besat til anden side",
        "kan desværre ikke tilbyde",
        "må vi desværre meddele",
        "må desværre meddele",
        "vi må desværre",
        "afslag på din ansøgning",
        "ikke kalde dig til samtale",
        "ikke indkalde dig til samtale",
        "ikke invitere dig til samtale",
        "held og lykke med din videre",
        "held og lykke med jobsøgningen",
        "held og lykke fremover",
        "pøj pøj med",
        "decided to move forward with other",
        "moving forward with other candidates",
        "pursue other candidates",
        "not moving forward with your application",
        "will not be moving forward",
        "regret to inform you",
    ];
    if STRONG_REJECTION_PHRASES.iter().any(|p| compact.contains(p)) {
        return Some(ReplyOutcome::Rejected);
    }

    const ENGLISH_REJECTION_EXTRA: [&str; 8] = [
        "not to proceed with your application",
        "will not be proceeding",
        "not been selected",
        "position has been filled",
        "role has been filled",
        "best of luck in your job search",
        "best of luck with your job search",
        "wish you all the best in your future",
    ];
    if ENGLISH_REJECTION_EXTRA.iter().any(|p| compact.contains(p)) {
        return Some(ReplyOutcome::Rejected);
    }

    // Contextual Danish/English rejection ("desværre" / "unfortunately" paired with outcome language)
    let has_desvaerre = compact.contains("desværre");
    let da_reject_context = [
        "gå videre",
        "gået videre",
        "andre kandidater",
        "anden kandidat",
        "besat",
        "afslag",
        "ikke det rette match",
        "ikke et match",
        "anden profil",
        "andre profiler",
        "kan vi ikke",
        "må vi",
        "held og lykke",
        "jobsøgning",
        "fremtidige",
        "samtale",
    ];
    if has_desvaerre && da_reject_context.iter().any(|c| compact.contains(c)) {
        return Some(ReplyOutcome::Rejected);
    }

    let has_unfortunately = compact.contains("unfortunately");
    let en_reject_context = [
        "other candidates",
        "another candidate",
        "not move forward",
        "won't be moving",
        "unable to offer",
        "unable to move",
        "filled",
        "not a fit",
        "not the right fit",
        "best of luck",
        "wish you",
        "interview",
    ];
    if has_unfortunately && en_reject_context.iter().any(|c| compact.contains(c)) {
        return Some(ReplyOutcome::Rejected);
    }

    // 3. Interview invitation (only reached if NOT rejected)
    const INTERVIEW_PHRASES: [&str; 22] = [
        "indkalde dig til samtale",
        "indkalde dig til en samtale",
        "invitere dig til samtale",
        "invitere dig til en samtale",
        "kalde dig til samtale",
        "booke en samtale",
        "første samtale",
        "jobsamtale",
        "gerne mødes med dig",
        "gerne tale med dig om stillingen",
        "har lyst til en snak",
        "en uforpligtende snak",
        "invite you to an interview",
        "invite you for an interview",
        "invite you to interview",
        "schedule an interview",
        "schedule a call",
        "like to interview you",
        "move you to the next stage",
        "technical interview",
        "first-round interview",
        "book a time for an interview",
    ];
    if INTERVIEW_PHRASES.iter().any(|p| compact.contains(p)) {
        return Some(ReplyOutcome::Interview);
    }

    None
}

/// Strips quoted reply blocks so text from the user's own original email doesn't bias detection.
pub fn strip_quoted_reply(body: &str) -> String {
    let mut kept = Vec::new();
    for line in body.lines() {
        let trimmed = line.trim();
        let lower = trimmed.to_lowercase();
        if trimmed.starts_with('>') {
            continue;
        }
        if lower.starts_with("-----original message-----")
            || lower.starts_with("fra:")
            || lower.starts_with("from:")
            || (lower.starts_with("on ") && lower.ends_with("wrote:"))
            || (lower.starts_with("den ") && lower.ends_with("skrev:"))
            || (lower.starts_with("den ") && lower.contains(" skrev ") && lower.ends_with(':'))
        {
            break;
        }
        kept.push(line);
    }
    kept.join("\n")
}

/// Strips common legal suffixes ("Mobilplan ApS" -> "mobilplan") for reliable sender/domain match.
pub fn company_core(company: &str) -> String {
    let tokens: Vec<String> = company
        .split(|c: char| !c.is_alphanumeric() && c != '/' && c != '-')
        .map(|t| t.trim().to_lowercase())
        .filter(|t| !t.is_empty() && !LEGAL_SUFFIXES.contains(&t.as_str()))
        .collect();
    if tokens.is_empty() {
        company.trim().to_lowercase()
    } else {
        tokens.join(" ")
    }
}

fn should_transition(current_status: &str, outcome: ReplyOutcome) -> bool {
    let current_rank = match current_status {
        "FaaetJob" => 4,
        "Afslag" => 3,
        "Samtale" => 2,
        "Soegt" => 1,
        _ => 0,
    };
    if current_status == outcome.joblog_status() {
        return false;
    }
    // Never overwrite a terminal outcome (Afslag/FaaetJob) with an earlier stage like Samtale.
    outcome.rank() > current_rank
}

fn pick_best_match<'a>(
    candidates: &'a [TrackedMatch],
    core: &str,
    subject: &str,
    body: &str,
) -> Option<&'a TrackedMatch> {
    let subject_lower = subject.to_lowercase();
    let body_lower = body.to_lowercase();
    candidates.iter().filter(|m| m.company_core == core).max_by_key(|m| {
        let title_words: Vec<String> = m
            .job_title
            .split(|c: char| !c.is_alphanumeric())
            .map(|w| w.to_lowercase())
            .filter(|w| w.len() >= 3)
            .collect();
        let subject_hits = title_words
            .iter()
            .filter(|w| subject_lower.contains(w.as_str()))
            .count() as i64;
        let body_hits = title_words.iter().filter(|w| body_lower.contains(w.as_str())).count() as i64;
        let applied_bonus = if m.has_integration && m.current_status != "IkkeSoegt" {
            100
        } else {
            0
        };
        (applied_bonus + subject_hits * 20 + body_hits * 5, m.created_at)
    })
}

fn is_ignored_mailbox(mailbox: &str) -> bool {
    let lower = mailbox.to_lowercase();
    [
        "sent",
        "sendt",
        "draft",
        "kladde",
        "trash",
        "papirkurv",
        "junk",
        "spam",
        "deleted",
    ]
    .iter()
    .any(|folder| lower.contains(folder))
}

fn is_from_self(from: &str, own_emails: &[String]) -> bool {
    let lower = from.to_lowercase();
    own_emails
        .iter()
        .any(|own| !own.is_empty() && lower.contains(own.as_str()))
}

fn short_sender(raw: &str) -> String {
    let trimmed = raw.trim();
    if let Some((name, _)) = trimmed.split_once('<') {
        let clean = name.trim().trim_matches('"');
        if !clean.is_empty() {
            return clean.to_string();
        }
    }
    trimmed.to_string()
}

async fn own_account_emails(driver: &dyn MailDriver) -> Vec<String> {
    if !driver.capabilities().accounts {
        return Vec::new();
    }
    driver
        .accounts()
        .await
        .unwrap_or_default()
        .into_iter()
        .map(|acc| acc.email.trim().to_lowercase())
        .filter(|email| !email.is_empty())
        .collect()
}

async fn load_candidate_matches(db: &SqlitePool) -> Result<Vec<TrackedMatch>, ServiceError> {
    let rows = sqlx::query(
        "SELECT m.id, m.job_title, m.company, m.created_at,
                mi.status AS integration_status,
                mi.logged_at AS logged_at
         FROM matches m
         LEFT JOIN match_integrations mi
           ON mi.match_id = m.id AND mi.integration = 'jobnet_joblog'
         WHERE TRIM(m.company) <> ''
           AND (mi.status IS NOT NULL OR m.rejected_at IS NULL)
           AND COALESCE(mi.status, '') NOT IN ('Afslag', 'FaaetJob')
         ORDER BY
           CASE WHEN mi.status IN ('Soegt', 'Samtale') THEN 0 ELSE 1 END,
           m.created_at DESC
         LIMIT 100",
    )
    .fetch_all(db)
    .await
    .map_err(|e| ServiceError::internal("mail/replies", format!("Couldn't query tracked matches: {e}")))?;

    Ok(rows
        .into_iter()
        .map(|row| {
            let company: String = row.try_get("company").unwrap_or_default();
            let integration_status: Option<String> = row.try_get("integration_status").unwrap_or(None);
            let logged_at: Option<i64> = row.try_get("logged_at").unwrap_or(None);
            let has_integration = integration_status.is_some();
            let current_status = integration_status.unwrap_or_else(|| joblog::SEARCH_STATUSES[0].0.to_string());
            TrackedMatch {
                id: row.try_get("id").unwrap_or(0),
                job_title: row.try_get("job_title").unwrap_or_default(),
                company_core: company_core(&company),
                company,
                current_status,
                logged: logged_at.is_some(),
                has_integration,
                created_at: row.try_get("created_at").unwrap_or(0),
            }
        })
        .collect())
}

async fn already_processed(db: &SqlitePool, message_id: &str) -> Result<bool, ServiceError> {
    let found: Option<i64> = sqlx::query_scalar("SELECT 1 FROM mail_processed_replies WHERE message_id = ?1")
        .bind(message_id)
        .fetch_optional(db)
        .await
        .map_err(|e| ServiceError::internal("mail/replies", format!("Couldn't check processed replies: {e}")))?;
    Ok(found.is_some())
}

async fn record_processed(
    db: &SqlitePool,
    message_id: &str,
    match_id: Option<i64>,
    detected_status: &str,
    applied_status: &str,
    sender: &str,
    subject: &str,
) -> Result<(), ServiceError> {
    let now = chrono::Utc::now().timestamp();
    sqlx::query(
        "INSERT OR REPLACE INTO mail_processed_replies
             (message_id, match_id, detected_status, applied_status, sender, subject, processed_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
    )
    .bind(message_id)
    .bind(match_id)
    .bind(detected_status)
    .bind(applied_status)
    .bind(sender)
    .bind(subject)
    .bind(now)
    .execute(db)
    .await
    .map_err(|e| ServiceError::internal("mail/replies", format!("Couldn't record processed reply: {e}")))?;
    Ok(())
}

/// Ensures `MailMessageSummary` stays used when tests construct fixtures.
#[allow(dead_code)]
fn _summary_check(_: &MailMessageSummary) {}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::*;
    use crate::account::key_vault::KeyVault;
    use crate::mail::{
        BoxFuture, DriverCapabilities, DriverDescriptor, DriverStatus, MailAccount, MailConfig, MailMessageDetail,
    };
    use crate::notifications::notification_model;
    use crate::taxonomy::Taxonomy;

    #[test]
    fn classifies_danish_and_english_rejections_interviews_and_offers() {
        assert_eq!(
            classify_reply(
                "Re: Solution Architect",
                "Hej Jonas, tak for din ansøgning. Vi har desværre valgt at gå videre med andre kandidater. Held og lykke fremover."
            ),
            Some(ReplyOutcome::Rejected)
        );
        // Rejection mentioning "samtale" must still classify as Rejected, never Interview.
        assert_eq!(
            classify_reply(
                "Vedr. din ansøgning",
                "Vi kan desværre ikke indkalde dig til samtale denne gang."
            ),
            Some(ReplyOutcome::Rejected)
        );
        assert_eq!(
            classify_reply(
                "Invitation til samtale",
                "Hej Jonas, vi vil meget gerne invitere dig til en samtale på tirsdag."
            ),
            Some(ReplyOutcome::Interview)
        );
        assert_eq!(
            classify_reply(
                "Application update",
                "Unfortunately we will not be moving forward with your application at this time."
            ),
            Some(ReplyOutcome::Rejected)
        );
        assert_eq!(
            classify_reply("Jobtilbud", "Vi vil meget gerne tilbyde dig stillingen som udvikler."),
            Some(ReplyOutcome::Offer)
        );
        // Plain receipt confirmation should not trigger any status change.
        assert_eq!(
            classify_reply(
                "Tak for din ansøgning",
                "Vi har modtaget din ansøgning og vender tilbage hurtigst muligt."
            ),
            None
        );
    }

    #[test]
    fn strips_quoted_reply_before_classification() {
        let body = "Tak for din mail, vi kigger på den.\n\nDen 7. dec. 2026 skrev Jonas:\n> Jeg har desværre ikke erfaring med SAP.";
        assert_eq!(classify_reply("Re: Ansøgning", &strip_quoted_reply(body)), None);
    }

    #[test]
    fn normalizes_company_core_names() {
        assert_eq!(company_core("Mobilplan ApS"), "mobilplan");
        assert_eq!(company_core("Visma e-conomic A/S"), "visma e-conomic");
    }

    struct FakeInboxDriver;

    fn confirmation(already_applied: bool) -> MailMessageDetail {
        let (id, employer, body) = if already_applied {
            ("cache:81", "Mobilplan ApS", "https://www.jobindex.dk/vis-job/h123")
        } else {
            ("cache:80", "Øresund Data", "Stilling: Backendudvikler")
        };
        MailMessageDetail {
            summary: MailMessageSummary {
                id: id.into(),
                message_id: format!("<{id}@example.invalid>"),
                account_id: "1".into(),
                account_name: "Main".into(),
                mailbox: "Inbox".into(),
                from: "receipt@example.invalid".into(),
                to: "jonas@example.com".into(),
                subject: format!("Din ansøgning er blevet sendt til {employer}"),
                date: "2026-12-07T10:00:00Z".into(),
                read: false,
                starred: false,
                has_attachment: false,
                matched_tag: None,
            },
            text_body: body.into(),
            text_source: "plain".into(),
            html_body: String::new(),
        }
    }

    impl MailDriver for FakeInboxDriver {
        fn id(&self) -> &str {
            "fake"
        }
        fn label(&self) -> &str {
            "Fake"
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
                    driver_id: "fake".to_string(),
                    driver_label: "Fake".to_string(),
                    available: true,
                    summary: "ok".to_string(),
                    capabilities: self.capabilities(),
                    accounts: Vec::new(),
                })
            })
        }
        fn accounts(&self) -> BoxFuture<'_, Result<Vec<MailAccount>, MailError>> {
            Box::pin(async {
                Ok(vec![MailAccount {
                    id: "1".to_string(),
                    name: "Main".to_string(),
                    email: "jonas@example.com".to_string(),
                    is_default: true,
                }])
            })
        }
        fn search_inbox(&self, query: &InboxQuery) -> BoxFuture<'_, Result<Vec<MailMessageSummary>, MailError>> {
            let q = query.query.clone().unwrap_or_default().to_lowercase();
            let mailbox = query.mailbox.clone();
            Box::pin(async move {
                if q.contains("sendt til") && mailbox.as_deref() == Some("INBOX") {
                    Ok(vec![confirmation(false).summary, confirmation(true).summary])
                } else if q.contains("mobilplan") {
                    Ok(vec![MailMessageSummary {
                        id: "cache:79".to_string(),
                        message_id: String::new(),
                        account_id: "1".to_string(),
                        account_name: "Main".to_string(),
                        mailbox: "Inbox".to_string(),
                        from: "Torben Lajer <tla@mobilplan.nu>".to_string(),
                        to: "jonas@example.com".to_string(),
                        subject: "Re: Solution Architect".to_string(),
                        date: "2026-12-07T14:00:00Z".to_string(),
                        read: false,
                        starred: false,
                        has_attachment: false,
                        matched_tag: None,
                    }])
                } else {
                    Ok(Vec::new())
                }
            })
        }
        fn read_message(&self, id: &str) -> BoxFuture<'_, Result<MailMessageDetail, MailError>> {
            let id = id.to_string();
            Box::pin(async move {
                if matches!(id.as_str(), "cache:80" | "cache:81") {
                    return Ok(confirmation(id == "cache:81"));
                }
                Ok(MailMessageDetail {
                    summary: MailMessageSummary {
                        id,
                        message_id: String::new(),
                        account_id: "1".to_string(),
                        account_name: "Main".to_string(),
                        mailbox: "Inbox".to_string(),
                        from: "Torben Lajer <tla@mobilplan.nu>".to_string(),
                        to: "jonas@example.com".to_string(),
                        subject: "Re: Solution Architect".to_string(),
                        date: "2026-12-07T14:00:00Z".to_string(),
                        read: true,
                        starred: false,
                        has_attachment: false,
                        matched_tag: None,
                    },
                    text_body: "Hej Jonas, tak for din ansøgning. Vi må desværre meddele, at vi har valgt at gå videre med andre kandidater.".to_string(),
                    text_source: "plain".to_string(),
                    html_body: String::new(),
                })
            })
        }
    }

    #[tokio::test]
    async fn sync_imports_confirmations_and_marks_rejections_once() {
        let pool = crate::db::open_in_memory().await.unwrap();
        let context = Context::new(pool, Arc::new(Taxonomy::load()), KeyVault::with_key_in_memory());

        let match_id: i64 = sqlx::query_scalar(
            "INSERT INTO matches (job_title, company, job_url, job_text, score, points, max_points, tag, created_at)
             VALUES ('Solution Architect', 'Mobilplan ApS', 'https://www.jobindex.dk/jobannonce/h123', 'Arch', 0.85, 85, 100, 'top', 1765100000)
             RETURNING id",
        )
        .fetch_one(context.db())
        .await
        .unwrap();

        // Mark as applied & logged in Jobnet first.
        match_service::save_joblog_status_synced(&context, match_id, "Soegt", true, true, Some("ext-1"))
            .await
            .unwrap();

        let mut manager = MailManager::with_defaults();
        manager.extend(
            DriverDescriptor {
                id: "fake".to_string(),
                label: "Fake".to_string(),
                description: "Fake".to_string(),
                capabilities: FakeInboxDriver.capabilities(),
            },
            |_| Ok(Box::new(FakeInboxDriver)),
        );
        config::save(
            context.db(),
            &MailConfig {
                driver: "fake".to_string(),
                ..Default::default()
            },
        )
        .await
        .unwrap();

        let first = sync_replies_with_manager(&context, &manager).await.unwrap();
        assert_eq!(first.imported_applications, 1);
        assert_eq!(first.updates.len(), 1);
        assert_eq!(first.updates[0].match_id, match_id);
        assert_eq!(first.updates[0].new_status, "Afslag");

        // Verify joblog status updated to Afslag and marked unsynced so Jobnet extension picks it up.
        let panel = match_service::joblog_panel(&context, match_id).await.unwrap();
        assert!(panel.logged.checked);
        let status: String = sqlx::query_scalar(
            "SELECT status FROM match_integrations WHERE match_id = ?1 AND integration = 'jobnet_joblog'",
        )
        .bind(match_id)
        .fetch_one(context.db())
        .await
        .unwrap();
        let logged_status: Option<String> = sqlx::query_scalar(
            "SELECT logged_status FROM match_integrations WHERE match_id = ?1 AND integration = 'jobnet_joblog'",
        )
        .bind(match_id)
        .fetch_one(context.db())
        .await
        .unwrap();
        assert_eq!(status, "Afslag");
        assert_eq!(logged_status.as_deref(), Some("Soegt"));

        // Verify notification was raised with ApplicationReply kind and deep link to match.
        let notices = notification_model::newest(context.db()).await.unwrap();
        assert_eq!(notices.len(), 2);
        assert_eq!(notices[0].kind, Some(Kind::ApplicationReply));
        assert_eq!(notices[0].link, format!("match/{match_id}"));
        assert!(notices[0].title.contains("Afslag"));

        // Running sync a second time must be idempotent (no duplicate updates or notifications).
        let second = sync_replies_with_manager(&context, &manager).await.unwrap();
        assert_eq!(second.imported_applications, 0);
        assert!(second.updates.is_empty());
        assert_eq!(notification_model::newest(context.db()).await.unwrap().len(), 2);
        let pending = crate::matches::match_model::best_first(context.db(), 10, "", "not_joblogged")
            .await
            .unwrap();
        assert_eq!(pending.rows.len(), 1);
        assert_eq!(pending.rows[0].job_title, "Backendudvikler");
    }
}
