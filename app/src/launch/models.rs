//! Language models (`desktop/language_models.rs`) and Local models (`desktop/local_model.rs`)
//! screens: API keys, per-use routing, per-task models, under-gaming standby provider,
//! llama.cpp setup/downloads, hardware assessment, model folder move, and Laya setup.

use std::path::PathBuf;
use std::sync::Arc;

use jobfinder::account::account_model::{self, APPLICATION, JOB_EVALUATION, RESUME, UseChoices};
use jobfinder::account::account_service::{self, KeyForm, SaveKey};
use jobfinder::account::{llama_setup_service, model_plan};
use jobfinder::context::Context;
use jobfinder::game_mode::stand_in;
use jobfinder::llama::hardware::gigabytes;
use jobfinder::llm::{ANTHROPIC, LLAMA_CPP, LOCAL, OPENAI};
use jobfinder::llm_jobs::{self, JobKey, JobOutcome, StartOutcome};
use jobfinder::setup::setup_steps;

use super::ui::{self, Abort, Cell, Choice, Tone};

/// Language models hub (keys, routing, per-task models, gaming standby, link to Local models).
pub(super) async fn run_language_models(context: &Arc<Context>) -> Result<Option<String>, String> {
    let mut notice: Option<(Tone, String)> = None;

    loop {
        let view = account_service::account_view(context, None)
            .await
            .map_err(|e| e.message)?;

        ui::draw_banner(Some("Language models"));
        ui::paragraph(jobfinder::dashboard::PRIVACY_GUIDANCE, Tone::Muted);
        println!();
        if let Some((tone, msg)) = notice.take() {
            ui::notice(tone, &msg);
            println!();
        }
        if let Some(err) = &view.vault_error {
            ui::notice(Tone::Err, err);
            println!();
        }

        if view.saved.is_empty() {
            ui::notice(Tone::Muted, "No providers configured yet.");
        } else {
            let key_rows: Vec<Vec<Cell>> = view
                .saved
                .iter()
                .map(|k| {
                    let mut detail = Vec::new();
                    if !k.model.is_empty() {
                        detail.push(k.model.clone());
                    }
                    if !k.base_url.is_empty() {
                        detail.push(k.base_url.clone());
                    }
                    if !k.key_hint.is_empty() {
                        detail.push(format!("…{}", k.key_hint));
                    }
                    let status = if k.unreadable {
                        Cell::styled("Unreadable key", Tone::Err)
                    } else {
                        Cell::styled(format!("Saved {}", k.saved_on), Tone::Ok)
                    };
                    vec![
                        Cell::styled(k.provider.clone(), Tone::Bright),
                        Cell::plain(detail.join(" · ")),
                        status,
                    ]
                })
                .collect();
            ui::table(&["Provider", "Model / Endpoint", "Status"], &key_rows);
        }

        if !view.key_uses.is_empty() {
            println!();
            let use_rows: Vec<Vec<Cell>> = view
                .key_uses
                .iter()
                .map(|u| {
                    let chosen = u
                        .choices
                        .iter()
                        .find(|c| c.selected)
                        .map(|c| c.label.clone())
                        .unwrap_or_else(|| "Off".into());
                    vec![
                        Cell::styled(u.label, Tone::Bright),
                        Cell::styled(chosen, Tone::Accent),
                    ]
                })
                .collect();
            ui::table(&["Use", "Active provider"], &use_rows);
        }
        println!();

        #[derive(Clone)]
        enum Pick {
            LocalModels,
            AddKey,
            CheckKey(String),
            DeleteKey(String),
            EditUses,
            EditTaskModels,
            GamingStandby,
            Laya,
            Back,
        }

        let mut options = vec![
            Choice::new(Pick::LocalModels, "Local models (llama.cpp plan, downloads, folder)…"),
            Choice::new(Pick::AddKey, "+ Add or update a provider / API key…"),
        ];
        if !view.key_uses.is_empty() {
            options.push(Choice::new(Pick::EditUses, "Change provider per use (matching / writing)…"));
        }
        if !view.task_models.is_empty() {
            options.push(Choice::new(Pick::EditTaskModels, "Change model per task…"));
        }
        if let Some(while_playing) = &view.while_playing {
            let label = if while_playing.is_empty() {
                "Wait quietly".into()
            } else {
                account_model::provider_label(while_playing).to_string()
            };
            options.push(Choice::new(
                Pick::GamingStandby,
                format!("Under gaming standby (current: {label})…"),
            ));
        }
        for k in &view.saved {
            options.push(Choice::new(
                Pick::CheckKey(k.provider_value.clone()),
                format!("Check provider: {}", k.provider),
            ));
            options.push(Choice::new(
                Pick::DeleteKey(k.provider_value.clone()),
                format!("Delete provider: {}", k.provider),
            ));
        }
        options.push(Choice::new(Pick::Laya, "Laya second-opinion model (optional)…"));
        options.push(Choice::new(Pick::Back, "← Back"));

        match ui::choose("Language models", &options, Some(0)) {
            Ok(Pick::Back) | Err(Abort::Back | Abort::Later) => return Ok(None),
            Ok(Pick::LocalModels) => {
                if let Some(msg) = Box::pin(run_local_models(context)).await? {
                    notice = Some((Tone::Ok, msg));
                }
            }
            Ok(Pick::AddKey) => {
                if let Some(msg) = Box::pin(add_key_flow(context)).await? {
                    notice = Some((Tone::Ok, msg));
                }
            }
            Ok(Pick::CheckKey(provider)) => {
                let res = ui::spin(
                    &format!("Checking {}…", account_model::provider_label(&provider)),
                    Box::pin(context.running.within(account_service::check_key(context, &provider))),
                )
                .await;
                match res {
                    Ok(msg) => notice = Some((Tone::Ok, msg)),
                    Err(err) => notice = Some((Tone::Err, err.message)),
                }
            }
            Ok(Pick::DeleteKey(provider)) => {
                let label = account_model::provider_label(&provider);
                if matches!(
                    ui::confirm(&format!("Delete {label} key/configuration?"), false, "Delete", "Cancel"),
                    Ok(true)
                ) {
                    match account_service::delete_key(context, &provider).await {
                        Ok(msg) => notice = Some((Tone::Ok, msg)),
                        Err(err) => notice = Some((Tone::Err, err.message)),
                    }
                }
            }
            Ok(Pick::EditUses) => {
                let mut chosen_eval = selected_value(&view.key_uses, JOB_EVALUATION);
                let mut chosen_app = selected_value(&view.key_uses, APPLICATION);
                let mut chosen_res = selected_value(&view.key_uses, RESUME);

                for ku in &view.key_uses {
                    let opts: Vec<Choice<String>> = ku
                        .choices
                        .iter()
                        .map(|c| Choice::new(c.value.clone(), c.label.clone()))
                        .collect();
                    let def = ku.choices.iter().position(|c| c.selected).or(Some(0));
                    match ui::choose(&format!("Provider for {}", ku.label), &opts, def) {
                        Ok(val) => {
                            let opt = (!val.is_empty()).then_some(val);
                            match ku.use_ {
                                JOB_EVALUATION => chosen_eval = opt,
                                APPLICATION => chosen_app = opt,
                                RESUME => chosen_res = opt,
                                _ => {}
                            }
                        }
                        Err(Abort::Back) => break,
                        Err(Abort::Later) => return Ok(None),
                        Err(Abort::Error(err)) => return Err(err),
                    }
                }
                let uses = UseChoices {
                    resume: chosen_res,
                    application: chosen_app,
                    job_evaluation: chosen_eval,
                };
                match account_service::save_uses(context, &uses).await {
                    Ok(msg) => {
                        let _ = ui::spin(
                            "Ensuring selected local models are ready…",
                            Box::pin(model_plan::download_selected(Arc::clone(context))),
                        )
                        .await;
                        notice = Some((Tone::Ok, msg.to_string()));
                    }
                    Err(err) => notice = Some((Tone::Err, err.message)),
                }
            }
            Ok(Pick::EditTaskModels) => {
                let mut updates: Vec<(String, String)> = Vec::new();
                for row in &view.task_models {
                    if row.picks_a_file {
                        let opts: Vec<Choice<String>> = row
                            .choices
                            .iter()
                            .map(|c| Choice::new(c.value.clone(), c.label.clone()))
                            .collect();
                        let def = row.choices.iter().position(|c| c.selected).or(Some(0));
                        match ui::choose(&format!("Model for {}", row.label), &opts, def) {
                            Ok(v) => updates.push((row.task.to_string(), v)),
                            Err(Abort::Back) => break,
                            Err(Abort::Later) => return Ok(None),
                            Err(Abort::Error(err)) => return Err(err),
                        }
                    } else {
                        match ui::input(&format!("Model for {}", row.label), &row.keys_own, &row.model, true) {
                            Ok(v) => updates.push((row.task.to_string(), v)),
                            Err(Abort::Back) => break,
                            Err(Abort::Later) => return Ok(None),
                            Err(Abort::Error(err)) => return Err(err),
                        }
                    }
                }
                if !updates.is_empty() {
                    match account_service::save_task_models(context, &updates).await {
                        Ok(msg) => {
                            let _ = ui::spin(
                                "Preparing selected local models…",
                                Box::pin(model_plan::download_selected(Arc::clone(context))),
                            )
                            .await;
                            notice = Some((Tone::Ok, msg.to_string()));
                        }
                        Err(err) => notice = Some((Tone::Err, err.message)),
                    }
                }
            }
            Ok(Pick::GamingStandby) => {
                let mut opts = vec![Choice::new(String::new(), "Wait quietly (pause scans while gaming)")];
                for k in &view.saved {
                    if matches!(k.provider_value.as_str(), OPENAI | ANTHROPIC) {
                        opts.push(Choice::new(
                            k.provider_value.clone(),
                            format!("Use {} while gaming", k.provider),
                        ));
                    }
                }
                if let Ok(picked) = ui::choose("While a game is running", &opts, Some(0)) {
                    match stand_in::choose(context, &picked).await {
                        Ok(msg) => notice = Some((Tone::Ok, msg)),
                        Err(err) => notice = Some((Tone::Err, err.message)),
                    }
                }
            }
            Ok(Pick::Laya) => {
                let laya = setup_steps::laya(context);
                laya_menu(&laya)?;
            }
            Err(Abort::Error(err)) => return Err(err),
        }
    }
}

