//! The terminal dashboard's resumable Omarchy-native setup wizard and job review.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use jobfinder::account::account_service::{self, KeyForm, SaveKey};
use jobfinder::account::{account_model, llama_setup_service, model_plan, task_model};
use jobfinder::companies::company_service::{self, CompanyForm};
use jobfinder::context::Context;
use jobfinder::job_scan::scan_service::{self, Started};
use jobfinder::job_scan::search_service::{self, SaveError};
use jobfinder::job_sites::JobSite;
use jobfinder::job_sites::workspace::{self, ScanWorkspace};
use jobfinder::llama::catalog;
use jobfinder::llama::hardware::gigabytes;
use jobfinder::llama::model_choice::{self, Fit};
use jobfinder::llm::{ANTHROPIC, LOCAL, OPENAI};
use jobfinder::llm_jobs::{self, JobKey, JobOutcome, JobPayload, StartOutcome};
use jobfinder::matches::document_box::APPLICATION;
use jobfinder::matches::{llm_key, match_service};
use jobfinder::scan_schedule::INTERVALS;
use jobfinder::setup::{
    progress,
    setup_steps::{self, Step},
};
use jobfinder::task_manager::running_work::{Stopped, WorkKind};

use super::omarchy;
use super::ui::{self, Abort, Cell, Choice, Tone};

/// Navigation is available at every prompt, matching Omarchy's Esc = back, Ctrl+C = pause flow.
enum Flow {
    Back,
    Later,
    Error(String),
}

type Result<T> = std::result::Result<T, Flow>;

impl<E: std::error::Error> From<E> for Flow {
    fn from(error: E) -> Self {
        Self::Error(error.to_string())
    }
}

impl From<Abort> for Flow {
    fn from(abort: Abort) -> Self {
        match abort {
            Abort::Back => Self::Back,
            Abort::Later => Self::Later,
            Abort::Error(message) => Self::Error(message),
        }
    }
}

pub fn choose_database(default: &Path) -> std::result::Result<Option<PathBuf>, String> {
    let folder = default.parent().unwrap_or(default);
    let home = dirs::home_dir().unwrap_or_else(|| folder.to_path_buf());

    loop {
        ui::draw_banner(Some("Welcome to JobFinder  /  Choose a folder"));
        ui::paragraph(
            "Your profile, searches and matches stay in one local folder. Use the arrow keys to choose and Enter to confirm.",
            Tone::Muted,
        );
        println!();
        ui::paragraph(&format!("Default folder: {}", folder.display()), Tone::Bright);
        println!();

        #[derive(Clone, Copy)]
        enum Pick {
            Default,
            Browse,
            Custom,
            Quit,
        }

        let options = vec![
            Choice::new(Pick::Default, "Use default folder"),
            Choice::new(Pick::Browse, "Browse for another folder…"),
            Choice::new(Pick::Custom, "Enter a custom folder path…"),
            Choice::new(Pick::Quit, "Quit"),
        ];

        match ui::choose("Choose where JobFinder stores its data", &options, Some(0)) {
            Ok(Pick::Default) => return Ok(Some(default.to_path_buf())),
            Ok(Pick::Browse) => match ui::pick_file("Select a folder for JobFinder data", &home, true) {
                Ok(chosen) => return Ok(Some(chosen.join(jobfinder::db::FILE))),
                Err(Abort::Back) => continue,
                Err(Abort::Later) => return Ok(None),
                Err(Abort::Error(err)) => return Err(err),
            },
            Ok(Pick::Custom) => match ui::input("Folder path", &folder.display().to_string(), "", false) {
                Ok(typed) if typed.is_empty() => continue,
                Ok(typed) => return Ok(Some(PathBuf::from(typed).join(jobfinder::db::FILE))),
                Err(Abort::Back) => continue,
                Err(Abort::Later) => return Ok(None),
                Err(Abort::Error(err)) => return Err(err),
            },
            Ok(Pick::Quit) | Err(Abort::Back | Abort::Later) => return Ok(None),
            Err(Abort::Error(err)) => return Err(err),
        }
    }
}

pub(super) fn run(
    runtime: &tokio::runtime::Runtime,
    context: &Arc<Context>,
    database: &Path,
    port: u16,
    initial_step: Option<Step>,
) -> std::result::Result<bool, String> {
    runtime.block_on(async {
        let saved = progress::read(context.db()).await.map_err(|e| e.to_string())?;
        let step = initial_step.unwrap_or_else(|| {
            if saved.completed {
                Step::Storage
            } else {
                Step::from_index(saved.current_step)
            }
        });
        setup_steps::visit(context, step).await.map_err(|e| e.to_string())?;
        setup(context, database, port, step).await?;
        Ok(progress::read(context.db()).await.map_err(|e| e.to_string())?.completed)
    })
}

async fn setup(context: &Arc<Context>, database: &Path, port: u16, mut step: Step) -> std::result::Result<(), String> {
    let mut banner_notice: Option<(Tone, String)> = None;
    loop {
        let answer = match step {
            Step::Storage => storage(context, banner_notice.take()).await,
            Step::Models => Box::pin(models(context, banner_notice.take())).await,
            Step::Cv => Box::pin(cv(context, banner_notice.take())).await,
            Step::Jobs => jobs_and_sites(context, banner_notice.take()).await,
            Step::FirstScan => Box::pin(first_scan(context, banner_notice.take())).await,
            Step::Schedule => schedule(context, database, port, banner_notice.take()).await,
        };
        let next = match answer {
            Ok(()) if step == Step::Schedule => return Ok(()),
            Ok(()) => Step::from_index(step as usize + 1),
            Err(Flow::Later) => return Ok(()),
            Err(Flow::Back) if step == Step::Storage => return Ok(()),
            Err(Flow::Back) => Step::from_index((step as usize).saturating_sub(1)),
            Err(Flow::Error(error)) => {
                banner_notice = Some((Tone::Err, error));
                continue;
            }
        };
        setup_steps::visit(context, next).await.map_err(|e| e.to_string())?;
        step = next;
    }
}

