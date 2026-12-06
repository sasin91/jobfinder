//! The explicitly selected gaming provider. A saved key alone never enables standby.
use super::Playing;
use crate::account::account_model::{self, KeyFor};
use crate::context::Context;
use crate::llm::{ANTHROPIC, OPENAI};
use crate::service_error::ServiceError;

/// Work moved to a cloud key while a game runs.
pub struct StandIn {
    /// The cloud key, on its own model.
    pub key: KeyFor,
    /// Why a game counts as running.
    pub playing: Playing,
}

pub async fn selected(db: &sqlx::SqlitePool) -> sqlx::Result<Option<String>> {
    sqlx::query_scalar("SELECT gaming_provider FROM scan_preferences WHERE id = 1")
        .fetch_one(db)
        .await
}

pub async fn choose(context: &Context, provider: &str) -> Result<String, ServiceError> {
    if !provider.is_empty() && ![OPENAI, ANTHROPIC].contains(&provider) {
        return Err(ServiceError::failed("gaming", "Choose a saved cloud provider."));
    }
    sqlx::query("UPDATE scan_preferences SET gaming_provider = ? WHERE id = 1")
        .bind((!provider.is_empty()).then_some(provider))
        .execute(context.db())
        .await?;
    Ok("Gaming preference saved.".into())
}

pub async fn now(context: &Context) -> Result<Option<StandIn>, ServiceError> {
    let Some(playing) = context.game_mode.why_running() else {
        return Ok(None);
    };
    let Some(provider) = selected(context.db()).await? else {
        return Ok(None);
    };
    let key = account_model::key_of(context.db(), &context.key_vault, &provider)
        .await
        .map_err(|_| ServiceError::failed("gaming", "Selected gaming key is unavailable."))?;
    Ok(key
        .filter(|key| !key.api_key.is_empty())
        .map(|key| StandIn { key, playing }))
}

/// Recheck both game detection and the saved preference while waiting. A snooze
/// or task-manager stop wakes an in-flight scan through the normal stop signal.
pub async fn wait(context: &Context) -> Result<Option<StandIn>, ServiceError> {
    loop {
        if !context.game_mode.running() {
            return Ok(None);
        }
        if let Some(chosen) = now(context).await? {
            return Ok(Some(chosen));
        }
        tokio::select! {
            () = tokio::time::sleep(std::time::Duration::from_secs(2)) => (),
            () = crate::task_manager::running_work::until_stop_asked() => {
                return Err(ServiceError::failed("gaming", "Stopped while waiting for gaming to end."));
            }
        }
    }
}
