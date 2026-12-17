//! Omarchy-native terminal UI primitives with native Vim-first interactive widgets,
//! Charmbracelet `gum` text-input integration, and portable non-TTY fallbacks.
//!
//! Reads `~/.local/state/omarchy/current/theme/colors.toml` (and `GUM_*` environment variables)
//! so headers, tables, spinners, menus, file browsers, pagers, and the dashboard match the active
//! Omarchy theme palette.

use std::collections::HashMap;
use std::future::Future;
use std::io::{self, IsTerminal, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::OnceLock;
use std::time::Duration;

use crossterm::{
    cursor::{self, Hide, MoveTo, MoveToColumn, MoveUp, RestorePosition, SavePosition, Show},
    event::{self, Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers},
    execute, queue,
    style::{Attribute, Color, Print, ResetColor, SetAttribute, SetBackgroundColor, SetForegroundColor},
    terminal::{self, Clear, ClearType, EnterAlternateScreen, LeaveAlternateScreen},
};
use jobfinder::dashboard::Health;
use jobfinder::setup::setup_steps::Step;
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

use super::sunset;
use super::vim::{self, ListView, MotionOutcome, MotionState};

/// Keep the striped sunset within the existing three-line setup header.
pub(super) const LOGO_ROWS: &[(&str, &str, &str)] = &[
    ("  ▀██ ▄▀▀▄ █▀▀▄", " █▀▀▀ ▀█▀ █▄ █ █▀▀▄ █▀▀▀ █▀▀▄", "   ▄████▄  "),
    ("   ██ █  █ █▀▀▄", " █▀▀   █  █▀██ █  █ █▀▀  █▀▀▄", "  ▀▀▀▀▀▀▀▀ "),
    ("▀▄▄█▀ ▀▄▄▀ █▄▄▀", " █    ▄█▄ █ ▀█ █▄▄▀ █▄▄▄ █  █", " ━━▀▀▀▀▀▀━━"),
];

const LOGO_MIN_WIDTH: u16 = 60;
const LOGO_MIN_HEIGHT: u16 = 22;
const SPINNER_FRAMES: &[&str] = &["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"];

/// Prompt cancellation following Omarchy's `setup-form.sh` vocabulary:
/// `Esc` (exit 1) unwinds a step; `Ctrl+C` (exit 130) or EOF pauses/exits cleanly.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum Abort {
    Back,
    Later,
    Error(String),
}

impl From<io::Error> for Abort {
    fn from(error: io::Error) -> Self {
        Self::Error(error.to_string())
    }
}

pub(super) type UiResult<T> = Result<T, Abort>;

/// Sunset colors by default, with live Omarchy and gum overrides.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct Theme {
    pub accent: Color,
    pub brand_primary: Color,
    pub brand_secondary: Color,
    pub brand_spark: Color,
    pub fg: Color,
    pub bright: Color,
    pub muted: Color,
    pub green: Color,
    pub yellow: Color,
    pub red: Color,
    pub selection_bg: Color,
}

impl Default for Theme {
    fn default() -> Self {
        let rgb = |r, g, b| Color::Rgb { r, g, b };
        Self {
            accent: rgb(94, 233, 255),
            brand_primary: rgb(255, 158, 95),
            brand_secondary: rgb(255, 110, 184),
            brand_spark: rgb(255, 220, 129),
            fg: rgb(231, 227, 255),
            bright: Color::White,
            muted: rgb(174, 166, 211),
            green: rgb(103, 241, 192),
            yellow: rgb(255, 220, 129),
            red: rgb(255, 120, 139),
            selection_bg: rgb(62, 39, 101),
        }
    }
}

impl Theme {
    /// Load the active Omarchy theme palette live so theme switches take effect immediately,
    /// while keeping the wordmark legible on light and dark backgrounds.
    pub(super) fn load() -> Self {
        let mut theme = Self::default();
        if let Some(omarchy) = read_omarchy_colors_toml() {
            theme.apply_map(&omarchy.colors);
            theme.apply_omarchy_brand(omarchy.light_mode);
            return theme;
        }
        theme.apply_gum_env();
        theme
    }

    fn apply_omarchy_brand(&mut self, light_mode: bool) {
        let rgb = |r, g, b| Color::Rgb { r, g, b };
        [self.brand_primary, self.brand_secondary, self.brand_spark] = if light_mode {
            [rgb(31, 92, 138), rgb(46, 107, 91), rgb(138, 90, 18)]
        } else {
            [rgb(125, 182, 227), rgb(111, 181, 156), rgb(240, 185, 82)]
        };
    }

    fn apply_map(&mut self, colors: &HashMap<String, Color>) {
        if let Some(&c) = colors.get("accent") {
            self.accent = c;
        }
        if let Some(&c) = colors.get("foreground") {
            self.fg = c;
        }
        if let Some(&c) = colors.get("bright_foreground").or_else(|| colors.get("foreground")) {
            self.bright = c;
        }
        if let Some(&c) = colors.get("muted").or_else(|| colors.get("dark_foreground")) {
            self.muted = c;
        }
        if let Some(&c) = colors.get("green") {
            self.green = c;
        }
        if let Some(&c) = colors.get("yellow") {
            self.yellow = c;
        }
        if let Some(&c) = colors.get("red") {
            self.red = c;
        }
        if let Some(&c) = colors.get("selection") {
            self.selection_bg = c;
        }
    }

    fn apply_gum_env(&mut self) {
        let env_color = |name| std::env::var(name).ok().and_then(|v| parse_hex_color(&v));
        if let Some(c) = env_color("GUM_INPUT_PROMPT_FOREGROUND")
            .or_else(|| env_color("GUM_CHOOSE_CURSOR_FOREGROUND"))
            .or_else(|| env_color("GUM_CONFIRM_PROMPT_FOREGROUND"))
        {
            self.accent = c;
        }
        if let Some(c) = env_color("GUM_INPUT_HEADER_FOREGROUND") {
            self.fg = c;
        }
        if let Some(c) = env_color("GUM_CHOOSE_SELECTED_FOREGROUND") {
            self.bright = c;
        }
        if let Some(c) = env_color("GUM_INPUT_PLACEHOLDER_FOREGROUND") {
            self.muted = c;
        }
        if let Some(c) = env_color("GUM_CHOOSE_SELECTED_BACKGROUND") {
            self.selection_bg = c;
        }
    }
}

/// Centered Omarchy column layout derived from current terminal dimensions.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct Layout {
    pub cols: u16,
    pub rows: u16,
    pub width: usize,
    pub indent: usize,
}

impl Layout {
    pub(super) fn measure() -> Self {
        let (cols, rows) = terminal::size().unwrap_or((80, 24));
        Self::from_size(cols, rows)
    }

    pub(super) fn from_size(cols: u16, rows: u16) -> Self {
        let cols_usize = usize::from(cols.max(24));
        let width = if cols_usize < 48 {
            cols_usize.saturating_sub(2).max(20)
        } else {
            cols_usize - 4
        };
        let indent = cols_usize.saturating_sub(width) / 2;
        Self {
            cols,
            rows,
            width,
            indent,
        }
    }

    pub(super) fn pad(&self) -> String {
        " ".repeat(self.indent)
    }

    pub(super) fn gum_padding(&self) -> String {
        format!("0 0 0 {}", self.indent)
    }

    pub(super) fn show_logo(&self) -> bool {
        self.cols >= LOGO_MIN_WIDTH && self.rows >= LOGO_MIN_HEIGHT
    }
}

/// An option shown in `choose` / `choose_many` / `filter`.
#[derive(Debug, Clone)]
pub(super) struct Choice<T> {
    pub value: T,
    pub label: String,
    pub shortcut: Option<char>,
}

impl<T> Choice<T> {
    pub(super) fn new(value: T, label: impl Into<String>) -> Self {
        Self {
            value,
            label: sanitize_inline(&label.into()),
            shortcut: None,
        }
    }

    #[allow(dead_code)]
    pub(super) fn with_key(mut self, key: char) -> Self {
        self.shortcut = Some(key);
        self
    }
}

/// Tone for a table cell or status line.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Tone {
    Normal,
    Bright,
    Accent,
    Muted,
    Ok,
    Warn,
    Err,
}

impl Tone {
    pub(super) fn from_health(health: Health) -> Self {
        match health {
            Health::Ready => Self::Ok,
            Health::Attention => Self::Warn,
            Health::Neutral => Self::Muted,
        }
    }

    fn color(self, theme: &Theme) -> Color {
        match self {
            Self::Normal => theme.fg,
            Self::Bright => theme.bright,
            Self::Accent => theme.accent,
            Self::Muted => theme.muted,
            Self::Ok => theme.green,
            Self::Warn => theme.yellow,
            Self::Err => theme.red,
        }
    }
}

/// A single styled table cell.
#[derive(Debug, Clone)]
pub(super) struct Cell {
    pub text: String,
    pub tone: Tone,
}

impl Cell {
    pub(super) fn plain(text: impl Into<String>) -> Self {
        Self {
            text: sanitize_inline(&text.into()),
            tone: Tone::Normal,
        }
    }

    pub(super) fn styled(text: impl Into<String>, tone: Tone) -> Self {
        Self {
            text: sanitize_inline(&text.into()),
            tone,
        }
    }
}

/// Whether Charmbracelet `gum` is available on `PATH` and enabled.
pub(super) fn has_gum() -> bool {
    static AVAILABLE: OnceLock<bool> = OnceLock::new();
    *AVAILABLE.get_or_init(|| {
        if std::env::var_os("JOBFINDER_NO_GUM").is_some_and(|v| !v.is_empty() && v != "0") {
            return false;
        }
        Command::new("gum")
            .arg("--version")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .is_ok_and(|status| status.success())
    })
}

/// Copy text to the system clipboard (Wayland `wl-copy`, X11 `xclip`/`xsel`, macOS `pbcopy`, Windows `clip`).
pub(super) fn copy_to_clipboard(text: &str) -> Result<&'static str, String> {
    let candidates: &[(&str, &[&str])] = if cfg!(target_os = "macos") {
        &[("pbcopy", &[])]
    } else if cfg!(windows) {
        &[("clip", &[])]
    } else if std::env::var_os("WAYLAND_DISPLAY").is_some() {
        &[
            ("wl-copy", &[]),
            ("xclip", &["-selection", "clipboard"]),
            ("xsel", &["--clipboard", "--input"]),
        ]
    } else {
        &[
            ("xclip", &["-selection", "clipboard"]),
            ("xsel", &["--clipboard", "--input"]),
            ("wl-copy", &[]),
        ]
    };

    for &(program, args) in candidates {
        let Ok(mut child) = Command::new(program)
            .args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
        else {
            continue;
        };
        if let Some(mut stdin) = child.stdin.take()
            && stdin.write_all(text.as_bytes()).is_err()
        {
            continue;
        }
        if child.wait().is_ok_and(|status| status.success()) {
            return Ok(program);
        }
    }
    Err("No clipboard utility found (tried wl-copy, xclip, xsel). View the text to copy it manually.".into())
}

/// Render a compact status indicator for any background LLM generation jobs currently running.
pub(super) fn show_bg_jobs(context: &jobfinder::context::Context, exclude_match: Option<i64>) {
    let jobs: Vec<_> = context
        .llm_jobs
        .active()
        .into_iter()
        .filter(|job| exclude_match.is_none() || job.key.match_id() != exclude_match)
        .collect();
    if jobs.is_empty() {
        return;
    }
    let summary: Vec<String> = jobs
        .iter()
        .map(|job| format!("{} ({})", job.label, job.step))
        .collect();
    notice(
        Tone::Accent,
        &format!("⟳ Running in background: {}", summary.join(" · ")),
    );
    println!();
}

/// Render the top-of-screen JobFinder header (used for first-run database picker, integrations, etc.).
pub(super) fn draw_banner(subtitle: Option<&str>) {
    let theme = Theme::load();
    let layout = Layout::measure();
    let pad = layout.pad();
    let mut out = io::stdout();

    let _ = execute!(out, MoveTo(0, 0), Clear(ClearType::All));
    println!();
    draw_wordmark(&mut out, &theme, &layout, "JobFinder");
    if let Some(sub) = subtitle {
        println!();
        let _ = execute!(
            out,
            Print(&pad),
            SetForegroundColor(theme.bright),
            SetAttribute(Attribute::Bold),
            Print(sanitize_inline(sub)),
            SetAttribute(Attribute::Reset),
            ResetColor,
            Print("\n")
        );
    }
    let _ = execute!(
        out,
        Print(&pad),
        SetForegroundColor(theme.muted),
        Print("─".repeat(layout.width)),
        ResetColor,
        Print("\n\n")
    );
}