async fn storage(context: &Context, mut notice: Option<(Tone, String)>) -> Result<()> {
    loop {
        let database = setup_steps::database(context);
        let pdf_folder = setup_steps::pdf_folder(context).await;
        ui::draw_setup_header(Step::Storage);
        if let Some((tone, msg)) = notice.take() {
            ui::notice(tone, &msg);
            println!();
        }

        let pdf_display = if pdf_folder.saved {
            pdf_folder.path.clone()
        } else {
            format!("{} (default)", pdf_folder.path)
        };
        let mut rows = vec![
            ("Database", database.path, Tone::Bright),
            ("System", database.system, Tone::Normal),
            ("Storage", database.storage, Tone::Normal),
            ("PDF save folder", pdf_display, Tone::Accent),
        ];
        if let Some(server) = &context.llama {
            rows.push((
                "Local models",
                server.models_folder().display().to_string(),
                Tone::Accent,
            ));
        }
        ui::kv_table(&rows);
        println!();

        #[derive(Clone, Copy)]
        enum Action {
            Continue,
            PdfBrowse,
            PdfPath,
            MoveBrowse,
            MovePath,
            Later,
        }

        let mut options = vec![
            Choice::new(Action::Continue, "Continue →"),
            Choice::new(Action::PdfBrowse, "Change PDF save folder (browse)…"),
            Choice::new(Action::PdfPath, "Change PDF save folder (enter path)…"),
        ];
        if context.llama.is_some() {
            options.push(Choice::new(Action::MoveBrowse, "Move local models folder (browse)…"));
            options.push(Choice::new(Action::MovePath, "Move local models folder (enter path)…"));
        }
        options.push(Choice::new(Action::Later, "Pause setup (resume later)"));

        match ui::choose("Storage", &options, Some(0))? {
            Action::Continue => {
                if !pdf_folder.saved {
                    println!();
                    ui::paragraph(
                        "Choose the default folder offered when saving applications, résumés, CVs, or job ads as PDFs.",
                        Tone::Muted,
                    );
                    match ui::input(
                        "Default PDF save folder",
                        &pdf_folder.default_path,
                        &pdf_folder.path,
                        true,
                    ) {
                        Ok(typed) => {
                            let target = if typed.trim().is_empty() {
                                pdf_folder.default_path.as_str()
                            } else {
                                typed.as_str()
                            };
                            setup_steps::save_pdf_folder(context, target).await?;
                        }
                        Err(Abort::Back) => continue,
                        Err(other) => return Err(other.into()),
                    }
                }
                return Ok(());
            }
            Action::Later => return Err(Flow::Later),
            Action::PdfBrowse => {
                let current = PathBuf::from(&pdf_folder.path);
                let start = if current.is_dir() {
                    current
                } else {
                    dirs::home_dir().unwrap_or_else(|| PathBuf::from("."))
                };
                match ui::pick_file("Choose default PDF save folder", &start, true) {
                    Ok(folder) => {
                        let saved = jobfinder::preferences::save_pdf_save_dir_path(context.db(), &folder).await?;
                        notice = Some((Tone::Ok, format!("PDF save folder set to {}.", saved.display())));
                    }
                    Err(Abort::Back) => continue,
                    Err(other) => return Err(other.into()),
                }
            }
            Action::PdfPath => {
                match ui::input("Default PDF save folder", &pdf_folder.default_path, &pdf_folder.path, true) {
                    Ok(typed) => {
                        let target = if typed.trim().is_empty() {
                            pdf_folder.default_path.as_str()
                        } else {
                            typed.as_str()
                        };
                        let msg = setup_steps::save_pdf_folder(context, target).await?;
                        notice = Some((Tone::Ok, msg));
                    }
                    Err(Abort::Back) => continue,
                    Err(other) => return Err(other.into()),
                }
            }
            Action::MoveBrowse => {
                let start = context
                    .llama
                    .as_ref()
                    .map(|s| s.models_folder())
                    .unwrap_or_else(|| dirs::home_dir().unwrap_or_else(|| PathBuf::from(".")));
                match ui::pick_file("Choose new local models folder", &start, true) {
                    Ok(folder) => {
                        let message = llama_setup_service::move_models(context, folder, |line| {
                            ui::notice(Tone::Muted, line);
                        })
                        .await?;
                        notice = Some((Tone::Ok, message));
                    }
                    Err(Abort::Back) => continue,
                    Err(other) => return Err(other.into()),
                }
            }
            Action::MovePath => {
                let current = context
                    .llama
                    .as_ref()
                    .map(|s| s.models_folder().display().to_string())
                    .unwrap_or_default();
                match ui::input("New models folder", &current, "", false) {
                    Ok(folder) if folder.is_empty() => continue,
                    Ok(folder) => {
                        let message = llama_setup_service::move_models(context, PathBuf::from(folder), |line| {
                            ui::notice(Tone::Muted, line);
                        })
                        .await?;
                        notice = Some((Tone::Ok, message));
                    }
                    Err(Abort::Back) => continue,
                    Err(other) => return Err(other.into()),
                }
            }
        }
    }
}

async fn models(context: &Arc<Context>, mut notice: Option<(Tone, String)>) -> Result<()> {
    loop {
        let plan = model_plan::overview(context).await?;
        let laya = setup_steps::laya(context);

        ui::draw_setup_header(Step::Models);
        ui::paragraph(jobfinder::dashboard::PRIVACY_GUIDANCE, Tone::Muted);
        println!();
        if let Some((tone, msg)) = notice.take() {
            ui::notice(tone, &msg);
            println!();
        }

        let mut table_rows: Vec<Vec<Cell>> = Vec::with_capacity(plan.rows.len() + 1);
        for row in &plan.rows {
            let (model_text, model_tone) = if !row.current.is_empty() {
                (row.current.clone(), Tone::Bright)
            } else if let Some(suggested) = row.suggested {
                (format!("{suggested} (recommended)"), Tone::Muted)
            } else {
                ("Not configured".into(), Tone::Warn)
            };

            let (status_text, status_tone) = if row.provider.is_empty() {
                ("Unset".into(), Tone::Warn)
            } else if row.runtime.is_some() {
                if row.downloaded && row.runtime_available {
                    ("✓ Local ready".into(), Tone::Ok)
                } else if !row.downloaded {
                    ("↓ Needs download".into(), Tone::Warn)
                } else {
                    ("↓ Runtime needed".into(), Tone::Warn)
                }
            } else {
                (
                    format!("✓ {}", account_model::provider_label(&row.provider)),
                    Tone::Ok,
                )
            };

            table_rows.push(vec![
                Cell::plain(row.task.label),
                Cell::styled(model_text, model_tone),
                Cell::styled(status_text, status_tone),
            ]);
        }

        table_rows.push(vec![
            Cell::styled("Laya (optional)", Tone::Muted),
            Cell::styled(laya.folder.clone(), Tone::Muted),
            if laya.ready {
                Cell::styled("✓ Ready", Tone::Ok)
            } else {
                Cell::styled("Optional", Tone::Muted)
            },
        ]);

        ui::table(&["Task", "Model", "Status"], &table_rows);
        if plan.download_bytes > 0 {
            ui::paragraph(
                &format!(
                    "Estimated local download: ~{} (resumable if interrupted).",
                    gigabytes(plan.download_bytes)
                ),
                Tone::Muted,
            );
        }
        println!();

        #[derive(Clone, Copy)]
        enum Action {
            Continue,
            RecommendedLocal,
            CustomLocal,
            OpenAi,
            Anthropic,
            LocalApi,
            Laya,
            Back,
            Later,
        }

        let has_local_targets = context.llama.is_some()
            && plan.rows.iter().any(|row| plan.fresh || row.runtime.is_some());
        let has_recommendations = has_local_targets
            && plan
                .rows
                .iter()
                .filter(|row| plan.fresh || row.runtime.is_some())
                .all(|row| !row.current.is_empty() || row.suggested.is_some());

        let mut options = Vec::new();
        if plan.configured() {
            options.push(Choice::new(Action::Continue, "Continue →"));
        }
        if has_recommendations {
            let suffix = if plan.download_bytes > 0 {
                format!(" (~{})", gigabytes(plan.download_bytes))
            } else {
                " (already downloaded)".into()
            };
            options.push(Choice::new(
                Action::RecommendedLocal,
                format!("Use recommended local models{suffix}"),
            ));
        }
        if has_local_targets {
            options.push(Choice::new(Action::CustomLocal, "Choose local models per task…"));
        }
        options.push(Choice::new(Action::OpenAi, "Configure OpenAI (API key)…"));
        options.push(Choice::new(Action::Anthropic, "Configure Anthropic / Claude (API key)…"));
        options.push(Choice::new(
            Action::LocalApi,
            "Configure local OpenAI-compatible API (Ollama, LM Studio)…",
        ));
        options.push(Choice::new(Action::Laya, "Laya second-opinion setup (optional)…"));
        options.push(Choice::new(Action::Back, "← Back to Storage"));
        options.push(Choice::new(Action::Later, "Pause setup (resume later)"));

        let picked = ui::choose("Language models", &options, Some(0))?;
        match picked {
            Action::Continue => return Ok(()),
            Action::Back => return Err(Flow::Back),
            Action::Later => return Err(Flow::Later),
            Action::Laya => match laya_menu(&laya) {
                Ok(Some(msg)) => notice = Some((Tone::Ok, msg)),
                Ok(None) | Err(Flow::Back) => {}
                Err(Flow::Later) => return Err(Flow::Later),
                Err(Flow::Error(err)) => notice = Some((Tone::Err, err)),
            },
            Action::RecommendedLocal => {
                let choices: Vec<(String, String)> = plan
                    .rows
                    .iter()
                    .filter(|row| plan.fresh || row.runtime.is_some())
                    .map(|row| {
                        let model = if !row.current.is_empty() {
                            row.current.clone()
                        } else {
                            row.suggested.unwrap_or_default().to_string()
                        };
                        (row.task.name.to_string(), model)
                    })
                    .collect();
                match save_and_download_local(context, &choices).await {
                    Ok(msg) => notice = Some((Tone::Ok, msg)),
                    Err(Flow::Back) => {}
                    Err(Flow::Later) => return Err(Flow::Later),
                    Err(Flow::Error(err)) => notice = Some((Tone::Err, err)),
                }
            }
            Action::CustomLocal => match pick_custom_local_models(context, &plan).await {
                Ok(msg) => notice = Some((Tone::Ok, msg)),
                Err(Flow::Back) => {}
                Err(Flow::Later) => return Err(Flow::Later),
                Err(Flow::Error(err)) => notice = Some((Tone::Err, err)),
            },
            Action::OpenAi => match save_provider(context, OPENAI).await {
                Ok(msg) => notice = Some((Tone::Ok, msg)),
                Err(Flow::Back) => {}
                Err(Flow::Later) => return Err(Flow::Later),
                Err(Flow::Error(err)) => notice = Some((Tone::Err, err)),
            },
            Action::Anthropic => match save_provider(context, ANTHROPIC).await {
                Ok(msg) => notice = Some((Tone::Ok, msg)),
                Err(Flow::Back) => {}
                Err(Flow::Later) => return Err(Flow::Later),
                Err(Flow::Error(err)) => notice = Some((Tone::Err, err)),
            },
            Action::LocalApi => match save_provider(context, "local-api").await {
                Ok(msg) => notice = Some((Tone::Ok, msg)),
                Err(Flow::Back) => {}
                Err(Flow::Later) => return Err(Flow::Later),
                Err(Flow::Error(err)) => notice = Some((Tone::Err, err)),
            },
        }
    }
}

