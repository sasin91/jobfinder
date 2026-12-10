//! Extensible `[i] Integrations` hub for the terminal dashboard.
//!
//! New integration categories (e.g. Calendar, Messaging, Browser, ATS) implement
//! `IntegrationCategory` and register in `categories()`. Within `Mail`, providers are discovered
//! dynamically from `jobfinder::mail::MailManager` so any driver registered via
//! `MailManager::extend` appears automatically.

use std::io::{self, Write};
use std::path::Path;
use std::sync::Arc;

use jobfinder::account::key_vault::KeyVault;
use jobfinder::context::Context;
use jobfinder::mail::AUTO_DRIVER;
use jobfinder::mail::drivers::tidemail;
use jobfinder::mail::replies;
use jobfinder::mail::service::{self as mail_service, InboxPreset};
use jobfinder::taxonomy::Taxonomy;
use sqlx::SqlitePool;

use super::omarchy;

struct IntegrationEnv<'a> {
    runtime: &'a tokio::runtime::Runtime,
    context: &'a Context,
    database: &'a Path,
    port: u16,
}

trait IntegrationCategory {
    fn id(&self) -> &'static str;
    fn label(&self) -> &'static str;
    fn summary(&self, env: &IntegrationEnv<'_>) -> String;
    fn open(&self, env: &IntegrationEnv<'_>) -> Result<Option<String>, String>;
}

fn categories() -> Vec<Box<dyn IntegrationCategory>> {
    vec![Box::new(MailCategory), Box::new(DesktopCategory)]
}

/// Interactive `[i] Integrations` loop. Returns an optional status message for the dashboard.
pub(super) fn run(
    runtime: &tokio::runtime::Runtime,
    pool: &SqlitePool,
    database: &Path,
    port: u16,
) -> Result<Option<String>, String> {
    let context = Context::new(
        pool.clone(),
        Arc::new(Taxonomy::load()),
        KeyVault::of_database(database),
    );
    let env = IntegrationEnv {
        runtime,
        context: &context,
        database,
        port,
    };
    let registered = categories();
    let mut last_notice: Option<String> = None;

    loop {
        println!("\nIntegrations");
        println!("Enter a number or name to open a category, or press Enter to return.\n");
        for (idx, category) in registered.iter().enumerate() {
            println!(
                "  [{}] {:<12} {}",
                idx + 1,
                category.label(),
                display(&category.summary(&env))
            );
        }
        println!();
        let choice = ask("Category [number/name, Enter to return]")?;
        if choice.is_empty() || matches!(choice.as_str(), "q" | ":back" | ":later") {
            return Ok(last_notice);
        }
        let picked = choice
            .parse::<usize>()
            .ok()
            .and_then(|n| n.checked_sub(1))
            .and_then(|idx| registered.get(idx))
            .or_else(|| {
                registered
                    .iter()
                    .find(|c| c.id().eq_ignore_ascii_case(&choice) || c.label().eq_ignore_ascii_case(&choice))
            });
        match picked {
            Some(category) => {
                if let Some(note) = category.open(&env)? {
                    last_notice = Some(note);
                }
            }
            None => println!("Unknown integration category: {}", display(&choice)),
        }
    }
}

struct MailCategory;

impl IntegrationCategory for MailCategory {
    fn id(&self) -> &'static str {
        "mail"
    }

    fn label(&self) -> &'static str {
        "Mail"
    }

    fn summary(&self, env: &IntegrationEnv<'_>) -> String {
        match env.runtime.block_on(mail_service::overview(env.context)) {
            Ok(ov) => {
                let providers: Vec<&str> = ov.available_drivers.iter().map(|d| d.id.as_str()).collect();
                format!("{} · providers: {}", ov.status.summary, providers.join(", "))
            }
            Err(err) => format!("unavailable ({})", err.message),
        }
    }

