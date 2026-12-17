//! Writing preferences, Writing Style Wizard, and CV/profile review.

use std::path::PathBuf;
use std::sync::Arc;

use jobfinder::account::task_model;
use jobfinder::context::Context;
use jobfinder::llm_jobs::{self, JobKey, JobOutcome, JobPayload, StartOutcome};
use jobfinder::matches::document_box::APPLICATION;
use jobfinder::matches::document_writer::{WritingPreference, WritingPreferences};
use jobfinder::matches::{llm_key, match_service};
use jobfinder::preferences;
use jobfinder::profile::{self, profile_model};
use jobfinder::setup::setup_steps;
use jobfinder::task_manager::running_work::{Stopped, WorkKind};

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
        let completed = context.llm_jobs.take_finished_matching(|j| {
            matches!(j.key, JobKey::ReadCv | JobKey::LearnWritingStyle)
        });
        if !completed.is_empty() {
            for done in completed {
                ui::notice(
                    if done.ok { Tone::Ok } else { Tone::Err },
                    &format!("{}: {}", done.title, done.message),
                );
            }
            println!();
        }
        let cv_running = context.llm_jobs.step_of(&JobKey::ReadCv);
        let style_running = context.llm_jobs.step_of(&JobKey::LearnWritingStyle);
        let pending_style = context.llm_jobs.pending_writing_style();
        ui::show_bg_jobs(context, None);
        if pending_style.is_some() {
            ui::notice(
                Tone::Ok,
                "✓ A newly learned writing style profile is ready to review and save.",
            );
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
            Refresh,
            ReviewLearnedStyle,
            EditAppPrompt,
            ResetAppPrompt,
            EditResumePrompt,
            ResetResumePrompt,
            EditStyle,
            ClearStyle,
            StyleWizard,
            EditProfileDataset,
            ViewProfile,
            ImportCvFile,
            EditYears,
            Back,
        }

        let mut options = Vec::new();
        if cv_running.is_some() || style_running.is_some() {
            options.push(Choice::new(Pick::Refresh, "↻ Refresh status (background AI running)"));
        }
        if pending_style.is_some() {
            options.push(Choice::new(
                Pick::ReviewLearnedStyle,
                "Review & save learned writing style…",
            ));
        }
        options.push(Choice::new(Pick::StyleWizard, "Learn your writing style (Wizard)…"));
        options.push(Choice::new(Pick::EditAppPrompt, "Edit Application prompt…"));
        options.push(Choice::new(Pick::EditResumePrompt, "Edit Résumé prompt…"));
        options.push(Choice::new(Pick::EditStyle, "Edit Writing style profile…"));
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
            options.push(Choice::new(
                Pick::EditProfileDataset,
                "Edit CV dataset (add skills, languages, certs, bullets, about)…",
            ));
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
            Ok(Pick::Refresh) => continue,
            Ok(Pick::ReviewLearnedStyle) => {
                if let Some(style) = context.llm_jobs.pending_writing_style()
                    && let Some(msg) = review_learned_style(context, style).await?
                {
                    notice = Some((Tone::Ok, msg));
                }
            }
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
                if let Some((tone, msg)) = Box::pin(style_wizard(context)).await? {
                    notice = Some((tone, msg));
                }
            }
            Ok(Pick::EditProfileDataset) => {
                if let Some(msg) = Box::pin(edit_profile_dataset(context)).await? {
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
                    let start = llm_jobs::spawn(
                        context,
                        JobKey::ReadCv,
                        format!("Reading CV ({})", ui::fit_width(&name, 26)),
                        "Reading your CV into your profile…",
                        "writing",
                        "CV import failed",
                        move |ctx, _say| async move {
                            let msg = Arc::clone(&ctx.running)
                                .run(WorkKind::Matching, format!("Reading CV ({name})"), async {
                                    setup_steps::read_cv(&ctx, &text, &name, replace).await
                                })
                                .await
                                .map_err(|Stopped| Stopped::SAID.to_string())?
                                .map_err(|e| e.message)?;
                            Ok(JobOutcome::simple("CV profile updated", msg))
                        },
                    );
                    notice = Some(match start {
                        StartOutcome::Started => (
                            Tone::Accent,
                            "⟳ Reading your CV into your profile in background. You'll be notified when done.".into(),
                        ),
                        StartOutcome::AlreadyRunning(step) => {
                            (Tone::Accent, format!("CV import is already running in background ({step})."))
                        }
                    });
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

/// Interactive CV profile dataset editor: add/remove skills, languages, certificates,
/// append bullets to experience/project entries, or edit the About summary.
async fn edit_profile_dataset(context: &Context) -> Result<Option<String>, String> {
    let mut notice: Option<(Tone, String)> = None;
    let mut changed = false;

    loop {
        let skills = profile_model::list_lines(context.db(), "skill")
            .await
            .map_err(|e| e.to_string())?;
        let languages = profile_model::list_lines(context.db(), "language")
            .await
            .map_err(|e| e.to_string())?;
        let certs = profile_model::list_lines(context.db(), "certificate")
            .await
            .map_err(|e| e.to_string())?;
        let entries = profile_model::list_entries(context.db())
            .await
            .map_err(|e| e.to_string())?;
        let contact = profile::contact(context.db()).await.map_err(|e| e.to_string())?;
        let about = contact.as_ref().map(|c| c.about.clone()).unwrap_or_default();

        ui::draw_banner(Some("CV profile dataset"));
        if let Some((tone, msg)) = notice.take() {
            ui::notice(tone, &msg);
            println!();
        }

        let preview = |rows: &[(i64, String)]| -> String {
            if rows.is_empty() {
                "None".into()
            } else {
                let joined = rows
                    .iter()
                    .take(8)
                    .map(|(_, t)| t.as_str())
                    .collect::<Vec<_>>()
                    .join(", ");
                if rows.len() > 8 {
                    format!("{} (+{} more)", ui::fit_width(&joined, 56), rows.len() - 8)
                } else {
                    ui::fit_width(&joined, 66)
                }
            }
        };
        let total_bullets: usize = entries.iter().map(|e| e.bullets.len()).sum();
        ui::kv_table(&[
            (&format!("Skills ({})", skills.len()), preview(&skills), Tone::Bright),
            (&format!("Languages ({})", languages.len()), preview(&languages), Tone::Normal),
            (&format!("Certificates ({})", certs.len()), preview(&certs), Tone::Normal),
            (
                "Experience / entries",
                format!("{} entries · {} bullets", entries.len(), total_bullets),
                Tone::Normal,
            ),
            (
                "About summary",
                if about.trim().is_empty() {
                    "(empty)".into()
                } else {
                    ui::fit_width(about.trim(), 66)
                },
                Tone::Muted,
            ),
        ]);
        println!();

        #[derive(Clone, Copy)]
        enum Pick {
            AddSkillsQuick,
            AddSkillsEditor,
            AddLanguages,
            AddCertificates,
            AddEntryBullets,
            EditAbout,
            RemoveSkills,
            RemoveLanguages,
            RemoveCertificates,
            ViewFull,
            Back,
        }

        let mut options = vec![
            Choice::new(Pick::AddSkillsQuick, "+ Add skills (comma-separated)…"),
            Choice::new(Pick::AddSkillsEditor, "+ Bulk-add skills in editor…"),
            Choice::new(Pick::AddLanguages, "+ Add languages…"),
            Choice::new(Pick::AddCertificates, "+ Add certificates…"),
        ];
        if !entries.is_empty() {
            options.push(Choice::new(
                Pick::AddEntryBullets,
                "+ Add experience / project bullets…",
            ));
        }
        options.push(Choice::new(Pick::EditAbout, "Edit About summary in editor…"));
        if !skills.is_empty() {
            options.push(Choice::new(
                Pick::RemoveSkills,
                format!("Remove skills ({})…", skills.len()),
            ));
        }
        if !languages.is_empty() {
            options.push(Choice::new(
                Pick::RemoveLanguages,
                format!("Remove languages ({})…", languages.len()),
            ));
        }
        if !certs.is_empty() {
            options.push(Choice::new(
                Pick::RemoveCertificates,
                format!("Remove certificates ({})…", certs.len()),
            ));
        }
        options.push(Choice::new(Pick::ViewFull, "Read full CV profile (as matched)"));
        options.push(Choice::new(Pick::Back, "← Back to Writing & Profile"));

        match ui::choose("CV profile dataset", &options, Some(0)) {
            Ok(Pick::Back) | Err(Abort::Back | Abort::Later) => {
                return Ok(changed.then(|| "CV profile dataset updated.".into()));
            }
            Ok(Pick::AddSkillsQuick) => {
                if let Ok(typed) = ui::input(
                    "Skills to add (comma-separated)",
                    "e.g. MySQL, Redis, SOLID principles, webhooks, transactions",
                    "",
                    false,
                ) {
                    let items = profile_model::parse_list_items(&typed);
                    let added = profile_model::add_lines(context.db(), "skill", &items)
                        .await
                        .map_err(|e| e.to_string())?;
                    if added > 0 {
                        changed = true;
                        notice = Some((Tone::Ok, format!("Added {added} skill(s) to your CV profile.")));
                    } else {
                        notice = Some((Tone::Muted, "No new skills added (empty or already present).".into()));
                    }
                }
            }
            Ok(Pick::AddSkillsEditor) => {
                let editor = preferences::preferred_editor(context.db()).await;
                let template = "# Enter skills to add (one per line or comma-separated). Lines starting with # are ignored.\n";
                if let Ok(edited) = ui::edit_in_editor_with(template, ".txt", Some(&editor)) {
                    let body: String = edited
                        .lines()
                        .filter(|l| !l.trim_start().starts_with('#'))
                        .collect::<Vec<_>>()
                        .join("\n");
                    let items = profile_model::parse_list_items(&body);
                    let added = profile_model::add_lines(context.db(), "skill", &items)
                        .await
                        .map_err(|e| e.to_string())?;
                    if added > 0 {
                        changed = true;
                        notice = Some((Tone::Ok, format!("Added {added} skill(s) to your CV profile.")));
                    } else {
                        notice = Some((Tone::Muted, "No new skills added.".into()));
                    }
                }
            }
            Ok(Pick::AddLanguages) => {
                if let Ok(typed) = ui::input(
                    "Languages to add (comma-separated)",
                    "e.g. Danish (native), English (fluent)",
                    "",
                    false,
                ) {
                    let items = profile_model::parse_list_items(&typed);
                    let added = profile_model::add_lines(context.db(), "language", &items)
                        .await
                        .map_err(|e| e.to_string())?;
                    if added > 0 {
                        changed = true;
                        notice = Some((Tone::Ok, format!("Added {added} language(s) to your CV profile.")));
                    } else {
                        notice = Some((Tone::Muted, "No new languages added.".into()));
                    }
                }
            }
            Ok(Pick::AddCertificates) => {
                if let Ok(typed) = ui::input(
                    "Certificates to add (comma-separated)",
                    "e.g. AWS Solutions Architect, CKA",
                    "",
                    false,
                ) {
                    let items = profile_model::parse_list_items(&typed);
                    let added = profile_model::add_lines(context.db(), "certificate", &items)
                        .await
                        .map_err(|e| e.to_string())?;
                    if added > 0 {
                        changed = true;
                        notice = Some((Tone::Ok, format!("Added {added} certificate(s) to your CV profile.")));
                    } else {
                        notice = Some((Tone::Muted, "No new certificates added.".into()));
                    }
                }
            }
            Ok(Pick::AddEntryBullets) => {
                let mut entry_choices: Vec<Choice<Option<usize>>> = entries
                    .iter()
                    .enumerate()
                    .map(|(i, e)| {
                        let org = if e.organisation.is_empty() {
                            String::new()
                        } else {
                            format!(" · {}", e.organisation)
                        };
                        Choice::new(
                            Some(i),
                            format!("[{}] {}{} ({} bullets)", e.section, e.title, org, e.bullets.len()),
                        )
                    })
                    .collect();
                entry_choices.push(Choice::new(None, "← Cancel"));
                if let Ok(Some(idx)) = ui::choose("Choose an entry to add bullets to", &entry_choices, Some(0)) {
                    let entry = &entries[idx];
                    let editor = preferences::preferred_editor(context.db()).await;
                    let mut initial = format!(
                        "# Add one bullet per line for: {} ({})\n# Lines starting with # are ignored.\n",
                        entry.title, entry.organisation
                    );
                    if !entry.bullets.is_empty() {
                        initial.push_str("# Existing bullets:\n");
                        for b in &entry.bullets {
                            initial.push_str(&format!("# - {b}\n"));
                        }
                    }
                    if let Ok(edited) = ui::edit_in_editor_with(&initial, ".txt", Some(&editor)) {
                        let body: String = edited
                            .lines()
                            .filter(|l| !l.trim_start().starts_with('#'))
                            .collect::<Vec<_>>()
                            .join("\n");
                        let bullets = profile_model::parse_bullet_lines(&body);
                        let added = profile_model::add_entry_bullets(context.db(), entry.id, &bullets)
                            .await
                            .map_err(|e| e.to_string())?;
                        if added > 0 {
                            changed = true;
                            notice = Some((
                                Tone::Ok,
                                format!("Added {added} bullet(s) to {}.", entry.title),
                            ));
                        } else {
                            notice = Some((Tone::Muted, "No new bullets added.".into()));
                        }
                    }
                }
            }
            Ok(Pick::EditAbout) => {
                let editor = preferences::preferred_editor(context.db()).await;
                if let Ok(edited) = ui::edit_in_editor_with(&about, ".txt", Some(&editor))
                    && edited.trim() != about.trim()
                {
                    profile_model::update_about(context.db(), &edited)
                        .await
                        .map_err(|e| e.to_string())?;
                    changed = true;
                    notice = Some((Tone::Ok, "Updated About summary.".into()));
                }
            }
            Ok(Pick::RemoveSkills) => {
                let choices: Vec<Choice<i64>> = skills
                    .iter()
                    .map(|(id, text)| Choice::new(*id, text.clone()))
                    .collect();
                if let Ok(ids) = ui::choose_many("Select skills to remove", &choices, &[])
                    && !ids.is_empty()
                {
                    let removed = profile_model::remove_lines(context.db(), &ids)
                        .await
                        .map_err(|e| e.to_string())?;
                    if removed > 0 {
                        changed = true;
                        notice = Some((Tone::Ok, format!("Removed {removed} skill(s).")));
                    }
                }
            }
            Ok(Pick::RemoveLanguages) => {
                let choices: Vec<Choice<i64>> = languages
                    .iter()
                    .map(|(id, text)| Choice::new(*id, text.clone()))
                    .collect();
                if let Ok(ids) = ui::choose_many("Select languages to remove", &choices, &[])
                    && !ids.is_empty()
                {
                    let removed = profile_model::remove_lines(context.db(), &ids)
                        .await
                        .map_err(|e| e.to_string())?;
                    if removed > 0 {
                        changed = true;
                        notice = Some((Tone::Ok, format!("Removed {removed} language(s).")));
                    }
                }
            }
            Ok(Pick::RemoveCertificates) => {
                let choices: Vec<Choice<i64>> = certs
                    .iter()
                    .map(|(id, text)| Choice::new(*id, text.clone()))
                    .collect();
                if let Ok(ids) = ui::choose_many("Select certificates to remove", &choices, &[])
                    && !ids.is_empty()
                {
                    let removed = profile_model::remove_lines(context.db(), &ids)
                        .await
                        .map_err(|e| e.to_string())?;
                    if removed > 0 {
                        changed = true;
                        notice = Some((Tone::Ok, format!("Removed {removed} certificate(s).")));
                    }
                }
            }
            Ok(Pick::ViewFull) => {
                if let Some(text) = profile::text_for_user(context.db())
                    .await
                    .map_err(|e| e.to_string())?
                {
                    let _ = ui::pager("CV profile (as matched)", &text);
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
    let editor = jobfinder::preferences::preferred_editor(context.db()).await;
    let edited = match ui::edit_in_editor_with(current, ".txt", Some(&editor)) {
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

/// Interactive 4-prompt Writing Style Wizard.
async fn style_wizard(context: &Arc<Context>) -> Result<Option<(Tone, String)>, String> {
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
        return Ok(Some((Tone::Muted, "No writing samples entered; nothing changed.".into())));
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

    let outcome = llm_jobs::spawn(
        context,
        JobKey::LearnWritingStyle,
        "Learning writing style",
        "Analyzing your writing samples…",
        "writing",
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
                    setup_steps::learn_writing_style(&model, samples).await
                })
                .await
                .map_err(|Stopped| Stopped::SAID.to_string())??;
            Ok(JobOutcome::simple(
                "Writing style learned",
                "Open Writing & Profile to review and save your learned style.",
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

pub(super) async fn review_learned_style(context: &Context, mut learned: String) -> Result<Option<String>, String> {
    loop {
        ui::draw_banner(Some("Writing style wizard · Review"));
        let lines: Vec<String> = learned.lines().map(ToOwned::to_owned).collect();
        ui::card(Some("Learned style profile"), &lines, Tone::Normal);
        println!();

        let opts = vec![
            Choice::new(0, "Save this writing style"),
            Choice::new(1, "Edit before saving…"),
            Choice::new(2, "Discard"),
            Choice::new(3, "Decide later"),
        ];
        match ui::choose("Review writing style", &opts, Some(0)) {
            Ok(0) => {
                WritingPreference::Style
                    .save(context.db(), &learned)
                    .await
                    .map_err(|e| e.to_string())?;
                context.llm_jobs.clear_pending_writing_style();
                return Ok(Some("Writing style saved.".into()));
            }
            Ok(1) => {
                let editor = jobfinder::preferences::preferred_editor(context.db()).await;
                if let Ok(edited) = ui::edit_in_editor_with(&learned, ".txt", Some(&editor)) {
                    learned = edited.trim().to_string();
                }
            }
            Ok(2) => {
                context.llm_jobs.clear_pending_writing_style();
                return Ok(Some("Discarded learned writing style.".into()));
            }
            _ => return Ok(None),
        }
    }
}
