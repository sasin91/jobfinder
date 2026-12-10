//! TideMail CLI driver (`tidemail`).
//!
//! Uses TideMail's versioned `--no-interactive --json` CLI for:
//! - Account discovery (`tidemail accounts list`)
//! - Creating application drafts with PDFs attached (`tidemail draft create --body-file ... --attach ...`)
//! - Searching and reading cached inbox messages (`tidemail messages list|search|read`)
//! - Delivering opt-in scan match digests to yourself (`tidemail send --yes`)

use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use serde::Deserialize;
use serde_json::Value;
use tokio::process::Command;

use crate::mail::{
    BoxFuture, DraftOutcome, DriverCapabilities, DriverDescriptor, DriverStatus, InboxQuery, MailAccount, MailDriver,
    MailError, MailManager, MailMessageDetail, MailMessageSummary, OutgoingMessage, SendOutcome,
};

pub const ID: &str = "tidemail";
pub const LABEL: &str = "TideMail";

/// Subprocess timeout so a stuck binary never hangs the desktop UI or background scan.
const COMMAND_TIMEOUT: Duration = Duration::from_secs(30);

pub fn capabilities() -> DriverCapabilities {
    DriverCapabilities {
        create_draft: true,
        attachments: true,
        send: true,
        read_inbox: true,
        accounts: true,
    }
}

pub fn descriptor() -> DriverDescriptor {
    DriverDescriptor {
        id: ID.to_string(),
        label: LABEL.to_string(),
        description: "Creates drafts with application & résumé PDFs attached, searches your inbox for replies and job alerts, and can email scan digests."
            .to_string(),
        capabilities: capabilities(),
    }
}

pub fn register(manager: &mut MailManager) {
    manager.extend(descriptor(), |options| {
        Ok(Box::new(TideMailDriver::from_options(options)))
    });
}

/// Detects the `tidemail` executable: configured override first, then `PATH`, then
/// `~/.local/bin/tidemail` (where TideMail installs by default on Linux).
pub fn detect_binary(configured: &str) -> Option<PathBuf> {
    let trimmed = configured.trim();
    if !trimmed.is_empty() {
        let candidate = PathBuf::from(trimmed);
        if candidate.is_file() {
            return Some(candidate);
        }
        if let Some(found) = find_on_path(trimmed) {
            return Some(found);
        }
        return None;
    }

    #[cfg(windows)]
    let names = ["tidemail.exe", "tidemail"];
    #[cfg(not(windows))]
    let names = ["tidemail"];

    for name in names {
        if let Some(found) = find_on_path(name) {
            return Some(found);
        }
    }

    if let Some(home) = dirs::home_dir() {
        for name in names {
            let local = home.join(".local").join("bin").join(name);
            if local.is_file() {
                return Some(local);
            }
        }
    }
    None
}

fn find_on_path(binary: &str) -> Option<PathBuf> {
    let path_var = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&path_var) {
        let candidate = dir.join(binary);
        if candidate.is_file() {
            return Some(candidate);
        }
    }
    None
}

#[derive(Debug, Clone)]
pub struct TideMailDriver {
    executable: String,
    default_account: String,
}

impl TideMailDriver {
    pub fn new(executable: impl Into<String>, default_account: impl Into<String>) -> Self {
        Self {
            executable: executable.into(),
            default_account: default_account.into(),
        }
    }

    pub fn from_options(options: &Value) -> Self {
        let executable = options
            .get("executable")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim()
            .to_string();
        let default_account = options
            .get("account")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim()
            .to_string();
        Self {
            executable,
            default_account,
        }
    }

    fn resolve_binary(&self) -> Result<PathBuf, MailError> {
        detect_binary(&self.executable).ok_or_else(|| {
            if self.executable.trim().is_empty() {
                MailError::NotAvailable(
                    "TideMail wasn't found on PATH or in ~/.local/bin/tidemail. Install TideMail or set its path in Settings → Email."
                        .to_string(),
                )
            } else {
                MailError::NotAvailable(format!(
                    "TideMail wasn't found at \"{}\". Check the path in Settings → Email.",
                    self.executable
                ))
            }
        })
    }

