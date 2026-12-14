//! Extensible `[i] Integrations` hub for the terminal dashboard:
//! Mail, Desktop (Omarchy), Jobnet Browser Extension, and Paired Devices (Tailscale + QR).

use std::path::Path;
use std::sync::Arc;

use device_protocol::{PAIRING_CODE_SECONDS, PORT as DEVICE_PORT, PairingLink};
use jobfinder::context::Context;
use jobfinder::devices::{device_service, tailscale::{self, TailscaleState}};
use jobfinder::extension;
use jobfinder::job_sites::workspace;
use jobfinder::mail::AUTO_DRIVER;
use jobfinder::mail::drivers::tidemail;
use jobfinder::mail::replies;
use jobfinder::mail::service::{self as mail_service, InboxPreset};
use jobfinder::matches::dates;

use super::omarchy;
use super::setup;
use super::shortlist;
use super::ui::{self, Abort, Cell, Choice, Tone};

struct IntegrationEnv<'a> {
    runtime: &'a tokio::runtime::Runtime,
    context: &'a Arc<Context>,
    database: &'a Path,
    port: u16,
}

trait IntegrationCategory {
    #[cfg_attr(not(test), allow(dead_code))]
    fn id(&self) -> &'static str;
    fn label(&self) -> &'static str;
    fn summary(&self, env: &IntegrationEnv<'_>) -> String;
    fn open(&self, env: &IntegrationEnv<'_>) -> Result<Option<String>, String>;
}

fn categories() -> Vec<Box<dyn IntegrationCategory>> {
    vec![
        Box::new(MailCategory),
        Box::new(DesktopCategory),
        Box::new(ExtensionCategory),
        Box::new(DevicesCategory),
    ]
}

/// Interactive `[i] Integrations` loop. Returns an optional status message for the dashboard.
pub(super) fn run(
    runtime: &tokio::runtime::Runtime,
    context: &Arc<Context>,
    database: &Path,
    port: u16,
) -> Result<Option<String>, String> {
    let env = IntegrationEnv {
        runtime,
        context,
        database,
        port,
    };
    let registered = categories();
    let mut last_notice: Option<String> = None;

    loop {
        ui::draw_banner(Some("Integrations"));
        if let Some(note) = &last_notice {
            ui::notice(Tone::Ok, note);
            println!();
        }

        let rows: Vec<Vec<Cell>> = registered
            .iter()
            .map(|c| vec![Cell::styled(c.label(), Tone::Bright), Cell::plain(c.summary(&env))])
            .collect();
        ui::table(&["Category", "Status"], &rows);
        println!();

        let mut options: Vec<Choice<Option<usize>>> = registered
            .iter()
            .enumerate()
            .map(|(idx, c)| Choice::new(Some(idx), format!("{} — {}", c.label(), c.summary(&env))))
            .collect();
        options.push(Choice::new(None, "← Back to dashboard"));

        match ui::choose("Open an integration", &options, Some(0)) {
            Ok(Some(idx)) => {
                if let Some(note) = registered[idx].open(&env)? {
                    last_notice = Some(note);
                }
            }
            Ok(None) | Err(Abort::Back | Abort::Later) => return Ok(last_notice),
            Err(Abort::Error(err)) => return Err(err),
        }
    }
}

/// Direct entry points for deep-links and Settings shortcuts.
pub(super) fn open_category(
    id: &str,
    runtime: &tokio::runtime::Runtime,
    context: &Arc<Context>,
    database: &Path,
    port: u16,
) -> Result<Option<String>, String> {
    let env = IntegrationEnv {
        runtime,
        context,
        database,
        port,
    };
    for cat in categories() {
        if cat.id() == id {
            return cat.open(&env);
        }
    }
    Ok(None)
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
        let mut banner_notice: Option<(Tone, String)> = None;

        loop {
            let ov = env
                .runtime
                .block_on(mail_service::overview(env.context))
                .map_err(|e| e.message)?;

            ui::draw_banner(Some("Integrations · Mail"));
            if let Some((tone, msg)) = banner_notice.take() {
                ui::notice(tone, &msg);
                println!();
            }

            let mode = if ov.config.driver == AUTO_DRIVER {
                format!("{} (auto)", ov.status.driver_label)
            } else {
                ov.status.driver_label.clone()
            };
            let caps = ov.status.capabilities.summary_labels().join(" · ");
            let digest_to = if ov.config.digest_to.trim().is_empty() {
                "account default"
            } else {
                ov.config.digest_to.trim()
            };
            let digest_summary = format!(
                "{} (min {}%, to: {}, closed: {})",
                if ov.config.digest_enabled { "enabled" } else { "disabled" },
                ov.config.digest_min_score,
                digest_to,
                if ov.config.digest_include_closed { "yes" } else { "no" },
            );

            let mut kv = vec![
                ("Active provider", mode, Tone::Accent),
                (
                    "Status",
                    ov.status.summary.clone(),
                    if ov.status.available { Tone::Ok } else { Tone::Warn },
                ),
            ];
            if !caps.is_empty() {
                kv.push(("Supports", caps, Tone::Normal));
            }
            kv.push(("Digests", digest_summary, Tone::Normal));
            ui::kv_table(&kv);
            println!();

            #[derive(Clone, Copy)]
            enum MailAction {
                SwitchProvider,
                TideMailOptions,
                Digests,
                PreviewDigest,
                SendDigest,
                InboxReplies,
                SyncReplies,
                InboxAlerts,
                InboxCustom,
                CreateDraft,
                Back,
            }

            let mut options = vec![Choice::new(MailAction::SwitchProvider, "Switch mail provider…")];
            if ov.resolved_driver == tidemail::ID {
                options.push(Choice::new(
                    MailAction::TideMailOptions,
                    "Configure TideMail account / executable…",
                ));
            }
            options.push(Choice::new(MailAction::Digests, "Configure match digests…"));
            if ov.status.capabilities.send && ov.status.available {
                options.push(Choice::new(MailAction::PreviewDigest, "Preview match digest (dry run)"));
                options.push(Choice::new(MailAction::SendDigest, "Send test match digest"));
            }
            if ov.status.capabilities.read_inbox && ov.status.available {
                options.push(Choice::new(
                    MailAction::InboxReplies,
                    "Inbox: company replies (and auto-mark outcomes)",
                ));
                options.push(Choice::new(
                    MailAction::SyncReplies,
                    "Sync reply statuses now (auto-mark + notifications)",
                ));
                options.push(Choice::new(MailAction::InboxAlerts, "Inbox: job alerts"));
                options.push(Choice::new(MailAction::InboxCustom, "Inbox: custom search…"));
            }
            if ov.status.capabilities.create_draft && ov.status.available {
                options.push(Choice::new(
                    MailAction::CreateDraft,
                    "Create application draft for a shortlist match…",
                ));
            }
            options.push(Choice::new(MailAction::Back, "← Back"));

            let action = match ui::choose("Mail actions", &options, Some(0)) {
                Ok(a) => a,
                Err(Abort::Back | Abort::Later) => return Ok(last_notice),
                Err(Abort::Error(err)) => return Err(err),
            };

            match action {
                MailAction::Back => return Ok(last_notice),
                MailAction::SwitchProvider => {
                    let mut p_opts: Vec<Choice<String>> = vec![Choice::new(
                        AUTO_DRIVER.to_string(),
                        format!(
                            "auto{} — Pick best installed provider",
                            if ov.config.driver == AUTO_DRIVER { " [selected]" } else { "" }
                        ),
                    )];
                    let mut default_idx = 0usize;
                    for (idx, driver) in ov.available_drivers.iter().enumerate() {
                        let mut tags = Vec::new();
                        if ov.config.driver == driver.id {
                            tags.push("selected");
                            default_idx = idx + 1;
                        }
                        if ov.resolved_driver == driver.id {
                            tags.push("active");
                        }
                        let tag = if tags.is_empty() {
                            String::new()
                        } else {
                            format!(" [{}]", tags.join(", "))
                        };
                        p_opts.push(Choice::new(
                            driver.id.clone(),
                            format!("{} ({}){} — {}", driver.label, driver.id, tag, driver.description),
                        ));
                    }
                    match ui::choose("Select mail provider", &p_opts, Some(default_idx)) {
                        Ok(driver_id) => {
                            let mut cfg = ov.config.clone();
                            cfg.driver = driver_id.clone();
                            match env.runtime.block_on(mail_service::save_config(env.context, cfg)) {
                                Ok(updated) => {
                                    let note = if driver_id == AUTO_DRIVER {
                                        format!("Mail driver set to auto ({}).", updated.status.driver_label)
                                    } else {
                                        format!(
                                            "Mail driver set to {}. {}",
                                            updated.status.driver_label, updated.status.summary
                                        )
                                    };
                                    last_notice = Some(note.clone());
                                    banner_notice = Some((Tone::Ok, note));
                                }
                                Err(err) => banner_notice = Some((Tone::Err, err.message)),
                            }
                        }
                        Err(Abort::Back) => {}
                        Err(Abort::Later) => return Ok(last_notice),
                        Err(Abort::Error(err)) => return Err(err),
                    }
                }
                MailAction::TideMailOptions => {
                    let mut cfg = ov.config.clone();
                    let cur_acc = cfg.driver_option_str(tidemail::ID, "account");
                    let cur_exe = cfg.driver_option_str(tidemail::ID, "executable");

                    let resolved_acc = if !ov.status.accounts.is_empty() {
                        let mut acc_opts = vec![Choice::new(String::new(), "Account default (auto)")];
                        let mut def = 0usize;
                        for (idx, acc) in ov.status.accounts.iter().enumerate() {
                            if !cur_acc.is_empty()
                                && (cur_acc == acc.id || cur_acc.eq_ignore_ascii_case(&acc.name))
                            {
                                def = idx + 1;
                            }
                            let label = if acc.is_default {
                                format!("{} [default]", acc.display_label())
                            } else {
                                acc.display_label()
                            };
                            acc_opts.push(Choice::new(acc.id.clone(), label));
                        }
                        match ui::choose("TideMail account", &acc_opts, Some(def)) {
                            Ok(val) => val,
                            Err(Abort::Back) => continue,
                            Err(Abort::Later) => return Ok(last_notice),
                            Err(Abort::Error(err)) => return Err(err),
                        }
                    } else {
                        match ui::input("TideMail account (blank for default)", "", &cur_acc, true) {
                            Ok(val) => val,
                            Err(Abort::Back) => continue,
                            Err(Abort::Later) => return Ok(last_notice),
                            Err(Abort::Error(err)) => return Err(err),
                        }
                    };

                    let exe = match ui::input(
                        "TideMail executable path",
                        "Leave empty to auto-detect",
                        &cur_exe,
                        true,
                    ) {
                        Ok(val) => val,
                        Err(Abort::Back) => continue,
                        Err(Abort::Later) => return Ok(last_notice),
                        Err(Abort::Error(err)) => return Err(err),
                    };

                    cfg.set_driver_option(tidemail::ID, "account", resolved_acc);
                    cfg.set_driver_option(tidemail::ID, "executable", exe);
                    match env.runtime.block_on(mail_service::save_config(env.context, cfg)) {
                        Ok(updated) => {
                            let note = format!("Saved TideMail settings. {}", updated.status.summary);
                            last_notice = Some(note.clone());
                            banner_notice = Some((Tone::Ok, note));
                        }
                        Err(err) => banner_notice = Some((Tone::Err, err.message)),
                    }
                }
                MailAction::Digests => {
                    let mut cfg = ov.config.clone();
                    cfg.digest_enabled = match ui::confirm(
                        "Email a digest after scans find good matches?",
                        cfg.digest_enabled,
                        "Yes",
                        "No",
                    ) {
                        Ok(v) => v,
                        Err(Abort::Back) => continue,
                        Err(Abort::Later) => return Ok(last_notice),
                        Err(Abort::Error(err)) => return Err(err),
                    };
                    cfg.digest_to = match ui::input(
                        "Send digests to",
                        "Leave empty for account default",
                        &cfg.digest_to,
                        true,
                    ) {
                        Ok(v) => v,
                        Err(Abort::Back) => continue,
                        Err(Abort::Later) => return Ok(last_notice),
                        Err(Abort::Error(err)) => return Err(err),
                    };
                    let score_raw = match ui::input(
                        "Minimum match score (%)",
                        "0–100",
                        &cfg.digest_min_score.to_string(),
                        false,
                    ) {
                        Ok(v) => v,
                        Err(Abort::Back) => continue,
                        Err(Abort::Later) => return Ok(last_notice),
                        Err(Abort::Error(err)) => return Err(err),
                    };
                    match score_raw.trim().parse::<i64>() {
                        Ok(score) => cfg.digest_min_score = score,
                        Err(_) => {
                            banner_notice = Some((Tone::Err, "Enter a whole number between 0 and 100.".into()));
                            continue;
                        }
                    }
                    cfg.digest_include_closed = match ui::confirm(
                        "Include shortlisted jobs that closed?",
                        cfg.digest_include_closed,
                        "Yes",
                        "No",
                    ) {
                        Ok(v) => v,
                        Err(Abort::Back) => continue,
                        Err(Abort::Later) => return Ok(last_notice),
                        Err(Abort::Error(err)) => return Err(err),
                    };
                    match env.runtime.block_on(mail_service::save_config(env.context, cfg)) {
                        Ok(_) => {
                            let note = "Saved match digest settings.".to_string();
                            last_notice = Some(note.clone());
                            banner_notice = Some((Tone::Ok, note));
                        }
                        Err(err) => banner_notice = Some((Tone::Err, err.message)),
                    }
                }
                MailAction::PreviewDigest | MailAction::SendDigest => {
                    let dry_run = matches!(action, MailAction::PreviewDigest);
                    if !dry_run {
                        match ui::confirm("Send a test match digest email now?", false, "Send now", "Cancel") {
                            Ok(true) => {}
                            Ok(false) | Err(Abort::Back) => continue,
                            Err(Abort::Later) => return Ok(last_notice),
                            Err(Abort::Error(err)) => return Err(err),
                        }
                    }
                    let res = env.runtime.block_on(ui::spin(
                        if dry_run { "Building digest preview…" } else { "Sending digest email…" },
                        mail_service::send_manual_digest(env.context, dry_run),
                    ));
                    match res {
                        Ok(res) => {
                            let content = format!(
                                "{}\n\nTo: {}\nSubject: {}\n\n{}",
                                res.outcome.summary, res.recipient, res.subject, res.body
                            );
                            let _ = ui::pager("Match digest", &content);
                            last_notice = Some(res.outcome.summary.clone());
                            banner_notice = Some((Tone::Ok, res.outcome.summary));
                        }
                        Err(err) => banner_notice = Some((Tone::Err, err.message)),
                    }
                }
                MailAction::SyncReplies => {
                    let res = env.runtime.block_on(ui::spin(
                        "Syncing reply statuses…",
                        replies::sync_replies(env.context),
                    ));
                    match res {
                        Ok(report) => {
                            let mut summary = report.summary();
                            if !report.updates.is_empty() {
                                summary.push_str(" Reported in JobFinder notifications.");
                            }
                            last_notice = Some(summary.clone());
                            banner_notice = Some((Tone::Ok, summary));
                        }
                        Err(err) => banner_notice = Some((Tone::Err, err.message)),
                    }
                }
                MailAction::InboxReplies | MailAction::InboxAlerts | MailAction::InboxCustom => {
                    if matches!(action, MailAction::InboxReplies)
                        && let Ok(report) = env.runtime.block_on(replies::sync_replies(env.context))
                        && !report.updates.is_empty()
                    {
                        let mut summary = report.summary();
                        summary.push_str(" Reported in JobFinder notifications.");
                        last_notice = Some(summary.clone());
                        banner_notice = Some((Tone::Ok, summary));
                    }
                    let preset = match action {
                        MailAction::InboxReplies => InboxPreset::CompanyReplies,
                        MailAction::InboxAlerts => InboxPreset::JobAlerts,
                        _ => match ui::input("Search inbox for", "Company, title, or keyword", "", false) {
                            Ok(q) if !q.is_empty() => InboxPreset::Custom(q),
                            Ok(_) | Err(Abort::Back) => continue,
                            Err(Abort::Later) => return Ok(last_notice),
                            Err(Abort::Error(err)) => return Err(err),
                        },
                    };
                    browse_inbox(env, preset)?;
                }
                MailAction::CreateDraft => {
                    let Some(match_id) = env
                        .runtime
                        .block_on(shortlist::pick_match_id(env.context, "Pick a shortlist match for draft"))?
                    else {
                        continue;
                    };
                    match env.runtime.block_on(mail_service::create_application_draft_for_match(
                        env.context,
                        match_id,
                        false,
                    )) {
                        Ok(outcome) => {
                            last_notice = Some(outcome.summary.clone());
                            banner_notice = Some((Tone::Ok, outcome.summary));
                        }
                        Err(err) => banner_notice = Some((Tone::Err, err.message)),
                    }
                }
            }
        }
    }
}

fn browse_inbox(env: &IntegrationEnv<'_>, preset: InboxPreset) -> Result<(), String> {
    let found = match env.runtime.block_on(ui::spin(
        "Reading cached inbox…",
        mail_service::search_inbox(env.context, preset),
    )) {
        Ok(found) => found,
        Err(err) => {
            ui::notice(Tone::Err, &err.message);
            let _ = ui::pause("Press Enter to continue");
            return Ok(());
        }
    };

    loop {
        ui::draw_banner(Some(&format!("{} ({})", found.heading, found.driver)));
        ui::paragraph(&found.note, Tone::Muted);
        println!();
        if found.messages.is_empty() {
            ui::notice(Tone::Muted, "No matching messages found in the cached inbox.");
            let _ = ui::pause("Press Enter to return");
            return Ok(());
        }

        let mut options: Vec<Choice<Option<usize>>> = found
            .messages
            .iter()
            .enumerate()
            .map(|(idx, msg)| {
                let unread = if msg.read { " " } else { "●" };
                let date = msg.date.split('T').next().unwrap_or(&msg.date);
                let tag = msg
                    .matched_tag
                    .as_deref()
                    .map(|t| format!("[{t}] "))
                    .unwrap_or_default();
                Choice::new(Some(idx), format!("{unread} {date} · {tag}{} — {}", msg.from, msg.subject))
            })
            .collect();
        options.push(Choice::new(None, "← Back to Mail"));

        match ui::choose("Select a message to read", &options, Some(0)) {
            Ok(Some(idx)) => {
                let msg = &found.messages[idx];
                match env.runtime.block_on(mail_service::read_message(env.context, &msg.id)) {
                    Ok(detail) => {
                        let body = format!(
                            "Subject: {}\nFrom:    {}\nDate:    {}\n\n{}",
                            detail.summary.subject, detail.summary.from, detail.summary.date, detail.text_body
                        );
                        let _ = ui::pager(&detail.summary.subject, &body);
                    }
                    Err(err) => {
                        ui::notice(Tone::Err, &err.message);
                        let _ = ui::pause("Press Enter to continue");
                    }
                }
            }
            Ok(None) | Err(Abort::Back | Abort::Later) => return Ok(()),
            Err(Abort::Error(err)) => return Err(err),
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
        let widget = match omarchy::status() {
            omarchy::Status::Installed(_) => "Omarchy widget installed",
            omarchy::Status::Available => "Omarchy widget available",
            omarchy::Status::Unavailable => "No desktop bar providers detected",
        };
        if workspace::omarchy_hyprland() {
            format!("{widget} · scan browser: {}", workspace::effective().label())
        } else {
            widget.to_string()
        }
    }

    fn open(&self, env: &IntegrationEnv<'_>) -> Result<Option<String>, String> {
        let mut last_notice: Option<String> = None;
        let mut banner_notice: Option<(Tone, String)> = None;

        loop {
            ui::draw_banner(Some("Integrations · Desktop"));
            if let Some((tone, msg)) = banner_notice.take() {
                ui::notice(tone, &msg);
                println!();
            }

            let status = omarchy::status();
            let on_hyprland = workspace::omarchy_hyprland();

            let mut rows = Vec::new();
            match &status {
                omarchy::Status::Installed(path) => {
                    rows.push(("Omarchy widget", "✓ Installed".into(), Tone::Ok));
                    rows.push(("Plugin path", path.display().to_string(), Tone::Normal));
                }
                omarchy::Status::Available => {
                    rows.push(("Omarchy widget", "Available".into(), Tone::Accent));
                    rows.push((
                        "Includes",
                        "Live scan progress, tasks, notifications, and shortlist in the Omarchy bar".into(),
                        Tone::Normal,
                    ));
                }
                omarchy::Status::Unavailable if !on_hyprland => {
                    ui::notice(Tone::Muted, "Omarchy is not detected in this session.");
                    let _ = ui::pause("Press Enter to return");
                    return Ok(last_notice);
                }
                omarchy::Status::Unavailable => {
                    rows.push(("Omarchy widget", "Unavailable".into(), Tone::Muted));
                }
            }
            if on_hyprland {
                rows.push(("Scan browser", workspace::effective().label(), Tone::Accent));
            }
            ui::kv_table(&rows);
            println!();

            #[derive(Clone, Copy)]
            enum Action {
                InstallWidget,
                ScanWorkspace,
                Back,
            }

            let mut options = Vec::new();
            if matches!(status, omarchy::Status::Available) {
                options.push(Choice::new(Action::InstallWidget, "Install Omarchy scan widget"));
            }
            if on_hyprland {
                options.push(Choice::new(
                    Action::ScanWorkspace,
                    "Configure scan browser workspace…",
                ));
            }
            options.push(Choice::new(Action::Back, "← Back"));

            match ui::choose("Desktop integration", &options, Some(0)) {
                Ok(Action::InstallWidget) => {
                    match ui::confirm(super::INSTALL_QUESTION, true, "Install widget", "Cancel") {
                        Ok(true) => match omarchy::install(env.database, Some(env.port)) {
                            Ok(()) => {
                                let note = "JobFinder was added to the Omarchy bar.".to_string();
                                last_notice = Some(note.clone());
                                banner_notice = Some((Tone::Ok, note));
                            }
                            Err(err) => banner_notice = Some((Tone::Err, err)),
                        },
                        Ok(false) | Err(Abort::Back) => {}
                        Err(Abort::Later) => return Ok(last_notice),
                        Err(Abort::Error(err)) => return Err(err),
                    }
                }
                Ok(Action::ScanWorkspace) => {
                    ui::draw_banner(Some("Integrations · Desktop"));
                    match setup::prompt_scan_workspace(&workspace::effective()) {
                        Ok(chosen) => match workspace::save(&chosen) {
                            Ok(()) => {
                                let note = format!("Scan browser set to {}.", chosen.label());
                                last_notice = Some(note.clone());
                                banner_notice = Some((Tone::Ok, note));
                            }
                            Err(err) => banner_notice = Some((Tone::Err, err)),
                        },
                        Err(Abort::Back) => {}
                        Err(Abort::Later) => return Ok(last_notice),
                        Err(Abort::Error(err)) => return Err(err),
                    }
                }
                Ok(Action::Back) | Err(Abort::Back | Abort::Later) => return Ok(last_notice),
                Err(Abort::Error(err)) => return Err(err),
            }
        }
    }
}

struct ExtensionCategory;

impl IntegrationCategory for ExtensionCategory {
    fn id(&self) -> &'static str {
        "extension"
    }

    fn label(&self) -> &'static str {
        "Jobnet extension"
    }

