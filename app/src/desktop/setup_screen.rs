//! The Setup screen: the setup wizard (setup) in the window. Where the data is, which model the
//! AI runs on, the profile read from the CV, and how often the job scan runs by itself, all
//! through setup_steps, the functions the web page uses. The window opens on it while the app
//! hasn't been set up (setup_steps::is_first_run).

use std::sync::Arc;

use iced::widget::{Column, button, checkbox, column, container, pick_list, row, text, text_editor, text_input};
use iced::{Center, Element, Fill, Task};

use super::matching::{Picked, pick_file};
use super::style;
use super::widgets::{self, CARD_PADDING};
use super::{GAP, Runner};
use super::{drawings, local_model};
use crate::companies::company_service::{self, CompanyForm};
use crate::dashboard::Health;
use crate::llm_jobs::{self, ActiveGuard, JobKey, JobPayload};
use crate::job_scan::{
    scan_lock, scan_service,
    search_service::{self, SaveError, SearchForm},
};
use crate::scan_schedule::{DEFAULT_INTERVAL_HOURS, INTERVALS};
use crate::setup::setup_steps::{self, CvStep, DatabaseStep, LayaStep, PdfFolderStep, ScheduleStep, Step};

/// The CV box's height.
const CV_BOX_HEIGHT: f32 = 220.0;
/// The interval list's width.
const PICK_WIDTH: f32 = 220.0;
/// The years box's width: room for a two-digit number.
const YEARS_BOX_WIDTH: f32 = 80.0;

/// The setup steps' data as read.
pub struct Steps {
    database: DatabaseStep,
    pdf_folder: PdfFolderStep,
    laya: LayaStep,
    cv: CvStep,
    schedule: ScheduleStep,
    search: setup_steps::SearchStep,
}

/// An interval the job scan can run at, for the list.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Interval {
    hours: u32,
    label: &'static str,
}

impl std::fmt::Display for Interval {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.label)
    }
}

/// The intervals offered (scan_schedule::INTERVALS).
fn intervals() -> Vec<Interval> {
    INTERVALS
        .iter()
        .map(|&(hours, label)| Interval { hours, label })
        .collect()
}

/// The interval the list starts on: the task's, or the default.
fn interval_of(hours: Option<u32>) -> Option<Interval> {
    let hours = hours.unwrap_or(DEFAULT_INTERVAL_HOURS);
    intervals().into_iter().find(|interval| interval.hours == hours)
}

#[derive(Default)]
pub struct State {
    pub(super) models: local_model::State,
    /// None until read; Err says why it couldn't be.
    steps: Option<Result<Arc<Steps>, String>>,
    cv_text: text_editor::Content,
    /// The file the CV was picked from, saved with the profile.
    cv_name: String,
    /// "Replace my profile" is ticked.
    replace: bool,
    /// Why the CV couldn't be read, under its box.
    cv_error: Option<String>,
    /// The years of professional work box: the saved years or the suggestion, as typed.
    years_text: String,
    /// Why the years couldn't be saved, under the box.
    years_error: Option<String>,
    interval: Option<Interval>,
    /// Work is running (reading the CV, the scheduler), so the buttons wait.
    busy: bool,
    said: Option<(Health, String)>,
    search_form: SearchForm,
    ranking_priorities: String,
    auto_write_top: String,
    search_dirty: bool,
    search_errors: Vec<String>,
    search_profile_open: bool,
    /// The "Companies to follow" boxes: name, career page and LinkedIn page.
    company_form: CompanyForm,
    /// Why the company couldn't be added, under its boxes.
    company_errors: Vec<String>,
    scanning: bool,
    stage: Step,
    stage_loaded: bool,
    /// Why Finish setup didn't finish, beside the button, since the page's message bar is
    /// scrolled out of sight at the last step.
    finish_error: Option<String>,
    /// Whether Laya's setup instructions are expanded when Laya is already ready.
    laya_instructions_open: bool,
    /// Default folder offered when saving PDFs.
    pdf_save_dir: String,
    pdf_save_dir_dirty: bool,
    pdf_save_dir_error: Option<String>,
}

impl State {
    /// Opens Setup directly on a specific step (e.g. from a dashboard link like `setup#laya`).
    pub fn open_stage(&mut self, stage: Step) {
        self.stage = stage;
        self.stage_loaded = true;
    }
}