    fn effective_account<'a>(&'a self, override_account: Option<&'a str>) -> Option<&'a str> {
        override_account
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .or_else(|| {
                let configured = self.default_account.trim();
                (!configured.is_empty()).then_some(configured)
            })
    }

    async fn run_json(&self, args: &[String]) -> Result<Value, MailError> {
        let binary = self.resolve_binary()?;
        let mut command = Command::new(&binary);
        command
            .args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        #[cfg(windows)]
        {
            const CREATE_NO_WINDOW: u32 = 0x0800_0000;
            command.creation_flags(CREATE_NO_WINDOW);
        }

        let output = tokio::time::timeout(COMMAND_TIMEOUT, command.output())
            .await
            .map_err(|_| MailError::Failed("TideMail took too long to respond.".to_string()))?
            .map_err(|e| MailError::Failed(format!("Couldn't start TideMail ({}): {e}", binary.display())))?;

        let stdout = String::from_utf8_lossy(&output.stdout).trim().to_string();
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();

        if !stdout.is_empty()
            && let Ok(envelope) = serde_json::from_str::<Envelope>(&stdout)
        {
            if envelope.ok {
                return Ok(envelope.data.unwrap_or(Value::Null));
            }
            if let Some(error) = envelope.error {
                return Err(MailError::Failed(format_tidemail_error(error)));
            }
        }

        if !output.status.success() {
            let detail = if !stderr.is_empty() {
                stderr
            } else if !stdout.is_empty() {
                stdout
            } else {
                format!("exited with status {}", output.status)
            };
            return Err(MailError::Failed(format!("TideMail failed: {detail}")));
        }

        Err(MailError::Failed(
            "TideMail returned an unexpected response (expected JSON).".to_string(),
        ))
    }

    async fn fetch_accounts(&self) -> Result<Vec<MailAccount>, MailError> {
        let data = self
            .run_json(&[
                "accounts".to_string(),
                "list".to_string(),
                "--no-interactive".to_string(),
                "--json".to_string(),
            ])
            .await?;
        let parsed: AccountsData = serde_json::from_value(data)
            .map_err(|e| MailError::Failed(format!("Couldn't parse TideMail accounts: {e}")))?;
        Ok(parsed
            .items
            .into_iter()
            .map(|item| MailAccount {
                id: item.id,
                name: item.name,
                email: item.email,
                is_default: item.default,
            })
            .collect())
    }
}