    fn open(&self, env: &IntegrationEnv<'_>) -> Result<Option<String>, String> {
        let mut last_notice: Option<String> = None;
        loop {
            let ov = env
                .runtime
                .block_on(mail_service::overview(env.context))
                .map_err(|e| e.message)?;

            println!("\nIntegrations · Mail");
            let mode = if ov.config.driver == AUTO_DRIVER {
                format!("{} (auto)", ov.status.driver_label)
            } else {
                ov.status.driver_label.clone()
            };
            println!("Active: {mode}");
            println!("Status: {}", display(&ov.status.summary));
            let caps = ov.status.capabilities.summary_labels().join(" · ");
            if !caps.is_empty() {
                println!("Supports: {caps}");
            }

            println!("\nProviders:");
            let auto_mark = if ov.config.driver == AUTO_DRIVER {
                " [selected]"
            } else {
                ""
            };
            println!("  [0] auto{auto_mark} — Pick best installed provider");
            for (idx, driver) in ov.available_drivers.iter().enumerate() {
                let active_mark = if ov.resolved_driver == driver.id {
                    " [active]"
                } else {
                    ""
                };
                let selected_mark = if ov.config.driver == driver.id {
                    " [selected]"
                } else {
                    ""
                };
                println!(
                    "  [{}] {} ({}){}{} — {}",
                    idx + 1,
                    driver.label,
                    driver.id,
                    selected_mark,
                    active_mark,
                    driver.description
                );
            }

            if ov.resolved_driver == tidemail::ID && !ov.status.accounts.is_empty() {
                let chosen = ov.config.driver_option_str(tidemail::ID, "account");
                println!("\nTideMail accounts:");
                for acc in &ov.status.accounts {
                    let mark = if (!chosen.is_empty() && (chosen == acc.id || chosen.eq_ignore_ascii_case(&acc.name)))
                        || (chosen.is_empty() && acc.is_default)
                    {
                        " [active]"
                    } else {
                        ""
                    };
                    println!("  - {}{mark}", display(&acc.display_label()));
                }
            }

            let digest_to = if ov.config.digest_to.trim().is_empty() {
                "account default"
            } else {
                ov.config.digest_to.trim()
            };
            println!(
                "\nDigests: {} (min score: {}%, to: {}, closed jobs: {})",
                if ov.config.digest_enabled {
                    "enabled"
                } else {
                    "disabled"
                },
                ov.config.digest_min_score,
                display(digest_to),
                if ov.config.digest_include_closed { "yes" } else { "no" },
            );

            println!("\nActions:");
            println!("  [0..{}] Switch provider", ov.available_drivers.len());
            if ov.resolved_driver == tidemail::ID {
                println!("  [o] Configure TideMail account / executable");
            }
            println!("  [g] Configure match digests");
            if ov.status.capabilities.send && ov.status.available {
                println!("  [v] Preview match digest (dry run)");
                println!("  [e] Send test match digest");
            }
            if ov.status.capabilities.read_inbox && ov.status.available {
                println!("  [r] Inbox: company replies (and auto-mark outcomes)");
                println!("  [y] Sync reply statuses now (auto-mark + notifications)");
                println!("  [a] Inbox: job alerts");
                println!("  [f] Inbox: custom search");
            }
            if ov.status.capabilities.create_draft && ov.status.available {
                println!("  [c] Create application draft for a match ID");
            }
            println!("  [Enter] Back to Integrations\n");

            let action = ask("Mail action")?;
            if action.is_empty() || matches!(action.as_str(), "q" | ":back" | ":later") {
                return Ok(last_notice);
            }

            if action == "0" || action.eq_ignore_ascii_case(AUTO_DRIVER) {
                let mut cfg = ov.config.clone();
                cfg.driver = AUTO_DRIVER.to_string();
                let updated = env
                    .runtime
                    .block_on(mail_service::save_config(env.context, cfg))
                    .map_err(|e| e.message)?;
                let note = format!("Mail driver set to auto ({}).", updated.status.driver_label);
                println!("{note}");
                last_notice = Some(note);
                continue;
            }

            if let Some(driver) = action
                .parse::<usize>()
                .ok()
                .and_then(|n| n.checked_sub(1))
                .and_then(|idx| ov.available_drivers.get(idx))
                .or_else(|| {
                    ov.available_drivers
                        .iter()
                        .find(|d| d.id.eq_ignore_ascii_case(&action) || d.label.eq_ignore_ascii_case(&action))
                })
            {
                let mut cfg = ov.config.clone();
                cfg.driver = driver.id.clone();
                let updated = env
                    .runtime
                    .block_on(mail_service::save_config(env.context, cfg))
                    .map_err(|e| e.message)?;
                let note = format!("Mail driver set to {}. {}", driver.label, updated.status.summary);
                println!("{}", display(&note));
                last_notice = Some(note);
                continue;
            }

            match action.to_ascii_lowercase().as_str() {
                "o" if ov.resolved_driver == tidemail::ID => {
                    let mut cfg = ov.config.clone();
                    let cur_acc = cfg.driver_option_str(tidemail::ID, "account");
                    let cur_exe = cfg.driver_option_str(tidemail::ID, "executable");
                    if !ov.status.accounts.is_empty() {
                        println!("Accounts:");
                        for (i, acc) in ov.status.accounts.iter().enumerate() {
                            println!("  [{}] {} ({})", i + 1, display(&acc.display_label()), acc.id);
                        }
                    }
                    let picked_acc = field("TideMail account (number, id, or - for default)", &cur_acc, true)?;
                    let resolved_acc = picked_acc
                        .parse::<usize>()
                        .ok()
                        .and_then(|n| n.checked_sub(1))
                        .and_then(|idx| ov.status.accounts.get(idx))
                        .map(|acc| acc.id.clone())
                        .unwrap_or(picked_acc);
                    let exe = field("TideMail executable path (blank = auto-detect)", &cur_exe, true)?;
                    cfg.set_driver_option(tidemail::ID, "account", resolved_acc);
                    cfg.set_driver_option(tidemail::ID, "executable", exe);
                    match env.runtime.block_on(mail_service::save_config(env.context, cfg)) {
                        Ok(updated) => {
                            let note = format!("Saved TideMail settings. {}", updated.status.summary);
                            println!("{}", display(&note));
                            last_notice = Some(note);
                        }
                        Err(err) => println!("{}", display(&err.message)),
                    }
                }
                "g" => {
                    let mut cfg = ov.config.clone();
                    cfg.digest_enabled = yes("Email a digest after scans find good matches?", cfg.digest_enabled)?;
                    cfg.digest_to = field("Send digests to (blank = account default)", &cfg.digest_to, true)?;
                    let score_raw = field("Minimum match score (%)", &cfg.digest_min_score.to_string(), false)?;
                    match score_raw.trim().parse::<i64>() {
                        Ok(score) => cfg.digest_min_score = score,
                        Err(_) => {
                            println!("Enter a whole number between 0 and 100.");
                            continue;
                        }
                    }
                    cfg.digest_include_closed = yes("Include saved jobs that closed?", cfg.digest_include_closed)?;
                    match env.runtime.block_on(mail_service::save_config(env.context, cfg)) {
                        Ok(_) => {
                            let note = "Saved match digest settings.".to_string();
                            println!("{note}");
                            last_notice = Some(note);
                        }
                        Err(err) => println!("{}", display(&err.message)),
                    }
                }
                "v" | "e" if ov.status.capabilities.send && ov.status.available => {
                    let dry_run = action.eq_ignore_ascii_case("v");
                    if !dry_run && !yes("Send a test match digest email now?", false)? {
                        continue;
                    }
                    match env
                        .runtime
                        .block_on(mail_service::send_manual_digest(env.context, dry_run))
                    {
                        Ok(res) => {
                            println!("\n{}", display(&res.outcome.summary));
                            println!("To: {}", display(&res.recipient));
                            println!("Subject: {}", display(&res.subject));
                            println!("\n{}\n", display(&res.body));
                            last_notice = Some(res.outcome.summary);
                        }
                        Err(err) => println!("{}", display(&err.message)),
                    }
                }
                "y" if ov.status.capabilities.read_inbox && ov.status.available => {
                    match env.runtime.block_on(replies::sync_replies(env.context)) {
                        Ok(report) => {
                            let summary = report.summary();
                            println!("\n{}", display(&summary));
                            if !report.updates.is_empty() {
                                println!("Reported in JobFinder notifications.");
                            }
                            last_notice = Some(summary);
                        }
                        Err(err) => println!("{}", display(&err.message)),
                    }
                }
                "r" | "a" | "f" if ov.status.capabilities.read_inbox && ov.status.available => {
                    if action.eq_ignore_ascii_case("r")
                        && let Ok(report) = env.runtime.block_on(replies::sync_replies(env.context))
                        && !report.updates.is_empty()
                    {
                        let summary = report.summary();
                        println!("\n{}", display(&summary));
                        println!("Reported in JobFinder notifications.");
                        last_notice = Some(summary);
                    }
                    let preset = match action.to_ascii_lowercase().as_str() {
                        "r" => InboxPreset::CompanyReplies,
                        "a" => InboxPreset::JobAlerts,
                        _ => {
                            let q = ask("Search inbox for")?;
                            if matches!(q.as_str(), ":back" | ":later") {
                                continue;
                            }
                            InboxPreset::Custom(q)
                        }
                    };
                    browse_inbox(env, preset)?;
                }
                "c" if ov.status.capabilities.create_draft && ov.status.available => {
                    let raw_id = ask("Saved match ID to draft an application email for")?;
                    if raw_id.is_empty() || matches!(raw_id.as_str(), ":back" | ":later") {
                        continue;
                    }
                    let Ok(match_id) = raw_id.parse::<i64>() else {
                        println!("Enter a numeric match ID.");
                        continue;
                    };
                    match env.runtime.block_on(mail_service::create_application_draft_for_match(
                        env.context,
                        match_id,
                        false,
                    )) {
                        Ok(outcome) => {
                            println!("{}", display(&outcome.summary));
                            last_notice = Some(outcome.summary);
                        }
                        Err(err) => println!("{}", display(&err.message)),
                    }
                }
                _ => println!("Choose one of the listed actions."),
            }
        }
    }
}

