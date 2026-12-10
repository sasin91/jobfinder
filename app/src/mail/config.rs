//! Persistent mail settings stored in `mail_preferences`, patterned after Laravel's
//! `config/mail.php`: one chosen driver (`auto`, `tidemail`, `mailto`, or any registered custom
//! driver), per-driver option maps under `driver_config`, and scan digest settings.

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use sqlx::{Row, SqlitePool};

use crate::service_error::{ErrorKind, ServiceError};

/// Auto-detect the best available driver (`tidemail` when installed, else `mailto`).
pub const AUTO_DRIVER: &str = "auto";
pub const DEFAULT_DIGEST_MIN_SCORE: i64 = 70;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MailConfig {
    /// Selected driver id (`"auto"`, `"tidemail"`, `"mailto"`, or a custom registered driver).
    pub driver: String,
    /// Per-driver configuration map keyed by driver id (e.g. `{"tidemail": {"account": "..."}}`).
    pub driver_config: Map<String, Value>,
    /// Email match digests / scan summaries to `digest_to` after scans finish.
    pub digest_enabled: bool,
    /// Recipient address for self-digests. Empty falls back to the active account's own email.
    pub digest_to: String,
    /// Minimum match percentage (0..=100) included in a scan digest.
    pub digest_min_score: i64,
    /// Include saved jobs that closed in scan digests.
    pub digest_include_closed: bool,
}

impl Default for MailConfig {
    fn default() -> Self {
        Self {
            driver: AUTO_DRIVER.to_string(),
            driver_config: Map::new(),
            digest_enabled: false,
            digest_to: String::new(),
            digest_min_score: DEFAULT_DIGEST_MIN_SCORE,
            digest_include_closed: false,
        }
    }
}

impl MailConfig {
    /// Returns the JSON config object for a specific driver (empty object if none saved).
    pub fn options_for(&self, driver: &str) -> Value {
        self.driver_config
            .get(driver)
            .cloned()
            .unwrap_or_else(|| Value::Object(Map::new()))
    }

    /// Sets a string option inside `driver_config[driver][key]`.
    pub fn set_driver_option(&mut self, driver: &str, key: &str, value: impl Into<String>) {
        let entry = self
            .driver_config
            .entry(driver.to_string())
            .or_insert_with(|| Value::Object(Map::new()));
        if !entry.is_object() {
            *entry = Value::Object(Map::new());
        }
        if let Some(map) = entry.as_object_mut() {
            let text = value.into();
            if text.trim().is_empty() {
                map.remove(key);
            } else {
                map.insert(key.to_string(), Value::String(text.trim().to_string()));
            }
        }
    }

    /// Reads a string option from `driver_config[driver][key]`.
    pub fn driver_option_str(&self, driver: &str, key: &str) -> String {
        self.driver_config
            .get(driver)
            .and_then(|v| v.get(key))
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim()
            .to_string()
    }

    /// Validates user-supplied fields before persisting.
    pub fn validate(&self) -> Result<(), ServiceError> {
        let driver = self.driver.trim();
        if driver.is_empty() || driver.len() > 64 {
            return Err(ServiceError::new(ErrorKind::Invalid, "Pick a valid email driver name."));
        }
        if !(0..=100).contains(&self.digest_min_score) {
            return Err(ServiceError::new(
                ErrorKind::Invalid,
                "Digest minimum score must be between 0 and 100.",
            ));
        }
        let to = self.digest_to.trim();
        if !to.is_empty() && (!to.contains('@') || to.contains(char::is_whitespace)) {
            return Err(ServiceError::new(
                ErrorKind::Invalid,
                "Enter a valid email address for match digests (or leave blank to use your account's email).",
            ));
        }
        Ok(())
    }
}