async fn save_and_download_local(context: &Arc<Context>, choices: &[(String, String)]) -> Result<String> {
    if choices.is_empty() {
        return Err(Flow::Error(
            "No tasks are assigned to JobFinder's local runtime. Use Models in the desktop app to change existing task assignments.".into(),
        ));
    }
    model_plan::save_choices(context, choices).await?;
    let outcome = ui::spin(
        "Preparing local models (interrupted downloads can be resumed)…",
        Box::pin(model_plan::download_selected(Arc::clone(context))),
    )
    .await?;
    Ok(outcome)
}

async fn pick_custom_local_models(context: &Arc<Context>, plan: &model_plan::Overview) -> Result<String> {
    let Some(server) = context.llama.as_ref() else {
        return Err(Flow::Error("Local model setup is unavailable on this system.".into()));
    };
    let inventory = server.inventory();
    let card_usable = inventory.gpu.is_some();
    let downloaded: Vec<String> = server.models().into_iter().map(|m| m.name).collect();

    let mut choices = Vec::new();
    for row in plan.rows.iter().filter(|row| plan.fresh || row.runtime.is_some()) {
        ui::draw_setup_header(Step::Models);
        ui::heading(&format!("Choose local model · {}", row.task.label));
        ui::paragraph(row.why, Tone::Muted);
        println!();

        let recommended = if row.current.is_empty() {
            row.suggested.unwrap_or("")
        } else {
            &row.current
        };

        let mut seen = BTreeSet::new();
        let mut candidates: Vec<(String, String)> = Vec::new();

        // Offer recommended first, then already-downloaded models, then fitting catalog models.
        let mut push_candidate = |file: &str| {
            if file.is_empty() || !seen.insert(file.to_string()) {
                return;
            }
            let is_downloaded = downloaded.iter().any(|name| name == file);
            let model_info = server
                .models()
                .into_iter()
                .find(|m| m.name == file)
                .or_else(|| catalog::find(file).map(|m| m.as_gguf(&server.models_folder())));
            let Some(gguf) = model_info else {
                return;
            };
            let fit = model_choice::fit(&gguf, &inventory, card_usable);
            if fit == Fit::TooBig && file != recommended {
                return;
            }
            let mut tags = Vec::new();
            if Some(file) == row.suggested {
                tags.push("recommended");
            }
            if is_downloaded {
                tags.push("downloaded");
            }
            let tag_str = if tags.is_empty() {
                String::new()
            } else {
                format!(" [{}]", tags.join(", "))
            };
            let label = format!("{file}{tag_str} — {} ({})", fit.label(), gigabytes(gguf.bytes));
            candidates.push((file.to_string(), label));
        };

        if let Some(sug) = row.suggested {
            push_candidate(sug);
        }
        if !row.current.is_empty() {
            push_candidate(&row.current);
        }
        for file in &downloaded {
            push_candidate(file);
        }
        for model in &catalog::MODELS {
            push_candidate(model.file);
        }

        let mut options: Vec<Choice<Option<String>>> = candidates
            .into_iter()
            .map(|(file, label)| Choice::new(Some(file), label))
            .collect();
        options.push(Choice::new(None, "Enter another GGUF filename…"));

        let default_idx = options
            .iter()
            .position(|c| c.value.as_deref() == Some(recommended))
            .or(Some(0));

        let selected = match ui::choose(&format!("Model for {}", row.task.label), &options, default_idx)? {
            Some(file) => file,
            None => ui::input("GGUF filename", recommended, recommended, false)?,
        };
        choices.push((row.task.name.to_string(), selected));
    }

    save_and_download_local(context, &choices).await
}

