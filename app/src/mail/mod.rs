//! Driver-based email integration inspired by Laravel's MailManager:
//!
//! - `MailDriver` defines a uniform contract for creating drafts (with attachments), sending
//!   self-digests, listing accounts, and reading/searching an inbox.
//! - `DriverCapabilities` declares what each driver supports so the UI and workflows adapt cleanly
//!   without hardcoding driver names.
//! - `MailManager` resolves the configured driver (`auto`, `tidemail`, `mailto`, or any custom
//!   driver registered via `MailManager::extend`).
//!
//! Built-in drivers:
//! - `tidemail`: integrates with TideMail's versioned CLI JSON API (drafts with PDFs attached,
//!   account discovery, cached inbox search/read, and self-digests).
//! - `mailto`: zero-config OS fallback opening `mailto:` links in the default email client.

pub mod config;
pub mod drivers;
pub mod replies;
pub mod service;

use std::fmt;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

use indexmap::IndexMap;
use serde::{Deserialize, Serialize};
use serde_json::Value;

pub use config::{AUTO_DRIVER, DEFAULT_DIGEST_MIN_SCORE, MailConfig};

use crate::service_error::{ErrorKind, ServiceError};

pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// What operations a given mail driver supports.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct DriverCapabilities {
    /// Can create or open an editable email draft.
    pub create_draft: bool,
    /// Can attach binary files (such as application & résumé PDFs) to a draft.
    pub attachments: bool,
    /// Can deliver an email programmatically (used for user-enabled self-digests).
    pub send: bool,
    /// Can search and read inbox messages for replies and job alerts.
    pub read_inbox: bool,
    /// Can enumerate configured email accounts.
    pub accounts: bool,
}

impl DriverCapabilities {
    pub fn summary_labels(self) -> Vec<&'static str> {
        let mut out = Vec::new();
        if self.create_draft && self.attachments {
            out.push("Drafts with PDFs");
        } else if self.create_draft {
            out.push("Mailto links");
        }
        if self.read_inbox {
            out.push("Inbox search");
        }
        if self.send {
            out.push("Match digests");
        }
        out
    }
}

/// Static metadata for a registered mail driver (used by Settings UI & CLI).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DriverDescriptor {
    pub id: String,
    pub label: String,
    pub description: String,
    pub capabilities: DriverCapabilities,
}

/// Live health status of a configured mail driver.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DriverStatus {
    pub driver_id: String,
    pub driver_label: String,
    pub available: bool,
    pub summary: String,
    pub capabilities: DriverCapabilities,
    pub accounts: Vec<MailAccount>,
}

/// One configured email account reported by a driver.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MailAccount {
    pub id: String,
    pub name: String,
    pub email: String,
    pub is_default: bool,
}

impl MailAccount {
    pub fn display_label(&self) -> String {
        if self.name.trim().is_empty() || self.name.eq_ignore_ascii_case(&self.email) {
            self.email.clone()
        } else {
            format!("{} <{}>", self.name, self.email)
        }
    }
}

/// A binary attachment (e.g., application PDF or tailored résumé PDF).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Attachment {
    pub filename: String,
    pub content_type: String,
    pub bytes: Vec<u8>,
}

/// A message prepared for drafting or sending via a driver.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct OutgoingMessage {
    /// Optional driver-specific account ID or name; `None` uses the driver's default account.
    pub account: Option<String>,
    pub to: Vec<String>,
    pub subject: String,
    pub body: String,
    pub attachments: Vec<Attachment>,
    /// Validate without saving or sending when supported.
    pub dry_run: bool,
}

/// Result of creating an email draft.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DraftOutcome {
    pub driver: String,
    pub draft_id: Option<String>,
    pub attachments: usize,
    pub summary: String,
    pub opened_uri: Option<String>,
}

/// Result of sending a message (e.g., a match digest to yourself).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SendOutcome {
    pub driver: String,
    pub message_id: Option<String>,
    pub state: String,
    pub summary: String,
}

/// Query parameters for searching or listing inbox messages.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct InboxQuery {
    pub account: Option<String>,
    pub query: Option<String>,
    pub mailbox: Option<String>,
    pub offset: usize,
    /// Inclusive local date (`YYYY-MM-DD`).
    pub since: Option<String>,
    pub unread_only: bool,
    pub limit: usize,
}

