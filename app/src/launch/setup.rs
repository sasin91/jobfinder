//! The terminal dashboard’s resumable setup wizard and job review.

use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use jobfinder::account::account_service::{self, KeyForm, SaveKey};
use jobfinder::account::{account_model, llama_setup_service, model_plan, task_model};
use jobfinder::companies::company_service::{self, CompanyForm};
use jobfinder::context::Context;
use jobfinder::job_scan::scan_service::{self, Started};
use jobfinder::job_scan::search_service::{self, SaveError};
use jobfinder::job_sites::JobSite;
use jobfinder::llm::{ANTHROPIC, LOCAL, OPENAI};
use jobfinder::matches::document_box::APPLICATION;
use jobfinder::matches::document_writer::WritingPreference;
use jobfinder::matches::match_model;
use jobfinder::matches::saved_match_row::SavedMatchRow;
use jobfinder::matches::{llm_key, match_service};
use jobfinder::scan_schedule::INTERVALS;
use jobfinder::setup::{
    progress,
    setup_steps::{self, Step},
};

/// Navigation is available at each prompt, including halfway through a form.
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

pub fn choose_database(default: &Path) -> std::result::Result<Option<PathBuf>, String> {
    let folder = default.parent().unwrap_or(default);
    println!(
        "JobFinder will keep your database and app data in {}.",
        display(&folder.display().to_string())
    );
    match ask("Choose another folder or press Enter to use the default") {
        Ok(folder) if folder.is_empty() => Ok(Some(default.to_path_buf())),
        Ok(folder) => Ok(Some(PathBuf::from(folder).join(jobfinder::db::FILE))),
        Err(Flow::Back | Flow::Later) => Ok(None),
        Err(Flow::Error(error)) => Err(error),
    }
}

pub(super) fn run(runtime: &tokio::runtime::Runtime, database: &Path) -> std::result::Result<bool, String> {
    super::super::open_log(database.parent().unwrap_or(Path::new(".")));
    let context = Arc::new(super::super::app_context(runtime.handle(), database, None, None)?);
    runtime.block_on(async {
        let saved = progress::read(context.db()).await.map_err(|e| e.to_string())?;
        let step = if saved.completed {
            Step::Storage
        } else {
            Step::from_index(saved.current_step)
        };
        setup_steps::visit(&context, step).await.map_err(|e| e.to_string())?;
        setup(&context, step).await?;
        Ok(progress::read(context.db()).await.map_err(|e| e.to_string())?.completed)
    })
}

async fn setup(context: &Arc<Context>, mut step: Step) -> std::result::Result<(), String> {
    println!("\nSet up JobFinder\nEnter :back to go back or :later to return to the dashboard.");
    loop {
        println!("\n{} of {} · {}", step as usize + 1, Step::ALL.len(), step.label());
        let answer = match step {
            Step::Storage => storage(context).await,
            Step::Models => models(context).await,
            Step::Cv => cv(context).await,
            Step::Jobs => jobs_and_sites(context).await,
            Step::FirstScan => first_scan(context).await,
            Step::Schedule => schedule(context).await,
        };
        let next = match answer {
            Ok(()) if step == Step::Schedule => return Ok(()),
            Ok(()) => Step::from_index(step as usize + 1),
            Err(Flow::Later) => return Ok(()),
            Err(Flow::Back) => Step::from_index((step as usize).saturating_sub(1)),
            Err(Flow::Error(error)) => {
                println!("{}", display(&error));
                continue;
            }
        };
        setup_steps::visit(context, next).await.map_err(|e| e.to_string())?;
        step = next;
    }
}

async fn storage(context: &Context) -> Result<()> {
    let database = setup_steps::database(context);
    println!(
        "Database   {}\n{}\n{}",
        display(&database.path),
        database.system,
        database.storage
    );
    if let Some(server) = &context.llama {
        println!(
            "Local models folder   {}",
            display(&server.models_folder().display().to_string())
        );
        let folder = ask("New models folder, or Enter to continue")?;
        if !folder.is_empty() {
            let message = llama_setup_service::move_models(context, PathBuf::from(folder), |line| {
                println!("{}", display(line));
            })
            .await?;
            println!("{}", display(&message));
        }
    } else {
        ask("Press Enter to continue")?;
    }
    Ok(())
}