fn selected_value(uses: &[jobfinder::account::saved_key::KeyUse], name: &str) -> Option<String> {
    uses.iter()
        .find(|u| u.use_ == name)
        .and_then(|u| u.choices.iter().find(|c| c.selected))
        .map(|c| c.value.clone())
        .filter(|v| !v.is_empty())
}

async fn add_key_flow(context: &Arc<Context>) -> Result<Option<String>, String> {
    let provider_opts = vec![
        Choice::new(OPENAI, "OpenAI (API key)"),
        Choice::new(ANTHROPIC, "Anthropic / Claude (API key)"),
        Choice::new(LOCAL, "Local OpenAI-compatible API (Ollama, LM Studio)"),
        Choice::new(LLAMA_CPP, "This app's own local model (llama.cpp)"),
    ];
    let provider = match ui::choose("Select provider", &provider_opts, Some(0)) {
        Ok(p) => p,
        Err(Abort::Back | Abort::Later) => return Ok(None),
        Err(Abort::Error(err)) => return Err(err),
    };

    let default_model = jobfinder::llm::default_model(provider).unwrap_or("");
    let model = match ui::input(
        "Model name",
        if default_model.is_empty() { "Optional model name" } else { default_model },
        default_model,
        true,
    ) {
        Ok(v) => v,
        Err(Abort::Back | Abort::Later) => return Ok(None),
        Err(Abort::Error(err)) => return Err(err),
    };

    let base_url = if provider == LOCAL {
        match ui::input(
            "Base URL",
            account_service::BASE_URL_PLACEHOLDER,
            account_service::BASE_URL_PLACEHOLDER,
            false,
        ) {
            Ok(v) => v,
            Err(Abort::Back | Abort::Later) => return Ok(None),
            Err(Abort::Error(err)) => return Err(err),
        }
    } else {
        String::new()
    };

    let api_key = if provider == LLAMA_CPP {
        String::new()
    } else {
        match ui::password(
            if provider == LOCAL { "API key (optional)" } else { "API key" },
            "Paste key",
        ) {
            Ok(v) => v,
            Err(Abort::Back | Abort::Later) => return Ok(None),
            Err(Abort::Error(err)) => return Err(err),
        }
    };

    let form = KeyForm {
        provider: provider.to_string(),
        model,
        api_key,
        base_url,
    };
    match account_service::save_key(context, &form).await {
        Ok(SaveKey::Saved { message, .. }) => {
            if provider == LLAMA_CPP {
                let _ = ui::spin(
                    "Preparing local model…",
                    Box::pin(model_plan::download_selected(Arc::clone(context))),
                )
                .await;
            }
            Ok(Some(message))
        }
        Ok(SaveKey::Invalid { errors, .. }) => Err(errors.join("\n")),
        Err(err) => Err(err.message),
    }
}

