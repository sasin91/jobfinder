//! Live activity indicator helpers and a floating terminal modal overlay that streams
//! model output on top of the current view as progress.

use std::io::{self, Write, stdout};
use std::time::{Duration, Instant};

use crossterm::{
    cursor::{Hide, MoveTo, Show},
    event::{self, Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers},
    execute, queue,
    style::{Attribute, Print, ResetColor, SetAttribute, SetBackgroundColor, SetForegroundColor},
    terminal,
};
use jobfinder::context::Context;
use jobfinder::llm_jobs::{JobKey, JobOutputSnapshot};
use unicode_width::UnicodeWidthStr;

use super::ui::{self, Layout, Theme};

const SPINNER: &[&str] = &["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"];
const MODAL_POLL_MS: u64 = 85;

/// Animated Braille activity spinner frame for a given tick index.
pub(super) fn spinner_frame(tick: usize) -> &'static str {
    SPINNER[tick % SPINNER.len()]
}

/// Compact elapsed duration like `0:08` or `1:42`.
pub(super) fn format_elapsed(started_at: i64, finished_at: Option<i64>) -> String {
    let end = finished_at.unwrap_or_else(|| chrono::Utc::now().timestamp());
    let secs = (end - started_at).max(0);
    format!("{}:{:02}", secs / 60, secs % 60)
}

/// Compact activity summary for status lines (e.g. `0:14 · 612 chars`).
pub(super) fn format_activity(started_at: i64, finished_at: Option<i64>, output_chars: usize) -> String {
    let elapsed = format_elapsed(started_at, finished_at);
    if output_chars > 0 {
        format!("{elapsed} · {output_chars} chars")
    } else {
        elapsed
    }
}

/// Persistent UI state for the live output overlay modal (scroll position, follow mode, active job).
#[derive(Debug, Clone)]
pub(super) struct ModalState {
    pub active_key: Option<JobKey>,
    pub scroll: usize,
    pub follow: bool,
    pub tick: usize,
    pub status_msg: String,
    status_at: Option<Instant>,
}

impl Default for ModalState {
    fn default() -> Self {
        Self {
            active_key: None,
            scroll: 0,
            follow: true,
            tick: 0,
            status_msg: String::new(),
            status_at: None,
        }
    }
}

impl ModalState {
    pub(super) fn focus(&mut self, key: Option<JobKey>) {
        self.active_key = key;
        self.scroll = 0;
        self.follow = true;
        self.status_msg.clear();
        self.status_at = None;
    }

    pub(super) fn advance_tick(&mut self) {
        self.tick = self.tick.wrapping_add(1);
        if let Some(at) = self.status_at
            && at.elapsed() >= Duration::from_secs(3)
        {
            self.status_msg.clear();
            self.status_at = None;
        }
    }

    pub(super) fn set_status(&mut self, msg: impl Into<String>) {
        self.status_msg = msg.into();
        self.status_at = Some(Instant::now());
    }

    /// Resolve which snapshot to display from `snapshots`, preferring `active_key`.
    pub(super) fn select<'a>(&mut self, snapshots: &'a [JobOutputSnapshot]) -> Option<(usize, &'a JobOutputSnapshot)> {
        if snapshots.is_empty() {
            return None;
        }
        if let Some(wanted) = &self.active_key
            && let Some((idx, snap)) = snapshots.iter().enumerate().find(|(_, s)| &s.key == wanted)
        {
            return Some((idx, snap));
        }
        self.active_key = Some(snapshots[0].key.clone());
        Some((0, &snapshots[0]))
    }

    /// Cycle to the next or previous job snapshot when multiple exist.
    pub(super) fn cycle(&mut self, snapshots: &[JobOutputSnapshot], step: isize) {
        if snapshots.len() <= 1 {
            return;
        }
        let current = self
            .active_key
            .as_ref()
            .and_then(|k| snapshots.iter().position(|s| &s.key == k))
            .unwrap_or(0);
        let len = snapshots.len() as isize;
        let next = ((current as isize + step).rem_euclid(len)) as usize;
        self.active_key = Some(snapshots[next].key.clone());
        self.scroll = 0;
        self.follow = true;
    }
}

