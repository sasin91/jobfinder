mod companies;
mod integrations;
mod models;
mod notifications;
mod omarchy;
mod searches;
mod settings;
mod setup;
mod shortlist;
mod tasks;
mod taxonomy;
mod ui;
mod vim;
mod writing;

use std::collections::HashSet;
use std::io::{self, IsTerminal, Write, stdout};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitCode, Stdio};
use std::sync::Arc;
use std::time::{Duration, Instant};

use crossterm::{
    cursor::{Hide, MoveTo, Show},
    event::{self, Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers},
    execute, queue,
    style::{Attribute, Print, ResetColor, SetAttribute, SetBackgroundColor, SetForegroundColor},
    terminal::{self, Clear, ClearType, EnterAlternateScreen, LeaveAlternateScreen},
};
use jobfinder::context::Context;
use jobfinder::dashboard::{self, Health};
use jobfinder::extension;
use jobfinder::job_scan::scan_status;
use jobfinder::laya::laya_client::LayaState;
use jobfinder::matches::match_model::{LISTS, SHORTLIST};
use jobfinder::matches::saved_match_row::SavedMatchRow;
use jobfinder::notifications::notification_model;
use jobfinder::setup::progress;
use jobfinder::setup::setup_steps::Step as SetupStep;
use jobfinder::task_manager;

use self::ui::{Layout, Theme};
use self::vim::{ListView, MotionOutcome, MotionState};

const INSTALL_QUESTION: &str = "Add JobFinder scan status to the Omarchy bar?";
const SHORTLIST_PREVIEW_LIMIT: usize = 5;
const DASHBOARD_REFRESH_EVERY: Duration = Duration::from_secs(5);

pub(super) fn terminal_launch() -> bool {
    io::stdin().is_terminal() && io::stdout().is_terminal()
}

pub(super) fn refresh_widget() {
    omarchy::refresh();
}

pub(super) fn hold_widget_session() -> Option<std::fs::File> {
    omarchy::hold_session()
}

pub(super) fn offer_widget(database: &Path, port: u16) {
    if !omarchy::available() {
        return;
    }
    use rfd::{MessageButtons, MessageDialog, MessageDialogResult, MessageLevel};
    let answer = MessageDialog::new()
        .set_title("JobFinder")
        .set_description(INSTALL_QUESTION)
        .set_buttons(MessageButtons::YesNo)
        .show();
    if answer == MessageDialogResult::Yes
        && let Err(error) = omarchy::install(database, Some(port))
    {
        MessageDialog::new()
            .set_title("JobFinder widget")
            .set_level(MessageLevel::Error)
            .set_description(error)
            .show();
    }
}

pub(super) fn tui(args: &[String]) -> ExitCode {
    if !terminal_launch() {
        eprintln!("JobFinder's TUI needs an interactive terminal.");
        return super::ended_by_hand(ExitCode::FAILURE);
    }
    if super::own_console() {
        let _ = crossterm::execute!(io::stdout(), crossterm::terminal::SetTitle("JobFinder"));
    }
    let mut database = None;
    let mut port = None;
    for pair in args.chunks(2) {
        match pair {
            [flag, file] if flag == "--database" && database.is_none() => database = Some(PathBuf::from(file)),
            [flag, value] if flag == "--port" && port.is_none() => {
                port = value.parse::<u16>().ok().filter(|port| *port != 0);
                if port.is_none() {
                    eprintln!("--port needs a number between 1 and 65535.");
                    return super::ended_by_hand(ExitCode::FAILURE);
                }
            }
            _ => {
                eprintln!("Usage: jobfinder tui [--database <file>] [--port <port>]");
                return super::ended_by_hand(ExitCode::FAILURE);
            }
        }
    }
    let use_saved_location = database.is_none();
    let (database, remember) = match super::launch_database(database, setup::choose_database) {
        Ok(Some(choice)) => choice,
        Ok(None) => return ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("JobFinder: {error}");
            return super::ended_by_hand(ExitCode::FAILURE);
        }
    };
    match terminal_app(
        &database,
        use_saved_location,
        remember,
        port.unwrap_or(jobfinder::server::DEFAULT_PORT),
    ) {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("JobFinder: {error}");
            super::ended_by_hand(ExitCode::FAILURE)
        }
    }
}

struct DashboardData {
    shortlist: Vec<SavedMatchRow>,
    counts: Vec<(&'static str, &'static str, i64)>,
    unread_notifications: i64,
    setup_complete: usize,
    setup_total: usize,
    attention_count: usize,
    privacy_label: String,
    privacy_health: Health,
    laya_label: String,
    local_label: String,
}