/// Render the full Omarchy-style setup step header: wordmark, 6-step breadcrumb, and key hints.
pub(super) fn draw_setup_header(current: Step) {
    let theme = Theme::load();
    let layout = Layout::measure();
    let pad = layout.pad();
    let mut out = io::stdout();

    let _ = execute!(out, MoveTo(0, 0), Clear(ClearType::All));
    println!();
    draw_wordmark(&mut out, &theme, &layout, "JobFinder Setup");
    if layout.show_logo() {
        println!();
    }

    // 6-step progress breadcrumb (75 chars wide) or compact bar on narrow terminals.
    let current_idx = current as usize;
    if layout.width >= 75 {
        let _ = execute!(out, Print(&pad));
        for (idx, step) in Step::ALL.iter().enumerate() {
            if idx > 0 {
                let _ = execute!(out, Print("  "));
            }
            if idx < current_idx {
                let _ = execute!(
                    out,
                    SetForegroundColor(theme.green),
                    Print("✓ "),
                    Print(step.label()),
                    ResetColor
                );
            } else if idx == current_idx {
                let _ = execute!(
                    out,
                    SetForegroundColor(theme.accent),
                    SetAttribute(Attribute::Bold),
                    Print("● "),
                    Print(step.label()),
                    SetAttribute(Attribute::Reset),
                    ResetColor
                );
            } else {
                let _ = execute!(
                    out,
                    SetForegroundColor(theme.muted),
                    Print("○ "),
                    Print(step.label()),
                    ResetColor
                );
            }
        }
        println!();
    } else {
        let filled = "━".repeat(current_idx + 1);
        let rest = "─".repeat(Step::ALL.len().saturating_sub(current_idx + 1));
        let _ = execute!(
            out,
            Print(&pad),
            SetForegroundColor(theme.accent),
            SetAttribute(Attribute::Bold),
            Print(format!("{} of {} · {}  ", current_idx + 1, Step::ALL.len(), current.label())),
            SetAttribute(Attribute::Reset),
            Print(&filled),
            SetForegroundColor(theme.muted),
            Print(&rest),
            ResetColor,
            Print("\n")
        );
    }

    let hint = if is_interactive_tty() {
        "j/k ↑/↓ move · l/Enter select · h/q/Esc back · / search · Ctrl+C pause"
    } else {
        "Enter :back to go back or :later to pause setup"
    };
    let _ = execute!(
        out,
        Print(&pad),
        SetForegroundColor(theme.muted),
        Print(fit_width(hint, layout.width)),
        ResetColor,
        Print("\n"),
        Print(&pad),
        SetForegroundColor(theme.muted),
        Print("─".repeat(layout.width)),
        ResetColor,
        Print("\n\n")
    );
}

/// Print wrapped muted/normal prose aligned to the active column.
pub(super) fn paragraph(text: &str, tone: Tone) {
    let theme = Theme::load();
    let layout = Layout::measure();
    let pad = layout.pad();
    let mut out = io::stdout();
    for line in wrap_text(&clean_multiline(text), layout.width) {
        let _ = execute!(
            out,
            Print(&pad),
            SetForegroundColor(tone.color(&theme)),
            Print(&line),
            ResetColor,
            Print("\n")
        );
    }
}

/// Print a section heading in the active column.
pub(super) fn heading(title: &str) {
    let theme = Theme::load();
    let layout = Layout::measure();
    let mut out = io::stdout();
    let _ = execute!(
        out,
        Print(layout.pad()),
        SetForegroundColor(theme.bright),
        SetAttribute(Attribute::Bold),
        Print(sanitize_inline(title)),
        SetAttribute(Attribute::Reset),
        ResetColor,
        Print("\n")
    );
}

/// Print a status bullet matching Omarchy's installer notice style (`●`, `▲`, `✕`).
pub(super) fn notice(tone: Tone, text: &str) {
    let theme = Theme::load();
    let layout = Layout::measure();
    let pad = layout.pad();
    let (glyph, color) = match tone {
        Tone::Ok => ("● ", theme.green),
        Tone::Warn => ("▲ ", theme.yellow),
        Tone::Err => ("✕ ", theme.red),
        Tone::Accent => ("▸ ", theme.accent),
        _ => ("· ", theme.muted),
    };
    let mut out = io::stdout();
    let wrapped = wrap_text(&clean_multiline(text), layout.width.saturating_sub(2));
    for (idx, line) in wrapped.iter().enumerate() {
        if idx == 0 {
            let _ = execute!(
                out,
                Print(&pad),
                SetForegroundColor(color),
                Print(glyph),
                ResetColor,
                Print(line),
                Print("\n")
            );
        } else {
            let _ = execute!(out, Print(&pad), Print("  "), Print(line), Print("\n"));
        }
    }
}

/// Render a rounded Unicode box callout aligned to the active column.
pub(super) fn card(title: Option<&str>, lines: &[String], tone: Tone) {
    let theme = Theme::load();
    let layout = Layout::measure();
    let pad = layout.pad();
    let inner = layout.width.saturating_sub(4).max(16);
    let mut out = io::stdout();

    let top_rule = if let Some(title) = title {
        let label = format!(" {} ", sanitize_inline(title));
        let label_w = label.width();
        let right = inner.saturating_add(2).saturating_sub(label_w + 1);
        format!("╭─{label}{}╮", "─".repeat(right))
    } else {
        format!("╭{}╮", "─".repeat(inner + 2))
    };

    let _ = execute!(
        out,
        Print(&pad),
        SetForegroundColor(theme.muted),
        Print(&top_rule),
        ResetColor,
        Print("\n")
    );
    for raw in lines {
        for line in wrap_text(&clean_multiline(raw), inner) {
            let used = line.width();
            let trail = " ".repeat(inner.saturating_sub(used));
            let _ = execute!(
                out,
                Print(&pad),
                SetForegroundColor(theme.muted),
                Print("│ "),
                SetForegroundColor(tone.color(&theme)),
                Print(&line),
                Print(&trail),
                SetForegroundColor(theme.muted),
                Print(" │"),
                ResetColor,
                Print("\n")
            );
        }
    }
    let _ = execute!(
        out,
        Print(&pad),
        SetForegroundColor(theme.muted),
        Print(format!("╰{}╯", "─".repeat(inner + 2))),
        ResetColor,
        Print("\n")
    );
}

/// Render a rounded box table aligned to the active Omarchy column.
pub(super) fn table(headers: &[&str], rows: &[Vec<Cell>]) {
    let theme = Theme::load();
    let layout = Layout::measure();
    let rendered = format_table_lines(headers, rows, layout.width);
    let pad = layout.pad();
    let mut out = io::stdout();

    for line in rendered {
        let _ = execute!(out, Print(&pad));
        for segment in line {
            match segment {
                Segment::Border(text) => {
                    let _ = execute!(out, SetForegroundColor(theme.muted), Print(text), ResetColor);
                }
                Segment::Header(text) => {
                    let _ = execute!(
                        out,
                        SetForegroundColor(theme.bright),
                        SetAttribute(Attribute::Bold),
                        Print(text),
                        SetAttribute(Attribute::Reset),
                        ResetColor
                    );
                }
                Segment::Data(text, tone) => {
                    let _ = execute!(out, SetForegroundColor(tone.color(&theme)), Print(text), ResetColor);
                }
            }
        }
        println!();
    }
}

/// Render a 2-column key/value summary table (no header row clutter).
pub(super) fn kv_table(rows: &[(&str, String, Tone)]) {
    let cell_rows: Vec<Vec<Cell>> = rows
        .iter()
        .map(|(k, v, tone)| vec![Cell::styled(*k, Tone::Muted), Cell::styled(v.clone(), *tone)])
        .collect();
    table(&["Setting", "Value"], &cell_rows);
}

/// Run an async task while displaying a clean Omarchy-styled Braille spinner.
pub(super) async fn spin<F, T>(label: &str, fut: F) -> T
where
    F: Future<Output = T>,
{
    let theme = Theme::load();
    let layout = Layout::measure();
    let pad = layout.pad();
    let clean_label = fit_width(&sanitize_inline(label), layout.width.saturating_sub(3));

    let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let stop_flag = std::sync::Arc::clone(&stop);
    let ticker = tokio::spawn(async move {
        let mut idx = 0usize;
        let mut out = io::stdout();
        while !stop_flag.load(std::sync::atomic::Ordering::Relaxed) {
            let frame = SPINNER_FRAMES[idx % SPINNER_FRAMES.len()];
            let _ = execute!(
                out,
                Print("\r"),
                Print(&pad),
                SetForegroundColor(theme.accent),
                Print(frame),
                Print(" "),
                SetForegroundColor(theme.fg),
                Print(&clean_label),
                ResetColor,
                Clear(ClearType::UntilNewLine)
            );
            let _ = out.flush();
            idx = idx.wrapping_add(1);
            tokio::time::sleep(Duration::from_millis(80)).await;
        }
        let _ = execute!(out, Print("\r"), Clear(ClearType::UntilNewLine));
        let _ = out.flush();
    });

    let output = fut.await;
    stop.store(true, std::sync::atomic::Ordering::Relaxed);
    let _ = ticker.await;
    output
}

/// Present a single-select menu with full Vim navigation (or numbered fallback when non-interactive).
pub(super) fn choose<T: Clone>(header: &str, items: &[Choice<T>], default_idx: Option<usize>) -> UiResult<T> {
    if items.is_empty() {
        return Err(Abort::Error("No options available.".into()));
    }
    if is_interactive_tty() {
        let idx = interactive_choose(header, items, default_idx)?;
        return items.get(idx).map(|c| c.value.clone()).ok_or(Abort::Back);
    }

    // Portable fallback when stdin/stdout is not a TTY.
    let layout = Layout::measure();
    let pad = layout.pad();
    println!("{pad}{}", sanitize_inline(header));
    for (idx, item) in items.iter().enumerate() {
        let marker = if default_idx == Some(idx) { "*" } else { " " };
        println!("{pad}  [{:>2}]{marker} {}", idx + 1, item.label);
    }
    loop {
        let prompt = match default_idx {
            Some(idx) => format!("Choose [1-{}, Enter for {}]", items.len(), idx + 1),
            None => format!("Choose [1-{}]", items.len()),
        };
        let typed = fallback_ask(&prompt)?;
        if typed.is_empty()
            && let Some(idx) = default_idx
        {
            return Ok(items[idx].value.clone());
        }
        if let Some(choice) = typed
            .parse::<usize>()
            .ok()
            .and_then(|n| n.checked_sub(1))
            .and_then(|idx| items.get(idx))
        {
            return Ok(choice.value.clone());
        }
        notice(Tone::Warn, "Choose one of the listed numbers.");
    }
}

/// Present a multi-select checkbox list with full Vim navigation (or y/n fallback when non-interactive).
pub(super) fn choose_many<T: Clone>(header: &str, items: &[Choice<T>], selected: &[usize]) -> UiResult<Vec<T>> {
    if items.is_empty() {
        return Ok(Vec::new());
    }
    if is_interactive_tty() {
        let indices = interactive_choose_many(header, items, selected)?;
        return Ok(indices
            .into_iter()
            .filter_map(|idx| items.get(idx).map(|item| item.value.clone()))
            .collect());
    }

    // Portable fallback: sequential yes/no prompts.
    let mut chosen = Vec::new();
    for (idx, item) in items.iter().enumerate() {
        let is_selected = selected.contains(&idx);
        if confirm(&item.label, is_selected, "Yes", "No")? {
            chosen.push(item.value.clone());
        }
    }
    Ok(chosen)
}

/// Present a single-line text input via `gum input` (or fallback readline).
pub(super) fn input(label: &str, placeholder: &str, initial: &str, can_clear: bool) -> UiResult<String> {
    if has_gum() {
        let layout = Layout::measure();
        let prompt = format!("{}> ", sanitize_inline(label));
        let input_width = layout.width.saturating_sub(prompt.width()).max(18);
        let mut cmd = gum_command("input");
        cmd.arg("--no-show-help")
            .arg("--char-limit=0")
            .arg(format!("--width={input_width}"))
            .arg(format!("--padding={}", layout.gum_padding()))
            .arg(format!("--prompt={prompt}"))
            .arg(format!("--placeholder={}", sanitize_inline(placeholder)));
        if !initial.is_empty() {
            cmd.arg(format!("--value={initial}"));
        }
        let value = run_gum_interactive(cmd)?;
        return Ok(value.trim().to_owned());
    }

    let prompt = if initial.is_empty() {
        label.to_string()
    } else {
        let clear = if can_clear { ", - to clear" } else { "" };
        format!("{label} [{}{clear}]", sanitize_inline(initial))
    };
    match fallback_ask(&prompt)?.as_str() {
        "" => Ok(initial.to_string()),
        "-" if can_clear => Ok(String::new()),
        typed => Ok(typed.to_string()),
    }
}

/// Present a masked secret/password input via `gum input --password` (or `rpassword` fallback).
pub(super) fn password(label: &str, placeholder: &str) -> UiResult<String> {
    if has_gum() {
        let layout = Layout::measure();
        let prompt = format!("{}> ", sanitize_inline(label));
        let input_width = layout.width.saturating_sub(prompt.width()).max(18);
        let mut cmd = gum_command("input");
        cmd.arg("--no-show-help")
            .arg("--password")
            .arg("--char-limit=0")
            .arg(format!("--width={input_width}"))
            .arg(format!("--padding={}", layout.gum_padding()))
            .arg(format!("--prompt={prompt}"))
            .arg(format!("--placeholder={}", sanitize_inline(placeholder)));
        let value = run_gum_interactive(cmd)?;
        return Ok(value.trim().to_owned());
    }

    let layout = Layout::measure();
    rpassword::prompt_password(format!("{}{label} > ", layout.pad())).map_err(Abort::from)
}

