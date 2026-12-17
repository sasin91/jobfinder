//! Shared Vim navigation state machine and key-motion helpers for JobFinder's TUI.
//!
//! Centralizes Vim normal-mode motions (`j`/`k`, `[count]j`/`[count]k`, `gg`/`[count]gg`,
//! `G`/`[count]G`, `H`/`M`/`L`, `Ctrl+d`/`Ctrl+u`, `Ctrl+f`/`Ctrl+b`, `h`/`l`) so the
//! dashboard, Task Manager, menus, checklists, file browser, and pager all behave identically.

use crossterm::event::{KeyCode, KeyModifiers};

const MAX_COUNT: usize = 9_999;

/// Tracks multi-key Vim chords (`gg`) and optional numeric count prefixes (`5j`, `12G`).
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub(super) struct MotionState {
    pending_g: bool,
    count: Option<usize>,
}

impl MotionState {
    pub(super) fn clear(&mut self) {
        self.pending_g = false;
        self.count = None;
    }

    pub(super) fn is_pending(&self) -> bool {
        self.pending_g || self.count.is_some()
    }

    /// Short status indicator matching Vim's `showcmd` (e.g. `"g"`, `"5"`, `"5g"`).
    pub(super) fn showcmd(&self) -> String {
        let mut out = String::new();
        if let Some(n) = self.count {
            out.push_str(&n.to_string());
        }
        if self.pending_g {
            out.push('g');
        }
        out
    }

    fn take_count(&mut self) -> Option<usize> {
        self.pending_g = false;
        self.count.take()
    }

    fn push_digit(&mut self, digit: usize) {
        let next = self.count.unwrap_or(0).saturating_mul(10).saturating_add(digit);
        self.count = Some(next.min(MAX_COUNT));
    }
}

/// Result of feeding a keypress into [`apply_list_motion`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum MotionOutcome {
    /// Selection moved to this 0-based index.
    Moved(usize),
    /// Key was consumed as part of a count or `g` chord; wait for the next key.
    Pending,
    /// Key is not a list motion; caller should handle screen-specific bindings.
    Unhandled,
}

/// Viewport & cursor geometry passed to [`apply_list_motion`].
#[derive(Debug, Clone, Copy)]
pub(super) struct ListView {
    pub len: usize,
    pub offset: usize,
    pub visible: usize,
    pub selected: usize,
}