pub async fn load(db: &SqlitePool) -> Result<MailConfig, ServiceError> {
    let row = sqlx::query(
        "SELECT driver, driver_config, digest_enabled, digest_to, digest_min_score, digest_include_closed
         FROM mail_preferences WHERE id = 1",
    )
    .fetch_optional(db)
    .await
    .map_err(|e| ServiceError::internal("mail/config", format!("Couldn't read email preferences: {e}")))?;

    let Some(row) = row else {
        return Ok(MailConfig::default());
    };

    let raw_config: String = row.try_get("driver_config").unwrap_or_else(|_| "{}".to_string());
    let driver_config = serde_json::from_str::<Map<String, Value>>(&raw_config).unwrap_or_default();
    let driver: String = row.try_get("driver").unwrap_or_else(|_| AUTO_DRIVER.to_string());
    let digest_enabled: i64 = row.try_get("digest_enabled").unwrap_or(0);
    let digest_to: String = row.try_get("digest_to").unwrap_or_default();
    let digest_min_score: i64 = row.try_get("digest_min_score").unwrap_or(DEFAULT_DIGEST_MIN_SCORE);
    let digest_include_closed: i64 = row.try_get("digest_include_closed").unwrap_or(0);

    Ok(MailConfig {
        driver: if driver.trim().is_empty() {
            AUTO_DRIVER.to_string()
        } else {
            driver
        },
        driver_config,
        digest_enabled: digest_enabled != 0,
        digest_to,
        digest_min_score: digest_min_score.clamp(0, 100),
        digest_include_closed: digest_include_closed != 0,
    })
}

pub async fn save(db: &SqlitePool, config: &MailConfig) -> Result<(), ServiceError> {
    config.validate()?;
    let json = serde_json::to_string(&config.driver_config)
        .map_err(|e| ServiceError::internal("mail/config", format!("Couldn't serialize email driver config: {e}")))?;
    let now = chrono::Utc::now().timestamp();
    sqlx::query(
        "INSERT INTO mail_preferences
             (id, driver, driver_config, digest_enabled, digest_to, digest_min_score, digest_include_closed, updated_at)
         VALUES (1, ?1, ?2, ?3, ?4, ?5, ?6, ?7)
         ON CONFLICT(id) DO UPDATE SET
             driver = excluded.driver,
             driver_config = excluded.driver_config,
             digest_enabled = excluded.digest_enabled,
             digest_to = excluded.digest_to,
             digest_min_score = excluded.digest_min_score,
             digest_include_closed = excluded.digest_include_closed,
             updated_at = excluded.updated_at",
    )
    .bind(config.driver.trim())
    .bind(json)
    .bind(i64::from(config.digest_enabled))
    .bind(config.digest_to.trim())
    .bind(config.digest_min_score)
    .bind(i64::from(config.digest_include_closed))
    .bind(now)
    .execute(db)
    .await
    .map_err(|e| ServiceError::internal("mail/config", format!("Couldn't save email preferences: {e}")))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db;

    #[tokio::test]
    async fn mail_config_round_trips_in_sqlite() {
        let pool = db::open_in_memory().await.unwrap();
        let initial = load(&pool).await.unwrap();
        assert_eq!(initial.driver, AUTO_DRIVER);
        assert!(!initial.digest_enabled);
        assert_eq!(initial.digest_min_score, DEFAULT_DIGEST_MIN_SCORE);

        let mut updated = initial.clone();
        updated.driver = "tidemail".to_string();
        updated.set_driver_option("tidemail", "account", "acc-1");
        updated.set_driver_option("tidemail", "executable", "/usr/local/bin/tidemail");
        updated.digest_enabled = true;
        updated.digest_to = "me@example.com".to_string();
        updated.digest_min_score = 78;
        updated.digest_include_closed = true;
        save(&pool, &updated).await.unwrap();

        let reloaded = load(&pool).await.unwrap();
        assert_eq!(reloaded, updated);
        assert_eq!(reloaded.driver_option_str("tidemail", "account"), "acc-1");
    }

    #[test]
    fn mail_config_rejects_bad_digest_address_and_score() {
        let mut cfg = MailConfig {
            digest_to: "not-an-email".to_string(),
            ..Default::default()
        };
        assert!(cfg.validate().is_err());

        cfg.digest_to = "valid@example.com".to_string();
        cfg.digest_min_score = 105;
        assert!(cfg.validate().is_err());
    }
}