/// Local models screen (`desktop/local_model.rs` parity): hardware inventory, task plan,
/// llama.cpp runtime download, catalog downloads, base model, folder move, local checks.
pub(super) async fn run_local_models(context: &Arc<Context>) -> Result<Option<String>, String> {
    let mut notice: Option<(Tone, String)> = None;

    loop {
        let view = llama_setup_service::llama_setup_view(context)
            .await
            .map_err(|e| e.message)?;

        ui::draw_banner(Some("Local models (llama.cpp)"));
        if let Some((tone, msg)) = notice.take() {
            ui::notice(tone, &msg);
            println!();
        }
        let completed_checks = context
            .llm_jobs
            .take_finished_matching(|j| matches!(j.key, JobKey::CheckLocalModel { .. }));
        if !completed_checks.is_empty() {
            for done in completed_checks {
                ui::notice(
                    if done.ok { Tone::Ok } else { Tone::Err },
                    &format!("{}: {}", done.title, done.message),
                );
            }
            println!();
        }
        ui::show_bg_jobs(context, None);

        let mut kv = vec![
            ("Computer", view.computer.clone(), Tone::Normal),
            ("Models folder", view.models_folder.clone(), Tone::Bright),
            (
                "llama.cpp server",
                if view.server_found {
                    format!("✓ {}", view.server_path)
                } else {
                    format!("Not installed ({})", view.build_label)
                },
                if view.server_found { Tone::Ok } else { Tone::Warn },
            ),
        ];
        if let Some(problem) = &view.card_problem {
            kv.push(("GPU notice", problem.clone(), Tone::Warn));
        }
        if let Some(dl) = &view.download {
            let tone = if dl.why_failed.is_some() {
                Tone::Err
            } else if dl.running {
                Tone::Accent
            } else {
                Tone::Ok
            };
            let status = if let Some(err) = &dl.why_failed {
                format!("Failed: {err}")
            } else if dl.running {
                format!("Downloading {} · {}", dl.what, dl.progress)
            } else {
                format!("Finished {}", dl.what)
            };
            kv.push(("Download", status, tone));
        }
        ui::kv_table(&kv);

        if let Some(plan) = &view.plan {
            println!();
            let rows: Vec<Vec<Cell>> = plan
                .rows
                .iter()
                .map(|r| {
                    let model = if !r.current.is_empty() {
                        r.current.clone()
                    } else if let Some(s) = r.suggested {
                        format!("{s} (recommended)")
                    } else {
                        "Unset".into()
                    };
                    let (st, tone) = if r.runtime.is_some() {
                        if r.downloaded && r.runtime_available {
                            ("✓ Ready", Tone::Ok)
                        } else {
                            ("↓ Needs download", Tone::Warn)
                        }
                    } else if !r.provider.is_empty() {
                        ("✓ Cloud/API", Tone::Ok)
                    } else {
                        ("Unset", Tone::Warn)
                    };
                    vec![
                        Cell::plain(r.task.label),
                        Cell::styled(model, Tone::Bright),
                        Cell::styled(st, tone),
                    ]
                })
                .collect();
            ui::table(&["Task", "Model", "Status"], &rows);
            if plan.download_bytes > 0 {
                ui::paragraph(
                    &format!("Estimated remaining download: ~{}", gigabytes(plan.download_bytes)),
                    Tone::Muted,
                );
            }
        }
        println!();

        #[derive(Clone)]
        enum Pick {
            PrepareSelected,
            EvaluateAgain,
            CheckTaskModel(String),
            DownloadServer,
            DownloadModel(String),
            UseBaseModel(String),
            MoveFolder,
            Refresh,
            Back,
        }

        let mut options = Vec::new();
        if let Some(plan) = &view.plan {
            options.push(Choice::new(
                Pick::PrepareSelected,
                "Prepare / download selected task models",
            ));
            options.push(Choice::new(
                Pick::EvaluateAgain,
                "Evaluate hardware & recommendations again",
            ));
            for r in &plan.rows {
                if r.runtime.is_some() && !r.current.is_empty() && r.downloaded && r.runtime_available {
                    options.push(Choice::new(
                        Pick::CheckTaskModel(r.current.clone()),
                        format!("Run local check: {} ({})", r.task.label, r.current),
                    ));
                }
            }
        }
        options.push(Choice::new(
            Pick::DownloadServer,
            if view.server_found {
                "Download llama.cpp again"
            } else {
                "Download llama.cpp"
            },
        ));
        for m in &view.downloaded {
            options.push(Choice::new(
                Pick::UseBaseModel(m.file.to_string()),
                format!("Use as base model: {} ({} · {})", m.label, m.size, m.fit),
            ));
        }
        for m in &view.to_download {
            if !m.too_big {
                let rec = if m.recommended { " [recommended]" } else { "" };
                options.push(Choice::new(
                    Pick::DownloadModel(m.file.to_string()),
                    format!("Download model: {}{rec} ({} · {})", m.label, m.size, m.fit),
                ));
            }
        }
        options.push(Choice::new(Pick::MoveFolder, "Move models folder…"));
        options.push(Choice::new(Pick::Refresh, "Refresh download status"));
        options.push(Choice::new(Pick::Back, "← Back"));

        match ui::choose("Local models", &options, Some(0)) {
            Ok(Pick::Back) | Err(Abort::Back | Abort::Later) => return Ok(None),
            Ok(Pick::Refresh) => {}
            Ok(Pick::PrepareSelected) => {
                let res = ui::spin(
                    "Preparing selected local models…",
                    Box::pin(model_plan::download_selected(Arc::clone(context))),
                )
                .await;
                match res {
                    Ok(msg) => notice = Some((Tone::Ok, msg)),
                    Err(err) => notice = Some((Tone::Err, err.message)),
                }
            }
            Ok(Pick::EvaluateAgain) => {
                let res = ui::spin(
                    "Evaluating hardware & local models…",
                    Box::pin(model_plan::evaluate_again(context)),
                )
                .await;
                match res {
                    Ok(msg) => notice = Some((Tone::Ok, msg)),
                    Err(err) => notice = Some((Tone::Err, err.message)),
                }
            }
            Ok(Pick::CheckTaskModel(file)) => {
                let file_owned = file.clone();
                let start = llm_jobs::spawn(
                    context,
                    JobKey::CheckLocalModel {
                        file: file_owned.clone(),
                    },
                    format!("Checking {}", ui::fit_width(&file_owned, 28)),
                    "Running local model check…",
                    "llama_setup",
                    format!("Local check failed ({file_owned})"),
                    move |ctx, _say| async move {
                        let msg = model_plan::check(&ctx, &file_owned)
                            .await
                            .map_err(|err| err.message)?;
                        Ok(JobOutcome::simple("Local model check passed", msg))
                    },
                );
                notice = Some(match start {
                    StartOutcome::Started => (
                        Tone::Accent,
                        format!("⟳ Running local check on {file} in background. You'll be notified when done."),
                    ),
                    StartOutcome::AlreadyRunning(step) => (
                        Tone::Accent,
                        format!("Local check on {file} is already running ({step})."),
                    ),
                });
            }
            Ok(Pick::DownloadServer) => match llama_setup_service::download_server(context) {
                Ok(()) => notice = Some((
                    Tone::Accent,
                    "Started downloading llama.cpp in background. Refresh or check Task Manager.".into(),
                )),
                Err(err) => notice = Some((Tone::Err, err.message)),
            },
            Ok(Pick::DownloadModel(file)) => match llama_setup_service::download_model(context, &file) {
                Ok(()) => notice = Some((
                    Tone::Accent,
                    format!("Started downloading {file} in background. Refresh or check Task Manager."),
                )),
                Err(err) => notice = Some((Tone::Err, err.message)),
            },
            Ok(Pick::UseBaseModel(file)) => match llama_setup_service::use_model(context, &file).await {
                Ok(saved) => {
                    let _ = ui::spin(
                        "Preparing local runtime…",
                        Box::pin(model_plan::download_selected(Arc::clone(context))),
                    )
                    .await;
                    notice = Some((Tone::Ok, saved.message));
                }
                Err(err) => notice = Some((Tone::Err, err.message)),
            },
            Ok(Pick::MoveFolder) => {
                let start = PathBuf::from(&view.models_folder);
                if let Ok(folder) = ui::pick_file("Choose new models folder", &start, true) {
                    let res = llama_setup_service::move_models(context, folder, |line| {
                        ui::notice(Tone::Muted, line);
                    })
                    .await;
                    match res {
                        Ok(msg) => notice = Some((Tone::Ok, msg)),
                        Err(err) => notice = Some((Tone::Err, err.message)),
                    }
                }
            }
            Err(Abort::Error(err)) => return Err(err),
        }
    }
}

