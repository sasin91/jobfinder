//! Omarchy-native terminal UI primitives with Charmbracelet `gum` integration and a clean
//! portable fallback when `gum` is not installed.
//!
//! When running on Omarchy, `gum` inherits the active theme via `GUM_*` environment variables and
//! this module also reads `~/.local/state/omarchy/current/theme/colors.toml` so crossterm headers,
//! tables, spinners, and the TUI dashboard match the exact active theme palette.

use std::collections::HashMap;
use std::future::Future;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::OnceLock;
use std::time::Duration;

use crossterm::{
    cursor::MoveTo,
    execute,
    style::{Attribute, Color, Print, ResetColor, SetAttribute, SetForegroundColor},
    terminal::{self, Clear, ClearType},
};
use jobfinder::dashboard::Health;
use jobfinder::desktop::style as gui_style;
use jobfinder::setup::setup_steps::Step;
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

/// Compact half-block wordmark split into `JOB` and `FINDER` halves so it renders in
/// JobFinder's GUI palette (fjord blue + Nordic pine + warm spark `✦`).
const LOGO_ROWS: &[(&str, &str, &str)] = &[
    ("  ▀██ ▄▀▀▄ █▀▀▄", " █▀▀▀ ▀█▀ █▄ █ █▀▀▄ █▀▀▀ █▀▀▄", "  ✦"),
    ("   ██ █  █ █▀▀▄", " █▀▀   █  █▀██ █  █ █▀▀  █▀▀▄", ""),
    ("▀▄▄█▀ ▀▄▄▀ █▄▄▀", " █    ▄█▄ █ ▀█ █▄▄▀ █▄▄▄ █  █", ""),
];

const LOGO_MIN_WIDTH: u16 = 52;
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

/// Semantic terminal colors: interactive UI follows Omarchy's active theme while the
/// JobFinder brand mark derives directly from `jobfinder::desktop::style::{DARK, LIGHT}`.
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
        let mut theme = Self {
            accent: Color::Cyan,
            brand_primary: Color::Cyan,
            brand_secondary: Color::Blue,
            brand_spark: Color::Yellow,
            fg: Color::Reset,
            bright: Color::White,
            muted: Color::DarkGrey,
            green: Color::Green,
            yellow: Color::Yellow,
            red: Color::Red,
            selection_bg: Color::DarkGrey,
        };
        theme.apply_gui_brand(false);
        theme
    }
}

impl Theme {
    /// Load the active Omarchy theme palette live so theme switches take effect immediately,
    /// while deriving JobFinder's brand mark colors from the desktop GUI palette.
    pub(super) fn load() -> Self {
        let mut theme = Self::default();
        if let Some(omarchy) = read_omarchy_colors_toml() {
            theme.apply_map(&omarchy.colors);
            theme.apply_gui_brand(omarchy.light_mode);
            return theme;
        }
        theme.apply_gum_env();
        theme
    }