#[derive(Clone)]
pub enum Msg {
    Models(local_model::Msg),
    Load,
    LoadSteps,
    Stage(Step),
    StageRecorded(Result<(), String>),
    SearchName(String),
    SearchKeywords(String),
    RankingPriorities(String),
    SearchLocation(String),
    SearchRemote(bool),
    SearchSite(&'static str, bool),
    SearchThreshold(String),
    SearchAutoWriteTop(String),
    ToggleSearchProfile,
    CompanyName(String),
    CompanyPage(String),
    CompanyLinkedIn(String),
    AddCompany,
    /// What adding the company came to: Ok what to say, or Err why not.
    CompanyAdded(Result<String, Vec<String>>),
    /// For the shell: go to the Companies screen.
    ShowCompanies,
    SearchSaved(Step, Result<(), Vec<String>>),
    SignIn,
    FirstScan,
    ScanDone(Result<String, String>),
    StopScan,
    SkipScan,
    Manual,
    Complete,
    Completed(Result<(), String>),
    Later,
    ShowSearches,
    Loaded(Result<Arc<Steps>, String>),
    ChooseCv,
    CvPicked(Result<Picked, String>),
    CvEdit(text_editor::Action),
    Replace(bool),
    ReadCv,
    CvRead(Result<String, String>),
    YearsEdit(String),
    SaveYears,
    /// What saving the years came to: Ok what to say, or Err why not.
    YearsSaved(Result<String, String>),
    Interval(Interval),
    Schedule,
    Unschedule,
    /// What the scheduler said: Ok what to say, or Err why not.
    Scheduled(Result<String, String>),
    /// For the shell: go to Language models.
    ShowLanguageModels,
    /// For the shell: go to Local model.
    ShowLocalModel,
    ShowWritingWizard,
    /// For the shell: go to the Match screen.
    Finish,
    /// What another screen's work came to, said here (a key saved during setup).
    Tell(String),
    ToggleLayaInstructions,
    CopyLayaFolder(String),
    CopyLayaCommands(String),
    CopyLayaAgentPrompt(String),
    PdfDirEdit(String),
    BrowsePdfDir,
    PdfDirPicked(Option<String>),
    SavePdfDir,
    PdfDirSaved(Option<Step>, Result<String, String>),
}

pub fn update(state: &mut State, msg: Msg, runner: &Runner) -> Task<Msg> {
    match msg {
        Msg::Models(local_model::Msg::ShowLanguageModels) => return Task::done(Msg::ShowLanguageModels),
        Msg::Models(local_model::Msg::ShowFullModels) => return Task::done(Msg::ShowLocalModel),
        Msg::Models(msg) => {
            let refresh = matches!(msg, local_model::Msg::ChoicesSaved(Ok(())));
            let task = local_model::update(&mut state.models, msg, runner).map(Msg::Models);
            return if refresh {
                Task::batch([task, Task::done(Msg::LoadSteps)])
            } else {
                task
            };
        }
        Msg::Load => {
            return Task::batch([
                Task::done(Msg::LoadSteps),
                Task::done(Msg::Models(local_model::Msg::Load)),
            ]);
        }
        Msg::LoadSteps => {
            return runner.run(
                |context| async move {
                    let cv = setup_steps::cv(&context).await?;
                    Ok(Arc::new(Steps {
                        database: setup_steps::database(&context),
                        pdf_folder: setup_steps::pdf_folder(&context).await,
                        laya: setup_steps::laya(&context),
                        cv,
                        schedule: setup_steps::schedule(&context).await,
                        search: setup_steps::search_step(&context).await.map_err(|e| e.message)?,
                    }))
                },
                |read| Msg::Loaded(read.and_then(|steps| steps)),
            );
        }
        Msg::Loaded(steps) => {
            if let Ok(steps) = &steps {
                if !state.stage_loaded {
                    state.stage = Step::from_index(steps.search.progress.current_step);
                    state.stage_loaded = true;
                }
                state.interval = interval_of(steps.schedule.interval_hours);
                state.replace = false;
                state.years_text = steps.cv.years.as_ref().map(setup_steps::years_box).unwrap_or_default();
                if !state.search_dirty {
                    state.search_form = steps.search.form.clone();
                    state.ranking_priorities = steps.search.ranking_priorities.clone();
                    state.auto_write_top = steps.search.auto_write_top.clone();
                }
                if !state.pdf_save_dir_dirty {
                    state.pdf_save_dir = steps.pdf_folder.path.clone();
                }
            }
            if let Err(why) = &steps {
                crate::log_line!("setup: the steps couldn't be read: {why}");
            }
            // A read or the scheduler may still be running: its own answer frees the buttons.
            state.steps = Some(steps);
        }
        Msg::ChooseCv => {
            state.busy = true;
            return runner.run(
                |context| async move { pick_file(context).await },
                |picked| Msg::CvPicked(picked.and_then(|picked| picked.map_err(|e| e.message))),
            );
        }
        Msg::SearchName(value) => {
            state.search_form.name = value;
            state.search_dirty = true;
        }
        Msg::Stage(stage) => {
            if state.busy {
                return Task::none();
            }
            state.finish_error = None;
            if state.stage == Step::Storage
                && stage > Step::Storage
                && let Some(Ok(steps)) = &state.steps
                && (state.pdf_save_dir_dirty || !steps.pdf_folder.saved)
            {
                let typed = if state.pdf_save_dir.trim().is_empty() {
                    steps.pdf_folder.default_path.clone()
                } else {
                    state.pdf_save_dir.clone()
                };
                state.busy = true;
                state.pdf_save_dir_error = None;
                return runner.run(
                    move |context| async move { setup_steps::save_pdf_folder(&context, &typed).await },
                    move |answer| Msg::PdfDirSaved(Some(stage), answer.and_then(|r| r.map_err(|e| e.message))),
                );
            }
            if state.stage == Step::Jobs
                && stage > Step::Jobs
                && let Some(Ok(steps)) = &state.steps
                && (steps.search.id == 0 || state.search_dirty || state.search_form.active != "1")
            {
                let steps = Arc::clone(steps);
                let form = state.search_form.clone();
                let priorities = state.ranking_priorities.clone();
                let auto_write_top = state.auto_write_top.clone();
                state.busy = true;
                state.search_errors.clear();
                return runner.run(
                    move |context| async move {
                        setup_steps::save_search(&context, &steps.search, form, &priorities, &auto_write_top)
                            .await
                            .map_err(|e| match e {
                                SaveError::Invalid(why) => why,
                                SaveError::Failed(e) => vec![e.message],
                            })
                    },
                    move |answer| Msg::SearchSaved(stage, answer.unwrap_or_else(|e| Err(vec![e]))),
                );
            }
            if state.stage != stage {
                state.search_profile_open = false;
            }
            state.stage = stage;
            return runner.run(
                move |context| async move { setup_steps::visit(&context, stage).await },
                |r| Msg::StageRecorded(r.and_then(|s| s.map_err(|e| e.message))),
            );
        }
        Msg::StageRecorded(Err(why)) => state.said = Some((Health::Attention, why)),
        Msg::StageRecorded(Ok(())) => {}
        Msg::SearchKeywords(value) => {
            state.search_form.keywords = value;
            state.search_dirty = true;
        }
        Msg::RankingPriorities(value) => {
            state.ranking_priorities = value;
            state.search_dirty = true;
        }
        Msg::SearchLocation(value) => {
            state.search_form.location = value;
            state.search_dirty = true;
        }
        Msg::SearchThreshold(value) => {
            state.search_form.tailor_from_score = value;
            state.search_dirty = true;
        }
        Msg::SearchAutoWriteTop(value) => {
            state.auto_write_top = value;
            state.search_dirty = true;
        }
        Msg::ToggleSearchProfile => state.search_profile_open = !state.search_profile_open,
        Msg::SearchRemote(value) => {
            state.search_form.remote_ok = if value { "1" } else { "" }.into();
            state.search_dirty = true;
        }
        Msg::SearchSite(domain, enabled) => {
            state.search_form.set_site_enabled(domain, enabled);
            state.search_dirty = true;
        }
        Msg::SearchSaved(stage, result) => {
            state.busy = false;
            match result {
                Ok(()) => {
                    state.search_dirty = false;
                    state.search_errors.clear();
                    state.said = Some((
                        Health::Ready,
                        "Your job search and ranking priorities are saved.".into(),
                    ));
                    // Wait for fresh search data before exposing the next step's controls.
                    state.steps = None;
                    return update(state, Msg::Stage(stage), runner).chain(Task::done(Msg::Load));
                }
                Err(errors) => state.search_errors = errors,
            }
        }
        Msg::CompanyName(value) => state.company_form.name = value,
        Msg::CompanyPage(value) => state.company_form.page_url = value,
        Msg::CompanyLinkedIn(value) => state.company_form.linkedin_url = value,
        Msg::AddCompany => {
            if state.busy {
                return Task::none();
            }
            state.busy = true;
            state.company_errors.clear();
            let form = CompanyForm {
                name: state.company_form.name.clone(),
                page_url: state.company_form.page_url.clone(),
                linkedin_url: state.company_form.linkedin_url.clone(),
                ..CompanyForm::new_company()
            };
            return runner.run(
                move |context| async move {
                    company_service::save(&context, 0, &form)
                        .await
                        .map(|(_, said)| said)
                        .map_err(|e| match e {
                            company_service::SaveError::Invalid(why) => why,
                            company_service::SaveError::Failed(e) => vec![e.message],
                        })
                },
                |answer| Msg::CompanyAdded(answer.unwrap_or_else(|e| Err(vec![e]))),
            );
        }
        Msg::CompanyAdded(Ok(said)) => {
            state.busy = false;
            state.company_form = CompanyForm::default();
            state.said = Some((Health::Ready, said));
            return Task::done(Msg::LoadSteps);
        }
        Msg::CompanyAdded(Err(errors)) => {
            state.busy = false;
            for why in &errors {
                crate::log_line!("setup: the company couldn't be added: {why}");
            }
            state.company_errors = errors;
        }
        Msg::SignIn => {
            state.busy = true;
            return runner.run(
                |context| async move { search_service::open_sign_in(&context).map(str::to_string) },
                |r| Msg::Scheduled(r.and_then(|s| s.map_err(|e| e.message))),
            );
        }
        Msg::FirstScan => {
            state.busy = true;
            state.scanning = true;
            state.said = Some((Health::Neutral, "Trying one search, matching up to three posts, for up to five minutes. Configured cloud tasks may incur provider charges. Task manager shows each stage.".into()));
            return runner.run(
                |context| async move {
                    scan_service::scan(context, scan_service::Started::Setup)
                        .await
                        .map(|report| {
                            let mut text = report.summary();
                            if report.posts_found == 0 && report.problems.is_empty() {
                                text.push_str(" No posts found: try broader keywords or another location.");
                            }
                            if report.matched > 0 {
                                text.push_str(" Open the dashboard to review your matches and their reasons.");
                            }
                            text
                        })
                },
                |r| Msg::ScanDone(r.and_then(|s| s.map_err(|e| e.message))),
            );
        }
        Msg::ScanDone(result) => {
            state.busy = false;
            state.scanning = false;
            state.said = Some(match result {
                Ok(s) => (Health::Ready, s),
                Err(e) => (Health::Attention, e),
            });
            return Task::done(Msg::Load);
        }
        Msg::StopScan => {
            return runner.run(
                |context| async move {
                    scan_lock::ask_to_stop(&context)
                        .map(|_| "Stopping the trial scan…".to_string())
                        .map_err(|e| e.to_string())
                },
                |r| Msg::Tell(r.and_then(|s| s).unwrap_or_else(|e| e)),
            );
        }
        Msg::SkipScan => {
            return runner.run(
                |context| async move { setup_steps::skip_scan(&context).await },
                |r| Msg::Scheduled(r.and_then(|s| s.map_err(|e| e.message))),
            );
        }
        Msg::Manual => {
            return runner.run(
                |context| async move { setup_steps::choose_manual(&context).await },
                |r| Msg::Scheduled(r.and_then(|s| s.map_err(|e| e.message))),
            );
        }
        Msg::Complete => {
            state.busy = true;
            state.finish_error = None;
            return runner.run(
                |context| async move { setup_steps::finish(&context).await },
                |r| Msg::Completed(r.and_then(|s| s.map_err(|e| e.message))),
            );
        }
        Msg::Completed(Ok(())) => {
            state.busy = false;
            // Read again, so a later visit knows setup is finished.
            return Task::batch([Task::done(Msg::LoadSteps), Task::done(Msg::Finish)]);
        }
        Msg::Completed(Err(e)) => {
            state.busy = false;
            state.said = Some((Health::Attention, e.clone()));
            state.finish_error = Some(e);
        }
        Msg::CvPicked(picked) => {
            state.busy = false;
            match picked {
                Ok(None) => {}
                Ok(Some((name, text))) => {
                    state.cv_text = text_editor::Content::with_text(&text);
                    state.cv_name = name;
                    state.cv_error = None;
                }
                Err(why) => state.cv_error = Some(why),
            }
        }
        Msg::CvEdit(action) => state.cv_text.perform(action),
        Msg::Replace(replace) => state.replace = replace,
        Msg::ReadCv => {
            state.busy = true;
            state.cv_error = None;
            state.said = Some((Health::Neutral, "Your AI model is reading the CV…".to_string()));
            let (cv_text, cv_name, replace) = (state.cv_text.text(), state.cv_name.clone(), state.replace);
            let label = if cv_name.is_empty() {
                "Reading CV into profile".to_string()
            } else {
                format!("Reading CV ({cv_name})")
            };
            runner
                .context
                .llm_jobs
                .begin(JobKey::ReadCv, label, "Reading your CV into your profile…", "setup#cv");
            return runner.run(
                move |context| async move {
                    let mut guard = ActiveGuard::new(Arc::clone(&context.llm_jobs), JobKey::ReadCv);
                    let res = setup_steps::read_cv(&context, &cv_text, &cv_name, replace).await;
                    guard.disarm();
                    match &res {
                        Ok(said) => {
                            context.llm_jobs.finish(
                                &JobKey::ReadCv,
                                true,
                                "CV profile updated".into(),
                                said.clone(),
                                "setup#cv".into(),
                                JobPayload::None,
                            );
                            llm_jobs::notify(&context, true, "CV profile updated", said, "setup#cv").await;
                        }
                        Err(err) => {
                            context.llm_jobs.finish(
                                &JobKey::ReadCv,
                                false,
                                "CV import failed".into(),
                                err.message.clone(),
                                "setup#cv".into(),
                                JobPayload::None,
                            );
                            llm_jobs::notify(&context, false, "CV import failed", &err.message, "setup#cv").await;
                        }
                    }
                    res
                },
                |answer| Msg::CvRead(answer.and_then(|said| said.map_err(|e| e.message))),
            );
        }
        Msg::CvRead(Ok(said)) => {
            state.busy = false;
            state.cv_text = text_editor::Content::new();
            state.cv_name.clear();
            state.said = Some((Health::Ready, said));
            return Task::done(Msg::Load);
        }
        Msg::CvRead(Err(why)) => {
            state.busy = false;
            state.said = None;
            state.cv_error = Some(why);
        }
        Msg::YearsEdit(typed) => state.years_text = typed,
        Msg::SaveYears => {
            state.busy = true;
            state.years_error = None;
            let typed = state.years_text.clone();
            return runner.run(
                move |context| async move { setup_steps::save_years_of_work(&context, &typed).await },
                |answer| Msg::YearsSaved(answer.and_then(|said| said.map_err(|e| e.message))),
            );
        }
        Msg::YearsSaved(Ok(said)) => {
            state.busy = false;
            state.said = Some((Health::Ready, said));
            return Task::done(Msg::Load);
        }
        Msg::YearsSaved(Err(why)) => {
            state.busy = false;
            state.years_error = Some(why);
        }
        Msg::Interval(interval) => state.interval = Some(interval),
        Msg::Schedule => {
            let Some(interval) = state.interval else {
                return Task::none();
            };
            state.busy = true;
            return runner.run(
                move |context| async move { setup_steps::schedule_scan(&context, interval.hours).await },
                |answer| Msg::Scheduled(answer.and_then(|said| said.map_err(|e| e.message))),
            );
        }
        Msg::Unschedule => {
            state.busy = true;
            return runner.run(
                |context| async move { setup_steps::unschedule_scan(&context).await.map(str::to_string) },
                |answer| Msg::Scheduled(answer.and_then(|said| said.map_err(|e| e.message))),
            );
        }
        Msg::Scheduled(said) => {
            state.busy = false;
            state.said = Some(match said {
                Ok(said) => (Health::Ready, said),
                Err(why) => (Health::Attention, why),
            });
            return Task::done(Msg::Load);
        }
        // The shell changes screens.
        Msg::Tell(said) => state.said = Some((Health::Ready, said)),
        Msg::ToggleLayaInstructions => state.laya_instructions_open = !state.laya_instructions_open,
        Msg::CopyLayaFolder(folder) => {
            state.said = Some((Health::Ready, "Copied the Laya model folder path.".into()));
            return iced::clipboard::write(folder);
        }
        Msg::CopyLayaCommands(commands) => {
            state.said = Some((Health::Ready, "Copied the Laya export commands.".into()));
            return iced::clipboard::write(commands);
        }
        Msg::CopyLayaAgentPrompt(prompt) => {
            state.said = Some((
                Health::Ready,
                "Copied the AI agent prompt for setting up Laya.".into(),
            ));
            return iced::clipboard::write(prompt);
        }
        Msg::PdfDirEdit(value) => {
            state.pdf_save_dir = value;
            state.pdf_save_dir_dirty = true;
            state.pdf_save_dir_error = None;
        }
        Msg::BrowsePdfDir => {
            if state.busy {
                return Task::none();
            }
            state.busy = true;
            state.pdf_save_dir_error = None;
            let start = crate::preferences::expand_tilde(&state.pdf_save_dir);
            return runner.run(
                move |_| async move {
                    let mut dialog = rfd::AsyncFileDialog::new().set_title("Choose default PDF save folder");
                    if start.is_dir() {
                        dialog = dialog.set_directory(&start);
                    }
                    dialog.pick_folder().await.map(|f| f.path().display().to_string())
                },
                |answer| Msg::PdfDirPicked(answer.ok().flatten()),
            );
        }
        Msg::PdfDirPicked(picked) => {
            state.busy = false;
            if let Some(folder) = picked {
                state.pdf_save_dir = folder;
                state.pdf_save_dir_dirty = true;
                return update(state, Msg::SavePdfDir, runner);
            }
        }
        Msg::SavePdfDir => {
            if state.busy {
                return Task::none();
            }
            let typed = if state.pdf_save_dir.trim().is_empty() {
                crate::preferences::default_pdf_save_dir().display().to_string()
            } else {
                state.pdf_save_dir.clone()
            };
            state.busy = true;
            state.pdf_save_dir_error = None;
            return runner.run(
                move |context| async move { setup_steps::save_pdf_folder(&context, &typed).await },
                |answer| Msg::PdfDirSaved(None, answer.and_then(|r| r.map_err(|e| e.message))),
            );
        }
        Msg::PdfDirSaved(next_stage, result) => {
            state.busy = false;
            match result {
                Ok(said) => {
                    state.pdf_save_dir_dirty = false;
                    state.pdf_save_dir_error = None;
                    state.said = Some((Health::Ready, said));
                    if let Some(stage) = next_stage {
                        state.stage = stage;
                        return Task::batch([
                            runner.run(
                                move |context| async move { setup_steps::visit(&context, stage).await },
                                |r| Msg::StageRecorded(r.and_then(|s| s.map_err(|e| e.message))),
                            ),
                            Task::done(Msg::LoadSteps),
                        ]);
                    }
                    return Task::done(Msg::LoadSteps);
                }
                Err(why) => state.pdf_save_dir_error = Some(why),
            }
        }
        Msg::ShowLanguageModels
        | Msg::ShowLocalModel
        | Msg::ShowWritingWizard
        | Msg::Finish
        | Msg::Later
        | Msg::ShowSearches
        | Msg::ShowCompanies => {}
    }
    Task::none()
}

pub fn view(state: &State) -> Element<'_, Msg> {
    let title = row![
        widgets::page_title(
            "Set up JobFinder",
            widgets::note("Choose where to keep your data and models, then set up your CV, jobs and sites. You can leave and resume later."),
        ),
        drawings::drawing(&drawings::HERO),
    ]
    .spacing(GAP)
    .align_y(Center);
    let mut screen = Column::new().spacing(GAP * 1.5).push(title);
    if let Some((health, said)) = &state.said {
        screen = screen.push(widgets::message_bar(*health, said.as_str()));
    }
    let steps = match &state.steps {
        None => return screen.push(widgets::note("Reading the setup…")).into(),
        Some(Err(why)) => {
            return screen
                .push(widgets::message_bar(Health::Attention, why.as_str()))
                .into();
        }
        Some(Ok(steps)) => steps,
    };
    let models_configured = local_model::configured(&state.models);
    let done = [
        true,
        local_model::ready(&state.models),
        steps.cv.filled.is_some(),
        steps.search.id > 0 && !state.search_dirty,
        steps.search.scan_summary.is_some() || steps.search.progress.skipped_scan,
        steps.schedule.interval_hours.is_some() || steps.search.progress.manual_scan,
    ];
    let mut stages = row![].spacing(6);
    for (index, stage) in Step::ALL.into_iter().enumerate() {
        stages = stages.push(
            button(
                text(format!(
                    "{}. {}{}",
                    index + 1,
                    stage.label(),
                    if done[index] && index > 0 { " ✓" } else { "" }
                ))
                .size(style::CAPTION_SIZE),
            )
            .padding(8)
            .style(if stage == state.stage {
                style::primary_button
            } else {
                style::standard_button
            })
            .on_press_maybe(
                (!state.busy
                    && (stage <= Step::Models || models_configured)
                    && (stage <= Step::Jobs || state.stage == Step::Jobs || !state.search_dirty))
                    .then_some(Msg::Stage(stage)),
            ),
        );
    }
    let content = match state.stage {
        Step::Storage => step("Choose where JobFinder stores files", true, column![
            database_step(&steps.database),
            widgets::divider(),
            pdf_folder_step(&steps.pdf_folder, state),
            widgets::divider(),
            local_model::setup_folder(&state.models).map(Msg::Models),
        ].spacing(12).into()),
        Step::Models => step("Choose your models", done[1], column![
            widgets::message_bar(Health::Attention, crate::dashboard::PRIVACY_GUIDANCE),
            local_model::setup_view(&state.models).map(Msg::Models),
            widgets::divider(),
            laya_step(&steps.laya, state),
        ].spacing(12).into()),
        Step::Cv => step("Import and review your CV", done[2], column![
            cv_step(&steps.cv, state),
            widgets::divider(),
            widgets::note("Optional. Give JobFinder examples of your voice for applications and tailored résumés."),
            button("Learn your writing style")
                .style(style::standard_button)
                .on_press_maybe((!state.busy).then_some(Msg::ShowWritingWizard)),
        ].spacing(12).into()),
        Step::Jobs => step("Define your jobs and choose sites", done[3], search_step(&steps.search, state)),
        Step::FirstScan => step("Try your first scan", done[4], first_scan(&steps.search, state)),
        Step::Schedule => step("Choose when to check for jobs", done[5], column![
            schedule_step(&steps.schedule, state),
            button(text(if steps.search.progress.manual_scan && steps.schedule.interval_hours.is_none() { "Manual scanning selected" } else { "I'll scan manually" }).size(style::BODY_SIZE))
                .style(style::standard_button).on_press_maybe((!state.busy).then_some(Msg::Manual)),
            widgets::caption("Finish saves this setup choice. If anything is missing, you'll see what needs attention. You can revisit Setup from the sidebar at any time."),
        ].spacing(8).into()),
    };
    let finished = steps.search.progress.completed;
    let mut navigation = row![
        button(text(if finished { "Back to Overview" } else { "Continue later" }).size(style::BODY_SIZE))
            .style(style::standard_button)
            .on_press_maybe((!state.busy).then_some(Msg::Later)),
        space_fill()
    ]
    .spacing(8)
    .align_y(Center);
    if state.stage > Step::Storage {
        navigation = navigation.push(
            button(text("Back").size(style::BODY_SIZE))
                .style(style::standard_button)
                .on_press_maybe((!state.busy).then_some(Msg::Stage(Step::from_index(state.stage as usize - 1)))),
        );
    }
    if state.stage < Step::Schedule {
        navigation = navigation.push(
            button(text("Continue").size(style::BODY_SIZE))
                .padding([8.0, 16.0])
                .style(style::primary_button)
                .on_press_maybe(
                    (!state.busy
                        && (state.stage != Step::Models || models_configured)
                        && (state.stage <= Step::Jobs || !state.search_dirty))
                        .then_some(Msg::Stage(Step::from_index(state.stage as usize + 1))),
                ),
        );
    } else {
        navigation = navigation.push(
            button(text(if finished { "Done" } else { "Finish setup" }).size(style::BODY_SIZE))
                .padding([8.0, 16.0])
                .style(style::primary_button)
                .on_press_maybe((!state.busy && !state.search_dirty).then_some(Msg::Complete)),
        );
    }
    let mut screen = screen.push(stages).push(content);
    if let Some(why) = &state.finish_error {
        screen = screen.push(widgets::message_bar(Health::Attention, why.as_str()));
    }
    screen.push(navigation).into()
}