impl DashboardData {
    async fn load(context: &Context) -> Self {
        let shortlist = jobfinder::matches::match_model::best_first(
            context.db(),
            SHORTLIST_PREVIEW_LIMIT,
            "",
            SHORTLIST,
        )
        .await
        .map(|batch| batch.rows.iter().map(SavedMatchRow::from).collect())
        .unwrap_or_default();

        let raw_counts = jobfinder::matches::match_model::list_counts(context.db())
            .await
            .unwrap_or_default();
        let counts = LISTS
            .iter()
            .map(|(key, label, _)| {
                let count = raw_counts.iter().find(|(k, _)| k == key).map_or(0, |(_, c)| *c);
                (*key, *label, count)
            })
            .collect();

        let unread_notifications = notification_model::unread(context.db()).await.unwrap_or(0);

        let (setup_complete, setup_total, attention_count, privacy_label, privacy_health) =
            match dashboard::dashboard(context).await {
                Ok(d) => {
                    let attn = d.rows.iter().filter(|r| r.health == Health::Attention).count();
                    let p_label = match d.privacy.health {
                        Health::Ready => "Local-only AI".into(),
                        Health::Attention => "External/fallback AI".into(),
                        Health::Neutral => "No AI tasks".into(),
                    };
                    (d.setup_complete, d.setup_total, attn, p_label, d.privacy.health)
                }
                Err(_) => (0, 6, 0, "Unknown".into(), Health::Neutral),
            };

        let laya_label = match context.laya.as_ref().map(|l| l.state()) {
            None => "Laya: off".into(),
            Some(LayaState::Unloaded) => "Laya: ready".into(),
            Some(LayaState::Loading) => "Laya: loading".into(),
            Some(LayaState::Loaded) => "Laya: loaded".into(),
            Some(LayaState::Failed(_)) => "Laya: failed".into(),
        };

        let local_label = match &context.llama {
            None => "Local AI: none".into(),
            Some(llama) => {
                if let Some(model) = llama.running_model() {
                    format!("Local AI: {model}")
                } else if llama.server_path().is_none() {
                    "Local AI: not set up".into()
                } else {
                    match llama.overview().chosen {
                        Ok(model) => format!("Local AI: {model}"),
                        Err(_) => "Local AI: no fit".into(),
                    }
                }
            }
        };

        Self {
            shortlist,
            counts,
            unread_notifications,
            setup_complete,
            setup_total,
            attention_count,
            privacy_label,
            privacy_health,
            laya_label,
            local_label,
        }
    }

    fn shortlist_count(&self) -> i64 {
        self.counts
            .iter()
            .find(|(k, ..)| *k == SHORTLIST)
            .map_or(0, |(_, _, c)| *c)
    }
}

struct QuietConsole;

impl QuietConsole {
    fn enter() -> Self {
        jobfinder::app_log::set_console_quiet(true);
        Self
    }
}

impl Drop for QuietConsole {
    fn drop(&mut self) {
        jobfinder::app_log::set_console_quiet(false);
    }
}