/// Present a yes/no confirmation with Vim bindings (`h`/`l`, `y`/`n`, `Enter`, `q`/`Esc`).
pub(super) fn confirm(prompt: &str, default: bool, affirmative: &str, negative: &str) -> UiResult<bool> {
    if is_interactive_tty() {
        return interactive_confirm(prompt, default, affirmative, negative);
    }

    let choices = if default { "Y/n" } else { "y/N" };
    loop {
        match fallback_ask(&format!("{prompt} [{choices}]"))?
            .to_ascii_lowercase()
            .as_str()
        {
            "y" | "yes" => return Ok(true),
            "n" | "no" => return Ok(false),
            "" => return Ok(default),
            _ => notice(Tone::Warn, "Enter yes or no."),
        }
    }
}

/// Present a multi-line text editor via `$VISUAL`/`$EDITOR`/`nvim` (or `.`-terminated paste fallback).
pub(super) fn write_text(header: &str, placeholder: &str) -> UiResult<String> {
    write_text_initial(header, placeholder, "")
}

/// Present a multi-line text editor pre-filled with `initial`.
/// Opens `$VISUAL`/`$EDITOR`/`nvim` on interactive terminals, falling back to `.`-terminated stdin
/// when non-interactive or if no editor can be launched.
pub(super) fn write_text_initial(header: &str, _placeholder: &str, initial: &str) -> UiResult<String> {
    if is_interactive_tty() {
        match edit_in_editor(initial, ".txt") {
            Ok(edited) => return Ok(edited),
            Err(Abort::Back) => return Err(Abort::Back),
            Err(Abort::Later) => return Err(Abort::Later),
            Err(Abort::Error(_)) => {}
        }
    }

    if !initial.is_empty() {
        card(Some("Current text"), &initial.lines().map(ToOwned::to_owned).collect::<Vec<_>>(), Tone::Muted);
    }
    paragraph(&format!("{header} Enter a line containing only . to finish."), Tone::Muted);
    let mut text = String::new();
    loop {
        let value = fallback_line()?;
        if value.trim() == "." {
            return Ok(text);
        }
        text.push_str(&value);
    }
}

/// Edit text in the user's preferred terminal editor (`preferred`, else `$VISUAL`, `$EDITOR`,
/// `nvim`, `nano`, or `vi`).
pub(super) fn edit_in_editor(initial: &str, suffix: &str) -> UiResult<String> {
    edit_in_editor_with(initial, suffix, None)
}

/// Edit text in an explicit editor command when provided, falling back to `default_preferred_editor`.
pub(super) fn edit_in_editor_with(initial: &str, suffix: &str, preferred: Option<&str>) -> UiResult<String> {
    let mut temp = tempfile::Builder::new()
        .prefix("jobfinder-")
        .suffix(suffix)
        .tempfile()?;
    temp.write_all(initial.as_bytes())?;
    temp.flush()?;
    let path = temp.path().to_path_buf();

    let editor = preferred
        .map(str::trim)
        .filter(|v| !v.is_empty())
        .map(String::from)
        .unwrap_or_else(jobfinder::preferences::default_preferred_editor);
    let (program, args) = jobfinder::preferences::split_editor_command(&editor);

    let status = Command::new(program)
        .args(&args)
        .arg(&path)
        .stdin(Stdio::inherit())
        .stdout(Stdio::inherit())
        .stderr(Stdio::inherit())
        .status();
    let status = match status {
        Ok(s) => s,
        Err(_) if program != "vi" && !cfg!(windows) => Command::new("vi")
            .arg(&path)
            .stdin(Stdio::inherit())
            .stdout(Stdio::inherit())
            .stderr(Stdio::inherit())
            .status()?,
        Err(err) => return Err(Abort::Error(format!("Could not open editor '{program}': {err}"))),
    };
    if !status.success() {
        return Err(Abort::Back);
    }
    let updated = std::fs::read_to_string(&path)?;
    Ok(updated)
}

/// Open a URL (job post, mailto:, edge://extensions, etc.) in the default browser or handler.
pub(super) fn open_in_browser(url: &str) -> Result<(), String> {
    webbrowser::open(url).map_err(|e| format!("Couldn't open the browser ({e}). Open {url} yourself."))
}

/// Keep the entire pairing code visible until dismissed, even on a short terminal.
pub(super) fn show_pairing_qr(content: &str) -> UiResult<()> {
    use qrcode::{QrCode, render::unicode::Dense1x2};

    let Ok(code) = QrCode::new(content) else {
        return Ok(());
    };
    let qr = code.render::<Dense1x2>().module_dimensions(1, 1).build();
    let (cols, rows) = terminal::size()?;
    if code.width() + 8 >= usize::from(cols) || qr.lines().count() > usize::from(rows) {
        return Ok(()); // The devices menu also shows the link and offers Copy.
    }
    let _raw = RawGuard::enter()?;
    let mut out = io::stdout();
    execute!(
        out,
        Clear(ClearType::All),
        SetForegroundColor(Color::Black),
        SetBackgroundColor(Color::White)
    )?;
    for (row, line) in qr.lines().enumerate() {
        queue!(out, MoveTo(0, row as u16), Print(line))?;
    }
    execute!(out, ResetColor)?;
    if qr.lines().count() < usize::from(rows) {
        execute!(
            out,
            MoveTo(0, qr.lines().count() as u16),
            Print("Scan to pair · Esc to return")
        )?;
    }
    loop {
        if let Event::Key(key) = event::read()?
            && key.kind == KeyEventKind::Press
        {
            return Ok(());
        }
    }
}

/// Present an interactive Vim-driven file or directory browser (or path input when non-interactive).
pub(super) fn pick_file(header: &str, start_dir: &Path, dirs_only: bool) -> UiResult<PathBuf> {
    let base = if start_dir.is_dir() {
        start_dir.to_path_buf()
    } else {
        dirs::home_dir().unwrap_or_else(|| PathBuf::from("."))
    };

    if is_interactive_tty() {
        return interactive_pick_file(header, &base, dirs_only);
    }

    let typed = input(header, &base.display().to_string(), "", false)?;
    if typed.is_empty() {
        return Err(Abort::Back);
    }
    Ok(PathBuf::from(typed))
}

/// Show text in a full-screen Vim/less pager when interactive, otherwise in a styled card.
pub(super) fn pager(title: &str, content: &str) -> UiResult<()> {
    let cleaned = clean_multiline(content);
    if is_interactive_tty() {
        return interactive_pager(title, &cleaned, content);
    }

    let lines: Vec<String> = cleaned.lines().map(ToOwned::to_owned).collect();
    card(Some(title), &lines, Tone::Normal);
    let _ = pause("Press Enter to continue");
    Ok(())
}

/// Pause until the user dismisses with Enter, Space, `q`, `Esc`, `h`, or `l`.
pub(super) fn pause(message: &str) -> UiResult<()> {
    let layout = Layout::measure();
    let theme = Theme::load();
    let mut out = io::stdout();
    let label = if is_interactive_tty() {
        let base = sanitize_inline(message);
        if base.contains("Esc") || base.contains('q') {
            base
        } else {
            format!("{base} (Enter / Space / q / Esc)")
        }
    } else {
        sanitize_inline(message)
    };
    let _ = execute!(
        out,
        Print("\n"),
        Print(layout.pad()),
        SetForegroundColor(theme.muted),
        Print(fit_width(&label, layout.width)),
        ResetColor,
        Print(" ")
    );
    let _ = out.flush();

    if is_interactive_tty() {
        let _raw = RawGuard::enter()?;
        let _wallpaper = WallpaperFooterGuard::enter(1);
        loop {
            let Some(key) = read_key_press()? else {
                continue;
            };
            if key.code == KeyCode::Char('c') && key.modifiers.contains(KeyModifiers::CONTROL) {
                return Err(Abort::Later);
            }
            match key.code {
                KeyCode::Enter
                | KeyCode::Esc
                | KeyCode::Char(' ' | 'q' | 'h' | 'l')
                | KeyCode::Left
                | KeyCode::Right => return Ok(()),
                _ => {}
            }
        }
    }

    let _ = fallback_line()?;
    Ok(())
}

/// Sanitize a single-line display string (strip control chars, flatten newlines/tabs).
pub(super) fn sanitize_inline(value: &str) -> String {
    value
        .chars()
        .map(|ch| match ch {
            '\n' | '\r' | '\t' => ' ',
            other => other,
        })
        .filter(|ch| !ch.is_control())
        .collect()
}

/// Sanitize multi-line display text, preserving newlines and tabs.
pub(super) fn clean_multiline(value: &str) -> String {
    value
        .chars()
        .filter(|ch| !ch.is_control() || matches!(ch, '\n' | '\t'))
        .collect()
}

/// Truncate text to fit within `max_width` terminal columns (adding `…` if truncated).
pub(super) fn fit_width(text: &str, max_width: usize) -> String {
    if max_width == 0 {
        return String::new();
    }
    let clean = sanitize_inline(text);
    if clean.width() <= max_width {
        return clean;
    }
    if max_width == 1 {
        return "…".into();
    }
    let mut room = max_width - 1;
    let mut out = String::new();
    for ch in clean.chars() {
        let w = ch.width().unwrap_or(0);
        if w > room {
            break;
        }
        room -= w;
        out.push(ch);
    }
    out.push('…');
    out
}

fn gum_command(subcommand: &str) -> Command {
    let mut cmd = Command::new("gum");
    cmd.arg(subcommand);
    // Match Omarchy's `setup-form.sh`: ensure gum uses truecolor rather than falling back to 16-color.
    if std::env::var_os("COLORTERM").is_none() {
        cmd.env("COLORTERM", "truecolor");
    }
    cmd
}

fn run_gum_interactive(mut cmd: Command) -> UiResult<String> {
    let _wallpaper = WallpaperFooterGuard::enter(3);
    let output = cmd
        .stdin(Stdio::inherit())
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .output()?;
    decode_gum_output(output)
}

fn decode_gum_output(output: std::process::Output) -> UiResult<String> {
    match output.status.code() {
        Some(0) => {
            let text = String::from_utf8_lossy(&output.stdout);
            Ok(text.trim_end_matches(['\r', '\n']).to_owned())
        }
        Some(1) => Err(Abort::Back),
        Some(130) => Err(Abort::Later),
        other => Err(Abort::Error(format!("gum exited with status {other:?}."))),
    }
}

fn fallback_ask(prompt: &str) -> UiResult<String> {
    let layout = Layout::measure();
    let theme = Theme::load();
    let mut out = io::stdout();
    let _ = execute!(
        out,
        Print(layout.pad()),
        SetForegroundColor(theme.accent),
        Print(sanitize_inline(prompt)),
        Print(" > "),
        ResetColor
    );
    out.flush()?;
    fallback_line().map(|value| value.trim().to_owned())
}

fn fallback_line() -> UiResult<String> {
    let mut value = String::new();
    if io::stdin().read_line(&mut value)? == 0 {
        return Err(Abort::Later);
    }
    match value.trim() {
        ":back" => Err(Abort::Back),
        ":later" => Err(Abort::Later),
        _ => Ok(value),
    }
}

pub(super) fn is_interactive_tty() -> bool {
    io::stdin().is_terminal() && io::stdout().is_terminal()
}

struct RawGuard;

impl RawGuard {
    fn enter() -> io::Result<Self> {
        terminal::enable_raw_mode()?;
        let mut out = io::stdout();
        execute!(out, Hide)?;
        Ok(Self)
    }
}

impl Drop for RawGuard {
    fn drop(&mut self) {
        let mut out = io::stdout();
        let _ = execute!(out, Show);
        let _ = terminal::disable_raw_mode();
    }
}

struct AltScreenGuard;

impl AltScreenGuard {
    fn enter() -> io::Result<Self> {
        terminal::enable_raw_mode()?;
        let mut out = io::stdout();
        execute!(out, EnterAlternateScreen, Hide)?;
        Ok(Self)
    }
}

impl Drop for AltScreenGuard {
    fn drop(&mut self) {
        let mut out = io::stdout();
        let _ = execute!(out, Show, LeaveAlternateScreen);
        let _ = terminal::disable_raw_mode();
    }
}

/// Temporarily paints the retrowave braille footer at the bottom of the terminal for prompts
/// that don't own a full-screen redraw loop (like `gum input` or `pause`), clearing it on drop.
struct WallpaperFooterGuard {
    wave_top: u16,
}

impl WallpaperFooterGuard {
    fn enter(min_rows_below: usize) -> Option<Self> {
        if !is_interactive_tty() || !sunset::Artwork::Wallpaper.enabled() {
            return None;
        }
        let layout = Layout::measure();
        if layout.cols < 80 {
            return None;
        }
        let was_raw = terminal::is_raw_mode_enabled().unwrap_or(false);
        if !was_raw && terminal::enable_raw_mode().is_err() {
            return None;
        }
        let pos = cursor::position().ok();
        if !was_raw {
            let _ = terminal::disable_raw_mode();
        }
        let (cx, cy) = pos?;
        let panel_rows = usize::from(cy) + min_rows_below;
        if panel_rows + sunset::WAVE_ROWS > usize::from(layout.rows) {
            return None;
        }
        let mut out = io::stdout();
        if sunset::wallpaper(&mut out, layout, panel_rows).is_err() {
            return None;
        }
        let _ = queue!(out, MoveTo(cx, cy));
        let _ = out.flush();
        Some(Self {
            wave_top: layout.rows - sunset::WAVE_ROWS as u16,
        })
    }
}