/// Apply standard Vim vertical/viewport list motions to a 0-based `view.selected` index.
///
/// Set `allow_count` to `false` on screens where digits have direct shortcuts (such as
/// `1`–`5` opening shortlist items on the dashboard).
pub(super) fn apply_list_motion(
    code: KeyCode,
    modifiers: KeyModifiers,
    view: ListView,
    state: &mut MotionState,
    allow_count: bool,
) -> MotionOutcome {
    let ListView {
        len,
        offset,
        visible,
        selected,
    } = view;
    let ctrl = modifiers.contains(KeyModifiers::CONTROL);
    let alt = modifiers.contains(KeyModifiers::ALT);
    if alt {
        state.clear();
        return MotionOutcome::Unhandled;
    }

    // Numeric count prefix (`1`–`9`, plus `0` once a count has started).
    if allow_count && !ctrl && !state.pending_g {
        match code {
            KeyCode::Char(c @ '1'..='9') => {
                state.push_digit((c as usize) - ('0' as usize));
                return MotionOutcome::Pending;
            }
            KeyCode::Char('0') if state.count.is_some() => {
                state.push_digit(0);
                return MotionOutcome::Pending;
            }
            _ => {}
        }
    }

    let last = len.saturating_sub(1);
    let clamped = |idx: usize| if len == 0 { 0 } else { idx.min(last) };
    let page = visible.max(1);
    let half_page = (page / 2).max(1);

    // Handle `gg` chord if `g` was previously pressed.
    if state.pending_g {
        if !ctrl && code == KeyCode::Char('g') {
            let count = state.take_count();
            let target = count.map(|n| n.saturating_sub(1)).unwrap_or(0);
            return MotionOutcome::Moved(clamped(target));
        }
        state.clear();
        // Fall through so the second key can still trigger a normal motion or screen action.
    }

    if ctrl {
        return match code {
            KeyCode::Char('n') => {
                let step = state.take_count().unwrap_or(1);
                MotionOutcome::Moved(clamped(selected.saturating_add(step)))
            }
            KeyCode::Char('p') => {
                let step = state.take_count().unwrap_or(1);
                MotionOutcome::Moved(clamped(selected.saturating_sub(step)))
            }
            KeyCode::Char('d') => {
                let mult = state.take_count().unwrap_or(1);
                MotionOutcome::Moved(clamped(selected.saturating_add(half_page.saturating_mul(mult))))
            }
            KeyCode::Char('u') => {
                let mult = state.take_count().unwrap_or(1);
                MotionOutcome::Moved(clamped(selected.saturating_sub(half_page.saturating_mul(mult))))
            }
            KeyCode::Char('f') => {
                let mult = state.take_count().unwrap_or(1);
                MotionOutcome::Moved(clamped(selected.saturating_add(page.saturating_mul(mult))))
            }
            KeyCode::Char('b') => {
                let mult = state.take_count().unwrap_or(1);
                MotionOutcome::Moved(clamped(selected.saturating_sub(page.saturating_mul(mult))))
            }
            _ => {
                state.clear();
                MotionOutcome::Unhandled
            }
        };
    }

    match code {
        KeyCode::Down | KeyCode::Char('j') => {
            let step = state.take_count().unwrap_or(1);
            MotionOutcome::Moved(clamped(selected.saturating_add(step)))
        }
        KeyCode::Up | KeyCode::Char('k') => {
            let step = state.take_count().unwrap_or(1);
            MotionOutcome::Moved(clamped(selected.saturating_sub(step)))
        }
        KeyCode::Char('g') => {
            state.pending_g = true;
            MotionOutcome::Pending
        }
        KeyCode::Char('G') => {
            let count = state.take_count();
            let target = count.map(|n| n.saturating_sub(1)).unwrap_or(last);
            MotionOutcome::Moved(clamped(target))
        }
        KeyCode::Home => {
            state.clear();
            MotionOutcome::Moved(0)
        }
        KeyCode::End => {
            state.clear();
            MotionOutcome::Moved(clamped(last))
        }
        KeyCode::PageDown => {
            let mult = state.take_count().unwrap_or(1);
            MotionOutcome::Moved(clamped(selected.saturating_add(page.saturating_mul(mult))))
        }
        KeyCode::PageUp => {
            let mult = state.take_count().unwrap_or(1);
            MotionOutcome::Moved(clamped(selected.saturating_sub(page.saturating_mul(mult))))
        }
        KeyCode::Char('H') => {
            let count = state.take_count().unwrap_or(1).saturating_sub(1);
            MotionOutcome::Moved(clamped(offset.saturating_add(count)))
        }
        KeyCode::Char('M') => {
            state.clear();
            let visible_count = len.saturating_sub(offset).min(page);
            let target = offset.saturating_add(visible_count.saturating_sub(1) / 2);
            MotionOutcome::Moved(clamped(target))
        }
        KeyCode::Char('L') => {
            let count = state.take_count().unwrap_or(1).saturating_sub(1);
            let bottom = offset.saturating_add(page.saturating_sub(1)).min(last);
            MotionOutcome::Moved(clamped(bottom.saturating_sub(count)))
        }
        _ => {
            state.clear();
            MotionOutcome::Unhandled
        }
    }
}

/// Keep a list viewport `offset` scrolled so `selected` stays visible.
pub(super) fn sync_viewport(selected: &mut usize, offset: &mut usize, len: usize, visible: usize) {
    let visible = visible.max(1);
    if len == 0 {
        *selected = 0;
        *offset = 0;
        return;
    }
    *selected = (*selected).min(len - 1);
    if *selected < *offset {
        *offset = *selected;
    } else if *selected >= *offset + visible {
        *offset = *selected + 1 - visible;
    }
    *offset = (*offset).min(len.saturating_sub(visible));
}

/// Find the next (or previous) item index matching `query` case-insensitively, wrapping around.
pub(super) fn find_match_index<'a, I>(
    items: I,
    len: usize,
    start_from: usize,
    query: &str,
    forward: bool,
    include_start: bool,
) -> Option<usize>
where
    I: Fn(usize) -> &'a str,
{
    let needle = query.trim().to_lowercase();
    if needle.is_empty() || len == 0 {
        return None;
    }
    let start = start_from.min(len - 1);
    let offsets = if include_start { 0..len } else { 1..(len + 1) };
    for step in offsets {
        let idx = if forward {
            (start + step) % len
        } else {
            (start + len - (step % len)) % len
        };
        if items(idx).to_lowercase().contains(&needle) {
            return Some(idx);
        }
    }
    None
}

