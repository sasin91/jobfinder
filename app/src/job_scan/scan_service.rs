//! The job scan's work, for whichever front end asks: `jobfinder scan` (which the schedule runs),
//! the dashboard's and a search's Scan now, and a desktop window later all call scan(), so a scan
//! is the same whoever starts it. Ported from recruiter's Job_scan (_scan and _auto_match),
//! without its queue: a scan finds each search's new posts and matches them one by one before it
//! ends.
//!
//! A scan reads the job sites the app knows (job_sites: Jobnet and Jobindex) itself for each
//! active search, and asks the model, searching the web (OpenAI's Responses API), for the rest
//! when the key picked for evaluating job posts is OpenAI's. So a scan needs no OpenAI key: on
//! any other model (the one on this computer too) it reads the sites it knows only. Each new
//! post is fetched, read and matched with the profile like a post on the match page
//! (match_service) and saved as a match. Once every search and post in the scan has been matched,
//! the scan picks the top N qualifying matches (default 3, configurable in Settings and Setup;
//! scoring at least the search's tailor_from_score or from a followed company set to auto-write,
//! and without a blocking disqualifier) and writes their tailored résumé and application so both
//! are ready in the match's Apply dialog.
//!
//! It matches the posts as background work should: with a pause between two (each keeps the
//! model busy for minutes), and waiting while a game runs (game_mode), or going on with their cloud
//! key meanwhile (game_mode::stand_in).

use std::collections::HashSet;
use std::sync::Arc;
use std::time::{Duration, Instant};

use serde_json::{Value, json};

use super::job_scan_model::{
    self as model, DISMISSED, FAILED, FoundAbout, MATCHED, MATCHING, NOT_A_JOB, NewPost, RecentPost, RunEnd,
};
use super::job_search_rules;
use super::run_steps::{self, NewStep};
use super::scan_lock;
use super::search_service;
use crate::account::account_model::{APPLICATION, JOB_EVALUATION, RESUME};
use crate::account::task_model;
use crate::companies::{company_check, company_model, company_service};
use crate::context::Context;
use crate::game_mode::stand_in;
use crate::job_sites::signed_in::SignedInBrowser;
use crate::job_sites::{JobSite, ListedPost};
use crate::llm::transcript::{self, Exchange};
use crate::llm::{Effort, OPENAI};
use crate::matches::match_service::{self, MatchRequest};
use crate::matches::page_reader::ReadWith;
use crate::matches::still_open::{self, CheckReport};
use crate::matches::{Profile, disqualifier_notice, llm_key, match_model, page_reader};
use crate::notifications::{self, scan_notices};
use crate::profile;
use crate::service_error::{ErrorKind, ServiceError};
use crate::task_manager::running_work::{self, Stopped, WorkKind};

/// Search terms of a search read on each signed-in site (LinkedIn, Indeed) in one scan, at
/// most: each is a page in JobFinder's signed-in browser, and those sites get few.
const SIGNED_IN_TERMS: usize = 2;

/// New posts one scan of a search adds (and matches), at most; the rest wait for the next.
pub const POSTS_PER_SCAN: usize = 15;

/// How many top qualifying matches a scan automatically writes a tailored résumé and application
/// for after matching finishes, by default.
pub const DEFAULT_AUTO_WRITE_TOP: i64 = 3;

/// Upper bound accepted for the "auto-write top N matches" scan setting.
pub const MAX_AUTO_WRITE_TOP: i64 = 100;

/// Parses the "auto-write top N matches" input (0 turns automatic writing off).
pub fn parse_auto_write_top(input: &str) -> Result<i64, String> {
    match input.trim().parse::<i64>() {
        Ok(n) if (0..=MAX_AUTO_WRITE_TOP).contains(&n) => Ok(n),
        _ => Err(format!(
            "Enter a whole number from 0 to {MAX_AUTO_WRITE_TOP} (0 turns automatic writing off)."
        )),
    }
}

/// How many top qualifying matches a scan automatically writes documents for (default 3; 0 = off).
pub async fn auto_write_top(db: &sqlx::SqlitePool) -> sqlx::Result<i64> {
    sqlx::query_scalar("SELECT auto_write_top_matches FROM scan_preferences WHERE id = 1")
        .fetch_one(db)
        .await
}

/// Saves how many top qualifying matches a scan automatically writes documents for.
pub async fn save_auto_write_top(db: &sqlx::SqlitePool, limit: i64) -> Result<(), ServiceError> {
    if !(0..=MAX_AUTO_WRITE_TOP).contains(&limit) {
        return Err(ServiceError::new(
            ErrorKind::Invalid,
            format!("Enter a whole number from 0 to {MAX_AUTO_WRITE_TOP} (0 turns automatic writing off)."),
        ));
    }
    sqlx::query("UPDATE scan_preferences SET auto_write_top_matches = ?1 WHERE id = 1")
        .bind(limit)
        .execute(db)
        .await?;
    Ok(())
}

/// Saves how many top qualifying matches a scan automatically writes documents for, inside an
/// existing write transaction.
pub async fn save_auto_write_top_in(
    tx: &mut sqlx::Transaction<'_, sqlx::Sqlite>,
    limit: i64,
) -> Result<(), ServiceError> {
    if !(0..=MAX_AUTO_WRITE_TOP).contains(&limit) {
        return Err(ServiceError::new(
            ErrorKind::Invalid,
            format!("Enter a whole number from 0 to {MAX_AUTO_WRITE_TOP} (0 turns automatic writing off)."),
        ));
    }
    sqlx::query("UPDATE scan_preferences SET auto_write_top_matches = ?1 WHERE id = 1")
        .bind(limit)
        .execute(&mut **tx)
        .await?;
    Ok(())
}

/// The pause between two posts' matches (ten seconds), so the graphics card and processor rest
/// between long model calls instead of running flat out for the whole scan.
const PAUSE_BETWEEN_POSTS: Duration = Duration::from_secs(10);

/// A failed read gets two more tries, ten then twenty seconds later.
const READ_ATTEMPTS: u32 = 3;
const READ_RETRY_PAUSE: Duration = Duration::from_secs(10);

/// How long a scan waits for a full-screen app or game to end before it stops (an hour); the
/// posts left are matched by the next scan.
const BUSY_GIVE_UP: Duration = Duration::from_secs(3600);

/// The found posts of a search the scan is told about, to skip them.
const RECENT_POSTS_SKIPPED: i64 = 40;

/// A search is scanned at most once in this many seconds, whoever asks (an hour), so a click
/// after the schedule's scan, or two clicks, can't run up the bill.
pub const MIN_SECONDS_BETWEEN_SCANS: i64 = 3600;

/// How much sooner than its interval the schedule may find a search scanned and still scan it
/// (ten minutes): a search's scan is stamped when it starts, which is a little after the task
/// started, so the last scheduled scan of it is a bit less than one interval ago.
const SCHEDULE_SLACK_SECONDS: i64 = 600;

/// How long one post's match may take, read, extracted, matched and its documents written
/// (half an hour): a model call may take LOCAL_CALL_SECONDS, but a post that needs more than
/// this is stuck. It stays claimed, and a later scan tries it again (RUN_GIVE_UP_SECONDS).
const POST_TIME_LIMIT: Duration = Duration::from_secs(1800);

/// How long a scan started by hand may run before it stops taking up posts (two hours).
const BY_HAND_TIME_LIMIT: Duration = Duration::from_secs(7200);

/// Seconds in an hour.
const SECONDS_PER_HOUR: i64 = 3600;

/// Who started a scan, which says how recently a search may have been scanned for it to be
/// scanned again.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Started {
    /// A bounded first-run trial: one search, at most three matches, five minutes.
    Setup,
    /// Scan now, or a search's own Scan now: a search scanned within the hour is skipped.
    ByHand,
    /// The schedule (`jobfinder scan` while the task is registered): a search scanned since the
    /// last scheduled scan, by hand say, is skipped until the next, so the two don't overlap.
    BySchedule { every_hours: u32 },
}

impl Started {
    /// How long the scan may go on taking up posts: by hand BY_HAND_TIME_LIMIT; on the schedule
    /// until a little before its next scan is due, so two never pile up.
    pub fn time_limit(self) -> Duration {
        match self {
            Started::Setup => Duration::from_secs(300),
            Started::ByHand => BY_HAND_TIME_LIMIT,
            Started::BySchedule { .. } => Duration::from_secs(self.min_seconds_between_scans().unsigned_abs()),
        }
    }

    /// A search scanned less than this many seconds ago is skipped.
    pub fn min_seconds_between_scans(self) -> i64 {
        match self {
            Started::Setup => MIN_SECONDS_BETWEEN_SCANS,
            Started::ByHand => MIN_SECONDS_BETWEEN_SCANS,
            Started::BySchedule { every_hours } => {
                let interval = i64::from(every_hours) * SECONDS_PER_HOUR;
                (interval - SCHEDULE_SLACK_SECONDS).max(MIN_SECONDS_BETWEEN_SCANS)
            }
        }
    }
}

/// A post claimed for matching this many seconds ago and not matched was left by a match that
/// stopped without saying so (the program was closed): another may take it (half an hour).
pub const RUN_GIVE_UP_SECONDS: i64 = 1800;

/// How often a post's match says it still runs (every five minutes), well inside
/// RUN_GIVE_UP_SECONDS, after which its claim would be taken over.
const KEEP_CLAIM_EVERY: Duration = Duration::from_secs(300);

/// What a scan cut off before it finished says (the program was closed while it ran).
const CUT_OFF: &str = "The scan stopped before it finished: the app was closed while it ran.";

/// The country the web search is made from.
const SEARCH_COUNTRY: &str = "DK";

/// The name a match with the profile is saved under, as recruiter saves it.
pub const PROFILE_CV_NAME: &str = "Your profile";

/// What a scan did.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct ScanReport {
    /// Searches scanned.
    pub scanned: usize,
    /// Searches skipped: scanned too recently (Started::min_seconds_between_scans), or by
    /// another scan.
    pub skipped: usize,
    pub posts_found: i64,
    pub posts_new: i64,
    /// New posts matched and saved.
    pub matched: usize,
    /// Top qualifying matches whose tailored résumé and/or application were written after matching.
    pub tailored: usize,
    /// Why a search's scan or a post's match failed, in words to show.
    pub problems: Vec<String>,
    /// Why the scan stopped before it was done (the user stayed busy), in words to show.
    pub stopped: Option<String>,
    /// What the still-open check after the scan found, when it ran.
    pub still_open: Option<CheckReport>,
    /// The `job_search_runs.id` rows created during this scan, in the order they ran.
    pub run_ids: Vec<i64>,
}

impl ScanReport {
    /// "Scanned 2 searches: 14 posts found, 5 new, 4 matched." and what went wrong, also when no
    /// search was scanned (posts an earlier scan left may have been matched, or have failed).
    pub fn summary(&self) -> String {
        let mut said = match &self.stopped {
            // Stopped before any search: "no active search" would be wrong.
            Some(why) if self.scanned == 0 => why.clone(),
            _ => self.searches_text(),
        };
        if self.scanned == 0 && self.matched > 0 {
            said.push_str(&format!(" {} post(s) an earlier scan left were matched.", self.matched));
        }
        if self.scanned == 0 && self.tailored > 0 {
            said.push_str(&format!(" {} top match(es) tailored.", self.tailored));
        }
        let mut shown = HashSet::new();
        for problem in &self.problems {
            if shown.insert(problem) {
                said.push(' ');
                said.push_str(problem);
            }
        }
        if let Some(why) = self.stopped.as_ref().filter(|_| self.scanned > 0) {
            said.push(' ');
            said.push_str(why);
        }
        if let Some(checked) = self.still_open.as_ref().filter(|checked| checked.did_anything()) {
            said.push(' ');
            said.push_str(&checked.summary());
        }
        said
    }

    /// What the scan did with the searches.
    fn searches_text(&self) -> String {
        if self.scanned == 0 {
            return if self.skipped > 0 {
                "Every search was scanned a short while ago, so none was scanned again. Scan again a little later."
                    .to_string()
            } else {
                "There is no active job search to scan.".to_string()
            };
        }
        let searches = if self.scanned == 1 { "search" } else { "searches" };
        let tailored = if self.tailored > 0 {
            format!(", {} tailored", self.tailored)
        } else {
            String::new()
        };
        format!(
            "Scanned {} {searches}: {} posts found, {} new, {} matched{tailored}.",
            self.scanned, self.posts_found, self.posts_new, self.matched
        )
    }
}

/// Why nothing can be scanned now, or None: every post found is matched with the profile, on
/// the model picked for evaluating job posts (any: the one on this computer too).
pub async fn scan_problem(context: &Context) -> Result<Option<String>, ServiceError> {
    if llm_key::llm_settings(context, JOB_EVALUATION).await?.is_none() {
        return Ok(Some(
            "The job scan matches every post it finds on the model picked for evaluating job posts, and none is. Pick one on the API key page."
                .to_string(),
        ));
    }
    if profile::text_for_user(context.db()).await?.is_none() {
        return Ok(Some(
            "Every post is matched with your profile, and there is none yet. Read your CV in setup first.".to_string(),
        ));
    }
    Ok(None)
}

