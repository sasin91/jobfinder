//! General background runner and live status tracker for user-initiated LLM generation tasks
//! (writing applications/résumés, revising documents, re-evaluating matches,
//! matching job posts, importing CVs, learning writing style, and checking local models).
//!
//! Every background LLM job:
//! 1. Deduplicates by [`JobKey`] so repeated clicks do not start duplicate model calls.
//! 2. Tracks its live status step in [`Context::llm_jobs`] (for inline & global status indicators)
//!    and runs inside [`Context::running`] (so it appears in Task Manager and can be stopped).
//! 3. Emits a JobFinder notification via [`crate::notifications::tell`] (bell + system toast) when
//!    it completes or fails.
//! 4. Publishes change notifications over a `tokio::sync::watch` channel so both the TUI and
//!    Desktop UI update reactively.

use std::collections::BTreeMap;
use std::future::Future;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use tokio::sync::watch;

use crate::context::Context;
use crate::matches::document_box::DocumentBox;
use crate::matches::resume_comparison::ResumeComparison;
use crate::notifications::{self, Kind, Notice};
use crate::task_scope::{self, OutputEvent};

/// Maximum bytes kept in a single job's live output buffer (64 KiB).
const MAX_STREAM_BYTES: usize = 64 * 1024;
/// How many recently finished jobs retain their streamed output for post-completion inspection.
const MAX_RETAINED_FINISHED_STREAMS: usize = 8;

/// Identifies a background LLM generation task for deduplication and targeted UI status.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum JobKey {
    /// Writing or revising a match's application or tailored résumé.
    DocumentWrite { match_id: i64, kind: &'static str },
    /// Re-evaluating a saved match against the current profile/CV.
    ReevaluateMatch { match_id: i64 },
    /// Re-evaluating a batch of saved matches sequentially against the current profile/CV.
    ReevaluateBatch { id: u64 },
    /// Matching one or more job posts from Match a job.
    MatchJobs { id: u64 },
    /// Adding and matching a job post URL under a saved search.
    AddSearchPost { search_id: i64, url: String },
    /// Extracting a CV into the candidate profile with the AI model.
    ReadCv,
    /// Learning the candidate's writing style profile from writing samples.
    LearnWritingStyle,
    /// Running a local model check against a GGUF file.
    CheckLocalModel { file: String },
}

impl JobKey {
    /// The saved match ID this job operates on, when it belongs to a specific match.
    pub fn match_id(&self) -> Option<i64> {
        match self {
            Self::DocumentWrite { match_id, .. } | Self::ReevaluateMatch { match_id } => Some(*match_id),
            _ => None,
        }
    }
}

/// Snapshot of a background LLM generation task that is currently running.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ActiveJob {
    pub key: JobKey,
    pub label: String,
    pub step: String,
    pub link: String,
    pub started_at: i64,
}

/// Optional structured result attached to a completed background LLM job so active screens can
/// pick up in-memory details (e.g. diff baselines, keyword breakdowns, style drafts).
#[derive(Debug, Clone)]
pub enum JobPayload {
    None,
    DocumentWritten {
        match_id: i64,
        kind: &'static str,
        boxes: Vec<DocumentBox>,
        comparison: Option<Result<ResumeComparison, String>>,
        revised_before: Option<String>,
    },
    MatchReevaluated {
        match_id: i64,
    },
    MatchCompleted {
        saved_ids: Vec<i64>,
    },
    WritingStyleLearned {
        style: String,
    },
}

/// Outcome of a finished background LLM generation task.
#[derive(Debug, Clone)]
pub struct FinishedJob {
    pub key: JobKey,
    pub ok: bool,
    pub title: String,
    pub message: String,
    pub link: String,
    pub payload: JobPayload,
    pub finished_at: i64,
}

/// Result returned by a spawned background LLM closure on success.
pub struct JobOutcome {
    pub title: String,
    pub message: String,
    pub link: Option<String>,
    pub payload: JobPayload,
}

impl JobOutcome {
    pub fn simple(title: impl Into<String>, message: impl Into<String>) -> Self {
        Self {
            title: title.into(),
            message: message.into(),
            link: None,
            payload: JobPayload::None,
        }
    }

