//! The Task manager screen: what JobFinder runs now (task_manager::rows), how long each has run,
//! and a right-click menu on each row to pause, resume or stop it, or open its link (a row's link
//! opens on a click too). The list is read again every READ_EVERY while
//! the screen shows.

use std::collections::HashSet;

use iced::widget::{Column, button, column, container, mouse_area, pin, row, space, stack, text};
use iced::{Center, Element, Fill, Length, Point, Task};

use super::drawings;
use super::style;
use super::widgets::{self, ROW_PADDING};
use super::{GAP, Runner};
use crate::dashboard::Health;
use crate::task_manager::{self, HistoryRow, Task as Work, TaskRow, TaskStatus};

/// How often the list is read again while the screen shows (every second, so Running for ticks).
const READ_EVERY: std::time::Duration = std::time::Duration::from_secs(1);
/// How far a row is set in for each row it is under.
const INDENT: f32 = 20.0;
/// The Kind column's width.
const KIND_WIDTH: f32 = 110.0;
/// The Process column's width.
const PROCESS_WIDTH: f32 = 80.0;
/// The Started column's width.
const STARTED_WIDTH: f32 = 70.0;
/// The Running for column's width.
const RUNNING_FOR_WIDTH: f32 = 100.0;
/// The Status column's width in History.
const STATUS_WIDTH: f32 = 64.0;
/// The Duration column's width in History.
const DURATION_WIDTH: f32 = 110.0;
/// The Resources column's width in History.
const RESOURCES_WIDTH: f32 = 270.0;
/// The right-click menu's width.
const MENU_WIDTH: f32 = 160.0;
/// Seconds in a minute, which Running for is said in.
const MINUTE: u64 = 60;
/// Seconds in an hour, which Running for is said in from the first hour on.
const HOUR: u64 = 3600;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Tab {
    #[default]
    Running,
    History,
}

#[derive(Default)]
pub struct State {
    /// Active tab: Running or History.
    tab: Tab,
    /// None until read.
    rows: Option<Vec<TaskRow>>,
    /// Persisted history rows (roots plus expanded subtrees).
    history: Option<Vec<HistoryRow>>,
    /// Total number of top-level jobs in history.
    history_count: i64,
    /// Expanded history row IDs.
    expanded: HashSet<i64>,
    /// When the rows were read, in unix seconds.
    read_at: i64,
    /// The row whose menu is open, and where (in the list's own coordinates).
    menu: Option<(Work, Point)>,
    /// Where the pointer is over the list, for the menu to open at.
    pointer: Point,
    /// What the last stop, pause or resume came to.
    said: Option<(Health, String)>,
    /// The screen shows: the list is read again every READ_EVERY.
    shown: bool,
    /// A read is on its way, so two aren't.
    reading: bool,
    /// The next read is waited for, so a second visit doesn't start a second round.
    waiting: bool,
}

#[derive(Clone)]
pub enum Msg {
    Load,
    Loaded {
        rows: Vec<TaskRow>,
        history: Option<Vec<HistoryRow>>,
        history_count: i64,
    },
    /// READ_EVERY went by.
    Poll,
    /// Switch between Running and History tabs.
    SelectTab(Tab),
    /// Expand or collapse a history row's direct children.
    ToggleExpand(i64),
    /// Expand or collapse every node in a history job's subtree.
    ToggleSubtree(i64),
    SubtreeToggled(Vec<i64>),
    /// Delete all persisted task history.
    ClearHistory,
    /// The pointer moved over the list.
    Pointer(Point),
    OpenMenu(Work),
    CloseMenu,
    Stop(Work),
    /// Pause it (true) or resume it (false).
    Pause(Work, bool),
    /// Open a row's web address in the browser.
    OpenLink(String),
    Said(Result<String, String>),
}

impl State {
    /// The screen is shown: read the list, and keep reading it.
    pub fn show(&mut self) {
        self.shown = true;
        self.menu = None;
        self.said = None;
    }

    /// Another screen is shown: stop reading the list.
    pub fn hide(&mut self) {
        self.shown = false;
        self.menu = None;
    }
}