/// How the job scan stands, for the dashboard.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct ScanStatus {
    /// Searches switched on.
    pub active_searches: i64,
    /// Why nothing can be scanned now (scan_problem), or the first search's pause.
    pub problem: Option<String>,
    pub running: bool,
    /// The latest scan of any search.
    pub last_scan: Option<LatestScan>,
    /// New posts the scans found in the last day.
    pub new_last_day: i64,
}

/// The latest scan, as the dashboard says it.
#[derive(Debug, Clone, PartialEq)]
pub struct LatestScan {
    pub started_at: i64,
    /// "found 12, 3 new.", or what went wrong.
    pub text: String,
    pub failed: bool,
}

/// Seconds in a day, which the dashboard counts new posts over.
const DAY_SECONDS: i64 = 86_400;

pub async fn status(context: &Context) -> Result<ScanStatus, ServiceError> {
    let db = context.db();
    let now = chrono::Utc::now().timestamp();
    let running = is_running(context)?;
    let problem = match scan_problem(context).await? {
        Some(problem) => Some(problem),
        None => model::first_pause(db).await?,
    };
    let last_scan = model::last_run(db, None).await?.map(|run| {
        let failed = super::job_search_summary::run_state(&run, running) == super::job_search_summary::RunState::Error;
        LatestScan {
            started_at: run.started_at,
            text: super::job_search_summary::run_text(&run, running),
            failed,
        }
    });
    Ok(ScanStatus {
        active_searches: model::active_count(db).await?,
        problem,
        running,
        last_scan,
        new_last_day: model::new_posts_since(db, now - DAY_SECONDS).await?,
    })
}

/// Whether a scan is running now (here, or in the scheduled `jobfinder scan`): one holds
/// scan_lock.
pub fn is_running(context: &Context) -> Result<bool, ServiceError> {
    scan_lock::is_held(context).map_err(|e| lock_failed(&e))
}

/// The scan running now, as Scan now says it: its search and when it started it.
#[derive(Debug, Clone, PartialEq)]
pub struct RunningScan {
    pub search_id: i64,
    pub search_name: String,
    pub started_at: i64,
}

/// The scan running now, if one is: the latest scan's search (a scan scans its searches one
/// after the other).
pub async fn running_scan(context: &Context) -> Result<Option<RunningScan>, ServiceError> {
    if !is_running(context)? {
        return Ok(None);
    }
    let db = context.db();
    let Some(run) = model::last_run(db, None).await? else {
        return Ok(None);
    };
    let search_name = model::find(db, run.job_search_id)
        .await?
        .map(|search| search.name)
        .unwrap_or_default();
    Ok(Some(RunningScan {
        search_id: run.job_search_id,
        search_name,
        started_at: run.started_at,
    }))
}

/// "A scan is running already: Backend, since 19:02. …", for Scan now.
fn running_text(running: Option<&RunningScan>) -> String {
    match running {
        Some(scan) if !scan.search_name.is_empty() => format!(
            "A scan is running already: {}, since {}. Its steps show on that search's screen as it goes.",
            scan.search_name,
            crate::matches::dates::clock(scan.started_at)
        ),
        _ => "A scan is running already. Its steps show on each search's screen as it goes.".to_string(),
    }
}

/// The lock couldn't be looked at: its file can't be opened.
fn lock_failed(e: &std::io::Error) -> ServiceError {
    crate::log_line!("job_scan: the scan's lock file can't be used: {e}");
    ServiceError::new(
        ErrorKind::Internal,
        format!("The job scan's lock file beside the database can't be used: {e}"),
    )
}

/// What a scan stopped in the task manager says.
pub const STOPPED_SCAN: &str = "The scan was stopped in the task manager.";

/// Scans every active search that isn't paused and wasn't scanned too recently for who started
/// it (Started), and matches the new posts it finds. The one scan behind
/// `jobfinder scan`, Scan now and a desktop window. It is listed in the task manager while it
/// runs, and stops when asked there (also from another JobFinder's window: scan_lock's stop
/// file), after the post it is on is marked failed. How it went is told when it ends
/// (scan_notices::scan_ended).
pub async fn scan(context: Arc<Context>, started: Started) -> Result<ScanReport, ServiceError> {
    let scan_started_at = chrono::Utc::now().timestamp();
    let list = Arc::clone(&context.running);
    let label = match started {
        Started::ByHand => "Manual scan",
        Started::BySchedule { .. } => "Scheduled scan",
        Started::Setup => "Setup scan",
    };
    let scanned = match list
        .run(
            WorkKind::Scan,
            label,
            async {
                let result = if started == Started::Setup {
                    running_work::timeout_unpaused(started.time_limit(), scan_holding_lock(Arc::clone(&context), started)).await
                        .map_err(|_| ServiceError::failed("setup/scan", "The five-minute trial ended. Saved results are kept. Review Job searches for progress and retry failed posts."))?
                } else {
                    scan_holding_lock(Arc::clone(&context), started).await
                };
                if result.is_err() {
                    running_work::mark_failed();
                }
                result
            },
        )
        .await
    {
        Ok(scanned) => scanned,
        Err(Stopped) => {
            crate::log_line!("job_scan: {STOPPED_SCAN} It didn't finish in time, so it was cut off.");
            Err(ServiceError::new(ErrorKind::Failed, STOPPED_SCAN))
        }
    };
    if !matches!(&scanned, Ok(report) if report.stopped.as_deref() == Some("Scheduled scans are snoozed.")) {
        notifications::tell_all(&context, scan_notices::scan_ended(&scanned)).await;
        if let Ok(report) = &scanned {
            crate::mail::service::send_scan_digest(&context, report, scan_started_at).await;
        }
        crate::mail::replies::sync_replies_quietly(&context).await;
    }
    scanned
}

async fn scan_holding_lock(context: Arc<Context>, started: Started) -> Result<ScanReport, ServiceError> {
    let Some(_held) = scan_lock::hold(&context).await.map_err(|e| lock_failed(&e))? else {
        let running = running_scan(&context).await?;
        return Err(ServiceError::new(ErrorKind::TooMany, running_text(running.as_ref())));
    };
    let scheduled = matches!(started, Started::BySchedule { .. });
    let origin = if scheduled { "scheduled" } else { "manual" };
    // Serialize admission with the CLI's snooze update. A snooze just after admission
    // is picked up by the scheduled owner's existing cooperative stop watcher.
    let mut admission = crate::db::write_transaction(context.db()).await?;
    // Clear requests for the previous scan before publishing the new one.
    scan_lock::forget_requests(&context);
    let admitted = sqlx::query("UPDATE scan_preferences SET origin=?, started_at=unixepoch(), last_provider=NULL, activity=json_object('phase', 'preparing') WHERE id=1 AND (NOT ? OR snooze_until <= unixepoch())")
        .bind(origin).bind(scheduled).execute(&mut *admission).await?.rows_affected();
    admission.commit().await?;
    if admitted == 0 {
        return Ok(ScanReport {
            stopped: Some("Scheduled scans are snoozed.".into()),
            ..Default::default()
        });
    }
    let result = crate::task_scope::with_scan(context.db().clone(), async {
        tokio::select! {
            scanned = scan_then_check_open(&context, started) => scanned,
            never = scan_lock::heed_requests(&context, scheduled) => match never {},
        }
    }).await;
    if matches!(&result, Ok(report) if report.stopped.is_none()) {
        sqlx::query(
            "UPDATE scan_preferences SET origin=NULL, started_at=NULL, last_provider=NULL, activity=NULL, \
             last_scan=unixepoch(), snooze_until=0 WHERE id=1",
        )
        .execute(context.db())
        .await?;
    } else {
        sqlx::query(
            "UPDATE scan_preferences SET origin=NULL, started_at=NULL, last_provider=NULL, activity=NULL WHERE id=1",
        )
        .execute(context.db())
        .await?;
    }
    result
}

/// The scan, then the still-open check of the saved matches (still_open), unless the scan
/// stopped before it was done. What the check couldn't do is one of the scan's problems.
async fn scan_then_check_open(context: &Arc<Context>, started: Started) -> Result<ScanReport, ServiceError> {
    if let Err(why) = wait_for_gaming(context, BUSY_GIVE_UP.min(started.time_limit())).await {
        return Ok(ScanReport {
            stopped: Some(why),
            ..Default::default()
        });
    }
    running_work::until_resumed().await;
    if running_work::stop_asked() {
        return Ok(ScanReport { stopped: Some(STOPPED_SCAN.into()), ..Default::default() });
    }
    let mut report = Box::pin(scan_searches(context, started)).await?;
    if report.stopped.is_none() && started != Started::Setup {
        super::scan_status::phase("checking_open").await;
        match Box::pin(still_open::check(context, still_open::PAUSE_BETWEEN_READS)).await {
            Ok(checked) => report.still_open = Some(checked),
            Err(e) => report.problems.push(format!(
                "Checking whether saved jobs are still open failed: {}",
                e.message
            )),
        }
    }
    Ok(report)
}

/// The scan itself, holding the lock.
async fn scan_searches(context: &Arc<Context>, started: Started) -> Result<ScanReport, ServiceError> {
    let context = Arc::clone(context);
    let db = context.db();
    // Holding the lock, no other scan runs: one not finished was cut off.
    let stopped = model::stop_unfinished_runs(db, CUT_OFF, chrono::Utc::now().timestamp()).await?;
    if stopped > 0 {
        crate::log_line!("job_scan: {stopped} earlier scan(s) were cut off before they finished.");
    }
    model::resume_after_new_key(db).await?;
    // A follow-up day needs no model: it is told even when nothing can be scanned.
    company_service::tell_follow_ups(&context).await;
    if let Some(problem) = scan_problem(&context).await? {
        return Err(ServiceError::need_key(problem));
    }
    // The model only searches when it searches the web; every post is matched on it too
    // (match_service), which asks for it there.
    let web = searches_the_web(&context).await?;
    // Read when the first post needs it: a scan that finds nothing to match costs no call for it.
    let mut matching = Matching::new(started);
    let mut report = ScanReport::default();
    // What an earlier scan found but didn't get to match, before it stopped.
    let stopped_before = chrono::Utc::now().timestamp() - RUN_GIVE_UP_SECONDS;
    let unfinished = if started == Started::Setup {
        Vec::new()
    } else {
        model::unfinished_posts(db, stopped_before).await?
    };
    if matching.match_posts(&context, unfinished, &mut report).await {
        let mut searches = model::scannable(db).await?;
        if started == Started::Setup {
            searches.truncate(1);
        }
        let search_count = searches.len();
        for (index, search_id) in searches.into_iter().enumerate() {
            super::scan_status::phase("searching").await;
            super::scan_status::searches(index, search_count).await;
            running_work::until_resumed().await;
            if running_work::stop_asked() {
                report.stopped = Some(STOPPED_SCAN.to_string());
                break;
            }
            let now = chrono::Utc::now().timestamp();
            let scanned_before = now - started.min_seconds_between_scans();
            let Some(run_id) = model::start_run(db, search_id, scanned_before, now).await? else {
                report.skipped += 1;
                continue;
            };
            report.run_ids.push(run_id);
            report.scanned += 1;
            let Some(search) = model::find(db, search_id).await? else {
                continue;
            };
            let found = match search_posts(&context, web, &search, run_id).await {
                Ok(found) => found,
                Err(why) => {
                    report.problems.push(format!("{}: {why}", search.name));
                    continue;
                }
            };
            report.posts_found += found.posts_found;
            report.posts_new += found.new_posts.len() as i64;
            if let Some(problem) = found.problem {
                report.problems.push(format!("{}: {problem}", search.name));
            }
            let posts = if started == Started::Setup {
                found.new_posts.into_iter().take(3).collect()
            } else {
                found.new_posts
            };
            if !matching.match_posts(&context, posts, &mut report).await {
                break;
            }
        }
        if report.stopped.is_none() {
            super::scan_status::searches(search_count, search_count).await;
        }
    }
    matching.write_top_matches(&context, &mut report).await;
    Ok(report)
}

/// Whether matching a post writes its tailored résumé and application right away (ad-hoc single
/// post) or defers writing until the scan has matched every post and picked its top N.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum WriteMode {
    Immediate,
    Deferred,
}

/// A qualifying match discovered during a scan, waiting for the post-match top-N writing pass.
#[derive(Debug, Clone, PartialEq)]
struct WriteCandidate {
    post_id: i64,
    run_id: Option<i64>,
    match_id: i64,
    score: f64,
    ranking_score: f64,
    company_auto: bool,
    override_floor: f64,
    from_scan_run: bool,
    needs_writing: bool,
}

impl WriteCandidate {
    fn effective_rank(&self) -> f64 {
        self.ranking_score.max(self.override_floor)
    }
}

/// What matching one post produced.
enum MatchOutcome {
    Skipped,
    Matched(Option<WriteCandidate>),
}