async fn models(context: &Arc<Context>) -> Result<()> {
    println!("{}", jobfinder::dashboard::PRIVACY_GUIDANCE);
    loop {
        let plan = model_plan::overview(context).await?;
        for row in &plan.rows {
            let model = if row.current.is_empty() {
                row.suggested.unwrap_or("Choose a provider")
            } else {
                &row.current
            };
            println!("{}  {}", row.task.label, display(model));
        }
        let laya = setup_steps::laya(context);
        if laya.ready {
            println!("Laya (optional)  Ready ({})", display(&laya.folder));
        } else {
            println!("Laya (optional)  No model in {}", display(&laya.folder));
        }
        let action = ask(
            "Choose local models [local], a provider [openai/anthropic/local-api], Laya setup [laya], or continue [Enter]",
        )?;
        match action.as_str() {
            "" if plan.configured() => return Ok(()),
            "" => println!("Choose models for CV reading and job evaluation first."),
            "laya" => print_laya_instructions(&laya),
            "local" => {
                let mut choices = Vec::new();
                for row in plan.rows.iter().filter(|row| plan.fresh || row.runtime.is_some()) {
                    let recommended = if row.current.is_empty() {
                        row.suggested.unwrap_or("")
                    } else {
                        &row.current
                    };
                    let model = field(row.task.label, recommended, false)?;
                    choices.push((row.task.name.to_string(), model));
                }
                if choices.is_empty() {
                    return Err(Flow::Error("No tasks are assigned to JobFinder's local runtime. Use Models in the desktop app to change existing task assignments.".into()));
                }
                model_plan::save_choices(context, &choices).await?;
                println!("Preparing local models. Interrupted downloads can be resumed here.");
                println!("{}", model_plan::download_selected(Arc::clone(context)).await?);
            }
            OPENAI | ANTHROPIC | "local-api" => save_provider(context, &action).await?,
            _ => println!("Choose one of the listed actions."),
        }
    }
}

fn print_laya_instructions(laya: &setup_steps::LayaStep) {
    println!("\nLaya (optional)");
    println!(
        "Laya reads a match's requirement verdicts and adds a second reading. Matching and scoring work normally without it."
    );
    println!("Model folder: {} (or pass --laya <folder>)", display(&laya.folder));
    for (index, step) in laya.steps.iter().enumerate() {
        println!("{}. {step}", index + 1);
    }
    println!("Files expected in the folder:");
    for file in laya.files {
        println!("  - {file}");
    }
    println!("\nOne-time export commands:\n{}\n", laya.export_commands);
}

async fn save_provider(context: &Context, provider: &str) -> Result<()> {
    let local = provider == "local-api";
    let form = KeyForm {
        provider: if local { LOCAL } else { provider }.into(),
        model: ask("Model name")?,
        base_url: if local {
            field("API base URL", account_service::BASE_URL_PLACEHOLDER, false)?
        } else {
            String::new()
        },
        api_key: rpassword::prompt_password(if local { "API key (optional) > " } else { "API key > " })?,
    };
    match account_service::save_key(context, &form).await? {
        SaveKey::Saved { message, .. } => println!("{}", display(&message)),
        SaveKey::Invalid { errors, .. } => return Err(Flow::Error(errors.join("\n"))),
    }
    if yes("Use this provider for all tasks?", false)? {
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
    }
    Ok(())
}

async fn cv(context: &Context) -> Result<()> {
    println!("{}", jobfinder::dashboard::PRIVACY_GUIDANCE);
    let current = setup_steps::cv(context).await.map_err(Flow::Error)?;
    if let Some(filled) = &current.filled {
        println!("Saved profile   {}", display(&setup_steps::filled_line(filled)));
    }
    if current.can_read && yes("Import a CV?", current.filled.is_none())? {
        let replace = current.filled.is_some();
        if !replace || yes("Replace the saved profile?", false)? {
            let path = ask("PDF or text file path, or Enter to paste your CV")?;
            let (name, text) = if path.is_empty() {
                (
                    String::new(),
                    multiline("Paste your CV. Enter a line containing only . to finish.")?,
                )
            } else {
                let path = Path::new(&path);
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
                    match_service::read_pdf(context, bytes).await?
                } else {
                    String::from_utf8(bytes)?
                };
                (name, text)
            };
            println!("Reading your CV…");
            println!(
                "{}",
                display(&setup_steps::read_cv(context, &text, &name, replace).await?)
            );
        }
    } else if !current.can_read && current.filled.is_none() {
        println!("Choose a model before importing your CV.");
    }
    if let Some(profile) = jobfinder::profile::text_for_user(context.db()).await? {
        println!("\nReview your extracted profile\n{}", display(&profile));
    }
    let current = setup_steps::cv(context).await.map_err(Flow::Error)?;
    if let Some(years) = &current.years {
        println!("{}", setup_steps::years_line(years));
        let typed = ask("Years of professional work, - to clear, or Enter to keep")?;
        if !typed.is_empty() {
            let years = if typed == "-" { "" } else { &typed };
            println!("{}", setup_steps::save_years_of_work(context, years).await?);
        }
    }
    if yes("Learn your writing style from a sample?", false)? {
        let sample = multiline("Paste a writing sample. Enter a line containing only . to finish.")?;
        let model = llm_key::llm(context, task_model::writing(APPLICATION)).await?;
        let model_name = model.written_by.clone();
        drop(model);
        if yes(&format!("Learn your style with {}?", display(&model_name)), false)? {
            let model = llm_key::llm(context, task_model::writing(APPLICATION)).await?;
            if model.written_by != model_name {
                return Err(Flow::Error(
                    "The writing model changed. Review it before learning.".into(),
                ));
            }
            let style = setup_steps::learn_writing_style(&model, vec![sample])
                .await
                .map_err(Flow::Error)?;
            println!("\nReview your writing style\n{}", display(&style));
            if yes("Save this writing style?", false)? {
                WritingPreference::Style.save(context.db(), &style).await?;
            }
        }
    }
    Ok(())
}

