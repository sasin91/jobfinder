//! Live Task Manager screen for the terminal dashboard: lists local in-process tasks,
//! loaded models (`llama-server`, Laya), external/scheduled scans, and (when running) tasks from
//! the desktop instance — with interactive Pause/Resume, Stop/Unload, and Open link.

use std::collections::HashSet;
use std::io::{self, Write};

use chrono::Local;
use crossterm::{
    cursor::MoveTo,
    queue,
    style::{Attribute, Print, ResetColor, SetAttribute, SetBackgroundColor, SetForegroundColor},
    terminal::{self, Clear, ClearType},
};
use jobfinder::context::Context;
use jobfinder::instance::LiveTask;
use jobfinder::job_scan::scan_status::Snapshot;
use jobfinder::matches::dates;
use jobfinder::task_manager::{self, HistoryRow, Task, TaskRow, TaskStatus, running_work::WorkKind};
use unicode_width::UnicodeWidthChar;

use super::ui::Theme;

/// Which tab of the TUI Task Manager is active.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(super) enum Tab {
    #[default]
    Live,
    History,
}

/// A unified row rendered in the TUI Task Manager.
#[derive(Debug, Clone)]
pub(super) struct Entry {
    pub local_task: Option<Task>,
    pub depth: usize,
    pub kind: String,
    pub what: String,
    pub process_id: Option<u32>,
    pub started_at: Option<i64>,
    pub stop_label: Option<&'static str>,
    pub stopping: bool,
    pub pausable: bool,
    pub paused: bool,
    pub link: Option<String>,
}

impl From<TaskRow> for Entry {
    fn from(row: TaskRow) -> Self {
        let link = row.link().map(ToOwned::to_owned);
        Self {
            local_task: Some(row.task),
            depth: row.depth,
            kind: row.kind.to_owned(),
            what: row.what,
            process_id: row.process_id,
            started_at: row.started_at,
            stop_label: row.stop,
            stopping: row.stopping,
            pausable: row.pausable,
            paused: row.paused,
            link,
        }
    }
}

impl From<LiveTask> for Entry {
    fn from(task: LiveTask) -> Self {
        let link = task
            .what
            .split_whitespace()
            .find(|word| word.starts_with("https://") || word.starts_with("http://"))
            .map(|word| word.trim_end_matches([',', '.', ')', ';']).to_owned());
        Self {
            local_task: None,
            depth: task.depth,
            kind: task.kind,
            what: task.what,
            process_id: task.process_id,
            started_at: task.started_at,
            stop_label: None,
            stopping: task.stopping,
            pausable: false,
            paused: task.paused,
            link,
        }
    }
}

/// Collect controllable local tasks plus any extra tasks reported by a running desktop instance.
pub(super) async fn collect(
    context: &Context,
    desktop_tasks: Option<Vec<LiveTask>>,
    snapshot: &Snapshot,
) -> (Vec<Entry>, bool) {
    let connected = desktop_tasks.is_some();
    let local = task_manager::rows(context).await;
    let mut entries: Vec<Entry> = local.into_iter().map(Entry::from).collect();

    if let Some(remote) = desktop_tasks {
        let has_local_scan = entries
            .iter()
            .any(|e| e.kind == WorkKind::Scan.label() && e.depth == 0);
        for task in remote {
            if task.kind == WorkKind::Scan.label() && task.depth == 0 && has_local_scan {
                continue;
            }
            if let Some(pid) = task.process_id
                && entries.iter().any(|e| e.process_id == Some(pid))
            {
                continue;
            }
            entries.push(Entry::from(task));
        }
    }

    include_external_scan(&mut entries, snapshot);
    (entries, connected)
}