fn browse_inbox(env: &IntegrationEnv<'_>, preset: InboxPreset) -> Result<(), String> {
    let found = match env.runtime.block_on(mail_service::search_inbox(env.context, preset)) {
        Ok(found) => found,
        Err(err) => {
            println!("{}", display(&err.message));
            return Ok(());
        }
    };
    println!("\n{} ({})", display(&found.heading), found.driver);
    println!("{}\n", display(&found.note));
    if found.messages.is_empty() {
        println!("No matching messages found in the cached inbox.");
        let _ = ask("Press Enter to continue")?;
        return Ok(());
    }
    loop {
        for (idx, msg) in found.messages.iter().enumerate() {
            let unread = if msg.read { " " } else { "*" };
            let date = msg.date.split('T').next().unwrap_or(&msg.date);
            let tag = msg
                .matched_tag
                .as_deref()
                .map(|t| format!("[{}] ", display(t)))
                .unwrap_or_default();
            println!(
                "  [{:>2}]{unread} {date} | {tag}{} — {}",
                idx + 1,
                display(&msg.from),
                display(&msg.subject)
            );
        }
        let pick = ask("Message number to read (Enter to go back)")?;
        if pick.is_empty() || matches!(pick.as_str(), "q" | ":back" | ":later") {
            return Ok(());
        }
        let Some(msg) = pick
            .parse::<usize>()
            .ok()
            .and_then(|n| n.checked_sub(1))
            .and_then(|idx| found.messages.get(idx))
        else {
            println!("Enter a message number from 1 to {}.", found.messages.len());
            continue;
        };
        match env.runtime.block_on(mail_service::read_message(env.context, &msg.id)) {
            Ok(detail) => {
                println!("\nSubject: {}", display(&detail.summary.subject));
                println!("From:    {}", display(&detail.summary.from));
                println!("Date:    {}", display(&detail.summary.date));
                println!("---\n{}\n---", display(&detail.text_body));
            }
            Err(err) => println!("{}", display(&err.message)),
        }
    }
}

