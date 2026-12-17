//! What the work a tokio task runs belongs to: its place in the task manager's list
//! (task_manager::running_work), the recording that keeps its model calls for the job scan's
//! timeline (llm::transcript), and an optional live output sink for streaming model progress to
//! TUI modals. One task-local holds all of them, so calls deep inside the work need no extra
//! parameter, and work that goes on in a task of its own (tokio::spawn) takes them along with one
//! carried().
//!
//! A task-local, not static state: only the task running the work sees it, so two scans, or a
//! scan and a match on the match page, never see each other's. Outside any (tests, the read-pdf
//! child) all fields are None.

use std::future::Future;
use std::sync::Arc;

use crate::llm::transcript::Recording;
use crate::task_manager::running_work::WorkPlace;

/// A live progress event emitted by an active model call or writing pass.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OutputEvent {
    /// A new sub-step or writing pass started (e.g. "Writing application…").
    Phase(String),
    /// A streamed text chunk emitted by the model.
    Delta(String),
}

/// Callback receiving live model output events within the current task scope.
pub type OutputSink = Arc<dyn Fn(OutputEvent) + Send + Sync>;

tokio::task_local! {
    /// What this task's work belongs to, inside with_work(), with_recording(), or with_output().
    static SCOPE: TaskScope;
}

#[derive(Clone, Default)]
pub struct TaskScope {
    /// The list, and the piece of work this task runs.
    pub work: Option<WorkPlace>,
    /// Where this task's model calls are kept, while it records.
    pub recording: Option<Recording>,
    pub scan: Option<sqlx::SqlitePool>,
    /// Live model output sink for streaming progress modals.
    pub output: Option<OutputSink>,
}

/// What f answers about this task's scope; None outside one.
pub fn read<R>(f: impl FnOnce(&TaskScope) -> R) -> Option<R> {
    SCOPE.try_with(f).ok()
}

/// This task's scope (empty outside one).
fn current() -> TaskScope {
    read(TaskScope::clone).unwrap_or_default()
}

/// Whether the current task has a live model output sink attached.
pub fn has_output() -> bool {
    read(|s| s.output.is_some()).unwrap_or(false)
}

/// Emit a phase heading to the current task's output sink, if any.
pub fn emit_phase(phase: impl Into<String>) {
    if let Some(Some(sink)) = read(|s| s.output.clone()) {
        sink(OutputEvent::Phase(phase.into()));
    }
}

/// Emit a streamed text chunk to the current task's output sink, if any.
pub fn emit_delta(delta: &str) {
    if delta.is_empty() {
        return;
    }
    if let Some(Some(sink)) = read(|s| s.output.clone()) {
        sink(OutputEvent::Delta(delta.to_string()));
    }
}

/// Runs work in place in the task manager's list, recording as this task records. Read when it
/// is first polled: in the task that runs it.
pub fn with_work<F: Future>(place: WorkPlace, work: F) -> impl Future<Output = F::Output> {
    // On the heap, as running_work's module doc says why.
    let work = Box::pin(work);
    async move {
        let scope = TaskScope {
            work: Some(place),
            ..current()
        };
        SCOPE.scope(scope, work).await
    }
}

/// Runs work keeping its model calls in recording, in this task's place in the list.
pub fn with_recording<F: Future>(recording: Recording, work: F) -> impl Future<Output = F::Output> {
    let work = Box::pin(work);
    async move {
        let scope = TaskScope {
            recording: Some(recording),
            ..current()
        };
        SCOPE.scope(scope, work).await
    }
}

/// Runs work with a live output sink attached so LLM calls stream tokens to the caller.
pub fn with_output<F: Future>(sink: OutputSink, work: F) -> impl Future<Output = F::Output> {
    let work = Box::pin(work);
    async move {
        let scope = TaskScope {
            output: Some(sink),
            ..current()
        };
        SCOPE.scope(scope, work).await
    }
}

/// work, for a task of its own (tokio::spawn): in the list, under the piece, and in the
/// recording/output sink this task's work is in now, as it would be here.
pub fn carried<F: Future>(work: F) -> impl Future<Output = F::Output> {
    let scope = current();
    SCOPE.scope(scope, Box::pin(work))
}

/// Marks calls made by the scan, including work spawned with carried().
pub async fn with_scan<F: Future>(db: sqlx::SqlitePool, work: F) -> F::Output {
    SCOPE
        .scope(
            TaskScope {
                scan: Some(db),
                ..current()
            },
            Box::pin(work),
        )
        .await
}