pub(super) fn include_external_scan(tasks: &mut Vec<Entry>, snapshot: &Snapshot) {
    let Some(origin) = snapshot.origin.as_deref() else {
        return;
    };
    let kind = WorkKind::Scan.label();
    if let Some(existing) = tasks.iter_mut().find(|task| task.kind == kind && task.depth == 0) {
        if let Some(activity) = &snapshot.activity {
            let phase = if activity.waiting_for_game {
                "waiting for gaming to end".to_owned()
            } else {
                activity.phase.replace('_', " ")
            };
            if !existing.what.contains(&phase) {
                existing.what.push_str(&format!(" · {phase}"));
            }
            if let Some(model) = &activity.model
                && !existing.what.contains(&model.name)
            {
                existing.what.push_str(&format!(" · {}", model.name));
            }
        }
        existing.paused = snapshot.paused;
        existing.stopping = snapshot.stopping;
        return;
    }
    let mut what = if origin == "scheduled" {
        "Scheduled scan"
    } else {
        "Manual scan"
    }
    .to_owned();
    if let Some(activity) = &snapshot.activity {
        let phase = if activity.waiting_for_game {
            "waiting for gaming to end".to_owned()
        } else {
            activity.phase.replace('_', " ")
        };
        what.push_str(&format!(" · {phase}"));
        if let Some(model) = &activity.model {
            what.push_str(&format!(" · {}", model.name));
        }
    }
    tasks.insert(
        0,
        Entry {
            local_task: Some(Task::ScanElsewhere),
            depth: 0,
            kind: kind.to_owned(),
            what,
            process_id: None,
            started_at: snapshot.started_at,
            stop_label: Some("Stop"),
            stopping: snapshot.stopping,
            pausable: true,
            paused: snapshot.paused,
            link: None,
        },
    );
}

pub(super) fn page_size() -> io::Result<usize> {
    Ok(usize::from(terminal::size()?.1.saturating_sub(6)).max(1))
}