impl MailDriver for TideMailDriver {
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
        Box::pin(async move {
            let binary = match self.resolve_binary() {
                Ok(path) => path,
                Err(err) => {
                    return Ok(DriverStatus {
                        driver_id: ID.to_string(),
                        driver_label: LABEL.to_string(),
                        available: false,
                        summary: err.to_string(),
                        capabilities: capabilities(),
                        accounts: Vec::new(),
                    });
                }
            };
            match self.fetch_accounts().await {
                Ok(accounts) => {
                    let summary = if accounts.is_empty() {
                        format!(
                            "TideMail found ({}), but no email accounts are configured yet.",
                            binary.display()
                        )
                    } else {
                        let chosen = self
                            .effective_account(None)
                            .and_then(|wanted| {
                                accounts
                                    .iter()
                                    .find(|acc| acc.id == wanted || acc.name.eq_ignore_ascii_case(wanted))
                            })
                            .or_else(|| accounts.iter().find(|acc| acc.is_default))
                            .or_else(|| accounts.first());
                        match chosen {
                            Some(acc) => format!("TideMail ready · {}", acc.display_label()),
                            None => format!("TideMail ready ({} accounts)", accounts.len()),
                        }
                    };
                    Ok(DriverStatus {
                        driver_id: ID.to_string(),
                        driver_label: LABEL.to_string(),
                        available: true,
                        summary,
                        capabilities: capabilities(),
                        accounts,
                    })
                }
                Err(err) => Ok(DriverStatus {
                    driver_id: ID.to_string(),
                    driver_label: LABEL.to_string(),
                    available: false,
                    summary: err.to_string(),
                    capabilities: capabilities(),
                    accounts: Vec::new(),
                }),
            }
        })
    }

    fn accounts(&self) -> BoxFuture<'_, Result<Vec<MailAccount>, MailError>> {
        Box::pin(async move { self.fetch_accounts().await })
    }

    fn create_draft(&self, message: &OutgoingMessage) -> BoxFuture<'_, Result<DraftOutcome, MailError>> {
        let message = message.clone();
        Box::pin(async move {
            let recipients = join_recipients(&message.to)?;
            let staging = stage_message(&message)?;

            let mut args = vec![
                "draft".to_string(),
                "create".to_string(),
                "--no-interactive".to_string(),
                "--json".to_string(),
                "--to".to_string(),
                recipients,
                "--subject".to_string(),
                message.subject.trim().to_string(),
                "--body-file".to_string(),
                staging.body_path.to_string_lossy().to_string(),
            ];
            if let Some(account) = self.effective_account(message.account.as_deref()) {
                args.push("--account".to_string());
                args.push(account.to_string());
            }
            for path in &staging.attachment_paths {
                args.push("--attach".to_string());
                args.push(path.to_string_lossy().to_string());
            }
            if message.dry_run {
                args.push("--dry-run".to_string());
            }

            let data = self.run_json(&args).await?;
            let parsed: DraftData = serde_json::from_value(data).unwrap_or_default();
            let attached = parsed.attachments.unwrap_or(staging.attachment_paths.len());
            let summary = if message.dry_run {
                format!("Validated TideMail draft ({attached} attachment{}).", plural(attached))
            } else if attached > 0 {
                format!(
                    "Saved draft in TideMail with {attached} PDF{} attached. Open TideMail to review and send.",
                    plural(attached)
                )
            } else {
                "Saved draft in TideMail. Open TideMail to review and send.".to_string()
            };
            Ok(DraftOutcome {
                driver: ID.to_string(),
                draft_id: parsed.id,
                attachments: attached,
                summary,
                opened_uri: None,
            })
        })
    }

    fn send(&self, message: &OutgoingMessage) -> BoxFuture<'_, Result<SendOutcome, MailError>> {
        let message = message.clone();
        Box::pin(async move {
            let recipients = join_recipients(&message.to)?;
            let staging = stage_message(&message)?;

            let mut args = vec![
                "send".to_string(),
                "--no-interactive".to_string(),
                "--json".to_string(),
                "--to".to_string(),
                recipients.clone(),
                "--subject".to_string(),
                message.subject.trim().to_string(),
                "--body-file".to_string(),
                staging.body_path.to_string_lossy().to_string(),
            ];
            if let Some(account) = self.effective_account(message.account.as_deref()) {
                args.push("--account".to_string());
                args.push(account.to_string());
            }
            for path in &staging.attachment_paths {
                args.push("--attach".to_string());
                args.push(path.to_string_lossy().to_string());
            }
            if message.dry_run {
                args.push("--dry-run".to_string());
            } else {
                args.push("--yes".to_string());
                args.push("--send-now".to_string());
            }

            let data = self.run_json(&args).await?;
            let parsed: SendData = serde_json::from_value(data).unwrap_or_default();
            let mut state = parsed.state.unwrap_or_else(|| {
                if message.dry_run {
                    "validated".to_string()
                } else {
                    "queued".to_string()
                }
            });

            // When TideMail queues a digest while its TUI is closed, flush that outbox entry so
            // scheduled background scans actually deliver the digest.
            if !message.dry_run
                && state.eq_ignore_ascii_case("queued")
                && let Some(outbox_id) = parsed.id.as_deref()
            {
                let flush_args = vec![
                    "outbox".to_string(),
                    "process".to_string(),
                    outbox_id.to_string(),
                    "--yes".to_string(),
                    "--json".to_string(),
                ];
                if self.run_json(&flush_args).await.is_ok() {
                    state = "sent".to_string();
                }
            }

            let summary = if message.dry_run {
                format!("Validated digest email to {recipients} via TideMail.")
            } else if state.eq_ignore_ascii_case("sent") {
                format!("Sent email to {recipients} via TideMail.")
            } else {
                format!("Queued email to {recipients} in TideMail ({state}).")
            };
            Ok(SendOutcome {
                driver: ID.to_string(),
                message_id: parsed.id,
                state,
                summary,
            })
        })
    }

    fn search_inbox(&self, query: &InboxQuery) -> BoxFuture<'_, Result<Vec<MailMessageSummary>, MailError>> {
        let query = query.clone();
        Box::pin(async move {
            let limit = query.limit.clamp(1, 200);
            let mut args = vec!["messages".to_string()];
            if let Some(q) = query.query.as_deref().map(str::trim).filter(|q| !q.is_empty()) {
                args.push("search".to_string());
                args.push(q.to_string());
            } else {
                args.push("list".to_string());
            }
            args.push("--dedupe".to_string());
            args.push("--limit".to_string());
            args.push(limit.to_string());
            args.push("--no-interactive".to_string());
            args.push("--json".to_string());
            if let Some(account) = self.effective_account(query.account.as_deref()) {
                args.push("--account".to_string());
                args.push(account.to_string());
            }
            if let Some(mailbox) = query.mailbox {
                args.extend(["--mailbox".to_string(), mailbox]);
            }
            if query.offset > 0 {
                args.extend(["--offset".to_string(), query.offset.to_string()]);
            }
            if let Some(since) = query.since.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
                args.push("--since".to_string());
                args.push(since.to_string());
            }
            if query.unread_only {
                args.push("--unread".to_string());
            }

            let data = self.run_json(&args).await?;
            let parsed: MessagesData = serde_json::from_value(data)
                .map_err(|e| MailError::Failed(format!("Couldn't parse TideMail messages: {e}")))?;
            Ok(parsed.items.into_iter().map(Into::into).collect())
        })
    }

    fn read_message(&self, id: &str) -> BoxFuture<'_, Result<MailMessageDetail, MailError>> {
        let id = id.trim().to_string();
        Box::pin(async move {
            if id.is_empty() {
                return Err(MailError::InvalidInput("Choose a message to read.".to_string()));
            }
            let data = self
                .run_json(&[
                    "messages".to_string(),
                    "read".to_string(),
                    id.clone(),
                    "--no-interactive".to_string(),
                    "--json".to_string(),
                ])
                .await?;
            let parsed: MessageReadData = serde_json::from_value(data)
                .map_err(|e| MailError::Failed(format!("Couldn't parse TideMail message: {e}")))?;

            let summary = MailMessageSummary {
                id: parsed.id.unwrap_or(id),
                message_id: parsed.message_id.unwrap_or_default(),
                account_id: parsed.account_id.unwrap_or_default(),
                account_name: parsed.account_name.unwrap_or_default(),
                mailbox: parsed
                    .mailbox_display
                    .filter(|s| !s.is_empty())
                    .or(parsed.mailbox)
                    .unwrap_or_default(),
                from: parsed.from.unwrap_or_default(),
                to: parsed.to.unwrap_or_default(),
                subject: parsed.subject.unwrap_or_default(),
                date: parsed.date.unwrap_or_default(),
                read: parsed.read.unwrap_or(true),
                starred: parsed.starred.unwrap_or(false),
                has_attachment: parsed.has_attachment.unwrap_or(false),
                matched_tag: None,
            };
            let text_body = parsed
                .text
                .filter(|t| !t.trim().is_empty())
                .or_else(|| parsed.plain.filter(|t| !t.trim().is_empty()))
                .or_else(|| parsed.body.filter(|t| !t.trim().is_empty()))
                .unwrap_or_default();
            let text_source = parsed.text_source.unwrap_or_else(|| "plain".to_string());
            Ok(MailMessageDetail {
                summary,
                text_body,
                text_source,
                html_body: parsed.body_html.unwrap_or_default(),
            })
        })
    }
}