fn terminal_app(
    database: &Path,
    use_saved_location: bool,
    remember: bool,
    port: u16,
) -> Result<(), Box<dyn std::error::Error>> {
    super::said_move(jobfinder::from_recruiter::move_data_folder(database))?;
    let data_folder = database.parent().unwrap_or(Path::new("."));
    super::open_log(data_folder);
    let _quiet_console = QuietConsole::enter();
    let _widget_session = hold_widget_session();
    refresh_widget();
    let _held = jobfinder::cleanup::hold(database, jobfinder::cleanup::Hold::Running)
        .map_err(|_| format!("JobFinder's cleanup is running on {}.", database.display()))?;
    let runtime = super::runtime().ok_or("The app's runtime couldn't start.")?;

    let mut context = super::app_context(runtime.handle(), database, None, None)?;
    let ext_folder = data_folder.join(extension::FOLDER);
    context.extension_folder = extension::write(&ext_folder)
        .map_err(|e| format!("It couldn't be written to {}: {e}", ext_folder.display()));
    let database = std::fs::canonicalize(database)?;
    if remember {
        super::remember_database(&database)?;
    }
    let context = Arc::new(context);
    runtime.spawn(jobfinder::idle::unload_when_idle(Arc::clone(&context)));

    let database_name = jobfinder::db::shown_path(&database);
    let client = jobfinder::instance::live_task_client()?;
    let mut manual_scan: Option<Child> = None;
    let mut desktop_launch: Option<Child> = None;
    let mut show_tasks = false;
    let mut task_tab = tasks::Tab::Live;
    let mut task_selected = 0usize;
    let mut task_offset = 0usize;
    let mut history_expanded: HashSet<i64> = HashSet::new();
    let mut task_motion = MotionState::default();
    let mut shortlist_selected = 0usize;
    let mut dash_motion = MotionState::default();

    let mut message = String::new();
    if !runtime.block_on(progress::read(context.db()))?.completed
        && setup::run(&runtime, &context, &database, port, None)?
    {
        message = "Setup complete.".into();
    }
    let mut offer = omarchy::available();
    let mut dash = runtime.block_on(DashboardData::load(&context));
    let mut last_dash_refresh = Instant::now();
    let mut last_llm_version = context.llm_jobs.version();
    let mut pending_link: Option<String> = None;

    let mut screen = Screen::open()?;
    loop {
        if let Some(link) = pending_link.take() {
            let (next, note) = screen.suspend(|| open_deep_link(&link, &runtime, &context, &database, port))?;
            screen = next;
            offer = omarchy::available();
            dash = runtime.block_on(DashboardData::load(&context));
            last_dash_refresh = Instant::now();
            match note {
                Ok(Some(msg)) => message = msg,
                Ok(None) => {}
                Err(err) => message = err,
            }
            continue;
        }

        if let Some(child) = &mut manual_scan
            && let Some(status) = child.try_wait()?
        {
            manual_scan = None;
            dash = runtime.block_on(DashboardData::load(&context));
            last_dash_refresh = Instant::now();
            message = if status.success() {
                "Manual scan finished.".into()
            } else {
                format!("Manual scan exited with {status}. Press [f] for Job searches details.")
            };
        }
        if let Some(child) = &mut desktop_launch
            && let Some(status) = child.try_wait()?
        {
            desktop_launch = None;
            if !status.success() {
                message = format!("Desktop Task Manager exited with {status}.");
            }
        }
        let llm_version = context.llm_jobs.version();
        if llm_version != last_llm_version {
            last_llm_version = llm_version;
            dash = runtime.block_on(DashboardData::load(&context));
            last_dash_refresh = Instant::now();
            let done = context.llm_jobs.take_all_finished();
            if let Some(last) = done.last() {
                message = format!("{}: {}", last.title, last.message);
            }
        }
        if last_dash_refresh.elapsed() >= DASHBOARD_REFRESH_EVERY {
            dash = runtime.block_on(DashboardData::load(&context));
            last_dash_refresh = Instant::now();
        }
        if !dash.shortlist.is_empty() {
            shortlist_selected = shortlist_selected.min(dash.shortlist.len() - 1);
        } else {
            shortlist_selected = 0;
        }

        let snapshot = runtime.block_on(scan_status::snapshot(context.db(), &database))?;
        let mut desktop_connected = false;
        let mut current_tasks: Vec<tasks::Entry> = Vec::new();
        let mut current_history: Vec<task_manager::HistoryRow> = Vec::new();
        let mut history_total = 0i64;
        if show_tasks {
            let live = runtime.block_on(jobfinder::instance::live_tasks(&client, port, &database_name));
            let (rows, connected) = runtime.block_on(tasks::collect(&context, live, &snapshot));
            desktop_connected = connected;
            current_tasks = rows;
            history_total = runtime.block_on(task_manager::history_count(&context));
            if task_tab == tasks::Tab::History {
                current_history = runtime.block_on(task_manager::history_rows(&context, &history_expanded));
            }
            let task_cmd = task_motion.showcmd();
            tasks::draw(
                &mut screen.0,
                task_tab,
                &current_tasks,
                &current_history,
                history_total,
                &history_expanded,
                desktop_connected,
                &mut task_selected,
                &mut task_offset,
                &message,
                &task_cmd,
            )?;
        } else {
            let dash_cmd = dash_motion.showcmd();
            screen.draw(
                &context,
                &dash,
                shortlist_selected,
                &snapshot,
                offer,
                manual_scan.is_some(),
                &message,
                &dash_cmd,
            )?;
        }

        if !event::poll(Duration::from_secs(1))? {
            continue;
        }
        let Event::Key(KeyEvent {
            code,
            modifiers,
            kind,
            ..
        }) = event::read()?
        else {
            continue;
        };
        if !matches!(kind, KeyEventKind::Press | KeyEventKind::Repeat) {
            continue;
        }
        if code == KeyCode::Char('c') && modifiers.contains(KeyModifiers::CONTROL) {
            break;
        }

        if show_tasks {
            if code == KeyCode::Esc && task_motion.is_pending() {
                task_motion.clear();
                continue;
            }
            let list_len = match task_tab {
                tasks::Tab::Live => current_tasks.len(),
                tasks::Tab::History => current_history.len(),
            };
            let page = tasks::page_size()?;
            match vim::apply_list_motion(
                code,
                modifiers,
                ListView {
                    len: list_len,
                    offset: task_offset,
                    visible: page,
                    selected: task_selected,
                },
                &mut task_motion,
                true,
            ) {
                MotionOutcome::Moved(next) => {
                    task_selected = next;
                    continue;
                }
                MotionOutcome::Pending => continue,
                MotionOutcome::Unhandled => {}
            }

            match code {
                KeyCode::Char('q') => break,
                KeyCode::Tab | KeyCode::BackTab => {
                    task_tab = match task_tab {
                        tasks::Tab::Live => tasks::Tab::History,
                        tasks::Tab::History => tasks::Tab::Live,
                    };
                    task_selected = 0;
                    task_offset = 0;
                    task_motion.clear();
                    message.clear();
                }
                KeyCode::Left if task_tab == tasks::Tab::History => {
                    if let Some(row) = current_history.get(task_selected)
                        && history_expanded.remove(&row.id)
                    {
                        message.clear();
                    } else {
                        show_tasks = false;
                        task_motion.clear();
                        message.clear();
                    }
                }
                KeyCode::Esc | KeyCode::Left | KeyCode::Char('h' | 't') => {
                    show_tasks = false;
                    task_motion.clear();
                    message.clear();
                }
                KeyCode::Char('p') if task_tab == tasks::Tab::Live => {
                    if let Some(row) = current_tasks.get(task_selected)
                        && let Some(task) = row.local_task
                        && row.pausable
                        && !row.stopping
                    {
                        match runtime.block_on(task_manager::pause(&context, task, !row.paused)) {
                            Ok(said) => message = said,
                            Err(err) => message = err.message,
                        }
                    }
                }
                KeyCode::Char('x') if task_tab == tasks::Tab::Live => {
                    if let Some(row) = current_tasks.get(task_selected)
                        && let Some(task) = row.local_task
                        && !row.stopping
                    {
                        match runtime.block_on(task_manager::stop(&context, task)) {
                            Ok(said) => message = said,
                            Err(err) => message = err.message,
                        }
                    }
                }
                KeyCode::Char('o' | 'l') | KeyCode::Right | KeyCode::Enter if task_tab == tasks::Tab::Live => {
                    if let Some(url) = current_tasks.get(task_selected).and_then(|r| r.link.as_deref()) {
                        message = match ui::open_in_browser(url) {
                            Ok(()) => "Opened task link in browser.".into(),
                            Err(err) => err,
                        };
                    }
                }
                KeyCode::Enter | KeyCode::Char(' ' | 'l') | KeyCode::Right if task_tab == tasks::Tab::History => {
                    if let Some(row) = current_history.get(task_selected) {
                        if row.has_children() {
                            if !history_expanded.remove(&row.id) {
                                history_expanded.insert(row.id);
                            }
                            message.clear();
                        } else if let Some(url) = row.link() {
                            message = match ui::open_in_browser(url) {
                                Ok(()) => "Opened task link in browser.".into(),
                                Err(err) => err,
                            };
                        }
                    }
                }
                KeyCode::Char('E') if task_tab == tasks::Tab::History => {
                    if let Some(row) = current_history.get(task_selected) {
                        let ids = runtime.block_on(task_manager::history_expandable_ids(&context, row.root_id));
                        if !ids.is_empty() {
                            let all_open = ids.iter().all(|id| history_expanded.contains(id));
                            if all_open {
                                for id in ids {
                                    history_expanded.remove(&id);
                                }
                            } else {
                                history_expanded.extend(ids);
                            }
                            message.clear();
                        }
                    }
                }
                KeyCode::Char('o') if task_tab == tasks::Tab::History => {
                    if let Some(url) = current_history.get(task_selected).and_then(task_manager::HistoryRow::link) {
                        message = match ui::open_in_browser(url) {
                            Ok(()) => "Opened task link in browser.".into(),
                            Err(err) => err,
                        };
                    }
                }
                KeyCode::Char('c') if task_tab == tasks::Tab::History && history_total > 0 => {
                    match runtime.block_on(task_manager::clear_history(&context)) {
                        Ok(said) => {
                            history_expanded.clear();
                            task_selected = 0;
                            task_offset = 0;
                            message = said;
                        }
                        Err(err) => message = err.message,
                    }
                }
                KeyCode::Char('d') => {
                    if desktop_connected && runtime.block_on(jobfinder::instance::bring_to_front(port, true)) {
                        message = "Desktop Task Manager opened.".into();
                    } else if desktop_launch.is_none() {
                        message = match open_desktop("task-manager", Some(&database), port) {
                            Ok(child) => {
                                desktop_launch = Some(child);
                                "Opening desktop Task Manager…".into()
                            }
                            Err(error) => format!("Could not open desktop Task Manager: {error}"),
                        };
                    }
                }
                KeyCode::Char('?') | KeyCode::F(1) => {
                    let (next, _) =
                        screen.suspend(|| ui::pager("Vim navigation & keybindings", vim::HELP_TEXT))?;
                    screen = next;
                }
                _ => {}
            }
            continue;
        }

        if code == KeyCode::Esc && dash_motion.is_pending() {
            dash_motion.clear();
            continue;
        }
        // Keep `M` free on the dashboard for `[M] Language & local models` (shortlist preview has <= 5 rows).
        if code != KeyCode::Char('M') {
            match vim::apply_list_motion(
                code,
                modifiers,
                ListView {
                    len: dash.shortlist.len(),
                    offset: 0,
                    visible: dash.shortlist.len().max(1),
                    selected: shortlist_selected,
                },
                &mut dash_motion,
                false,
            ) {
                MotionOutcome::Moved(next) => {
                    shortlist_selected = next;
                    continue;
                }
                MotionOutcome::Pending => continue,
                MotionOutcome::Unhandled => {}
            }
        } else {
            dash_motion.clear();
        }

        match code {
            KeyCode::Char('q') | KeyCode::Esc => break,
            KeyCode::Enter | KeyCode::Right | KeyCode::Char('l') => {
                if let Some(row) = dash.shortlist.get(shortlist_selected) {
                    let id = row.id;
                    let (next, answer) =
                        screen.suspend(|| runtime.block_on(shortlist::open_match(&context, id)))?;
                    screen = next;
                    dash = runtime.block_on(DashboardData::load(&context));
                    last_dash_refresh = Instant::now();
                    match answer {
                        Ok(shortlist::Outcome::OpenLanguageModels) => {
                            pending_link = Some("account".into());
                        }
                        Ok(shortlist::Outcome::Back(msg)) => message = msg.unwrap_or_default(),
                        Err(err) => message = err,
                    }
                } else {
                    let (next, answer) =
                        screen.suspend(|| runtime.block_on(shortlist::browse(&context, SHORTLIST)))?;
                    screen = next;
                    dash = runtime.block_on(DashboardData::load(&context));
                    last_dash_refresh = Instant::now();
                    match answer {
                        Ok(shortlist::Outcome::OpenLanguageModels) => pending_link = Some("account".into()),
                        Ok(shortlist::Outcome::Back(msg)) => message = msg.unwrap_or_default(),
                        Err(err) => message = err,
                    }
                }
            }
            KeyCode::Char(c @ '1'..='5') => {
                let idx = (c as usize) - ('1' as usize);
                if let Some(row) = dash.shortlist.get(idx) {
                    shortlist_selected = idx;
                    let id = row.id;
                    let (next, answer) =
                        screen.suspend(|| runtime.block_on(shortlist::open_match(&context, id)))?;
                    screen = next;
                    dash = runtime.block_on(DashboardData::load(&context));
                    last_dash_refresh = Instant::now();
                    match answer {
                        Ok(shortlist::Outcome::OpenLanguageModels) => pending_link = Some("account".into()),
                        Ok(shortlist::Outcome::Back(msg)) => message = msg.unwrap_or_default(),
                        Err(err) => message = err,
                    }
                }
            }
            KeyCode::Char('/') => {
                let (next, answer) =
                    screen.suspend(|| runtime.block_on(shortlist::browse_search(&context, SHORTLIST)))?;
                screen = next;
                dash = runtime.block_on(DashboardData::load(&context));
                last_dash_refresh = Instant::now();
                match answer {
                    Ok(shortlist::Outcome::OpenLanguageModels) => pending_link = Some("account".into()),
                    Ok(shortlist::Outcome::Back(msg)) => message = msg.unwrap_or_default(),
                    Err(err) => message = err,
                }
            }
            KeyCode::Char('?') | KeyCode::F(1) => {
                let (next, _) =
                    screen.suspend(|| ui::pager("Vim navigation & keybindings", vim::HELP_TEXT))?;
                screen = next;
            }
            KeyCode::Char('b') => {
                let (next, answer) =
                    screen.suspend(|| runtime.block_on(shortlist::browse(&context, SHORTLIST)))?;
                screen = next;
                dash = runtime.block_on(DashboardData::load(&context));
                last_dash_refresh = Instant::now();
                match answer {
                    Ok(shortlist::Outcome::OpenLanguageModels) => pending_link = Some("account".into()),
                    Ok(shortlist::Outcome::Back(msg)) => message = msg.unwrap_or_default(),
                    Err(err) => message = err,
                }
            }
            KeyCode::Char('a') => {
                let (next, answer) = screen.suspend(|| runtime.block_on(shortlist::match_new(&context)))?;
                screen = next;
                dash = runtime.block_on(DashboardData::load(&context));
                last_dash_refresh = Instant::now();
                match answer {
                    Ok(shortlist::Outcome::OpenLanguageModels) => pending_link = Some("account".into()),
                    Ok(shortlist::Outcome::Back(msg)) => message = msg.unwrap_or_default(),
                    Err(err) => message = err,
                }
            }
            KeyCode::Char('f') => {
                let (next, answer) = screen.suspend(|| runtime.block_on(searches::run(&context)))?;
                screen = next;
                dash = runtime.block_on(DashboardData::load(&context));
                last_dash_refresh = Instant::now();
                message = answer.unwrap_or_else(Some).unwrap_or_default();
            }
            KeyCode::Char('c') => {
                let (next, answer) = screen.suspend(|| runtime.block_on(companies::run(&context)))?;
                screen = next;
                dash = runtime.block_on(DashboardData::load(&context));
                last_dash_refresh = Instant::now();
                message = answer.unwrap_or_else(Some).unwrap_or_default();
            }
            KeyCode::Char('M') => {
                let (next, answer) =
                    screen.suspend(|| runtime.block_on(models::run_language_models(&context)))?;
                screen = next;
                dash = runtime.block_on(DashboardData::load(&context));
                last_dash_refresh = Instant::now();
                message = answer.unwrap_or_else(Some).unwrap_or_default();
            }
            KeyCode::Char('w') => {
                let (next, answer) = screen.suspend(|| runtime.block_on(writing::run(&context)))?;
                screen = next;
                dash = runtime.block_on(DashboardData::load(&context));
                last_dash_refresh = Instant::now();
                message = answer.unwrap_or_else(Some).unwrap_or_default();
            }
            KeyCode::Char('x') => {
                let (next, answer) = screen.suspend(|| runtime.block_on(taxonomy::run(&context)))?;
                screen = next;
                dash = runtime.block_on(DashboardData::load(&context));
                last_dash_refresh = Instant::now();
                message = answer.unwrap_or_else(Some).unwrap_or_default();
            }
            KeyCode::Char('n') => {
                let (next, answer) = screen.suspend(|| runtime.block_on(notifications::run(&context)))?;
                screen = next;
                dash = runtime.block_on(DashboardData::load(&context));
                last_dash_refresh = Instant::now();
                match answer {
                    Ok(notifications::Outcome::OpenLink(link)) => pending_link = Some(link),
                    Ok(notifications::Outcome::Back) => message.clear(),
                    Err(err) => message = err,
                }
            }
            KeyCode::Char('o') => {
                let (next, answer) = screen.suspend(|| runtime.block_on(settings::run(&context)))?;
                screen = next;
                dash = runtime.block_on(DashboardData::load(&context));
                last_dash_refresh = Instant::now();
                match answer {
                    Ok((settings::Target::QuitForUpdate, msg)) => {
                        drop(screen);
                        if let Some(m) = msg {
                            println!("{m}");
                        }
                        break;
                    }
                    Ok((settings::Target::Back, msg)) => message = msg.unwrap_or_default(),
                    Ok((target, _)) => {
                        pending_link = Some(match target {
                            settings::Target::Email => "email",
                            settings::Target::Writing => "writing",
                            settings::Target::LanguageModels => "account",
                            settings::Target::LocalModels => "llama_setup",
                            settings::Target::Taxonomy => "taxonomy",
                            settings::Target::JobSearches => "job_scan",
                            settings::Target::Companies => "companies",
                            settings::Target::Setup => "setup",
                            settings::Target::Extension => "joblog_extension",
                            settings::Target::Devices => "devices",
                            settings::Target::DesktopIntegration => "desktop_integration",
                            settings::Target::Back | settings::Target::QuitForUpdate => "",
                        }
                        .to_string());
                    }
                    Err(err) => message = err,
                }
            }
            KeyCode::Char('p') => {
                let next = !context.game_mode.manual();
                context.game_mode.set_manual(next);
                message = if next {
                    "Manual game mode enabled (GPU freed when idle).".into()
                } else {
                    "Manual game mode ended (automatic detection active).".into()
                };
            }
            KeyCode::Char('t') => {
                show_tasks = true;
                task_selected = 0;
                task_offset = 0;
                task_motion.clear();
                message.clear();
            }
            KeyCode::Char('s') | KeyCode::F(2) => {
                let (next, answer) = screen.suspend(|| setup::run(&runtime, &context, &database, port, None))?;
                screen = next;
                offer = omarchy::available();
                dash = runtime.block_on(DashboardData::load(&context));
                last_dash_refresh = Instant::now();
                message = match answer {
                    Ok(true) => "Setup complete.".into(),
                    Ok(false) => "Setup can be resumed later.".into(),
                    Err(error) => error,
                };
            }
            KeyCode::Char('i') => {
                let (next, answer) =
                    screen.suspend(|| integrations::run(&runtime, &context, &database, port))?;
                screen = next;
                offer = omarchy::available();
                dash = runtime.block_on(DashboardData::load(&context));
                last_dash_refresh = Instant::now();
                message = match answer {
                    Ok(Some(note)) => note,
                    Ok(None) => String::new(),
                    Err(error) => error,
                };
            }
            KeyCode::Char('z') => {
                runtime.block_on(scan_status::snooze(context.db()))?;
                message = "Scheduled scans snoozed for one hour.".into();
            }
            KeyCode::Char('d') => {
                match open_desktop("--desktop", (!use_saved_location).then_some(database.as_path()), port) {
                    Ok(_) => break,
                    Err(error) => message = format!("Could not open the desktop app: {error}"),
                }
            }
            KeyCode::Char('m') if snapshot.origin.is_none() && manual_scan.is_none() => {
                match app_command()?
                    .args(["scan", "--manual", "--database"])
                    .arg(&database)
                    .stdin(Stdio::null())
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .spawn()
                {
                    Ok(child) => {
                        manual_scan = Some(child);
                        message = "Manual scan started. Press [t] for Task Manager.".into();
                    }
                    Err(error) => message = format!("Could not start the scan: {error}"),
                }
            }
            _ => {}
        }
    }
    Ok(())
}

