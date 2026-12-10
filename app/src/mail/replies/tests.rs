use std::sync::Arc;

use super::*;
use crate::account::key_vault::KeyVault;
use crate::mail::{
    BoxFuture, DriverCapabilities, DriverDescriptor, DriverStatus, MailAccount, MailConfig, MailMessageDetail,
    MailMessageSummary,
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

#[test]
fn recognizes_english_submission_receipts() {
    for subject in [
        "Application sent to Northstar Labs",
        "Your job application was successfully sent to Northstar Labs",
        "Your application for the role of Engineer has been submitted to Northstar Labs",
        "You have successfully applied for the role of Engineer at Northstar Labs",
        "You applied to Northstar Labs",
    ] {
        assert!(confirmations::is_confirmation(subject, ""), "{subject}");
    }
    assert!(!confirmations::is_confirmation(
        "Re: Your application was sent to Northstar Labs",
        "Unfortunately we are moving forward with another candidate.",
    ));
    assert!(!confirmations::is_confirmation(
        "Your application will be sent to Northstar Labs",
        "",
    ));
}

struct FakeInboxDriver;

fn confirmation_receipt(id: &str) -> MailMessageDetail {
    let (subject, body) = match id {
        "cache:80" => (
            "Din ansøgning er blevet sendt til Øresund Data",
            "Stilling: Backendudvikler",
        ),
        "cache:81" => (
            "Din ansøgning er blevet sendt til Mobilplan ApS",
            "https://www.jobindex.dk/vis-job/h123",
        ),
        "cache:82" => (
            "Application confirmation",
            "Your application was submitted to Northstar Labs.\nJob title: Backend Engineer",
        ),
        _ => panic!("unexpected receipt fixture: {id}"),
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
            subject: subject.into(),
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
                Ok(vec![
                    confirmation_receipt("cache:80").summary,
                    confirmation_receipt("cache:81").summary,
                ])
            } else if q.contains("submitted to") && mailbox.as_deref() == Some("INBOX") {
                Ok(vec![confirmation_receipt("cache:82").summary])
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
            if matches!(id.as_str(), "cache:80" | "cache:81" | "cache:82") {
                return Ok(confirmation_receipt(&id));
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
    assert_eq!(first.imported_applications, 2);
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
    assert_eq!(pending.rows.len(), 2);
    assert!(pending.rows.iter().any(|row| row.job_title == "Backendudvikler"));
    assert!(
        pending
            .rows
            .iter()
            .any(|row| row.job_title == "Backend Engineer" && row.company == "Northstar Labs")
    );
}
