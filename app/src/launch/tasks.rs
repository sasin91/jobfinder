use std::io::{self, Write};

use crossterm::{
    cursor::MoveTo,
    queue,
    style::{Attribute, Print, ResetColor, SetAttribute, SetForegroundColor},
    terminal::{self, Clear, ClearType},
};
use jobfinder::{instance::LiveTask, job_scan::scan_status::Snapshot, task_manager::running_work::WorkKind};
use unicode_width::UnicodeWidthChar;

use super::ui::Theme;

pub(super) fn include_external_scan(tasks: &mut Vec<LiveTask>, snapshot: &Snapshot) {
    let Some(origin) = snapshot.origin.as_deref() else {
        return;
    };
    let kind = WorkKind::Scan.label();
    if tasks.iter().any(|task| task.kind == kind && task.depth == 0) {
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
        LiveTask {
            depth: 0,
            kind: kind.to_owned(),
            what,
            process_id: None,
            started_at: snapshot.started_at,
            paused: snapshot.paused,
            stopping: snapshot.stopping,
        },
    );
}

pub(super) fn page_size() -> io::Result<usize> {
    Ok(usize::from(terminal::size()?.1.saturating_sub(5)).max(1))
}

pub(super) fn draw(
    out: &mut impl Write,
    tasks: &[LiveTask],
    connected: bool,
    offset: &mut usize,
    message: &str,
) -> io::Result<()> {
    let theme = Theme::load();
    let (width, height) = terminal::size()?;
    let count = usize::from(height.saturating_sub(5));
    *offset = (*offset).min(tasks.len().saturating_sub(count.max(1)));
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
        Print(fit(" · Task Manager", width.saturating_sub(11))),
        ResetColor
    )?;
    let (summary, summary_color) = if tasks.is_empty() {
        ("No running tasks.", theme.muted)
    } else if connected {
        ("● Live JobFinder tasks", theme.green)
    } else {
        ("● Scan activity · desktop task list unavailable", theme.accent)
    };
    if height > 1 {
        queue!(
            out,
            MoveTo(0, 1),
            SetForegroundColor(summary_color),
            Print(fit(summary, width)),
            ResetColor
        )?;
    }
    let now = chrono::Utc::now().timestamp();
    for (index, task) in tasks.iter().skip(*offset).take(count).enumerate() {
        let (state, row_color) = if task.stopping {
            (" (stopping)", theme.red)
        } else if task.paused {
            (" (paused)", theme.yellow)
        } else {
            ("", theme.fg)
        };
        let age = task
            .started_at
            .map(|started| {
                let elapsed = now.saturating_sub(started).max(0);
                format!(" {:02}:{:02}:{:02}", elapsed / 3600, elapsed / 60 % 60, elapsed % 60)
            })
            .unwrap_or_default();
        let pid = task.process_id.map(|pid| format!(" PID {pid}")).unwrap_or_default();
        let indent = "  ".repeat(task.depth.min(6));
        let line = format!("{indent}{}{state}{age}{pid}  {}", task.kind, task.what);
        queue!(
            out,
            MoveTo(0, index as u16 + 2),
            SetForegroundColor(row_color),
            Print(fit(&line, width)),
            ResetColor
        )?;
    }
    if height > 2 {
        let status = if !message.is_empty() {
            message.to_owned()
        } else if tasks.len() > count && count != 0 {
            format!("{}–{} of {} · ↑/↓ scroll", *offset + 1, *offset + count, tasks.len())
        } else if !connected && tasks.is_empty() {
            "Open the desktop to see its tasks.".to_owned()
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
        queue!(
            out,
            MoveTo(0, height - 1),
            SetForegroundColor(theme.muted),
            Print(fit("[g] Full Task Manager in GUI   [Esc] Back   [q] Quit", width)),
            ResetColor
        )?;
    }
    out.flush()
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