/// Deep-link router matching `desktop/mod.rs::place_for` for notifications & cross-screen jumps.
fn open_deep_link(
    link: &str,
    runtime: &tokio::runtime::Runtime,
    context: &Arc<Context>,
    database: &Path,
    port: u16,
) -> Result<Option<String>, String> {
    let trimmed = link.trim().trim_start_matches('/');
    let (without_hash, hash) = trimmed.split_once('#').unwrap_or((trimmed, ""));
    let (page, query) = without_hash.split_once('?').unwrap_or((without_hash, ""));

    match page {
        "setup" => {
            let step = match hash {
                "storage" => Some(SetupStep::Storage),
                "ai" | "models" | "laya" => Some(SetupStep::Models),
                "cv" => Some(SetupStep::Cv),
                "jobs" => Some(SetupStep::Jobs),
                "scan" => Some(SetupStep::FirstScan),
                "schedule" => Some(SetupStep::Schedule),
                _ => None,
            };
            let done = setup::run(runtime, context, database, port, step)?;
            Ok(Some(if done { "Setup complete." } else { "Setup paused." }.into()))
        }
        "account" => runtime.block_on(models::run_language_models(context)),
        "llama_setup" => runtime.block_on(models::run_local_models(context)),
        "writing" => runtime.block_on(writing::run(context)),
        "taxonomy" => runtime.block_on(taxonomy::run(context)),
        "email" => integrations::open_category("mail", runtime, context, database, port),
        "joblog_extension" => integrations::open_category("extension", runtime, context, database, port),
        "devices" => integrations::open_category("devices", runtime, context, database, port),
        "desktop_integration" => integrations::open_category("desktop", runtime, context, database, port),
        "job_scan" => runtime.block_on(searches::run(context)),
        "job_scan/create" => runtime
            .block_on(searches::edit_search(context, 0))
            .map(|res| res.map(|(_, msg)| msg)),
        "companies" => runtime.block_on(companies::run(context)),
        _ if page.starts_with("companies/") => {
            let id = page.strip_prefix("companies/").and_then(|s| s.parse::<i64>().ok()).unwrap_or(0);
            runtime.block_on(companies::edit_company(context, id))
        }
        "match/shortlist" => runtime
            .block_on(shortlist::browse(context, SHORTLIST))
            .map(|o| match o {
                shortlist::Outcome::Back(msg) => msg,
                shortlist::Outcome::OpenLanguageModels => None,
            }),
        "" | "match" => {
            let list = query
                .split('&')
                .find_map(|pair| {
                    let (k, v) = pair.split_once('=')?;
                    (k == "list")
                        .then(|| LISTS.iter().find(|(n, ..)| *n == v).map(|(n, ..)| *n))
                        .flatten()
                })
                .unwrap_or(SHORTLIST);
            runtime.block_on(shortlist::browse(context, list)).map(|o| match o {
                shortlist::Outcome::Back(msg) => msg,
                shortlist::Outcome::OpenLanguageModels => None,
            })
        }
        _ if page.starts_with("match/") => {
            if let Some(id) = page.strip_prefix("match/").and_then(|s| s.parse::<i64>().ok()) {
                runtime.block_on(shortlist::open_match(context, id)).map(|o| match o {
                    shortlist::Outcome::Back(msg) => msg,
                    shortlist::Outcome::OpenLanguageModels => None,
                })
            } else {
                Ok(None)
            }
        }
        _ => Ok(Some(format!("Unknown link: {link}"))),
    }
}