fn search_step<'a>(step: &'a setup_steps::SearchStep, state: &'a State) -> Element<'a, Msg> {
    let form = &state.search_form;
    let input = |example, value, on_input: fn(String) -> Msg| {
        text_input(example, value)
            .on_input_maybe((!state.busy).then_some(on_input))
            .padding(8)
            .style(style::text_field)
            .into()
    };
    let search = column![
        widgets::section_title("Job search"),
        widgets::field(
            "Search name",
            input("e.g. Backend roles", &form.name, Msg::SearchName),
            None
        ),
        widgets::field(
            "Job titles or keywords",
            input(
                "e.g. Rust developer, backend developer",
                &form.keywords,
                Msg::SearchKeywords
            ),
            Some("Separate multiple titles or keywords with commas."),
        ),
        widgets::field(
            setup_steps::PRIORITY_LABEL,
            input(
                setup_steps::PRIORITY_EXAMPLE,
                &state.ranking_priorities,
                Msg::RankingPriorities
            ),
            Some(setup_steps::PRIORITY_HELP),
        ),
        widgets::field(
            "Location",
            input("e.g. Aarhus or 8000", &form.location, Msg::SearchLocation),
            None
        ),
        checkbox(form.remote_ok == "1")
            .label("Include remote jobs")
            .on_toggle_maybe((!state.busy).then_some(Msg::SearchRemote))
            .style(style::check_box),
    ]
    .spacing(10);

    let mut sites = column![widgets::section_title("Job sites")].spacing(8);
    for (domain, label) in [
        ("jobnet.dk", "Jobnet — public search"),
        ("jobindex.dk", "Jobindex — public search"),
        ("linkedin.com", "LinkedIn — sign-in required"),
        ("indeed.com", "Indeed — sign-in may be required"),
    ] {
        sites = sites.push(
            checkbox(form.site_enabled(domain))
                .label(label)
                .on_toggle_maybe((!state.busy).then_some(move |on| Msg::SearchSite(domain, on)))
                .style(style::check_box),
        );
    }
    sites = sites
        .push(
            button(text("Sign in to job sites").size(style::BODY_SIZE))
                .style(style::standard_button)
                .on_press_maybe((!state.busy).then_some(Msg::SignIn)),
        )
        .push(widgets::caption("The scan pauses if LinkedIn or Indeed asks you to sign in or verify that you're human. If OpenAI is selected for job evaluation, the scan also uses its web search."));
    for status in &step.source_status {
        sites = sites.push(widgets::caption(status.as_str()));
    }

    let mut body = column![
        search,
        widgets::divider(),
        sites,
        widgets::divider(),
        companies_part(step, state),
        widgets::divider(),
        widgets::field(
            "Minimum match score for automatic writing",
            input("0–101", &form.tailor_from_score, Msg::SearchThreshold),
            Some("Matches at or above this score (0–100) qualify for automatic writing after a scan finishes. Enter 101 to write them manually."),
        ),
        widgets::field(
            "Top matches to auto-write per scan",
            input("3", &state.auto_write_top, Msg::SearchAutoWriteTop),
            Some("After matching all posts in a scan, JobFinder writes tailored résumés and applications for up to this many top qualifying matches (default 3; 0 turns automatic writing off)."),
        ),
    ]
    .spacing(14);
    if let Some(profile) = &step.profile_text {
        let toggle_label = if state.search_profile_open {
            "▾ Profile used for matching"
        } else {
            "▸ Profile used for matching"
        };
        body = body.push(widgets::divider()).push(
            button(text(toggle_label).size(style::BODY_SIZE))
                .style(style::standard_button)
                .on_press(Msg::ToggleSearchProfile),
        );
        if state.search_profile_open {
            body = body
                .push(widgets::caption("To correct your profile, go to step 3 (Your CV) and import your updated CV with the replacement option selected."))
                .push(widgets::caption(profile.as_str()));
        }
    }
    if !state.search_errors.is_empty() {
        body = body.push(widgets::errors(&state.search_errors));
    }
    body.into()
}