impl Drop for WallpaperFooterGuard {
    fn drop(&mut self) {
        let mut out = io::stdout();
        let _ = execute!(
            out,
            SavePosition,
            MoveTo(0, self.wave_top),
            Clear(ClearType::FromCursorDown),
            RestorePosition
        );
    }
}

/// Manages flicker-free inline redrawing below previously printed banners/tables without
/// entering the alternate screen or breaking when output scrolls near the terminal bottom.
struct InlineBlock {
    start_row: Option<usize>,
    lines_below_top: u16,
    drawn: bool,
}

impl InlineBlock {
    fn at_cursor() -> Self {
        let start_row = cursor::position().ok().map(|(_, y)| usize::from(y));
        Self {
            start_row,
            lines_below_top: 0,
            drawn: false,
        }
    }

    fn start_row(&self) -> Option<usize> {
        self.start_row
    }

    fn refresh_start_row(&mut self) {
        self.start_row = cursor::position().ok().map(|(_, y)| usize::from(y));
    }

    fn begin(&mut self, out: &mut impl Write) -> io::Result<()> {
        if self.drawn {
            if self.lines_below_top > 0 {
                queue!(out, MoveUp(self.lines_below_top))?;
            }
            queue!(out, MoveToColumn(0), Clear(ClearType::FromCursorDown))?;
        }
        Ok(())
    }

    fn finish(&mut self, out: &mut impl Write, layout: Layout, line_count: usize) -> io::Result<()> {
        if line_count > 0
            && sunset::Artwork::Wallpaper.enabled()
            && let Some(top) = self.start_row
        {
            let panel_rows = top + line_count;
            if panel_rows + sunset::WAVE_ROWS <= usize::from(layout.rows) {
                sunset::wallpaper(out, layout, panel_rows)?;
                queue!(out, MoveTo(0, (top + line_count - 1) as u16))?;
            }
        }
        out.flush()?;
        self.lines_below_top = line_count.saturating_sub(1) as u16;
        self.drawn = line_count > 0;
        Ok(())
    }

    fn clear(&mut self, out: &mut impl Write) -> io::Result<()> {
        if self.drawn {
            if self.lines_below_top > 0 {
                queue!(out, MoveUp(self.lines_below_top))?;
            }
            queue!(out, MoveToColumn(0), Clear(ClearType::FromCursorDown))?;
            out.flush()?;
            self.drawn = false;
            self.lines_below_top = 0;
        }
        Ok(())
    }
}

/// Reads the next key press/repeat, or returns `Ok(None)` when the terminal was resized.
fn read_key_press() -> io::Result<Option<KeyEvent>> {
    loop {
        match event::read()? {
            Event::Key(ev) if matches!(ev.kind, KeyEventKind::Press | KeyEventKind::Repeat) => {
                return Ok(Some(ev));
            }
            Event::Resize(_, _) => return Ok(None),
            _ => {}
        }
    }
}

#[derive(Default)]
struct SearchBar {
    editing: bool,
    query: String,
    saved_query: String,
    saved_pos: usize,
}

enum SearchKey {
    Updated,
    Confirmed,
    Cancelled(usize),
    AbortLater,
}

impl SearchBar {
    fn open(&mut self, current_pos: usize) {
        self.saved_query = self.query.clone();
        self.saved_pos = current_pos;
        self.query.clear();
        self.editing = true;
    }

    fn handle_key(&mut self, key: KeyEvent) -> SearchKey {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        if ctrl && key.code == KeyCode::Char('c') {
            return SearchKey::AbortLater;
        }
        match key.code {
            KeyCode::Esc => {
                self.editing = false;
                self.query = std::mem::take(&mut self.saved_query);
                SearchKey::Cancelled(self.saved_pos)
            }
            KeyCode::Enter => {
                self.editing = false;
                SearchKey::Confirmed
            }
            KeyCode::Backspace => {
                self.query.pop();
                SearchKey::Updated
            }
            KeyCode::Char('u') if ctrl => {
                self.query.clear();
                SearchKey::Updated
            }
            KeyCode::Char('w') if ctrl => {
                let trimmed = self.query.trim_end().len();
                self.query.truncate(trimmed);
                while self.query.chars().last().is_some_and(|ch| !ch.is_whitespace()) {
                    self.query.pop();
                }
                SearchKey::Updated
            }
            KeyCode::Char(ch) if !ctrl && !key.modifiers.contains(KeyModifiers::ALT) => {
                self.query.push(ch);
                SearchKey::Updated
            }
            _ => SearchKey::Updated,
        }
    }

    fn matches(&self, text: &str) -> bool {
        let needle = self.query.trim();
        !needle.is_empty() && text.to_lowercase().contains(&needle.to_lowercase())
    }
}

fn inline_content_width(layout: &Layout) -> usize {
    let available = usize::from(layout.cols).saturating_sub(layout.indent + 1);
    layout.width.min(available).max(16)
}

#[cfg_attr(not(test), allow(dead_code))]
fn inline_list_height(layout: &Layout, total_items: usize) -> usize {
    inline_list_height_at(layout, total_items, None, false)
}

fn inline_list_height_at(
    layout: &Layout,
    total_items: usize,
    start_row: Option<usize>,
    reserve_wallpaper: bool,
) -> usize {
    let rows = usize::from(layout.rows);
    let available = match start_row {
        Some(y) if y < rows => rows - y,
        _ => rows,
    };
    let wave = if reserve_wallpaper && layout.cols >= 80 && available >= sunset::WAVE_ROWS + 5 {
        sunset::WAVE_ROWS
    } else {
        0
    };
    let chrome = if start_row.is_some() { 2 } else { 5 };
    let max_rows = available.saturating_sub(chrome + wave).max(3);
    total_items.clamp(1, max_rows)
}

fn is_allowed_shortcut(ch: char) -> bool {
    ch.is_ascii_alphabetic()
        && !matches!(
            ch,
            'g' | 'h' | 'j' | 'k' | 'l' | 'n' | 'q' | 'G' | 'H' | 'L' | 'M' | 'N'
        )
}

fn is_back_choice(label: &str) -> bool {
    let stripped = label.trim_start_matches(['←', ' ']);
    stripped.starts_with("Back") || stripped.starts_with("Cancel")
}

/// Assigns conflict-free 1-letter mnemonic shortcuts to `choose` items while preserving all Vim
/// navigation keys (`j`/`k`/`h`/`l`/`g`/`G`/`H`/`M`/`L`/`n`/`N`/`q`/`/`).
fn assign_menu_shortcuts<T>(items: &[Choice<T>]) -> Vec<Option<char>> {
    fn take(assigned: &mut [Option<char>], used: &mut [bool; 128], idx: usize, ch: char) -> bool {
        let code = ch as usize;
        if code < 128 && is_allowed_shortcut(ch) && !used[code] {
            used[code] = true;
            assigned[idx] = Some(ch);
            true
        } else {
            false
        }
    }

    let mut assigned = vec![None; items.len()];
    let mut used = [false; 128];

    // Pass 0: honor explicit caller-provided shortcuts.
    for (idx, item) in items.iter().enumerate() {
        if let Some(ch) = item.shortcut {
            take(&mut assigned, &mut used, idx, ch);
        }
    }

    let words: Vec<Vec<&str>> = items
        .iter()
        .map(|item| {
            item.label
                .split(|c: char| !c.is_ascii_alphabetic())
                .filter(|w| !w.is_empty())
                .collect()
        })
        .collect();

    // Pass 1: first letter of the first word (lowercase).
    for (idx, item) in items.iter().enumerate() {
        if assigned[idx].is_some() || is_back_choice(&item.label) {
            continue;
        }
        if let Some(first) = words[idx].first().and_then(|w| w.chars().next()) {
            take(&mut assigned, &mut used, idx, first.to_ascii_lowercase());
        }
    }

    // Pass 2: first letter of subsequent words (lowercase).
    for (idx, item) in items.iter().enumerate() {
        if assigned[idx].is_some() || is_back_choice(&item.label) {
            continue;
        }
        for word in words[idx].iter().skip(1) {
            if let Some(ch) = word.chars().next()
                && take(&mut assigned, &mut used, idx, ch.to_ascii_lowercase())
            {
                break;
            }
        }
    }

    // Pass 3: any letter in the label (lowercase).
    for (idx, item) in items.iter().enumerate() {
        if assigned[idx].is_some() || is_back_choice(&item.label) {
            continue;
        }
        for ch in item.label.chars() {
            if take(&mut assigned, &mut used, idx, ch.to_ascii_lowercase()) {
                break;
            }
        }
    }

    // Pass 4: uppercase word initials.
    for (idx, item) in items.iter().enumerate() {
        if assigned[idx].is_some() || is_back_choice(&item.label) {
            continue;
        }
        for word in &words[idx] {
            if let Some(ch) = word.chars().next()
                && take(&mut assigned, &mut used, idx, ch.to_ascii_uppercase())
            {
                break;
            }
        }
    }

    // Pass 5: any remaining free lowercase, then uppercase letter.
    for (idx, item) in items.iter().enumerate() {
        if assigned[idx].is_some() || is_back_choice(&item.label) {
            continue;
        }
        let mut found = false;
        for ch in ('a'..='z').chain('A'..='Z') {
            if take(&mut assigned, &mut used, idx, ch) {
                found = true;
                break;
            }
        }
        if !found {
            break;
        }
    }

    assigned
}