pub fn update(state: &mut State, msg: Msg, runner: &Runner) -> Task<Msg> {
    match msg {
        Msg::Load => {
            if state.reading || !state.shown {
                return Task::none();
            }
            state.reading = true;
            let load_history = state.tab == Tab::History;
            let expanded = state.expanded.clone();
            return runner.run(
                move |context| async move {
                    let rows = task_manager::rows(&context).await;
                    let history_count = task_manager::history_count(&context).await;
                    let history = if load_history {
                        Some(task_manager::history_rows(&context, &expanded).await)
                    } else {
                        None
                    };
                    (rows, history, history_count)
                },
                |read| match read {
                    Ok((rows, history, history_count)) => Msg::Loaded {
                        rows,
                        history,
                        history_count,
                    },
                    Err(_) => Msg::Loaded {
                        rows: Vec::new(),
                        history: None,
                        history_count: 0,
                    },
                },
            );
        }
        Msg::Loaded {
            rows,
            history,
            history_count,
        } => {
            state.reading = false;
            state.read_at = chrono::Utc::now().timestamp();
            // A row that finished takes its menu with it.
            if let Some((task, _)) = state.menu
                && !rows.iter().any(|row| row.task == task)
            {
                state.menu = None;
            }
            state.rows = Some(rows);
            state.history_count = history_count;
            if let Some(history) = history {
                state.history = Some(history);
            }
            if state.shown && !state.waiting {
                state.waiting = true;
                return runner.run(|_| tokio::time::sleep(READ_EVERY), |_| Msg::Poll);
            }
        }
        Msg::Poll => {
            state.waiting = false;
            return Task::done(Msg::Load);
        }
        Msg::SelectTab(tab) => {
            state.tab = tab;
            state.menu = None;
            state.reading = false;
            return Task::done(Msg::Load);
        }
        Msg::ToggleExpand(id) => {
            if !state.expanded.remove(&id) {
                state.expanded.insert(id);
            }
            state.reading = false;
            return Task::done(Msg::Load);
        }
        Msg::ToggleSubtree(root_id) => {
            return runner.run(
                move |context| async move { task_manager::history_expandable_ids(&context, root_id).await },
                |ids| Msg::SubtreeToggled(ids.unwrap_or_default()),
            );
        }
        Msg::SubtreeToggled(ids) => {
            if !ids.is_empty() {
                let all_open = ids.iter().all(|id| state.expanded.contains(id));
                if all_open {
                    for id in ids {
                        state.expanded.remove(&id);
                    }
                } else {
                    state.expanded.extend(ids);
                }
                state.reading = false;
                return Task::done(Msg::Load);
            }
        }
        Msg::ClearHistory => {
            state.expanded.clear();
            state.history = Some(Vec::new());
            state.history_count = 0;
            return runner.run(
                |context| async move { task_manager::clear_history(&context).await },
                |answer| Msg::Said(answer.and_then(|said| said.map_err(|e| e.message))),
            );
        }
        Msg::Pointer(at) => state.pointer = at,
        Msg::OpenMenu(task) => state.menu = Some((task, state.pointer)),
        Msg::CloseMenu => state.menu = None,
        Msg::Stop(task) => {
            state.menu = None;
            return runner.run(
                move |context| async move { task_manager::stop(&context, task).await },
                |answer| Msg::Said(answer.and_then(|said| said.map_err(|e| e.message))),
            );
        }
        Msg::Pause(task, paused) => {
            state.menu = None;
            return runner.run(
                move |context| async move { task_manager::pause(&context, task, paused).await },
                |answer| Msg::Said(answer.and_then(|said| said.map_err(|e| e.message))),
            );
        }
        Msg::OpenLink(url) => {
            state.menu = None;
            if let Err(why) = super::open_in_browser(&url) {
                state.said = Some((Health::Attention, why));
            }
        }
        Msg::Said(said) => {
            state.said = Some(match said {
                Ok(said) => (Health::Ready, said),
                Err(why) => {
                    crate::log_line!("task_manager: stopping failed: {why}");
                    (Health::Attention, why)
                }
            });
        }
    }
    Task::none()
}