/// Companies to follow, which the scan checks beside the job sites: those followed, and boxes
/// to add one (a name alone is a lead, kept without checks).
fn companies_part<'a>(step: &'a setup_steps::SearchStep, state: &'a State) -> Element<'a, Msg> {
    let form = &state.company_form;
    let input = |example, value, on_input: fn(String) -> Msg| {
        text_input(example, value)
            .on_input_maybe((!state.busy).then_some(on_input))
            .on_submit_maybe((!state.busy).then_some(Msg::AddCompany))
            .padding(8)
            .style(style::text_field)
            .into()
    };
    let mut part = column![
        widgets::section_title("Companies to follow"),
        widgets::caption("Optional. Add companies you'd like to work for: the job scan checks their career page and LinkedIn page once a day, and their openings are matched like any other post. A name alone is kept as a lead, such as a new café without a website, with notes and a follow-up date on the Companies screen."),
    ]
    .spacing(8);
    for company in &step.companies {
        let line = match company.links.first() {
            Some((_, link)) => format!("{} · {} · {link}", company.name, company.chip),
            None => format!("{} · {}", company.name, company.chip),
        };
        part = part.push(widgets::caption(line));
    }
    part = part
        .push(widgets::field(
            "Company name",
            input("e.g. Webto", &form.name, Msg::CompanyName),
            None,
        ))
        .push(widgets::field(
            "Career page",
            input("e.g. https://webto.dk/karriere", &form.page_url, Msg::CompanyPage),
            None,
        ))
        .push(widgets::field(
            "LinkedIn page",
            input(
                "e.g. https://www.linkedin.com/company/webto",
                &form.linkedin_url,
                Msg::CompanyLinkedIn,
            ),
            Some("The company's page, read in the signed-in browser like LinkedIn's job search."),
        ));
    if !state.company_errors.is_empty() {
        part = part.push(widgets::errors(&state.company_errors));
    }
    part.push(
        row![
            button(text("Add company").size(style::BODY_SIZE))
                .style(style::standard_button)
                .on_press_maybe((!state.busy && !form.name.trim().is_empty()).then_some(Msg::AddCompany)),
            button(text("Open Companies").size(style::BODY_SIZE))
                .style(style::standard_button)
                .on_press_maybe((!state.busy).then_some(Msg::ShowCompanies)),
        ]
        .spacing(8),
    )
    .into()
}