/// Deduplicates scan candidates by `match_id`, ranks those still needing documents best-first
/// (respecting ranking priorities and followed-company score overrides), and splits them into
/// `(top_to_write, remaining_good)`.
fn select_top_candidates(candidates: Vec<WriteCandidate>, limit: usize) -> (Vec<WriteCandidate>, Vec<WriteCandidate>) {
    let mut by_match: std::collections::HashMap<i64, WriteCandidate> = std::collections::HashMap::new();
    for candidate in candidates {
        match by_match.get_mut(&candidate.match_id) {
            Some(existing) => {
                existing.from_scan_run |= candidate.from_scan_run;
                existing.needs_writing &= candidate.needs_writing;
                existing.company_auto |= candidate.company_auto;
                if candidate.override_floor > existing.override_floor {
                    existing.override_floor = candidate.override_floor;
                }
                if candidate.ranking_score > existing.ranking_score {
                    existing.ranking_score = candidate.ranking_score;
                }
                if existing.run_id.is_none() {
                    existing.run_id = candidate.run_id;
                }
            }
            None => {
                by_match.insert(candidate.match_id, candidate);
            }
        }
    }
    let (mut eligible, mut rest): (Vec<_>, Vec<_>) = by_match.into_values().partition(|c| c.needs_writing);
    eligible.sort_by(|a, b| {
        b.effective_rank()
            .total_cmp(&a.effective_rank())
            .then_with(|| b.score.total_cmp(&a.score))
            .then_with(|| b.company_auto.cmp(&a.company_auto))
            .then_with(|| b.match_id.cmp(&a.match_id))
    });
    let split = limit.min(eligible.len());
    let overflow = eligible.split_off(split);
    rest.extend(overflow);
    (eligible, rest)
}

/// A scan's matching of posts, one after another: the profile, read for the first post and kept
/// for the rest, whether a post was taken up yet (the pause comes between two), until when posts
/// are taken up (Started::time_limit; the time the scan was paused isn't counted), and the
/// qualifying matches collected for the postponed top-N writing pass.
struct Matching {
    cv: Option<ProfileCv>,
    started_one: bool,
    candidates: Vec<WriteCandidate>,
    pause_between: Duration,

    clock: running_work::Clock,
    time_limit: Duration,
}

impl Matching {
    fn new(started: Started) -> Self {
        Matching {
            cv: None,
            started_one: false,
            candidates: Vec::new(),
            pause_between: PAUSE_BETWEEN_POSTS,

            clock: running_work::Clock::start(),
            time_limit: started.time_limit(),
        }
    }

    /// Matches posts into report, each after make_way and within POST_TIME_LIMIT, saying each
    /// one's start and end in the log. Qualifying matches are queued in `self.candidates` instead
    /// of writing documents right away. False when the scan should stop (out of time, or the user
    /// stayed busy; report.stopped says so), the posts left waiting for the next scan.
    async fn match_posts(&mut self, context: &Arc<Context>, post_ids: Vec<i64>, report: &mut ScanReport) -> bool {
        let count = post_ids.len();
        for (index, post_id) in post_ids.into_iter().enumerate() {
            super::scan_status::phase("preparing_post").await;
            super::scan_status::posts(index, count).await;
            if let Err(why) = self.make_way(context).await {
                crate::say!("job_scan: {why}");
                report.stopped = Some(why);
                return false;
            }
            crate::say!("job_scan: post {post_id} ({} of {count}): matching.", index + 1);
            let began = Instant::now();
            // A pause of the scan doesn't count toward the post's time limit.
            let matched =
                running_work::timeout_unpaused(POST_TIME_LIMIT, match_post_once_read(context, post_id, &mut self.cv))
                    .await;
            let minutes = began.elapsed().as_secs_f64() / 60.0;
            match matched {
                Ok(Ok(MatchOutcome::Matched(candidate))) => {
                    crate::say!("job_scan: post {post_id}: matched ({minutes:.1} min).");
                    report.matched += 1;
                    if let Some(candidate) = candidate {
                        self.candidates.push(candidate);
                    }
                }
                Ok(Ok(MatchOutcome::Skipped)) => {
                    crate::say!("job_scan: post {post_id}: nothing to match ({minutes:.1} min).")
                }
                Ok(Err(e)) => {
                    crate::log_line!("job_scan: post {post_id}: failed ({minutes:.1} min): {}", e.message);
                    report.problems.push(e.message);
                }
                Err(_) => {
                    let why = post_took_too_long(post_id);
                    crate::log_line!("job_scan: {why}");
                    report.problems.push(why);
                }
            }
        }
        if count > 0 {
            super::scan_status::posts(count, count).await;
        }
        true
    }

    /// Writes tailored résumés and applications for the top N qualifying matches collected during
    /// this scan (after every search and post has been matched), then delivers good-match
    /// notifications for all kept qualifying matches.
    async fn write_top_matches(&mut self, context: &Arc<Context>, report: &mut ScanReport) {
        let candidates = std::mem::take(&mut self.candidates);
        if candidates.is_empty() {
            return;
        }
        let db = context.db();
        let limit = match auto_write_top(db).await {
            Ok(limit) => limit.max(0) as usize,
            Err(e) => {
                crate::log_line!("job_scan: could not read auto_write_top_matches preference: {e}");
                DEFAULT_AUTO_WRITE_TOP as usize
            }
        };
        let (to_write, mut to_notify) = select_top_candidates(candidates, limit);
        if report.stopped.is_some() || to_write.is_empty() || !has_writing_model(context).await {
            to_notify.extend(to_write);
            notify_good_matches(context, to_notify).await;
            return;
        }
        let total = to_write.len();
        crate::say!("job_scan: writing documents for top {total} qualifying match(es).");
        let mut iter = to_write.into_iter().enumerate();
        while let Some((index, candidate)) = iter.next() {
            super::scan_status::phase("writing_documents").await;
            super::scan_status::posts(index, total).await;
            if let Err(why) = self.make_way(context).await {
                crate::say!("job_scan: {why}");
                report.stopped = Some(why);
                to_notify.push(candidate);
                to_notify.extend(iter.map(|(_, remaining)| remaining));
                break;
            }
            let Ok(Some(saved)) = match_model::find(db, candidate.match_id).await else {
                continue;
            };
            if saved.rejected_at.is_some()
                || dismissed_meanwhile(context, candidate.post_id, candidate.match_id)
                    .await
                    .unwrap_or(false)
            {
                continue;
            }
            let timeline = Timeline {
                db,
                run_id: candidate.run_id,
                post_id: Some(candidate.post_id),
            };
            crate::say!(
                "job_scan: match {} ({} of {total}): writing résumé and application.",
                candidate.match_id,
                index + 1
            );
            let began = Instant::now();
            let outcome = running_work::timeout_unpaused(
                POST_TIME_LIMIT,
                write_documents_for_match(context, &saved, timeline),
            )
            .await;
            let minutes = began.elapsed().as_secs_f64() / 60.0;
            match outcome {
                Ok((wrote_any, errors)) => {
                    if wrote_any {
                        report.tailored += 1;
                    }
                    if !errors.is_empty() {
                        let joined = errors.join(" ");
                        crate::log_line!(
                            "job_scan: match {}: writing finished with error(s) ({minutes:.1} min): {joined}",
                            candidate.match_id
                        );
                        let now = chrono::Utc::now().timestamp();
                        if let Err(e) = model::set_status(
                            db,
                            candidate.post_id,
                            MATCHED,
                            &joined,
                            Some(candidate.match_id),
                            &FoundAbout::default(),
                            now,
                        )
                        .await
                        {
                            crate::log_line!(
                                "job_scan: could not save writing error for post {}: {e}",
                                candidate.post_id
                            );
                        }
                    } else if wrote_any {
                        crate::say!(
                            "job_scan: match {}: documents written ({minutes:.1} min).",
                            candidate.match_id
                        );
                    }
                }
                Err(_) => {
                    let why = format!(
                        "Writing documents for match {} took more than {} minutes, so it was left.",
                        candidate.match_id,
                        POST_TIME_LIMIT.as_secs() / 60
                    );
                    crate::log_line!("job_scan: {why}");
                    report.problems.push(why);
                }
            }
            let kept = !dismissed_meanwhile(context, candidate.post_id, candidate.match_id)
                .await
                .unwrap_or(false);
            if kept && candidate.from_scan_run {
                notifications::tell(context, scan_notices::good_match(&saved)).await;
            }
        }
        if report.stopped.is_none() {
            super::scan_status::posts(total, total).await;
        }
        notify_good_matches(context, to_notify).await;
    }

    /// Waits PAUSE_BETWEEN_POSTS after a post, then while a game runs (game_mode), for at
    /// most BUSY_GIVE_UP and never past the scan's time limit; unless the cloud key stands in
    /// meanwhile (stand_in), which goes on at once. Err says why the scan stops: out of time
    /// (looked at before and after the waits), asked to stop (the task manager; at once), or the
    /// user stayed busy.
    async fn make_way(&mut self, context: &Context) -> Result<(), String> {
        let stopped = || Err(STOPPED_SCAN.to_string());
        running_work::until_resumed().await;
        if running_work::stop_asked() {
            return stopped();
        }
        let left = self.time_left()?;
        if self.started_one && !self.pause_between.is_zero() {
            tokio::select! {
                () = tokio::time::sleep(self.pause_between.min(left)) => {}
                () = running_work::until_stop_asked() => return stopped(),
            }
        }
        self.started_one = true;
        let give_up_after = BUSY_GIVE_UP.min(self.time_left()?);
        wait_for_gaming(context, give_up_after).await?;
        running_work::until_resumed().await;
        if running_work::stop_asked() {
            return stopped();
        }
        self.time_left().map(|_| ())
    }

    /// The scan's time left, or Err (out_of_time) when there is none.
    fn time_left(&self) -> Result<Duration, String> {
        match self.time_limit.checked_sub(self.clock.ran()) {
            Some(left) if !left.is_zero() => Ok(left),
            _ => Err(out_of_time(self.time_limit)),
        }
    }
}

async fn wait_for_gaming(context: &Context, limit: Duration) -> Result<(), String> {
    running_work::timeout_unpaused(limit, stand_in::wait(context))
        .await
        .map_err(|_| "Gaming continued until the scan time limit.".to_string())?
        .map(|_| ())
        .map_err(|e| e.message)
}

/// What a post whose match ran past POST_TIME_LIMIT says.
fn post_took_too_long(post_id: i64) -> String {
    format!(
        "Post {post_id} took more than {} minutes to match, so it was left; a later scan tries it again.",
        POST_TIME_LIMIT.as_secs() / 60
    )
}

/// What a scan that ran for time_limit says.
fn out_of_time(time_limit: Duration) -> String {
    format!(
        "The scan ran for {} minutes, its limit, so it stopped; the posts left are matched by the next scan.",
        time_limit.as_secs() / 60
    )
}

/// The profile, as the CV posts are matched with: its text, and read as the match reads a CV.
pub struct ProfileCv {
    pub text: String,
    pub profile: Profile,
}

/// Matches a post with the profile, read on the first post of a scan and kept for the rest.
/// Writing is deferred until the scan has matched every post.
async fn match_post_once_read(
    context: &Arc<Context>,
    post_id: i64,
    cv: &mut Option<ProfileCv>,
) -> Result<MatchOutcome, ServiceError> {
    let cv = match cv {
        Some(cv) => cv,
        None => cv.insert(profile_cv(context).await?),
    };
    match_post_with(context, post_id, cv, None, WriteMode::Deferred).await
}

/// Whether at least one writing model (résumé or application) is configured.
async fn has_writing_model(context: &Context) -> bool {
    let resume = matches!(llm_key::llm_settings(context, RESUME).await, Ok(Some(_)));
    let application = matches!(llm_key::llm_settings(context, APPLICATION).await, Ok(Some(_)));
    resume || application
}

/// Writes the tailored résumé and application for a saved match, returning whether at least one
/// document was written and any error messages encountered.
async fn write_documents_for_match(
    context: &Arc<Context>,
    saved: &match_model::SavedMatch,
    timeline: Timeline<'_>,
) -> (bool, Vec<String>) {
    let mut wrote_any = false;
    let mut errors = Vec::new();
    for kind in [RESUME, APPLICATION] {
        match write_document(context, saved, kind, timeline).await {
            WriteOutcome::Written => wrote_any = true,
            WriteOutcome::Skipped => {}
            WriteOutcome::Failed(why) => errors.push(why),
        }
    }
    (wrote_any, errors)
}

/// Sends good-match notifications for scan-discovered matches that were not already notified.
async fn notify_good_matches(context: &Context, candidates: Vec<WriteCandidate>) {
    let db = context.db();
    for candidate in candidates {
        if !candidate.from_scan_run {
            continue;
        }
        let Ok(Some(saved)) = match_model::find(db, candidate.match_id).await else {
            continue;
        };
        if saved.rejected_at.is_some() {
            continue;
        }
        if dismissed_meanwhile(context, candidate.post_id, candidate.match_id)
            .await
            .unwrap_or(false)
        {
            continue;
        }
        notifications::tell(context, scan_notices::good_match(&saved)).await;
    }
}

/// The profile read once for a whole scan, rather than once per post.
async fn profile_cv(context: &Context) -> Result<ProfileCv, ServiceError> {
    let Some(text) = profile::text_for_user(context.db()).await? else {
        return Err(ServiceError::need_key(
            "Every post is matched with your profile, and there is none yet. Read your CV in setup first.",
        ));
    };
    super::scan_status::phase("reading_profile").await;
    let profile = match_service::extract_cv(context, &text).await?;
    Ok(ProfileCv { text, profile })
}

/// The posts one scan of a search found.
struct SearchFound {
    posts_found: i64,
    /// The ones the search didn't have, added to it.
    new_posts: Vec<i64>,
    /// What went wrong, though something was found.
    problem: Option<String>,
}

