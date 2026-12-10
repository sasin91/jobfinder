//! Settings & App Updates screen (`desktop/settings_screen.rs` + `desktop/updates.rs` parity).

use jobfinder::app_update::{self, Update};
use jobfinder::context::Context;
use jobfinder::job_scan::scan_service;

use super::ui::{self, Abort, Choice, Tone};

/// Navigation destination requested from Settings.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Target {
    Back,
    QuitForUpdate,
    Email,
    Writing,
    LanguageModels,
    LocalModels,
    Taxonomy,
    JobSearches,
    Companies,
    Setup,
    Extension,
    Devices,
    DesktopIntegration,
}

pub(super) async fn run(context: &Context) -> Result<(Target, Option<String>), String> {
    let mut available: Option<Update> = None;
    let mut notice: Option<(Tone, String)> = None;

    loop {
        ui::draw_banner(Some("Settings & Updates"));
        if let Some((tone, msg)) = notice.take() {
            ui::notice(tone, &msg);
            println!();
        }

        let db_path = if context.database.path.is_empty() {
            "In memory".to_string()
        } else {
            context.database.path.clone()
        };
        let update_status = if let Some(u) = &available {
            format!("Update available: v{}", u.version)
        } else if app_update::supported() {
            format!("v{} (auto-update supported)", app_update::VERSION)
        } else {
            format!("v{} (managed by package/build)", app_update::VERSION)
        };

        let auto_write_top = scan_service::auto_write_top(context.db())
            .await
            .unwrap_or(scan_service::DEFAULT_AUTO_WRITE_TOP);

        ui::kv_table(&[
            ("Version", update_status, if available.is_some() { Tone::Ok } else { Tone::Bright }),
            ("Database", db_path, Tone::Normal),
            (
                "Auto-write top",
                if auto_write_top == 0 {
                    "Off (0)".into()
                } else {
                    format!("Top {auto_write_top} per scan (after matching)")
                },
                if auto_write_top == 0 { Tone::Muted } else { Tone::Normal },
            ),
            (
                "Game mode",
                if context.game_mode.manual() {
                    "Manual game mode ON".into()
                } else if context.game_mode.running() {
                    "Auto-detected game running".into()
                } else {
                    "Off".into()
                },
                if context.game_mode.running() { Tone::Ok } else { Tone::Muted },
            ),
        ]);
        println!();

        #[derive(Clone, Copy)]
        enum Pick {
            CheckUpdate,
            InstallUpdate,
            Email,
            Writing,
            LanguageModels,
            LocalModels,
            Taxonomy,
            JobSearches,
            Companies,
            Setup,
            Extension,
            Devices,
            DesktopIntegration,
            AutoWriteTop,
            ToggleGameMode,
            Back,
        }

        let mut options = Vec::new();
        if let Some(u) = &available {
            options.push(Choice::new(
                Pick::InstallUpdate,
                format!("Download and install v{} now", u.version),
            ));
        }
        options.push(Choice::new(Pick::CheckUpdate, "Check for updates"));
        options.push(Choice::new(Pick::Email, "Email (provider, digests, inbox)"));
        options.push(Choice::new(Pick::Writing, "Writing & Profile (prompts, style wizard, CV)"));
        options.push(Choice::new(Pick::LanguageModels, "Language models (API keys, task routing)"));
        options.push(Choice::new(Pick::LocalModels, "Local models (llama.cpp downloads, folder)"));
        options.push(Choice::new(Pick::Taxonomy, "Taxonomy (learned & shipped skills)"));
        options.push(Choice::new(Pick::JobSearches, "Job searches"));
        options.push(Choice::new(Pick::Companies, "Companies"));
        options.push(Choice::new(Pick::Setup, "Setup wizard"));
        options.push(Choice::new(Pick::Extension, "Jobnet browser extension"));
        options.push(Choice::new(Pick::Devices, "Paired devices (Tailscale & QR)"));
        options.push(Choice::new(Pick::DesktopIntegration, "Desktop & Omarchy integration"));
        options.push(Choice::new(
            Pick::AutoWriteTop,
            format!(
                "Auto-write top matches per scan ({})…",
                if auto_write_top == 0 {
                    "off".to_string()
                } else {
                    format!("top {auto_write_top}")
                }
            ),
        ));
        options.push(Choice::new(
            Pick::ToggleGameMode,
            if context.game_mode.manual() {
                "End manual game mode"
            } else {
                "Enable manual game mode"
            },
        ));
        options.push(Choice::new(Pick::Back, "← Back to dashboard"));

        match ui::choose("Settings", &options, Some(0)) {
            Ok(Pick::Back) | Err(Abort::Back | Abort::Later) => return Ok((Target::Back, None)),
            Ok(Pick::CheckUpdate) => {
                match ui::spin("Checking GitHub for updates…", Box::pin(app_update::check())).await {
                    Ok(Some(upd)) => {
                        notice = Some((Tone::Ok, format!("JobFinder v{} is available.", upd.version)));
                        available = Some(upd);
                    }
                    Ok(None) => {
                        notice = Some((
                            Tone::Ok,
                            format!("JobFinder v{} is up to date.", app_update::VERSION),
                        ));
                    }
                    Err(why) => notice = Some((Tone::Warn, why)),
                }
            }
            Ok(Pick::InstallUpdate) => {
                if let Some(upd) = available.clone() {
                    if !app_update::supported() {
                        notice = Some((
                            Tone::Warn,
                            "In-place update isn't supported for this build; update via your package manager or GitHub release."
                                .into(),
                        ));
                        continue;
                    }
                    match ui::spin(
                        &format!("Downloading JobFinder v{}…", upd.version),
                        Box::pin(app_update::download(upd)),
                    )
                    .await
                    {
                        Ok(staged) => match staged.apply() {
                            Ok(()) => {
                                return Ok((
                                    Target::QuitForUpdate,
                                    Some("Update installed. Restart JobFinder.".into()),
                                ));
                            }
                            Err(why) => notice = Some((Tone::Err, why)),
                        },
                        Err(why) => notice = Some((Tone::Err, why)),
                    }
                }
            }
            Ok(Pick::AutoWriteTop) => {
                ui::draw_banner(Some("Automatic writing after a scan"));
                ui::paragraph(
                    "After matching all posts in a scan, JobFinder writes tailored résumés and applications for up to this many top qualifying matches (default 3; 0 turns automatic writing off).",
                    Tone::Muted,
                );
                println!();
                if let Ok(typed) = ui::input(
                    "Top matches to auto-write per scan",
                    "0–100 (default 3; 0 = off)",
                    &auto_write_top.to_string(),
                    false,
                ) {
                    match scan_service::parse_auto_write_top(&typed) {
                        Ok(limit) => match scan_service::save_auto_write_top(context.db(), limit).await {
                            Ok(()) => {
                                let msg = if limit == 0 {
                                    "Automatic writing after scans turned off.".into()
                                } else {
                                    format!(
                                        "Scans will write résumés and applications for the top {limit} qualifying match(es)."
                                    )
                                };
                                notice = Some((Tone::Ok, msg));
                            }
                            Err(err) => notice = Some((Tone::Err, err.message)),
                        },
                        Err(why) => notice = Some((Tone::Err, why)),
                    }
                }
            }
            Ok(Pick::ToggleGameMode) => {
                let next = !context.game_mode.manual();
                context.game_mode.set_manual(next);
                notice = Some((
                    Tone::Ok,
                    if next {
                        "Manual game mode enabled.".into()
                    } else {
                        "Returned to automatic game detection.".into()
                    },
                ));
            }
            Ok(Pick::Email) => return Ok((Target::Email, None)),
            Ok(Pick::Writing) => return Ok((Target::Writing, None)),
            Ok(Pick::LanguageModels) => return Ok((Target::LanguageModels, None)),
            Ok(Pick::LocalModels) => return Ok((Target::LocalModels, None)),
            Ok(Pick::Taxonomy) => return Ok((Target::Taxonomy, None)),
            Ok(Pick::JobSearches) => return Ok((Target::JobSearches, None)),
            Ok(Pick::Companies) => return Ok((Target::Companies, None)),
            Ok(Pick::Setup) => return Ok((Target::Setup, None)),
            Ok(Pick::Extension) => return Ok((Target::Extension, None)),
            Ok(Pick::Devices) => return Ok((Target::Devices, None)),
            Ok(Pick::DesktopIntegration) => return Ok((Target::DesktopIntegration, None)),
            Err(Abort::Error(err)) => return Err(err),
        }
    }
}