    pub fn with_link(mut self, link: impl Into<String>) -> Self {
        self.link = Some(link.into());
        self
    }

    pub fn with_payload(mut self, payload: JobPayload) -> Self {
        self.payload = payload;
        self
    }
}

/// Whether a background LLM job started or was already running.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StartOutcome {
    Started,
    AlreadyRunning(String),
}

/// Snapshot of a job's live (or recently finished) streamed output for progress modals.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct JobOutputSnapshot {
    pub key: JobKey,
    pub label: String,
    pub step: String,
    pub output: String,
    pub output_chars: usize,
    pub started_at: i64,
    pub finished_at: Option<i64>,
    pub running: bool,
    pub ok: Option<bool>,
    pub done_message: Option<String>,
}

#[derive(Debug, Clone)]
struct StreamRecord {
    key: JobKey,
    label: String,
    step: String,
    output: String,
    output_chars: usize,
    last_phase: String,
    started_at: i64,
    finished_at: Option<i64>,
    running: bool,
    ok: Option<bool>,
    done_message: Option<String>,
}

impl StreamRecord {
    fn snapshot(&self) -> JobOutputSnapshot {
        JobOutputSnapshot {
            key: self.key.clone(),
            label: self.label.clone(),
            step: self.step.clone(),
            output: self.output.clone(),
            output_chars: self.output_chars,
            started_at: self.started_at,
            finished_at: self.finished_at,
            running: self.running,
            ok: self.ok,
            done_message: self.done_message.clone(),
        }
    }

    fn push_text(&mut self, text: &str) {
        if text.is_empty() {
            return;
        }
        self.output.push_str(text);
        self.output_chars = self.output_chars.saturating_add(text.chars().count());
        if self.output.len() > MAX_STREAM_BYTES {
            let excess = self.output.len() - MAX_STREAM_BYTES;
            let mut cut = excess;
            while cut < self.output.len() && !self.output.is_char_boundary(cut) {
                cut += 1;
            }
            if let Some(nl) = self.output[cut..].find('\n') {
                cut += nl + 1;
            }
            self.output.drain(..cut.min(self.output.len()));
        }
    }

    fn push_phase(&mut self, phase: &str) {
        let clean = phase.trim();
        if clean.is_empty() || self.last_phase == clean {
            return;
        }
        self.last_phase = clean.to_string();
        self.step = clean.to_string();
        let prefix = if self.output.is_empty() || self.output.ends_with("\n\n") {
            ""
        } else if self.output.ends_with('\n') {
            "\n"
        } else {
            "\n\n"
        };
        let header = format!("{prefix}── {clean} ──\n");
        self.output.push_str(&header);
    }
}

#[derive(Default)]
struct State {
    active: BTreeMap<JobKey, ActiveJob>,
    finished: Vec<FinishedJob>,
    streams: BTreeMap<JobKey, StreamRecord>,
    pending_writing_style: Option<String>,
}

/// Holds active and recently finished background LLM generation jobs for a [`Context`].
pub struct LlmJobs {
    state: Mutex<State>,
    next_id: AtomicU64,
    version: AtomicU64,
    output_version: AtomicU64,
    changes: watch::Sender<u64>,
}

impl Default for LlmJobs {
    fn default() -> Self {
        let (changes, _) = watch::channel(0);
        Self {
            state: Mutex::new(State::default()),
            next_id: AtomicU64::new(1),
            version: AtomicU64::new(0),
            output_version: AtomicU64::new(0),
            changes,
        }
    }
}

impl LlmJobs {
    fn lock(&self) -> std::sync::MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn bump(&self) {
        let next = self.version.fetch_add(1, Ordering::Relaxed) + 1;
        self.output_version.fetch_add(1, Ordering::Relaxed);
        let _ = self.changes.send(next);
    }

    fn bump_output(&self) {
        self.output_version.fetch_add(1, Ordering::Relaxed);
    }

    /// Monotonic counter incremented on every job start, step update, or completion.
    pub fn version(&self) -> u64 {
        self.version.load(Ordering::Relaxed)
    }

    /// Monotonic counter incremented on every streamed output chunk as well as lifecycle changes.
    /// Useful for cheap live modal redraws without triggering database reloads.
    pub fn output_version(&self) -> u64 {
        self.output_version.load(Ordering::Relaxed)
    }