struct StagedMessage {
    _dir: tempfile::TempDir,
    body_path: PathBuf,
    attachment_paths: Vec<PathBuf>,
}

fn stage_message(message: &OutgoingMessage) -> Result<StagedMessage, MailError> {
    let dir = tempfile::Builder::new()
        .prefix("jobfinder-mail-")
        .tempdir()
        .map_err(|e| MailError::Failed(format!("Couldn't create temporary mail folder: {e}")))?;

    let body_path = dir.path().join("body.txt");
    std::fs::write(&body_path, message.body.as_bytes())
        .map_err(|e| MailError::Failed(format!("Couldn't stage email body: {e}")))?;

    let mut attachment_paths = Vec::with_capacity(message.attachments.len());
    for (index, attachment) in message.attachments.iter().enumerate() {
        let clean = sanitize_filename(&attachment.filename, index);
        let mut path = dir.path().join(&clean);
        if path.exists() {
            path = dir.path().join(format!("{}-{clean}", index + 1));
        }
        std::fs::write(&path, &attachment.bytes)
            .map_err(|e| MailError::Failed(format!("Couldn't stage attachment {}: {e}", clean)))?;
        attachment_paths.push(path);
    }

    Ok(StagedMessage {
        _dir: dir,
        body_path,
        attachment_paths,
    })
}