    fn apply_gui_brand(&mut self, light_mode: bool) {
        let gui = if light_mode {
            &gui_style::LIGHT
        } else {
            &gui_style::DARK
        };
        self.brand_primary = iced_to_crossterm(gui.link);
        self.brand_secondary = iced_to_crossterm(gui.accent);
        self.brand_spark = iced_to_crossterm(gui.warning);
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
            cols_usize.saturating_sub(4).clamp(44, 78)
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
}

impl<T> Choice<T> {
    pub(super) fn new(value: T, label: impl Into<String>) -> Self {
        Self {
            value,
            label: sanitize_inline(&label.into()),
        }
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

    let hint = if has_gum() {
        "↑/↓ move · Enter select · Esc back · Ctrl+C pause"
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

/// Present a single-select menu using `gum choose` (or numbered fallback).
pub(super) fn choose<T: Clone>(header: &str, items: &[Choice<T>], default_idx: Option<usize>) -> UiResult<T> {
    if items.is_empty() {
        return Err(Abort::Error("No options available.".into()));
    }
    if has_gum() {
        let layout = Layout::measure();
        let height = items.len().clamp(3, 14);
        let mut cmd = gum_command("choose");
        cmd.arg("--no-show-help")
            .arg(format!("--height={height}"))
            .arg("--label-delimiter=\t")
            .arg("--cursor=▸ ")
            .arg(format!("--padding={}", layout.gum_padding()))
            .arg(format!("--header={}", sanitize_inline(header)));
        if let Some(idx) = default_idx.filter(|&i| i < items.len()) {
            cmd.arg(format!("--selected={}", escape_selected_label(&items[idx].label)));
        }

        let mut input = String::new();
        for (idx, item) in items.iter().enumerate() {
            input.push_str(&item.label.replace('\t', " "));
            input.push('\t');
            input.push_str(&idx.to_string());
            input.push('\n');
        }
        let picked = run_gum_with_stdin(cmd, &input)?;
        let idx = picked
            .trim()
            .parse::<usize>()
            .map_err(|_| Abort::Back)?;
        return items.get(idx).map(|c| c.value.clone()).ok_or(Abort::Back);
    }

    // Portable fallback when `gum` is unavailable.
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

/// Present a multi-select checkbox list using `gum choose --no-limit` (or y/n fallback).
pub(super) fn choose_many<T: Clone>(header: &str, items: &[Choice<T>], selected: &[usize]) -> UiResult<Vec<T>> {
    if items.is_empty() {
        return Ok(Vec::new());
    }
    if has_gum() {
        let layout = Layout::measure();
        let height = items.len().clamp(3, 14);
        let full_header = format!("{} (Space toggle · Enter confirm)", sanitize_inline(header));
        let mut cmd = gum_command("choose");
        cmd.arg("--no-limit")
            .arg("--no-show-help")
            .arg(format!("--height={height}"))
            .arg("--label-delimiter=\t")
            .arg("--cursor=▸ ")
            .arg("--selected-prefix=✓ ")
            .arg("--unselected-prefix=○ ")
            .arg("--cursor-prefix=● ")
            .arg(format!("--padding={}", layout.gum_padding()))
            .arg(format!("--header={full_header}"));
        if !selected.is_empty() {
            let joined = selected
                .iter()
                .filter_map(|&idx| items.get(idx))
                .map(|c| escape_selected_label(&c.label))
                .collect::<Vec<_>>()
                .join(",");
            if !joined.is_empty() {
                cmd.arg(format!("--selected={joined}"));
            }
        }

        let mut input = String::new();
        for (idx, item) in items.iter().enumerate() {
            input.push_str(&item.label.replace('\t', " "));
            input.push('\t');
            input.push_str(&idx.to_string());
            input.push('\n');
        }
        let output = run_gum_with_stdin(cmd, &input)?;
        let mut chosen = Vec::new();
        for line in output.lines() {
            if let Ok(idx) = line.trim().parse::<usize>()
                && let Some(item) = items.get(idx)
            {
                chosen.push(item.value.clone());
            }
        }
        return Ok(chosen);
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

/// Present a yes/no confirmation via `gum confirm` (or `[Y/n]` fallback).
pub(super) fn confirm(prompt: &str, default: bool, affirmative: &str, negative: &str) -> UiResult<bool> {
    if has_gum() {
        let layout = Layout::measure();
        let mut cmd = gum_command("confirm");
        cmd.arg("--no-show-help")
            .arg(if default { "--default=true" } else { "--default=false" })
            .arg(format!("--affirmative={}", sanitize_inline(affirmative)))
            .arg(format!("--negative={}", sanitize_inline(negative)))
            .arg(format!("--padding={}", layout.gum_padding()))
            .arg("--")
            .arg(sanitize_inline(prompt))
            .stdin(Stdio::inherit())
            .stdout(Stdio::inherit())
            .stderr(Stdio::inherit());
        let status = cmd.status()?;
        return match status.code() {
            Some(0) => Ok(true),
            Some(1) => Ok(false),
            Some(130) => Err(Abort::Later),
            other => Err(Abort::Error(format!(
                "Confirmation prompt exited unexpectedly ({other:?})."
            ))),
        };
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

/// Present a multi-line text editor via `gum write` (or `.`-terminated paste fallback).
pub(super) fn write_text(header: &str, placeholder: &str) -> UiResult<String> {
    write_text_initial(header, placeholder, "")
}

/// Present a multi-line text editor pre-filled with `initial`.
/// Uses `gum write` for short texts, or `$VISUAL`/`$EDITOR` for longer documents.
pub(super) fn write_text_initial(header: &str, placeholder: &str, initial: &str) -> UiResult<String> {
    if initial.len() > 4000 {
        return edit_in_editor(initial, ".txt");
    }
    if has_gum() {
        let layout = Layout::measure();
        let full_header = format!("{} (Ctrl+D to finish · Esc to cancel)", sanitize_inline(header));
        let mut cmd = gum_command("write");
        cmd.arg("--no-show-help")
            .arg("--char-limit=0")
            .arg("--height=12")
            .arg(format!("--width={}", layout.width))
            .arg(format!("--padding={}", layout.gum_padding()))
            .arg(format!("--header={full_header}"))
            .arg(format!("--placeholder={}", sanitize_inline(placeholder)));
        if !initial.is_empty() {
            cmd.arg(format!("--value={initial}"));
        }
        return run_gum_interactive(cmd);
    }

    if !initial.is_empty() {
        if let Ok(edited) = edit_in_editor(initial, ".txt") {
            return Ok(edited);
        }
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

/// Edit text in the user's preferred terminal editor (`$VISUAL`, `$EDITOR`, `nano`, or `vi`).
pub(super) fn edit_in_editor(initial: &str, suffix: &str) -> UiResult<String> {
    let mut temp = tempfile::Builder::new()
        .prefix("jobfinder-")
        .suffix(suffix)
        .tempfile()?;
    temp.write_all(initial.as_bytes())?;
    temp.flush()?;
    let path = temp.path().to_path_buf();

    let editor = std::env::var("VISUAL")
        .ok()
        .filter(|v| !v.trim().is_empty())
        .or_else(|| std::env::var("EDITOR").ok().filter(|v| !v.trim().is_empty()))
        .unwrap_or_else(|| if cfg!(windows) { "notepad".into() } else { "nano".into() });
    let mut parts = editor.split_whitespace();
    let program = parts.next().unwrap_or("vi");
    let args: Vec<&str> = parts.collect();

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

/// Render a Unicode QR code in the terminal using `qrencode` if installed.
pub(super) fn render_qr(content: &str) -> Option<String> {
    let mut child = Command::new("qrencode")
        .args(["-t", "UTF8", "-m", "1"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    if let Some(mut stdin) = child.stdin.take() {
        let _ = stdin.write_all(content.as_bytes());
    }
    let output = child.wait_with_output().ok()?;
    if !output.status.success() {
        return None;
    }
    let text = String::from_utf8(output.stdout).ok()?;
    (!text.trim().is_empty()).then_some(text)
}

/// Present an interactive file or directory browser via `gum file` (or path input fallback).
pub(super) fn pick_file(header: &str, start_dir: &Path, dirs_only: bool) -> UiResult<PathBuf> {
    let base = if start_dir.is_dir() {
        start_dir.to_path_buf()
    } else {
        dirs::home_dir().unwrap_or_else(|| PathBuf::from("."))
    };

    if has_gum() {
        let layout = Layout::measure();
        let full_header = if dirs_only {
            format!("{} (←/→ browse · Enter select folder · Esc back)", sanitize_inline(header))
        } else {
            format!("{} (←/→ browse · Enter open/select · Esc back)", sanitize_inline(header))
        };
        let mut cmd = gum_command("file");
        cmd.arg("--height=12")
            .arg(format!("--padding={}", layout.gum_padding()))
            .arg(format!("--header={full_header}"));
        if dirs_only {
            cmd.arg("--directory");
        } else {
            cmd.arg("--file");
        }
        cmd.arg(&base);
        let picked = run_gum_interactive(cmd)?;
        let trimmed = picked.trim();
        if trimmed.is_empty() {
            return Err(Abort::Back);
        }
        return Ok(PathBuf::from(trimmed));
    }

    let typed = input(header, &base.display().to_string(), "", false)?;
    if typed.is_empty() {
        return Err(Abort::Back);
    }
    Ok(PathBuf::from(typed))
}

/// Show longer text in `gum pager` when available and lengthy, otherwise in a styled card.
pub(super) fn pager(title: &str, content: &str) -> UiResult<()> {
    let cleaned = clean_multiline(content);
    let line_count = cleaned.lines().count();
    if has_gum() && line_count > 12 {
        let mut cmd = gum_command("pager");
        cmd.arg("--soft-wrap")
            .stdin(Stdio::piped())
            .stdout(Stdio::inherit())
            .stderr(Stdio::inherit());
        let mut child = cmd.spawn()?;
        if let Some(mut stdin) = child.stdin.take() {
            let body = format!("{}\n{}\n\n{cleaned}\n", sanitize_inline(title), "─".repeat(48));
            let _ = stdin.write_all(body.as_bytes());
        }
        let status = child.wait()?;
        return match status.code() {
            Some(0 | 1) => Ok(()),
            Some(130) => Err(Abort::Later),
            _ => Ok(()),
        };
    }

    let lines: Vec<String> = cleaned.lines().map(ToOwned::to_owned).collect();
    card(Some(title), &lines, Tone::Normal);
    let _ = pause("Press Enter to continue");
    Ok(())
}

/// Pause until the user presses Enter (after showing feedback or output).
pub(super) fn pause(message: &str) -> UiResult<()> {
    let layout = Layout::measure();
    let theme = Theme::load();
    let mut out = io::stdout();
    let _ = execute!(
        out,
        Print("\n"),
        Print(layout.pad()),
        SetForegroundColor(theme.muted),
        Print(sanitize_inline(message)),
        ResetColor,
        Print(" ")
    );
    let _ = out.flush();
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

fn run_gum_with_stdin(mut cmd: Command, stdin_data: &str) -> UiResult<String> {
    let mut child = cmd
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .spawn()?;
    if let Some(mut stdin) = child.stdin.take() {
        let _ = stdin.write_all(stdin_data.as_bytes());
    }
    let output = child.wait_with_output()?;
    decode_gum_output(output)
}

fn run_gum_interactive(mut cmd: Command) -> UiResult<String> {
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

/// Escape commas for `gum choose --selected`, which splits multiple selected entries on `,`.
fn escape_selected_label(label: &str) -> String {
    label.replace(',', "\\,")
}

struct OmarchyPalette {
    colors: HashMap<String, Color>,
    light_mode: bool,
}

fn iced_to_crossterm(color: iced::Color) -> Color {
    Color::Rgb {
        r: (color.r.clamp(0.0, 1.0) * 255.0).round() as u8,
        g: (color.g.clamp(0.0, 1.0) * 255.0).round() as u8,
        b: (color.b.clamp(0.0, 1.0) * 255.0).round() as u8,
    }
}

fn draw_wordmark(out: &mut io::Stdout, theme: &Theme, layout: &Layout, compact_title: &str) {
    let pad = layout.pad();
    if layout.show_logo() {
        for &(job, finder, spark) in LOGO_ROWS {
            let _ = execute!(
                out,
                Print(&pad),
                SetForegroundColor(theme.brand_primary),
                Print(job),
                SetForegroundColor(theme.brand_secondary),
                Print(finder),
                SetForegroundColor(theme.brand_spark),
                Print(spark),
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

fn wrap_text(text: &str, max_width: usize) -> Vec<String> {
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
    fn parses_omarchy_colors_toml_and_derives_gui_brand_colors() {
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
        light.apply_gui_brand(true);
        assert_eq!(light.brand_primary, Color::Rgb { r: 0x1F, g: 0x5C, b: 0x8A });
        assert_eq!(light.brand_secondary, Color::Rgb { r: 0x2E, g: 0x6B, b: 0x5B });
        assert_eq!(light.brand_spark, Color::Rgb { r: 0x8A, g: 0x5A, b: 0x12 });

        let mut dark = Theme::default();
        dark.apply_gui_brand(false);
        assert_eq!(dark.brand_primary, Color::Rgb { r: 0x7D, g: 0xB6, b: 0xE3 });
        assert_eq!(dark.brand_secondary, Color::Rgb { r: 0x6F, g: 0xB5, b: 0x9C });
        assert_eq!(dark.brand_spark, Color::Rgb { r: 0xF0, g: 0xB9, b: 0x52 });
    }

    #[test]
    fn layout_centers_wide_terminals_and_fits_narrow_ones() {
        let wide = Layout::from_size(140, 40);
        assert_eq!(wide.width, 78);
        assert_eq!(wide.indent, 31);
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
    fn escapes_commas_for_gum_selected() {
        assert_eq!(
            escape_selected_label("Qwen3 4B, compact baseline"),
            "Qwen3 4B\\, compact baseline"
        );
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