fn first_scan<'a>(step: &'a setup_steps::SearchStep, state: &'a State) -> Element<'a, Msg> {
    let mut body = column![widgets::note("Try one saved search: up to three posts matched, with a five-minute limit. Models on cloud providers use your API account. Open Task manager for live stages and cancellation; Job searches shows results and failures.")].spacing(8);
    let models_ready = local_model::ready(&state.models);
    if !models_ready && step.scan_problem.is_none() {
        body = body.push(widgets::note(
            "Your selected models need to be ready before the trial scan. You can skip it and continue setup.",
        ));
    }
    if let Some(summary) = &step.scan_summary {
        body = body.push(widgets::caption(summary.clone()));
    }
    if step.progress.skipped_scan {
        body = body.push(widgets::caption(
            "First scan deliberately skipped. You can scan from Job searches later.",
        ));
    }
    if let Some(problem) = &step.scan_problem {
        body = body.push(widgets::caption(problem.clone()));
    }
    let mut actions = row![
        button(text("Try first scan").size(style::BODY_SIZE))
            .style(style::primary_button)
            .on_press_maybe(
                (!state.busy && models_ready && !state.search_dirty && step.id > 0 && step.scan_problem.is_none())
                    .then_some(Msg::FirstScan)
            ),
        button(text("Skip for now").size(style::BODY_SIZE))
            .style(style::standard_button)
            .on_press_maybe((!state.busy).then_some(Msg::SkipScan)),
        button(text("Review search results").size(style::BODY_SIZE))
            .style(style::standard_button)
            .on_press(Msg::ShowSearches),
    ]
    .spacing(8);
    if state.scanning {
        actions = actions.push(
            button(text("Stop trial").size(style::BODY_SIZE))
                .style(style::standard_button)
                .on_press(Msg::StopScan),
        );
    }
    body.push(actions).into()
}