struct DesktopCategory;

impl IntegrationCategory for DesktopCategory {
    fn id(&self) -> &'static str {
        "desktop"
    }

    fn label(&self) -> &'static str {
        "Desktop"
    }

    fn summary(&self, _env: &IntegrationEnv<'_>) -> String {
        match omarchy::status() {
            omarchy::Status::Installed(_) => "Omarchy scan widget (installed)".to_string(),
            omarchy::Status::Available => "Omarchy scan widget (available to install)".to_string(),
            omarchy::Status::Unavailable => "No desktop bar providers detected".to_string(),
        }
    }

    fn open(&self, env: &IntegrationEnv<'_>) -> Result<Option<String>, String> {
        let mut last_notice: Option<String> = None;
        loop {
            println!("\nIntegrations · Desktop");
            match omarchy::status() {
                omarchy::Status::Installed(path) => {
                    println!(
                        "  [1] Omarchy scan widget [installed] — {}",
                        display(&path.display().to_string())
                    );
                    println!("\nPress Enter to return.");
                    let _ = ask("Desktop action")?;
                    return Ok(last_notice);
                }
                omarchy::Status::Available => {
                    println!(
                        "  [1] Omarchy scan widget [available] — Live scan progress, tasks, and shortlist in the Omarchy bar"
                    );
                    println!("\nActions:");
                    println!("  [1] Install Omarchy scan widget");
                    println!("  [Enter] Back to Integrations\n");
                    let choice = ask("Desktop action")?;
                    if choice.is_empty() || matches!(choice.as_str(), "q" | ":back" | ":later") {
                        return Ok(last_notice);
                    }
                    if choice == "1" || choice.eq_ignore_ascii_case("omarchy") {
                        if yes(super::INSTALL_QUESTION, true)? {
                            match omarchy::install(env.database, Some(env.port)) {
                                Ok(()) => {
                                    let note = "JobFinder was added to the Omarchy bar.".to_string();
                                    println!("{note}");
                                    last_notice = Some(note);
                                }
                                Err(err) => println!("{}", display(&err)),
                            }
                        }
                    } else {
                        println!("Choose one of the listed actions.");
                    }
                }
                omarchy::Status::Unavailable => {
                    println!("  Omarchy is not detected in this session.");
                    let _ = ask("Press Enter to return")?;
                    return Ok(last_notice);
                }
            }
        }
    }
}

