//! App-wide user preferences persisted in `app_preferences` (migration 0030).
//! Currently stores the default folder offered when saving PDFs (applications, résumés, CVs,
//! and job ads), defaulting to `~/Documents`.

use std::path::{Path, PathBuf};

use sqlx::SqlitePool;

use crate::service_error::{ErrorKind, ServiceError};

const PDF_SAVE_DIR_KEY: &str = "pdf_save_dir";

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
}