/// Metadata summary for an inbox message.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MailMessageSummary {
    pub id: String,
    /// The original Message-ID, when supplied by the adapter.
    #[serde(skip)]
    pub message_id: String,
    pub account_id: String,
    pub account_name: String,
    pub mailbox: String,
    pub from: String,
    pub to: String,
    pub subject: String,
    pub date: String,
    pub read: bool,
    pub starred: bool,
    pub has_attachment: bool,
    /// Optional JobFinder tag explaining why this message matched (e.g. a company name or "Job alert").
    #[serde(default)]
    pub matched_tag: Option<String>,
}

/// Full readable content for a single email message.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MailMessageDetail {
    pub summary: MailMessageSummary,
    pub text_body: String,
    pub text_source: String,
    #[serde(skip)]
    pub html_body: String,
}

/// Structured error returned by mail drivers and the mail manager.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MailError {
    UnknownDriver(String),
    NotAvailable(String),
    Unsupported { driver: String, capability: &'static str },
    InvalidInput(String),
    Failed(String),
}

impl fmt::Display for MailError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            MailError::UnknownDriver(name) => write!(f, "Unknown email driver \"{name}\"."),
            MailError::NotAvailable(why) => write!(f, "{why}"),
            MailError::Unsupported { driver, capability } => {
                write!(f, "The \"{driver}\" email driver does not support {capability}.")
            }
            MailError::InvalidInput(why) => write!(f, "{why}"),
            MailError::Failed(why) => write!(f, "{why}"),
        }
    }
}

impl std::error::Error for MailError {}

impl From<MailError> for ServiceError {
    fn from(error: MailError) -> Self {
        let kind = match &error {
            MailError::InvalidInput(_) | MailError::UnknownDriver(_) => ErrorKind::Invalid,
            MailError::NotAvailable(_) | MailError::Unsupported { .. } => ErrorKind::Failed,
            MailError::Failed(_) => ErrorKind::Failed,
        };
        ServiceError::new(kind, error.to_string())
    }
}

/// Laravel-style Mail driver contract. Implement this trait and register a factory with
/// `MailManager::extend` to add a new email backend (SMTP, EML, IMAP, JMAP, Gmail, etc.).
pub trait MailDriver: Send + Sync {
    fn id(&self) -> &str;
    fn label(&self) -> &str;
    fn capabilities(&self) -> DriverCapabilities;

    fn health_check(&self) -> BoxFuture<'_, Result<DriverStatus, MailError>>;

    fn accounts(&self) -> BoxFuture<'_, Result<Vec<MailAccount>, MailError>> {
        let driver = self.id().to_string();
        Box::pin(async move {
            Err(MailError::Unsupported {
                driver,
                capability: "listing accounts",
            })
        })
    }

    fn create_draft(&self, _message: &OutgoingMessage) -> BoxFuture<'_, Result<DraftOutcome, MailError>> {
        let driver = self.id().to_string();
        Box::pin(async move {
            Err(MailError::Unsupported {
                driver,
                capability: "creating drafts",
            })
        })
    }

    fn send(&self, _message: &OutgoingMessage) -> BoxFuture<'_, Result<SendOutcome, MailError>> {
        let driver = self.id().to_string();
        Box::pin(async move {
            Err(MailError::Unsupported {
                driver,
                capability: "sending mail",
            })
        })
    }

    fn search_inbox(&self, _query: &InboxQuery) -> BoxFuture<'_, Result<Vec<MailMessageSummary>, MailError>> {
        let driver = self.id().to_string();
        Box::pin(async move {
            Err(MailError::Unsupported {
                driver,
                capability: "reading or searching the inbox",
            })
        })
    }

    fn read_message(&self, _id: &str) -> BoxFuture<'_, Result<MailMessageDetail, MailError>> {
        let driver = self.id().to_string();
        Box::pin(async move {
            Err(MailError::Unsupported {
                driver,
                capability: "reading messages",
            })
        })
    }
}

/// Factory closure that builds a configured `MailDriver` from its JSON options block.
pub type DriverFactory = Arc<dyn Fn(&Value) -> Result<Box<dyn MailDriver>, MailError> + Send + Sync>;

#[derive(Clone)]
struct RegisteredDriver {
    descriptor: DriverDescriptor,
    factory: DriverFactory,
}

/// Laravel-style manager that owns driver registrations and resolves the active driver from
/// `MailConfig`.
#[derive(Clone, Default)]
pub struct MailManager {
    drivers: IndexMap<String, RegisteredDriver>,
}