fn space_fill<'a>() -> Element<'a, Msg> {
    iced::widget::space().width(Fill).into()
}

/// A step's card: its title with a done mark, and its body.
fn step<'a>(title: &'a str, done: bool, body: Element<'a, Msg>) -> Element<'a, Msg> {
    let heading = row![
        style::mark(if done { Health::Ready } else { Health::Neutral }),
        widgets::section_title(title),
    ]
    .spacing(10)
    .align_y(Center);
    column![
        heading,
        widgets::card(container(body).padding(CARD_PADDING).width(Fill).into())
    ]
    .spacing(10)
    .into()
}

fn database_step(database: &DatabaseStep) -> Element<'_, Msg> {
    let kept = if database.made_now {
        "A new database was made for you at"
    } else {
        "Your data is kept in"
    };
    column![
        widgets::section_title("Database"),
        text(database.system.clone()).size(style::BODY_SIZE),
        widgets::caption(database.storage.clone()),
        text(format!("{kept} {}.", database.path)).size(style::BODY_SIZE),
        widgets::caption(
            "Your matches, profile, settings and API keys are in this one file. The keys are sealed with a key file kept beside it, so a copy of the database alone doesn't give them away."
        ),
    ]
    .spacing(6)
    .into()
}

fn pdf_folder_step<'a>(folder: &'a PdfFolderStep, state: &'a State) -> Element<'a, Msg> {
    let mut body = column![
        widgets::section_title("PDF save folder"),
        widgets::caption(
            "Default folder offered when saving applications, résumés, CVs, and job ads as PDFs (defaults to ~/Documents)."
        ),
        row![
            text_input(&folder.default_path, &state.pdf_save_dir)
                .on_input_maybe((!state.busy).then_some(Msg::PdfDirEdit))
                .on_submit_maybe((!state.busy).then_some(Msg::SavePdfDir))
                .size(style::BODY_SIZE)
                .padding(8)
                .width(Fill)
                .style(style::text_field),
            button(text("Browse…").size(style::BODY_SIZE))
                .style(style::standard_button)
                .on_press_maybe((!state.busy).then_some(Msg::BrowsePdfDir)),
            button(text("Save").size(style::BODY_SIZE))
                .style(style::standard_button)
                .on_press_maybe((!state.busy).then_some(Msg::SavePdfDir)),
        ]
        .spacing(8)
        .align_y(Center),
    ]
    .spacing(6);
    if let Some(why) = &state.pdf_save_dir_error {
        body = body.push(widgets::errors_line(why.clone()));
    }
    body.into()
}