pub fn view(state: &State) -> Element<'_, Msg> {
    let subtitle = match state.tab {
        Tab::Running => "What JobFinder runs now, and for how long. Right-click a row to pause or stop it.",
        Tab::History => "Finished jobs and every step underneath them, with duration and resource totals.",
    };
    let title = widgets::page_title("Task manager", widgets::note(subtitle));
    let running_count = state.rows.as_ref().map_or(0, Vec::len);
    let mut tabs = row![
        button(text(format!("Running ({running_count})")).size(style::BODY_SIZE))
            .padding([6.0, 12.0])
            .style(style::subtle_button(state.tab == Tab::Running))
            .on_press(Msg::SelectTab(Tab::Running)),
        button(text(format!("History ({})", state.history_count)).size(style::BODY_SIZE))
            .padding([6.0, 12.0])
            .style(style::subtle_button(state.tab == Tab::History))
            .on_press(Msg::SelectTab(Tab::History)),
    ]
    .spacing(8)
    .align_y(Center);
    if state.tab == Tab::History && state.history_count > 0 {
        tabs = tabs.push(space().width(Fill)).push(
            button(text("Clear history").size(style::CAPTION_SIZE))
                .padding([5.0, 10.0])
                .style(style::standard_button)
                .on_press(Msg::ClearHistory),
        );
    }
    let mut screen = Column::new().spacing(GAP * 1.5).push(title).push(tabs);
    if let Some((health, said)) = &state.said {
        screen = screen.push(widgets::message_bar(*health, said.as_str()));
    }
    match state.tab {
        Tab::Running => {
            let Some(rows) = &state.rows else {
                return screen.push(widgets::note("Looking at what runs…")).into();
            };
            if rows.is_empty() {
                return screen
                    .push(widgets::card(drawings::empty(&drawings::REST, "Nothing runs now.")))
                    .into();
            }
            let list = column![
                header(),
                widgets::divider(),
                widgets::rows(rows.iter().map(|row| task_row(row, state.read_at)))
            ];
            let list = widgets::card(list.into());
            // The menu goes over the list only while it is open.
            let list = match open_menu(state, rows) {
                Some((row, at)) => stack![list, menu_layer(row, at)].into(),
                None => list,
            };
            let list = mouse_area(list).on_move(Msg::Pointer);
            screen.push(list).into()
        }
        Tab::History => {
            let Some(history) = &state.history else {
                return screen.push(widgets::note("Loading task history…")).into();
            };
            if history.is_empty() {
                return screen
                    .push(widgets::card(drawings::empty(
                        &drawings::REST,
                        "No finished tasks recorded yet.",
                    )))
                    .into();
            }
            let list = column![
                history_header(),
                widgets::divider(),
                widgets::rows(history.iter().map(|row| history_row(row, &state.expanded)))
            ];
            screen.push(widgets::card(list.into())).into()
        }
    }
}

fn history_header<'a>() -> Element<'a, Msg> {
    let name = |label: &'a str, width: Length| {
        text(label)
            .size(style::CAPTION_SIZE)
            .style(style::secondary)
            .width(width)
    };
    container(
        row![
            name("Kind", Length::Fixed(KIND_WIDTH)),
            name("What", Fill),
            name("Status", Length::Fixed(STATUS_WIDTH)),
            name("Started", Length::Fixed(STARTED_WIDTH)),
            name("Duration", Length::Fixed(DURATION_WIDTH)),
            name("Resources", Length::Fixed(RESOURCES_WIDTH)),
        ]
        .spacing(GAP),
    )
    .padding(ROW_PADDING)
    .into()
}