/// Reference guide shown when pressing `?` on the dashboard or Task Manager.
pub(super) const HELP_TEXT: &str = "\
Navigation (all screens, menus, file browser, and pager)
  j / k  or  ↓ / ↑         Move down / up (prefix with a number, e.g. 5j)
  Ctrl+n / Ctrl+p          Move down / up
  l / → / Enter            Open or select current item
  h / ← / Esc / q          Go back (or close pager)
  gg / Home                Jump to top (or [n]gg for line n)
  G / End                  Jump to bottom (or [n]G for line n)
  H / M / L                Jump to top / middle / bottom of visible list
  Ctrl+d / Ctrl+u          Half-page down / up
  Ctrl+f / Ctrl+b          Full-page down / up (also PgDn / PgUp)
  /                        Search in list or pager (n next · N previous)

Checklists (multi-select)
  Space / x / Tab / l      Toggle current item
  a                        Toggle all items
  Enter                    Confirm selection
  h / q / Esc              Cancel and go back

Confirmations
  h / l  or  ← / →         Switch between Yes / No
  y / n                    Choose immediately
  Enter                    Confirm focused option
  q / Esc                  Cancel

File & folder browser
  j / k                    Move cursor
  l / →                    Enter folder (or select file)
  h / ← / - / Backspace    Go to parent folder
  Enter                    Select highlighted file or folder
  .                        Toggle hidden files
  ~                        Jump to home folder
  /  (then n / N)          Search entries in current folder

Pager (job ads, documents, prompts, diffs)
  j / k  or  Ctrl+e / Ctrl+y Scroll down / up one line
  d / u  or  Ctrl+d / u    Half-page down / up
  f / b  or  Space / PgUp  Full-page down / up
  g / gg / G               Jump to top / bottom
  /  (then n / N)          Search and jump between matches
  y                        Copy full text to clipboard
  q / h / Esc              Close pager

Dashboard shortcuts
  j / k / gg / G           Move through Shortlist preview
  l / Enter / 1–9          Open selected shortlist match
  /                        Search saved matches
  b                        Browse full Shortlist & filters
  a                        Match a job
  f                        Job searches
  c                        Companies
  m                        Start manual scan
  z                        Snooze scheduled scans (1h)
  t                        Task Manager (p pause · x stop · o/l link · h/Esc back)
  v                        Live AI output modal (scroll, follow, copy, switch jobs)
  M                        Language & local models
  w                        Writing & profile
  x                        Taxonomy
  n                        Notifications
  i                        Integrations
  p                        Toggle manual game mode
  F2                       Setup wizard
  o                        Settings & updates
  d                        Paired devices
  ? / F1                   This keybindings help
  q / Esc / Ctrl+c         Confirm quit (default: stay)
  q in Task Manager        Return to dashboard