fn interactive_choose<T>(header: &str, items: &[Choice<T>], default_idx: Option<usize>) -> UiResult<usize> {
    let _raw = RawGuard::enter()?;
    let mut out = io::stdout();
    let mut block = InlineBlock::at_cursor();
    let mut selected = default_idx.filter(|&i| i < items.len()).unwrap_or(0);
    let mut offset = 0usize;
    let mut motion = MotionState::default();
    let mut search = SearchBar::default();
    let mut status_msg = String::new();
    let clean_header = sanitize_inline(header);
    let shortcuts = assign_menu_shortcuts(items);
    let has_shortcuts = shortcuts.iter().any(Option::is_some);

    loop {
        let theme = Theme::load();
        let layout = Layout::measure();
        let pad = layout.pad();
        let width = inline_content_width(&layout);
        let visible = inline_list_height_at(
            &layout,
            items.len(),
            block.start_row(),
            sunset::Artwork::Wallpaper.enabled(),
        );
        vim::sync_viewport(&mut selected, &mut offset, items.len(), visible);

        block.begin(&mut out)?;
        let mut lines_drawn = 0usize;

        // Header line
        let mut header_text = clean_header.clone();
        if items.len() > visible {
            header_text.push_str(&format!(" ({}/{})", selected + 1, items.len()));
        }
        if !search.editing && !search.query.trim().is_empty() {
            header_text.push_str(&format!("  /{}", search.query.trim()));
        }
        queue!(
            out,
            Print(&pad),
            SetForegroundColor(theme.accent),
            SetAttribute(Attribute::Bold),
            Print(fit_width(&header_text, width)),
            SetAttribute(Attribute::Reset),
            ResetColor
        )?;
        lines_drawn += 1;

        // List rows
        let key_cols = if has_shortcuts { 4 } else { 0 };
        let label_budget = width.saturating_sub(2 + key_cols).max(1);
        for (idx, item) in items.iter().enumerate().skip(offset).take(visible) {
            let is_selected = idx == selected;
            let is_match = search.matches(&item.label);
            let fitted = fit_width(&item.label, label_budget);
            let trail = " ".repeat(label_budget.saturating_sub(fitted.width()));
            let badge = shortcuts[idx].map(|ch| format!("[{ch}] "));
            queue!(out, Print("\r\n"), Print(&pad))?;
            if is_selected {
                queue!(
                    out,
                    SetBackgroundColor(theme.selection_bg),
                    SetForegroundColor(theme.accent),
                    Print("▸ ")
                )?;
                if let Some(badge) = &badge {
                    queue!(
                        out,
                        SetForegroundColor(theme.accent),
                        SetAttribute(Attribute::Bold),
                        Print(badge)
                    )?;
                } else if has_shortcuts {
                    queue!(out, Print("    "))?;
                }
                queue!(
                    out,
                    SetForegroundColor(if is_match { theme.yellow } else { theme.bright }),
                    SetAttribute(Attribute::Bold),
                    Print(&fitted),
                    Print(&trail),
                    SetAttribute(Attribute::Reset),
                    ResetColor
                )?;
            } else {
                queue!(out, Print("  "))?;
                if let Some(badge) = &badge {
                    queue!(
                        out,
                        SetForegroundColor(theme.accent),
                        SetAttribute(Attribute::Bold),
                        Print(badge),
                        SetAttribute(Attribute::Reset)
                    )?;
                } else if has_shortcuts {
                    queue!(out, Print("    "))?;
                }
                queue!(
                    out,
                    SetForegroundColor(if is_match { theme.yellow } else { theme.fg }),
                    Print(&fitted),
                    ResetColor
                )?;
            }
            lines_drawn += 1;
        }

        // Footer line (search bar, status, or Vim hint)
        queue!(out, Print("\r\n"), Print(&pad))?;
        if search.editing {
            let bar = format!("/{}▏  (Enter confirm · Esc cancel)", search.query);
            queue!(
                out,
                SetForegroundColor(theme.accent),
                Print(fit_width(&bar, width)),
                ResetColor
            )?;
        } else if !status_msg.is_empty() {
            queue!(
                out,
                SetForegroundColor(theme.yellow),
                Print(fit_width(&status_msg, width)),
                ResetColor
            )?;
        } else {
            let cmd = motion.showcmd();
            let hint = if cmd.is_empty() {
                if has_shortcuts {
                    "j/k move · [key] select · l/Enter select · h/q/Esc back · gg/G · / search".to_string()
                } else {
                    "j/k move · l/Enter select · h/q/Esc back · gg/G · / search".to_string()
                }
            } else {
                format!("[{cmd}]  j/k move · gg/G · Esc cancel")
            };
            queue!(
                out,
                SetForegroundColor(theme.muted),
                Print(fit_width(&hint, width)),
                ResetColor
            )?;
        }
        lines_drawn += 1;
        block.finish(&mut out, layout, lines_drawn)?;

        let Some(key) = read_key_press()? else {
            block.clear(&mut out)?;
            block.refresh_start_row();
            continue;
        };
        status_msg.clear();

        if search.editing {
            match search.handle_key(key) {
                SearchKey::AbortLater => {
                    block.clear(&mut out)?;
                    return Err(Abort::Later);
                }
                SearchKey::Cancelled(pos) => {
                    selected = pos.min(items.len().saturating_sub(1));
                }
                SearchKey::Confirmed => {
                    if !search.query.trim().is_empty()
                        && vim::find_match_index(
                            |i| items[i].label.as_str(),
                            items.len(),
                            selected,
                            &search.query,
                            true,
                            true,
                        )
                        .is_none()
                    {
                        status_msg = format!("Pattern not found: {}", search.query.trim());
                    }
                }
                SearchKey::Updated => {
                    if let Some(found) = vim::find_match_index(
                        |i| items[i].label.as_str(),
                        items.len(),
                        search.saved_pos,
                        &search.query,
                        true,
                        true,
                    ) {
                        selected = found;
                    }
                }
            }
            continue;
        }

        if key.code == KeyCode::Char('c') && key.modifiers.contains(KeyModifiers::CONTROL) {
            block.clear(&mut out)?;
            return Err(Abort::Later);
        }
        if key.code == KeyCode::Esc && motion.is_pending() {
            motion.clear();
            continue;
        }

        match vim::apply_list_motion(
            key.code,
            key.modifiers,
            ListView {
                len: items.len(),
                offset,
                visible,
                selected,
            },
            &mut motion,
            true,
        ) {
            MotionOutcome::Moved(next) => {
                selected = next;
                continue;
            }
            MotionOutcome::Pending => continue,
            MotionOutcome::Unhandled => {}
        }

        match key.code {
            KeyCode::Enter | KeyCode::Right | KeyCode::Char('l') => {
                block.clear(&mut out)?;
                return Ok(selected);
            }
            KeyCode::Esc => {
                if !search.query.is_empty() {
                    search.query.clear();
                } else {
                    block.clear(&mut out)?;
                    return Err(Abort::Back);
                }
            }
            KeyCode::Left | KeyCode::Char('h' | 'q') => {
                block.clear(&mut out)?;
                return Err(Abort::Back);
            }
            KeyCode::Char('/') => {
                search.open(selected);
            }
            KeyCode::Char('n') if !search.query.trim().is_empty() => {
                if let Some(found) = vim::find_match_index(
                    |i| items[i].label.as_str(),
                    items.len(),
                    selected,
                    &search.query,
                    true,
                    false,
                ) {
                    selected = found;
                } else {
                    status_msg = format!("Pattern not found: {}", search.query.trim());
                }
            }
            KeyCode::Char('N') if !search.query.trim().is_empty() => {
                if let Some(found) = vim::find_match_index(
                    |i| items[i].label.as_str(),
                    items.len(),
                    selected,
                    &search.query,
                    false,
                    false,
                ) {
                    selected = found;
                } else {
                    status_msg = format!("Pattern not found: {}", search.query.trim());
                }
            }
            KeyCode::Char(ch)
                if !key.modifiers.contains(KeyModifiers::CONTROL)
                    && !key.modifiers.contains(KeyModifiers::ALT) =>
            {
                if let Some(target) = shortcuts.iter().position(|&s| s == Some(ch)) {
                    block.clear(&mut out)?;
                    return Ok(target);
                }
            }
            _ => {}
        }
    }
}

fn interactive_choose_many<T>(header: &str, items: &[Choice<T>], initial_selected: &[usize]) -> UiResult<Vec<usize>> {
    let _raw = RawGuard::enter()?;
    let mut out = io::stdout();
    let mut block = InlineBlock::at_cursor();
    let mut checked = vec![false; items.len()];
    for &idx in initial_selected {
        if let Some(slot) = checked.get_mut(idx) {
            *slot = true;
        }
    }
    let mut selected = 0usize;
    let mut offset = 0usize;
    let mut motion = MotionState::default();
    let mut search = SearchBar::default();
    let mut status_msg = String::new();
    let clean_header = sanitize_inline(header);

    loop {
        let theme = Theme::load();
        let layout = Layout::measure();
        let pad = layout.pad();
        let width = inline_content_width(&layout);
        let visible = inline_list_height_at(
            &layout,
            items.len(),
            block.start_row(),
            sunset::Artwork::Wallpaper.enabled(),
        );
        vim::sync_viewport(&mut selected, &mut offset, items.len(), visible);

        block.begin(&mut out)?;
        let mut lines_drawn = 0usize;

        let checked_count = checked.iter().filter(|&&on| on).count();
        let mut header_text = format!("{clean_header} ({checked_count} selected)");
        if items.len() > visible {
            header_text.push_str(&format!(" · {}/{}", selected + 1, items.len()));
        }
        if !search.editing && !search.query.trim().is_empty() {
            header_text.push_str(&format!("  /{}", search.query.trim()));
        }
        queue!(
            out,
            Print(&pad),
            SetForegroundColor(theme.accent),
            SetAttribute(Attribute::Bold),
            Print(fit_width(&header_text, width)),
            SetAttribute(Attribute::Reset),
            ResetColor
        )?;
        lines_drawn += 1;

        let label_budget = width.saturating_sub(4).max(1);
        for (idx, item) in items.iter().enumerate().skip(offset).take(visible) {
            let is_selected = idx == selected;
            let is_checked = checked[idx];
            let is_match = search.matches(&item.label);
            let fitted = fit_width(&item.label, label_budget);
            let trail = " ".repeat(label_budget.saturating_sub(fitted.width()));
            let check_glyph = if is_checked { "✓ " } else { "○ " };
            let check_color = if is_checked { theme.green } else { theme.muted };
            queue!(out, Print("\r\n"), Print(&pad))?;
            if is_selected {
                queue!(
                    out,
                    SetBackgroundColor(theme.selection_bg),
                    SetForegroundColor(theme.accent),
                    Print("▸ "),
                    SetForegroundColor(check_color),
                    Print(check_glyph),
                    SetForegroundColor(if is_match { theme.yellow } else { theme.bright }),
                    SetAttribute(Attribute::Bold),
                    Print(&fitted),
                    Print(&trail),
                    SetAttribute(Attribute::Reset),
                    ResetColor
                )?;
            } else {
                queue!(
                    out,
                    Print("  "),
                    SetForegroundColor(check_color),
                    Print(check_glyph),
                    SetForegroundColor(if is_match {
                        theme.yellow
                    } else if is_checked {
                        theme.bright
                    } else {
                        theme.fg
                    }),
                    Print(&fitted),
                    ResetColor
                )?;
            }
            lines_drawn += 1;
        }

        queue!(out, Print("\r\n"), Print(&pad))?;
        if search.editing {
            let bar = format!("/{}▏  (Enter confirm · Esc cancel)", search.query);
            queue!(
                out,
                SetForegroundColor(theme.accent),
                Print(fit_width(&bar, width)),
                ResetColor
            )?;
        } else if !status_msg.is_empty() {
            queue!(
                out,
                SetForegroundColor(theme.yellow),
                Print(fit_width(&status_msg, width)),
                ResetColor
            )?;
        } else {
            let cmd = motion.showcmd();
            let hint = if cmd.is_empty() {
                "j/k move · Space/x/l toggle · a all · Enter confirm · h/q/Esc back".to_string()
            } else {
                format!("[{cmd}]  j/k move · gg/G · Esc cancel")
            };
            queue!(
                out,
                SetForegroundColor(theme.muted),
                Print(fit_width(&hint, width)),
                ResetColor
            )?;
        }
        lines_drawn += 1;
        block.finish(&mut out, layout, lines_drawn)?;

        let Some(key) = read_key_press()? else {
            block.clear(&mut out)?;
            block.refresh_start_row();
            continue;
        };
        status_msg.clear();

        if search.editing {
            match search.handle_key(key) {
                SearchKey::AbortLater => {
                    block.clear(&mut out)?;
                    return Err(Abort::Later);
                }
                SearchKey::Cancelled(pos) => {
                    selected = pos.min(items.len().saturating_sub(1));
                }
                SearchKey::Confirmed => {
                    if !search.query.trim().is_empty()
                        && vim::find_match_index(
                            |i| items[i].label.as_str(),
                            items.len(),
                            selected,
                            &search.query,
                            true,
                            true,
                        )
                        .is_none()
                    {
                        status_msg = format!("Pattern not found: {}", search.query.trim());
                    }
                }
                SearchKey::Updated => {
                    if let Some(found) = vim::find_match_index(
                        |i| items[i].label.as_str(),
                        items.len(),
                        search.saved_pos,
                        &search.query,
                        true,
                        true,
                    ) {
                        selected = found;
                    }
                }
            }
            continue;
        }

        if key.code == KeyCode::Char('c') && key.modifiers.contains(KeyModifiers::CONTROL) {
            block.clear(&mut out)?;
            return Err(Abort::Later);
        }
        if key.code == KeyCode::Esc && motion.is_pending() {
            motion.clear();
            continue;
        }

        match vim::apply_list_motion(
            key.code,
            key.modifiers,
            ListView {
                len: items.len(),
                offset,
                visible,
                selected,
            },
            &mut motion,
            true,
        ) {
            MotionOutcome::Moved(next) => {
                selected = next;
                continue;
            }
            MotionOutcome::Pending => continue,
            MotionOutcome::Unhandled => {}
        }

        match key.code {
            KeyCode::Char(' ' | 'x' | 'l') | KeyCode::Tab | KeyCode::Right => {
                if let Some(slot) = checked.get_mut(selected) {
                    *slot = !*slot;
                }
            }
            KeyCode::Char('a') => {
                let target = checked.iter().any(|&on| !on);
                checked.fill(target);
            }
            KeyCode::Enter => {
                block.clear(&mut out)?;
                return Ok(checked
                    .into_iter()
                    .enumerate()
                    .filter_map(|(idx, on)| on.then_some(idx))
                    .collect());
            }
            KeyCode::Esc => {
                if !search.query.is_empty() {
                    search.query.clear();
                } else {
                    block.clear(&mut out)?;
                    return Err(Abort::Back);
                }
            }
            KeyCode::Left | KeyCode::Char('h' | 'q') => {
                block.clear(&mut out)?;
                return Err(Abort::Back);
            }
            KeyCode::Char('/') => {
                search.open(selected);
            }
            KeyCode::Char('n') if !search.query.trim().is_empty() => {
                if let Some(found) = vim::find_match_index(
                    |i| items[i].label.as_str(),
                    items.len(),
                    selected,
                    &search.query,
                    true,
                    false,
                ) {
                    selected = found;
                } else {
                    status_msg = format!("Pattern not found: {}", search.query.trim());
                }
            }
            KeyCode::Char('N') if !search.query.trim().is_empty() => {
                if let Some(found) = vim::find_match_index(
                    |i| items[i].label.as_str(),
                    items.len(),
                    selected,
                    &search.query,
                    false,
                    false,
                ) {
                    selected = found;
                } else {
                    status_msg = format!("Pattern not found: {}", search.query.trim());
                }
            }
            _ => {}
        }
    }
}