fn laya_step<'a>(laya: &'a LayaStep, state: &'a State) -> Element<'a, Msg> {
    let mut body = column![
        widgets::section_title("Laya (optional)"),
        widgets::note(
            "Laya reads a match's requirement verdicts and adds a second reading (likelihood of meeting every requirement and a 0–4 fit score). Matching and scoring work normally without it."
        ),
    ]
    .spacing(8);

    if laya.ready {
        let toggle_label = if state.laya_instructions_open {
            "▾ Hide setup instructions"
        } else {
            "▸ Show setup instructions"
        };
        body = body
            .push(
                row![
                    style::dot(Health::Ready),
                    text(format!(
                        "Ready: Laya's model is in {}. It loads for a match and unloads when idle.",
                        laya.folder
                    ))
                    .size(style::BODY_SIZE),
                ]
                .spacing(6)
                .align_y(Center),
            )
            .push(
                button(text(toggle_label).size(style::BODY_SIZE))
                    .style(style::standard_button)
                    .on_press(Msg::ToggleLayaInstructions),
            );
        if !state.laya_instructions_open {
            return body.into();
        }
    }

    body = body
        .push(text("Model folder (or start JobFinder with --laya <folder>):").size(style::BODY_SIZE))
        .push(text(laya.folder.as_str()).font(style::semibold()).size(style::BODY_SIZE))
        .push(
            row![
                button(text("Copy folder path").size(style::BODY_SIZE))
                    .style(style::standard_button)
                    .on_press(Msg::CopyLayaFolder(laya.folder.clone())),
                button(text("Copy export commands").size(style::BODY_SIZE))
                    .style(style::standard_button)
                    .on_press(Msg::CopyLayaCommands(laya.export_commands.clone())),
                button(text("Copy AI agent prompt").size(style::BODY_SIZE))
                    .style(style::standard_button)
                    .on_press(Msg::CopyLayaAgentPrompt(laya.agent_prompt.clone())),
            ]
            .spacing(8),
        );

    let mut steps = Column::new().spacing(6);
    for (index, line) in laya.steps.iter().enumerate() {
        steps = steps.push(
            row![
                text(format!("{}.", index + 1)).size(style::BODY_SIZE).width(20),
                text(*line).size(style::BODY_SIZE).width(Fill),
            ]
            .align_y(Center),
        );
    }
    let mut files = Column::new().spacing(4).push(widgets::caption("Files expected in the folder:"));
    for file in laya.files {
        files = files.push(widgets::caption(format!("• {file}")));
    }
    body.push(steps).push(files).into()
}