fn history_row<'a>(entry: &'a HistoryRow, expanded: &HashSet<i64>) -> Element<'a, Msg> {
    let is_expanded = expanded.contains(&entry.id);
    let toggle: Element<'a, Msg> = if entry.has_children() {
        button(text(if is_expanded { "▾" } else { "▸" }).size(style::BODY_SIZE))
            .padding([0.0, 4.0])
            .style(style::row_button)
            .on_press(Msg::ToggleExpand(entry.id))
            .into()
    } else {
        text("·").size(style::BODY_SIZE).style(style::secondary).into()
    };

    let what_text = text(entry.what.as_str()).size(style::BODY_SIZE);
    let what_cell: Element<'a, Msg> = match entry.link() {
        Some(link) => button(what_text)
            .padding(0)
            .style(style::link_button)
            .on_press(Msg::OpenLink(link.to_string()))
            .into(),
        None if entry.has_children() => button(what_text)
            .padding(0)
            .style(style::row_button)
            .on_press(Msg::ToggleExpand(entry.id))
            .into(),
        None => what_text.into(),
    };

    let mut what_row = row![space().width(INDENT * entry.depth as f32), toggle, what_cell]
        .spacing(6)
        .align_y(Center);
    if entry.depth == 0 && entry.child_count > 1 {
        what_row = what_row.push(
            button(text("All").size(style::CAPTION_SIZE).style(style::secondary))
                .padding([1.0, 6.0])
                .style(style::row_button)
                .on_press(Msg::ToggleSubtree(entry.root_id)),
        );
    }

    let status_text = match entry.status {
        TaskStatus::Completed => text(entry.status.label()).size(style::CAPTION_SIZE),
        TaskStatus::Failed => text(entry.status.label())
            .size(style::CAPTION_SIZE)
            .style(style::accent_text),
        TaskStatus::Stopped => text(entry.status.label())
            .size(style::CAPTION_SIZE)
            .style(style::secondary),
    };

    let resources = entry.resource_summary();
    let resources_cell = text(if resources.is_empty() {
        "—".to_string()
    } else {
        resources
    })
    .size(style::CAPTION_SIZE)
    .style(style::secondary)
    .width(Length::Fixed(RESOURCES_WIDTH));

    let line = row![
        text(entry.kind.as_str())
            .size(style::BODY_SIZE)
            .width(Length::Fixed(KIND_WIDTH)),
        container(what_row).width(Fill),
        status_text.width(Length::Fixed(STATUS_WIDTH)),
        text(crate::matches::dates::clock(entry.started_at))
            .size(style::CAPTION_SIZE)
            .style(style::secondary)
            .width(Length::Fixed(STARTED_WIDTH)),
        text(entry.duration_text())
            .size(style::CAPTION_SIZE)
            .width(Length::Fixed(DURATION_WIDTH)),
        resources_cell,
    ]
    .spacing(GAP)
    .align_y(Center);
    container(line).padding(ROW_PADDING).width(Fill).into()
}

/// The row whose menu is open, and where, while that row is still listed.
fn open_menu<'a>(state: &State, rows: &'a [TaskRow]) -> Option<(&'a TaskRow, Point)> {
    let (task, at) = state.menu?;
    let row = rows.iter().find(|row| row.task == task)?;
    Some((row, at))
}

/// The columns' names.
fn header<'a>() -> Element<'a, Msg> {
    let name = |label: &'a str, width: Length| {
        text(label)
            .size(style::CAPTION_SIZE)
            .style(style::secondary)
            .width(width)
    };
    container(
        row![
            name("Kind", Length::Fixed(KIND_WIDTH)),
            name("What", Fill),
            name("Process", Length::Fixed(PROCESS_WIDTH)),
            name("Started", Length::Fixed(STARTED_WIDTH)),
            name("Running for", Length::Fixed(RUNNING_FOR_WIDTH)),
        ]
        .spacing(GAP),
    )
    .padding(ROW_PADDING)
    .into()
}

/// A row: its kind, what it works on (set in under the row it is part of), its process, when it
/// started and for how long it has run at now. Right-click opens its menu.
fn task_row(row: &TaskRow, now: i64) -> Element<'_, Msg> {
    let cell = |line: String, width: Length| text(line).size(style::BODY_SIZE).width(width);
    let what = match (row.stopping, row.paused) {
        (true, _) => format!("{} (stopping)", row.what),
        (false, true) => format!("{} (paused)", row.what),
        (false, false) => row.what.clone(),
    };
    let what_text = text(what).size(style::BODY_SIZE);
    // A row's link opens on a click; the rest of the row only closes the menu.
    let what_cell: Element<'_, Msg> = match row.link() {
        Some(link) => button(what_text)
            .padding(0)
            .style(style::link_button)
            .on_press(Msg::OpenLink(link.to_string()))
            .into(),
        None => what_text.width(Fill).into(),
    };
    let what = row![space().width(INDENT * row.depth as f32), what_cell];
    let line = row![
        cell(row.kind.to_string(), Length::Fixed(KIND_WIDTH)),
        container(what).width(Fill),
        cell(
            row.process_id.map(|id| id.to_string()).unwrap_or_default(),
            Length::Fixed(PROCESS_WIDTH)
        ),
        cell(
            row.started_at.map(crate::matches::dates::clock).unwrap_or_default(),
            Length::Fixed(STARTED_WIDTH)
        ),
        cell(
            row.running_for(now).map(running_for_text).unwrap_or_default(),
            Length::Fixed(RUNNING_FOR_WIDTH)
        ),
    ]
    .spacing(GAP)
    .align_y(Center);
    mouse_area(container(line).padding(ROW_PADDING).width(Fill))
        .on_right_press(Msg::OpenMenu(row.task))
        .on_press(Msg::CloseMenu)
        .into()
}