fn open_desktop(action: &str, database: Option<&Path>, port: u16) -> io::Result<Child> {
    let mut command = app_command()?;
    command.arg(action).arg("--port").arg(port.to_string());
    if let Some(database) = database {
        command.arg("--database").arg(database);
    }
    command
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
}

fn app_command() -> io::Result<Command> {
    let mut command = Command::new(jobfinder::scan_schedule::running_program()?);
    if cfg!(target_os = "linux") && std::env::var_os("APPIMAGE").is_some() {
        command
            .env_remove("APPIMAGE")
            .env_remove("APPDIR")
            .env_remove("ARGV0")
            .env_remove("OWD");
        if jobfinder::scan_schedule::extracted_appimage() {
            command.env("APPIMAGE_EXTRACT_AND_RUN", "1");
        }
    }
    Ok(command)
}

struct Screen(io::Stdout);

impl Screen {
    fn open() -> io::Result<Self> {
        terminal::enable_raw_mode()?;
        let mut screen = Self(stdout());
        execute!(screen.0, EnterAlternateScreen, Hide)?;
        Ok(screen)
    }

    fn suspend<T>(self, action: impl FnOnce() -> T) -> io::Result<(Self, T)> {
        drop(self);
        let answer = action();
        Ok((Self::open()?, answer))
    }