/// Keeps a run's steps (run_steps), for the search's page. A step that can't be kept is logged,
/// and the scan goes on.
#[derive(Clone, Copy)]
struct Timeline<'a> {
    db: &'a sqlx::SqlitePool,
    /// None for a post no scan found (added by its link): its steps aren't kept.
    run_id: Option<i64>,
    post_id: Option<i64>,
}

/// A step starting now.
struct StepStart {
    kind: &'static str,
    started_at_ms: i64,
}

impl Timeline<'_> {
    fn start(&self, kind: &'static str) -> StepStart {
        StepStart {
            kind,
            started_at_ms: chrono::Utc::now().timestamp_millis(),
        }
    }

    /// Keeps a step that started at started, as text, with the model's calls in it.
    async fn keep(&self, started: StepStart, text: &str, failed: bool, calls: &[Exchange]) {
        let Some(run_id) = self.run_id else {
            return;
        };
        let step = NewStep {
            run_id,
            post_id: self.post_id,
            kind: started.kind,
            text,
            failed,
            started_at_ms: started.started_at_ms,
            took_ms: chrono::Utc::now().timestamp_millis() - started.started_at_ms,
            calls,
        };
        if let Err(e) = run_steps::add(self.db, &step).await {
            crate::log_line!("job_scan: keeping a step of run {run_id} failed: {e}");
        }
    }
}

/// Where a scan looks for a search's posts.
#[derive(Debug, Clone, PartialEq)]
struct Sources {
    /// The sites the app reads itself.
    read: Vec<JobSite>,
    /// Whether the model searches the rest of the web too.
    web: bool,
}

/// Where search is looked for: every site the app reads, but the ones the search skips, and the
/// rest of the web when web_search can (the key picked is OpenAI's).
fn sources(search: &model::JobSearch, web_search: bool) -> Sources {
    let read = JobSite::ALL
        .into_iter()
        .chain(JobSite::SIGNED_IN)
        .filter(|site| {
            !search
                .skipped_sites
                .iter()
                .any(|domain| JobSite::of(domain) == Some(*site))
        })
        .collect();
    Sources { read, web: web_search }
}

/// Whether url is on one of the sites skipped (a domain, or a part of one).
fn on_skipped_site(url: &str, skipped: &[String]) -> bool {
    let Some(host) = url::Url::parse(url)
        .ok()
        .and_then(|url| url.host_str().map(str::to_lowercase))
    else {
        return false;
    };
    let host = host.strip_prefix("www.").unwrap_or(&host);
    skipped
        .iter()
        .any(|domain| host == domain || host.ends_with(&format!(".{domain}")))
}

/// Whether the key picked for evaluating job posts searches the web (OpenAI's does).
pub async fn searches_the_web(context: &Context) -> Result<bool, ServiceError> {
    Ok(llm_key::llm_settings(context, JOB_EVALUATION)
        .await?
        .is_some_and(|key| key.provider == OPENAI))
}

/// The posts sources list for search, and what went wrong on the way.
#[derive(Debug, Default)]
struct Listed {
    posts: Vec<ListedPost>,
    problems: Vec<String>,
    input_tokens: i64,
    output_tokens: i64,
}

/// Looks for new posts that fit search on its sources, and adds the ones the search doesn't
/// have, at most POSTS_PER_SCAN. The run keeps what it found and cost, and what went wrong; it
/// failed when nothing could be searched.
async fn search_posts(
    context: &Context,
    web: bool,
    search: &model::JobSearch,
    run_id: i64,
) -> Result<SearchFound, String> {
    let db = context.db();
    let timeline = Timeline {
        db,
        run_id: Some(run_id),
        post_id: None,
    };
    if let Err(e) = run_steps::forget_old(db, search.id).await {
        crate::log_line!("job_scan: forgetting search {}'s old steps failed: {e}", search.id);
    }
    let sources = sources(search, web);
    let now = chrono::Utc::now().timestamp();
    // The followed companies' openings come first, and are all added, each company's as soon as
    // it is checked: they were asked for by name, and their career page isn't asked about again
    // until it changes, so a scan stopped later must not lose them.
    super::scan_status::phase("checking_companies").await;
    let companies = followed_companies(context, search, run_id, timeline).await?;
    super::scan_status::phase("reading_sites").await;
    let mut listed = read_sites(context, &sources.read, search, timeline).await;
    if web && sources.web {
        super::scan_status::phase("searching_web").await;
        match web_posts(context, search, &[], timeline).await {
            Ok(found) => {
                listed.posts.extend(found.posts);
                listed.input_tokens = found.input_tokens;
                listed.output_tokens = found.output_tokens;
            }
            Err(why) => listed.problems.push(why),
        }
    }
    super::scan_status::phase("saving_posts").await;
    let mut new_posts = companies.new_posts;
    listed
        .posts
        .retain(|post| !on_skipped_site(&post.url, &search.skipped_sites));
    let company_posts = companies.posts_found;
    for post in &listed.posts {
        if new_posts.len() >= POSTS_PER_SCAN {
            break;
        }
        let post = NewPost {
            url: &post.url,
            title: &post.title,
            company: &post.company,
            location: &post.location,
        };
        let added = model::add_post(db, search.id, Some(run_id), &post, now)
            .await
            .map_err(|e| e.to_string())?;
        new_posts.extend(added);
    }
    let posts_found = (company_posts + listed.posts.len()) as i64;
    let started = timeline.start(run_steps::POSTS);
    timeline
        .keep(started, &posts_text(posts_found, new_posts.len()), false, &[])
        .await;
    let error = run_error(&listed.problems, posts_found, new_posts.len());
    let end = RunEnd {
        posts_found,
        posts_new: new_posts.len() as i64,
        input_tokens: listed.input_tokens,
        output_tokens: listed.output_tokens,
        error: error.clone(),
    };
    model::finish_run(db, run_id, &end, now)
        .await
        .map_err(|e| e.to_string())?;
    if posts_found == 0 && !listed.problems.is_empty() {
        return Err(error);
    }
    if !error.is_empty() {
        crate::log_line!("job_scan: search {}: {error}", search.id);
    }
    Ok(SearchFound {
        posts_found,
        new_posts,
        problem: (!error.is_empty()).then_some(error),
    })
}

/// "26 posts listed, 6 new.", and that the rest wait when a scan's worth is new.
fn posts_text(posts_found: i64, posts_new: usize) -> String {
    let said = format!("{posts_found} posts listed, {posts_new} new.");
    if posts_new >= POSTS_PER_SCAN {
        format!("{said} That is a scan's worth: the rest are added next time.")
    } else {
        said
    }
}

/// The run's error: none when nothing went wrong; what went wrong, after what was found anyway.
fn run_error(problems: &[String], posts_found: i64, posts_new: usize) -> String {
    if problems.is_empty() {
        return String::new();
    }
    let problems = problems.join(" ");
    if posts_found == 0 {
        format!("The scan failed: {problems}")
    } else {
        format!("Found {posts_found}, {posts_new} new, but: {problems}")
    }
}

/// The posts sites list for each of search's terms near its place, newest first, taking turns
/// between the lists so each site and term gets its share of a scan's posts. A signed-in site
/// (LinkedIn, Indeed) is read for SIGNED_IN_TERMS terms at most, and not after a failure: that
/// may be the site asking to sign in again.
async fn read_sites(context: &Context, sites: &[JobSite], search: &model::JobSearch, timeline: Timeline<'_>) -> Listed {
    let place = search_place(search);
    let signed_in = context.signed_in.as_ref();
    let mut lists = Vec::new();
    let mut problems = Vec::new();
    for site in sites {
        if let Some(paused) = paused_site(*site, signed_in) {
            let started = timeline.start(run_steps::SITE);
            timeline.keep(started, &format!("Skipped: {paused}"), false, &[]).await;
            continue;
        }
        let mut failed = None;
        let terms = job_search_rules::search_terms(&search.keywords);
        let most = if site.is_signed_in() {
            SIGNED_IN_TERMS
        } else {
            terms.len()
        };
        for term in terms.into_iter().take(most) {
            // Paused in the task manager: the next site or term waits until it is resumed.
            running_work::until_resumed().await;
            let started = timeline.start(run_steps::SITE);
            let read = site.search(&term, place, signed_in).await;
            let said = site_text(site.domain(), &term, place, &read);
            timeline.keep(started, &said, read.is_err(), &[]).await;
            match read {
                Ok(posts) => lists.push(posts),
                Err(why) => failed = Some(why),
            }
            if failed.is_some() && site.is_signed_in() {
                break;
            }
        }
        if let Some(why) = failed {
            crate::log_line!(
                "job_scan: search {}: reading {} failed: {why}",
                search.id,
                site.domain()
            );
            problems.push(site_problem(site.domain(), signed_in));
        }
    }
    Listed {
        posts: taking_turns(lists),
        problems,
        ..Listed::default()
    }
}

/// What the followed companies gave a scan: their posts found, and the ones added.
struct CompanyPosts {
    posts_found: usize,
    new_posts: Vec<i64>,
}

/// Checks the companies due for search, adding each one's openings (not on a skipped site) to
/// the search before its check is kept. Err when a post couldn't be saved.
async fn followed_companies(
    context: &Context,
    search: &model::JobSearch,
    run_id: i64,
    timeline: Timeline<'_>,
) -> Result<CompanyPosts, String> {
    let mut found_here = CompanyPosts {
        posts_found: 0,
        new_posts: Vec::new(),
    };
    let checked_before = chrono::Utc::now().timestamp() - company_check::CHECK_EVERY_SECONDS;
    let due = match company_model::due_for_check(context.db(), search.id, checked_before).await {
        Ok(due) => due,
        Err(e) => {
            crate::log_line!(
                "job_scan: search {}: the followed companies couldn't be read: {e}",
                search.id
            );
            return Ok(found_here);
        }
    };
    for company in due {
        running_work::until_resumed().await;
        if running_work::stop_asked() {
            break;
        }
        // The check's first step counts the time the whole check took.
        let mut started = Some(timeline.start(run_steps::SITE));
        let (found, checked) = company_check::check(context, &company).await;
        for (said, failed) in &found.steps {
            let step = started.take().unwrap_or_else(|| timeline.start(run_steps::SITE));
            timeline.keep(step, said, *failed, &[]).await;
        }
        notifications::tell_all(context, found.notices).await;
        let now = chrono::Utc::now().timestamp();
        for post in found
            .posts
            .iter()
            .filter(|post| !on_skipped_site(&post.url, &search.skipped_sites))
        {
            found_here.posts_found += 1;
            let post = NewPost {
                url: &post.url,
                title: &post.title,
                company: &post.company,
                location: &post.location,
            };
            let added = model::add_post(context.db(), search.id, Some(run_id), &post, now)
                .await
                .map_err(|e| e.to_string())?;
            found_here.new_posts.extend(added);
        }
        company_check::keep(context, &company, &checked).await;
    }
    Ok(found_here)
}

/// Why the scan leaves site alone, when it is a signed-in site the signed-in browser is paused
/// on: it is skipped then, quietly (Job searches says why), rather than failing every scan.
fn paused_site(site: JobSite, signed_in: Option<&SignedInBrowser>) -> Option<String> {
    if !site.is_signed_in() {
        return None;
    }
    signed_in?.pause_of(site.domain())
}

/// What the scan's status says of a site it couldn't read: short, since the step in the scan's
/// timeline and the log say why in full.
fn site_problem(domain: &str, signed_in: Option<&SignedInBrowser>) -> String {
    if signed_in.is_some_and(|browser| browser.is_paused(domain)) {
        format!("{domain} is skipped from now on (Job searches says why).")
    } else {
        format!("{domain} couldn't be read (the scan's timeline says why).")
    }
}

/// "jobnet.dk, “PHP udvikler” near Odense: 20 posts." or what went wrong.
fn site_text(domain: &str, term: &str, place: &str, read: &Result<Vec<ListedPost>, String>) -> String {
    let near = if place.is_empty() {
        String::new()
    } else {
        format!(" near {place}")
    };
    match read {
        Ok(posts) => format!("{domain}, “{term}”{near}: {} posts.", posts.len()),
        Err(why) => format!("{domain}, “{term}”{near}: {why}"),
    }
}

/// The place a search's sites are read near: its own, or anywhere for one that says only
/// remote.
fn search_place(search: &model::JobSearch) -> &str {
    let place = search.location.trim();
    if place.eq_ignore_ascii_case("remote") {
        ""
    } else {
        place
    }
}

/// The lists' posts, the first of each, then the second of each, and so on.
fn taking_turns(lists: Vec<Vec<ListedPost>>) -> Vec<ListedPost> {
    let mut iterators: Vec<_> = lists.into_iter().map(Vec::into_iter).collect();
    let mut posts = Vec::new();
    loop {
        let before = posts.len();
        posts.extend(iterators.iter_mut().filter_map(Iterator::next));
        if posts.len() == before {
            return posts;
        }
    }
}

