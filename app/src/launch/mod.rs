mod companies;
mod integrations;
mod modal;
mod models;
mod notifications;
mod omarchy;
mod searches;
mod settings;
pub(super) mod setup;
mod shortlist;
pub(super) mod sunset;
mod tasks;
mod taxonomy;
mod ui;
mod vim;
mod writing;

use std::collections::HashSet;
use std::io::{self, IsTerminal, Write, stdout};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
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
use jobfinder::instance::FrontTarget;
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

/// Graphical Linux launches (including the AppImage and widget) have no TTY.
pub(super) fn open_terminal() -> Result<(), String> {
    #[cfg(target_os = "linux")]
    if (std::env::var_os("DISPLAY").is_some() || std::env::var_os("WAYLAND_DISPLAY").is_some())
        && std::env::var_os("JOBFINDER_TERMINAL_LAUNCH").is_none()
    {
        let program = app_command().map_err(|e| e.to_string())?;
        for (name, flag) in [
            ("xdg-terminal-exec", "--"),
            ("ghostty", "-e"),
            ("foot", "-e"),
            ("x-terminal-emulator", "-e"),
            ("gnome-terminal", "--"),
            ("konsole", "-e"),
            ("kitty", "-e"),
            ("alacritty", "-e"),
            ("xterm", "-e"),
        ] {
            let mut command = Command::new(name);
            command.env("JOBFINDER_TERMINAL_LAUNCH", "1");
            for (key, value) in program.get_envs() {
                if let Some(value) = value {
                    command.env(key, value);
                } else {
                    command.env_remove(key);
                }
            }
            if command
                .arg(flag)
                .arg(program.get_program())
                .args(std::env::args_os().skip(1))
                .spawn()
                .is_ok()
            {
                return Ok(());
            }
        }
    }
    Err("JobFinder needs an interactive terminal. Run jobfinder from a terminal.".into())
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
            usize::from(Layout::measure().rows).max(1),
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

pub(super) fn terminal_app(
    runtime: &tokio::runtime::Runtime,
    context: Arc<Context>,
    database: PathBuf,
    port: u16,
    initial: FrontTarget,
    mut requests: tokio::sync::mpsc::UnboundedReceiver<FrontTarget>,
) -> Result<Option<jobfinder::app_update::Staged>, Box<dyn std::error::Error>> {
    let (updates, mut available) = tokio::sync::watch::channel(None);
    if jobfinder::app_update::supported() {
        runtime.spawn(async move {
            loop {
                if let Ok(update) = jobfinder::app_update::check().await {
                    updates.send_replace(update);
                }
                tokio::time::sleep(Duration::from_secs(6 * 60 * 60)).await;
            }
        });
    }
    let mut manual_scan: Option<Child> = None;
    let mut show_tasks = matches!(initial, FrontTarget::TaskManager);
    let mut task_tab = tasks::Tab::Live;
    let mut task_selected = 0usize;
    let mut task_offset = 0usize;
    let mut history_expanded: HashSet<i64> = HashSet::new();
    let mut task_motion = MotionState::default();
    let mut shortlist_selected = 0usize;
    let mut post = None;
    let mut dash_motion = MotionState::default();
    let mut show_ai_modal = false;
    let mut ai_modal = modal::ModalState::default();
    let mut activity_tick = 0usize;

    let mut message = String::new();
    if !runtime.block_on(progress::read(context.db()))?.completed
        && setup::run(runtime, &context, &database, port, None)?
    {
        message = "Setup complete.".into();
    }
    let mut offer = omarchy::available();
    let mut dash = runtime.block_on(DashboardData::load(&context));
    let mut last_dash_refresh = Instant::now();
    let mut last_llm_version = context.llm_jobs.version();
    let mut pending_link = match initial {
        FrontTarget::Page(link) => Some(link),
        _ => None,
    };

    let mut screen = Screen::open()?;
    loop {
        if pending_link.is_none()
            && let Ok(target) = requests.try_recv()
        {
            show_tasks = matches!(target, FrontTarget::TaskManager);
            if let FrontTarget::Page(link) = target {
                pending_link = Some(link);
            }
        }
        if let Some(link) = pending_link.take() {
            let (next, note) = screen.suspend(|| open_deep_link(&link, runtime, &context, &database, port))?;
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
        if available.has_changed().unwrap_or(false)
            && let Some(update) = available.borrow_and_update().as_ref()
        {
            message = format!("JobFinder v{} available. Press [o] for Settings.", update.version);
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
        let snapshot = runtime.block_on(scan_status::snapshot(context.db(), &database))?;
        let mut preview_len = 0;
        let mut current_tasks: Vec<tasks::Entry> = Vec::new();
        let mut current_history: Vec<task_manager::HistoryRow> = Vec::new();
        let mut history_total = 0i64;
        let modal_snapshots = if show_ai_modal {
            context.llm_jobs.output_snapshots()
        } else {
            Vec::new()
        };
        let mut modal_metrics = (1usize, 1usize);
        if show_tasks {
            current_tasks = runtime.block_on(tasks::collect(&context, &snapshot));
            history_total = runtime.block_on(task_manager::history_count(&context));
            if task_tab == tasks::Tab::History {
                current_history = runtime.block_on(task_manager::history_rows(&context, &history_expanded));
            }
            let task_cmd = task_motion.showcmd();
            screen.dashboard = None;
            tasks::draw(
                &mut screen.out,
                tasks::View {
                    tab: task_tab,
                    tasks: &current_tasks,
                    history: &current_history,
                    history_total,
                    expanded: &history_expanded,
                },
                &mut task_selected,
                &mut task_offset,
                &message,
                &task_cmd,
            )?;
            if show_ai_modal {
                let layout = Layout::measure();
                let theme = Theme::load();
                modal_metrics = modal::draw_overlay(
                    &mut screen.out,
                    layout,
                    &theme,
                    &modal_snapshots,
                    &mut ai_modal,
                )?;
                screen.out.flush()?;
            }
        } else {
            let dash_cmd = dash_motion.showcmd();
            let layout = Layout::measure();
            let active_ai_jobs = context.llm_jobs.active();
            let ai_summary = active_ai_summary(&context, &active_ai_jobs);
            let extra_rows = context.billing.active().count()
                + usize::from(ai_summary.is_some())
                + usize::from(snapshot.last_provider.is_some())
                + usize::from(!message.is_empty()) * 2;
            preview_len = preview_capacity(layout, extra_rows).min(dash.shortlist.len());
            shortlist_selected = shortlist_selected.min(preview_len.saturating_sub(1));
            let spacing = Spacing::new(layout, extra_rows, preview_len, screen.wallpaper);
            if spacing.preview > 0 {
                let id = dash.shortlist[shortlist_selected].id;
                if !matches!(&post, Some((saved, refreshed, _)) if *saved == id && *refreshed == last_dash_refresh) {
                    let text = runtime.block_on(
                        sqlx::query_scalar::<_, String>("SELECT substr(job_text, 1, 8192) FROM matches WHERE id = ?")
                            .bind(id)
                            .fetch_one(context.db()),
                    ).unwrap_or_default();
                    post = Some((id, last_dash_refresh, text));
                }
            }
            let overlay = if show_ai_modal {
                Some((modal_snapshots.as_slice(), &mut ai_modal))
            } else {
                None
            };
            modal_metrics = screen.draw(
                layout,
                spacing,
                post.as_ref().map_or("", |(_, _, text)| text.as_str()),
                preview_len,
                ai_summary.as_deref(),
                activity_tick,
                &context,
                &dash,
                shortlist_selected,
                &snapshot,
                offer,
                manual_scan.is_some(),
                &message,
                &dash_cmd,
                overlay,
            )?;
        }

        let poll_timeout = if show_ai_modal || context.llm_jobs.active_count() > 0 {
            Duration::from_millis(90)
        } else {
            Duration::from_secs(1)
        };
        if !event::poll(poll_timeout)? {
            if show_ai_modal || context.llm_jobs.active_count() > 0 {
                activity_tick = activity_tick.wrapping_add(1);
                ai_modal.advance_tick();
            }
            continue;
        }
        let event = event::read()?;
        if matches!(event, Event::Resize(..)) {
            dash = runtime.block_on(DashboardData::load(&context));
            last_dash_refresh = Instant::now();
            continue;
        }
        let Event::Key(key) = event else {
            continue;
        };
        let KeyEvent {
            code,
            modifiers,
            kind,
            ..
        } = key;
        if !matches!(kind, KeyEventKind::Press | KeyEventKind::Repeat) {
            continue;
        }
        if show_ai_modal {
            if modal::handle_key(key, &mut ai_modal, &modal_snapshots, modal_metrics.0, modal_metrics.1)
                == modal::ModalAction::Close
            {
                show_ai_modal = false;
                screen.dashboard = None;
            }
            continue;
        }
        let interrupt = code == KeyCode::Char('c') && modifiers.contains(KeyModifiers::CONTROL);
        let dashboard_quit = !show_tasks
            && (code == KeyCode::Char('q') || (code == KeyCode::Esc && !dash_motion.is_pending()));
        if interrupt || dashboard_quit {
            dash_motion.clear();
            task_motion.clear();
            let (next, answer) = screen.suspend(|| {
                ui::confirm("Quit JobFinder?", false, "Quit", "Stay")
            })?;
            screen = next;
            if matches!(answer, Ok(true)) {
                break;
            }
            continue;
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
                KeyCode::Esc | KeyCode::Left | KeyCode::Char('h' | 't' | 'q') => {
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
                KeyCode::Char('v') => {
                    let snaps = context.llm_jobs.output_snapshots();
                    if snaps.is_empty() {
                        message = "No active or recent AI output to display yet.".into();
                    } else {
                        ai_modal.focus(None);
                        show_ai_modal = true;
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
        // Keep `M` free on the dashboard for `[M] Language & local models`.
        if code != KeyCode::Char('M') {
            match vim::apply_list_motion(
                code,
                modifiers,
                ListView {
                    len: preview_len,
                    offset: 0,
                    visible: preview_len.max(1),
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
            KeyCode::Char(c @ '1'..='9') => {
                let idx = (c as usize) - ('1' as usize);
                if let Some(row) = dash.shortlist[..preview_len].get(idx) {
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
                let update = available.borrow().clone();
                let (next, answer) = screen.suspend(|| runtime.block_on(settings::run(&context, update)))?;
                screen = next;
                dash = runtime.block_on(DashboardData::load(&context));
                last_dash_refresh = Instant::now();
                match answer {
                    Ok((settings::Target::Install(staged), _)) => return Ok(Some(staged)),
                    Ok((settings::Target::Back, msg)) => message = msg.unwrap_or_default(),
                    Ok((target, _)) => {
                        pending_link = Some(
                            match target {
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
                                settings::Target::Back | settings::Target::Install(_) => unreachable!(),
                            }
                            .to_string(),
                        );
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
            KeyCode::Char('v') => {
                let snaps = context.llm_jobs.output_snapshots();
                if snaps.is_empty() {
                    message = "No active or recent AI output to display yet.".into();
                } else {
                    ai_modal.focus(None);
                    show_ai_modal = true;
                    screen.dashboard = None;
                }
            }
            KeyCode::F(2) => {
                let (next, answer) = screen.suspend(|| setup::run(runtime, &context, &database, port, None))?;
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
                    screen.suspend(|| integrations::run(runtime, &context, &database, port))?;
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
            KeyCode::Char('d') => pending_link = Some("devices".into()),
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
    Ok(None)
}

/// Deep-link router for notifications & cross-screen jumps.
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
        "job_scan/posts" => {
            let run_ids: Vec<i64> = query
                .split('&')
                .find_map(|pair| pair.strip_prefix("runs="))
                .map(|raw| raw.split(',').filter_map(|id| id.trim().parse::<i64>().ok()).collect())
                .unwrap_or_default();
            if run_ids.is_empty() {
                runtime.block_on(searches::run(context))
            } else {
                runtime.block_on(searches::open_scan_posts(context, &run_ids))
            }
        }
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

const ACTION_COUNT: usize = 15;

fn action_columns(width: usize) -> usize {
    if width >= 116 { 4 } else { 2 }
}

fn preview_capacity(layout: Layout, extra_rows: usize) -> usize {
    // Header, counts, navigation hints, scan status, health and shortcut bar.
    let reserved = 11 + ACTION_COUNT.div_ceil(action_columns(layout.width)) + extra_rows;
    usize::from(layout.rows).saturating_sub(reserved).max(1)
}

/// Spend spare rows on readability only after fitting as many matches as possible.
#[derive(Debug)]
struct Spacing {
    details: bool,
    match_gap: bool,
    action_gap: bool,
    preview: usize,
    before_status: usize,
}

impl Spacing {
    fn new(layout: Layout, extra: usize, matches: usize, wallpaper: bool) -> Self {
        let mut free = preview_capacity(layout, extra).saturating_sub(matches);
        let details = matches > 0 && free >= matches;
        if details {
            free -= matches;
        }
        let match_gap = matches > 0 && free >= matches;
        if match_gap {
            free -= matches;
        }
        let actions = ACTION_COUNT.div_ceil(action_columns(layout.width));
        let action_gap = free >= actions + 1;
        if action_gap {
            free -= actions + 1;
        }
        // The optional landscape is a small footer, even on a very tall display.
        if wallpaper && layout.cols >= 80 && free >= sunset::WAVE_ROWS {
            free -= sunset::WAVE_ROWS;
        }
        let preview = if matches > 0 && free >= 6 { (free - 3).min(24) } else { 0 };
        if preview > 0 {
            free -= preview + 2;
        }
        Self {
            details,
            match_gap,
            action_gap,
            preview,
            before_status: free,
        }
    }
}

struct Screen {
    out: io::Stdout,
    dashboard: Option<(Layout, Vec<u8>)>,
    wallpaper: bool,
}

impl Screen {
    fn open() -> io::Result<Self> {
        terminal::enable_raw_mode()?;
        let mut screen = Self {
            out: stdout(),
            dashboard: None,
            wallpaper: sunset::Artwork::Wallpaper.enabled(),
        };
        execute!(screen.out, EnterAlternateScreen, Hide)?;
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
        layout: Layout,
        spacing: Spacing,
        post: &str,
        preview_len: usize,
        ai_summary: Option<&str>,
        activity_tick: usize,
        context: &Context,
        dash: &DashboardData,
        shortlist_selected: usize,
        snapshot: &scan_status::Snapshot,
        offer: bool,
        starting_scan: bool,
        message: &str,
        showcmd: &str,
        overlay: Option<(&[jobfinder::llm_jobs::JobOutputSnapshot], &mut modal::ModalState)>,
    ) -> io::Result<(usize, usize)> {
        let theme = Theme::load();
        let pad = layout.pad();
        let mut frame = Vec::new();

        let local_time = |timestamp| {
            chrono::DateTime::from_timestamp(timestamp, 0)
                .map(|date| date.with_timezone(&chrono::Local).format("%H:%M").to_string())
        };

        // Top brand bar
        queue!(
            frame,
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
                frame,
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
                frame,
                Print("   "),
                SetForegroundColor(theme.accent),
                SetAttribute(Attribute::Bold),
                Print(format!("{} {active_ai} AI", modal::spinner_frame(activity_tick))),
                SetAttribute(Attribute::Reset),
                SetForegroundColor(theme.muted),
                Print(" [v]"),
            )?;
        }
        if dash.unread_notifications > 0 {
            queue!(
                frame,
                Print("   "),
                SetForegroundColor(theme.yellow),
                SetAttribute(Attribute::Bold),
                Print(format!("● {} unread", dash.unread_notifications)),
                SetAttribute(Attribute::Reset),
            )?;
        }
        queue!(
            frame,
            ResetColor,
            Print("\r\n"),
            Print(&pad),
            SetForegroundColor(theme.muted),
        )?;
        queue!(frame, Print("─".repeat(layout.width)))?;
        queue!(frame, ResetColor, Print("\r\n"))?;

        // API billing banners if active
        for provider in context.billing.active() {
            queue!(
                frame,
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
            .filter(|(k, _, c)| *k != SHORTLIST && (*k == "all" || *c > 0))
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
            frame,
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
                frame,
                Print(&pad),
                SetForegroundColor(theme.muted),
                Print("  No matches on the shortlist yet. Press [a] to match a job or [m] to scan.\r\n"),
                ResetColor
            )?;
        } else {
            let digits = preview_len.to_string().len();
            for (idx, row) in dash.shortlist[..preview_len].iter().enumerate() {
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
                let prefix = format!("{cursor} [{num:>digits$}] ");
                let budget = layout.width.saturating_sub(prefix.chars().count() + 5);
                let mut details = vec![format!("Saved {}", row.saved_on)];
                for info in [&row.opening, &row.done, &row.notes] {
                    if !info.is_empty() {
                        details.push(info.clone());
                    }
                }
                let detail = if spacing.details || details.len() == 1 {
                    row.title.clone()
                } else {
                    format!("{} · {}", row.title, details[1..].join(" · "))
                };
                let date = if !spacing.details && layout.width >= 100 {
                    format!("  {}", details[0])
                } else {
                    String::new()
                };
                let title_budget = budget.saturating_sub(unicode_width::UnicodeWidthStr::width(date.as_str()));
                let fitted = ui::fit_width(&detail, title_budget);
                let padding = title_budget.saturating_sub(unicode_width::UnicodeWidthStr::width(fitted.as_str()));

                queue!(frame, Print(&pad))?;
                if selected {
                    queue!(frame, SetBackgroundColor(theme.selection_bg))?;
                }
                queue!(
                    frame,
                    SetForegroundColor(if selected { theme.accent } else { theme.muted }),
                    Print(prefix),
                    SetForegroundColor(score_color),
                    SetAttribute(Attribute::Bold),
                    Print(format!("{:>3}% ", row.percent)),
                    SetAttribute(Attribute::NormalIntensity),
                    SetForegroundColor(if selected { theme.bright } else { theme.fg }),
                    Print(&fitted),
                    SetForegroundColor(theme.muted),
                    Print(" ".repeat(padding)),
                    Print(&date),
                    ResetColor,
                    Print("\r\n")
                )?;
                if spacing.details {
                    queue!(
                        frame,
                        Print(&pad),
                        Print(" ".repeat(layout.width - budget)),
                        SetForegroundColor(theme.fg),
                        Print(ui::fit_width(&details.join(" · "), budget)),
                        ResetColor,
                        Print("\r\n")
                    )?;
                }
                if spacing.match_gap {
                    queue!(frame, Print("\r\n"))?;
                }
            }
            let hint = if showcmd.is_empty() {
                "  j/k select · gg/G · l/Enter or 1–9 open · / search · [b] full Shortlist"
            } else {
                "  [g] press g for top · Esc cancel"
            };
            queue!(
                frame,
                Print(&pad),
                SetForegroundColor(theme.muted),
                Print(ui::fit_width(hint, layout.width)),
                Print("\r\n"),
                ResetColor
            )?;
        }

        if spacing.preview > 0 {
            let row = &dash.shortlist[shortlist_selected];
            let title = format!("Job preview  /  {}", row.title);
            queue!(
                frame,
                Print("\r\n"),
                Print(&pad),
                SetForegroundColor(theme.accent),
                Print(ui::fit_width(&title, layout.width)),
                ResetColor,
                Print("\r\n")
            )?;
            let text = if post.trim().is_empty() { "No job description saved." } else { post.trim() };
            let lines = ui::wrap_text(&ui::clean_multiline(text), layout.width);
            for line in lines.iter().take(spacing.preview) {
                queue!(frame, Print(&pad), SetForegroundColor(theme.fg), Print(ui::fit_width(line, layout.width)),
                    ResetColor, Print("\r\n"))?;
            }
            queue!(frame, Print("\r\n".repeat(spacing.preview.saturating_sub(lines.len()))))?;
        }
        queue!(frame, Print("\r\n".repeat(spacing.before_status)))?;

        // --- Compact Scan & System Status ---
        let (status, status_color) = match snapshot.origin.as_deref() {
            Some("manual") => ("● Manual scan running", theme.green),
            Some("scheduled") => ("● Scheduled scan running", theme.green),
            _ if starting_scan => ("● Starting manual scan…", theme.accent),
            _ => ("○ No active scan", theme.muted),
        };

        queue!(
            frame,
            Print("\r\n"),
            Print(&pad),
            SetForegroundColor(status_color),
            SetAttribute(Attribute::Bold),
            Print(status),
            SetAttribute(Attribute::Reset),
        )?;
        if let Some(time) = snapshot.started_at.and_then(local_time) {
            queue!(
                frame,
                SetForegroundColor(theme.muted),
                Print(format!(" · since {time}"))
            )?;
        }
        if let Some(time) = snapshot.snoozed_until.and_then(local_time) {
            queue!(
                frame,
                SetForegroundColor(theme.yellow),
                Print(format!(" · snoozed until {time}"))
            )?;
        }
        queue!(frame, ResetColor, Print("\r\n"))?;

        if let Some(ai_summary) = ai_summary {
            let spin = modal::spinner_frame(activity_tick);
            let prefix = format!("{spin} AI generating: ");
            queue!(
                frame,
                Print(&pad),
                SetForegroundColor(theme.accent),
                SetAttribute(Attribute::Bold),
                Print(&prefix),
                SetAttribute(Attribute::Reset),
                SetForegroundColor(theme.bright),
                Print(ui::fit_width(ai_summary, layout.width.saturating_sub(17))),
                ResetColor,
                Print("\r\n")
            )?;
        }

        if let Some(provider) = &snapshot.last_provider {
            queue!(
                frame,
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
            frame,
            Print(&pad),
            SetForegroundColor(health_color),
            Print(ui::fit_width(&health_line, layout.width)),
            ResetColor,
            Print("\r\n")
        )?;

        // A DOS-style shortcut strip stays visible even when the action labels are clipped.
        let shortcuts = if layout.width >= 58 {
            " F1 Help    F2 Setup    Enter Open    d Devices    q Quit "
        } else {
            " F1 Help  F2 Setup  q Quit "
        };
        queue!(
            frame,
            Print("\r\n"),
            Print(&pad),
            SetBackgroundColor(theme.selection_bg),
            SetForegroundColor(theme.bright),
            Print(format!(
                "{:^width$}",
                ui::fit_width(shortcuts, layout.width),
                width = layout.width
            )),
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

        let actions: [(&str, String); ACTION_COUNT] = [
            ("b", format!("Shortlist ({shortlist_count})")),
            ("a", "Match a job".into()),
            ("f", "Job searches".into()),
            ("c", "Companies".into()),
            ("m", scan_label.into()),
            ("z", "Snooze scans (1h)".into()),
            ("t", "Task Manager".into()),
            ("d", "Paired devices".into()),
            ("M", "Language & local models".into()),
            ("w", "Writing & profile".into()),
            ("x", "Taxonomy".into()),
            ("n", notif_label),
            ("i", int_label),
            ("p", game_label.into()),
            ("o", "Settings".into()),
        ];

        let columns = action_columns(layout.width);
        let rows = actions.len().div_ceil(columns);
        let col_width = layout.width / columns;
        for row in 0..rows {
            if spacing.action_gap {
                queue!(frame, Print("\r\n"))?;
            }
            if row > 0 {
                queue!(frame, Print("\r\n"))?;
            }
            queue!(frame, Print(&pad))?;
            for col in 0..columns {
                let Some((key, label)) = actions.get(col * rows + row) else { break };
                let text = ui::fit_width(label, col_width.saturating_sub(5));
                let used = 4 + unicode_width::UnicodeWidthStr::width(text.as_str());
                queue!(
                    frame,
                    SetForegroundColor(theme.accent),
                    SetAttribute(Attribute::Bold),
                    Print(format!("[{key}] ")),
                    SetAttribute(Attribute::Reset),
                    SetForegroundColor(theme.fg),
                    Print(text),
                    ResetColor,
                    Print(" ".repeat(col_width.saturating_sub(used)))
                )?;
            }
        }

        if !message.is_empty() {
            queue!(
                frame,
                Print("\r\n\r\n"),
                Print(&pad),
                SetForegroundColor(theme.accent),
                Print("● "),
                SetForegroundColor(theme.bright),
                Print(ui::fit_width(message, layout.width.saturating_sub(2))),
                ResetColor
            )?;
        }
        // A one-second status poll normally leaves the dashboard unchanged.
        // Skip the pixel work and terminal redraw until content or size changes.
        if overlay.is_none()
            && self.dashboard.as_ref().is_some_and(|(size, last)| *size == layout && *last == frame)
        {
            return Ok((1, 1));
        }
        let panel_rows = frame.iter().filter(|&&byte| byte == b'\n').count()
            + usize::from(!frame.ends_with(b"\n"));
        let mut art = Vec::new();
        if self.wallpaper {
            sunset::wallpaper(&mut art, layout, panel_rows)?;
        }
        let mut modal_buf = Vec::new();
        let metrics = if let Some((snapshots, state)) = overlay {
            let m = modal::draw_overlay(&mut modal_buf, layout, &theme, snapshots, state)?;
            self.dashboard = None;
            m
        } else {
            self.dashboard = Some((layout, frame.clone()));
            (1, 1)
        };
        self.out.write_all(&frame)?;
        self.out.write_all(&art)?;
        if !modal_buf.is_empty() {
            self.out.write_all(&modal_buf)?;
        }
        self.out.flush()?;
        Ok(metrics)
    }
}

fn active_ai_summary(context: &Context, jobs: &[jobfinder::llm_jobs::ActiveJob]) -> Option<String> {
    if jobs.is_empty() {
        return None;
    }
    if jobs.len() == 1 {
        let job = &jobs[0];
        let chars = context.llm_jobs.output_chars(&job.key);
        let activity = modal::format_activity(job.started_at, None, chars);
        Some(format!("{} — {} ({activity}) · [v] live output", job.label, job.step))
    } else {
        let labels: Vec<&str> = jobs.iter().take(2).map(|j| j.label.as_str()).collect();
        let extra = jobs.len().saturating_sub(2);
        if extra > 0 {
            Some(format!(
                "{} AI tasks: {}, +{extra} more · [v] live output",
                jobs.len(),
                labels.join(" · ")
            ))
        } else {
            Some(format!(
                "{} AI tasks: {} · [v] live output",
                jobs.len(),
                labels.join(" · ")
            ))
        }
    }
}

impl Drop for Screen {
    fn drop(&mut self) {
        let _ = execute!(self.out, Show, LeaveAlternateScreen);
        let _ = terminal::disable_raw_mode();
    }
}

#[cfg(test)]
mod dashboard_tests {
    use super::*;

    #[test]
    fn tall_dashboard_uses_spare_rows_for_details_and_preview() {
        let layout = Layout::from_size(190, 80);
        let spacing = Spacing::new(layout, 1, 11, false);
        assert!(spacing.details && spacing.match_gap && spacing.action_gap);
        assert!(spacing.preview > 0);
        assert_eq!(33 + 5 + spacing.preview + 2 + spacing.before_status, 64);
        let small = Spacing::new(Layout::from_size(80, 24), 0, 5, false);
        assert!(!small.details && !small.match_gap && !small.action_gap);
        assert_eq!(small.preview, 0);
    }

    #[test]
    fn shortlist_expands_and_reserves_room_for_status() {
        assert_eq!(preview_capacity(Layout::from_size(80, 24), 0), 5);
        assert_eq!(preview_capacity(Layout::from_size(190, 80), 1), 64);
        assert_eq!(preview_capacity(Layout::from_size(120, 32), 4), 13);
    }
}