    fn summary(&self, env: &IntegrationEnv<'_>) -> String {
        match &env.context.extension_folder {
            Ok(folder) => format!("v{} · {}", extension::version(), folder.display()),
            Err(why) => format!("error: {why}"),
        }
    }

    fn open(&self, env: &IntegrationEnv<'_>) -> Result<Option<String>, String> {
        let mut banner_notice: Option<(Tone, String)> = None;

        loop {
            ui::draw_banner(Some("Integrations · Jobnet browser extension"));
            if let Some((tone, msg)) = banner_notice.take() {
                ui::notice(tone, &msg);
                println!();
            }

            let folder_display = match &env.context.extension_folder {
                Ok(p) => p.display().to_string(),
                Err(why) => format!("Unavailable: {why}"),
            };
            ui::kv_table(&[
                ("Extension version", format!("v{}", extension::version()), Tone::Bright),
                ("Unpacked folder", folder_display.clone(), Tone::Accent),
                ("Browser page", extension::EDGE_EXTENSIONS_PAGE.to_string(), Tone::Normal),
            ]);
            println!();
            ui::card(
                Some("How to load the extension"),
                &[
                    "1. Open edge://extensions (or chrome://extensions) and enable Developer mode.".into(),
                    "2. Click 'Load unpacked' and select the folder path shown above.".into(),
                    "3. Keep JobFinder running while using Jobnet.".into(),
                    "4. Use it on Jobnet to log applied shortlist matches and send job posts straight to JobFinder."
                        .into(),
                ],
                Tone::Normal,
            );
            println!();

            #[derive(Clone, Copy)]
            enum Pick {
                CopyFolder,
                OpenEdge,
                Back,
            }
            let mut options = Vec::new();
            if env.context.extension_folder.is_ok() {
                options.push(Choice::new(Pick::CopyFolder, "Copy unpacked folder path to clipboard"));
                options.push(Choice::new(
                    Pick::OpenEdge,
                    "Copy folder path & open Edge extensions page",
                ));
            }
            options.push(Choice::new(Pick::Back, "← Back"));

            match ui::choose("Jobnet extension", &options, Some(0)) {
                Ok(Pick::Back) | Err(Abort::Back | Abort::Later) => return Ok(None),
                Ok(Pick::CopyFolder) => {
                    if let Ok(path) = &env.context.extension_folder {
                        match ui::copy_to_clipboard(&path.display().to_string()) {
                            Ok(_) => banner_notice = Some((Tone::Ok, "Copied extension folder path.".into())),
                            Err(err) => banner_notice = Some((Tone::Warn, err)),
                        }
                    }
                }
                Ok(Pick::OpenEdge) => {
                    if let Ok(path) = &env.context.extension_folder {
                        let _ = ui::copy_to_clipboard(&path.display().to_string());
                    }
                    match extension::open_extensions_page() {
                        Ok(()) => banner_notice = Some((Tone::Ok, "Opened Edge extensions page.".into())),
                        Err(err) => {
                            banner_notice = Some((
                                Tone::Warn,
                                format!("Folder copied. Open {} in your browser ({err}).", extension::EDGE_EXTENSIONS_PAGE),
                            ))
                        }
                    }
                }
                Err(Abort::Error(err)) => return Err(err),
            }
        }
    }
}

