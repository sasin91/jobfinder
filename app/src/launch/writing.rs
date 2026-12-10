//! Writing preferences, Writing Style Wizard (`desktop/writing_screen.rs`), and CV/profile review.

use std::path::PathBuf;
use std::sync::Arc;

use jobfinder::account::task_model;
use jobfinder::context::Context;
use jobfinder::matches::document_box::APPLICATION;
use jobfinder::matches::document_writer::{WritingPreference, WritingPreferences};
use jobfinder::matches::{llm_key, match_service};
use jobfinder::profile;
use jobfinder::setup::setup_steps;

use super::ui::{self, Abort, Choice, Tone};

const MAX_PREFERENCE_CHARS: usize = 8_000;

/// Writing & Profile hub.
pub(super) async fn run(context: &Arc<Context>) -> Result<Option<String>, String> {
    let mut notice: Option<(Tone, String)> = None;
    let home = dirs::home_dir().unwrap_or_else(|| PathBuf::from("."));

    loop {
        let app_prefs = WritingPreferences::load(context.db(), WritingPreference::Application)
            .await
            .map_err(|e| e.to_string())?;
        let res_prefs = WritingPreferences::load(context.db(), WritingPreference::Resume)
            .await
            .map_err(|e| e.to_string())?;
        let cv_info = setup_steps::cv(context).await?;
        let profile_text = profile::text_for_user(context.db()).await.map_err(|e| e.to_string())?;

        ui::draw_banner(Some("Writing & Profile"));
        if let Some((tone, msg)) = notice.take() {
            ui::notice(tone, &msg);
            println!();
        }

        let mut kv = vec![
            (
                "Application prompt",
                if app_prefs.prompt.is_some() {
                    "Custom".into()
                } else {
                    "Default".into()
                },
                if app_prefs.prompt.is_some() { Tone::Accent } else { Tone::Normal },
            ),
            (
                "Résumé prompt",
                if res_prefs.prompt.is_some() {
                    "Custom".into()
                } else {
                    "Default".into()
                },
                if res_prefs.prompt.is_some() { Tone::Accent } else { Tone::Normal },
            ),
            (
                "Writing style",
                if app_prefs.style.as_deref().is_some_and(|s| !s.trim().is_empty()) {
                    "✓ Learned / saved".into()
                } else {
                    "Not set".into()
                },
                if app_prefs.style.is_some() { Tone::Ok } else { Tone::Muted },
            ),
            (
                "CV profile",
                cv_info
                    .filled
                    .as_ref()
                    .map(setup_steps::filled_line)
                    .unwrap_or_else(|| "Not imported yet".into()),
                if cv_info.filled.is_some() { Tone::Ok } else { Tone::Warn },
            ),
        ];
        if let Some(years) = &cv_info.years {
            kv.push(("Years of work", setup_steps::years_line(years), Tone::Normal));
        }
        ui::kv_table(&kv);
        println!();

        #[derive(Clone, Copy)]
        enum Pick {
            EditAppPrompt,
            ResetAppPrompt,
            EditResumePrompt,
            ResetResumePrompt,
            EditStyle,
            ClearStyle,
            StyleWizard,
            ViewProfile,
            ImportCvFile,
            EditYears,
            Back,
        }

        let mut options = vec![
            Choice::new(Pick::StyleWizard, "Learn your writing style (Wizard)…"),
            Choice::new(Pick::EditAppPrompt, "Edit Application prompt…"),
            Choice::new(Pick::EditResumePrompt, "Edit Résumé prompt…"),
            Choice::new(Pick::EditStyle, "Edit Writing style profile…"),
        ];
        if app_prefs.prompt.is_some() {
            options.push(Choice::new(Pick::ResetAppPrompt, "Reset Application prompt to default"));
        }
        if res_prefs.prompt.is_some() {
            options.push(Choice::new(Pick::ResetResumePrompt, "Reset Résumé prompt to default"));
        }
        if app_prefs.style.is_some() {
            options.push(Choice::new(Pick::ClearStyle, "Clear Writing style profile"));
        }
        if profile_text.is_some() {
            options.push(Choice::new(Pick::ViewProfile, "Read extracted CV profile"));
        }
        if cv_info.can_read {
            options.push(Choice::new(Pick::ImportCvFile, "Import / replace CV from file…"));
        }
        if cv_info.years.is_some() {
            options.push(Choice::new(Pick::EditYears, "Set years of professional work…"));
        }
        options.push(Choice::new(Pick::Back, "← Back"));

        match ui::choose("Writing & Profile", &options, Some(0)) {
            Ok(Pick::Back) | Err(Abort::Back | Abort::Later) => return Ok(None),
            Ok(Pick::EditAppPrompt) => {
                let current = app_prefs
                    .prompt
                    .unwrap_or_else(|| WritingPreference::Application.default_text());
                if let Some(msg) = edit_preference(context, WritingPreference::Application, "Application prompt", &current).await? {
                    notice = Some((Tone::Ok, msg));
                }
            }
            Ok(Pick::ResetAppPrompt) => {
                WritingPreference::Application
                    .save(context.db(), "")
                    .await
                    .map_err(|e| e.to_string())?;
                notice = Some((Tone::Ok, "Application prompt reset to default.".into()));
            }
            Ok(Pick::EditResumePrompt) => {
                let current = res_prefs
                    .prompt
                    .unwrap_or_else(|| WritingPreference::Resume.default_text());
                if let Some(msg) = edit_preference(context, WritingPreference::Resume, "Résumé prompt", &current).await? {
                    notice = Some((Tone::Ok, msg));
                }
            }
            Ok(Pick::ResetResumePrompt) => {
                WritingPreference::Resume
                    .save(context.db(), "")
                    .await
                    .map_err(|e| e.to_string())?;
                notice = Some((Tone::Ok, "Résumé prompt reset to default.".into()));
            }
            Ok(Pick::EditStyle) => {
                let current = app_prefs.style.unwrap_or_default();
                if let Some(msg) = edit_preference(context, WritingPreference::Style, "Writing style", &current).await? {
                    notice = Some((Tone::Ok, msg));
                }
            }
            Ok(Pick::ClearStyle) => {
                WritingPreference::Style
                    .save(context.db(), "")
                    .await
                    .map_err(|e| e.to_string())?;
                notice = Some((Tone::Ok, "Writing style cleared.".into()));
            }
            Ok(Pick::StyleWizard) => {
                if let Some(msg) = Box::pin(style_wizard(context)).await? {
                    notice = Some((Tone::Ok, msg));
                }
            }
            Ok(Pick::ViewProfile) => {
                if let Some(text) = &profile_text {
                    let _ = ui::pager("Extracted CV profile", text);
                }
            }
            Ok(Pick::ImportCvFile) => {
                let replace = cv_info.filled.is_some();
                if replace
                    && !matches!(
                        ui::confirm("Replace your saved profile with a new CV?", false, "Replace", "Cancel"),
                        Ok(true)
                    )
                {
                    continue;
                }
                if let Ok(path) = ui::pick_file("Select your CV (PDF or text)", &home, false) {
                    let name = path
                        .file_name()
                        .unwrap_or(path.as_os_str())
                        .to_string_lossy()
                        .into_owned();
                    let bytes = match std::fs::read(&path) {
                        Ok(b) => b,
                        Err(err) => {
                            notice = Some((Tone::Err, err.to_string()));
                            continue;
                        }
                    };
                    let text = if bytes.starts_with(b"%PDF-") {
                        match ui::spin("Extracting text from PDF…", Box::pin(match_service::read_pdf(context, bytes))).await {
                            Ok(t) => t,
                            Err(err) => {
                                notice = Some((Tone::Err, err.message));
                                continue;
                            }
                        }
                    } else {
                        match String::from_utf8(bytes) {
                            Ok(t) => t,
                            Err(err) => {
                                notice = Some((Tone::Err, err.to_string()));
                                continue;
                            }
                        }
                    };
                    match ui::spin(
                        "Reading your CV into your profile…",
                        Box::pin(setup_steps::read_cv(context, &text, &name, replace)),
                    )
                    .await
                    {
                        Ok(msg) => notice = Some((Tone::Ok, msg)),
                        Err(err) => notice = Some((Tone::Err, err.message)),
                    }
                }
            }
            Ok(Pick::EditYears) => {
                if let Some(years) = &cv_info.years {
                    let current = setup_steps::years_box(years);
                    if let Ok(typed) = ui::input(
                        "Years of professional work",
                        "Whole number, or empty to count from jobs",
                        &current,
                        true,
                    ) {
                        match setup_steps::save_years_of_work(context, &typed).await {
                            Ok(msg) => notice = Some((Tone::Ok, msg)),
                            Err(err) => notice = Some((Tone::Err, err.message)),
                        }
                    }
                }
            }
            Err(Abort::Error(err)) => return Err(err),
        }
    }
}