fn sanitize_filename(raw: &str, index: usize) -> String {
    let base = Path::new(raw)
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("")
        .trim();
    let cleaned: String = base
        .chars()
        .map(|c| match c {
            '/' | '\\' | '\0' | ':' | '*' | '?' | '"' | '<' | '>' | '|' => '_',
            c if c.is_control() => '_',
            c => c,
        })
        .collect();
    if cleaned.is_empty() || cleaned == "." || cleaned == ".." {
        format!("attachment-{}.pdf", index + 1)
    } else {
        cleaned
    }
}

fn join_recipients(to: &[String]) -> Result<String, MailError> {
    let list: Vec<&str> = to
        .iter()
        .map(String::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .collect();
    if list.is_empty() {
        return Err(MailError::InvalidInput(
            "Enter at least one recipient email address.".to_string(),
        ));
    }
    Ok(list.join(","))
}

fn plural(count: usize) -> &'static str {
    if count == 1 { "" } else { "s" }
}

fn format_tidemail_error(error: EnvelopeError) -> String {
    match (error.code.as_deref(), error.message.as_deref()) {
        (_, Some(msg)) if !msg.trim().is_empty() => format!("TideMail: {}", msg.trim()),
        (Some(code), _) if !code.trim().is_empty() => format!("TideMail error ({code})."),
        _ => "TideMail returned an error.".to_string(),
    }
}

#[derive(Deserialize)]
struct Envelope {
    ok: bool,
    #[serde(default)]
    data: Option<Value>,
    #[serde(default)]
    error: Option<EnvelopeError>,
}

#[derive(Deserialize)]
struct EnvelopeError {
    #[serde(default)]
    code: Option<String>,
    #[serde(default)]
    message: Option<String>,
}

#[derive(Deserialize)]
struct AccountsData {
    #[serde(default)]
    items: Vec<AccountItem>,
}

#[derive(Deserialize)]
struct AccountItem {
    #[serde(default)]
    id: String,
    #[serde(default)]
    name: String,
    #[serde(default)]
    email: String,
    #[serde(default)]
    default: bool,
}