fn laya_menu(laya: &setup_steps::LayaStep) -> Result<Option<String>> {
    let mut notice: Option<(Tone, String)> = None;
    loop {
        ui::draw_setup_header(Step::Models);
        ui::heading("Laya second-opinion model (optional)");
        ui::paragraph(
            "Laya reads a match's requirement verdicts and adds a second reading. Matching and scoring work normally without it.",
            Tone::Muted,
        );
        println!();
        if let Some((tone, msg)) = notice.take() {
            ui::notice(tone, &msg);
            println!();
        }
        ui::kv_table(&[
            (
                "Status",
                if laya.ready {
                    "✓ Ready".into()
                } else {
                    "Not installed (optional)".into()
                },
                if laya.ready { Tone::Ok } else { Tone::Muted },
            ),
            ("Model folder", laya.folder.clone(), Tone::Bright),
        ]);
        println!();

        #[derive(Clone, Copy)]
        enum Pick {
            CopyAgentPrompt,
            ViewAgentPrompt,
            CopyCommands,
            ViewInstructions,
            CopyFolder,
            Back,
        }

        let options = vec![
            Choice::new(Pick::CopyAgentPrompt, "Copy AI agent prompt to clipboard"),
            Choice::new(Pick::ViewAgentPrompt, "View AI agent prompt"),
            Choice::new(Pick::CopyCommands, "Copy one-time export commands to clipboard"),
            Choice::new(Pick::ViewInstructions, "View manual setup instructions"),
            Choice::new(Pick::CopyFolder, "Copy model folder path"),
            Choice::new(Pick::Back, "← Back to Models"),
        ];

        match ui::choose("Laya setup", &options, Some(0))? {
            Pick::CopyAgentPrompt => match ui::copy_to_clipboard(&laya.agent_prompt) {
                Ok(_) => {
                    notice = Some((
                        Tone::Ok,
                        "Copied the AI agent prompt to your clipboard. Paste it into Claude Code, Codex, Antigravity, or any coding agent.".into(),
                    ))
                }
                Err(err) => notice = Some((Tone::Warn, err)),
            },
            Pick::ViewAgentPrompt => {
                let _ = ui::pager("Laya setup · AI agent prompt", &laya.agent_prompt);
            }
            Pick::CopyCommands => match ui::copy_to_clipboard(&laya.export_commands) {
                Ok(_) => notice = Some((Tone::Ok, "Copied the Laya export commands to your clipboard.".into())),
                Err(err) => notice = Some((Tone::Warn, err)),
            },
            Pick::ViewInstructions => {
                let _ = ui::pager("Laya (optional)", &format_laya_instructions(laya));
            }
            Pick::CopyFolder => match ui::copy_to_clipboard(&laya.folder) {
                Ok(_) => notice = Some((Tone::Ok, "Copied the Laya model folder path to your clipboard.".into())),
                Err(err) => notice = Some((Tone::Warn, err)),
            },
            Pick::Back => return Ok(None),
        }
    }
}

fn format_laya_instructions(laya: &setup_steps::LayaStep) -> String {
    let mut out = String::new();
    out.push_str("Laya reads a match's requirement verdicts and adds a second reading.\n");
    out.push_str("Matching and scoring work normally without it.\n\n");
    out.push_str(&format!("Model folder: {} (or pass --laya <folder>)\n\n", laya.folder));
    out.push_str("Steps:\n");
    for (index, step) in laya.steps.iter().enumerate() {
        out.push_str(&format!("  {}. {step}\n", index + 1));
    }
    out.push_str("\nExpected files in the folder:\n");
    for file in laya.files {
        out.push_str(&format!("  - {file}\n"));
    }
    out.push_str("\nOne-time export commands:\n");
    out.push_str(&laya.export_commands);
    out.push_str("\n\nAI agent prompt (paste into any coding agent):\n");
    out.push_str(&"─".repeat(48));
    out.push('\n');
    out.push_str(&laya.agent_prompt);
    out
}

async fn save_provider(context: &Context, provider: &str) -> Result<String> {
    let local = provider == "local-api";
    let provider_id = if local { LOCAL } else { provider };
    let title = account_model::provider_label(provider_id);
    let default_model = jobfinder::llm::default_model(provider_id).unwrap_or("");

    ui::draw_setup_header(Step::Models);
    ui::heading(&format!("Configure {title}"));
    println!();

    let model = ui::input(
        "Model name",
        if default_model.is_empty() {
            "e.g. llama3.2, gpt-5.4-mini"
        } else {
            default_model
        },
        default_model,
        false,
    )?;
    let base_url = if local {
        ui::input(
            "API base URL",
            account_service::BASE_URL_PLACEHOLDER,
            account_service::BASE_URL_PLACEHOLDER,
            false,
        )?
    } else {
        String::new()
    };
    let api_key = ui::password(
        if local { "API key (optional)" } else { "API key" },
        if local {
            "Leave empty if not required"
        } else {
            "Paste your API key"
        },
    )?;

    let form = KeyForm {
        provider: provider_id.into(),
        model,
        base_url,
        api_key,
    };

    let mut message = match account_service::save_key(context, &form).await? {
        SaveKey::Saved { message, .. } => message,
        SaveKey::Invalid { errors, .. } => return Err(Flow::Error(errors.join("\n"))),
    };

    println!();
    if ui::confirm("Use this provider for all JobFinder tasks?", true, "Yes, all tasks", "Keep current routing")? {
        let selected = Some(form.provider);
        account_service::save_uses(
            context,
            &account_model::UseChoices {
                resume: selected.clone(),
                application: selected.clone(),
                job_evaluation: selected,
            },
        )
        .await?;
        message.push_str(" Assigned to all tasks.");
    }
    Ok(message)
}