    /// A watch receiver that fires whenever any background LLM job changes state.
    pub fn changes(&self) -> watch::Receiver<u64> {
        self.changes.subscribe()
    }

    /// Generates a unique ID for one-off batch/manual match jobs.
    pub fn next_job_id(&self) -> u64 {
        self.next_id.fetch_add(1, Ordering::Relaxed)
    }

    /// Registers a job as active. Returns [`StartOutcome::AlreadyRunning`] if `key` is already active.
    pub fn begin(
        &self,
        key: JobKey,
        label: impl Into<String>,
        initial_step: impl Into<String>,
        link: impl Into<String>,
    ) -> StartOutcome {
        let mut state = self.lock();
        if let Some(existing) = state.active.get(&key) {
            return StartOutcome::AlreadyRunning(existing.step.clone());
        }
        state.finished.retain(|done| done.key != key);
        let label = label.into();
        let initial_step = initial_step.into();
        let started_at = chrono::Utc::now().timestamp();
        state.active.insert(
            key.clone(),
            ActiveJob {
                key: key.clone(),
                label: label.clone(),
                step: initial_step.clone(),
                link: link.into(),
                started_at,
            },
        );
        state.streams.insert(
            key.clone(),
            StreamRecord {
                key,
                label,
                step: initial_step,
                output: String::new(),
                output_chars: 0,
                last_phase: String::new(),
                started_at,
                finished_at: None,
                running: true,
                ok: None,
                done_message: None,
            },
        );
        drop(state);
        self.bump();
        StartOutcome::Started
    }

    /// Updates the live step text of an active job.
    pub fn update_step(&self, key: &JobKey, step: &str) {
        let mut state = self.lock();
        if let Some(job) = state.active.get_mut(key)
            && job.step != step
        {
            job.step = step.to_string();
            if let Some(stream) = state.streams.get_mut(key) {
                stream.push_phase(step);
            }
            drop(state);
            self.bump();
        }
    }

    /// Records a sub-phase heading and updates the live step text of an active job.
    pub fn record_phase(&self, key: &JobKey, phase: &str) {
        let mut state = self.lock();
        let mut changed_step = false;
        if let Some(job) = state.active.get_mut(key)
            && job.step != phase
        {
            job.step = phase.to_string();
            changed_step = true;
        }
        if let Some(stream) = state.streams.get_mut(key) {
            stream.push_phase(phase);
        }
        drop(state);
        if changed_step {
            self.bump();
        } else {
            self.bump_output();
        }
    }

    /// Appends a streamed chunk of model output to an active job's live output buffer.
    pub fn append_output(&self, key: &JobKey, delta: &str) {
        if delta.is_empty() {
            return;
        }
        let mut state = self.lock();
        if let Some(stream) = state.streams.get_mut(key) {
            stream.push_text(delta);
            drop(state);
            self.bump_output();
        }
    }

    /// Returns the live or recently finished streamed output for `key`, if available.
    pub fn output_snapshot(&self, key: &JobKey) -> Option<JobOutputSnapshot> {
        self.lock().streams.get(key).map(StreamRecord::snapshot)
    }

    /// Returns all available streamed job outputs: active jobs first (oldest first), followed by
    /// recently finished jobs (newest first).
    pub fn output_snapshots(&self) -> Vec<JobOutputSnapshot> {
        let state = self.lock();
        let mut active: Vec<JobOutputSnapshot> = state
            .streams
            .values()
            .filter(|s| s.running)
            .map(StreamRecord::snapshot)
            .collect();
        active.sort_by_key(|s| s.started_at);

        let mut done: Vec<JobOutputSnapshot> = state
            .streams
            .values()
            .filter(|s| !s.running)
            .map(StreamRecord::snapshot)
            .collect();
        done.sort_by(|a, b| b.finished_at.cmp(&a.finished_at).then_with(|| b.started_at.cmp(&a.started_at)));

        active.extend(done);
        active
    }

    /// Total streamed characters across a specific job, if tracked.
    pub fn output_chars(&self, key: &JobKey) -> usize {
        self.lock().streams.get(key).map_or(0, |s| s.output_chars)
    }