/// Asks the model, searching the web (on domains, [] for any), for new posts that fit search.
async fn web_posts(
    context: &Context,
    search: &model::JobSearch,
    domains: &[String],
    timeline: Timeline<'_>,
) -> Result<Listed, String> {
    let recent = model::recent_posts(context.db(), search.id, RECENT_POSTS_SKIPPED)
        .await
        .map_err(|e| e.to_string())?;
    let (system, user) = scan_prompt(search, domains, &recent);
    let sites: Vec<&str> = domains.iter().map(String::as_str).collect();
    let started = timeline.start(run_steps::WEB);
    let llm = llm_key::llm(context, &task_model::READ_JOB)
        .await
        .map_err(|e| e.message)?
        .llm;
    if !matches!(llm.adapter, crate::llm::Adapter::Openai(_)) {
        return Ok(Listed::default());
    }
    let (answer, calls) =
        transcript::recording(llm.web_search(&system, &user, &posts_schema(), &sites, SEARCH_COUNTRY, Effort::Low))
            .await;
    let said = web_text(domains, answer.as_ref().map(|answer| found_posts(&answer.answer).len()));
    timeline.keep(started, &said, answer.is_err(), &calls).await;
    let answer = answer.map_err(|e| {
        crate::log_line!(
            "job_scan: searching the web for search {} failed: {}",
            search.id,
            e.message
        );
        format!("Searching the web failed: {}", e.message)
    })?;
    let posts = found_posts(&answer.answer)
        .iter()
        .map(|post| ListedPost {
            url: post.url.to_string(),
            title: post.title.to_string(),
            company: post.company.to_string(),
            location: post.location.to_string(),
        })
        .collect();
    Ok(Listed {
        posts,
        problems: Vec::new(),
        input_tokens: answer.input_tokens,
        output_tokens: answer.output_tokens,
    })
}

/// "Web search on thehub.io: 4 posts." (or on any other site), or that it failed.
fn web_text(domains: &[String], found: Result<usize, &crate::llm::LlmException>) -> String {
    let on = if domains.is_empty() {
        "any other site".to_string()
    } else {
        domains.join(", ")
    };
    match found {
        Ok(found) => format!("Web search on {on}: {found} posts."),
        Err(e) => format!("Web search on {on} failed: {}", e.message),
    }
}

/// The posts of the model's answer with an http(s) link, at most POSTS_PER_SCAN.
fn found_posts(answer: &Value) -> Vec<NewPost<'_>> {
    answer["posts"]
        .as_array()
        .map(Vec::as_slice)
        .unwrap_or_default()
        .iter()
        .take(POSTS_PER_SCAN)
        .map(|post| NewPost {
            url: text_of(post, "url").trim(),
            title: text_of(post, "title"),
            company: text_of(post, "company"),
            location: text_of(post, "location"),
        })
        .filter(|post| job_search_rules::is_http_link(post.url))
        .collect()
}

/// A post's field as text, "" when it isn't.
fn text_of<'a>(post: &'a Value, key: &str) -> &'a str {
    post[key].as_str().unwrap_or("")
}

/// The answer the scan asks for: the posts, each with its link, title, company and location.
fn posts_schema() -> Value {
    json!({
        "type": "object",
        "additionalProperties": false,
        "required": ["posts"],
        "properties": {
            "posts": {
                "type": "array",
                "items": {
                    "type": "object",
                    "additionalProperties": false,
                    "required": ["url", "title", "company", "location"],
                    "properties": {
                        "url": { "type": "string" },
                        "title": { "type": "string" },
                        "company": { "type": "string" },
                        "location": { "type": "string" },
                    },
                },
            },
        },
    })
}

/// The web search's instructions and question for search: what to look for, where (on domains,
/// [] for any site but the ones the app reads itself), and the posts it found lately (to skip).
fn scan_prompt(search: &model::JobSearch, domains: &[String], recent: &[RecentPost]) -> (String, String) {
    let system = format!(
        "You find job posts on the web for a job seeker in Denmark. Search the job sites (Jobnet, Jobindex, LinkedIn Jobs, The Hub, Graduateland, Indeed and the like) and company career pages for open positions that fit what they are looking for, and list them.

- Only open positions that were published or updated in the last 14 days and still take applications. No expired posts, no articles, no search result pages, no company pages without a specific job.
- url is the address of the job post itself, exactly as you found it. Never make one up or guess one: leave out a post whose address you don't have.
- title, company and location as the post gives them; location is the town or \"Remote\".
- At most {POSTS_PER_SCAN} posts, the best fits first. Skip the posts listed as found already, also when you find them under another address.
- Answer with an empty list when you find nothing new that fits."
    );
    let location = search.location.trim();
    let place = if location.is_empty() {
        "anywhere in Denmark"
    } else {
        location
    };
    let remote = if search.remote_ok {
        "\nRemote positions (from Denmark) fit too."
    } else {
        ""
    };
    let sites = if domains.is_empty() {
        let read: Vec<&str> = sources(search, true).read.iter().map(|site| site.domain()).collect();
        let mut sites = format!("\nSkip {}: they are searched separately.", read.join(", "));
        if !search.skipped_sites.is_empty() {
            sites.push_str(&format!("\nLeave out posts on {}.", search.skipped_sites.join(", ")));
        }
        sites
    } else {
        format!("\nSearch only these sites: {}.", domains.join(", "))
    };
    let skip = if recent.is_empty() {
        "- (none yet)".to_string()
    } else {
        recent.iter().map(skip_line).collect::<Vec<_>>().join("\n")
    };
    let user = format!(
        "Looking for: {}\nWhere: {place}{remote}{sites}\n\nFound already:\n{skip}",
        search.keywords
    );
    (system, user)
}

/// "- PHP developer Acme (https://…)": a post the scan found already.
fn skip_line(post: &RecentPost) -> String {
    let named = format!("{} {}", post.title, post.company);
    format!("- {} ({})", named.trim(), post.url)
}

/// Matches one post on its own (one added by its link, or tried again), with the profile as it
/// is now. Ok(true) when it is matched and saved.
pub async fn match_post(context: Arc<Context>, post_id: i64) -> Result<bool, ServiceError> {
    let cv = profile_cv(&context).await?;
    Ok(matches!(
        match_post_with(&context, post_id, &cv, None, WriteMode::Immediate).await?,
        MatchOutcome::Matched(_)
    ))
}

/// Matches a found post with the profile and saves the match. In `WriteMode::Immediate` (ad-hoc
/// single post), writes the tailored résumé and application right away when eligible; in
/// `WriteMode::Deferred` (inside a scan), returns a `WriteCandidate` so the scan can write for
/// its top N qualifying matches once all posts have been matched.
async fn match_post_with(
    context: &Arc<Context>,
    post_id: i64,
    cv: &ProfileCv,
    sent: Option<page_reader::Page>,
    write_mode: WriteMode,
) -> Result<MatchOutcome, ServiceError> {
    let db = context.db();
    let Some(post) = model::for_matching(db, post_id).await? else {
        return Ok(MatchOutcome::Skipped);
    };
    if !claim(context, post_id).await? {
        return Ok(MatchOutcome::Skipped);
    }
    let url = post.url.clone();
    let list = Arc::clone(&context.running);
    let matching = list.run(
        WorkKind::Matching,
        url,
        match_claimed(context, post_id, post, cv, sent, write_mode),
    );
    // The claim is kept fresh while the match runs, however long it is paused in the task
    // manager, so Try again or another scan doesn't take the post over meanwhile.
    let matched = tokio::select! {
        matched = matching => matched,
        never = keep_claim(context, post_id) => match never {},
    };
    match matched {
        Ok(matched) => matched,
        // Not finished in its grace: dropped, so it is marked here.
        Err(Stopped) => {
            let now = chrono::Utc::now().timestamp();
            let failed = format!("The match failed: {}", Stopped::SAID);
            model::set_status(
                context.db(),
                post_id,
                FAILED,
                &failed,
                None,
                &FoundAbout::default(),
                now,
            )
            .await?;
            Ok(MatchOutcome::Skipped)
        }
    }
}

/// match_post_with's work once the post is claimed for it.
async fn match_claimed(
    context: &Arc<Context>,
    post_id: i64,
    post: model::PostForMatching,
    cv: &ProfileCv,
    sent: Option<page_reader::Page>,
    write_mode: WriteMode,
) -> Result<MatchOutcome, ServiceError> {
    let db = context.db();
    // A post's steps are on the run that found it.
    let timeline = Timeline {
        db,
        run_id: post.job_search_run_id,
        post_id: Some(post_id),
    };
    let set = |status: &'static str, error: String, match_id: Option<i64>, found: FoundAbout| async move {
        let now = chrono::Utc::now().timestamp();
        model::set_status(db, post_id, status, &error, match_id, &found, now).await
    };
    super::scan_status::phase("fetching_post").await;
    let started = timeline.start(run_steps::READ);
    let read = match sent {
        Some(page) => Ok(page),
        // A plain fetch isn't work of its own in the task manager: a stop ends it here.
        None => tokio::select! {
            read = retry_read(|| page_reader::read(&post.url, context.readers()), READ_RETRY_PAUSE) => read,
            () = running_work::until_stop_asked() => Err(Stopped::SAID.to_string()),
        },
    };
    timeline
        .keep(started, &read_text(&post.url, &read), read.is_err(), &[])
        .await;
    let page = match read {
        Ok(page) => page,
        // Stopped, not a link that doesn't open: the post is matched again by Retry.
        Err(why) if read_was_stopped(&why) => {
            let failed = format!("The match failed: {}", Stopped::SAID);
            set(FAILED, failed, None, FoundAbout::default()).await?;
            return Ok(MatchOutcome::Skipped);
        }
        Err(why) => {
            crate::log_line!("job_scan: post {post_id}: {}: {why}", post.url);
            // A read error says nothing about whether the page contains a job. After the
            // bounded retries it stays visibly failed, available for Try again.
            set(
                FAILED,
                format!("The post couldn't be fetched: {why}"),
                None,
                FoundAbout::default(),
            )
            .await?;
            return Ok(MatchOutcome::Skipped);
        }
    };
    // An opening written out on a career page says which of the page's openings it is, and is
    // saved by its own link, not the page's (it may redirect without the opening's part), so
    // its still-open check reads it as that opening.
    let job_text = company_check::opening_text(&post.url, page_text(&page));
    let mut page = page;
    if company_check::inline_opening(&post.url).is_some() {
        page.url = post.url.clone();
    }
    let matched = match matched_post(context, &page, &job_text, cv, timeline).await {
        Ok(matched) => matched,
        Err(e) => {
            set(
                FAILED,
                format!("The match failed: {}", e.message),
                None,
                FoundAbout::default(),
            )
            .await?;
            return Ok(MatchOutcome::Skipped);
        }
    };
    let (match_id, found) = match matched {
        Matched::NotAJob(why) => {
            set(NOT_A_JOB, why.to_string(), None, FoundAbout::default()).await?;
            return Ok(MatchOutcome::Skipped);
        }
        Matched::Saved(match_id, found) => (match_id, found),
    };
    let Some(saved) = match_model::find(db, match_id).await? else {
        set(FAILED, "The match wasn't saved.".to_string(), None, found).await?;
        return Ok(MatchOutcome::Skipped);
    };
    // The same job found again for a match the user rejected stays out of sight.
    if saved.rejected_at.is_some() {
        set(DISMISSED, String::new(), Some(match_id), found).await?;
        return Ok(MatchOutcome::Skipped);
    }
    if dismissed_meanwhile(context, post_id, match_id).await? {
        set(DISMISSED, String::new(), Some(match_id), found).await?;
        return Ok(MatchOutcome::Skipped);
    }
    let company_auto = company_service::writes_documents_for(db, &saved.company).await;
    let good = (tailors(saved.score, post.tailor_from_score) || company_auto)
        && !disqualifier_notice::blocks_tailoring(&saved.items);
    if write_mode == WriteMode::Deferred {
        set(MATCHED, String::new(), Some(match_id), found).await?;
        let kept = !dismissed_meanwhile(context, post_id, match_id).await?;
        if !kept {
            return Ok(MatchOutcome::Skipped);
        }
        let candidate = if good {
            let ranking_score: f64 =
                sqlx::query_scalar("SELECT COALESCE(ranking_score, score) FROM matches WHERE id = ?1")
                    .bind(match_id)
                    .fetch_optional(db)
                    .await?
                    .unwrap_or(saved.score);
            let override_floor = if company_auto {
                match saved.tag.as_str() {
                    "top" => crate::matches::matcher::tags::TOP_FROM,
                    "good" => crate::matches::matcher::tags::GOOD_FROM,
                    _ => 0.0,
                }
            } else {
                0.0
            };
            Some(WriteCandidate {
                post_id,
                run_id: post.job_search_run_id,
                match_id,
                score: saved.score,
                ranking_score,
                company_auto,
                override_floor,
                from_scan_run: post.job_search_run_id.is_some(),
                needs_writing: saved.resume_written_at.is_none() || saved.application_written_at.is_none(),
            })
        } else {
            None
        };
        return Ok(MatchOutcome::Matched(candidate));
    }
    let mut errors = Vec::new();
    if good {
        let (_, write_errors) = write_documents_for_match(context, &saved, timeline).await;
        errors.extend(write_errors);
    }
    set(MATCHED, errors.join(" "), Some(match_id), found).await?;
    let kept = !dismissed_meanwhile(context, post_id, match_id).await?;
    // A post the user added (by its link, or from the extension) is one they are looking at.
    if kept && good && post.job_search_run_id.is_some() {
        notifications::tell(context, scan_notices::good_match(&saved)).await;
    }
    Ok(if kept {
        MatchOutcome::Matched(None)
    } else {
        MatchOutcome::Skipped
    })
}