pub(super) fn draw(
    out: &mut impl Write,
    tab: Tab,
    tasks: &[Entry],
    history: &[HistoryRow],
    history_total: i64,
    expanded: &HashSet<i64>,
    connected: bool,
    selected: &mut usize,
    offset: &mut usize,
    message: &str,
    showcmd: &str,
) -> io::Result<()> {
    let theme = Theme::load();
    let (width, height) = terminal::size()?;
    let count = usize::from(height.saturating_sub(6)).max(1);
    let len = match tab {
        Tab::Live => tasks.len(),
        Tab::History => history.len(),
    };
    if len == 0 {
        *selected = 0;
        *offset = 0;
    } else {
        *selected = (*selected).min(len - 1);
        if *selected < *offset {
            *offset = *selected;
        } else if *selected >= *offset + count {
            *offset = *selected + 1 - count;
        }
        *offset = (*offset).min(len.saturating_sub(count));
    }

    let tabs_label = match tab {
        Tab::Live => format!(" · Task Manager  [Live ({})]  History ({history_total})", tasks.len()),
        Tab::History => format!(" · Task Manager  Live ({})  [History ({history_total})]", tasks.len()),
    };
    queue!(
        out,
        MoveTo(0, 0),
        Clear(ClearType::All),
        SetForegroundColor(theme.brand_spark),
        Print(fit("✦ ", width)),
        SetAttribute(Attribute::Bold),
        SetForegroundColor(theme.brand_primary),
        Print(fit("Job", width.saturating_sub(2))),
        SetForegroundColor(theme.brand_secondary),
        Print(fit("Finder", width.saturating_sub(5))),
        SetAttribute(Attribute::Reset),
        SetForegroundColor(theme.muted),
        Print(fit(&tabs_label, width.saturating_sub(11))),
        ResetColor
    )?;

    let (summary, summary_color) = match tab {
        Tab::Live => {
            if tasks.is_empty() {
                if history_total > 0 {
                    (
                        format!("○ No running tasks. Press [Tab] for History ({history_total})."),
                        theme.muted,
                    )
                } else {
                    ("○ No running tasks.".to_string(), theme.muted)
                }
            } else if connected {
                ("● Live JobFinder tasks (local + desktop)".to_string(), theme.green)
            } else {
                ("● Live JobFinder tasks".to_string(), theme.green)
            }
        }
        Tab::History => {
            if history.is_empty() {
                ("○ No finished tasks recorded yet.".to_string(), theme.muted)
            } else {
                (
                    format!("● Task history ({history_total} jobs) — Enter/Space to expand, [E] expand subtree"),
                    theme.green,
                )
            }
        }
    };
    if height > 1 {
        queue!(
            out,
            MoveTo(0, 1),
            SetForegroundColor(summary_color),
            Print(fit(&summary, width)),
            ResetColor
        )?;
    }
    if height > 2 {
        queue!(
            out,
            MoveTo(0, 2),
            SetForegroundColor(theme.muted),
            Print(fit(&"─".repeat(usize::from(width)), width)),
            ResetColor
        )?;
    }

    let now = chrono::Utc::now().timestamp();
    match tab {
        Tab::Live => {
            for (idx, task) in tasks.iter().enumerate().skip(*offset).take(count) {
                let row_y = (idx - *offset) as u16 + 3;
                let is_selected = idx == *selected;
                let (state, row_color) = if task.stopping {
                    (" (stopping)", theme.red)
                } else if task.paused {
                    (" (paused)", theme.yellow)
                } else if is_selected {
                    ("", theme.bright)
                } else {
                    ("", theme.fg)
                };
                let started = task
                    .started_at
                    .map(|ts| format!(" {}", dates::clock(ts)))
                    .unwrap_or_default();
                let age = task
                    .started_at
                    .map(|started| {
                        let elapsed = now.saturating_sub(started).max(0);
                        format!(" {:02}:{:02}:{:02}", elapsed / 3600, elapsed / 60 % 60, elapsed % 60)
                    })
                    .unwrap_or_default();
                let pid = task.process_id.map(|pid| format!(" PID {pid}")).unwrap_or_default();
                let indent = "  ".repeat(task.depth.min(6));
                let cursor = if is_selected { "▸ " } else { "  " };
                let line = format!("{cursor}{indent}{}{state}{started}{age}{pid}  {}", task.kind, task.what);

                queue!(out, MoveTo(0, row_y))?;
                if is_selected {
                    queue!(out, SetBackgroundColor(theme.selection_bg), SetAttribute(Attribute::Bold))?;
                }
                queue!(
                    out,
                    SetForegroundColor(row_color),
                    Print(fit(&line, width)),
                    SetAttribute(Attribute::Reset),
                    ResetColor
                )?;
            }
        }
        Tab::History => {
            let today = Local::now().date_naive();
            for (idx, row) in history.iter().enumerate().skip(*offset).take(count) {
                let row_y = (idx - *offset) as u16 + 3;
                let is_selected = idx == *selected;
                let (glyph, row_color) = match row.status {
                    TaskStatus::Completed => ("✓", if is_selected { theme.bright } else { theme.fg }),
                    TaskStatus::Failed => ("✗", theme.red),
                    TaskStatus::Stopped => ("■", theme.yellow),
                };
                let toggle = if row.has_children() {
                    if expanded.contains(&row.id) { "▾ " } else { "▸ " }
                } else {
                    "· "
                };
                let indent = "  ".repeat(row.depth.min(6));
                let cursor = if is_selected { "▸ " } else { "  " };
                let when = format_started(row.started_at, today);
                let dur = row.duration_text();
                let resources = row.resource_summary();
                let prefix = format!("{cursor}{indent}{toggle}{glyph} {}  {when}  {dur}  ", row.kind);
                let line = format_history_line(&prefix, &row.what, &resources, width);

                queue!(out, MoveTo(0, row_y))?;
                if is_selected {
                    queue!(out, SetBackgroundColor(theme.selection_bg), SetAttribute(Attribute::Bold))?;
                }
                queue!(
                    out,
                    SetForegroundColor(row_color),
                    Print(fit(&line, width)),
                    SetAttribute(Attribute::Reset),
                    ResetColor
                )?;
            }
        }
    }

    if height > 3 {
        let status = if !showcmd.is_empty() {
            format!("[{showcmd}]  j/k move · gg/G top/end · Esc cancel")
        } else if !message.is_empty() {
            message.to_owned()
        } else if tab == Tab::History
            && let Some(row) = history.get(*selected)
        {
            let res = row.resource_summary();
            if res.is_empty() {
                format!("{} · {} · {}", row.kind, row.what, row.duration_text())
            } else {
                format!("{} · {} · {} · {res}", row.kind, row.what, row.duration_text())
            }
        } else if len > count {
            format!(
                "{}–{} of {} · j/k move · gg/G · Ctrl+d/u",
                *offset + 1,
                (*offset + count).min(len),
                len
            )
        } else {
            String::new()
        };
        queue!(
            out,
            MoveTo(0, height - 2),
            SetForegroundColor(theme.accent),
            Print(fit(&status, width)),
            ResetColor
        )?;
    }

    if height > 0 {
        let mut hints = Vec::new();
        match tab {
            Tab::Live => {
                hints.push("[Tab] History");
                if let Some(row) = tasks.get(*selected) {
                    if row.local_task.is_some() && row.pausable && !row.stopping {
                        hints.push(if row.paused { "[p] Resume" } else { "[p] Pause" });
                    }
                    if row.local_task.is_some()
                        && !row.stopping
                        && let Some(label) = row.stop_label
                    {
                        hints.push(if label == "Unload" { "[x] Unload" } else { "[x] Stop" });
                    }
                    if row.link.is_some() {
                        hints.push("[o/l] Open link");
                    }
                }
            }
            Tab::History => {
                hints.push("[Tab] Live");
                if let Some(row) = history.get(*selected) {
                    if row.has_children() {
                        hints.push(if expanded.contains(&row.id) {
                            "[Enter] Collapse"
                        } else {
                            "[Enter] Expand"
                        });
                        hints.push("[E] Subtree");
                    }
                    if row.link().is_some() {
                        hints.push("[o] Open link");
                    }
                }
                if history_total > 0 {
                    hints.push("[c] Clear");
                }
            }
        }
        hints.push("[d] GUI");
        hints.push("[h/Esc] Back");
        hints.push("[?] Keys");
        hints.push("[q] Quit");
        queue!(
            out,
            MoveTo(0, height - 1),
            SetForegroundColor(theme.muted),
            Print(fit(&hints.join("   "), width)),
            ResetColor
        )?;
    }
    out.flush()
}

