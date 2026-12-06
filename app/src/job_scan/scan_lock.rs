//! Whether a job scan runs now: the scan holds a lock for as long as it runs, from listing the
//! posts to the last match, whichever program runs it (Scan now in the app, or the scheduled
//! `jobfinder scan` in a process of its own).
//!
//! On a database file the lock is the operating system's lock on a file beside it
//! ("jobfinder.sqlite.scan.lock"), which the system lets go of when the program that holds it
//! ends, however it ends. A scan cut off by the app being closed so never blocks the next one,
//! and never shows as running. An in-memory database (tests) is only ever seen by its own
//! program, so a flag in its Context does.
//!
//! A scan another JobFinder runs (the schedule's) is stopped from this one's task manager by a
//! file beside the database ("jobfinder.sqlite.scan.stop"): the scan looks for it every
//! STOP_LOOK_EVERY and stops as the task manager stops one of its own. It is paused the same way,
//! by a file there for as long as it is to stay paused ("jobfinder.sqlite.scan.pause").

use std::fs::{File, OpenOptions, TryLockError};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use crate::context::Context;

/// What is added to the database file's name for the lock's file.
pub const LOCK_SUFFIX: &str = ".scan.lock";

/// What is added to the database file's name for the file that asks its scan to stop.
pub const STOP_SUFFIX: &str = ".scan.stop";

/// What is added to the database file's name for the file that keeps its scan paused.
pub const PAUSE_SUFFIX: &str = ".scan.pause";

/// How often a scan looks for the stop and pause files (every two seconds).
const STOP_LOOK_EVERY: Duration = Duration::from_secs(2);

/// How many times a scan tries to take the lock: is_held() takes it for a moment to look, so a
/// scan that starts in that moment tries again.
const HOLD_TRIES: u32 = 5;

/// How long a scan waits between two tries, in milliseconds.
const HOLD_RETRY_MS: u64 = 100;

/// The lock, held until it is dropped.
pub struct HeldScan<'a> {
    /// The locked file, on a database file. The system unlocks it when it is closed.
    _file: Option<File>,
    /// The flag set, on an in-memory database.
    flag: Option<&'a AtomicBool>,
}

impl Drop for HeldScan<'_> {
    fn drop(&mut self) {
        if let Some(flag) = self.flag {
            flag.store(false, Ordering::Release);
        }
    }
}

/// The lock's file, for a database file ("" is in memory: none).
fn lock_file(database: &str) -> Option<PathBuf> {
    (!database.is_empty()).then(|| PathBuf::from(format!("{database}{LOCK_SUFFIX}")))
}

/// Takes the lock, or None when a scan holds it.
fn try_hold(context: &Context) -> std::io::Result<Option<HeldScan<'_>>> {
    let Some(path) = lock_file(&context.database.path) else {
        let flag = &context.scan_in_memory;
        if flag
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            return Ok(None);
        }
        // Made only once taken: dropping one lets go of the flag.
        return Ok(Some(HeldScan {
            _file: None,
            flag: Some(flag),
        }));
    };
    let file = OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(false)
        .open(&path)?;
    match file.try_lock() {
        Ok(()) => Ok(Some(HeldScan {
            _file: Some(file),
            flag: None,
        })),
        Err(TryLockError::WouldBlock) => Ok(None),
        Err(TryLockError::Error(e)) => Err(e),
    }
}

/// Takes the lock for a scan, or None when another scan holds it.
pub async fn hold(context: &Context) -> std::io::Result<Option<HeldScan<'_>>> {
    for _ in 1..HOLD_TRIES {
        if let Some(held) = try_hold(context)? {
            return Ok(Some(held));
        }
        tokio::time::sleep(Duration::from_millis(HOLD_RETRY_MS)).await;
    }
    try_hold(context)
}

/// Whether a scan holds the lock now.
pub fn is_held(context: &Context) -> std::io::Result<bool> {
    Ok(try_hold(context)?.is_none())
}

/// The stop file, for a database file.
fn stop_file(database: &str) -> Option<PathBuf> {
    beside(database, STOP_SUFFIX)
}

/// The pause file, for a database file.
fn pause_file(database: &str) -> Option<PathBuf> {
    beside(database, PAUSE_SUFFIX)
}

/// The file named the database file's name and suffix; None for an in-memory database.
fn beside(database: &str, suffix: &str) -> Option<PathBuf> {
    (!database.is_empty()).then(|| PathBuf::from(format!("{database}{suffix}")))
}