fn interactive_confirm(prompt: &str, default: bool, affirmative: &str, negative: &str) -> UiResult<bool> {
    let _raw = RawGuard::enter()?;
    let mut out = io::stdout();
    let mut block = InlineBlock::at_cursor();
    let mut focused = default;
    let clean_prompt = sanitize_inline(prompt);
    let yes_label = sanitize_inline(affirmative);
    let no_label = sanitize_inline(negative);

    loop {
        let theme = Theme::load();
        let layout = Layout::measure();
        let pad = layout.pad();
        let width = inline_content_width(&layout);

        block.begin(&mut out)?;
        queue!(
            out,
            Print(&pad),
            SetForegroundColor(theme.accent),
            SetAttribute(Attribute::Bold),
            Print(fit_width(&clean_prompt, width)),
            SetAttribute(Attribute::Reset),
            ResetColor,
            Print("\r\n"),
            Print(&pad)
        )?;

        let btn_budget = width.saturating_sub(10) / 2;
        let yes_text = fit_width(&yes_label, btn_budget.max(4));
        let no_text = fit_width(&no_label, btn_budget.max(4));

        if focused {
            queue!(
                out,
                SetBackgroundColor(theme.selection_bg),
                SetForegroundColor(theme.accent),
                Print(" ▸ "),
                SetForegroundColor(theme.bright),
                SetAttribute(Attribute::Bold),
                Print(&yes_text),
                Print(" "),
                SetAttribute(Attribute::Reset),
                ResetColor,
                Print("   "),
                SetForegroundColor(theme.muted),
                Print(format!("   {no_text} ")),
                ResetColor
            )?;
        } else {
            queue!(
                out,
                SetForegroundColor(theme.muted),
                Print(format!("   {yes_text} ")),
                ResetColor,
                Print("   "),
                SetBackgroundColor(theme.selection_bg),
                SetForegroundColor(theme.accent),
                Print(" ▸ "),
                SetForegroundColor(theme.bright),
                SetAttribute(Attribute::Bold),
                Print(&no_text),
                Print(" "),
                SetAttribute(Attribute::Reset),
                ResetColor
            )?;
        }

        queue!(
            out,
            Print("\r\n"),
            Print(&pad),
            SetForegroundColor(theme.muted),
            Print(fit_width("h/l switch · y/n choose · Enter confirm · q/Esc cancel", width)),
            ResetColor
        )?;
        block.finish(&mut out, layout, 3)?;

        let Some(key) = read_key_press()? else {
            block.clear(&mut out)?;
            block.refresh_start_row();
            continue;
        };
        if key.code == KeyCode::Char('c') && key.modifiers.contains(KeyModifiers::CONTROL) {
            block.clear(&mut out)?;
            return Err(Abort::Later);
        }
        match key.code {
            KeyCode::Left | KeyCode::Char('h') => focused = true,
            KeyCode::Right | KeyCode::Char('l') => focused = false,
            KeyCode::Tab | KeyCode::Char(' ' | 'j' | 'k') | KeyCode::Up | KeyCode::Down => {
                focused = !focused;
            }
            KeyCode::Char('y' | 'Y') => {
                block.clear(&mut out)?;
                return Ok(true);
            }
            KeyCode::Char('n' | 'N') => {
                block.clear(&mut out)?;
                return Ok(false);
            }
            KeyCode::Enter => {
                block.clear(&mut out)?;
                return Ok(focused);
            }
            KeyCode::Esc | KeyCode::Char('q') => {
                block.clear(&mut out)?;
                return Err(Abort::Back);
            }
            _ => {}
        }
    }
}

#[derive(Clone)]
struct DirEntryRow {
    label: String,
    path: PathBuf,
    is_dir: bool,
    is_select_current: bool,
}

fn read_dir_entries(dir: &Path, dirs_only: bool, show_hidden: bool) -> Vec<DirEntryRow> {
    let mut dirs_list = Vec::new();
    let mut files_list = Vec::new();

    if let Ok(read) = std::fs::read_dir(dir) {
        for entry in read.flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            if !show_hidden && name.starts_with('.') {
                continue;
            }
            let path = entry.path();
            let is_dir = entry.file_type().map(|t| t.is_dir()).unwrap_or_else(|_| path.is_dir());
            if dirs_only && !is_dir {
                continue;
            }
            let row = DirEntryRow {
                label: if is_dir { format!("{name}/") } else { name },
                path,
                is_dir,
                is_select_current: false,
            };
            if is_dir {
                dirs_list.push(row);
            } else {
                files_list.push(row);
            }
        }
    }

    dirs_list.sort_by_key(|row| row.label.to_lowercase());
    files_list.sort_by_key(|row| row.label.to_lowercase());

    let mut rows = Vec::new();
    if dirs_only {
        rows.push(DirEntryRow {
            label: ".  (select this folder)".into(),
            path: dir.to_path_buf(),
            is_dir: true,
            is_select_current: true,
        });
    }
    rows.extend(dirs_list);
    rows.extend(files_list);
    rows
}

fn shorten_home(path: &Path) -> String {
    if let Some(home) = dirs::home_dir()
        && let Ok(rel) = path.strip_prefix(&home)
    {
        return if rel.as_os_str().is_empty() {
            "~".into()
        } else {
            format!("~/{}", rel.display())
        };
    }
    path.display().to_string()
}

fn interactive_pick_file(header: &str, start_dir: &Path, dirs_only: bool) -> UiResult<PathBuf> {
    let _raw = RawGuard::enter()?;
    let mut out = io::stdout();
    let mut block = InlineBlock::at_cursor();
    let mut current_dir = start_dir.to_path_buf();
    let mut show_hidden = false;
    let mut entries = read_dir_entries(&current_dir, dirs_only, show_hidden);
    let mut selected = 0usize;
    let mut offset = 0usize;
    let mut motion = MotionState::default();
    let mut search = SearchBar::default();
    let mut status_msg = String::new();
    let clean_header = sanitize_inline(header);

    loop {
        let theme = Theme::load();
        let layout = Layout::measure();
        let pad = layout.pad();
        let width = inline_content_width(&layout);
        let visible = inline_list_height_at(
            &layout,
            entries.len().max(1),
            block.start_row(),
            sunset::Artwork::Wallpaper.enabled(),
        );
        vim::sync_viewport(&mut selected, &mut offset, entries.len(), visible);

        block.begin(&mut out)?;
        let mut lines_drawn = 0usize;

        let hidden_tag = if show_hidden { " [hidden]" } else { "" };
        let header_line = format!("{clean_header} · {}{hidden_tag}", shorten_home(&current_dir));
        queue!(
            out,
            Print(&pad),
            SetForegroundColor(theme.accent),
            SetAttribute(Attribute::Bold),
            Print(fit_width(&header_line, width)),
            SetAttribute(Attribute::Reset),
            ResetColor
        )?;
        lines_drawn += 1;

        let label_budget = width.saturating_sub(2).max(1);
        if entries.is_empty() {
            queue!(
                out,
                Print("\r\n"),
                Print(&pad),
                SetForegroundColor(theme.muted),
                Print(fit_width("  (empty directory — press h for parent or . for hidden)", width)),
                ResetColor
            )?;
            lines_drawn += 1;
        } else {
            for (idx, row) in entries.iter().enumerate().skip(offset).take(visible) {
                let is_selected = idx == selected;
                let is_match = search.matches(&row.label);
                let fitted = fit_width(&row.label, label_budget);
                let trail = " ".repeat(label_budget.saturating_sub(fitted.width()));
                let row_color = if is_match {
                    theme.yellow
                } else if row.is_select_current {
                    theme.green
                } else if row.is_dir {
                    theme.accent
                } else {
                    theme.fg
                };
                queue!(out, Print("\r\n"), Print(&pad))?;
                if is_selected {
                    queue!(
                        out,
                        SetBackgroundColor(theme.selection_bg),
                        SetForegroundColor(theme.accent),
                        Print("▸ "),
                        SetForegroundColor(if is_match || row.is_select_current {
                            row_color
                        } else {
                            theme.bright
                        }),
                        SetAttribute(Attribute::Bold),
                        Print(&fitted),
                        Print(&trail),
                        SetAttribute(Attribute::Reset),
                        ResetColor
                    )?;
                } else {
                    queue!(
                        out,
                        Print("  "),
                        SetForegroundColor(row_color),
                        Print(&fitted),
                        ResetColor
                    )?;
                }
                lines_drawn += 1;
            }
        }

        queue!(out, Print("\r\n"), Print(&pad))?;
        if search.editing {
            let bar = format!("/{}▏  (Enter confirm · Esc cancel)", search.query);
            queue!(
                out,
                SetForegroundColor(theme.accent),
                Print(fit_width(&bar, width)),
                ResetColor
            )?;
        } else if !status_msg.is_empty() {
            queue!(
                out,
                SetForegroundColor(theme.yellow),
                Print(fit_width(&status_msg, width)),
                ResetColor
            )?;
        } else {
            let cmd = motion.showcmd();
            let hint = if !cmd.is_empty() {
                format!("[{cmd}]  j/k move · gg/G · Esc cancel")
            } else if dirs_only {
                "j/k move · h parent · l open · Enter select · . hidden · ~ home · q/Esc back".into()
            } else {
                "j/k move · h parent · l/Enter open/select · . hidden · ~ home · / search · q/Esc back".into()
            };
            queue!(
                out,
                SetForegroundColor(theme.muted),
                Print(fit_width(&hint, width)),
                ResetColor
            )?;
        }
        lines_drawn += 1;
        block.finish(&mut out, layout, lines_drawn)?;

        let Some(key) = read_key_press()? else {
            block.clear(&mut out)?;
            block.refresh_start_row();
            continue;
        };
        status_msg.clear();

        if search.editing {
            match search.handle_key(key) {
                SearchKey::AbortLater => {
                    block.clear(&mut out)?;
                    return Err(Abort::Later);
                }
                SearchKey::Cancelled(pos) => {
                    selected = pos.min(entries.len().saturating_sub(1));
                }
                SearchKey::Confirmed => {
                    if !search.query.trim().is_empty()
                        && vim::find_match_index(
                            |i| entries[i].label.as_str(),
                            entries.len(),
                            selected,
                            &search.query,
                            true,
                            true,
                        )
                        .is_none()
                    {
                        status_msg = format!("Pattern not found: {}", search.query.trim());
                    }
                }
                SearchKey::Updated => {
                    if let Some(found) = vim::find_match_index(
                        |i| entries[i].label.as_str(),
                        entries.len(),
                        search.saved_pos,
                        &search.query,
                        true,
                        true,
                    ) {
                        selected = found;
                    }
                }
            }
            continue;
        }

        if key.code == KeyCode::Char('c') && key.modifiers.contains(KeyModifiers::CONTROL) {
            block.clear(&mut out)?;
            return Err(Abort::Later);
        }
        if key.code == KeyCode::Esc && motion.is_pending() {
            motion.clear();
            continue;
        }

        match vim::apply_list_motion(
            key.code,
            key.modifiers,
            ListView {
                len: entries.len(),
                offset,
                visible,
                selected,
            },
            &mut motion,
            true,
        ) {
            MotionOutcome::Moved(next) => {
                selected = next;
                continue;
            }
            MotionOutcome::Pending => continue,
            MotionOutcome::Unhandled => {}
        }

        match key.code {
            KeyCode::Left | KeyCode::Backspace | KeyCode::Char('h' | '-') => {
                if let Some(parent) = current_dir.parent().map(Path::to_path_buf) {
                    let prev_dir = current_dir;
                    current_dir = parent;
                    entries = read_dir_entries(&current_dir, dirs_only, show_hidden);
                    selected = entries.iter().position(|e| e.path == prev_dir).unwrap_or(0);
                    offset = 0;
                    search.query.clear();
                }
            }
            KeyCode::Right | KeyCode::Char('l') => {
                if let Some(row) = entries.get(selected).cloned() {
                    if row.is_select_current {
                        block.clear(&mut out)?;
                        return Ok(row.path);
                    } else if row.is_dir {
                        current_dir = row.path;
                        entries = read_dir_entries(&current_dir, dirs_only, show_hidden);
                        selected = 0;
                        offset = 0;
                        search.query.clear();
                    } else if !dirs_only {
                        block.clear(&mut out)?;
                        return Ok(row.path);
                    }
                }
            }
            KeyCode::Enter => {
                if let Some(row) = entries.get(selected).cloned() {
                    if dirs_only || !row.is_dir {
                        block.clear(&mut out)?;
                        return Ok(row.path);
                    }
                    current_dir = row.path;
                    entries = read_dir_entries(&current_dir, dirs_only, show_hidden);
                    selected = 0;
                    offset = 0;
                    search.query.clear();
                } else if dirs_only {
                    block.clear(&mut out)?;
                    return Ok(current_dir);
                }
            }
            KeyCode::Char('.') => {
                let prev_path = entries.get(selected).map(|e| e.path.clone());
                show_hidden = !show_hidden;
                entries = read_dir_entries(&current_dir, dirs_only, show_hidden);
                selected = prev_path
                    .and_then(|p| entries.iter().position(|e| e.path == p))
                    .unwrap_or(0);
                offset = 0;
            }
            KeyCode::Char('~') => {
                if let Some(home) = dirs::home_dir() {
                    current_dir = home;
                    entries = read_dir_entries(&current_dir, dirs_only, show_hidden);
                    selected = 0;
                    offset = 0;
                    search.query.clear();
                }
            }
            KeyCode::Char('/') => {
                search.open(selected);
            }
            KeyCode::Char('n') if !search.query.trim().is_empty() => {
                if let Some(found) = vim::find_match_index(
                    |i| entries[i].label.as_str(),
                    entries.len(),
                    selected,
                    &search.query,
                    true,
                    false,
                ) {
                    selected = found;
                } else {
                    status_msg = format!("Pattern not found: {}", search.query.trim());
                }
            }
            KeyCode::Char('N') if !search.query.trim().is_empty() => {
                if let Some(found) = vim::find_match_index(
                    |i| entries[i].label.as_str(),
                    entries.len(),
                    selected,
                    &search.query,
                    false,
                    false,
                ) {
                    selected = found;
                } else {
                    status_msg = format!("Pattern not found: {}", search.query.trim());
                }
            }
            KeyCode::Esc => {
                if !search.query.is_empty() {
                    search.query.clear();
                } else {
                    block.clear(&mut out)?;
                    return Err(Abort::Back);
                }
            }
            KeyCode::Char('q') => {
                block.clear(&mut out)?;
                return Err(Abort::Back);
            }
            _ => {}
        }
    }
}

