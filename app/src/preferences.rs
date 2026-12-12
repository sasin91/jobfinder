//! App-wide user preferences persisted in `app_preferences` (migration 0030).
//! Stores the default folder offered when saving PDFs (`pdf_save_dir`, defaulting to
//! `~/Documents`) and the user's preferred external editor (`preferred_editor`, defaulting to
//! `$VISUAL` / `$EDITOR` / `nvim` / `nano`).

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use sqlx::SqlitePool;

use crate::service_error::{ErrorKind, ServiceError};

const PDF_SAVE_DIR_KEY: &str = "pdf_save_dir";
const PREFERRED_EDITOR_KEY: &str = "preferred_editor";

/// Terminal editors that need a terminal emulator when launched from the desktop GUI.
const TERMINAL_EDITORS: &[&str] = &[
    "nvim", "vim", "vi", "nano", "hx", "helix", "kak", "micro", "joe", "mg", "jed",
];

/// The default directory offered when saving PDFs: the user's Documents folder (`~/Documents`).
pub fn default_pdf_save_dir() -> PathBuf {
    dirs::document_dir()
        .or_else(|| dirs::home_dir().map(|home| home.join("Documents")))
        .unwrap_or_else(|| PathBuf::from("."))
}

/// Expands a leading `~` or `~/` (or `~\`) against the user's home directory.
pub fn expand_tilde(raw: &str) -> PathBuf {
    let trimmed = raw.trim();
    if trimmed == "~" {
        return dirs::home_dir().unwrap_or_else(|| PathBuf::from(trimmed));
    }
    if let Some(rest) = trimmed.strip_prefix("~/").or_else(|| trimmed.strip_prefix("~\\"))
        && let Some(home) = dirs::home_dir()
    {
        return home.join(rest);
    }
    PathBuf::from(trimmed)
}

/// Parses a user-entered PDF save folder. Empty input means "use default (`~/Documents`)".
pub fn parse_pdf_save_dir(input: &str) -> Result<Option<PathBuf>, String> {
    let trimmed = input.trim();
    if trimmed.is_empty() {
        return Ok(None);
    }
    if trimmed.contains('\0') {
        return Err("Enter a valid folder path without null characters.".into());
    }
    Ok(Some(expand_tilde(trimmed)))
}

/// Returns the saved PDF save directory if the user has explicitly saved one, or `None` if unset.
pub async fn saved_pdf_save_dir(db: &SqlitePool) -> sqlx::Result<Option<PathBuf>> {
    let raw: Option<String> = sqlx::query_scalar("SELECT value FROM app_preferences WHERE name = ?1")
        .bind(PDF_SAVE_DIR_KEY)
        .fetch_optional(db)
        .await?;
    Ok(raw
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
        .map(|value| expand_tilde(&value)))
}

/// Returns the effective PDF save directory: the saved setting, falling back to `~/Documents`.
pub async fn pdf_save_dir(db: &SqlitePool) -> PathBuf {
    saved_pdf_save_dir(db)
        .await
        .ok()
        .flatten()
        .unwrap_or_else(default_pdf_save_dir)
}

/// Saves the default PDF save directory. An empty string clears the saved override so the
/// default (`~/Documents`) is used. Returns the effective directory now in effect.
pub async fn save_pdf_save_dir(db: &SqlitePool, raw: &str) -> Result<PathBuf, ServiceError> {
    let parsed = parse_pdf_save_dir(raw).map_err(|why| ServiceError::new(ErrorKind::Invalid, why))?;
    match parsed {
        None => {
            sqlx::query("DELETE FROM app_preferences WHERE name = ?1")
                .bind(PDF_SAVE_DIR_KEY)
                .execute(db)
                .await?;
            Ok(default_pdf_save_dir())
        }
        Some(path) => {
            let stored = path.to_string_lossy().into_owned();
            sqlx::query(
                "INSERT INTO app_preferences (name, value) VALUES (?1, ?2) \
                 ON CONFLICT(name) DO UPDATE SET value = excluded.value",
            )
            .bind(PDF_SAVE_DIR_KEY)
            .bind(&stored)
            .execute(db)
            .await?;
            Ok(path)
        }
    }
}