    /// Marks an active job finished, stores any pending writing style draft, and records its outcome.
    pub fn finish(
        &self,
        key: &JobKey,
        ok: bool,
        title: String,
        message: String,
        link: String,
        payload: JobPayload,
    ) {
        let mut state = self.lock();
        let now = chrono::Utc::now().timestamp();
        state.active.remove(key);
        if let Some(stream) = state.streams.get_mut(key) {
            stream.running = false;
            stream.ok = Some(ok);
            stream.finished_at = Some(now);
            stream.done_message = Some(format!("{title}: {message}"));
        }
        prune_finished_streams(&mut state.streams);
        if let JobPayload::WritingStyleLearned { style } = &payload {
            state.pending_writing_style = Some(style.clone());
        }
        state.finished.retain(|done| &done.key != key);
        state.finished.push(FinishedJob {
            key: key.clone(),
            ok,
            title,
            message,
            link,
            payload,
            finished_at: now,
        });
        drop(state);
        self.bump();
    }

    /// Removes an active entry if a task aborted or panicked before calling [`Self::finish`].
    pub fn cancel_if_active(&self, key: &JobKey) {
        let mut state = self.lock();
        if state.active.remove(key).is_some() {
            if let Some(stream) = state.streams.get_mut(key) {
                stream.running = false;
                stream.ok = Some(false);
                stream.finished_at = Some(chrono::Utc::now().timestamp());
                stream.done_message = Some("Stopped.".into());
            }
            prune_finished_streams(&mut state.streams);
            drop(state);
            self.bump();
        }
    }

    pub fn is_running(&self, key: &JobKey) -> bool {
        self.lock().active.contains_key(key)
    }

    pub fn step_of(&self, key: &JobKey) -> Option<String> {
        self.lock().active.get(key).map(|job| job.step.clone())
    }

    pub fn active(&self) -> Vec<ActiveJob> {
        let mut jobs: Vec<ActiveJob> = self.lock().active.values().cloned().collect();
        jobs.sort_by_key(|job| job.started_at);
        jobs
    }

    pub fn active_count(&self) -> usize {
        self.lock().active.len()
    }

    pub fn active_for_match(&self, match_id: i64) -> Vec<ActiveJob> {
        self.active()
            .into_iter()
            .filter(|job| job.key.match_id() == Some(match_id))
            .collect()
    }

    /// Compact one-line summary for global status indicators (TUI Dashboard & Desktop status bar).
    pub fn summary_line(&self) -> Option<String> {
        let jobs = self.active();
        if jobs.is_empty() {
            return None;
        }
        if jobs.len() == 1 {
            let job = &jobs[0];
            Some(format!("{} — {}", job.label, job.step))
        } else {
            let labels: Vec<&str> = jobs.iter().take(2).map(|j| j.label.as_str()).collect();
            let extra = jobs.len().saturating_sub(2);
            if extra > 0 {
                Some(format!("{} AI tasks: {}, +{extra} more", jobs.len(), labels.join(" · ")))
            } else {
                Some(format!("{} AI tasks: {}", jobs.len(), labels.join(" · ")))
            }
        }
    }

    /// Drains all finished jobs belonging to `match_id`.
    pub fn take_finished_for_match(&self, match_id: i64) -> Vec<FinishedJob> {
        self.take_finished_matching(|job| job.key.match_id() == Some(match_id))
    }

    /// Drains a finished job with exact `key`, if present.
    pub fn take_finished_for(&self, key: &JobKey) -> Option<FinishedJob> {
        self.take_finished_matching(|job| &job.key == key).into_iter().next()
    }

    /// Drains all finished jobs satisfying `predicate`.
    pub fn take_finished_matching(&self, mut predicate: impl FnMut(&FinishedJob) -> bool) -> Vec<FinishedJob> {
        let mut state = self.lock();
        let mut taken = Vec::new();
        let mut kept = Vec::with_capacity(state.finished.len());
        for job in state.finished.drain(..) {
            if predicate(&job) {
                taken.push(job);
            } else {
                kept.push(job);
            }
        }
        state.finished = kept;
        taken
    }

    /// Drains all remaining finished jobs.
    pub fn take_all_finished(&self) -> Vec<FinishedJob> {
        std::mem::take(&mut self.lock().finished)
    }