struct DevicesCategory;

impl IntegrationCategory for DevicesCategory {
    fn id(&self) -> &'static str {
        "devices"
    }

    fn label(&self) -> &'static str {
        "Paired devices"
    }

    fn summary(&self, env: &IntegrationEnv<'_>) -> String {
        let count = env
            .runtime
            .block_on(device_service::devices(env.context))
            .map(|d| d.len())
            .unwrap_or(0);
        if count == 0 {
            "No paired phone/tablet".into()
        } else if count == 1 {
            "1 paired device".into()
        } else {
            format!("{count} paired devices")
        }
    }

    fn open(&self, env: &IntegrationEnv<'_>) -> Result<Option<String>, String> {
        let mut notice: Option<(Tone, String)> = None;
        let mut pairing_link: Option<String> = None;

        loop {
            let now = chrono::Utc::now().timestamp();
            let ts = env.runtime.block_on(tailscale::state(env.context, DEVICE_PORT, now));
            let devices = env
                .runtime
                .block_on(device_service::devices(env.context))
                .map_err(|e| e.message)?;
            let not_listening = env
                .context
                .devices
                .not_listening
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .clone();

            ui::draw_banner(Some("Integrations · Paired devices"));
            ui::notice(Tone::Normal, "Keep JobFinder running for device sync.");
            if let Some(why) = &not_listening {
                ui::notice(Tone::Warn, why);
                println!();
            }
            if let Some((tone, msg)) = notice.take() {
                ui::notice(tone, &msg);
                println!();
            }

            let (ts_text, ts_tone, can_serve) = match &ts {
                TailscaleState::Missing(why) => (format!("Not installed ({why})"), Tone::Warn, false),
                TailscaleState::NotRunning(st) => (format!("Not connected ({st})"), Tone::Warn, false),
                TailscaleState::Running { name, serving: true } => (
                    format!("✓ Ready at https://{name}:{DEVICE_PORT}"),
                    Tone::Ok,
                    false,
                ),
                TailscaleState::Running { name, serving: false } => (
                    format!("Running ({name}), needs `tailscale serve`"),
                    Tone::Warn,
                    true,
                ),
            };
            ui::kv_table(&[
                ("Tailscale", ts_text, ts_tone),
                ("Paired devices", devices.len().to_string(), Tone::Bright),
            ]);

            if !devices.is_empty() {
                println!();
                let rows: Vec<Vec<Cell>> = devices
                    .iter()
                    .map(|d| {
                        let seen = d
                            .last_seen_at
                            .map(dates::moment)
                            .unwrap_or_else(|| "never".into());
                        vec![
                            Cell::styled(d.name.clone(), Tone::Bright),
                            Cell::plain(dates::day(d.paired_at)),
                            Cell::styled(seen, Tone::Muted),
                        ]
                    })
                    .collect();
                ui::table(&["Device", "Paired", "Last seen"], &rows);
            }

            if let Some(link) = &pairing_link {
                println!();
                let minutes = PAIRING_CODE_SECONDS / 60;
                let host = PairingLink::parse(link).map(|l| l.address()).unwrap_or_default();
                ui::card(
                    Some("One-time pairing link"),
                    &[
                        link.clone(),
                        format!("Valid once for {minutes} minutes · reaches {host}"),
                    ],
                    Tone::Accent,
                );
            }
            println!();

            #[derive(Clone, Copy)]
            enum Pick {
                Pair,
                CopyLink,
                Serve,
                Remove(i64),
                Refresh,
                Back,
            }

            let mut options = vec![Choice::new(
                Pick::Pair,
                if pairing_link.is_some() {
                    "Generate a new pairing code / QR"
                } else {
                    "Show a pairing code / QR"
                },
            )];
            if pairing_link.is_some() {
                options.push(Choice::new(Pick::CopyLink, "Copy pairing link to clipboard"));
            }
            if can_serve {
                options.push(Choice::new(Pick::Serve, "Set up tailscale serve"));
            }
            for d in &devices {
                options.push(Choice::new(Pick::Remove(d.id), format!("Remove device: {}", d.name)));
            }
            options.push(Choice::new(Pick::Refresh, "Refresh device list"));
            options.push(Choice::new(Pick::Back, "← Back"));

            match ui::choose("Paired devices", &options, Some(0)) {
                Ok(Pick::Back) | Err(Abort::Back | Abort::Later) => return Ok(None),
                Ok(Pick::Refresh) => {}
                Ok(Pick::Pair) => match device_service::new_pairing_link(env.context, now) {
                    Ok(link) => {
                        let link = link.to_link();
                        let _ = ui::show_pairing_qr(&link);
                        pairing_link = Some(link);
                        notice = Some((Tone::Ok, "Generated one-time pairing code.".into()));
                    }
                    Err(err) => notice = Some((Tone::Err, err.message)),
                },
                Ok(Pick::CopyLink) => {
                    if let Some(link) = &pairing_link {
                        match ui::copy_to_clipboard(link) {
                            Ok(_) => notice = Some((Tone::Ok, "Copied pairing link.".into())),
                            Err(err) => notice = Some((Tone::Warn, err)),
                        }
                    }
                }
                Ok(Pick::Serve) => match env.runtime.block_on(tailscale::serve(DEVICE_PORT)) {
                    Ok(()) => notice = Some((Tone::Ok, "Configured tailscale serve for JobFinder.".into())),
                    Err(why) => notice = Some((
                        Tone::Warn,
                        format!("{why} Run: {}", tailscale::serve_command(DEVICE_PORT)),
                    )),
                },
                Ok(Pick::Remove(id)) => {
                    if matches!(ui::confirm("Remove this paired device?", false, "Remove", "Cancel"), Ok(true)) {
                        match env.runtime.block_on(device_service::remove(env.context, id)) {
                            Ok(()) => notice = Some((Tone::Ok, "Device removed.".into())),
                            Err(err) => notice = Some((Tone::Err, err.message)),
                        }
                    }
                }
                Err(Abort::Error(err)) => return Err(err),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn integrations_registry_includes_all_categories() {
        let ids: Vec<&str> = categories().iter().map(|c| c.id()).collect();
        assert_eq!(ids, vec!["mail", "desktop", "extension", "devices"]);
    }
}