/// Saves an explicit `Path` as the default PDF save directory.
pub async fn save_pdf_save_dir_path(db: &SqlitePool, path: &Path) -> Result<PathBuf, ServiceError> {
    let raw = path.to_string_lossy();
    save_pdf_save_dir(db, &raw).await
}

/// Checks whether `program` exists on `PATH` (or as an explicit file path).
fn program_on_path(program: &str) -> bool {
    let path = Path::new(program);
    if path.components().count() > 1 {
        return path.is_file();
    }
    let Some(env_path) = std::env::var_os("PATH") else {
        return false;
    };
    std::env::split_paths(&env_path).any(|dir| dir.join(program).is_file())
}

/// The default external editor when none is saved in `app_preferences`: `$VISUAL`, then `$EDITOR`,
/// then `nvim` if installed, else `notepad` (Windows) or `nano` (Unix).
pub fn default_preferred_editor() -> String {
    if let Some(env) = std::env::var("VISUAL")
        .ok()
        .filter(|v| !v.trim().is_empty())
        .or_else(|| std::env::var("EDITOR").ok().filter(|v| !v.trim().is_empty()))
    {
        return env.trim().to_string();
    }
    if cfg!(windows) {
        "notepad".to_string()
    } else if program_on_path("nvim") {
        "nvim".to_string()
    } else {
        "nano".to_string()
    }
}

/// Parses a user-entered editor command. Empty input means "use default (`$VISUAL` / `$EDITOR`)".
pub fn parse_preferred_editor(input: &str) -> Result<Option<String>, String> {
    let trimmed = input.trim();
    if trimmed.is_empty() {
        return Ok(None);
    }
    if trimmed.contains('\0') || trimmed.contains('\n') || trimmed.contains('\r') {
        return Err("Enter a single-line editor command without control characters.".into());
    }
    Ok(Some(trimmed.to_string()))
}

/// Returns the saved editor command if explicitly configured, or `None` if unset.
pub async fn saved_preferred_editor(db: &SqlitePool) -> sqlx::Result<Option<String>> {
    let raw: Option<String> = sqlx::query_scalar("SELECT value FROM app_preferences WHERE name = ?1")
        .bind(PREFERRED_EDITOR_KEY)
        .fetch_optional(db)
        .await?;
    Ok(raw
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty()))
}

/// Returns the effective external editor command: saved setting, falling back to
/// `default_preferred_editor()`.
pub async fn preferred_editor(db: &SqlitePool) -> String {
    saved_preferred_editor(db)
        .await
        .ok()
        .flatten()
        .unwrap_or_else(default_preferred_editor)
}

/// Saves the preferred external editor command. An empty string clears the override so the default
/// (`$VISUAL` / `$EDITOR` / `nvim` / `nano`) is used. Returns the effective editor command.
pub async fn save_preferred_editor(db: &SqlitePool, raw: &str) -> Result<String, ServiceError> {
    let parsed = parse_preferred_editor(raw).map_err(|why| ServiceError::new(ErrorKind::Invalid, why))?;
    match parsed {
        None => {
            sqlx::query("DELETE FROM app_preferences WHERE name = ?1")
                .bind(PREFERRED_EDITOR_KEY)
                .execute(db)
                .await?;
            Ok(default_preferred_editor())
        }
        Some(editor) => {
            sqlx::query(
                "INSERT INTO app_preferences (name, value) VALUES (?1, ?2) \
                 ON CONFLICT(name) DO UPDATE SET value = excluded.value",
            )
            .bind(PREFERRED_EDITOR_KEY)
            .bind(&editor)
            .execute(db)
            .await?;
            Ok(editor)
        }
    }
}