fn cv_step<'a>(cv: &'a CvStep, state: &'a State) -> Element<'a, Msg> {
    let mut body = Column::new().spacing(8).push(widgets::message_bar(
        Health::Attention,
        crate::dashboard::PRIVACY_GUIDANCE,
    ));
    if let Some(filled) = &cv.filled {
        body = body.push(
            text(format!(
                "Your profile: {}. The match page matches with it, and applications and résumés are written from it.",
                setup_steps::filled_line(filled)
            ))
            .size(style::BODY_SIZE),
        );
    }
    if let Some(years) = &cv.years {
        body = body.push(years_row(years, state));
    }
    if !cv.can_read {
        if cv.filled.is_none() {
            body = body.push(widgets::note("Set up an AI model first: reading the CV runs on it."));
        }
        return body.into();
    }
    let models_ready = local_model::ready(&state.models);
    let waiting = |msg: Msg| (!state.busy).then_some(msg);
    let picked = if state.cv_name.is_empty() {
        "A PDF or text file, or paste it below.".to_string()
    } else {
        format!("Read from {}.", state.cv_name)
    };
    body = body
        .push(
            text(if cv.filled.is_some() {
                "Read another CV into your profile"
            } else {
                "Read your CV into your profile"
            })
            .font(style::semibold())
            .size(style::BODY_SIZE),
        )
        .push(
            row![
                button(text("Choose a file").size(style::BODY_SIZE))
                    .style(style::standard_button)
                    .on_press_maybe(waiting(Msg::ChooseCv)),
                widgets::caption(picked),
            ]
            .spacing(10)
            .align_y(Center),
        )
        .push(
            text_editor(&state.cv_text)
                .placeholder("Paste your CV here")
                .height(CV_BOX_HEIGHT)
                .size(style::BODY_SIZE)
                .style(style::text_area)
                .on_action(Msg::CvEdit),
        )
        .push(widgets::caption(
            "Read by your AI model, which takes up to a minute. Leave out your CPR number, health, union membership and photos.",
        ));
    if let Some(why) = &state.cv_error {
        body = body.push(widgets::errors_line(why.clone()));
    }
    if cv.filled.is_some() {
        body = body.push(
            checkbox(state.replace)
                .label("Replace my profile with what this CV says")
                .size(16)
                .text_size(style::BODY_SIZE)
                .style(style::check_box)
                .on_toggle(Msg::Replace),
        );
    }
    if !models_ready {
        body = body.push(widgets::note(
            "You can add your CV text now and read it once the models are ready.",
        ));
    }
    let can_read = models_ready && !state.cv_text.text().trim().is_empty() && (cv.filled.is_none() || state.replace);
    body.push(
        button(text("Read the CV into my profile").size(style::BODY_SIZE))
            .style(style::primary_button)
            .on_press_maybe(waiting(Msg::ReadCv).filter(|_| can_read)),
    )
    .into()
}

/// The years of professional work: a box with the saved years or the suggestion counted from
/// the jobs, Save, and what the number is.
fn years_row<'a>(years: &'a setup_steps::YearsOfWork, state: &'a State) -> Element<'a, Msg> {
    let mut body = Column::new().spacing(6).push(
        row![
            text("Years of professional work").size(style::BODY_SIZE),
            text_input("", &state.years_text)
                .on_input(Msg::YearsEdit)
                .on_submit(Msg::SaveYears)
                .size(style::BODY_SIZE)
                .padding(8)
                .width(YEARS_BOX_WIDTH)
                .style(style::text_field),
            button(text("Save").size(style::BODY_SIZE))
                .style(style::standard_button)
                .on_press_maybe((!state.busy).then_some(Msg::SaveYears)),
        ]
        .spacing(10)
        .align_y(Center),
    );
    body = body.push(widgets::caption(setup_steps::years_line(years)));
    if let Some(why) = &state.years_error {
        body = body.push(widgets::errors_line(why.clone()));
    }
    body.into()
}

fn schedule_step<'a>(schedule: &'a ScheduleStep, state: &'a State) -> Element<'a, Msg> {
    let waiting = |msg: Msg| (!state.busy).then_some(msg);
    let mut body = Column::new().spacing(8);
    body = body.push(match schedule.interval_hours {
        Some(hours) => text(format!(
            "The job scan runs by itself: {}, while you're logged in to this computer.",
            setup_steps::interval_label(hours).to_lowercase()
        ))
        .size(style::BODY_SIZE),
        None => text(
            "The system's scheduler (Task Scheduler on Windows, a systemd timer on Linux) can run the job scan by itself, so new posts are waiting when you open the app.",
        )
        .size(style::BODY_SIZE)
        .style(style::secondary),
    });
    if let Some(why) = &schedule.error {
        body = body.push(widgets::errors_line(format!("Task Scheduler couldn't be read: {why}")));
    }
    let scheduled = schedule.interval_hours.is_some();
    let mut buttons = row![
        pick_list(intervals(), state.interval, Msg::Interval)
            .width(PICK_WIDTH)
            .text_size(style::BODY_SIZE)
            .style(style::pick_field)
            .menu_style(style::pick_menu),
        button(text(if scheduled { "Change" } else { "Check for new jobs" }).size(style::BODY_SIZE))
            .style(if scheduled {
                style::standard_button
            } else {
                style::primary_button
            })
            .on_press_maybe(waiting(Msg::Schedule)),
    ]
    .spacing(8)
    .align_y(Center);
    if scheduled {
        buttons = buttons.push(
            button(text("Stop checking by itself").size(style::BODY_SIZE))
                .style(style::standard_button)
                .on_press_maybe(waiting(Msg::Unschedule)),
        );
    }
    body = body.push(buttons);
    if !schedule.task_run.is_empty() {
        body = body.push(widgets::caption(format!("The task runs {}", schedule.task_run)));
    }
    body.into()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_list_starts_on_the_tasks_interval_or_the_default() {
        assert_eq!(interval_of(Some(8)).map(|interval| interval.hours), Some(8));
        assert_eq!(
            interval_of(None).map(|interval| interval.hours),
            Some(DEFAULT_INTERVAL_HOURS)
        );
        assert_eq!(interval_of(Some(3)), None);
    }
}
