mod integrations;
mod omarchy;
mod setup;
mod tasks;
mod ui;

use std::io::{self, IsTerminal, Write, stdout};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitCode, Stdio};
use std::time::Duration;

use crossterm::{
    cursor::{Hide, MoveTo, Show},
    event::{self, Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers},
    execute, queue,
    style::{Attribute, Print, ResetColor, SetAttribute, SetForegroundColor},
    terminal::{self, Clear, ClearType, EnterAlternateScreen, LeaveAlternateScreen},
};
use jobfinder::job_scan::scan_status;
use jobfinder::setup::progress;

use self::ui::{Layout, Theme};

const INSTALL_QUESTION: &str = "Add JobFinder scan status to the Omarchy bar?";

pub(super) fn terminal_launch() -> bool {
    io::stdin().is_terminal() && io::stdout().is_terminal() && !super::own_console()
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
        return ExitCode::FAILURE;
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
                    return ExitCode::FAILURE;
                }
            }
            _ => {
                eprintln!("Usage: jobfinder tui [--database <file>] [--port <port>]");
                return ExitCode::FAILURE;
            }
        }
    }
    let use_saved_location = database.is_none();
    let (database, remember) = match super::launch_database(database, setup::choose_database) {
        Ok(Some(choice)) => choice,
        Ok(None) => return ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("JobFinder: {error}");
            return ExitCode::FAILURE;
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
            ExitCode::FAILURE
        }
    }
}