/// Outcome of handling a key press inside the modal overlay.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum ModalAction {
    Stay,
    Close,
}

/// Handle a key event for the live output modal (shared between Dashboard overlay & standalone modal).
pub(super) fn handle_key(
    key: KeyEvent,
    state: &mut ModalState,
    snapshots: &[JobOutputSnapshot],
    body_height: usize,
    total_lines: usize,
) -> ModalAction {
    let max_scroll = total_lines.saturating_sub(body_height);
    let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
    let half = (body_height / 2).max(1);
    let page = body_height.saturating_sub(1).max(1);
    let running = state
        .select(snapshots)
        .is_some_and(|(_, snap)| snap.running);

    if ctrl && key.code == KeyCode::Char('c') {
        return ModalAction::Close;
    }

    match (ctrl, key.code) {
        (false, KeyCode::Esc | KeyCode::Char('q' | 'v')) => ModalAction::Close,
        (false, KeyCode::Enter) if !running => ModalAction::Close,
        (false, KeyCode::Char('j') | KeyCode::Down) => {
            state.scroll = (state.scroll + 1).min(max_scroll);
            if state.scroll >= max_scroll {
                state.follow = true;
            }
            ModalAction::Stay
        }
        (false, KeyCode::Char('k') | KeyCode::Up) => {
            state.follow = false;
            state.scroll = state.scroll.saturating_sub(1);
            ModalAction::Stay
        }
        (true, KeyCode::Char('d')) => {
            state.scroll = (state.scroll + half).min(max_scroll);
            if state.scroll >= max_scroll {
                state.follow = true;
            }
            ModalAction::Stay
        }
        (true, KeyCode::Char('u')) => {
            state.follow = false;
            state.scroll = state.scroll.saturating_sub(half);
            ModalAction::Stay
        }
        (false, KeyCode::PageDown | KeyCode::Char(' ')) => {
            state.scroll = (state.scroll + page).min(max_scroll);
            if state.scroll >= max_scroll {
                state.follow = true;
            }
            ModalAction::Stay
        }
        (false, KeyCode::PageUp) => {
            state.follow = false;
            state.scroll = state.scroll.saturating_sub(page);
            ModalAction::Stay
        }
        (false, KeyCode::Char('g') | KeyCode::Home) => {
            state.follow = false;
            state.scroll = 0;
            ModalAction::Stay
        }
        (false, KeyCode::Char('G') | KeyCode::End) => {
            state.follow = true;
            state.scroll = max_scroll;
            ModalAction::Stay
        }
        (false, KeyCode::Tab | KeyCode::Char(']')) => {
            state.cycle(snapshots, 1);
            ModalAction::Stay
        }
        (false, KeyCode::BackTab | KeyCode::Char('[')) => {
            state.cycle(snapshots, -1);
            ModalAction::Stay
        }
        (false, KeyCode::Char('y')) => {
            if let Some((_, snap)) = state.select(snapshots) {
                if snap.output.trim().is_empty() {
                    state.set_status("Nothing streamed yet to copy.");
                } else {
                    match ui::copy_to_clipboard(&snap.output) {
                        Ok(_) => state.set_status("Copied streamed output to clipboard."),
                        Err(err) => state.set_status(err),
                    }
                }
            }
            ModalAction::Stay
        }
        _ => ModalAction::Stay,
    }
}

/// Geometry of the floating modal box within the terminal viewport.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct ModalRect {
    pub x: u16,
    pub y: u16,
    pub width: usize,
    pub height: usize,
    pub body_width: usize,
    pub body_height: usize,
}