/// Whether reading a post failed because it was stopped in the task manager: the post's match,
/// or the browser reading it (whose error says so).
fn read_was_stopped(why: &str) -> bool {
    running_work::stop_asked() || why.contains(Stopped::SAID)
}

async fn retry_read<T, F, Fut>(mut read: F, pause: Duration) -> Result<T, String>
where
    F: FnMut() -> Fut,
    Fut: Future<Output = Result<T, String>>,
{
    for attempt in 1..=READ_ATTEMPTS {
        running_work::until_resumed().await;
        if running_work::stop_asked() {
            return Err(Stopped::SAID.to_string());
        }
        match read().await {
            Ok(page) => return Ok(page),
            Err(why) if attempt == READ_ATTEMPTS || read_was_stopped(&why) => return Err(why),
            Err(_) => tokio::time::sleep(pause * attempt).await,
        }
    }
    unreachable!("the last read returns its result")
}

/// Forever, while a post's match runs: says every KEEP_CLAIM_EVERY that it still runs
/// (job_scan_model::keep_claim). A failed write is logged; the next one tries again.
async fn keep_claim(context: &Context, post_id: i64) -> std::convert::Infallible {
    loop {
        tokio::time::sleep(KEEP_CLAIM_EVERY).await;
        let now = chrono::Utc::now().timestamp();
        if let Err(e) = model::keep_claim(context.db(), post_id, now).await {
            crate::log_line!("job_scan: post {post_id}'s claim couldn't be kept fresh: {e}");
        }
    }
}

/// Claims a post for a match starting now (job_scan_model::claim_for_matching); false when it
/// isn't to be matched now (one is running on it, or it is matched or dismissed).
async fn claim(context: &Context, post_id: i64) -> Result<bool, ServiceError> {
    let now = chrono::Utc::now().timestamp();
    Ok(model::claim_for_matching(context.db(), post_id, now - RUN_GIVE_UP_SECONDS, now).await?)
}

/// Whether the user dismissed the post while it was being matched; its new match is rejected
/// then, as a dismissal rejects a post's match (search_service::dismiss).
async fn dismissed_meanwhile(context: &Context, post_id: i64, match_id: i64) -> Result<bool, ServiceError> {
    let db = context.db();
    let dismissed = model::post_status(db, post_id)
        .await?
        .is_some_and(|(_, status)| status == DISMISSED);
    if dismissed {
        let now = chrono::Utc::now().timestamp();
        match_model::reject(db, match_id, &[], now).await?;
    }
    Ok(dismissed)
}

/// What matching a fetched post came to.
enum Matched {
    /// The page isn't a job post the match could read, and why.
    NotAJob(&'static str),
    /// Saved as this match (or matched before as it), with the title and company it read.
    Saved(i64, FoundAbout),
}

/// The page read, matched with the profile and saved, unless the same post text was matched
/// with the same profile before.
async fn matched_post(
    context: &Context,
    page: &page_reader::Page,
    job_text: &str,
    cv: &ProfileCv,
    timeline: Timeline<'_>,
) -> Result<Matched, ServiceError> {
    const MISSING_JOB: &str = "The page says the job post could not be found.";
    const CLOSED_JOB: &str = "The page says the job post is closed or expired.";
    const NO_JOB_POST: &str =
        "This page has no job post the match could read. It may need JavaScript, or the post is gone.";
    let mut page = page.clone();
    let mut job_text = job_text.to_string();
    if let Some(reason) = closed_or_missing_notice(&page.title, &job_text, MISSING_JOB, CLOSED_JOB) {
        return Ok(Matched::NotAJob(reason));
    }
    if let Some(existing) = match_service::already_matched(context, &cv.text, &job_text).await? {
        let started = timeline.start(run_steps::MATCH);
        timeline
            .keep(
                started,
                "Matched before: the same post with the same profile.",
                false,
                &[],
            )
            .await;
        return Ok(Matched::Saved(existing, FoundAbout::default()));
    }
    let mut job = extract_job_step(context, &job_text, timeline).await?;
    // If a plain HTTP read yielded no job details at all, retry once in the headless browser so
    // JS-rendered job widgets embedded in larger CMS pages still get read.
    if has_no_job_post(&job) && page.read_with == ReadWith::Page && context.pdf_reader.is_some() {
        super::scan_status::phase("fetching_post").await;
        let started = timeline.start(run_steps::READ);
        let browser_read = page_reader::render_in_browser(&page.url, &page.title, context.readers()).await;
        match browser_read {
            Ok(Some(rendered)) => {
                timeline
                    .keep(started, &read_text(&page.url, &Ok(rendered.clone())), false, &[])
                    .await;
                let rendered_text = company_check::opening_text(&page.url, page_text(&rendered));
                if let Some(reason) = closed_or_missing_notice(&rendered.title, &rendered_text, MISSING_JOB, CLOSED_JOB)
                {
                    return Ok(Matched::NotAJob(reason));
                }
                if rendered_text != job_text {
                    if let Some(existing) = match_service::already_matched(context, &cv.text, &rendered_text).await? {
                        let started = timeline.start(run_steps::MATCH);
                        timeline
                            .keep(
                                started,
                                "Matched before: the same post with the same profile.",
                                false,
                                &[],
                            )
                            .await;
                        return Ok(Matched::Saved(existing, FoundAbout::default()));
                    }
                    let retried = extract_job_step(context, &rendered_text, timeline).await?;
                    if company_check::inline_opening(&page.url).is_none() {
                        page.url = rendered.url;
                    }
                    page.title = rendered.title;
                    page.text = rendered.text;
                    page.read_with = rendered.read_with;
                    job_text = rendered_text;
                    job = retried;
                }
            }
            Ok(None) => {}
            Err(why) if read_was_stopped(&why) => {
                return Err(ServiceError::failed("job_scan/read", Stopped::SAID));
            }
            Err(why) => {
                timeline
                    .keep(started, &read_text(&page.url, &Err(why)), true, &[])
                    .await;
            }
        }
    }
    if still_open::missing_job_notice(&job.job_title) {
        return Ok(Matched::NotAJob(MISSING_JOB));
    }
    if has_no_job_post(&job) {
        return Ok(Matched::NotAJob(NO_JOB_POST));
    }
    let found = FoundAbout {
        title: if job.job_title.is_empty() {
            page.title.clone()
        } else {
            job.job_title.clone()
        },
        company: job.company.clone(),
    };
    let request = MatchRequest {
        job,
        profile: cv.profile.clone(),
        job_text,
        job_url: page.url.clone(),
        cv_name: PROFILE_CV_NAME.to_string(),
        cv_text: cv.text.clone(),
    };
    let started = timeline.start(run_steps::MATCH);
    super::scan_status::phase("matching_post").await;
    let (scored, calls) = transcript::recording(match_service::ai_match(context, &request)).await;
    super::scan_status::phase("saving_match").await;
    let said = match &scored {
        Ok(scored) => match_text(scored),
        Err(e) => format!("The match failed: {}", e.message),
    };
    timeline.keep(started, &said, scored.is_err(), &calls).await;
    let scored = scored?;
    match scored.saved_id {
        Some(id) => Ok(Matched::Saved(id, found)),
        None => Err(ServiceError::failed(
            "job_scan/match",
            scored
                .save_error
                .unwrap_or_else(|| "The match wasn't saved.".to_string()),
        )),
    }
}

async fn extract_job_step(
    context: &Context,
    job_text: &str,
    timeline: Timeline<'_>,
) -> Result<crate::matches::Job, ServiceError> {
    super::scan_status::phase("reading_post").await;
    let started = timeline.start(run_steps::EXTRACT);
    let (job, calls) = transcript::recording(match_service::extract_job(context, job_text)).await;
    let read_as = job
        .as_ref()
        .map(extract_text)
        .map_err(|e| format!("Reading the post failed: {}", e.message));
    let said = read_as.clone().unwrap_or_else(|why| why);
    timeline.keep(started, &said, read_as.is_err(), &calls).await;
    job
}

fn closed_or_missing_notice(
    title: &str,
    text: &str,
    missing: &'static str,
    closed: &'static str,
) -> Option<&'static str> {
    if still_open::missing_job_notice(title) || still_open::missing_job_notice(text) {
        Some(missing)
    } else if still_open::says_closed(title) || still_open::says_closed(text) {
        Some(closed)
    } else {
        None
    }
}

/// Whether an extracted job has no actual job post details to match against: no requirements and
/// no responsibilities (for example a JS loading shell, error page or archive notice). Scoring a
/// title alone can turn an empty page into a 100% match.
fn has_no_job_post(job: &crate::matches::Job) -> bool {
    job.requirements.is_empty() && job.responsibilities.is_empty()
}

/// "Read https://… from Jobnet's API." (or as a page, or in the browser), or why it couldn't be.
fn read_text(url: &str, read: &Result<page_reader::Page, String>) -> String {
    match read {
        Ok(page) => {
            let how = match page.read_with {
                ReadWith::Page => "as a web page",
                ReadWith::SiteApi => "from the site's own API",
                ReadWith::Browser => "in the browser, after its JavaScript ran",
                ReadWith::SignedIn => "in JobFinder's signed-in browser",
                ReadWith::Sent => "as your browser showed it (sent from the extension)",
            };
            format!("Read {url} {how}: {} characters.", page.text.chars().count())
        }
        Err(why) => format!("Couldn't read {url}: {why}"),
    }
}

/// "Read the post: PHP-udvikler at Acme A/S, 9 requirements."
fn extract_text(job: &crate::matches::Job) -> String {
    let title = if job.job_title.trim().is_empty() {
        "no job title"
    } else {
        job.job_title.trim()
    };
    let at = if job.company.trim().is_empty() {
        String::new()
    } else {
        format!(" at {}", job.company.trim())
    };
    format!("Read the post: {title}{at}, {} requirements.", job.requirements.len())
}

/// "Matched with your profile: 72 of 100, Good match."
fn match_text(scored: &crate::matches::ai_match::AiMatch) -> String {
    format!(
        "Matched with your profile: {} of 100, {}.",
        crate::matches::match_score::percent(scored.result.index),
        crate::matches::match_score::tag_name(&scored.result.tag)
    )
}

/// The post's text as the match reads it: its title, then its text.
fn page_text(page: &page_reader::Page) -> String {
    if page.title.is_empty() {
        page.text.trim().to_string()
    } else {
        format!("{}\n\n{}", page.title, page.text).trim().to_string()
    }
}

/// Whether a match's 0..1 score reaches the search's tailor_from_score (a percent).
fn tailors(score: f64, tailor_from_score: i64) -> bool {
    crate::matches::match_score::percent(score) >= tailor_from_score
}

enum WriteOutcome {
    Written,
    Skipped,
    Failed(String),
}

/// Writes kind (RESUME or APPLICATION) of a saved match, unless it is written already or no key
/// is picked for it (it can be written from the match then).
async fn write_document(
    context: &Arc<Context>,
    saved: &match_model::SavedMatch,
    kind: &'static str,
    timeline: Timeline<'_>,
) -> WriteOutcome {
    let written = if kind == RESUME {
        saved.resume_written_at
    } else {
        saved.application_written_at
    };
    if written.is_some() {
        return WriteOutcome::Skipped;
    }
    match llm_key::llm_settings(context, kind).await {
        Ok(Some(_)) => {}
        Ok(None) => return WriteOutcome::Skipped,
        Err(e) => return WriteOutcome::Failed(e.message),
    }
    let started = timeline.start(run_steps::WRITE);
    let (written, calls) = transcript::recording(match_service::write(
        Arc::clone(context),
        saved.id,
        "",
        kind,
        None,
        match_service::WhenAbandoned::StopWriting,
    ))
    .await;
    let what = if kind == RESUME {
        "The tailored résumé"
    } else {
        "The application"
    };
    let said = match &written {
        Ok(_) => format!("{what} is written."),
        Err(e) => format!("{what} failed: {}", e.message),
    };
    timeline.keep(started, &said, written.is_err(), &calls).await;
    match written {
        Ok(_) => WriteOutcome::Written,
        Err(e) => WriteOutcome::Failed(if kind == RESUME {
            format!("The tailored résumé failed: {} Tailor it from the match.", e.message)
        } else {
            format!("The application failed: {} Write it from the match.", e.message)
        }),
    }
}

/// Starts a scan in the background (scan()), for Scan now; Ok is what to say. A scan that can't
/// run (no model picked, no profile) or one running already is said now rather than later.
pub async fn scan_now(context: Arc<Context>) -> Result<&'static str, ServiceError> {
    if let Some(problem) = scan_problem(&context).await? {
        return Err(ServiceError::need_key(problem));
    }
    if let Some(running) = running_scan(&context).await? {
        return Err(ServiceError::new(ErrorKind::TooMany, running_text(Some(&running))));
    }
    context.running.clone().spawn(async move {
        match scan(context, Started::ByHand).await {
            Ok(report) => crate::say!("job_scan: {}", report.summary()),
            Err(e) => crate::log_line!("job_scan: the scan failed: {}", e.message),
        }
    });
    Ok("The scan has started. It takes a few minutes; reload to see what it finds.")
}