/// The file next to a database. Keep the original path bytes on Unix.
fn request_path(database: &Path, suffix: &str) -> PathBuf {
    let mut path = database.as_os_str().to_owned();
    path.push(suffix);
    path.into()
}

pub fn held_file(database: &Path) -> std::io::Result<bool> {
    match File::open(request_path(database, LOCK_SUFFIX)) {
        Ok(file) => match file.try_lock_shared() {
            Ok(()) => Ok(false),
            Err(TryLockError::WouldBlock) => Ok(true),
            Err(TryLockError::Error(error)) => Err(error),
        },
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error),
    }
}

pub fn request_exists(database: &Path, suffix: &str) -> bool {
    request_path(database, suffix).is_file()
}

pub fn request_stop(database: &Path) -> std::io::Result<()> {
    std::fs::write(request_path(database, STOP_SUFFIX), b"")
}

pub fn request_pause(database: &Path, paused: bool) -> std::io::Result<()> {
    let path = request_path(database, PAUSE_SUFFIX);
    if paused {
        std::fs::write(path, b"")
    } else {
        match std::fs::remove_file(path) {
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
            result => result,
        }
    }
}

pub fn ask_to_stop(context: &Context) -> std::io::Result<bool> {
    let database = &context.database.path;
    if database.is_empty() {
        return Ok(false);
    }
    request_stop(Path::new(database))?;
    Ok(true)
}

pub fn ask_to_pause(context: &Context, paused: bool) -> std::io::Result<bool> {
    let database = &context.database.path;
    if database.is_empty() {
        return Ok(false);
    }
    request_pause(Path::new(database), paused)?;
    Ok(true)
}

/// Whether the scan that holds the lock is asked to stay paused.
pub fn pause_asked(context: &Context) -> bool {
    pause_file(&context.database.path).is_some_and(|path| path.is_file())
}

/// Forgets a stop or a pause asked of a scan that ended before it saw it.
pub fn forget_requests(context: &Context) {
    let database = &context.database.path;
    for path in [stop_file(database), pause_file(database)].into_iter().flatten() {
        let _ = std::fs::remove_file(path);
    }
}

/// Forever, for the scan holding the lock: when the stop file shows up, takes it away and asks
/// this scan to stop (running_work); when the pause file shows up or goes away, pauses this scan
/// or lets it go on. The desktop's task manager mirrors its scan pause to the same file.
pub async fn heed_requests(context: &Context, scheduled: bool) -> std::convert::Infallible {
    use crate::task_manager::running_work;
    let stop = stop_file(&context.database.path);
    let mut reported = (false, false);
    loop {
        tokio::time::sleep(STOP_LOOK_EVERY).await;
        if let Some(path) = &stop
            && path.is_file()
        {
            let _ = std::fs::remove_file(path);
            crate::log_line!("job_scan: another JobFinder's task manager asked this scan to stop.");
            running_work::stop_this();
        }
        if scheduled && super::scan_status::snoozed(context.db()).await.unwrap_or(false) {
            running_work::stop_this();
        }
        let pause = pause_asked(context);
        if !context.database.path.is_empty() && pause != running_work::paused() {
            let asked = if pause { "pause" } else { "go on" };
            crate::log_line!("job_scan: another JobFinder's task manager asked this scan to {asked}.");
            running_work::pause_this(pause);
        }
        let current = (running_work::paused(), running_work::stop_asked());
        if current != reported {
            super::scan_status::controls(current.0, current.1).await;
            reported = current;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn context(database: &str) -> Context {
        let db = crate::db::open_in_memory().await.unwrap();
        let mut context = Context::new(
            db,
            std::sync::Arc::new(crate::taxonomy::Taxonomy::load()),
            crate::account::key_vault::KeyVault::with_key_in_memory(),
        );
        context.database.path = database.to_string();
        context
    }

    #[tokio::test]
    async fn one_scan_holds_the_lock_until_it_ends() {
        let folder = std::env::temp_dir().join(format!("jobfinder-scan-lock-{}", std::process::id()));
        std::fs::create_dir_all(&folder).unwrap();
        let file = folder.join("jobfinder.sqlite");
        for database in ["", file.to_str().unwrap()] {
            let context = context(database).await;
            assert!(!is_held(&context).unwrap(), "{database}");
            let held = hold(&context).await.unwrap();
            assert!(held.is_some());
            assert!(is_held(&context).unwrap(), "{database}");
            assert!(hold(&context).await.unwrap().is_none(), "{database}");
            drop(held);
            assert!(!is_held(&context).unwrap(), "{database}");
        }
        assert_eq!(lock_file(""), None);
        let _ = std::fs::remove_dir_all(&folder);
    }
}