#[derive(Deserialize, Default)]
struct DraftData {
    #[serde(default)]
    id: Option<String>,
    #[serde(default)]
    attachments: Option<usize>,
}

#[derive(Deserialize, Default)]
struct SendData {
    #[serde(default)]
    id: Option<String>,
    #[serde(default)]
    state: Option<String>,
}

#[derive(Deserialize)]
struct MessagesData {
    #[serde(default)]
    items: Vec<MessageItem>,
}

#[derive(Deserialize)]
struct MessageItem {
    #[serde(default)]
    id: String,
    #[serde(default)]
    message_id: String,
    #[serde(default)]
    account_id: String,
    #[serde(default)]
    account_name: String,
    #[serde(default)]
    mailbox: String,
    #[serde(default)]
    mailbox_display: String,
    #[serde(default)]
    from: String,
    #[serde(default)]
    to: String,
    #[serde(default)]
    subject: String,
    #[serde(default)]
    date: String,
    #[serde(default)]
    read: bool,
    #[serde(default)]
    starred: bool,
    #[serde(default)]
    has_attachment: bool,
}

impl From<MessageItem> for MailMessageSummary {
    fn from(item: MessageItem) -> Self {
        Self {
            id: item.id,
            message_id: item.message_id,
            account_id: item.account_id,
            account_name: item.account_name,
            mailbox: if item.mailbox_display.is_empty() {
                item.mailbox
            } else {
                item.mailbox_display
            },
            from: item.from,
            to: item.to,
            subject: item.subject,
            date: item.date,
            read: item.read,
            starred: item.starred,
            has_attachment: item.has_attachment,
            matched_tag: None,
        }
    }
}

#[derive(Deserialize)]
struct MessageReadData {
    #[serde(default)]
    id: Option<String>,
    #[serde(default)]
    message_id: Option<String>,
    #[serde(default)]
    account_id: Option<String>,
    #[serde(default)]
    account_name: Option<String>,
    #[serde(default)]
    mailbox: Option<String>,
    #[serde(default)]
    mailbox_display: Option<String>,
    #[serde(default)]
    from: Option<String>,
    #[serde(default)]
    to: Option<String>,
    #[serde(default)]
    subject: Option<String>,
    #[serde(default)]
    date: Option<String>,
    #[serde(default)]
    read: Option<bool>,
    #[serde(default)]
    starred: Option<bool>,
    #[serde(default)]
    has_attachment: Option<bool>,
    #[serde(default)]
    text: Option<String>,
    #[serde(default)]
    plain: Option<String>,
    #[serde(default)]
    body: Option<String>,
    #[serde(default)]
    text_source: Option<String>,
    #[serde(default)]
    body_html: Option<String>,
}

#[cfg(all(test, unix))]
mod tests {
    use std::os::unix::fs::PermissionsExt;

    use super::*;
    use crate::mail::Attachment;