async fn jobs_and_sites(context: &Context) -> Result<()> {
    let step = setup_steps::search_step(context).await?;
    let mut form = step.form.clone();
    let mut priorities = step.ranking_priorities.clone();
    loop {
        form.name = field("Search name", &form.name, false)?;
        form.keywords = field(
            "Job titles or keywords to search for (comma-separated)",
            &form.keywords,
            false,
        )?;
        println!("{} {}", setup_steps::PRIORITY_HELP, setup_steps::PRIORITY_EXAMPLE);
        priorities = field(setup_steps::PRIORITY_LABEL, &priorities, true)?;
        form.location = field("Location", &form.location, true)?;
        form.remote_ok = if yes("Include remote jobs?", form.remote_ok == "1")? {
            "1"
        } else {
            ""
        }
        .into();
        for site in JobSite::ALL.into_iter().chain(JobSite::SIGNED_IN) {
            let domain = site.domain();
            let enabled = yes(&format!("Search {domain}?"), form.site_enabled(domain))?;
            form.set_site_enabled(domain, enabled);
        }
        form.tailor_from_score = field(
            "Minimum match score for automatic writing (101 for manual)",
            &form.tailor_from_score,
            false,
        )?;
        match setup_steps::save_search(context, &step, form.clone(), &priorities).await {
            Ok(()) => break,
            Err(SaveError::Invalid(errors)) => println!("{}", errors.join("\n")),
            Err(SaveError::Failed(error)) => return Err(error.into()),
        }
    }
    println!("Your job search and ranking priorities are saved.");
    if yes("Open the browser to sign in to job sites?", false)? {
        println!("{}", search_service::open_sign_in(context)?);
    }
    if yes("Add a company to follow?", false)? {
        let form = CompanyForm {
            name: ask("Company name")?,
            page_url: ask("Career page (optional)")?,
            linkedin_url: ask("LinkedIn company page (optional)")?,
            ..CompanyForm::new_company()
        };
        match company_service::save(context, 0, &form).await {
            Ok((_, message)) => println!("{}", display(&message)),
            Err(company_service::SaveError::Invalid(errors)) => return Err(Flow::Error(errors.join("\n"))),
            Err(company_service::SaveError::Failed(error)) => return Err(error.into()),
        }
    }
    Ok(())
}

async fn first_scan(context: &Arc<Context>) -> Result<()> {
    let step = setup_steps::search_step(context).await?;
    if let Some(summary) = &step.scan_summary {
        println!("{}", display(summary));
    }
    if let Some(problem) = &step.scan_problem {
        println!("{}", display(problem));
    }
    if step.progress.skipped_scan {
        println!("First scan skipped. You can scan from the dashboard later.");
    }
    println!(
        "Try one search, with up to three posts matched in five active minutes. Configured cloud tasks use your API account."
    );
    loop {
        match ask("Try [scan], skip [skip], review results [review], or continue [Enter]")?.as_str() {
            "scan" => {
                if let Some(problem) = &step.scan_problem {
                    return Err(Flow::Error(problem.clone()));
                }
                if step.id == 0 || step.form.active != "1" {
                    return Err(Flow::Error("Save an active job search first.".into()));
                }
                if !model_plan::overview(context).await?.ready() {
                    return Err(Flow::Error(
                        "Prepare your selected models before the trial scan.".into(),
                    ));
                }
                println!("Running the trial scan…");
                println!(
                    "{}",
                    scan_service::scan(Arc::clone(context), Started::Setup).await?.summary()
                );
                show_posts(context, step.id).await?;
                return Ok(());
            }
            "skip" => {
                println!("{}", setup_steps::skip_scan(context).await?);
                return Ok(());
            }
            "review" if step.id > 0 => show_posts(context, step.id).await?,
            "" if step.progress.skipped_scan || step.scan_summary.is_some() => return Ok(()),
            _ => println!("Try the first scan, or choose skip."),
        }
    }
}