/// Splits an editor command string into `(program, args)`.
pub fn split_editor_command(command: &str) -> (&str, Vec<&str>) {
    let mut parts = command.split_whitespace();
    let program = parts.next().unwrap_or(if cfg!(windows) { "notepad" } else { "vi" });
    (program, parts.collect())
}

/// Whether `command` invokes a terminal editor that requires a terminal window when launched from
/// a GUI process.
pub fn is_terminal_editor(command: &str) -> bool {
    let (program, args) = split_editor_command(command);
    let stem = Path::new(program)
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or(program)
        .to_ascii_lowercase();
    if TERMINAL_EDITORS.contains(&stem.as_str()) {
        return true;
    }
    stem == "emacs" && args.iter().any(|arg| *arg == "-nw" || *arg == "--no-window-system")
}

/// Opens `initial` in the configured external editor from a GUI process, waits for the editor to
/// close, and returns the updated text. On Linux, terminal editors like `nvim` are wrapped in the
/// user's terminal emulator (`$TERMINAL`, `xdg-terminal-exec`, `ghostty`, `alacritty`, `kitty`,
/// `foot`, `wezterm`, `x-terminal-emulator`).
pub fn edit_text_from_gui(initial: &str, suffix: &str, editor_command: &str) -> Result<String, String> {
    let mut temp = tempfile::Builder::new()
        .prefix("jobfinder-")
        .suffix(suffix)
        .tempfile()
        .map_err(|e| format!("Could not create a temporary file for the editor: {e}"))?;
    std::io::Write::write_all(&mut temp, initial.as_bytes())
        .and_then(|()| std::io::Write::flush(&mut temp))
        .map_err(|e| format!("Could not write the draft to the temporary file: {e}"))?;
    let path = temp.path().to_path_buf();

    let (program, args) = split_editor_command(editor_command);
    let status = if !cfg!(windows) && is_terminal_editor(editor_command) {
        run_in_terminal_window(program, &args, &path)?
    } else {
        Command::new(program)
            .args(&args)
            .arg(&path)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .map_err(|e| format!("Could not launch editor \"{program}\": {e}"))?
    };

    if !status.success() {
        return Err(format!("Editor \"{program}\" exited with status {status}."));
    }
    std::fs::read_to_string(&path).map_err(|e| format!("Could not read back the edited draft: {e}"))
}