impl ModalRect {
    pub(super) fn centered(layout: Layout) -> Self {
        let cols = usize::from(layout.cols.max(32));
        let rows = usize::from(layout.rows.max(10));
        let width = ((cols * 84) / 100).clamp(32.min(cols), cols.saturating_sub(4).max(32.min(cols)));
        let height = ((rows * 78) / 100).clamp(10.min(rows), rows.saturating_sub(4).max(10.min(rows)));
        let x = ((cols.saturating_sub(width)) / 2) as u16;
        let y = ((rows.saturating_sub(height)) / 2) as u16;
        // 2 border cols + 2 padding cols + 1 scrollbar col
        let body_width = width.saturating_sub(5).max(12);
        // top border + header + rule + footer rule + footer + bottom border = 6 chrome rows
        let body_height = height.saturating_sub(6).max(2);
        Self {
            x,
            y,
            width,
            height,
            body_width,
            body_height,
        }
    }
}

/// Wrap streamed model output into display lines for a modal body of `width` columns.
pub(super) fn wrap_stream_lines(text: &str, width: usize, running: bool, tick: usize) -> Vec<String> {
    let cleaned = ui::clean_multiline(text);
    let mut lines: Vec<String> = Vec::new();
    if cleaned.trim().is_empty() {
        let dots = ".".repeat((tick / 4) % 4);
        let msg = if running {
            format!("Waiting for model output{dots}")
        } else {
            "No output recorded for this task.".to_string()
        };
        lines.push(msg);
        return lines;
    }

    let raw_lines: Vec<&str> = cleaned.split('\n').collect();
    for raw in raw_lines {
        if raw.trim().is_empty() {
            lines.push(String::new());
        } else {
            lines.extend(ui::wrap_text(raw, width));
        }
    }

    if running {
        let cursor = if (tick / 5).is_multiple_of(2) { "▌" } else { "▏" };
        if let Some(last) = lines.last_mut() {
            if last.width() < width {
                last.push_str(cursor);
            } else {
                lines.push(cursor.to_string());
            }
        } else {
            lines.push(cursor.to_string());
        }
    }
    lines
}