async fn edit_preference(
    context: &Context,
    pref: WritingPreference,
    label: &str,
    current: &str,
) -> Result<Option<String>, String> {
    let edited = match ui::edit_in_editor(current, ".txt") {
        Ok(v) => v,
        Err(Abort::Back | Abort::Later) => return Ok(None),
        Err(Abort::Error(_)) => match ui::write_text_initial(label, "", current) {
            Ok(v) => v,
            Err(Abort::Back | Abort::Later) => return Ok(None),
            Err(Abort::Error(err)) => return Err(err),
        },
    };
    let trimmed: String = edited.trim().chars().take(MAX_PREFERENCE_CHARS).collect();
    pref.save(context.db(), &trimmed)
        .await
        .map_err(|e| e.to_string())?;
    Ok(Some(format!("Saved {label}.")))
}

/// Interactive 4-prompt Writing Style Wizard matching `desktop/writing_screen.rs`.
async fn style_wizard(context: &Arc<Context>) -> Result<Option<String>, String> {
    const PROMPTS: [(&str, &str); 4] = [
        (
            "Sample 1 of 4 · Own writing",
            "Paste a short example of your own writing (an old cover letter, email, or LinkedIn note), or skip.",
        ),
        (
            "Sample 2 of 4 · Work you're proud of",
            "Describe a project or problem at work you enjoyed solving, in your own natural voice.",
        ),
        (
            "Sample 3 of 4 · Explaining something technical",
            "Write a short paragraph explaining a tool or craft you know well to a smart colleague.",
        ),
        (
            "Sample 4 of 4 · Why a team works well",
            "What kind of team or workplace brings out your best work? Write naturally.",
        ),
    ];

    let mut samples: Vec<String> = Vec::new();
    for (title, prompt) in PROMPTS {
        ui::draw_banner(Some(&format!("Writing style wizard · {title}")));
        ui::paragraph(prompt, Tone::Muted);
        println!();
        match ui::write_text(title, "Write or paste a few sentences (leave empty to skip)…") {
            Ok(text) => {
                if !text.trim().is_empty() {
                    samples.push(text.trim().to_string());
                }
            }
            Err(Abort::Back) => return Ok(None),
            Err(Abort::Later) => return Ok(None),
            Err(Abort::Error(err)) => return Err(err),
        }
        let total_chars: usize = samples.iter().map(|s| s.chars().count()).sum();
        if total_chars >= MAX_PREFERENCE_CHARS {
            break;
        }
    }

    if samples.is_empty() {
        return Ok(Some("No writing samples entered; nothing changed.".into()));
    }

    let model = llm_key::llm(context, task_model::writing(APPLICATION))
        .await
        .map_err(|e| e.message)?;
    let model_name = model.written_by.clone();
    drop(model);

    if !matches!(
        ui::confirm(
            &format!("Analyze {} sample(s) with {}?", samples.len(), ui::sanitize_inline(&model_name)),
            true,
            "Learn my style",
            "Cancel",
        ),
        Ok(true)
    ) {
        return Ok(None);
    }

    let model = llm_key::llm(context, task_model::writing(APPLICATION))
        .await
        .map_err(|e| e.message)?;
    let mut learned = ui::spin(
        "Learning your writing style…",
        Box::pin(context.running.within(setup_steps::learn_writing_style(&model, samples))),
    )
    .await?;

    loop {
        ui::draw_banner(Some("Writing style wizard · Review"));
        let lines: Vec<String> = learned.lines().map(ToOwned::to_owned).collect();
        ui::card(Some("Learned style profile"), &lines, Tone::Normal);
        println!();

        let opts = vec![
            Choice::new(0, "Save this writing style"),
            Choice::new(1, "Edit before saving…"),
            Choice::new(2, "Discard"),
        ];
        match ui::choose("Review writing style", &opts, Some(0)) {
            Ok(0) => {
                WritingPreference::Style
                    .save(context.db(), &learned)
                    .await
                    .map_err(|e| e.to_string())?;
                return Ok(Some("Writing style saved.".into()));
            }
            Ok(1) => {
                if let Ok(edited) = ui::edit_in_editor(&learned, ".txt") {
                    learned = edited.trim().to_string();
                }
            }
            _ => return Ok(None),
        }
    }
}