    #[allow(clippy::too_many_arguments)]
    fn draw(
        &mut self,
        context: &Context,
        dash: &DashboardData,
        shortlist_selected: usize,
        snapshot: &scan_status::Snapshot,
        offer: bool,
        starting_scan: bool,
        message: &str,
        showcmd: &str,
    ) -> io::Result<()> {
        let theme = Theme::load();
        let layout = Layout::measure();
        let pad = layout.pad();
        let rule = "─".repeat(layout.width);

        let local_time = |timestamp| {
            chrono::DateTime::from_timestamp(timestamp, 0)
                .map(|date| date.with_timezone(&chrono::Local).format("%H:%M").to_string())
        };

        // Top brand bar
        queue!(
            self.0,
            MoveTo(0, 0),
            Clear(ClearType::All),
            Print("\r\n"),
            Print(&pad),
            SetForegroundColor(theme.brand_spark),
            Print("◒ "),
            SetAttribute(Attribute::Bold),
            SetForegroundColor(theme.brand_primary),
            Print("Job"),
            SetForegroundColor(theme.brand_secondary),
            Print("Finder"),
            SetAttribute(Attribute::Reset),
            SetForegroundColor(theme.muted),
            Print("  /  Shortlist & Dashboard"),
        )?;
        if context.game_mode.running() {
            queue!(
                self.0,
                Print("   "),
                SetForegroundColor(theme.green),
                SetAttribute(Attribute::Bold),
                Print("● Game mode"),
                SetAttribute(Attribute::Reset),
            )?;
        }
        let active_ai = context.llm_jobs.active_count();
        if active_ai > 0 {
            queue!(
                self.0,
                Print("   "),
                SetForegroundColor(theme.accent),
                SetAttribute(Attribute::Bold),
                Print(format!("⟳ {active_ai} AI")),
                SetAttribute(Attribute::Reset),
            )?;
        }
        if dash.unread_notifications > 0 {
            queue!(
                self.0,
                Print("   "),
                SetForegroundColor(theme.yellow),
                SetAttribute(Attribute::Bold),
                Print(format!("● {} unread", dash.unread_notifications)),
                SetAttribute(Attribute::Reset),
            )?;
        }
        queue!(
            self.0,
            ResetColor,
            Print("\r\n"),
            Print(&pad),
            SetForegroundColor(theme.muted),
            Print(&rule),
            ResetColor,
            Print("\r\n")
        )?;

        // API billing banners if active
        for provider in context.billing.active() {
            queue!(
                self.0,
                Print(&pad),
                SetForegroundColor(theme.yellow),
                SetAttribute(Attribute::Bold),
                Print(format!("▲ {} API billing needs attention", provider.name())),
                SetAttribute(Attribute::Reset),
                ResetColor,
                Print("\r\n")
            )?;
        }

        // --- Shortlist section (the most valuable info, front and center!) ---
        let shortlist_count = dash.shortlist_count();
        let counts_line: String = dash
            .counts
            .iter()
            .filter(|(k, _, c)| *k == SHORTLIST || *k == "all" || *c > 0)
            .map(|(k, label, c)| {
                let short_label = match *k {
                    "not_joblogged" => "Unlogged",
                    "joblogged" => "Jobnet",
                    "closed" => "Closed",
                    _ => *label,
                };
                format!("{short_label}: {c}")
            })
            .collect::<Vec<_>>()
            .join(" · ");

        queue!(
            self.0,
            Print("\r\n"),
            Print(&pad),
            SetForegroundColor(theme.bright),
            SetAttribute(Attribute::Bold),
            Print(format!("Shortlist ({shortlist_count})")),
            SetAttribute(Attribute::Reset),
            SetForegroundColor(theme.muted),
            Print("  "),
            Print(ui::fit_width(&counts_line, layout.width.saturating_sub(18))),
            ResetColor,
            Print("\r\n")
        )?;

        if dash.shortlist.is_empty() {
            queue!(
                self.0,
                Print(&pad),
                SetForegroundColor(theme.muted),
                Print("  No matches on the shortlist yet. Press [a] to match a job or [m] to scan.\r\n"),
                ResetColor
            )?;
        } else {
            for (idx, row) in dash.shortlist.iter().enumerate() {
                let selected = idx == shortlist_selected;
                let score_color = if row.tag == "top" || row.percent >= 75 {
                    theme.green
                } else if row.tag == "good" || row.percent >= 55 {
                    theme.accent
                } else {
                    theme.muted
                };
                let cursor = if selected { "▸" } else { " " };
                let num = idx + 1;
                let title_budget = layout.width.saturating_sub(14);
                let mut detail = row.title.clone();
                if !row.opening.is_empty() {
                    detail.push_str(&format!(" · {}", row.opening));
                }
                let fitted = ui::fit_width(&detail, title_budget);

                queue!(self.0, Print(&pad))?;
                if selected {
                    queue!(self.0, SetBackgroundColor(theme.selection_bg))?;
                }
                queue!(
                    self.0,
                    SetForegroundColor(if selected { theme.accent } else { theme.muted }),
                    Print(format!("{cursor} [{num}] ")),
                    SetForegroundColor(score_color),
                    SetAttribute(Attribute::Bold),
                    Print(format!("{:>3}% ", row.percent)),
                    SetAttribute(Attribute::Reset),
                    SetForegroundColor(if selected { theme.bright } else { theme.fg }),
                    Print(&fitted),
                    ResetColor,
                    Print("\r\n")
                )?;
            }
            let hint = if showcmd.is_empty() {
                "  j/k select · gg/G · l/Enter or 1–5 open · / search · [b] full Shortlist"
            } else {
                "  [g] press g for top · Esc cancel"
            };
            queue!(
                self.0,
                Print(&pad),
                SetForegroundColor(theme.muted),
                Print(ui::fit_width(hint, layout.width)),
                Print("\r\n"),
                ResetColor
            )?;
        }

        // --- Compact Scan & System Status ---
        let (status, status_color) = match snapshot.origin.as_deref() {
            Some("manual") => ("● Manual scan running", theme.green),
            Some("scheduled") => ("● Scheduled scan running", theme.green),
            _ if starting_scan => ("● Starting manual scan…", theme.accent),
            _ => ("○ No active scan", theme.muted),
        };

        queue!(
            self.0,
            Print("\r\n"),
            Print(&pad),
            SetForegroundColor(status_color),
            SetAttribute(Attribute::Bold),
            Print(status),
            SetAttribute(Attribute::Reset),
        )?;
        if let Some(time) = snapshot.started_at.and_then(local_time) {
            queue!(
                self.0,
                SetForegroundColor(theme.muted),
                Print(format!(" · since {time}"))
            )?;
        }
        if let Some(time) = snapshot.snoozed_until.and_then(local_time) {
            queue!(
                self.0,
                SetForegroundColor(theme.yellow),
                Print(format!(" · snoozed until {time}"))
            )?;
        }
        queue!(self.0, ResetColor, Print("\r\n"))?;

        if let Some(ai_summary) = context.llm_jobs.summary_line() {
            queue!(
                self.0,
                Print(&pad),
                SetForegroundColor(theme.accent),
                SetAttribute(Attribute::Bold),
                Print("⟳ AI generating: "),
                SetAttribute(Attribute::Reset),
                SetForegroundColor(theme.bright),
                Print(ui::fit_width(&ai_summary, layout.width.saturating_sub(17))),
                ResetColor,
                Print("\r\n")
            )?;
        }

        if let Some(provider) = &snapshot.last_provider {
            queue!(
                self.0,
                Print(&pad),
                SetForegroundColor(theme.muted),
                Print("  Last model: "),
                SetForegroundColor(theme.fg),
                Print(ui::fit_width(provider, layout.width.saturating_sub(14))),
                ResetColor,
                Print("\r\n")
            )?;
        }

        let health_line = format!(
            "  Setup {}/{} · {} · {} · {}",
            dash.setup_complete, dash.setup_total, dash.privacy_label, dash.local_label, dash.laya_label
        );
        let health_color = if dash.attention_count > 0 || dash.privacy_health == Health::Attention {
            theme.yellow
        } else {
            theme.muted
        };
        queue!(
            self.0,
            Print(&pad),
            SetForegroundColor(health_color),
            Print(ui::fit_width(&health_line, layout.width)),
            ResetColor,
            Print("\r\n")
        )?;

        // A DOS-style shortcut strip stays visible even when the action labels are clipped.
        let shortcuts = if layout.width >= 58 {
            " F1 Help    F2 Setup    Enter Open    d Desktop    q Quit "
        } else {
            " F1 Help  F2 Setup  q Quit "
        };
        queue!(
            self.0,
            Print("\r\n"),
            Print(&pad),
            SetBackgroundColor(theme.selection_bg),
            SetForegroundColor(theme.bright),
            Print(format!("{:^width$}", ui::fit_width(shortcuts, layout.width), width = layout.width)),
            ResetColor,
            Print("\r\n")
        )?;

        let notif_label = if dash.unread_notifications > 0 {
            format!("Notifications ({})", dash.unread_notifications)
        } else {
            "Notifications".into()
        };
        let int_label = if offer {
            "Integrations ●".into()
        } else {
            "Integrations".into()
        };
        let scan_label = if snapshot.origin.is_none() && !starting_scan {
            "Manual scan"
        } else {
            "Scan running ([t] Tasks)"
        };
        let game_label = if context.game_mode.manual() {
            "Game mode (ON)"
        } else {
            "Game mode"
        };

        let left: Vec<(&str, String)> = vec![
            ("b", format!("Shortlist ({shortlist_count})")),
            ("a", "Match a job".into()),
            ("f", "Job searches".into()),
            ("c", "Companies".into()),
            ("m", scan_label.into()),
            ("z", "Snooze scans (1h)".into()),
            ("t", "Task Manager".into()),
            ("d", "Open desktop app".into()),
        ];
        let right: Vec<(&str, String)> = vec![
            ("M", "Language & local models".into()),
            ("w", "Writing & profile".into()),
            ("x", "Taxonomy".into()),
            ("n", notif_label),
            ("i", int_label),
            ("p", game_label.into()),
            ("s", "Setup wizard".into()),
            ("o", "Settings".into()),
        ];

        let col_width = (layout.width / 2).max(20);
        for (l, r) in left.iter().zip(right.iter()) {
            let l_text = ui::fit_width(&l.1, col_width.saturating_sub(6));
            let l_pad = " ".repeat(col_width.saturating_sub(5 + unicode_width::UnicodeWidthStr::width(l_text.as_str())));
            let r_text = ui::fit_width(&r.1, layout.width.saturating_sub(col_width + 5));
            queue!(
                self.0,
                Print(&pad),
                SetForegroundColor(theme.accent),
                SetAttribute(Attribute::Bold),
                Print(format!("[{}] ", l.0)),
                SetAttribute(Attribute::Reset),
                SetForegroundColor(theme.fg),
                Print(&l_text),
                Print(&l_pad),
                SetForegroundColor(theme.accent),
                SetAttribute(Attribute::Bold),
                Print(format!("[{}] ", r.0)),
                SetAttribute(Attribute::Reset),
                SetForegroundColor(theme.fg),
                Print(&r_text),
                ResetColor,
                Print("\r\n")
            )?;
        }

        if !message.is_empty() {
            queue!(
                self.0,
                Print("\r\n"),
                Print(&pad),
                SetForegroundColor(theme.accent),
                Print("● "),
                SetForegroundColor(theme.bright),
                Print(ui::fit_width(message, layout.width.saturating_sub(2))),
                ResetColor
            )?;
        }
        self.0.flush()
    }
}

impl Drop for Screen {
    fn drop(&mut self) {
        let _ = execute!(self.0, Show, LeaveAlternateScreen);
        let _ = terminal::disable_raw_mode();
    }
}