    /// Returns a learned writing style waiting for user review, if any.
    pub fn pending_writing_style(&self) -> Option<String> {
        self.lock().pending_writing_style.clone()
    }

    /// Takes and clears the pending learned writing style draft.
    pub fn take_pending_writing_style(&self) -> Option<String> {
        let taken = self.lock().pending_writing_style.take();
        if taken.is_some() {
            self.bump();
        }
        taken
    }

    /// Clears the pending learned writing style draft.
    pub fn clear_pending_writing_style(&self) {
        if self.lock().pending_writing_style.take().is_some() {
            self.bump();
        }
    }
}

fn prune_finished_streams(streams: &mut BTreeMap<JobKey, StreamRecord>) {
    let mut finished_keys: Vec<(i64, JobKey)> = streams
        .iter()
        .filter(|(_, record)| !record.running)
        .map(|(k, record)| (record.finished_at.unwrap_or(record.started_at), k.clone()))
        .collect();
    if finished_keys.len() <= MAX_RETAINED_FINISHED_STREAMS {
        return;
    }
    finished_keys.sort_by_key(|(ts, _)| *ts);
    let to_drop = finished_keys.len() - MAX_RETAINED_FINISHED_STREAMS;
    for (_, key) in finished_keys.into_iter().take(to_drop) {
        streams.remove(&key);
    }
}

/// Drop guard that ensures an active job entry is removed if the task panics or is cancelled
/// before `finish` is called.
pub struct ActiveGuard {
    jobs: Arc<LlmJobs>,
    key: JobKey,
    finished: bool,
}

impl ActiveGuard {
    pub fn new(jobs: Arc<LlmJobs>, key: JobKey) -> Self {
        Self {
            jobs,
            key,
            finished: false,
        }
    }

    pub fn disarm(&mut self) {
        self.finished = true;
    }
}

impl Drop for ActiveGuard {
    fn drop(&mut self) {
        if !self.finished {
            self.jobs.cancel_if_active(&self.key);
        }
    }
}

/// Spawns any LLM generation task in the background with unified lifecycle handling:
/// deduplication, live step tracking, Task Manager visibility, finished payload delivery,
/// and a JobFinder notification (bell + OS toast) on completion or failure.
pub fn spawn<F, Fut>(
    context: &Arc<Context>,
    key: JobKey,
    label: impl Into<String>,
    initial_step: impl Into<String>,
    link: impl Into<String>,
    fail_title: impl Into<String>,
    work: F,
) -> StartOutcome
where
    F: FnOnce(Arc<Context>, Arc<dyn Fn(&str) + Send + Sync>) -> Fut + Send + 'static,
    Fut: Future<Output = Result<JobOutcome, String>> + Send + 'static,
{
    let label = label.into();
    let initial_step = initial_step.into();
    let default_link = link.into();
    let fail_title = fail_title.into();

    let started = context
        .llm_jobs
        .begin(key.clone(), label, initial_step, default_link.clone());
    if !matches!(started, StartOutcome::Started) {
        return started;
    }

    let ctx = Arc::clone(context);
    let jobs = Arc::clone(&context.llm_jobs);
    let step_jobs = Arc::clone(&context.llm_jobs);
    let step_key = key.clone();
    let say: Arc<dyn Fn(&str) + Send + Sync> = Arc::new(move |step: &str| {
        step_jobs.update_step(&step_key, step);
    });

    let stream_jobs = Arc::clone(&context.llm_jobs);
    let stream_key = key.clone();
    let output_sink: task_scope::OutputSink = Arc::new(move |event: OutputEvent| match event {
        OutputEvent::Phase(phase) => stream_jobs.record_phase(&stream_key, &phase),
        OutputEvent::Delta(delta) => stream_jobs.append_output(&stream_key, &delta),
    });

    context.running.clone().spawn(async move {
        let mut guard = ActiveGuard::new(Arc::clone(&jobs), key.clone());
        let result = task_scope::with_output(output_sink, work(Arc::clone(&ctx), say)).await;
        match result {
            Ok(outcome) => {
                let final_link = outcome.link.unwrap_or(default_link);
                guard.disarm();
                jobs.finish(
                    &key,
                    true,
                    outcome.title.clone(),
                    outcome.message.clone(),
                    final_link.clone(),
                    outcome.payload,
                );
                notifications::tell(
                    &ctx,
                    Notice {
                        kind: Kind::GenerationDone,
                        title: outcome.title,
                        text: outcome.message,
                        link: final_link,
                        pops_up: true,
                    },
                )
                .await;
            }
            Err(error) => {
                guard.disarm();
                jobs.finish(
                    &key,
                    false,
                    fail_title.clone(),
                    error.clone(),
                    default_link.clone(),
                    JobPayload::None,
                );
                notifications::tell(
                    &ctx,
                    Notice {
                        kind: Kind::GenerationFailed,
                        title: fail_title,
                        text: error,
                        link: default_link,
                        pops_up: true,
                    },
                )
                .await;
            }
        }
    });

    StartOutcome::Started
}

