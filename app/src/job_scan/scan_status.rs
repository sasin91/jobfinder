//! Status shared by the desktop, scheduled process and optional shell widget.
use super::scan_lock;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sqlx::{Row, SqlitePool};
use std::path::Path;

#[derive(Serialize)]
pub struct Snapshot {
    pub origin: Option<String>,
    pub started_at: Option<i64>,
    pub last_provider: Option<String>,
    pub snoozed_until: Option<i64>,
    pub activity: Option<Activity>,
    pub paused: bool,
    pub stopping: bool,
}

#[derive(Deserialize, Serialize)]
pub struct Activity {
    pub phase: String,
    pub searches: Option<Progress>,
    pub posts: Option<Progress>,
    pub model: Option<Model>,
    #[serde(default)]
    pub waiting_for_game: bool,
    #[serde(default)]
    paused: bool,
    #[serde(default)]
    stopping: bool,
}

#[derive(Deserialize, Serialize)]
pub struct Progress {
    pub completed: usize,
    pub total: usize,
}

#[derive(Deserialize, Serialize)]
pub struct Model {
    pub provider: String,
    pub name: String,
    pub reason: String,
}

/// Publishes only from the lock owner's scan, including its task-local children.
async fn update(patch: Value) {
    if let Some(db) = crate::task_scope::read(|scope| scope.scan.clone()).flatten()
        && let Err(error) = sqlx::query(
            "UPDATE scan_preferences SET activity=json_patch(activity, ?) WHERE id=1 AND activity IS NOT NULL",
        )
        .bind(patch.to_string())
        .execute(&db)
        .await
    {
        crate::log_line!("job_scan: could not publish activity: {error}");
    }
}

pub(crate) async fn phase(phase: &str) {
    update(json!({"phase": phase, "model": null, "waiting_for_game": false})).await;
}

pub(crate) async fn searches(completed: usize, total: usize) {
    update(json!({"searches": Progress { completed, total }, "posts": null})).await;
}

pub(crate) async fn posts(completed: usize, total: usize) {
    update(json!({"posts": Progress { completed, total }})).await;
}

pub(crate) async fn waiting(waiting: bool) {
    update(json!({"waiting_for_game": waiting})).await;
}

pub(crate) async fn selected_model(provider: &str, name: &str, reason: &str) {
    update(json!({"model": Model {
        provider: provider.into(),
        name: name.chars().filter(|ch| !ch.is_control()).take(160).collect(),
        reason: reason.into(),
    }}))
    .await;
}

pub(crate) async fn controls(paused: bool, stopping: bool) {
    update(json!({"paused": paused, "stopping": stopping})).await;
}

pub async fn snooze(db: &SqlitePool) -> sqlx::Result<()> {
    sqlx::query("UPDATE scan_preferences SET snooze_until=unixepoch()+3600 WHERE id=1")
        .execute(db)
        .await?;
    Ok(())
}

pub async fn snoozed(db: &SqlitePool) -> sqlx::Result<bool> {
    sqlx::query_scalar("SELECT snooze_until > unixepoch() FROM scan_preferences WHERE id=1")
        .fetch_one(db)
        .await
}

/// Check before initializing model, key and schedule services. Older databases
/// have no snooze preference until the normal startup migration runs.
pub async fn snoozed_file(path: &Path) -> sqlx::Result<bool> {
    let db = SqlitePool::connect_with(sqlx::sqlite::SqliteConnectOptions::new().filename(path).read_only(true)).await?;
    let migrated: bool =
        sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name='scan_preferences')")
            .fetch_one(&db)
            .await?;
    if migrated { snoozed(&db).await } else { Ok(false) }
}

pub async fn snapshot(db: &SqlitePool, path: &Path) -> Result<Snapshot, Box<dyn std::error::Error>> {
    let row = sqlx::query("SELECT *, CASE WHEN snooze_until > unixepoch() THEN snooze_until END AS snoozed_until FROM scan_preferences WHERE id=1")
        .fetch_one(db)
        .await?;
    let snoozed_until = row.try_get("snoozed_until")?;
    let origin: Option<String> = row.try_get("origin")?;
    let active = origin.is_some() && scan_lock::held_file(path)?;
    if !active {
        return Ok(Snapshot {
            origin: None,
            started_at: None,
            last_provider: None,
            snoozed_until,
            activity: None,
            paused: false,
            stopping: false,
        });
    }
    // Read-only widget commands also work before the desktop runs the activity migration.
    let activity: Option<Activity> = row
        .try_get::<Option<String>, _>("activity")
        .ok()
        .flatten()
        .and_then(|value| serde_json::from_str(&value).ok());
    Ok(Snapshot {
        origin,
        started_at: row.try_get("started_at")?,
        last_provider: row.try_get("last_provider")?,
        snoozed_until,
        paused: scan_lock::request_exists(path, scan_lock::PAUSE_SUFFIX)
            || activity.as_ref().is_some_and(|state| state.paused),
        stopping: scan_lock::request_exists(path, scan_lock::STOP_SUFFIX)
            || activity.as_ref().is_some_and(|state| state.stopping),
        activity,
    })
}