/// Adds a job post to a search by its link, and matches it in the background like a post the
/// scan found. Ok is what to say.
pub async fn add_post(context: Arc<Context>, search_id: i64, url: &str) -> Result<&'static str, ServiceError> {
    let url = url.trim();
    if !job_search_rules::is_http_link(url) {
        return Err(ServiceError::new(
            ErrorKind::Invalid,
            "Paste the link of a job post, starting with https://.",
        ));
    }
    let db = context.db();
    if model::find(db, search_id).await?.is_none() {
        return Err(ServiceError::new(ErrorKind::NotFound, "That job search was not found."));
    }
    let url = crate::job_sites::post_link(url);
    let now = chrono::Utc::now().timestamp();
    let post = NewPost {
        url: &url,
        ..NewPost::default()
    };
    let Some(post_id) = model::add_post(db, search_id, None, &post, now).await? else {
        return Err(ServiceError::new(
            ErrorKind::Invalid,
            "This search has that post already.",
        ));
    };
    match_in_background(context, post_id);
    Ok("The post is added. It is matched in a minute; reload to see it.")
}

/// Most bytes of a page's HTML the extension may send (LinkedIn's pages run to a few MB).
pub const MAX_SENT_HTML: usize = 20_000_000;

/// Adds the job post the user's browser shows (url, and its HTML as shown, sent by the
/// extension) to a search, and matches it in the background like a post the scan found, from
/// the HTML sent rather than fetched again. search_id is the search to add it to; None is the
/// first active one. Ok is what to say.
pub async fn add_page(
    context: Arc<Context>,
    search_id: Option<i64>,
    url: &str,
    html: &str,
) -> Result<&'static str, ServiceError> {
    let url = url.trim();
    if !job_search_rules::is_http_link(url) || url.chars().count() > job_search_rules::MAX_URL {
        return Err(ServiceError::new(
            ErrorKind::Invalid,
            "Only a web page (https://…) can be sent to JobFinder.",
        ));
    }
    if html.len() > MAX_SENT_HTML {
        return Err(ServiceError::new(ErrorKind::TooLarge, "The page is too large to read."));
    }
    let db = context.db();
    let search_id = match search_id {
        Some(id) => model::find(db, id).await?.map(|search| search.id),
        None => search_service::first_active(&context).await?,
    }
    .ok_or_else(|| {
        ServiceError::new(
            ErrorKind::NotFound,
            "JobFinder has no job search to add the post to. Make one in JobFinder first (Settings, Job searches).",
        )
    })?;
    // Jobindex's /vis-job/ page is only a teaser: fetch the full /jobannonce/ post instead of
    // keeping the teaser HTML the browser showed.
    let is_teaser = crate::job_sites::jobindex::is_teaser(url);
    let url = crate::job_sites::post_link(url);
    let (title, sent) = if is_teaser {
        (String::new(), None)
    } else {
        let page = crate::job_sites::sent_page(&url, html).map_err(|why| ServiceError::new(ErrorKind::Invalid, why))?;
        (page.title.clone(), Some(page))
    };
    let now = chrono::Utc::now().timestamp();
    let post = NewPost {
        url: &url,
        title: &title,
        ..NewPost::default()
    };
    let Some(post_id) = model::add_post(db, search_id, None, &post, now).await? else {
        return Ok("JobFinder has this post already: it's on the search's page.");
    };
    context.running.clone().spawn(async move {
        let matched = match profile_cv(&context).await {
            Ok(cv) => match_post_with(&context, post_id, &cv, sent, WriteMode::Immediate).await,
            Err(e) => Err(e),
        };
        if let Err(e) = matched {
            crate::log_line!("job_scan: matching the sent post {post_id} failed: {}", e.message);
        }
    });
    Ok("Sent. JobFinder matches it in a minute or two; it shows on the search's page.")
}

/// Matches a post that failed (or wasn't a job post) again, in the background. Ok is the post's
/// search, and what to say.
pub async fn retry(context: Arc<Context>, post_id: i64) -> Result<(i64, &'static str), ServiceError> {
    let Some((search_id, status)) = model::post_status(context.db(), post_id).await? else {
        return Err(ServiceError::new(ErrorKind::NotFound, "That post was not found."));
    };
    if status == MATCHING {
        let now = chrono::Utc::now().timestamp();
        let stale = model::unfinished_posts(context.db(), now - RUN_GIVE_UP_SECONDS).await?;
        if !stale.contains(&post_id) {
            return Ok((
                search_id,
                "That post is being matched now; reload in a minute to see it.",
            ));
        }
    } else if ![FAILED, NOT_A_JOB, model::NEW].contains(&status.as_str()) {
        return Ok((search_id, "That post is matched already."));
    }
    match_in_background(context, post_id);
    Ok((search_id, "The post is matched again in a minute; reload to see it."))
}