/// Draw the floating live output modal directly on top of `out` without clearing the background.
/// Returns `(body_height, total_lines)` so the caller can pass them to [`handle_key`].
pub(super) fn draw_overlay(
    out: &mut impl Write,
    layout: Layout,
    theme: &Theme,
    snapshots: &[JobOutputSnapshot],
    state: &mut ModalState,
) -> io::Result<(usize, usize)> {
    let rect = ModalRect::centered(layout);
    let inner_w = rect.width.saturating_sub(2);
    let selected = state.select(snapshots);

    let (border_color, header_left, header_right, body_lines, footer_left, footer_right, is_running, is_ok) =
        match selected {
            Some((idx, snap)) => {
                let icon = if snap.running {
                    spinner_frame(state.tick)
                } else if snap.ok == Some(true) {
                    "✓"
                } else {
                    "✗"
                };
                let border = if snap.running {
                    theme.accent
                } else if snap.ok == Some(true) {
                    theme.green
                } else {
                    theme.red
                };
                let counter = if snapshots.len() > 1 {
                    format!(" [{}/{}]", idx + 1, snapshots.len())
                } else {
                    String::new()
                };
                let step = if snap.running {
                    snap.step.as_str()
                } else if snap.ok == Some(true) {
                    "Done"
                } else {
                    "Failed"
                };
                let left = format!("{icon} {}{counter} · {step}", snap.label);
                let right = format_activity(snap.started_at, snap.finished_at, snap.output_chars);
                let lines = wrap_stream_lines(&snap.output, rect.body_width, snap.running, state.tick);
                let max_scroll = lines.len().saturating_sub(rect.body_height);
                if state.follow {
                    state.scroll = max_scroll;
                } else {
                    state.scroll = state.scroll.min(max_scroll);
                }

                let f_left = if !state.status_msg.is_empty() {
                    state.status_msg.clone()
                } else if let Some(done) = &snap.done_message {
                    done.clone()
                } else if snap.running {
                    let switch_hint = if snapshots.len() > 1 { " · Tab switch" } else { "" };
                    format!("j/k scroll · G follow{switch_hint} · y copy · Esc close (keeps running)")
                } else {
                    "j/k scroll · y copy · Enter/Esc close".to_string()
                };
                let f_right = if state.follow && snap.running {
                    "LIVE".to_string()
                } else if lines.len() <= rect.body_height {
                    "ALL".to_string()
                } else {
                    let end = (state.scroll + rect.body_height).min(lines.len());
                    format!("{}-{}/{}", state.scroll + 1, end, lines.len())
                };
                (border, left, right, lines, f_left, f_right, snap.running, snap.ok)
            }
            None => {
                let lines = vec!["No active or recent AI generation tasks.".to_string()];
                state.scroll = 0;
                (
                    theme.muted,
                    "AI Live Output".to_string(),
                    String::new(),
                    lines,
                    "Esc/q close".to_string(),
                    String::new(),
                    false,
                    None,
                )
            }
        };

    let total_lines = body_lines.len();
    let max_scroll = total_lines.saturating_sub(rect.body_height);
    let scroll = state.scroll.min(max_scroll);

    // Row 0: Top rounded border
    queue!(
        out,
        MoveTo(rect.x, rect.y),
        ResetColor,
        SetForegroundColor(border_color),
        Print("╭"),
        Print("─".repeat(inner_w)),
        Print("╮"),
        ResetColor
    )?;

    // Row 1: Header bar with selection_bg fill
    let right_w = header_right.width();
    let left_budget = inner_w.saturating_sub(right_w + 3).max(8);
    let left_fit = ui::fit_width(&ui::sanitize_inline(&header_left), left_budget);
    let gap = inner_w.saturating_sub(left_fit.width() + right_w + 2);
    let icon_color = if is_running {
        theme.accent
    } else if is_ok == Some(true) {
        theme.green
    } else if is_ok == Some(false) {
        theme.red
    } else {
        theme.muted
    };
    queue!(
        out,
        MoveTo(rect.x, rect.y + 1),
        ResetColor,
        SetForegroundColor(border_color),
        Print("│"),
        SetBackgroundColor(theme.selection_bg),
        Print(" "),
        SetForegroundColor(icon_color),
        SetAttribute(Attribute::Bold),
        Print(&left_fit),
        SetAttribute(Attribute::Reset),
        SetBackgroundColor(theme.selection_bg),
        Print(" ".repeat(gap)),
        SetForegroundColor(theme.yellow),
        Print(&header_right),
        Print(" "),
        ResetColor,
        SetForegroundColor(border_color),
        Print("│"),
        ResetColor
    )?;

    // Row 2: Divider
    queue!(
        out,
        MoveTo(rect.x, rect.y + 2),
        ResetColor,
        SetForegroundColor(border_color),
        Print("├"),
        SetForegroundColor(theme.muted),
        Print("─".repeat(inner_w)),
        SetForegroundColor(border_color),
        Print("┤"),
        ResetColor
    )?;

    // Scrollbar math
    let thumb_size = if total_lines <= rect.body_height {
        rect.body_height
    } else {
        ((rect.body_height * rect.body_height) / total_lines).max(1)
    };
    let thumb_start = scroll
        .saturating_mul(rect.body_height.saturating_sub(thumb_size))
        .checked_div(max_scroll)
        .unwrap_or(0);

    // Body rows: explicitly padded to full width so background UI never bleeds through.
    for row_idx in 0..rect.body_height {
        let y = rect.y + 3 + row_idx as u16;
        let line = body_lines.get(scroll + row_idx).map(String::as_str).unwrap_or("");
        let fitted = ui::fit_width(line, rect.body_width);
        let pad_after = rect.body_width.saturating_sub(fitted.width());
        let is_phase = line.trim_start().starts_with("── ") && line.trim_end().ends_with(" ──");
        let is_waiting = line.starts_with("Waiting for model output");
        let line_color = if is_phase {
            theme.brand_primary
        } else if is_waiting {
            theme.muted
        } else {
            theme.fg
        };

        let on_thumb = row_idx >= thumb_start && row_idx < thumb_start + thumb_size;
        let scroll_ch = if total_lines <= rect.body_height {
            " "
        } else if on_thumb {
            "█"
        } else {
            "│"
        };
        let scroll_color = if on_thumb { border_color } else { theme.muted };

        queue!(
            out,
            MoveTo(rect.x, y),
            ResetColor,
            SetForegroundColor(border_color),
            Print("│"),
            ResetColor,
            Print(" "),
            SetForegroundColor(line_color),
        )?;
        if is_phase {
            queue!(out, SetAttribute(Attribute::Bold))?;
        }
        queue!(
            out,
            Print(&fitted),
            SetAttribute(Attribute::Reset),
            Print(" ".repeat(pad_after)),
            Print(" "),
            SetForegroundColor(scroll_color),
            Print(scroll_ch),
            SetForegroundColor(border_color),
            Print("│"),
            ResetColor
        )?;
    }

    // Footer divider
    let div_y = rect.y + 3 + rect.body_height as u16;
    queue!(
        out,
        MoveTo(rect.x, div_y),
        ResetColor,
        SetForegroundColor(border_color),
        Print("├"),
        SetForegroundColor(theme.muted),
        Print("─".repeat(inner_w)),
        SetForegroundColor(border_color),
        Print("┤"),
        ResetColor
    )?;

    // Footer bar
    let f_right_w = footer_right.width();
    let f_left_budget = inner_w.saturating_sub(f_right_w + 3).max(8);
    let f_left_fit = ui::fit_width(&ui::sanitize_inline(&footer_left), f_left_budget);
    let f_gap = inner_w.saturating_sub(f_left_fit.width() + f_right_w + 2);
    let f_left_color = if !state.status_msg.is_empty() {
        theme.accent
    } else if !is_running && is_ok == Some(true) {
        theme.green
    } else if !is_running && is_ok == Some(false) {
        theme.red
    } else {
        theme.muted
    };
    let f_right_color = if footer_right == "LIVE" {
        theme.green
    } else {
        theme.accent
    };

    queue!(
        out,
        MoveTo(rect.x, div_y + 1),
        ResetColor,
        SetForegroundColor(border_color),
        Print("│"),
        ResetColor,
        Print(" "),
        SetForegroundColor(f_left_color),
        Print(&f_left_fit),
        Print(" ".repeat(f_gap)),
        SetForegroundColor(f_right_color),
        SetAttribute(Attribute::Bold),
        Print(&footer_right),
        SetAttribute(Attribute::Reset),
        Print(" "),
        SetForegroundColor(border_color),
        Print("│"),
        ResetColor
    )?;

    // Bottom border
    queue!(
        out,
        MoveTo(rect.x, div_y + 2),
        ResetColor,
        SetForegroundColor(border_color),
        Print("╰"),
        Print("─".repeat(inner_w)),
        Print("╯"),
        ResetColor
    )?;

    Ok((rect.body_height, total_lines))
}