fn ask(prompt: &str) -> Result<String, String> {
    print!("{prompt} > ");
    io::stdout().flush().map_err(|e| e.to_string())?;
    let mut value = String::new();
    if io::stdin().read_line(&mut value).map_err(|e| e.to_string())? == 0 {
        return Ok(String::new());
    }
    Ok(value.trim().to_owned())
}

fn field(label: &str, value: &str, can_clear: bool) -> Result<String, String> {
    let prompt = if value.is_empty() {
        label.to_string()
    } else {
        let clear = if can_clear { ", - to clear" } else { "" };
        format!("{label} [{}{clear}]", display(value))
    };
    let typed = ask(&prompt)?;
    if typed.is_empty() {
        Ok(value.to_string())
    } else if can_clear && typed == "-" {
        Ok(String::new())
    } else {
        Ok(typed)
    }
}

fn yes(label: &str, default: bool) -> Result<bool, String> {
    let choices = if default { "Y/n" } else { "y/N" };
    loop {
        match ask(&format!("{label} [{choices}]"))?.to_ascii_lowercase().as_str() {
            "y" | "yes" => return Ok(true),
            "n" | "no" => return Ok(false),
            "" => return Ok(default),
            _ => println!("Enter yes or no."),
        }
    }
}

fn display(value: &str) -> String {
    value
        .chars()
        .filter(|c| !c.is_control() || matches!(c, '\n' | '\t'))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn integrations_registry_includes_mail_and_desktop() {
        let ids: Vec<&str> = categories().iter().map(|c| c.id()).collect();
        assert_eq!(ids, vec!["mail", "desktop"]);
    }
}