fn run_in_terminal_window(program: &str, args: &[&str], path: &Path) -> Result<std::process::ExitStatus, String> {
    let mut candidates: Vec<(String, Vec<String>)> = Vec::new();
    if let Ok(term) = std::env::var("TERMINAL")
        && !term.trim().is_empty()
    {
        let (bin, extra) = split_editor_command(term.trim());
        let mut targs: Vec<String> = extra.into_iter().map(String::from).collect();
        targs.push("-e".to_string());
        candidates.push((bin.to_string(), targs));
    }
    for (bin, flag) in [
        ("xdg-terminal-exec", None),
        ("ghostty", Some("-e")),
        ("alacritty", Some("-e")),
        ("kitty", Some("-e")),
        ("foot", None),
        ("wezterm", Some("start")),
        ("x-terminal-emulator", Some("-e")),
    ] {
        let mut targs = Vec::new();
        if let Some(f) = flag {
            targs.push(f.to_string());
            if bin == "wezterm" {
                targs.push("--".to_string());
            }
        }
        candidates.push((bin.to_string(), targs));
    }

    for (term, term_args) in candidates {
        if !program_on_path(&term) {
            continue;
        }
        let mut cmd = Command::new(&term);
        cmd.args(&term_args).arg(program).args(args).arg(path);
        return cmd
            .status()
            .map_err(|e| format!("Could not open {program} in {term}: {e}"));
    }
    Err(format!(
        "\"{program}\" is a terminal editor, but no terminal emulator was found on PATH. Set $TERMINAL or choose a GUI editor (e.g. code --wait) in Settings."
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_pdf_dir_ends_with_documents_when_home_exists() {
        let dir = default_pdf_save_dir();
        if dirs::document_dir().is_none() && dirs::home_dir().is_some() {
            assert!(dir.ends_with("Documents"), "expected ~/Documents, got {}", dir.display());
        } else {
            assert!(!dir.as_os_str().is_empty());
        }
    }

    #[test]
    fn expand_tilde_expands_home_prefix_and_preserves_plain_paths() {
        if let Some(home) = dirs::home_dir() {
            assert_eq!(expand_tilde("~"), home);
            assert_eq!(expand_tilde("~/Documents"), home.join("Documents"));
            assert_eq!(expand_tilde("  ~/Documents/PDFs  "), home.join("Documents/PDFs"));
        }
        assert_eq!(expand_tilde("/tmp/pdfs"), PathBuf::from("/tmp/pdfs"));
    }

    #[test]
    fn parse_pdf_save_dir_handles_empty_valid_and_nul() {
        assert_eq!(parse_pdf_save_dir("   "), Ok(None));
        assert!(parse_pdf_save_dir("/tmp/out").unwrap().is_some());
        assert!(parse_pdf_save_dir("/tmp/\0bad").is_err());
    }

    #[tokio::test]
    async fn pdf_save_dir_defaults_saves_and_resets() {
        let db = crate::db::open_in_memory().await.unwrap();
        assert_eq!(saved_pdf_save_dir(&db).await.unwrap(), None);
        assert_eq!(pdf_save_dir(&db).await, default_pdf_save_dir());

        let saved = save_pdf_save_dir(&db, "/tmp/jobfinder-pdfs").await.unwrap();
        assert_eq!(saved, PathBuf::from("/tmp/jobfinder-pdfs"));
        assert_eq!(
            saved_pdf_save_dir(&db).await.unwrap(),
            Some(PathBuf::from("/tmp/jobfinder-pdfs"))
        );
        assert_eq!(pdf_save_dir(&db).await, PathBuf::from("/tmp/jobfinder-pdfs"));

        // Clearing resets back to default
        let reset = save_pdf_save_dir(&db, "").await.unwrap();
        assert_eq!(reset, default_pdf_save_dir());
        assert_eq!(saved_pdf_save_dir(&db).await.unwrap(), None);
    }

    #[test]
    fn preferred_editor_parsing_and_terminal_detection() {
        assert_eq!(parse_preferred_editor("  "), Ok(None));
        assert_eq!(parse_preferred_editor(" nvim "), Ok(Some("nvim".into())));
        assert!(parse_preferred_editor("nvim\nrm").is_err());
        assert!(is_terminal_editor("nvim"));
        assert!(is_terminal_editor("/usr/bin/nvim -u NONE"));
        assert!(is_terminal_editor("emacs -nw"));
        assert!(!is_terminal_editor("code --wait"));
        assert!(!is_terminal_editor("zed --wait"));
    }

    #[tokio::test]
    async fn preferred_editor_defaults_saves_and_resets() {
        let db = crate::db::open_in_memory().await.unwrap();
        assert_eq!(saved_preferred_editor(&db).await.unwrap(), None);
        assert_eq!(preferred_editor(&db).await, default_preferred_editor());

        let saved = save_preferred_editor(&db, "nvim").await.unwrap();
        assert_eq!(saved, "nvim");
        assert_eq!(saved_preferred_editor(&db).await.unwrap().as_deref(), Some("nvim"));
        assert_eq!(preferred_editor(&db).await, "nvim");

        let reset = save_preferred_editor(&db, "").await.unwrap();
        assert_eq!(reset, default_preferred_editor());
        assert_eq!(saved_preferred_editor(&db).await.unwrap(), None);
    }
}