async fn cv(context: &Arc<Context>, mut notice: Option<(Tone, String)>) -> Result<()> {
    let home = dirs::home_dir().unwrap_or_else(|| PathBuf::from("."));

    loop {
        let completed = context.llm_jobs.take_finished_matching(|j| {
            matches!(j.key, JobKey::ReadCv | JobKey::LearnWritingStyle)
        });
        let current = setup_steps::cv(context).await.map_err(Flow::Error)?;
        let profile_text = jobfinder::profile::text_for_user(context.db()).await?;
        let cv_running = context.llm_jobs.step_of(&JobKey::ReadCv);
        let style_running = context.llm_jobs.step_of(&JobKey::LearnWritingStyle);
        let pending_style = context.llm_jobs.pending_writing_style();

        ui::draw_setup_header(Step::Cv);
        ui::paragraph(jobfinder::dashboard::PRIVACY_GUIDANCE, Tone::Muted);
        println!();
        if let Some((tone, msg)) = notice.take() {
            ui::notice(tone, &msg);
            println!();
        }
        if !completed.is_empty() {
            for done in completed {
                ui::notice(
                    if done.ok { Tone::Ok } else { Tone::Err },
                    &format!("{}: {}", done.title, done.message),
                );
            }
            println!();
        }
        ui::show_bg_jobs(context, None);
        if pending_style.is_some() {
            ui::notice(Tone::Ok, "✓ Learned writing style is ready to review and save.");
            println!();
        }

        let mut rows = vec![
            (
                "Profile",
                current
                    .filled
                    .as_ref()
                    .map(setup_steps::filled_line)
                    .unwrap_or_else(|| "Not imported yet".into()),
                if current.filled.is_some() { Tone::Ok } else { Tone::Warn },
            ),
            (
                "CV reader",
                if current.can_read {
                    "Ready".into()
                } else {
                    "Choose a model in Models before importing".into()
                },
                if current.can_read { Tone::Ok } else { Tone::Warn },
            ),
        ];
        if let Some(years) = &current.years {
            rows.push(("Experience", setup_steps::years_line(years), Tone::Normal));
        }
        ui::kv_table(&rows);
        println!();

        #[derive(Clone, Copy)]
        enum Action {
            Refresh,
            ReviewLearnedStyle,
            Continue,
            ImportBrowse,
            ImportPath,
            ImportPaste,
            ReviewProfile,
            EditYears,
            LearnStyle,
            Back,
            Later,
        }

        let mut options = Vec::new();
        if cv_running.is_some() || style_running.is_some() {
            options.push(Choice::new(Action::Refresh, "↻ Refresh status (background AI running)"));
        }
        if pending_style.is_some() {
            options.push(Choice::new(
                Action::ReviewLearnedStyle,
                "Review & save learned writing style…",
            ));
        }
        if current.filled.is_some() {
            options.push(Choice::new(Action::Continue, "Continue →"));
        }
        if current.can_read {
            let verb = if current.filled.is_some() { "Replace" } else { "Import" };
            options.push(Choice::new(
                Action::ImportBrowse,
                format!("{verb} CV from file (browse)…"),
            ));
            options.push(Choice::new(
                Action::ImportPath,
                format!("{verb} CV by file path…"),
            ));
            options.push(Choice::new(Action::ImportPaste, format!("{verb} CV by pasting text…")));
        }
        if profile_text.is_some() {
            options.push(Choice::new(Action::ReviewProfile, "Review extracted profile"));
        }
        if current.years.is_some() {
            options.push(Choice::new(Action::EditYears, "Set years of professional work…"));
        }
        if current.can_read {
            options.push(Choice::new(
                Action::LearnStyle,
                "Learn writing style from a sample (optional)…",
            ));
        }
        if current.filled.is_none() {
            options.push(Choice::new(Action::Continue, "Continue without CV →"));
        }
        options.push(Choice::new(Action::Back, "← Back to Models"));
        options.push(Choice::new(Action::Later, "Pause setup (resume later)"));

        let default_idx = Some(0);
        let picked = ui::choose("CV & voice", &options, default_idx)?;
        match picked {
            Action::Refresh => continue,
            Action::ReviewLearnedStyle => {
                if let Some(style) = context.llm_jobs.pending_writing_style()
                    && let Some(msg) = super::writing::review_learned_style(context, style)
                        .await
                        .map_err(Flow::Error)?
                {
                    notice = Some((Tone::Ok, msg));
                }
            }
            Action::Continue => return Ok(()),
            Action::Back => return Err(Flow::Back),
            Action::Later => return Err(Flow::Later),
            Action::ImportBrowse | Action::ImportPath | Action::ImportPaste => {
                let replace = current.filled.is_some();
                if replace
                    && !ui::confirm(
                        "Replace your saved profile with a new CV?",
                        false,
                        "Replace profile",
                        "Keep saved",
                    )?
                {
                    continue;
                }
                let result = match picked {
                    Action::ImportBrowse => match ui::pick_file("Select your CV (PDF or text file)", &home, false) {
                        Ok(path) => import_cv_from_path(context, &path, replace).await,
                        Err(abort) => Err(abort.into()),
                    },
                    Action::ImportPath => match ui::input("CV file path (PDF or text)", &home.display().to_string(), "", false) {
                        Ok(typed) if typed.is_empty() => Err(Flow::Back),
                        Ok(typed) => import_cv_from_path(context, Path::new(&typed), replace).await,
                        Err(abort) => Err(abort.into()),
                    },
                    Action::ImportPaste => {
                        ui::draw_setup_header(Step::Cv);
                        match ui::write_text("Paste your CV text", "Paste your CV content here…") {
                            Ok(text) if text.trim().is_empty() => Err(Flow::Back),
                            Ok(text) => Ok(start_background_cv_read(context, text, String::new(), replace)),
                            Err(abort) => Err(abort.into()),
                        }
                    }
                    _ => unreachable!(),
                };
                match result {
                    Ok((tone, msg)) => notice = Some((tone, msg)),
                    Err(Flow::Back) => {}
                    Err(Flow::Later) => return Err(Flow::Later),
                    Err(Flow::Error(err)) => notice = Some((Tone::Err, err)),
                }
            }
            Action::ReviewProfile => {
                if let Some(profile) = &profile_text {
                    let _ = ui::pager("Extracted profile", profile);
                }
            }
            Action::EditYears => {
                if let Some(years) = &current.years {
                    let current_val = setup_steps::years_box(years);
                    match ui::input(
                        "Years of professional work",
                        "Whole number, or empty to count from jobs",
                        &current_val,
                        true,
                    ) {
                        Ok(typed) => match setup_steps::save_years_of_work(context, &typed).await {
                            Ok(msg) => notice = Some((Tone::Ok, msg)),
                            Err(err) => notice = Some((Tone::Err, err.message)),
                        },
                        Err(Abort::Back) => {}
                        Err(other) => return Err(other.into()),
                    }
                }
            }
            Action::LearnStyle => match learn_style_flow(context).await {
                Ok(Some((tone, msg))) => notice = Some((tone, msg)),
                Ok(None) | Err(Flow::Back) => {}
                Err(Flow::Later) => return Err(Flow::Later),
                Err(Flow::Error(err)) => notice = Some((Tone::Err, err)),
            },
        }
    }
}

fn start_background_cv_read(context: &Arc<Context>, text: String, name: String, replace: bool) -> (Tone, String) {
    let label = if name.is_empty() {
        "Reading CV into profile".to_string()
    } else {
        format!("Reading CV ({})", ui::fit_width(&name, 24))
    };
    let work_label = label.clone();
    match llm_jobs::spawn(
        context,
        JobKey::ReadCv,
        label,
        "Reading your CV into your profile…",
        "setup#cv",
        "CV import failed",
        move |ctx, _say| async move {
            let msg = Arc::clone(&ctx.running)
                .run(WorkKind::Matching, work_label, async {
                    setup_steps::read_cv(&ctx, &text, &name, replace).await
                })
                .await
                .map_err(|Stopped| Stopped::SAID.to_string())?
                .map_err(|e| e.message)?;
            Ok(JobOutcome::simple("CV profile updated", msg))
        },
    ) {
        StartOutcome::Started => (
            Tone::Accent,
            "⟳ Reading your CV into your profile in background. You'll be notified when done.".into(),
        ),
        StartOutcome::AlreadyRunning(step) => (
            Tone::Accent,
            format!("CV import is already running in background ({step})."),
        ),
    }
}

async fn import_cv_from_path(context: &Arc<Context>, path: &Path, replace: bool) -> Result<(Tone, String)> {
    let name = path
        .file_name()
        .unwrap_or(path.as_os_str())
        .to_string_lossy()
        .into_owned();
    let bytes = std::fs::read(path)?;
    if bytes.len() > match_service::MAX_PDF_BYTES {
        return Err(Flow::Error("Choose a PDF or text file under 20 MB.".into()));
    }
    let text = if bytes.starts_with(b"%PDF-") {
        ui::spin("Extracting text from PDF…", Box::pin(match_service::read_pdf(context, bytes))).await?
    } else {
        String::from_utf8(bytes)?
    };
    Ok(start_background_cv_read(context, text, name, replace))
}

async fn learn_style_flow(context: &Arc<Context>) -> Result<Option<(Tone, String)>> {
    ui::draw_setup_header(Step::Cv);
    let sample = ui::write_text(
        "Paste a writing sample (previous cover letter or email)",
        "Paste a sample of your own writing here…",
    )?;
    if sample.trim().is_empty() {
        return Ok(None);
    }
    let model = llm_key::llm(context, task_model::writing(APPLICATION)).await?;
    let model_name = model.written_by.clone();
    drop(model);
    if !ui::confirm(
        &format!("Learn your writing style with {}?", ui::sanitize_inline(&model_name)),
        true,
        "Learn style",
        "Cancel",
    )? {
        return Ok(None);
    }
    let outcome = llm_jobs::spawn(
        context,
        JobKey::LearnWritingStyle,
        "Learning writing style",
        "Analyzing your writing style…",
        "setup#cv",
        "Writing style learning failed",
        move |ctx, _say| async move {
            let model = llm_key::llm(&ctx, task_model::writing(APPLICATION))
                .await
                .map_err(|e| e.message)?;
            if model.written_by != model_name {
                return Err("The writing model changed. Review it before learning.".into());
            }
            let style = Arc::clone(&ctx.running)
                .run(WorkKind::Writing, "Learning writing style", async {
                    setup_steps::learn_writing_style(&model, vec![sample]).await
                })
                .await
                .map_err(|Stopped| Stopped::SAID.to_string())??;
            Ok(JobOutcome::simple(
                "Writing style learned",
                "Open CV & voice or Writing & Profile to review and save it.",
            )
            .with_payload(JobPayload::WritingStyleLearned { style }))
        },
    );
    Ok(Some(match outcome {
        StartOutcome::Started => (
            Tone::Accent,
            "⟳ Learning your writing style in background. You'll be notified when it's ready to review.".into(),
        ),
        StartOutcome::AlreadyRunning(step) => (
            Tone::Accent,
            format!("Writing style learning is already running in background ({step})."),
        ),
    }))
}