struct OverlayGuard;

impl OverlayGuard {
    fn enter() -> io::Result<Self> {
        terminal::enable_raw_mode()?;
        let mut out = stdout();
        execute!(out, Hide)?;
        Ok(Self)
    }
}

impl Drop for OverlayGuard {
    fn drop(&mut self) {
        let mut out = stdout();
        let _ = execute!(out, ResetColor, Show);
        let _ = terminal::disable_raw_mode();
    }
}

/// Display the live model-output modal directly on top of the current terminal contents (without
/// switching screens or clearing the underlying view). Returns when the user closes the modal;
/// any still-running background generation continues uninterrupted.
pub(super) fn run_live_modal(context: &Context, initial_key: Option<JobKey>) -> io::Result<()> {
    if !ui::is_interactive_tty() {
        return Ok(());
    }
    let _guard = OverlayGuard::enter()?;
    let mut out = stdout();
    let mut state = ModalState::default();
    state.focus(initial_key);
    let mut last_layout = Layout::measure();

    loop {
        let layout = Layout::measure();
        if layout != last_layout {
            // Re-centering after terminal resize cleanly clears old borders.
            execute!(out, terminal::Clear(terminal::ClearType::All))?;
            last_layout = layout;
        }
        let theme = Theme::load();
        let snapshots = context.llm_jobs.output_snapshots();
        let (body_height, total_lines) = draw_overlay(&mut out, layout, &theme, &snapshots, &mut state)?;
        out.flush()?;

        if event::poll(Duration::from_millis(MODAL_POLL_MS))? {
            match event::read()? {
                Event::Key(key) if matches!(key.kind, KeyEventKind::Press | KeyEventKind::Repeat) => {
                    if handle_key(key, &mut state, &snapshots, body_height, total_lines) == ModalAction::Close {
                        break;
                    }
                }
                Event::Resize(..) => {}
                _ => {}
            }
        } else {
            state.advance_tick();
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use jobfinder::matches::document_box::APPLICATION;

    fn sample_snapshot(running: bool, text: &str) -> JobOutputSnapshot {
        JobOutputSnapshot {
            key: JobKey::DocumentWrite {
                match_id: 42,
                kind: APPLICATION,
            },
            label: "Job application (#42)".into(),
            step: "Writing application…".into(),
            output: text.into(),
            output_chars: text.chars().count(),
            started_at: chrono::Utc::now().timestamp() - 12,
            finished_at: if running {
                None
            } else {
                Some(chrono::Utc::now().timestamp())
            },
            running,
            ok: if running { None } else { Some(true) },
            done_message: if running {
                None
            } else {
                Some("Job application ready: Application written.".into())
            },
        }
    }

    #[test]
    fn draw_overlay_renders_rounded_modal_and_streamed_output() {
        let layout = Layout::from_size(90, 26);
        let theme = Theme::default();
        let snaps = vec![sample_snapshot(
            true,
            "── Writing application… ──\nDear Mette,\n\nI have built Rust services for 6 years.",
        )];
        let mut state = ModalState::default();
        let mut buf = Vec::new();
        let (body_h, total) = draw_overlay(&mut buf, layout, &theme, &snaps, &mut state).unwrap();
        let rendered = String::from_utf8_lossy(&buf);

        assert!(body_h >= 10);
        assert!(total >= 4);
        assert!(rendered.contains("╭"));
        assert!(rendered.contains("╯"));
        assert!(rendered.contains("Job application (#42)"));
        assert!(rendered.contains("Writing application…"));
        assert!(rendered.contains("Dear Mette,"));
        assert!(rendered.contains("LIVE"));
    }

    #[test]
    fn scrolling_up_disables_follow_and_g_end_reenables_it() {
        let snaps = vec![sample_snapshot(true, &(0..40).map(|i| format!("Line {i}\n")).collect::<String>())];
        let mut state = ModalState::default();
        state.scroll = 25;
        assert!(state.follow);

        let up = KeyEvent::new(KeyCode::Char('k'), KeyModifiers::NONE);
        assert_eq!(handle_key(up, &mut state, &snaps, 10, 40), ModalAction::Stay);
        assert!(!state.follow);
        assert_eq!(state.scroll, 24);

        let end = KeyEvent::new(KeyCode::Char('G'), KeyModifiers::SHIFT);
        assert_eq!(handle_key(end, &mut state, &snaps, 10, 40), ModalAction::Stay);
        assert!(state.follow);
        assert_eq!(state.scroll, 30);

        let esc = KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE);
        assert_eq!(handle_key(esc, &mut state, &snaps, 10, 40), ModalAction::Close);
    }

    #[test]
    fn format_elapsed_and_spinner_frame_work() {
        assert_eq!(format_elapsed(100, Some(105)), "0:05");
        assert_eq!(format_elapsed(100, Some(225)), "2:05");
        assert_eq!(spinner_frame(0), "⠋");
        assert_eq!(spinner_frame(SPINNER.len()), "⠋");
    }
}