/// The menu open on row, at at; a click anywhere else closes it.
fn menu_layer(row: &TaskRow, at: Point) -> Element<'_, Msg> {
    let mut items = Column::new().width(MENU_WIDTH);
    if row.pausable && !row.stopping {
        items = items.push(if row.paused {
            menu_item("Resume", Some(Msg::Pause(row.task, false)))
        } else {
            menu_item("Pause", Some(Msg::Pause(row.task, true)))
        });
    }
    items = items.push(match (row.stop, row.stopping) {
        (Some(_), true) => menu_item("Stopping…", None),
        (Some(stop), false) => menu_item(stop, Some(Msg::Stop(row.task))),
        (None, _) => menu_item("Can't be stopped", None),
    });
    if let Some(link) = row.link() {
        items = items.push(menu_item("Open link", Some(Msg::OpenLink(link.to_string()))));
    }
    let menu = container(items).padding(4).style(style::card);
    mouse_area(pin(menu).x(at.x).y(at.y))
        .on_press(Msg::CloseMenu)
        .on_right_press(Msg::CloseMenu)
        .into()
}

fn menu_item(label: &str, on_press: Option<Msg>) -> Element<'_, Msg> {
    let label = text(label).size(style::BODY_SIZE);
    let label = if on_press.is_some() {
        label
    } else {
        label.style(style::secondary)
    };
    button(label)
        .padding([6.0, 12.0])
        .width(Fill)
        .style(style::row_button)
        .on_press_maybe(on_press)
        .into()
}

/// How many dots the working line's indicator steps through, one more each second.
const WORKING_DOTS: usize = 3;

/// A screen's own work as the task manager has it (task_manager::of_kind), for a small list
/// beside what it works on: rows read at read_at.
#[derive(Debug, Clone, Default)]
pub struct Working {
    pub rows: Vec<TaskRow>,
    pub read_at: i64,
}

/// The working list: a line that steps each second while it runs, and each row with what it
/// works on, set in under the row it is part of, how long it has run, and Stop on the top ones.
/// "Working…" alone until its rows are read.
pub fn working_view<'a, M: Clone + 'a>(working: &'a Working, stop: impl Fn(Work) -> M + 'a) -> Element<'a, M> {
    let step = usize::try_from(working.read_at).unwrap_or(0) % WORKING_DOTS + 1;
    let mut list = Column::new().spacing(4).push(
        text(format!("Working{}", ".".repeat(step)))
            .font(style::semibold())
            .size(style::BODY_SIZE),
    );
    for row in &working.rows {
        let mut line = row![
            space().width(INDENT * row.depth as f32),
            text(row.kind)
                .size(style::CAPTION_SIZE)
                .style(style::secondary)
                .width(Length::Fixed(KIND_WIDTH)),
            text(row.what.as_str()).size(style::CAPTION_SIZE).width(Fill),
            text(
                row.running_for(working.read_at)
                    .map(running_for_text)
                    .unwrap_or_default()
            )
            .size(style::CAPTION_SIZE)
            .style(style::secondary),
        ]
        .spacing(8)
        .align_y(Center);
        if row.depth == 0 && row.stop.is_some() {
            let label = if row.stopping { "Stopping…" } else { "Stop" };
            line = line.push(
                button(text(label).size(style::CAPTION_SIZE))
                    .padding([2.0, 8.0])
                    .style(style::standard_button)
                    .on_press_maybe((!row.stopping).then(|| stop(row.task))),
            );
        }
        list = list.push(line);
    }
    container(list)
        .padding([10.0, 14.0])
        .width(Fill)
        .style(style::card)
        .into()
}

/// "1 h 04 min", "3 min 12 s", "12 s".
fn running_for_text(running_for: std::time::Duration) -> String {
    let seconds = running_for.as_secs();
    if seconds >= HOUR {
        format!("{} h {:02} min", seconds / HOUR, seconds % HOUR / MINUTE)
    } else if seconds >= MINUTE {
        format!("{} min {:02} s", seconds / MINUTE, seconds % MINUTE)
    } else {
        format!("{seconds} s")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn running_for_is_said_in_the_largest_units_that_fit() {
        assert_eq!(running_for_text(Duration::from_secs(12)), "12 s");
        assert_eq!(running_for_text(Duration::from_secs(192)), "3 min 12 s");
        assert_eq!(running_for_text(Duration::from_secs(3840)), "1 h 04 min");
    }
}