async fn jobs_and_sites(context: &Context, mut notice: Option<(Tone, String)>) -> Result<()> {
    // When there's no saved search yet, open the search form immediately.
    let initial = setup_steps::search_step(context).await?;
    let mut open_editor = initial.id == 0;

    loop {
        let step = setup_steps::search_step(context).await?;
        if open_editor {
            open_editor = false;
            match edit_search_form(context, &step).await {
                Ok(saved) => {
                    notice = Some((Tone::Ok, saved));
                    continue;
                }
                Err(Flow::Back) if step.id == 0 => return Err(Flow::Back),
                Err(Flow::Back) => continue,
                Err(other) => return Err(other),
            }
        }

        ui::draw_setup_header(Step::Jobs);
        if let Some((tone, msg)) = notice.take() {
            ui::notice(tone, &msg);
            println!();
        }

        let enabled_sites: Vec<&str> = JobSite::ALL
            .into_iter()
            .chain(JobSite::SIGNED_IN)
            .map(JobSite::domain)
            .filter(|d| step.form.site_enabled(d))
            .collect();

        let mut summary_rows = vec![
            ("Search name", step.form.name.clone(), Tone::Bright),
            ("Keywords", step.form.keywords.clone(), Tone::Normal),
            (
                "Priorities",
                if step.ranking_priorities.is_empty() {
                    "None".into()
                } else {
                    step.ranking_priorities.clone()
                },
                if step.ranking_priorities.is_empty() {
                    Tone::Muted
                } else {
                    Tone::Normal
                },
            ),
            (
                "Location",
                format!(
                    "{}{}",
                    if step.form.location.is_empty() {
                        "Anywhere"
                    } else {
                        &step.form.location
                    },
                    if step.form.remote_ok == "1" {
                        " · remote OK"
                    } else {
                        ""
                    }
                ),
                Tone::Normal,
            ),
            ("Job sites", enabled_sites.join(", "), Tone::Accent),
            (
                "Auto-write",
                if step.form.tailor_from_score == "101" {
                    "Manual only".into()
                } else {
                    format!("Score ≥ {}%", step.form.tailor_from_score)
                },
                Tone::Normal,
            ),
            (
                "Auto-write top",
                if step.auto_write_top == "0" {
                    "Off (0)".into()
                } else {
                    format!("Top {} per scan (after matching)", step.auto_write_top)
                },
                Tone::Normal,
            ),
            (
                "Companies",
                if step.companies.is_empty() {
                    "None followed".into()
                } else {
                    format!("{} followed", step.companies.len())
                },
                Tone::Muted,
            ),
        ];
        let on_omarchy = workspace::omarchy_hyprland();
        if on_omarchy {
            summary_rows.push(("Scan browser", workspace::effective().label(), Tone::Accent));
        }
        ui::kv_table(&summary_rows);
        println!();

        #[derive(Clone, Copy)]
        enum Action {
            Continue,
            Edit,
            ScanWorkspace,
            SignIn,
            FollowCompany,
            Back,
            Later,
        }

        let mut options = vec![
            Choice::new(Action::Continue, "Continue →"),
            Choice::new(Action::Edit, "Edit job search & sites…"),
        ];
        if on_omarchy {
            options.push(Choice::new(
                Action::ScanWorkspace,
                "Scan browser workspace (Omarchy)…",
            ));
        }
        options.push(Choice::new(Action::SignIn, "Open browser to sign in to job sites"));
        options.push(Choice::new(Action::FollowCompany, "Add a company to follow…"));
        options.push(Choice::new(Action::Back, "← Back to CV & voice"));
        options.push(Choice::new(Action::Later, "Pause setup (resume later)"));

        match ui::choose("Jobs & sites", &options, Some(0))? {
            Action::Continue => return Ok(()),
            Action::Edit => open_editor = true,
            Action::ScanWorkspace => {
                ui::draw_setup_header(Step::Jobs);
                match prompt_scan_workspace(&workspace::effective()) {
                    Ok(chosen) => match workspace::save(&chosen) {
                        Ok(()) => notice = Some((Tone::Ok, format!("Scan browser set to {}.", chosen.label()))),
                        Err(err) => notice = Some((Tone::Err, err)),
                    },
                    Err(Abort::Back) => {}
                    Err(other) => return Err(other.into()),
                }
            }
            Action::SignIn => match search_service::open_sign_in(context) {
                Ok(msg) => notice = Some((Tone::Ok, msg.to_string())),
                Err(err) => notice = Some((Tone::Err, err.message)),
            },
            Action::FollowCompany => match follow_company_flow(context).await {
                Ok(msg) => notice = Some((Tone::Ok, msg)),
                Err(Flow::Back) => {}
                Err(Flow::Later) => return Err(Flow::Later),
                Err(Flow::Error(err)) => notice = Some((Tone::Err, err)),
            },
            Action::Back => return Err(Flow::Back),
            Action::Later => return Err(Flow::Later),
        }
    }
}

