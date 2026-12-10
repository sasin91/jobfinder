//! Default OS fallback mail driver using standard `mailto:` links.
//!
//! `mailto:` works everywhere with zero setup, though it cannot attach PDFs, search the inbox,
//! or send background digests.

use std::sync::Arc;

use serde_json::Value;

use crate::mail::{
    BoxFuture, DraftOutcome, DriverCapabilities, DriverDescriptor, DriverStatus, MailDriver, MailError, MailManager,
    OutgoingMessage,
};
use crate::matches::application_delivery;

pub const ID: &str = "mailto";
pub const LABEL: &str = "Default email app (mailto)";

type UriOpener = Arc<dyn Fn(&str) -> Result<(), String> + Send + Sync>;

pub fn capabilities() -> DriverCapabilities {
    DriverCapabilities {
        create_draft: true,
        attachments: false,
        send: false,
        read_inbox: false,
        accounts: false,
    }
}

pub fn descriptor() -> DriverDescriptor {
    DriverDescriptor {
        id: ID.to_string(),
        label: LABEL.to_string(),
        description: "Opens your system's default email app with To and Subject filled in. PDFs are attached manually."
            .to_string(),
        capabilities: capabilities(),
    }
}

pub fn register(manager: &mut MailManager) {
    manager.extend(descriptor(), |options| {
        Ok(Box::new(MailtoDriver::from_options(options)))
    });
}

pub struct MailtoDriver {
    opener: UriOpener,
}

impl MailtoDriver {
    pub fn new() -> Self {
        Self {
            opener: Arc::new(|uri| {
                webbrowser::open(uri).map_err(|e| format!("Your email app couldn't be opened: {e}"))
            }),
        }
    }

    pub fn from_options(_options: &Value) -> Self {
        Self::new()
    }

    #[cfg(test)]
    pub fn with_opener<F>(opener: F) -> Self
    where
        F: Fn(&str) -> Result<(), String> + Send + Sync + 'static,
    {
        Self {
            opener: Arc::new(opener),
        }
    }
}

impl Default for MailtoDriver {
    fn default() -> Self {
        Self::new()
    }
}

impl MailDriver for MailtoDriver {
    fn id(&self) -> &str {
        ID
    }

    fn label(&self) -> &str {
        LABEL
    }

    fn capabilities(&self) -> DriverCapabilities {
        capabilities()
    }

    fn health_check(&self) -> BoxFuture<'_, Result<DriverStatus, MailError>> {
        Box::pin(async {
            Ok(DriverStatus {
                driver_id: ID.to_string(),
                driver_label: LABEL.to_string(),
                available: true,
                summary: "Ready. Opens mailto: links in your default email app.".to_string(),
                capabilities: capabilities(),
                accounts: Vec::new(),
            })
        })
    }

    fn create_draft(&self, message: &OutgoingMessage) -> BoxFuture<'_, Result<DraftOutcome, MailError>> {
        let to = message
            .to
            .iter()
            .map(|addr| addr.trim())
            .filter(|addr| !addr.is_empty())
            .collect::<Vec<_>>()
            .join(",");
        let subject = message.subject.trim().to_string();
        let dry_run = message.dry_run;
        let opener = Arc::clone(&self.opener);

        Box::pin(async move {
            if to.is_empty() {
                return Err(MailError::InvalidInput(
                    "Enter a recipient email address first.".to_string(),
                ));
            }
            let uri = application_delivery::mailto(&to, &subject);
            if !dry_run {
                opener(&uri).map_err(MailError::Failed)?;
            }
            let summary = if dry_run {
                format!("Validated mailto link for {to}.")
            } else {
                "Opened your default email app. An email link can't carry files: attach the PDFs there.".to_string()
            };
            Ok(DraftOutcome {
                driver: ID.to_string(),
                draft_id: None,
                attachments: 0,
                summary,
                opened_uri: Some(uri),
            })
        })
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use super::*;

    #[tokio::test]
    async fn mailto_driver_builds_and_opens_uri() {
        let opened = Arc::new(Mutex::new(Vec::<String>::new()));
        let sink = Arc::clone(&opened);
        let driver = MailtoDriver::with_opener(move |uri| {
            sink.lock().unwrap().push(uri.to_string());
            Ok(())
        });

        let outcome = driver
            .create_draft(&OutgoingMessage {
                to: vec!["jobs@firma.dk".to_string()],
                subject: "Backend 2026".to_string(),
                ..Default::default()
            })
            .await
            .unwrap();

        assert_eq!(outcome.driver, ID);
        assert_eq!(outcome.attachments, 0);
        assert_eq!(
            outcome.opened_uri.as_deref(),
            Some("mailto:jobs@firma.dk?subject=Backend%202026")
        );
        assert_eq!(opened.lock().unwrap().len(), 1);
    }

    #[tokio::test]
    async fn mailto_driver_rejects_empty_recipient() {
        let driver = MailtoDriver::with_opener(|_| Ok(()));
        let err = driver.create_draft(&OutgoingMessage::default()).await.unwrap_err();
        assert!(matches!(err, MailError::InvalidInput(_)));
    }
}