/// Matches a post as its own task, so it finishes when the page that asked is gone; how it went
/// is the post's status, and the log. Reading the profile's CV is in the task manager too.
fn match_in_background(context: Arc<Context>, post_id: i64) {
    context.running.clone().spawn(async move {
        if let Err(e) = match_post(context, post_id).await {
            crate::log_line!("job_scan: matching post {post_id} failed: {}", e.message);
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn a_temporary_read_failure_is_retried_but_not_forever() {
        let mut attempts = 0;
        let page = retry_read(
            || {
                attempts += 1;
                std::future::ready(if attempts == 2 {
                    Ok("post")
                } else {
                    Err("timeout".to_string())
                })
            },
            Duration::ZERO,
        )
        .await;
        assert_eq!(page, Ok("post"));
        assert_eq!(attempts, 2);
        attempts = 0;
        let failed = retry_read(
            || {
                attempts += 1;
                std::future::ready(Err::<(), _>("offline".to_string()))
            },
            Duration::ZERO,
        )
        .await;
        assert_eq!(failed, Err("offline".to_string()));
        assert_eq!(attempts, READ_ATTEMPTS);
        attempts = 0;
        let stopped = retry_read(
            || {
                attempts += 1;
                std::future::ready(Err::<(), _>(Stopped::SAID.to_string()))
            },
            Duration::ZERO,
        )
        .await;
        assert!(stopped.is_err());
        assert_eq!(attempts, 1);
    }

    fn search() -> model::JobSearch {
        model::JobSearch {
            id: 1,
            name: "Backend".to_string(),
            keywords: "PHP udvikler".to_string(),
            location: "Odense".to_string(),
            remote_ok: true,
            tailor_from_score: 60,
            active: true,
            skipped_sites: vec!["jobindex.dk".to_string()],
            ..model::JobSearch::default()
        }
    }

    #[test]
    fn the_prompt_says_what_where_and_what_to_skip() {
        let recent = [RecentPost {
            url: "https://jobnet.dk/1".to_string(),
            title: "PHP developer".to_string(),
            company: "Acme".to_string(),
        }];
        let (system, user) = scan_prompt(&search(), &["example.dk".to_string()], &recent);
        assert!(system.contains("At most 15 posts"), "{system}");
        assert_eq!(
            user,
            "Looking for: PHP udvikler\nWhere: Odense\nRemote positions (from Denmark) fit too.\nSearch only these sites: example.dk.\n\nFound already:\n- PHP developer Acme (https://jobnet.dk/1)"
        );
        let anywhere = model::JobSearch {
            location: String::new(),
            remote_ok: false,
            skipped_sites: Vec::new(),
            ..search()
        };
        let (_, user) = scan_prompt(&anywhere, &[], &[]);
        assert_eq!(
            user,
            "Looking for: PHP udvikler\nWhere: anywhere in Denmark\nSkip jobnet.dk, jobindex.dk, linkedin.com, dk.indeed.com: they are searched separately.\n\nFound already:\n- (none yet)"
        );
    }

    #[test]
    fn every_site_is_read_but_the_skipped_ones() {
        let all = model::JobSearch {
            skipped_sites: Vec::new(),
            ..search()
        };
        assert_eq!(
            sources(&all, false),
            Sources {
                read: vec![JobSite::Jobnet, JobSite::Jobindex, JobSite::Linkedin, JobSite::Indeed],
                web: false,
            }
        );
        assert!(sources(&all, true).web);
        let skipping = model::JobSearch {
            skipped_sites: vec!["indeed.com".to_string(), "jobindex.dk".to_string()],
            ..search()
        };
        assert_eq!(sources(&skipping, false).read, vec![JobSite::Jobnet, JobSite::Linkedin]);
    }

    #[test]
    fn posts_on_skipped_sites_are_left_out() {
        let skipped = ["stepstone.dk".to_string()];
        assert!(on_skipped_site("https://www.stepstone.dk/job/1", &skipped));
        assert!(on_skipped_site("https://jobs.stepstone.dk/job/1", &skipped));
        assert!(!on_skipped_site("https://notstepstone.dk/job/1", &skipped));
        assert!(!on_skipped_site("https://www.jobnet.dk/job/1", &skipped));
    }

    #[test]
    fn the_sites_lists_take_turns() {
        let post = |url: &str| ListedPost {
            url: url.to_string(),
            ..ListedPost::default()
        };
        let urls: Vec<String> = taking_turns(vec![vec![post("a1"), post("a2"), post("a3")], vec![], vec![post("b1")]])
            .into_iter()
            .map(|post| post.url)
            .collect();
        assert_eq!(urls, vec!["a1", "b1", "a2", "a3"]);
    }

    #[test]
    fn the_status_says_a_site_failed_in_short() {
        assert_eq!(
            site_problem("dk.indeed.com", None),
            "dk.indeed.com couldn't be read (the scan's timeline says why)."
        );
        let folder = std::env::temp_dir().join(format!("jobfinder-site-problem-{}", std::process::id()));
        let browser = SignedInBrowser::new(folder.clone());
        assert_eq!(paused_site(JobSite::Indeed, Some(&browser)), None);
        let said = browser.pause("dk.indeed.com", "dk.indeed.com blocks JobFinder's browser");
        assert_eq!(paused_site(JobSite::Indeed, Some(&browser)), Some(said));
        assert_eq!(paused_site(JobSite::Jobnet, Some(&browser)), None);
        assert_eq!(
            site_problem("dk.indeed.com", Some(&browser)),
            "dk.indeed.com is skipped from now on (Job searches says why)."
        );
        let _ = std::fs::remove_dir_all(&folder);
    }

    #[test]
    fn a_run_says_what_went_wrong_after_what_it_found() {
        assert_eq!(run_error(&[], 3, 1), "");
        let problems = ["Reading jobindex.dk failed: no.".to_string()];
        assert_eq!(
            run_error(&problems, 0, 0),
            "The scan failed: Reading jobindex.dk failed: no."
        );
        assert_eq!(
            run_error(&problems, 12, 3),
            "Found 12, 3 new, but: Reading jobindex.dk failed: no."
        );
    }

    #[test]
    fn a_remote_only_search_reads_the_sites_anywhere() {
        let remote = model::JobSearch {
            location: " Remote ".to_string(),
            ..search()
        };
        assert_eq!(search_place(&remote), "");
        assert_eq!(search_place(&search()), "Odense");
    }

    #[test]
    fn only_linked_posts_are_kept_and_at_most_a_scans_worth() {
        let mut posts: Vec<Value> = (0..20)
            .map(|n| json!({ "url": format!("https://jobnet.dk/{n}"), "title": "T", "company": "C", "location": "L" }))
            .collect();
        posts.insert(
            0,
            json!({ "url": "not a link", "title": "T", "company": "C", "location": "L" }),
        );
        let answer = json!({ "posts": posts });
        let found = found_posts(&answer);
        assert_eq!(found.len(), POSTS_PER_SCAN - 1);
        assert_eq!(found[0].url, "https://jobnet.dk/0");
        assert!(found_posts(&json!({})).is_empty());
    }

    #[test]
    fn a_match_tailors_from_the_searchs_score() {
        assert!(tailors(0.6, 60));
        assert!(tailors(0.596, 60));
        assert!(!tailors(0.59, 60));
        assert!(tailors(0.0, 0));
    }

    #[test]
    fn the_report_says_what_the_scan_did() {
        let report = ScanReport {
            scanned: 2,
            posts_found: 14,
            posts_new: 5,
            matched: 4,
            problems: vec!["Backend: The scan failed: no.".to_string()],
            ..ScanReport::default()
        };
        assert_eq!(
            report.summary(),
            "Scanned 2 searches: 14 posts found, 5 new, 4 matched. Backend: The scan failed: no."
        );
        let skipped = ScanReport {
            skipped: 1,
            ..ScanReport::default()
        };
        assert!(
            skipped
                .summary()
                .starts_with("Every search was scanned a short while ago")
        );
        assert_eq!(
            ScanReport::default().summary(),
            "There is no active job search to scan."
        );
    }

    #[test]
    fn the_schedule_skips_a_search_scanned_since_its_last_scan() {
        assert_eq!(Started::ByHand.min_seconds_between_scans(), MIN_SECONDS_BETWEEN_SCANS);
        // Every 2 hours: a search scanned 1 h 51 min ago (by hand) waits for the next one.
        assert_eq!(
            Started::BySchedule { every_hours: 2 }.min_seconds_between_scans(),
            2 * 3600 - 600
        );
        assert_eq!(
            Started::BySchedule { every_hours: 2 }.time_limit(),
            Duration::from_secs(2 * 3600 - 600)
        );
        assert_eq!(Started::ByHand.time_limit(), BY_HAND_TIME_LIMIT);
        // Every hour: never less than the hour anyone waits.
        assert_eq!(
            Started::BySchedule { every_hours: 1 }.min_seconds_between_scans(),
            MIN_SECONDS_BETWEEN_SCANS
        );
    }

    #[tokio::test]
    async fn no_post_is_taken_up_past_the_scan_time_limit() {
        let mut out_of_time = Matching {
            time_limit: Duration::ZERO,
            ..Matching::new(Started::ByHand)
        };
        let db = crate::db::open_in_memory().await.unwrap();
        let taxonomy = Arc::new(crate::taxonomy::Taxonomy::load());
        let context = Context::new(db, taxonomy, crate::account::key_vault::KeyVault::with_key_in_memory());
        let why = out_of_time.make_way(&context).await.unwrap_err();
        assert!(why.starts_with("The scan ran for 0 minutes, its limit"), "{why}");
        let mut in_time = Matching::new(Started::ByHand);
        context.game_mode.cache_detection_for_test(None);
        assert_eq!(in_time.make_way(&context).await, Ok(()));
    }

    #[test]
    fn a_scan_stopped_for_a_game_says_so_whenever_it_stopped() {
        let busy = "A game or full-screen app ran for 60 minutes, so the scan stopped.".to_string();
        let before_searches = ScanReport {
            matched: 2,
            stopped: Some(busy.clone()),
            ..ScanReport::default()
        };
        assert_eq!(
            before_searches.summary(),
            format!("{busy} 2 post(s) an earlier scan left were matched.")
        );
        let during_a_search = ScanReport {
            scanned: 1,
            posts_found: 3,
            posts_new: 3,
            matched: 1,
            stopped: Some(busy.clone()),
            ..ScanReport::default()
        };
        assert_eq!(
            during_a_search.summary(),
            format!("Scanned 1 search: 3 posts found, 3 new, 1 matched. {busy}")
        );
    }

    #[test]
    fn a_post_with_no_requirements_or_responsibilities_is_not_a_job_post() {
        let title_only = crate::matches::Job {
            job_title: "None".into(),
            company: "KARSBERG".into(),
            ..Default::default()
        };
        assert!(has_no_job_post(&title_only));

        let with_responsibility = crate::matches::Job {
            responsibilities: vec!["Build backend services".into()],
            ..title_only.clone()
        };
        assert!(!has_no_job_post(&with_responsibility));

        let with_requirement = crate::matches::Job {
            requirements: vec![crate::matches::Requirement {
                value: "Rust".into(),
                ..Default::default()
            }],
            ..title_only
        };
        assert!(!has_no_job_post(&with_requirement));

        assert_eq!(
            closed_or_missing_notice(
                "Jobannoncearkiv | Jobindex",
                "Bemærk, at jobannoncen ikke længere er aktuel.",
                "missing",
                "closed",
            ),
            Some("closed")
        );
        assert_eq!(
            closed_or_missing_notice("Kunne ikke finde det pågældende job", "", "missing", "closed"),
            Some("missing")
        );
    }

    #[test]
    fn auto_write_top_parsing_checks_range() {
        assert_eq!(parse_auto_write_top("0"), Ok(0));
        assert_eq!(parse_auto_write_top(" 3 "), Ok(3));
        assert_eq!(parse_auto_write_top("100"), Ok(100));
        assert!(parse_auto_write_top("-1").is_err());
        assert!(parse_auto_write_top("101").is_err());
        assert!(parse_auto_write_top("").is_err());
        assert!(parse_auto_write_top("three").is_err());
    }

    #[test]
    fn select_top_candidates_picks_best_n_deduplicates_and_respects_ranking_and_overrides() {
        let candidate = |match_id: i64, score: f64, ranking_score: f64, override_floor: f64, needs_writing: bool| {
            WriteCandidate {
                post_id: match_id * 10,
                run_id: Some(1),
                match_id,
                score,
                ranking_score,
                company_auto: override_floor > 0.0,
                override_floor,
                from_scan_run: true,
                needs_writing,
            }
        };
        let candidates = vec![
            candidate(1, 0.65, 0.65, 0.0, true),
            candidate(2, 0.82, 0.82, 0.0, true),
            // Duplicate match_id from another search should not consume two slots.
            candidate(2, 0.82, 0.82, 0.0, true),
            // Boosted by ranking priority above 0.82.
            candidate(3, 0.79, 0.84, 0.0, true),
            // Followed company with "top" override floor (0.85) beats 0.84.
            candidate(4, 0.61, 0.61, 0.85, true),
            // Highest raw score, but already written: must not consume a top-3 slot.
            candidate(5, 0.95, 0.95, 0.0, false),
            candidate(6, 0.75, 0.75, 0.0, true),
        ];

        let (top, rest) = select_top_candidates(candidates.clone(), 3);
        let top_ids: Vec<i64> = top.iter().map(|c| c.match_id).collect();
        assert_eq!(top_ids, vec![4, 3, 2]);
        let mut rest_ids: Vec<i64> = rest.iter().map(|c| c.match_id).collect();
        rest_ids.sort_unstable();
        assert_eq!(rest_ids, vec![1, 5, 6]);

        let (none, all) = select_top_candidates(candidates, 0);
        assert!(none.is_empty());
        assert_eq!(all.len(), 6);
    }

    #[test]
    fn the_report_mentions_tailored_count_when_nonzero() {
        let report = ScanReport {
            scanned: 1,
            posts_found: 10,
            posts_new: 6,
            matched: 5,
            tailored: 3,
            ..ScanReport::default()
        };
        assert_eq!(
            report.summary(),
            "Scanned 1 search: 10 posts found, 6 new, 5 matched, 3 tailored."
        );
    }

    #[tokio::test]
    async fn postponed_writing_only_writes_top_n_matches_and_notifies_all_good_matches() {
        use axum::{Json, Router, routing::post};
        use sqlx::Executor;

        let db = crate::db::open_in_memory().await.unwrap();
        assert_eq!(auto_write_top(&db).await.unwrap(), DEFAULT_AUTO_WRITE_TOP);

        // Mock OpenAI-compatible local server returning valid structured résumé & application JSON.
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base_url = format!("http://{}/v1", listener.local_addr().unwrap());
        let mock = Router::new().route(
            "/v1/chat/completions",
            post(|Json(body): Json<Value>| async move {
                let prompt = body.to_string();
                let content = if prompt.contains("\"resume\"") {
                    json!({
                        "post_language": "English",
                        "written_language": "English",
                        "employer_needs": "Backend Rust engineering",
                        "standout": ["9 years Rust"],
                        "keywords": [],
                        "left_out": [],
                        "resume": {
                            "name": "Ada Lovelace",
                            "title": "Backend Engineer",
                            "location": "Aarhus",
                            "phone": "",
                            "email": "ada@example.com",
                            "links": [],
                            "intro": ["Experienced backend engineer."],
                            "experience": [{
                                "title": "Engineer",
                                "organisation": "Acme",
                                "location": "Aarhus",
                                "starts": "2020",
                                "ends": "Present",
                                "summary": "Built services.",
                                "bullets": ["Designed APIs"],
                                "note": ""
                            }],
                            "projects": [],
                            "skills": ["Rust"],
                            "languages": ["English"],
                            "education_note": "",
                            "education": [],
                            "experience_heading": "Experience",
                            "skills_heading": "Skills",
                            "education_heading": "Education",
                            "languages_heading": "Languages",
                            "projects_heading": "Projects"
                        }
                    })
                    .to_string()
                } else {
                    json!({
                        "post_language": "English",
                        "written_language": "English",
                        "employer_needs": "Reliable Rust services",
                        "standout": ["9 years Rust"],
                        "opening": "Building reliable distributed Rust services at scale is the exact challenge I enjoy.",
                        "application": "Hello team,\n\nBuilding reliable distributed Rust services at scale is the exact challenge I enjoy."
                    })
                    .to_string()
                };
                Json(json!({
                    "choices": [{ "message": { "content": content } }],
                    "usage": { "prompt_tokens": 10, "completion_tokens": 10 }
                }))
            }),
        );
        let server = tokio::spawn(async move { axum::serve(listener, mock).await.unwrap() });

        let taxonomy = Arc::new(crate::taxonomy::Taxonomy::load());
        let context = Arc::new(Context::new(
            db.clone(),
            taxonomy,
            crate::account::key_vault::KeyVault::with_key_in_memory(),
        ));
        context.game_mode.cache_detection_for_test(None);

        crate::account::account_model::save(&db, &context.key_vault, "local", "mock-model", &base_url, "")
            .await
            .unwrap();
        crate::account::account_model::save_uses(
            &db,
            &crate::account::account_model::UseChoices {
                job_evaluation: Some("local".into()),
                resume: Some("local".into()),
                application: Some("local".into()),
                ..Default::default()
            },
        )
        .await
        .unwrap();

        db.execute(sqlx::raw_sql(
            r#"
            INSERT INTO profile (id, name, email, phone, title, location, about, years_of_work, created_at, updated_at)
            VALUES (1, 'Ada Lovelace', 'ada@example.com', '', 'Backend Engineer', 'Aarhus', 'Rust developer', 9, 0, 0);
            INSERT INTO job_searches (id, name, keywords, location, remote_ok, tailor_from_score, active, created_at, updated_at)
            VALUES (1, 'Rust', 'Rust', 'Aarhus', 1, 60, 1, 0, 0);
            INSERT INTO job_search_runs (id, job_search_id, started_at) VALUES (1, 1, 100);
            INSERT INTO documents (id, kind, name, text, written_at) VALUES (1, 'cv', 'Your profile', 'Ada Lovelace Rust', 100);
            INSERT INTO matches (id, job_title, company, job_text, score, points, max_points, tag, created_at) VALUES
              (1, 'Role 65', 'Co1', 'Rust role 1', 0.65, 65, 100, 'medium', 100),
              (2, 'Role 92', 'Co2', 'Rust role 2', 0.92, 92, 100, 'top', 101),
              (3, 'Role 78', 'Co3', 'Rust role 3', 0.78, 78, 100, 'medium', 102),
              (4, 'Role 85', 'Co4', 'Rust role 4', 0.85, 85, 100, 'top', 103);
            INSERT INTO match_documents (match_id, document_id) VALUES (1, 1), (2, 1), (3, 1), (4, 1);
            INSERT INTO scanned_job_posts (id, job_search_id, job_search_run_id, url, url_hash, title, status, match_id, found_at, matched_at) VALUES
              (1, 1, 1, 'https://example.com/1', 'h1', 'Role 65', 'matched', 1, 100, 100),
              (2, 1, 1, 'https://example.com/2', 'h2', 'Role 92', 'matched', 2, 100, 101),
              (3, 1, 1, 'https://example.com/3', 'h3', 'Role 78', 'matched', 3, 100, 102),
              (4, 1, 1, 'https://example.com/4', 'h4', 'Role 85', 'matched', 4, 100, 103);
            "#,
        ))
        .await
        .unwrap();

        let mut matching = Matching {
            pause_between: Duration::ZERO,
            candidates: vec![
                WriteCandidate {
                    post_id: 1,
                    run_id: Some(1),
                    match_id: 1,
                    score: 0.65,
                    ranking_score: 0.65,
                    company_auto: false,
                    override_floor: 0.0,
                    from_scan_run: true,
                    needs_writing: true,
                },
                WriteCandidate {
                    post_id: 2,
                    run_id: Some(1),
                    match_id: 2,
                    score: 0.92,
                    ranking_score: 0.92,
                    company_auto: false,
                    override_floor: 0.0,
                    from_scan_run: true,
                    needs_writing: true,
                },
                WriteCandidate {
                    post_id: 3,
                    run_id: Some(1),
                    match_id: 3,
                    score: 0.78,
                    ranking_score: 0.78,
                    company_auto: false,
                    override_floor: 0.0,
                    from_scan_run: true,
                    needs_writing: true,
                },
                WriteCandidate {
                    post_id: 4,
                    run_id: Some(1),
                    match_id: 4,
                    score: 0.85,
                    ranking_score: 0.85,
                    company_auto: false,
                    override_floor: 0.0,
                    from_scan_run: true,
                    needs_writing: true,
                },
            ],
            ..Matching::new(Started::ByHand)
        };
        let mut report = ScanReport::default();
        matching.write_top_matches(&context, &mut report).await;
        server.abort();

        assert_eq!(report.tailored, 3, "default top 3 matches are tailored");
        for id in [2, 3, 4] {
            let saved = match_model::find(&db, id).await.unwrap().unwrap();
            assert!(saved.resume_text.is_some(), "top match {id} got a tailored résumé");
            assert!(saved.application_text.is_some(), "top match {id} got an application");
        }
        let fourth = match_model::find(&db, 1).await.unwrap().unwrap();
        assert!(fourth.resume_text.is_none(), "4th match (65%) was not auto-written");
        assert!(fourth.application_text.is_none(), "4th match (65%) was not auto-written");

        let notices: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM notifications WHERE kind = 'good_match'")
            .fetch_one(&db)
            .await
            .unwrap();
        assert_eq!(notices, 4, "all 4 qualifying matches still produce good_match notifications");
    }
}