    fn fake_tidemail(dir: &Path) -> PathBuf {
        let script = dir.join("tidemail-fake");
        let body = r#"#!/bin/sh
cmd="$1"
sub="$2"
if [ "$cmd" = "accounts" ] && [ "$sub" = "list" ]; then
  printf '{"ok":true,"schema_version":1,"data":{"items":[{"id":"acc-1","name":"Main","email":"me@example.com","default":true}]}}\n'
  exit 0
fi
if [ "$cmd" = "draft" ] && [ "$sub" = "create" ]; then
  attach_count=0
  for arg in "$@"; do
    if [ "$prev" = "--attach" ]; then
      if [ ! -f "$arg" ]; then
        printf '{"ok":false,"schema_version":1,"error":{"code":"missing_attachment","message":"missing attachment"}}\n'
        exit 1
      fi
      attach_count=$((attach_count + 1))
    fi
    prev="$arg"
  done
  printf '{"ok":true,"schema_version":1,"data":{"id":"draft:42","attachments":%d,"state":"drafted"}}\n' "$attach_count"
  exit 0
fi
if [ "$cmd" = "send" ]; then
  printf '{"ok":true,"schema_version":1,"data":{"id":"outbox:7","state":"queued"}}\n'
  exit 0
fi
if [ "$cmd" = "outbox" ] && [ "$sub" = "process" ]; then
  printf '{"ok":true,"schema_version":1,"data":{"processed":1}}\n'
  exit 0
fi
if [ "$cmd" = "messages" ] && [ "$sub" = "search" ]; then
  printf '{"ok":true,"schema_version":1,"data":{"items":[{"id":"cache:9","account_id":"acc-1","account_name":"Main","mailbox":"INBOX","mailbox_display":"Inbox","from":"hr@nordlys.dk","to":"me@example.com","subject":"Interview invitation","date":"2026-12-07T10:00:00Z","read":false,"starred":false,"has_attachment":false}]}}\n'
  exit 0
fi
if [ "$cmd" = "messages" ] && [ "$sub" = "read" ]; then
  printf '{"ok":true,"schema_version":1,"data":{"id":"cache:9","account_id":"acc-1","account_name":"Main","mailbox_display":"Inbox","from":"hr@nordlys.dk","to":"me@example.com","subject":"Interview invitation","date":"2026-12-07T10:00:00Z","read":true,"text":"Hi Jonas, we would love to talk Tuesday.","text_source":"plain"}}\n'
  exit 0
fi
printf '{"ok":false,"schema_version":1,"error":{"code":"bad_cmd","message":"unexpected args"}}\n'
exit 1
"#;
        std::fs::write(&script, body).unwrap();
        let mut perms = std::fs::metadata(&script).unwrap().permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(&script, perms).unwrap();
        script
    }

    #[tokio::test]
    async fn tidemail_driver_exercises_accounts_draft_attachments_send_and_inbox() {
        let dir = tempfile::tempdir().unwrap();
        let exe = fake_tidemail(dir.path());
        let driver = TideMailDriver::new(exe.to_string_lossy(), "acc-1");

        let status = driver.health_check().await.unwrap();
        assert!(status.available);
        assert_eq!(status.accounts.len(), 1);
        assert!(status.summary.contains("me@example.com"));

        let draft = driver
            .create_draft(&OutgoingMessage {
                to: vec!["jobs@nordlys.dk".to_string()],
                subject: "Backend developer".to_string(),
                body: "Dear Nordlys...".to_string(),
                attachments: vec![
                    Attachment {
                        filename: "Application.pdf".to_string(),
                        content_type: "application/pdf".to_string(),
                        bytes: b"%PDF-1.4 app".to_vec(),
                    },
                    Attachment {
                        filename: "../CV.pdf".to_string(),
                        content_type: "application/pdf".to_string(),
                        bytes: b"%PDF-1.4 cv".to_vec(),
                    },
                ],
                ..Default::default()
            })
            .await
            .unwrap();
        assert_eq!(draft.draft_id.as_deref(), Some("draft:42"));
        assert_eq!(draft.attachments, 2);

        let sent = driver
            .send(&OutgoingMessage {
                to: vec!["me@example.com".to_string()],
                subject: "JobFinder digest".to_string(),
                body: "Top match: 86%".to_string(),
                ..Default::default()
            })
            .await
            .unwrap();
        assert_eq!(sent.state, "sent");

        let msgs = driver
            .search_inbox(&InboxQuery {
                query: Some("Nordlys".to_string()),
                limit: 10,
                ..Default::default()
            })
            .await
            .unwrap();
        assert_eq!(msgs.len(), 1);
        assert_eq!(msgs[0].id, "cache:9");

        let detail = driver.read_message("cache:9").await.unwrap();
        assert!(detail.text_body.contains("Tuesday"));
    }
}