fn terminal_app(
    database: &Path,
    use_saved_location: bool,
    remember: bool,
    port: u16,
) -> Result<(), Box<dyn std::error::Error>> {
    super::said_move(jobfinder::from_recruiter::move_data_folder(database))?;
    let _held = jobfinder::cleanup::hold(database, jobfinder::cleanup::Hold::Running)
        .map_err(|_| format!("JobFinder's cleanup is running on {}.", database.display()))?;
    let runtime = super::runtime().ok_or("The app's runtime couldn't start.")?;
    let pool = runtime.block_on(jobfinder::db::open(database))?;
    let database = std::fs::canonicalize(database)?;
    if remember {
        super::remember_database(&database)?;
    }
    let database_name = jobfinder::db::shown_path(&database);
    let client = jobfinder::instance::live_task_client()?;
    let mut manual_scan: Option<Child> = None;
    let mut desktop_launch: Option<Child> = None;
    let mut show_tasks = false;
    let mut task_offset = 0usize;

    let mut message = String::new();
    if !runtime.block_on(progress::read(&pool))?.completed && setup::run(&runtime, &database, port)? {
        message = "Setup complete.".into();
    }
    let mut offer = omarchy::available();
    let mut screen = Screen::open()?;
    loop {
        if let Some(child) = &mut manual_scan
            && let Some(status) = child.try_wait()?
        {
            manual_scan = None;
            message = if status.success() {
                "Manual scan finished.".into()
            } else {
                format!("Manual scan exited with {status}. Open the desktop app for details.")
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
        let snapshot = runtime.block_on(scan_status::snapshot(&pool, &database))?;
        let mut desktop_connected = false;
        if show_tasks {
            let live = runtime.block_on(jobfinder::instance::live_tasks(&client, port, &database_name));
            desktop_connected = live.is_some();
            let mut rows = live.unwrap_or_default();
            tasks::include_external_scan(&mut rows, &snapshot);
            tasks::draw(&mut screen.0, &rows, desktop_connected, &mut task_offset, &message)?;
        } else {
            screen.draw(&snapshot, offer, manual_scan.is_some(), &message)?;
        }
        if !event::poll(Duration::from_secs(1))? {
            continue;
        }
        let Event::Key(KeyEvent {
            code,
            modifiers,
            kind: KeyEventKind::Press,
            ..
        }) = event::read()?
        else {
            continue;
        };
        if code == KeyCode::Char('c') && modifiers.contains(KeyModifiers::CONTROL) {
            break;
        }
        if show_tasks {
            match code {
                KeyCode::Char('q') => break,
                KeyCode::Esc | KeyCode::Char('t') => {
                    show_tasks = false;
                    message.clear();
                }
                KeyCode::Up => task_offset = task_offset.saturating_sub(1),
                KeyCode::Down => task_offset = task_offset.saturating_add(1),
                KeyCode::PageUp => task_offset = task_offset.saturating_sub(tasks::page_size()?),
                KeyCode::PageDown => task_offset = task_offset.saturating_add(tasks::page_size()?),
                KeyCode::Char('g') => {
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
                _ => {}
            }
            continue;
        }
        match code {
            KeyCode::Char('q') | KeyCode::Esc => break,
            KeyCode::Char('t') => {
                show_tasks = true;
                task_offset = 0;
                message.clear();
            }
            KeyCode::Char('s') => {
                let (next, answer) = screen.suspend(|| setup::run(&runtime, &database, port))?;
                screen = next;
                offer = omarchy::available();
                message = match answer {
                    Ok(true) => "Setup complete.".into(),
                    Ok(false) => "Setup can be resumed later.".into(),
                    Err(error) => error,
                };
            }
            KeyCode::Char('j') => {
                let (next, answer) = screen.suspend(|| runtime.block_on(setup::review_jobs(&pool)))?;
                screen = next;
                message = answer.err().unwrap_or_default();
            }
            KeyCode::Char('i') => {
                let (next, answer) = screen.suspend(|| integrations::run(&runtime, &pool, &database, port))?;
                screen = next;
                offer = omarchy::available();
                message = match answer {
                    Ok(Some(note)) => note,
                    Ok(None) => String::new(),
                    Err(error) => error,
                };
            }
            KeyCode::Char('z') => {
                runtime.block_on(scan_status::snooze(&pool))?;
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

    fn draw(
        &mut self,
        snapshot: &scan_status::Snapshot,
        offer: bool,
        starting_scan: bool,
        message: &str,
    ) -> io::Result<()> {
        let theme = Theme::load();
        let layout = Layout::measure();
        let pad = layout.pad();
        let rule = "─".repeat(layout.width);

        let (status, status_color) = match snapshot.origin.as_deref() {
            Some("manual") => ("● Manual scan running", theme.green),
            Some("scheduled") => ("● Scheduled scan running", theme.green),
            _ if starting_scan => ("● Starting manual scan…", theme.accent),
            _ => ("○ No active scan", theme.muted),
        };
        let local_time = |timestamp| {
            chrono::DateTime::from_timestamp(timestamp, 0)
                .map(|date| date.with_timezone(&chrono::Local).format("%H:%M").to_string())
        };

        queue!(
            self.0,
            MoveTo(0, 0),
            Clear(ClearType::All),
            Print("\r\n"),
            Print(&pad),
            SetForegroundColor(theme.brand_spark),
            Print("✦ "),
            SetAttribute(Attribute::Bold),
            SetForegroundColor(theme.brand_primary),
            Print("Job"),
            SetForegroundColor(theme.brand_secondary),
            Print("Finder"),
            SetAttribute(Attribute::Reset),
            SetForegroundColor(theme.muted),
            Print("  ·  Dashboard\r\n"),
            Print(&pad),
            Print(&rule),
            ResetColor,
            Print("\r\n\r\n"),
            Print(&pad),
            SetForegroundColor(status_color),
            SetAttribute(Attribute::Bold),
            Print(status),
            SetAttribute(Attribute::Reset),
            ResetColor,
            Print("\r\n")
        )?;

        if let Some(time) = snapshot.started_at.and_then(local_time) {
            queue!(
                self.0,
                Print(&pad),
                SetForegroundColor(theme.muted),
                Print("  Started at       "),
                SetForegroundColor(theme.fg),
                Print(time),
                ResetColor,
                Print("\r\n")
            )?;
        }
        if let Some(provider) = &snapshot.last_provider {
            queue!(
                self.0,
                Print(&pad),
                SetForegroundColor(theme.muted),
                Print("  Last model call  "),
                SetForegroundColor(theme.fg),
                Print(ui::fit_width(provider, layout.width.saturating_sub(20))),
                ResetColor,
                Print("\r\n")
            )?;
        }
        if let Some(time) = snapshot.snoozed_until.and_then(local_time) {
            queue!(
                self.0,
                Print(&pad),
                SetForegroundColor(theme.yellow),
                Print("  Snoozed until    "),
                Print(time),
                ResetColor,
                Print("\r\n")
            )?;
        }

        queue!(self.0, Print("\r\n"))?;

        let mut draw_action = |key: &str, label: &str, badge: Option<&str>| -> io::Result<()> {
            queue!(
                self.0,
                Print(&pad),
                SetForegroundColor(theme.accent),
                SetAttribute(Attribute::Bold),
                Print(format!("[{key}]")),
                SetAttribute(Attribute::Reset),
                Print("  "),
                SetForegroundColor(theme.fg),
                Print(label)
            )?;
            if let Some(badge) = badge {
                queue!(
                    self.0,
                    Print("  "),
                    SetForegroundColor(theme.green),
                    Print(badge)
                )?;
            }
            queue!(self.0, ResetColor, Print("\r\n"))
        };

        if snapshot.origin.is_none() && !starting_scan {
            draw_action("m", "Manual scan", None)?;
        }
        draw_action("z", "Snooze scheduled scans for one hour", None)?;
        draw_action("t", "Task Manager", None)?;
        draw_action("j", "Saved matches", None)?;
        draw_action("s", "Setup", None)?;
        draw_action(
            "i",
            "Integrations",
            offer.then_some("● Omarchy widget available"),
        )?;
        draw_action("d", "Open desktop app", None)?;
        draw_action("q", "Quit", None)?;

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