async fn schedule(context: &Context) -> Result<()> {
    let current = setup_steps::schedule(context).await;
    let progress = progress::read(context.db()).await?;
    let choice = current
        .interval_hours
        .map(setup_steps::interval_label)
        .or(progress.manual_scan.then_some("Manual scanning"));
    if let Some(choice) = choice {
        println!("Current choice   {choice}");
    }
    if let Some(error) = &current.error {
        println!("Couldn't read the scan schedule. {}", display(error));
    }
    let hours = INTERVALS
        .iter()
        .map(|(hours, _)| hours.to_string())
        .collect::<Vec<_>>()
        .join(", ");
    let answer = ask(&format!(
        "Choose manual scanning [manual], interval in hours [{hours}], or keep current [Enter]"
    ))?;
    match answer.as_str() {
        "manual" => println!("{}", setup_steps::choose_manual(context).await?),
        "" if choice.is_some() => {}
        _ => {
            let hours = answer
                .parse()
                .ok()
                .filter(|hours| INTERVALS.iter().any(|(interval, _)| interval == hours));
            let Some(hours) = hours else {
                return Err(Flow::Error("Choose an offered interval or manual scanning.".into()));
            };
            println!("{}", setup_steps::schedule_scan(context, hours).await?);
        }
    }
    if !progress.completed {
        if !yes("Finish setup?", true)? {
            return Err(Flow::Later);
        }
        setup_steps::finish(context).await?;
        println!("Setup complete.");
    }
    Ok(())
}

pub(super) async fn review_jobs(pool: &sqlx::SqlitePool) -> std::result::Result<(), String> {
    match show_jobs(pool).await {
        Ok(()) | Err(Flow::Back | Flow::Later) => Ok(()),
        Err(Flow::Error(error)) => Err(error),
    }
}

async fn show_jobs(pool: &sqlx::SqlitePool) -> Result<()> {
    println!("\nSaved matches · Best match");
    let mut after = String::new();
    loop {
        let page = match_model::best_first(pool, 25, &after, "all").await?;
        if page.rows.is_empty() {
            println!("No saved matches yet.");
        }
        for row in &page.rows {
            let row = SavedMatchRow::from(row);
            println!("{}  {}  {}", row.id, display(&row.title), display(&row.about));
        }
        let Some(next) = page.next else {
            ask("Press Enter to return to the dashboard")?;
            return Ok(());
        };
        if !yes("Show more matches?", false)? {
            return Ok(());
        }
        after = next;
    }
}

async fn show_posts(context: &Context, id: i64) -> Result<()> {
    let mut after = String::new();
    loop {
        let page = search_service::search_page(context, id, false, &after).await?;
        if page.posts.is_empty() {
            println!("No posts found yet.");
        }
        for post in page.posts {
            println!(
                "{}  {}",
                display(&post.heading),
                post.score
                    .map_or(post.status_name, |score| format!("{}%", score.percent))
            );
            if !post.error.is_empty() {
                println!("  {}", display(&post.error));
            }
        }
        match page.next_after {
            Some(next) if yes("Show more posts?", false)? => after = next,
            _ => return Ok(()),
        }
    }
}

fn ask(prompt: &str) -> Result<String> {
    print!("{prompt} > ");
    io::stdout().flush()?;
    line().map(|value| value.trim().to_owned())
}

fn line() -> Result<String> {
    let mut value = String::new();
    if io::stdin().read_line(&mut value)? == 0 {
        return Err(Flow::Later);
    }
    match value.trim() {
        ":back" => Err(Flow::Back),
        ":later" => Err(Flow::Later),
        _ => Ok(value),
    }
}

fn field(label: &str, value: &str, can_clear: bool) -> Result<String> {
    let label = if value.is_empty() {
        label.to_string()
    } else {
        let clear = if can_clear { ", - to clear" } else { "" };
        format!("{label} [{}{clear}]", display(value))
    };
    match ask(&label)?.as_str() {
        "" => Ok(value.to_string()),
        "-" if can_clear => Ok(String::new()),
        typed => Ok(typed.to_string()),
    }
}

fn yes(label: &str, default: bool) -> Result<bool> {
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

fn multiline(prompt: &str) -> Result<String> {
    println!("{prompt}");
    let mut text = String::new();
    loop {
        let value = line()?;
        if value.trim() == "." {
            return Ok(text);
        }
        text.push_str(&value);
    }
}

fn display(value: &str) -> String {
    value
        .chars()
        .filter(|c| !c.is_control() || matches!(c, '\n' | '\t'))
        .collect()
}