/// Emits a generation-done or generation-failed notification (bell + OS toast) for callers that
/// manage their own background task while keeping identical UX.
pub async fn notify(context: &Context, ok: bool, title: impl Into<String>, text: impl Into<String>, link: impl Into<String>) {
    notifications::tell(
        context,
        Notice {
            kind: if ok {
                Kind::GenerationDone
            } else {
                Kind::GenerationFailed
            },
            title: title.into(),
            text: text.into(),
            link: link.into(),
            pops_up: true,
        },
    )
    .await;
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::*;
    use crate::account::key_vault::KeyVault;
    use crate::matches::document_box::{APPLICATION, RESUME};
    use crate::notifications::notification_model;
    use crate::taxonomy::Taxonomy;

    async fn test_context() -> Arc<Context> {
        let db = crate::db::open_in_memory().await.unwrap();
        let taxonomy = Arc::new(Taxonomy::load());
        Arc::new(Context::new(db, taxonomy, KeyVault::with_key_in_memory()))
    }

    #[tokio::test]
    async fn spawn_deduplicates_tracks_steps_and_notifies_when_done() {
        let ctx = test_context().await;
        let key = JobKey::DocumentWrite {
            match_id: 42,
            kind: RESUME,
        };
        let (release_tx, release_rx) = tokio::sync::oneshot::channel::<()>();

        let first = spawn(
            &ctx,
            key.clone(),
            "Tailored résumé (#42)",
            "Starting…",
            "match/42",
            "Tailored résumé failed",
            move |_ctx, say| async move {
                say("Tailoring the résumé…");
                let _ = release_rx.await;
                Ok(JobOutcome::simple(
                    "Tailored résumé ready",
                    "Backend Dev · Acme — Résumé tailored.",
                ))
            },
        );
        assert_eq!(first, StartOutcome::Started);

        // Wait briefly for the spawned task to advance its step.
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        assert!(ctx.llm_jobs.is_running(&key));
        assert_eq!(ctx.llm_jobs.step_of(&key).as_deref(), Some("Tailoring the résumé…"));
        assert!(ctx.llm_jobs.summary_line().unwrap().contains("Tailored résumé (#42)"));

        // Duplicate start is rejected while running.
        let dup = spawn(
            &ctx,
            key.clone(),
            "Tailored résumé (#42)",
            "Starting…",
            "match/42",
            "Tailored résumé failed",
            |_ctx, _say| async move { Ok(JobOutcome::simple("x", "y")) },
        );
        assert_eq!(dup, StartOutcome::AlreadyRunning("Tailoring the résumé…".into()));

        // Independent document kind for the same match can run concurrently.
        let app_key = JobKey::DocumentWrite {
            match_id: 42,
            kind: APPLICATION,
        };
        let app_start = spawn(
            &ctx,
            app_key.clone(),
            "Job application (#42)",
            "Writing the application…",
            "match/42",
            "Job application failed",
            |_ctx, _say| async move {
                Ok(JobOutcome::simple(
                    "Job application ready",
                    "Backend Dev · Acme — Application written.",
                ))
            },
        );
        assert_eq!(app_start, StartOutcome::Started);

        // Release résumé job and wait for both to finish.
        release_tx.send(()).unwrap();
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(2);
        while ctx.llm_jobs.active_count() > 0 && tokio::time::Instant::now() < deadline {
            tokio::time::sleep(std::time::Duration::from_millis(15)).await;
        }
        assert_eq!(ctx.llm_jobs.active_count(), 0);

        let finished = ctx.llm_jobs.take_finished_for_match(42);
        assert_eq!(finished.len(), 2);
        assert!(finished.iter().all(|j| j.ok));

        // Both emitted persistent notifications in the database.
        let notices = notification_model::newest(ctx.db()).await.unwrap();
        assert_eq!(notices.len(), 2);
        assert!(notices.iter().all(|n| n.kind == Some(Kind::GenerationDone)));
        assert!(notices.iter().all(|n| n.link == "match/42"));
    }

    #[tokio::test]
    async fn failed_background_job_records_failure_and_emits_notification() {
        let ctx = test_context().await;
        let key = JobKey::ReevaluateMatch { match_id: 9 };
        let started = spawn(
            &ctx,
            key.clone(),
            "Re-evaluating #9",
            "Starting…",
            "match/9",
            "Re-evaluation failed",
            |_ctx, _say| async move { Err("model offline".into()) },
        );
        assert_eq!(started, StartOutcome::Started);

        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(2);
        while ctx.llm_jobs.is_running(&key) && tokio::time::Instant::now() < deadline {
            tokio::time::sleep(std::time::Duration::from_millis(15)).await;
        }
        let finished = ctx.llm_jobs.take_finished_for(&key).expect("finished job recorded");
        assert!(!finished.ok);
        assert_eq!(finished.message, "model offline");

        let notices = notification_model::newest(ctx.db()).await.unwrap();
        assert_eq!(notices.len(), 1);
        assert_eq!(notices[0].kind, Some(Kind::GenerationFailed));
        assert_eq!(notices[0].title, "Re-evaluation failed");
        assert_eq!(notices[0].text, "model offline");
    }

    #[test]
    fn writing_style_payload_persists_until_taken() {
        let jobs = LlmJobs::default();
        assert_eq!(jobs.begin(JobKey::LearnWritingStyle, "Style", "Analyzing…", "writing"), StartOutcome::Started);
        jobs.finish(
            &JobKey::LearnWritingStyle,
            true,
            "Writing style learned".into(),
            "Ready to review.".into(),
            "writing".into(),
            JobPayload::WritingStyleLearned {
                style: "Direct and clear.".into(),
            },
        );
        // Even if finished notices are drained globally, the style draft remains until reviewed.
        let drained = jobs.take_all_finished();
        assert_eq!(drained.len(), 1);
        assert_eq!(jobs.pending_writing_style().as_deref(), Some("Direct and clear."));
        assert_eq!(jobs.take_pending_writing_style().as_deref(), Some("Direct and clear."));
        assert!(jobs.pending_writing_style().is_none());
    }

    #[tokio::test]
    async fn spawn_captures_streamed_output_and_retains_snapshot_after_finish() {
        let ctx = test_context().await;
        let key = JobKey::DocumentWrite {
            match_id: 77,
            kind: APPLICATION,
        };
        let v0 = ctx.llm_jobs.output_version();

        let started = spawn(
            &ctx,
            key.clone(),
            "Job application (#77)",
            "Starting…",
            "match/77",
            "Application failed",
            |_ctx, _say| async move {
                assert!(task_scope::has_output());
                task_scope::emit_phase("Writing application…");
                task_scope::emit_delta("Dear team,\n\n");
                task_scope::emit_delta("I love building fast systems.");
                Ok(JobOutcome::simple("Application ready", "Done."))
            },
        );
        assert_eq!(started, StartOutcome::Started);

        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(2);
        while ctx.llm_jobs.is_running(&key) && tokio::time::Instant::now() < deadline {
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }

        assert!(ctx.llm_jobs.output_version() > v0);
        let snap = ctx
            .llm_jobs
            .output_snapshot(&key)
            .expect("finished job retains output snapshot");
        assert!(!snap.running);
        assert_eq!(snap.ok, Some(true));
        assert!(snap.output.contains("── Writing application… ──"));
        assert!(snap.output.contains("Dear team,\n\nI love building fast systems."));
        assert!(snap.output_chars >= "Dear team,\n\nI love building fast systems.".chars().count());
    }
}