impl MailManager {
    /// Manager preloaded with JobFinder's built-in drivers (`tidemail` and `mailto`).
    pub fn with_defaults() -> Self {
        let mut manager = Self::default();
        drivers::register_defaults(&mut manager);
        manager
    }

    /// Register or override a mail driver (equivalent to Laravel's `Mail::extend()`).
    pub fn extend<F>(&mut self, descriptor: DriverDescriptor, factory: F)
    where
        F: Fn(&Value) -> Result<Box<dyn MailDriver>, MailError> + Send + Sync + 'static,
    {
        self.drivers.insert(
            descriptor.id.clone(),
            RegisteredDriver {
                descriptor,
                factory: Arc::new(factory),
            },
        );
    }

    /// All registered drivers in registration order.
    pub fn available_drivers(&self) -> Vec<DriverDescriptor> {
        self.drivers.values().map(|entry| entry.descriptor.clone()).collect()
    }

    /// Resolves `"auto"` to the best installed driver (`tidemail` if detected, else `mailto`),
    /// or returns the explicitly configured driver id.
    pub fn resolve_driver_name(&self, config: &MailConfig) -> String {
        let chosen = config.driver.trim();
        if chosen.is_empty() || chosen.eq_ignore_ascii_case(AUTO_DRIVER) {
            if self.drivers.contains_key(drivers::tidemail::ID) {
                let exe = config.driver_option_str(drivers::tidemail::ID, "executable");
                if drivers::tidemail::detect_binary(&exe).is_some() {
                    return drivers::tidemail::ID.to_string();
                }
            }
            if self.drivers.contains_key(drivers::mailto::ID) {
                return drivers::mailto::ID.to_string();
            }
            return self
                .drivers
                .keys()
                .next()
                .cloned()
                .unwrap_or_else(|| drivers::mailto::ID.to_string());
        }
        chosen.to_string()
    }

    /// Instantiates a specific registered driver by id using its section in `config.driver_config`.
    pub fn driver(&self, id: &str, config: &MailConfig) -> Result<Box<dyn MailDriver>, MailError> {
        let Some(entry) = self.drivers.get(id) else {
            return Err(MailError::UnknownDriver(id.to_string()));
        };
        let options = config.options_for(id);
        (entry.factory)(&options)
    }

    /// Instantiates the active driver resolved from `config`.
    pub fn active_driver(&self, config: &MailConfig) -> Result<Box<dyn MailDriver>, MailError> {
        let id = self.resolve_driver_name(config);
        self.driver(&id, config)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct DummyDriver;

    impl MailDriver for DummyDriver {
        fn id(&self) -> &str {
            "dummy"
        }
        fn label(&self) -> &str {
            "Dummy"
        }
        fn capabilities(&self) -> DriverCapabilities {
            DriverCapabilities {
                create_draft: true,
                attachments: true,
                send: true,
                read_inbox: true,
                accounts: false,
            }
        }
        fn health_check(&self) -> BoxFuture<'_, Result<DriverStatus, MailError>> {
            Box::pin(async {
                Ok(DriverStatus {
                    driver_id: "dummy".to_string(),
                    driver_label: "Dummy".to_string(),
                    available: true,
                    summary: "Ready".to_string(),
                    capabilities: self.capabilities(),
                    accounts: Vec::new(),
                })
            })
        }
    }

    #[tokio::test]
    async fn manager_supports_laravel_style_extend() {
        let mut manager = MailManager::with_defaults();
        manager.extend(
            DriverDescriptor {
                id: "dummy".to_string(),
                label: "Dummy".to_string(),
                description: "Test custom driver".to_string(),
                capabilities: DummyDriver.capabilities(),
            },
            |_| Ok(Box::new(DummyDriver)),
        );

        let cfg = MailConfig {
            driver: "dummy".to_string(),
            ..Default::default()
        };
        let drv = manager.active_driver(&cfg).unwrap();
        assert_eq!(drv.id(), "dummy");
        assert!(drv.capabilities().attachments);
        let status = drv.health_check().await.unwrap();
        assert!(status.available);
        // Default unsupported methods report clean MailError::Unsupported
        assert!(matches!(
            drv.accounts().await,
            Err(MailError::Unsupported {
                capability: "listing accounts",
                ..
            })
        ));
    }
}
