//! Optional Omarchy / Hyprland workspace isolation for JobFinder's visible scan browser
//! (`Showing::Window`, used for sites like Indeed that block headless browsers).
//!
//! Defaults to workspace `9` silently (`no_initial_focus`, `render_unfocused`) so background
//! scans never interrupt the user, while still letting them press `Super + 9` to inspect a
//! Cloudflare check. Persisted per machine in `~/.config/JobFinder/omarchy-browser.json`.

use std::path::PathBuf;

use serde::{Deserialize, Serialize};

/// Wayland `app_id` / Hyprland window `class` assigned to JobFinder's scan browser window.
pub const SCAN_WINDOW_CLASS: &str = "jobfinder-scan";

/// `CHROME_DESKTOP` value paired with `--class` so Chromium/Chrome on Wayland emits
/// `set_app_id("jobfinder-scan")`.
pub const SCAN_DESKTOP_ID: &str = "jobfinder-scan.desktop";

/// Default Hyprland workspace for JobFinder's scan browser window on Omarchy.
pub const DEFAULT_WORKSPACE: &str = "9";

/// Named Hyprland rule updated dynamically via `hyprctl eval` (idempotent; no config edits).
#[cfg(any(target_os = "linux", test))]
const HYPRLAND_RULE_NAME: &str = "jobfinder-scan-browser";

/// Where JobFinder's visible scan browser window should open on Hyprland.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ScanWorkspace {
    /// Route silently to a numbered or special workspace (e.g. `"9"`, `"special:jobfinder"`).
    Workspace(String),
    /// Leave Hyprland routing disabled so the window opens on the current workspace.
    Current,
}

impl Default for ScanWorkspace {
    fn default() -> Self {
        Self::Workspace(DEFAULT_WORKSPACE.to_string())
    }
}

impl ScanWorkspace {
    /// Human-readable label for setup summaries and integration menus.
    pub fn label(&self) -> String {
        match self {
            Self::Workspace(ws) if ws == "special:scratchpad" => "Omarchy scratchpad (silent · Super + S)".into(),
            Self::Workspace(ws) if ws.starts_with("special:") => format!("{ws} (silent special workspace)"),
            Self::Workspace(ws) if ws.chars().all(|c| c.is_ascii_digit()) => {
                format!("Workspace {ws} (silent · Super + {ws})")
            }
            Self::Workspace(ws) => format!("Workspace {ws} (silent)"),
            Self::Current => "Current workspace (no isolation)".into(),
        }
    }

    /// Parse and validate a workspace specification.
    ///
    /// Accepts `"current"` / `"none"` / `""`, positive numbers (`"1"`–`"99"`),
    /// `"special:<name>"`, or `"name:<name>"` with safe identifier characters only.
    pub fn parse(raw: &str) -> Result<Self, String> {
        let trimmed = raw.trim();
        if trimmed.is_empty()
            || trimmed.eq_ignore_ascii_case("current")
            || trimmed.eq_ignore_ascii_case("none")
        {
            return Ok(Self::Current);
        }
        if let Some(num) = trimmed.parse::<u32>().ok().filter(|&n| (1..=99).contains(&n)) {
            return Ok(Self::Workspace(num.to_string()));
        }
        if let Some(name) = trimmed
            .strip_prefix("special:")
            .or_else(|| trimmed.strip_prefix("name:"))
            && !name.is_empty()
            && name.len() <= 32
            && name
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_'))
        {
            return Ok(Self::Workspace(trimmed.to_string()));
        }
        Err("Enter a workspace number (1–99), special:<name> (e.g. special:jobfinder), or 'current'.".into())
    }
}

#[derive(Debug, Serialize, Deserialize)]
struct StoredConfig {
    workspace: Option<String>,
}

fn config_path() -> Option<PathBuf> {
    Some(
        dirs::config_dir()
            .unwrap_or_else(crate::db::users_data_folder)
            .join(crate::db::FOLDER)
            .join("omarchy-browser.json"),
    )
}

/// Whether this session is running under Hyprland.
pub fn hyprland_available() -> bool {
    #[cfg(target_os = "linux")]
    {
        std::env::var_os("HYPRLAND_INSTANCE_SIGNATURE").is_some_and(|v| !v.is_empty())
    }
    #[cfg(not(target_os = "linux"))]
    {
        false
    }
}

/// Whether this session is running on Omarchy + Hyprland.
pub fn omarchy_hyprland() -> bool {
    #[cfg(target_os = "linux")]
    {
        if !hyprland_available() {
            return false;
        }
        std::env::var_os("OMARCHY_PATH").is_some_and(|v| !v.is_empty())
            || std::path::Path::new("/usr/share/omarchy").is_dir()
            || dirs::config_dir().is_some_and(|d| d.join("omarchy").is_dir())
    }
    #[cfg(not(target_os = "linux"))]
    {
        false
    }
}