fn format_started(ts: i64, today: chrono::NaiveDate) -> String {
    let Some(dt) = chrono::DateTime::from_timestamp(ts, 0) else {
        return String::new();
    };
    let local = dt.with_timezone(&Local);
    if local.date_naive() == today {
        local.format("%H:%M").to_string()
    } else {
        local.format("%m-%d %H:%M").to_string()
    }
}

/// Builds a history row line so the resource summary stays visible even when `what` is a long URL.
fn format_history_line(prefix: &str, what: &str, resources: &str, width: u16) -> String {
    if resources.is_empty() {
        return format!("{prefix}{what}");
    }
    let sep = "  │  ";
    let max_cols = usize::from(width.saturating_sub(1));
    let prefix_w = display_width(prefix);
    let res_w = display_width(sep) + display_width(resources);
    if prefix_w + display_width(what) + res_w <= max_cols {
        return format!("{prefix}{what}{sep}{resources}");
    }
    let what_budget = max_cols.saturating_sub(prefix_w + res_w);
    if what_budget >= 12 {
        let short_what = truncate_ellipsis(what, what_budget);
        format!("{prefix}{short_what}{sep}{resources}")
    } else {
        format!("{prefix}{what}{sep}{resources}")
    }
}

fn display_width(text: &str) -> usize {
    text.chars()
        .filter(|ch| !ch.is_control())
        .map(|ch| ch.width().unwrap_or(0))
        .sum()
}

fn truncate_ellipsis(text: &str, budget: usize) -> String {
    if display_width(text) <= budget {
        return text.to_string();
    }
    let target = budget.saturating_sub(1);
    let mut used = 0usize;
    let mut out = String::new();
    for ch in text.chars().filter(|ch| !ch.is_control()) {
        let w = ch.width().unwrap_or(0);
        if used + w > target {
            break;
        }
        out.push(ch);
        used += w;
    }
    out.push('…');
    out
}

fn fit(text: &str, width: u16) -> String {
    let mut room = usize::from(width.saturating_sub(1));
    text.chars()
        .filter(|ch| !ch.is_control())
        .take_while(|ch| {
            let size = ch.width().unwrap_or(0);
            if size > room {
                return false;
            }
            room -= size;
            true
        })
        .collect()
}