";

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn handles_jk_gg_g_and_counts() {
        let mut state = MotionState::default();
        let view = |selected| ListView {
            len: 20,
            offset: 0,
            visible: 10,
            selected,
        };
        assert_eq!(
            apply_list_motion(KeyCode::Char('j'), KeyModifiers::NONE, view(0), &mut state, true),
            MotionOutcome::Moved(1)
        );
        assert_eq!(
            apply_list_motion(KeyCode::Char('3'), KeyModifiers::NONE, view(1), &mut state, true),
            MotionOutcome::Pending
        );
        assert_eq!(state.showcmd(), "3");
        assert_eq!(
            apply_list_motion(KeyCode::Char('j'), KeyModifiers::NONE, view(1), &mut state, true),
            MotionOutcome::Moved(4)
        );
        assert_eq!(state.showcmd(), "");

        // `G` jumps to end, `5G` jumps to 1-based line 5 (index 4).
        assert_eq!(
            apply_list_motion(KeyCode::Char('G'), KeyModifiers::SHIFT, view(4), &mut state, true),
            MotionOutcome::Moved(19)
        );
        assert_eq!(
            apply_list_motion(KeyCode::Char('5'), KeyModifiers::NONE, view(19), &mut state, true),
            MotionOutcome::Pending
        );
        assert_eq!(
            apply_list_motion(KeyCode::Char('G'), KeyModifiers::SHIFT, view(19), &mut state, true),
            MotionOutcome::Moved(4)
        );

        // `gg` jumps to top.
        assert_eq!(
            apply_list_motion(KeyCode::Char('g'), KeyModifiers::NONE, view(12), &mut state, true),
            MotionOutcome::Pending
        );
        assert_eq!(state.showcmd(), "g");
        assert_eq!(
            apply_list_motion(KeyCode::Char('g'), KeyModifiers::NONE, view(12), &mut state, true),
            MotionOutcome::Moved(0)
        );
        assert!(!state.is_pending());
    }

    #[test]
    fn handles_half_and_full_page_and_viewport_hml() {
        let mut state = MotionState::default();
        let view = |offset, selected| ListView {
            len: 50,
            offset,
            visible: 10,
            selected,
        };
        assert_eq!(
            apply_list_motion(KeyCode::Char('d'), KeyModifiers::CONTROL, view(0, 2), &mut state, true),
            MotionOutcome::Moved(7)
        );
        assert_eq!(
            apply_list_motion(KeyCode::Char('u'), KeyModifiers::CONTROL, view(0, 7), &mut state, true),
            MotionOutcome::Moved(2)
        );
        assert_eq!(
            apply_list_motion(KeyCode::Char('f'), KeyModifiers::CONTROL, view(0, 2), &mut state, true),
            MotionOutcome::Moved(12)
        );
        assert_eq!(
            apply_list_motion(KeyCode::Char('b'), KeyModifiers::CONTROL, view(10, 12), &mut state, true),
            MotionOutcome::Moved(2)
        );
        assert_eq!(
            apply_list_motion(KeyCode::Char('H'), KeyModifiers::SHIFT, view(10, 15), &mut state, true),
            MotionOutcome::Moved(10)
        );
        assert_eq!(
            apply_list_motion(KeyCode::Char('M'), KeyModifiers::SHIFT, view(10, 10), &mut state, true),
            MotionOutcome::Moved(14)
        );
        assert_eq!(
            apply_list_motion(KeyCode::Char('L'), KeyModifiers::SHIFT, view(10, 10), &mut state, true),
            MotionOutcome::Moved(19)
        );
    }

    #[test]
    fn disables_count_digits_when_allow_count_is_false() {
        let mut state = MotionState::default();
        let view = ListView {
            len: 5,
            offset: 0,
            visible: 5,
            selected: 0,
        };
        assert_eq!(
            apply_list_motion(KeyCode::Char('2'), KeyModifiers::NONE, view, &mut state, false),
            MotionOutcome::Unhandled
        );
        assert!(!state.is_pending());
    }

    #[test]
    fn clears_pending_g_and_passes_through_unmatched_key() {
        let mut state = MotionState::default();
        let view = ListView {
            len: 5,
            offset: 0,
            visible: 5,
            selected: 0,
        };
        assert_eq!(
            apply_list_motion(KeyCode::Char('g'), KeyModifiers::NONE, view, &mut state, true),
            MotionOutcome::Pending
        );
        assert_eq!(
            apply_list_motion(KeyCode::Char('q'), KeyModifiers::NONE, view, &mut state, true),
            MotionOutcome::Unhandled
        );
        assert!(!state.is_pending());
    }

    #[test]
    fn find_match_wraps_forward_and_backward() {
        let rows = ["Alpha", "Beta", "Gamma", "beta two"];
        let get = |i: usize| rows[i];
        assert_eq!(find_match_index(get, rows.len(), 0, "beta", true, true), Some(1));
        assert_eq!(find_match_index(get, rows.len(), 1, "beta", true, false), Some(3));
        assert_eq!(find_match_index(get, rows.len(), 3, "beta", true, false), Some(1));
        assert_eq!(find_match_index(get, rows.len(), 1, "beta", false, false), Some(3));
        assert_eq!(find_match_index(get, rows.len(), 0, "zzz", true, true), None);
    }

    #[test]
    fn sync_viewport_tracks_selection_and_clamps_bounds() {
        let mut selected = 15;
        let mut offset = 0;
        sync_viewport(&mut selected, &mut offset, 20, 5);
        assert_eq!(selected, 15);
        assert_eq!(offset, 11);

        selected = 2;
        sync_viewport(&mut selected, &mut offset, 20, 5);
        assert_eq!(offset, 2);

        selected = 99;
        sync_viewport(&mut selected, &mut offset, 4, 10);
        assert_eq!(selected, 3);
        assert_eq!(offset, 0);
    }
}