fn laya_menu(laya: &setup_steps::LayaStep) -> Result<(), String> {
    let mut notice: Option<(Tone, String)> = None;
    loop {
        ui::draw_banner(Some("Laya second-opinion model (optional)"));
        if let Some((tone, msg)) = notice.take() {
            ui::notice(tone, &msg);
            println!();
        }
        ui::kv_table(&[
            (
                "Status",
                if laya.ready { "✓ Ready".into() } else { "Not installed (optional)".into() },
                if laya.ready { Tone::Ok } else { Tone::Muted },
            ),
            ("Model folder", laya.folder.clone(), Tone::Bright),
        ]);
        println!();

        #[derive(Clone, Copy)]
        enum Pick {
            CopyPrompt,
            ViewPrompt,
            CopyCmds,
            CopyFolder,
            Back,
        }
        let options = vec![
            Choice::new(Pick::CopyPrompt, "Copy AI agent prompt to clipboard"),
            Choice::new(Pick::ViewPrompt, "View AI agent prompt"),
            Choice::new(Pick::CopyCmds, "Copy export commands to clipboard"),
            Choice::new(Pick::CopyFolder, "Copy model folder path"),
            Choice::new(Pick::Back, "← Back"),
        ];
        match ui::choose("Laya setup", &options, Some(0)) {
            Ok(Pick::Back) | Err(Abort::Back | Abort::Later) => return Ok(()),
            Ok(Pick::CopyPrompt) => match ui::copy_to_clipboard(&laya.agent_prompt) {
                Ok(_) => notice = Some((Tone::Ok, "Copied AI agent prompt.".into())),
                Err(err) => notice = Some((Tone::Warn, err)),
            },
            Ok(Pick::ViewPrompt) => {
                let _ = ui::pager("Laya AI agent prompt", &laya.agent_prompt);
            }
            Ok(Pick::CopyCmds) => match ui::copy_to_clipboard(&laya.export_commands) {
                Ok(_) => notice = Some((Tone::Ok, "Copied Laya export commands.".into())),
                Err(err) => notice = Some((Tone::Warn, err)),
            },
            Ok(Pick::CopyFolder) => match ui::copy_to_clipboard(&laya.folder) {
                Ok(_) => notice = Some((Tone::Ok, "Copied Laya folder path.".into())),
                Err(err) => notice = Some((Tone::Warn, err)),
            },
            Err(Abort::Error(err)) => return Err(err),
        }
    }
}