/// The explicitly saved scan-browser workspace choice, if the user has configured one.
pub fn configured() -> Option<ScanWorkspace> {
    let path = config_path()?;
    let bytes = std::fs::read(path).ok()?;
    let stored: StoredConfig = serde_json::from_slice(&bytes).ok()?;
    match stored.workspace {
        None => Some(ScanWorkspace::Current),
        Some(raw) => ScanWorkspace::parse(&raw).ok(),
    }
}

/// The active scan-browser workspace choice: saved preference, or default workspace `9`.
pub fn effective() -> ScanWorkspace {
    configured().unwrap_or_default()
}

/// Persist the scan-browser workspace choice and apply the live Hyprland rule if active.
pub fn save(choice: &ScanWorkspace) -> Result<(), String> {
    let path = config_path().ok_or("Could not locate JobFinder's configuration directory.")?;
    let stored = StoredConfig {
        workspace: match choice {
            ScanWorkspace::Workspace(ws) => Some(ws.clone()),
            ScanWorkspace::Current => None,
        },
    };
    let bytes = serde_json::to_vec_pretty(&stored).map_err(|e| e.to_string())?;
    let folder = path
        .parent()
        .ok_or("Could not determine configuration parent directory.")?;
    let temp = path.with_extension(format!("{}.tmp", std::process::id()));
    let result = std::fs::create_dir_all(folder)
        .and_then(|()| std::fs::write(&temp, bytes))
        .and_then(|()| std::fs::rename(&temp, &path));
    if result.is_err() {
        let _ = std::fs::remove_file(&temp);
    }
    result.map_err(|e| format!("Could not save {}: {e}", path.display()))?;
    if hyprland_available() {
        apply_hyprland_rule(choice)?;
    }
    Ok(())
}

/// Build the Hyprland Lua expression registering or disabling JobFinder's named scan window rule.
#[cfg(any(target_os = "linux", test))]
fn hyprland_lua(choice: &ScanWorkspace) -> String {
    match choice {
        ScanWorkspace::Workspace(ws) => format!(
            "hl.window_rule({{ name = \"{HYPRLAND_RULE_NAME}\", enabled = true, match = {{ class = \"^{SCAN_WINDOW_CLASS}$\" }}, workspace = \"{ws} silent\", no_initial_focus = true, render_unfocused = true }})"
        ),
        ScanWorkspace::Current => format!(
            "hl.window_rule({{ name = \"{HYPRLAND_RULE_NAME}\", enabled = false }})"
        ),
    }
}

/// Apply or disable the live named Hyprland window rule via `hyprctl eval`.
pub fn apply_hyprland_rule(choice: &ScanWorkspace) -> Result<(), String> {
    #[cfg(target_os = "linux")]
    {
        if !hyprland_available() {
            return Ok(());
        }
        let lua = hyprland_lua(choice);
        let output = std::process::Command::new("hyprctl")
            .args(["eval", &lua])
            .output()
            .map_err(|e| format!("Could not run hyprctl: {e}"))?;
        if output.status.success() {
            Ok(())
        } else {
            let err = String::from_utf8_lossy(&output.stderr).trim().to_owned();
            let out = String::from_utf8_lossy(&output.stdout).trim().to_owned();
            let detail = if !err.is_empty() { err } else { out };
            Err(format!("Hyprland did not accept the scan-browser rule: {detail}"))
        }
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = choice;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_to_workspace_9() {
        assert_eq!(ScanWorkspace::default(), ScanWorkspace::Workspace("9".into()));
    }

    #[test]
    fn parses_numbered_special_and_current_workspaces() {
        assert_eq!(ScanWorkspace::parse("9").unwrap(), ScanWorkspace::Workspace("9".into()));
        assert_eq!(
            ScanWorkspace::parse("special:jobfinder").unwrap(),
            ScanWorkspace::Workspace("special:jobfinder".into())
        );
        assert_eq!(
            ScanWorkspace::parse("special:scratchpad").unwrap(),
            ScanWorkspace::Workspace("special:scratchpad".into())
        );
        assert_eq!(ScanWorkspace::parse("current").unwrap(), ScanWorkspace::Current);
        assert_eq!(ScanWorkspace::parse("").unwrap(), ScanWorkspace::Current);
    }

    #[test]
    fn rejects_unsafe_or_invalid_workspace_values() {
        for bad in ["0", "100", "9\" }) --", "special:", "special:foo bar", "foo\nbar"] {
            assert!(ScanWorkspace::parse(bad).is_err(), "should reject {bad:?}");
        }
    }

    #[test]
    fn generates_valid_named_hyprland_lua_rules() {
        let on = hyprland_lua(&ScanWorkspace::Workspace("9".into()));
        assert!(on.contains("name = \"jobfinder-scan-browser\""));
        assert!(on.contains("class = \"^jobfinder-scan$\""));
        assert!(on.contains("workspace = \"9 silent\""));
        assert!(on.contains("no_initial_focus = true"));
        assert!(on.contains("render_unfocused = true"));

        let off = hyprland_lua(&ScanWorkspace::Current);
        assert!(off.contains("name = \"jobfinder-scan-browser\""));
        assert!(off.contains("enabled = false"));
    }
}