/// Soft-wrap text for the full-screen pager while preserving leading indentation and blank lines.
fn wrap_pager_lines(text: &str, max_width: usize) -> Vec<String> {
    let max_width = max_width.max(16);
    let mut out = Vec::new();
    for raw_line in text.split('\n') {
        let expanded = raw_line.replace('\t', "    ");
        if expanded.width() <= max_width {
            out.push(expanded);
            continue;
        }
        let mut current = String::new();
        let mut current_w = 0usize;
        for ch in expanded.chars() {
            let w = ch.width().unwrap_or(0);
            if current_w + w > max_width && !current.is_empty() {
                out.push(std::mem::take(&mut current));
                current_w = 0;
            }
            current.push(ch);
            current_w += w;
        }
        if !current.is_empty() {
            out.push(current);
        }
    }
    if out.is_empty() {
        out.push(String::new());
    }
    out
}

fn interactive_pager(title: &str, cleaned: &str, raw_for_copy: &str) -> UiResult<()> {
    let _alt = AltScreenGuard::enter()?;
    let mut out = io::stdout();
    let clean_title = sanitize_inline(title);
    let mut offset = 0usize;
    let mut motion = MotionState::default();
    let mut search = SearchBar::default();
    let mut status_msg = String::new();

    loop {
        let theme = Theme::load();
        let (cols, rows) = terminal::size().unwrap_or((80, 24));
        let layout = Layout::from_size(cols, rows);
        let wallpaper_on =
            sunset::Artwork::Wallpaper.enabled() && cols >= 80 && usize::from(rows) >= sunset::WAVE_ROWS + 8;
        let usable_rows = if wallpaper_on {
            rows.saturating_sub(sunset::WAVE_ROWS as u16)
        } else {
            rows
        };
        let cols_usize = usize::from(cols.max(24));
        let body_width = cols_usize.saturating_sub(2).max(16);
        let body_height = usize::from(usable_rows.saturating_sub(4)).max(1);
        let wrapped = wrap_pager_lines(cleaned, body_width);
        let max_offset = wrapped.len().saturating_sub(body_height);
        offset = offset.min(max_offset);

        let end_line = (offset + body_height).min(wrapped.len());
        let pct = if wrapped.is_empty() {
            100
        } else {
            (end_line * 100) / wrapped.len()
        };
        let pos_label = format!("lines {}–{}/{} ({pct}%)", offset + 1, end_line, wrapped.len());
        let title_budget = cols_usize.saturating_sub(pos_label.width() + 4).max(8);
        let fitted_title = fit_width(&clean_title, title_budget);
        let gap = " ".repeat(
            cols_usize
                .saturating_sub(2 + fitted_title.width() + pos_label.width())
                .max(1),
        );

        queue!(
            out,
            MoveTo(0, 0),
            Clear(ClearType::All),
            Print(" "),
            SetForegroundColor(theme.bright),
            SetAttribute(Attribute::Bold),
            Print(&fitted_title),
            SetAttribute(Attribute::Reset),
            Print(&gap),
            SetForegroundColor(theme.muted),
            Print(&pos_label),
            ResetColor
        )?;

        if rows > 1 {
            queue!(
                out,
                MoveTo(0, 1),
                SetForegroundColor(theme.muted),
                Print("─".repeat(cols_usize.saturating_sub(1))),
                ResetColor
            )?;
        }

        let needle_lower = search.query.trim().to_lowercase();
        for (i, line) in wrapped.iter().skip(offset).take(body_height).enumerate() {
            let row_y = (i + 2) as u16;
            queue!(out, MoveTo(1, row_y))?;
            if !needle_lower.is_empty() && line.to_lowercase().contains(&needle_lower) {
                // Highlight the matching line cleanly using Unicode-safe byte spans where possible.
                let lower = line.to_lowercase();
                if lower.len() == line.len() {
                    let mut pos = 0usize;
                    while let Some(rel) = lower[pos..].find(&needle_lower) {
                        let start = pos + rel;
                        let end = start + needle_lower.len();
                        if !line.is_char_boundary(start) || !line.is_char_boundary(end) {
                            break;
                        }
                        if start > pos {
                            queue!(out, SetForegroundColor(theme.fg), Print(&line[pos..start]))?;
                        }
                        queue!(
                            out,
                            SetBackgroundColor(theme.selection_bg),
                            SetForegroundColor(theme.yellow),
                            SetAttribute(Attribute::Bold),
                            Print(&line[start..end]),
                            SetAttribute(Attribute::Reset),
                            ResetColor
                        )?;
                        pos = end;
                    }
                    if pos < line.len() {
                        queue!(out, SetForegroundColor(theme.fg), Print(&line[pos..]), ResetColor)?;
                    }
                } else {
                    queue!(out, SetForegroundColor(theme.yellow), Print(line), ResetColor)?;
                }
            } else {
                queue!(out, SetForegroundColor(theme.fg), Print(line), ResetColor)?;
            }
        }

        if usable_rows > 2 {
            queue!(
                out,
                MoveTo(0, usable_rows - 2),
                SetForegroundColor(theme.muted),
                Print("─".repeat(cols_usize.saturating_sub(1))),
                ResetColor
            )?;
        }
        if usable_rows > 0 {
            queue!(out, MoveTo(1, usable_rows - 1))?;
            let footer_budget = cols_usize.saturating_sub(2);
            if search.editing {
                let bar = format!("/{}▏  (Enter confirm · Esc cancel)", search.query);
                queue!(
                    out,
                    SetForegroundColor(theme.accent),
                    Print(fit_width(&bar, footer_budget)),
                    ResetColor
                )?;
            } else if !status_msg.is_empty() {
                queue!(
                    out,
                    SetForegroundColor(theme.accent),
                    Print(fit_width(&status_msg, footer_budget)),
                    ResetColor
                )?;
            } else {
                let cmd = motion.showcmd();
                let hint = if cmd.is_empty() {
                    "j/k scroll · d/u half · gg/G top/end · / search · n/N next · y copy · q/h/Esc close"
                        .to_string()
                } else {
                    format!("[{cmd}]  j/k scroll · gg/G · Esc cancel")
                };
                queue!(
                    out,
                    SetForegroundColor(theme.muted),
                    Print(fit_width(&hint, footer_budget)),
                    ResetColor
                )?;
            }
        }
        if wallpaper_on {
            sunset::wallpaper(&mut out, layout, usize::from(usable_rows))?;
        }
        out.flush()?;

        let Some(key) = read_key_press()? else {
            continue;
        };
        status_msg.clear();

        if search.editing {
            match search.handle_key(key) {
                SearchKey::AbortLater => return Err(Abort::Later),
                SearchKey::Cancelled(pos) => offset = pos.min(max_offset),
                SearchKey::Confirmed => {
                    if !search.query.trim().is_empty()
                        && vim::find_match_index(
                            |i| wrapped[i].as_str(),
                            wrapped.len(),
                            offset,
                            &search.query,
                            true,
                            true,
                        )
                        .is_none()
                    {
                        status_msg = format!("Pattern not found: {}", search.query.trim());
                    }
                }
                SearchKey::Updated => {
                    if let Some(found) = vim::find_match_index(
                        |i| wrapped[i].as_str(),
                        wrapped.len(),
                        search.saved_pos,
                        &search.query,
                        true,
                        true,
                    ) {
                        offset = found.min(max_offset);
                    }
                }
            }
            continue;
        }

        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        if ctrl && key.code == KeyCode::Char('c') {
            return Err(Abort::Later);
        }
        if key.code == KeyCode::Esc && motion.is_pending() {
            motion.clear();
            continue;
        }

        // Extra less/Vim pager shortcuts mapped onto standard motion steps.
        let pager_code = match (ctrl, key.code) {
            (true, KeyCode::Char('e')) | (false, KeyCode::Enter) => (KeyCode::Char('j'), KeyModifiers::NONE),
            (true, KeyCode::Char('y')) => (KeyCode::Char('k'), KeyModifiers::NONE),
            (false, KeyCode::Char('d')) => (KeyCode::Char('d'), KeyModifiers::CONTROL),
            (false, KeyCode::Char('u')) => (KeyCode::Char('u'), KeyModifiers::CONTROL),
            (false, KeyCode::Char('f' | ' ')) => (KeyCode::Char('f'), KeyModifiers::CONTROL),
            (false, KeyCode::Char('b')) => (KeyCode::Char('b'), KeyModifiers::CONTROL),
            _ => (key.code, key.modifiers),
        };

        // Ignore H/M/L inside pager (scroll offset is already the viewport top).
        if !matches!(pager_code.0, KeyCode::Char('H' | 'M' | 'L')) {
            match vim::apply_list_motion(
                pager_code.0,
                pager_code.1,
                ListView {
                    len: max_offset + 1,
                    offset,
                    visible: body_height,
                    selected: offset,
                },
                &mut motion,
                true,
            ) {
                MotionOutcome::Moved(next) => {
                    offset = next.min(max_offset);
                    continue;
                }
                MotionOutcome::Pending => continue,
                MotionOutcome::Unhandled => {}
            }
        }

        match key.code {
            KeyCode::Char('q' | 'h') | KeyCode::Left => return Ok(()),
            KeyCode::Esc => {
                if !search.query.is_empty() {
                    search.query.clear();
                } else {
                    return Ok(());
                }
            }
            KeyCode::Char('/') => {
                search.open(offset);
            }
            KeyCode::Char('n') if !search.query.trim().is_empty() => {
                if let Some(found) = vim::find_match_index(
                    |i| wrapped[i].as_str(),
                    wrapped.len(),
                    offset,
                    &search.query,
                    true,
                    false,
                ) {
                    offset = found.min(max_offset);
                } else {
                    status_msg = format!("Pattern not found: {}", search.query.trim());
                }
            }
            KeyCode::Char('N') if !search.query.trim().is_empty() => {
                if let Some(found) = vim::find_match_index(
                    |i| wrapped[i].as_str(),
                    wrapped.len(),
                    offset,
                    &search.query,
                    false,
                    false,
                ) {
                    offset = found.min(max_offset);
                } else {
                    status_msg = format!("Pattern not found: {}", search.query.trim());
                }
            }
            KeyCode::Char('y') => match copy_to_clipboard(raw_for_copy) {
                Ok(_) => status_msg = "Copied full text to clipboard.".into(),
                Err(err) => status_msg = err,
            },
            _ => {}
        }
    }
}

struct OmarchyPalette {
    colors: HashMap<String, Color>,
    light_mode: bool,
}

fn draw_wordmark(out: &mut io::Stdout, theme: &Theme, layout: &Layout, compact_title: &str) {
    let pad = layout.pad();
    if layout.show_logo() {
        let sunset = [theme.brand_spark, theme.brand_primary, theme.brand_secondary];
        for (&(job, finder, stripe), color) in LOGO_ROWS.iter().zip(sunset) {
            let _ = execute!(
                out,
                Print(&pad),
                SetForegroundColor(theme.brand_primary),
                Print(job),
                SetForegroundColor(theme.brand_secondary),
                Print(finder),
                SetForegroundColor(color),
                Print(stripe),
                ResetColor,
                Print("\n")
            );
        }
    } else {
        let suffix = compact_title.strip_prefix("JobFinder").unwrap_or("");
        let _ = execute!(
            out,
            Print(&pad),
            SetForegroundColor(theme.brand_spark),
            Print("✦ "),
            SetAttribute(Attribute::Bold),
            SetForegroundColor(theme.brand_primary),
            Print("Job"),
            SetForegroundColor(theme.brand_secondary),
            Print("Finder"),
            SetForegroundColor(theme.bright),
            Print(suffix),
            SetAttribute(Attribute::Reset),
            ResetColor,
            Print("\n")
        );
    }
}

fn read_omarchy_colors_toml() -> Option<OmarchyPalette> {
    let state_base = dirs::state_dir().or_else(|| dirs::home_dir().map(|h| h.join(".local/state")))?;
    let path = state_base.join("omarchy/current/theme/colors.toml");
    let content = std::fs::read_to_string(path).ok()?;
    Some(parse_colors_toml(&content))
}

fn parse_colors_toml(content: &str) -> OmarchyPalette {
    let mut colors = HashMap::new();
    let mut light_mode = false;
    for raw_line in content.lines() {
        let line = raw_line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let Some((key, rest)) = line.split_once('=') else {
            continue;
        };
        let key = key.trim();
        let quoted = rest.trim();
        let candidate = if let Some(after) = quoted.strip_prefix('"') {
            after.split('"').next().unwrap_or("")
        } else if let Some(after) = quoted.strip_prefix('\'') {
            after.split('\'').next().unwrap_or("")
        } else {
            quoted.split('#').next().unwrap_or("").trim()
        };
        if key == "mode" {
            light_mode = candidate.eq_ignore_ascii_case("light");
            continue;
        }
        if let Some(color) = parse_hex_color(candidate) {
            colors.insert(key.to_owned(), color);
        }
    }
    OmarchyPalette { colors, light_mode }
}

fn parse_hex_color(raw: &str) -> Option<Color> {
    let hex = raw.trim().strip_prefix('#')?;
    if hex.len() != 6 || !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    let r = u8::from_str_radix(&hex[0..2], 16).ok()?;
    let g = u8::from_str_radix(&hex[2..4], 16).ok()?;
    let b = u8::from_str_radix(&hex[4..6], 16).ok()?;
    Some(Color::Rgb { r, g, b })
}

