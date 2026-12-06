//! Status shared by the desktop, scheduled process and optional shell widget.
use super::scan_lock::LOCK_SUFFIX;
use serde::Serialize;
use sqlx::SqlitePool;
use std::path::Path;

#[derive(Serialize)]
pub struct Snapshot {
    pub origin: Option<String>,
    pub started_at: Option<i64>,
    pub last_provider: Option<String>,
    pub snoozed_until: Option<i64>,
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
    let (mut origin, mut started_at, mut last_provider, snoozed_until) = sqlx::query_as::<_,(Option<String>, Option<i64>, Option<String>, Option<i64>)>(
        "SELECT origin, started_at, last_provider, CASE WHEN snooze_until > unixepoch() THEN snooze_until END FROM scan_preferences WHERE id=1"
    ).fetch_one(db).await?;
    let mut lock = path.as_os_str().to_owned();
    lock.push(LOCK_SUFFIX);
    let held = match std::fs::File::open(lock) {
        Ok(file) => match file.try_lock_shared() {
            Ok(()) => false,
            Err(std::fs::TryLockError::WouldBlock) => true,
            Err(std::fs::TryLockError::Error(e)) => return Err(e.into()),
        },
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => false,
        Err(e) => return Err(e.into()),
    };
    if !held {
        origin = None;
        started_at = None;
        last_provider = None;
    }
    Ok(Snapshot {
        origin,
        started_at,
        last_provider,
        snoozed_until,
    })
}