async fn edit_search_form(context: &Context, step: &setup_steps::SearchStep) -> Result<String> {
    let mut form = step.form.clone();
    let mut priorities = step.ranking_priorities.clone();
    let mut auto_write_top = step.auto_write_top.clone();
    let mut validation_errors: Vec<String> = Vec::new();

    loop {
        ui::draw_setup_header(Step::Jobs);
        ui::heading("Configure your job search");
        println!();
        for err in &validation_errors {
            ui::notice(Tone::Err, err);
        }
        if !validation_errors.is_empty() {
            println!();
            validation_errors.clear();
        }

        form.name = ui::input("Search name", "e.g. Backend developer", &form.name, false)?;
        form.keywords = ui::input(
            "Keywords",
            "Comma-separated job titles or skills",
            &form.keywords,
            false,
        )?;
        println!();
        ui::paragraph(
            &format!("{} {}", setup_steps::PRIORITY_HELP, setup_steps::PRIORITY_EXAMPLE),
            Tone::Muted,
        );
        priorities = ui::input(
            setup_steps::PRIORITY_LABEL,
            "Optional ranking priorities",
            &priorities,
            true,
        )?;
        form.location = ui::input("Location", "City or region (optional)", &form.location, true)?;
        println!();
        form.remote_ok = if ui::confirm("Include remote jobs?", form.remote_ok == "1", "Yes", "No")? {
            "1"
        } else {
            ""
        }
        .into();

        println!();
        let all_sites: Vec<(&'static str, bool)> = JobSite::ALL
            .into_iter()
            .map(|s| (s.domain(), false))
            .chain(JobSite::SIGNED_IN.into_iter().map(|s| (s.domain(), true)))
            .collect();
        let site_choices: Vec<Choice<&'static str>> = all_sites
            .iter()
            .map(|&(domain, signed_in)| {
                let label = if signed_in {
                    format!("{domain} (browser sign-in)")
                } else {
                    domain.to_string()
                };
                Choice::new(domain, label)
            })
            .collect();
        let preselected: Vec<usize> = all_sites
            .iter()
            .enumerate()
            .filter_map(|(idx, &(domain, _))| form.site_enabled(domain).then_some(idx))
            .collect();

        let selected_domains = ui::choose_many("Job sites to search", &site_choices, &preselected)?;
        for &(domain, _) in &all_sites {
            form.set_site_enabled(domain, selected_domains.contains(&domain));
        }

        if workspace::omarchy_hyprland() {
            println!();
            let chosen_ws = prompt_scan_workspace(&workspace::effective())?;
            workspace::save(&chosen_ws).map_err(Flow::Error)?;
        }

        println!();
        form.tailor_from_score = ui::input(
            "Auto-write score threshold",
            "0–100, or 101 for manual writing only",
            &form.tailor_from_score,
            false,
        )?;
        auto_write_top = ui::input(
            "Top matches to auto-write per scan",
            "Default 3; 0 for off (written after all matches are found)",
            &auto_write_top,
            false,
        )?;

        match setup_steps::save_search(context, step, form.clone(), &priorities, &auto_write_top).await {
            Ok(()) => return Ok("Your job search and ranking priorities are saved.".into()),
            Err(SaveError::Invalid(errors)) => validation_errors = errors,
            Err(SaveError::Failed(error)) => return Err(error.into()),
        }
    }
}

pub(super) fn prompt_scan_workspace(current: &ScanWorkspace) -> std::result::Result<ScanWorkspace, Abort> {
    ui::paragraph(
        "Sites like Indeed require a visible Chrome window during scans. Routing it silently to a dedicated workspace avoids stealing focus while still letting you switch over if a bot check appears.",
        Tone::Muted,
    );
    println!();

    #[derive(Clone, Copy)]
    enum Pick {
        Ws9,
        SpecialJobfinder,
        SpecialScratchpad,
        Custom,
        Current,
    }

    let custom_label = match current {
        ScanWorkspace::Workspace(ws)
            if ws != workspace::DEFAULT_WORKSPACE && ws != "special:jobfinder" && ws != "special:scratchpad" =>
        {
            format!("Custom workspace ({ws})…")
        }
        _ => "Custom workspace number or special:<name>…".into(),
    };

    let options = vec![
        Choice::new(Pick::Ws9, "Workspace 9 (silent · Super + 9 to inspect)"),
        Choice::new(
            Pick::SpecialJobfinder,
            "Special workspace: jobfinder (hidden · hyprctl / custom bind)",
        ),
        Choice::new(
            Pick::SpecialScratchpad,
            "Omarchy scratchpad (hidden · Super + S to toggle)",
        ),
        Choice::new(Pick::Custom, custom_label),
        Choice::new(Pick::Current, "Current workspace (don't move)"),
    ];

    let default_idx = match current {
        ScanWorkspace::Workspace(ws) if ws == workspace::DEFAULT_WORKSPACE => 0,
        ScanWorkspace::Workspace(ws) if ws == "special:jobfinder" => 1,
        ScanWorkspace::Workspace(ws) if ws == "special:scratchpad" => 2,
        ScanWorkspace::Workspace(_) => 3,
        ScanWorkspace::Current => 4,
    };

    loop {
        match ui::choose("Omarchy scan browser workspace", &options, Some(default_idx))? {
            Pick::Ws9 => return Ok(ScanWorkspace::Workspace(workspace::DEFAULT_WORKSPACE.into())),
            Pick::SpecialJobfinder => return Ok(ScanWorkspace::Workspace("special:jobfinder".into())),
            Pick::SpecialScratchpad => return Ok(ScanWorkspace::Workspace("special:scratchpad".into())),
            Pick::Current => return Ok(ScanWorkspace::Current),
            Pick::Custom => {
                let initial = match current {
                    ScanWorkspace::Workspace(ws) => ws.as_str(),
                    ScanWorkspace::Current => workspace::DEFAULT_WORKSPACE,
                };
                match ui::input("Workspace (1–99, special:<name>, or current)", "9", initial, false) {
                    Ok(raw) => match ScanWorkspace::parse(&raw) {
                        Ok(parsed) => return Ok(parsed),
                        Err(err) => ui::notice(Tone::Err, &err),
                    },
                    Err(Abort::Back) => continue,
                    Err(other) => return Err(other),
                }
            }
        }
    }
}

async fn follow_company_flow(context: &Context) -> Result<String> {
    ui::draw_setup_header(Step::Jobs);
    ui::heading("Follow a company");
    println!();
    let form = CompanyForm {
        name: ui::input("Company name", "e.g. Acme", "", false)?,
        page_url: ui::input("Career page URL (optional)", "https://…", "", true)?,
        linkedin_url: ui::input("LinkedIn page URL (optional)", "https://linkedin.com/company/…", "", true)?,
        ..CompanyForm::new_company()
    };
    match company_service::save(context, 0, &form).await {
        Ok((_, message)) => Ok(message),
        Err(company_service::SaveError::Invalid(errors)) => Err(Flow::Error(errors.join("\n"))),
        Err(company_service::SaveError::Failed(error)) => Err(error.into()),
    }
}

async fn first_scan(context: &Arc<Context>, mut notice: Option<(Tone, String)>) -> Result<()> {
    loop {
        let step = setup_steps::search_step(context).await?;
        ui::draw_setup_header(Step::FirstScan);
        ui::paragraph(
            "Try one search, with up to three posts matched in five active minutes. Configured cloud tasks use your API account.",
            Tone::Muted,
        );
        println!();

        if let Some((tone, msg)) = notice.take() {
            ui::notice(tone, &msg);
            println!();
        }
        if let Some(summary) = &step.scan_summary {
            ui::notice(Tone::Ok, summary);
        }
        if let Some(problem) = &step.scan_problem {
            ui::notice(Tone::Warn, problem);
        }
        if step.progress.skipped_scan {
            ui::notice(
                Tone::Muted,
                "First scan skipped. You can run a scan from the dashboard later.",
            );
        }
        if step.scan_summary.is_some() || step.scan_problem.is_some() || step.progress.skipped_scan {
            println!();
        }

        #[derive(Clone, Copy)]
        enum Action {
            Continue,
            Scan,
            Review,
            Skip,
            Back,
            Later,
        }

        let can_continue = step.progress.skipped_scan || step.scan_summary.is_some();
        let mut options = Vec::new();
        if can_continue {
            options.push(Choice::new(Action::Continue, "Continue →"));
        }
        options.push(Choice::new(Action::Scan, "Run trial scan now"));
        if step.id > 0 {
            options.push(Choice::new(Action::Review, "Review posts found"));
        }
        if !step.progress.skipped_scan {
            options.push(Choice::new(Action::Skip, "Skip trial scan for now"));
        }
        options.push(Choice::new(Action::Back, "← Back to Jobs & sites"));
        options.push(Choice::new(Action::Later, "Pause setup (resume later)"));

        match ui::choose("First scan", &options, Some(0))? {
            Action::Continue => return Ok(()),
            Action::Back => return Err(Flow::Back),
            Action::Later => return Err(Flow::Later),
            Action::Skip => {
                let msg = setup_steps::skip_scan(context).await?;
                ui::notice(Tone::Ok, &msg);
                return Ok(());
            }
            Action::Review => {
                show_posts(context, step.id).await?;
            }
            Action::Scan => {
                if let Some(problem) = &step.scan_problem {
                    notice = Some((Tone::Err, problem.clone()));
                    continue;
                }
                if step.id == 0 || step.form.active != "1" {
                    notice = Some((Tone::Err, "Save an active job search first.".into()));
                    continue;
                }
                if !model_plan::overview(context).await?.ready() {
                    notice = Some((
                        Tone::Err,
                        "Prepare your selected models before the trial scan.".into(),
                    ));
                    continue;
                }
                let run = ui::spin(
                    "Running trial scan (up to 3 posts)…",
                    Box::pin(scan_service::scan(Arc::clone(context), Started::Setup)),
                )
                .await?;
                ui::notice(Tone::Ok, &run.summary());
                println!();
                show_posts(context, step.id).await?;
                return Ok(());
            }
        }
    }
}

async fn schedule(
    context: &Context,
    database: &Path,
    port: u16,
    mut notice: Option<(Tone, String)>,
) -> Result<()> {
    loop {
        let current = setup_steps::schedule(context).await;
        let prog = progress::read(context.db()).await?;
        let current_label = current
            .interval_hours
            .map(setup_steps::interval_label)
            .or(prog.manual_scan.then_some("Manual scanning"));

        ui::draw_setup_header(Step::Schedule);
        if let Some((tone, msg)) = notice.take() {
            ui::notice(tone, &msg);
            println!();
        }
        if let Some(label) = current_label {
            ui::kv_table(&[("Current schedule", label.to_string(), Tone::Accent)]);
            println!();
        }
        if let Some(error) = &current.error {
            ui::notice(Tone::Warn, &format!("Couldn't read the scan schedule: {error}"));
            println!();
        }

        #[derive(Clone, Copy)]
        enum Pick {
            Keep,
            Interval(u32),
            Manual,
            Back,
            Later,
        }

        let mut options = Vec::new();
        if let Some(label) = current_label {
            options.push(Choice::new(Pick::Keep, format!("Keep current ({label}) →")));
        }
        for (hours, label) in INTERVALS {
            options.push(Choice::new(Pick::Interval(hours), label));
        }
        options.push(Choice::new(Pick::Manual, "Manual scanning only"));
        options.push(Choice::new(Pick::Back, "← Back to First scan"));
        options.push(Choice::new(Pick::Later, "Pause setup (resume later)"));

        let default_idx = if current_label.is_some() {
            Some(0)
        } else {
            // Default to the first offered interval (or manual if INTERVALS empty).
            Some(0)
        };

        let status_msg = match ui::choose("Scan schedule", &options, default_idx)? {
            Pick::Keep => None,
            Pick::Interval(hours) => Some(setup_steps::schedule_scan(context, hours).await?),
            Pick::Manual => Some(setup_steps::choose_manual(context).await?),
            Pick::Back => return Err(Flow::Back),
            Pick::Later => return Err(Flow::Later),
        };

        // Final review table (like Omarchy's `omarchy_form_review`) before marking setup finished.
        let prog = progress::read(context.db()).await?;
        if !prog.completed {
            render_review_summary(context, status_msg.as_deref()).await?;
            if !ui::confirm("Finish JobFinder setup?", true, "Finish setup", "Back to edit")? {
                continue;
            }
            setup_steps::finish(context).await?;
            ui::notice(Tone::Ok, "Setup complete.");
            if omarchy::available() {
                println!();
                if ui::confirm(super::INSTALL_QUESTION, true, "Add to Omarchy bar", "Not now")? {
                    match omarchy::install(database, Some(port)) {
                        Ok(()) => ui::notice(Tone::Ok, "JobFinder was added to the Omarchy bar."),
                        Err(err) => ui::notice(Tone::Warn, &err),
                    }
                }
            }
            let _ = ui::pause("Press Enter to open the JobFinder dashboard");
        }
        return Ok(());
    }
}

async fn render_review_summary(context: &Context, status_msg: Option<&str>) -> Result<()> {
    let db_info = setup_steps::database(context);
    let pdf_folder = setup_steps::pdf_folder(context).await;
    let plan = model_plan::overview(context).await?;
    let cv_info = setup_steps::cv(context).await.map_err(Flow::Error)?;
    let search = setup_steps::search_step(context).await?;
    let sched = setup_steps::schedule(context).await;
    let prog = progress::read(context.db()).await?;

    ui::draw_setup_header(Step::Schedule);
    ui::heading("Review your setup");
    println!();
    if let Some(msg) = status_msg {
        ui::notice(Tone::Ok, msg);
        println!();
    }

    let models_summary = if plan.configured() {
        let unique: BTreeSet<String> = plan
            .rows
            .iter()
            .filter(|r| !r.current.is_empty())
            .map(|r| r.current.clone())
            .collect();
        unique.into_iter().collect::<Vec<_>>().join(", ")
    } else {
        "Not configured".into()
    };

    let cv_summary = cv_info
        .filled
        .as_ref()
        .map(setup_steps::filled_line)
        .unwrap_or_else(|| "Not imported yet".into());

    let search_summary = if search.id > 0 {
        format!("{} ({})", search.form.name, search.form.keywords)
    } else {
        "No active search".into()
    };

    let scan_summary = if let Some(summary) = &search.scan_summary {
        summary.clone()
    } else if prog.skipped_scan {
        "Skipped for now".into()
    } else {
        "Not run yet".into()
    };

    let schedule_summary = sched
        .interval_hours
        .map(setup_steps::interval_label)
        .or(prog.manual_scan.then_some("Manual scanning"))
        .unwrap_or("Not selected")
        .to_string();

    let mut review_rows = vec![
        ("Database", db_info.path, Tone::Normal),
        ("PDF save folder", pdf_folder.path, Tone::Normal),
        ("Models", models_summary, Tone::Bright),
        (
            "Profile",
            cv_summary,
            if cv_info.filled.is_some() { Tone::Ok } else { Tone::Muted },
        ),
        ("Job search", search_summary, Tone::Normal),
        (
            "Auto-write",
            if search.form.tailor_from_score == "101" || search.auto_write_top == "0" {
                "Manual only".into()
            } else {
                format!(
                    "Top {} per scan (score ≥ {}%)",
                    search.auto_write_top, search.form.tailor_from_score
                )
            },
            Tone::Normal,
        ),
        ("First scan", scan_summary, Tone::Normal),
        ("Schedule", schedule_summary, Tone::Accent),
    ];
    if workspace::omarchy_hyprland() {
        review_rows.push(("Scan browser", workspace::effective().label(), Tone::Accent));
    }
    ui::kv_table(&review_rows);
    println!();
    Ok(())
}

async fn show_posts(context: &Context, id: i64) -> Result<()> {
    let mut after = String::new();
    loop {
        let page = search_service::search_page(context, id, false, &after).await?;
        ui::draw_setup_header(Step::FirstScan);
        ui::heading("Found job posts");
        println!();
        if page.posts.is_empty() {
            ui::notice(Tone::Muted, "No posts found yet.");
        } else {
            let mut rows = Vec::new();
            for post in page.posts {
                let (status, tone) = match post.score {
                    Some(score) => (
                        format!("{}%", score.percent),
                        if score.percent >= 70 { Tone::Ok } else { Tone::Accent },
                    ),
                    None => (
                        post.status_name,
                        if post.error.is_empty() { Tone::Muted } else { Tone::Warn },
                    ),
                };
                let mut heading = post.heading;
                if !post.error.is_empty() {
                    heading.push_str(&format!(" — {}", post.error));
                }
                rows.push(vec![Cell::plain(heading), Cell::styled(status, tone)]);
            }
            ui::table(&["Job post", "Score / Status"], &rows);
        }
        println!();
        match page.next_after {
            Some(next) if ui::confirm("Show more posts?", false, "Next page", "Done")? => after = next,
            _ => {
                let _ = ui::pause("Press Enter to continue");
                return Ok(());
            }
        }
    }
}