pub(super) fn wrap_text(text: &str, max_width: usize) -> Vec<String> {
    let max_width = max_width.max(12);
    let mut lines = Vec::new();
    for paragraph in text.split('\n') {
        if paragraph.trim().is_empty() {
            lines.push(String::new());
            continue;
        }
        let mut current = String::new();
        let mut current_w = 0usize;
        for word in paragraph.split_whitespace() {
            let word_w = word.width();
            if current.is_empty() {
                if word_w > max_width {
                    lines.push(fit_width(word, max_width));
                } else {
                    current.push_str(word);
                    current_w = word_w;
                }
            } else if current_w + 1 + word_w <= max_width {
                current.push(' ');
                current.push_str(word);
                current_w += 1 + word_w;
            } else {
                lines.push(std::mem::take(&mut current));
                if word_w > max_width {
                    lines.push(fit_width(word, max_width));
                    current_w = 0;
                } else {
                    current.push_str(word);
                    current_w = word_w;
                }
            }
        }
        if !current.is_empty() {
            lines.push(current);
        }
    }
    if lines.is_empty() {
        lines.push(String::new());
    }
    lines
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum Segment {
    Border(String),
    Header(String),
    Data(String, Tone),
}

fn format_table_lines(headers: &[&str], rows: &[Vec<Cell>], max_total_width: usize) -> Vec<Vec<Segment>> {
    let cols = headers.len();
    if cols == 0 {
        return Vec::new();
    }

    let mut widths: Vec<usize> = headers.iter().map(|h| sanitize_inline(h).width().max(1)).collect();
    for row in rows {
        for (idx, cell) in row.iter().enumerate().take(cols) {
            widths[idx] = widths[idx].max(cell.text.width());
        }
    }

    // Overhead: `│ ` + ` │ ` * (cols - 1) + ` │` = 3 * cols + 1
    let overhead = 3 * cols + 1;
    let budget = max_total_width.saturating_sub(overhead).max(cols * 4);
    while widths.iter().sum::<usize>() > budget {
        if let Some((widest_idx, &widest)) = widths.iter().enumerate().max_by_key(|&(_, w)| w) {
            if widest <= 6 {
                break;
            }
            widths[widest_idx] -= 1;
        } else {
            break;
        }
    }

    let rule = |left: &str, mid: &str, right: &str| -> Vec<Segment> {
        let mut s = String::from(left);
        for (idx, &w) in widths.iter().enumerate() {
            if idx > 0 {
                s.push_str(mid);
            }
            s.push_str(&"─".repeat(w + 2));
        }
        s.push_str(right);
        vec![Segment::Border(s)]
    };

    let mut out = Vec::with_capacity(rows.len() + 4);
    out.push(rule("╭", "┬", "╮"));

    let mut header_row = Vec::with_capacity(cols * 2 + 1);
    header_row.push(Segment::Border("│ ".into()));
    for (idx, &h) in headers.iter().enumerate() {
        if idx > 0 {
            header_row.push(Segment::Border(" │ ".into()));
        }
        let fitted = fit_width(h, widths[idx]);
        let pad = " ".repeat(widths[idx].saturating_sub(fitted.width()));
        header_row.push(Segment::Header(format!("{fitted}{pad}")));
    }
    header_row.push(Segment::Border(" │".into()));
    out.push(header_row);

    out.push(rule("├", "┼", "┤"));

    for row in rows {
        let wrapped_cols: Vec<(Vec<String>, Tone)> = (0..cols)
            .map(|idx| {
                let (text, tone) = row
                    .get(idx)
                    .map(|c| (c.text.as_str(), c.tone))
                    .unwrap_or(("", Tone::Normal));
                let lines = if text.is_empty() {
                    vec![String::new()]
                } else {
                    wrap_text(text, widths[idx])
                };
                (lines, tone)
            })
            .collect();
        let row_height = wrapped_cols.iter().map(|(lines, _)| lines.len()).max().unwrap_or(1);

        for line_idx in 0..row_height {
            let mut data_row = Vec::with_capacity(cols * 2 + 1);
            data_row.push(Segment::Border("│ ".into()));
            for (col_idx, &w) in widths.iter().enumerate() {
                if col_idx > 0 {
                    data_row.push(Segment::Border(" │ ".into()));
                }
                let (lines, tone) = &wrapped_cols[col_idx];
                let raw = lines.get(line_idx).map(String::as_str).unwrap_or("");
                let fitted = fit_width(raw, w);
                let pad = " ".repeat(w.saturating_sub(fitted.width()));
                data_row.push(Segment::Data(format!("{fitted}{pad}"), *tone));
            }
            data_row.push(Segment::Border(" │".into()));
            out.push(data_row);
        }
    }

    out.push(rule("╰", "┴", "╯"));
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sunset_fits_smallest_full_header() {
        for &(job, finder, stripe) in LOGO_ROWS {
            let width = job.width() + finder.width() + stripe.width();
            assert!(width <= usize::from(LOGO_MIN_WIDTH) - 4);
        }
    }

    #[test]
    fn parses_omarchy_colors_toml_and_derives_omarchy_brand_colors() {
        let sample = r##"
mode = "light"
accent = "#7aa2f7"
splash_accent = "#a8cd76"
muted = "#414868"
# comment
invalid = "not-a-color"
"##;
        let parsed = parse_colors_toml(sample);
        assert!(parsed.light_mode);
        assert_eq!(parsed.colors.get("accent"), Some(&Color::Rgb { r: 0x7a, g: 0xa2, b: 0xf7 }));
        assert_eq!(parsed.colors.get("muted"), Some(&Color::Rgb { r: 0x41, g: 0x48, b: 0x68 }));
        assert!(!parsed.colors.contains_key("mode"));
        assert!(!parsed.colors.contains_key("invalid"));

        let mut light = Theme::default();
        light.apply_omarchy_brand(true);
        assert_eq!(light.brand_primary, Color::Rgb { r: 0x1F, g: 0x5C, b: 0x8A });
        assert_eq!(light.brand_secondary, Color::Rgb { r: 0x2E, g: 0x6B, b: 0x5B });
        assert_eq!(light.brand_spark, Color::Rgb { r: 0x8A, g: 0x5A, b: 0x12 });

        let mut dark = Theme::default();
        dark.apply_omarchy_brand(false);
        assert_eq!(dark.brand_primary, Color::Rgb { r: 0x7D, g: 0xB6, b: 0xE3 });
        assert_eq!(dark.brand_secondary, Color::Rgb { r: 0x6F, g: 0xB5, b: 0x9C });
        assert_eq!(dark.brand_spark, Color::Rgb { r: 0xF0, g: 0xB9, b: 0x52 });
    }

    #[test]
    fn layout_uses_available_width_with_small_margins() {
        let wide = Layout::from_size(140, 40);
        assert_eq!(wide.width, 136);
        assert_eq!(wide.indent, 2);
        assert_eq!(inline_list_height(&wide, 80), 35);
        assert!(wide.show_logo());

        let compact = Layout::from_size(80, 24);
        assert_eq!(compact.width, 76);
        assert_eq!(compact.indent, 2);
        assert!(compact.show_logo());

        let tiny = Layout::from_size(40, 18);
        assert_eq!(tiny.width, 38);
        assert_eq!(tiny.indent, 1);
        assert!(!tiny.show_logo());
    }

    #[test]
    fn inline_list_height_reserves_room_for_cursor_row_and_wallpaper() {
        let tall = Layout::from_size(120, 60);
        // Starting at row 25 leaves 35 rows: 2 chrome + 5 wallpaper = 28 visible list items.
        assert_eq!(inline_list_height_at(&tall, 50, Some(25), true), 28);
        assert_eq!(inline_list_height_at(&tall, 50, Some(25), false), 33);

        // Narrow terminal (< 80 cols) does not reserve wallpaper rows.
        let narrow = Layout::from_size(70, 40);
        assert_eq!(inline_list_height_at(&narrow, 50, Some(10), true), 28);
    }

    #[test]
    fn menu_shortcuts_assign_unique_mnemonics_without_clashing_with_vim_keys() {
        let items = vec![
            Choice::new(0, "Verdicts & requirement breakdown…"),
            Choice::new(1, "Read full job ad text"),
            Choice::new(2, "Open job post in browser ↗"),
            Choice::new(3, "Documents (Application & Résumé)…"),
            Choice::new(4, "Apply (delivery, email draft, replies)…"),
            Choice::new(5, "Jobnet joblog (status, fields, PDFs)…"),
            Choice::new(6, "Mark as applied"),
            Choice::new(7, "Re-evaluate match (in background)"),
            Choice::new(8, "← Back"),
        ];
        let keys = assign_menu_shortcuts(&items);
        assert_eq!(keys[0], Some('v'));
        assert_eq!(keys[1], Some('r'));
        assert_eq!(keys[2], Some('o'));
        assert_eq!(keys[3], Some('d'));
        assert_eq!(keys[4], Some('a'));
        assert_eq!(keys[6], Some('m'));
        assert_eq!(keys[7], Some('e'));
        assert_eq!(keys[8], None);
        // No Vim navigation key is ever assigned and all assigned keys are unique.
        let assigned: Vec<char> = keys.into_iter().flatten().collect();
        let unique: std::collections::HashSet<char> = assigned.iter().copied().collect();
        assert_eq!(assigned.len(), unique.len());
        for ch in assigned {
            assert!(is_allowed_shortcut(ch), "unexpected reserved key {ch}");
        }
    }

    #[test]
    fn wrap_pager_lines_preserves_indentation_and_wraps_long_lines() {
        let sample = "  indented line\n\nabcdefghijklmnopqrstuvwxyz";
        let lines = wrap_pager_lines(sample, 16);
        assert_eq!(lines[0], "  indented line");
        assert_eq!(lines[1], "");
        assert_eq!(lines[2], "abcdefghijklmnop");
        assert_eq!(lines[3], "qrstuvwxyz");
    }

    #[test]
    fn search_bar_handles_vim_editing_and_cancel() {
        let mut bar = SearchBar::default();
        bar.open(4);
        assert!(bar.editing);
        for ch in "rust dev".chars() {
            bar.handle_key(KeyEvent::new(KeyCode::Char(ch), KeyModifiers::NONE));
        }
        assert_eq!(bar.query, "rust dev");
        assert!(bar.matches("Senior Rust Dev"));
        bar.handle_key(KeyEvent::new(KeyCode::Char('w'), KeyModifiers::CONTROL));
        assert_eq!(bar.query, "rust ");
        bar.handle_key(KeyEvent::new(KeyCode::Char('u'), KeyModifiers::CONTROL));
        assert_eq!(bar.query, "");
        bar.handle_key(KeyEvent::new(KeyCode::Char('a'), KeyModifiers::NONE));
        match bar.handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE)) {
            SearchKey::Cancelled(pos) => assert_eq!(pos, 4),
            _ => panic!("expected Esc to cancel search and restore cursor"),
        }
        assert!(!bar.editing);
        assert_eq!(bar.query, "");
    }

    #[test]
    fn read_dir_entries_sorts_dirs_before_files_and_filters_hidden() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::create_dir(tmp.path().join("beta_dir")).unwrap();
        std::fs::create_dir(tmp.path().join(".hidden_dir")).unwrap();
        std::fs::write(tmp.path().join("alpha.txt"), b"hi").unwrap();
        std::fs::write(tmp.path().join(".secret"), b"shh").unwrap();

        let visible = read_dir_entries(tmp.path(), false, false);
        let labels: Vec<&str> = visible.iter().map(|r| r.label.as_str()).collect();
        assert_eq!(labels, vec!["beta_dir/", "alpha.txt"]);

        let with_hidden = read_dir_entries(tmp.path(), false, true);
        let labels: Vec<&str> = with_hidden.iter().map(|r| r.label.as_str()).collect();
        assert_eq!(labels, vec![".hidden_dir/", "beta_dir/", ".secret", "alpha.txt"]);

        let dirs_only = read_dir_entries(tmp.path(), true, false);
        let labels: Vec<&str> = dirs_only.iter().map(|r| r.label.as_str()).collect();
        assert_eq!(labels, vec![".  (select this folder)", "beta_dir/"]);
    }

    #[test]
    fn table_respects_max_width_and_wraps_long_cells() {
        let rows = vec![vec![
            Cell::plain("Storage"),
            Cell::plain("15.2 GB free where your data is kept and models are downloaded"),
            Cell::styled("Ready", Tone::Ok),
        ]];
        let lines = format_table_lines(&["Setting", "Value", "Status"], &rows, 52);
        // Header + 3 borders + at least 2 wrapped data lines.
        assert!(lines.len() >= 6, "expected wrapped lines, got {}", lines.len());
        let joined: String = lines
            .iter()
            .map(|line| {
                line.iter()
                    .map(|seg| match seg {
                        Segment::Border(s) | Segment::Header(s) | Segment::Data(s, _) => s.as_str(),
                    })
                    .collect::<String>()
            })
            .collect::<Vec<_>>()
            .join("\n");
        assert!(joined.contains("downloaded"), "wrapped cell should keep trailing words");
        for line in joined.lines() {
            assert!(line.width() <= 52, "line overflowed 52 cols: {line}");
        }
    }
}
