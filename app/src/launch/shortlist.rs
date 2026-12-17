//! Shortlist, match lists, match detail, documents (with revision feedback & diffs),
//! Apply delivery, Jobnet joblog, Calls & notes recordings, and manual single/batch matching.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use jobfinder::context::Context;
use jobfinder::llm_jobs::{self, FinishedJob, JobKey, JobOutcome, JobPayload, StartOutcome};
use jobfinder::mail::service::{self as mail_service, ApplicationDraftRequest};
use jobfinder::matches::application_delivery::{self, EMAIL};
use jobfinder::matches::cvr::{self, CvrAddress};
use jobfinder::matches::document_box::{APPLICATION, DocumentBox, RESUME};
use jobfinder::matches::document_check::{self, ReviewReport, Severity};
use jobfinder::matches::document_writer::{Comment, Revision};
use jobfinder::matches::joblog;
use jobfinder::matches::joblog_panel::{self, JoblogPanel};
use jobfinder::matches::match_model::{LISTS, SHORTLIST, SortOrder};
use jobfinder::matches::match_result::{MatchResult, Section};
use jobfinder::matches::match_service::{
    self, JobAsk, MAX_JOBS, MatchAsk, ReadCv, RejectOutcome,
};
use jobfinder::matches::reject_reason;
use jobfinder::matches::resume_comparison::ResumeComparison;
use jobfinder::matches::still_open;
use jobfinder::matches::text_changes::{self, Change};
use jobfinder::matches::verdict_row::VerdictRow;
use jobfinder::preferences;
use jobfinder::profile::{self, Contact, profile_model};
use jobfinder::recordings::recording_service;
use jobfinder::task_manager::running_work::{Stopped, WorkKind};

use super::modal;
use super::ui::{self, Abort, Cell, Choice, Tone};

const SORT_ORDERS: [SortOrder; 3] = [SortOrder::Best, SortOrder::Newest, SortOrder::Oldest];

const CVR_COMPANY: &str = "name";
const CVR_ADDRESS: &str = "companyAddress";
const CVR_POSTCODE: &str = "postalCodeAndCity";
const CVR_COUNTRY: &str = "companyCountry";
const CVR_UNKNOWN_POSTCODE: &str = "unknownPostalOrCity";

fn doc_label(kind: &str) -> &'static str {
    if kind == RESUME {
        "Tailored résumé"
    } else {
        "Job application"
    }
}

fn match_tag_for_jobs(jobs: &[llm_jobs::ActiveJob], match_id: i64) -> Vec<String> {
    let mut tags = Vec::new();
    for job in jobs {
        match job.key {
            JobKey::ReevaluateMatch { match_id: id } if id == match_id => tags.push("re-evaluating…".into()),
            JobKey::DocumentWrite { match_id: id, kind } if id == match_id => {
                tags.push(if kind == RESUME {
                    "writing résumé…".into()
                } else {
                    "writing app…".into()
                });
            }
            _ => {}
        }
    }
    tags
}

fn start_background_reevaluate(context: &Arc<Context>, id: i64, heading: &str) -> (Tone, String) {
    let heading_owned = heading.to_string();
    let label = format!("Re-evaluating #{id}");
    let link = format!("match/{id}");
    match llm_jobs::spawn(
        context,
        JobKey::ReevaluateMatch { match_id: id },
        label,
        "Starting…",
        link,
        format!("Re-evaluation failed (#{id})"),
        move |ctx, say| async move {
            let answer = match_service::reevaluate(&ctx, id, &*say)
                .await
                .map_err(|err| err.message)?;
            let summary = answer.summary();
            let detail = if heading_owned.is_empty() {
                format!("Match #{id}: {summary}")
            } else {
                format!("{heading_owned} — {summary}")
            };
            Ok(JobOutcome::simple("Match re-evaluated", detail)
                .with_payload(JobPayload::MatchReevaluated { match_id: id }))
        },
    ) {
        StartOutcome::Started => (
            Tone::Accent,
            format!("⟳ Re-evaluating match #{id} in background. You'll be notified when done."),
        ),
        StartOutcome::AlreadyRunning(step) => (
            Tone::Accent,
            format!("Match #{id} is already being re-evaluated in background ({step})."),
        ),
    }
}

pub(super) fn parse_match_ids(raw: &str) -> Result<Vec<i64>, String> {
    let mut ids = Vec::new();
    let mut seen = std::collections::HashSet::new();
    for token in raw.split(|c: char| c.is_whitespace() || matches!(c, ',' | ';')) {
        let trimmed = token.trim().trim_start_matches('#');
        if trimmed.is_empty() {
            continue;
        }
        let id = trimmed
            .parse::<i64>()
            .ok()
            .filter(|&n| n > 0)
            .ok_or_else(|| format!("Invalid match ID: {token}"))?;
        if seen.insert(id) {
            ids.push(id);
        }
    }
    if ids.is_empty() {
        return Err("Enter one or more match IDs (e.g. 1743, 1744).".into());
    }
    Ok(ids)
}

pub(super) fn start_background_reevaluate_many(context: &Arc<Context>, ids: Vec<i64>) -> (Tone, String) {
    let mut seen = std::collections::HashSet::new();
    let ids: Vec<i64> = ids.into_iter().filter(|id| *id > 0 && seen.insert(*id)).collect();
    if ids.is_empty() {
        return (Tone::Muted, "No matches selected for re-evaluation.".into());
    }
    if ids.len() == 1 {
        return start_background_reevaluate(context, ids[0], "");
    }
    let count = ids.len();
    let job_id = context.llm_jobs.next_job_id();
    let label = format!("Re-evaluating {count} matches");
    let work_label = label.clone();
    let _ = llm_jobs::spawn(
        context,
        JobKey::ReevaluateBatch { id: job_id },
        label,
        "Starting…",
        "match/shortlist",
        "Batch re-evaluation failed",
        move |ctx, say| async move {
            let results = Arc::clone(&ctx.running)
                .run(WorkKind::Matching, work_label, async {
                    match_service::reevaluate_many(&ctx, &ids, &*say).await
                })
                .await
                .map_err(|Stopped| Stopped::SAID.to_string())?;
            let mut succeeded = 0usize;
            let mut failed = 0usize;
            let mut changes = Vec::new();
            let mut first_err: Option<String> = None;
            for (id, res) in results {
                match res {
                    Ok(ans) => {
                        succeeded += 1;
                        let now = ans.result.score.percent;
                        if changes.len() < 4 {
                            changes.push(format!("#{id}: {}%→{now}%", ans.previous_percent));
                        }
                    }
                    Err(err) => {
                        failed += 1;
                        if first_err.is_none() {
                            first_err = Some(format!("#{id}: {}", err.message));
                        }
                    }
                }
            }
            if succeeded == 0 {
                return Err(first_err.unwrap_or_else(|| "No matches could be re-evaluated.".into()));
            }
            let mut msg = format!("Re-evaluated {succeeded} of {count} matches.");
            if !changes.is_empty() {
                msg.push_str(&format!(" {}", changes.join(", ")));
                if succeeded > changes.len() {
                    msg.push('…');
                }
            }
            if failed > 0 {
                msg.push_str(&format!(" ({failed} failed)"));
            }
            Ok(JobOutcome::simple("Batch re-evaluation finished", msg).with_link("match/shortlist"))
        },
    );
    (
        Tone::Accent,
        format!("⟳ Re-evaluating {count} matches in background. You'll be notified when done."),
    )
}

#[allow(clippy::too_many_arguments)]
fn start_background_write(
    context: &Arc<Context>,
    id: i64,
    heading: &str,
    notes: &str,
    kind: &'static str,
    revision: Option<Revision>,
    revised_before: Option<String>,
) -> (Tone, String) {
    let title = doc_label(kind);
    let is_revision = revision.is_some();
    let initial_step = match (kind == RESUME, is_revision) {
        (true, false) => "Tailoring the résumé…",
        (true, true) => "Revising the résumé…",
        (false, false) => "Writing the application…",
        (false, true) => "Revising the application…",
    };
    let label = if is_revision {
        format!("Revising {title} (#{id})")
    } else {
        format!("{title} (#{id})")
    };
    let notes_owned = notes.to_string();
    let heading_owned = heading.to_string();
    let link = format!("match/{id}");

    match llm_jobs::spawn(
        context,
        JobKey::DocumentWrite { match_id: id, kind },
        label,
        initial_step,
        link,
        format!("{title} failed"),
        move |ctx, say| async move {
            let answer = match_service::write_document(
                Arc::clone(&ctx),
                id,
                &notes_owned,
                kind,
                revision,
                &*say,
            )
            .await
            .map_err(|err| err.message)?;
            let status_text = match &answer.problem {
                Some(p) => format!("{}. {p}", answer.done),
                None => format!("{}.", answer.done),
            };
            let detail = if heading_owned.is_empty() {
                status_text
            } else {
                format!("{heading_owned} — {status_text}")
            };
            Ok(JobOutcome::simple(format!("{title} ready"), detail).with_payload(
                JobPayload::DocumentWritten {
                    match_id: id,
                    kind,
                    boxes: answer.boxes,
                    comparison: answer.comparison,
                    revised_before,
                },
            ))
        },
    ) {
        StartOutcome::Started => (
            Tone::Accent,
            format!("⟳ Started {title} in background. You can keep working and will be notified when done."),
        ),
        StartOutcome::AlreadyRunning(step) => (
            Tone::Accent,
            format!("{title} is already running in background ({step})."),
        ),
    }
}

fn start_background_match_single(
    context: &Arc<Context>,
    label: String,
    job_text: String,
    job_url: String,
    cv_text: String,
    read_cv: Option<ReadCv>,
) -> (Tone, String) {
    let job_id = context.llm_jobs.next_job_id();
    let work_label = format!("Matching {}", ui::fit_width(&label, 34));
    let _ = llm_jobs::spawn(
        context,
        JobKey::MatchJobs { id: job_id },
        work_label.clone(),
        "Starting…",
        "match/shortlist",
        "Job match failed",
        move |ctx, say| async move {
            let answer = Arc::clone(&ctx.running)
                .run(WorkKind::Matching, work_label, async {
                    let ask = MatchAsk {
                        job_text: &job_text,
                        job_url: &job_url,
                        cv_text: &cv_text,
                        read_cv: read_cv.as_ref(),
                    };
                    match_service::match_job(&ctx, ask, &*say).await
                })
                .await
                .map_err(|Stopped| Stopped::SAID.to_string())?
                .map_err(|err| err.message)?;

            let res = &answer.result;
            let mut summary = format!("{} — {}% ({})", res.heading, res.score.percent, res.score.tag_name);
            if let Some(err) = &answer.save_error {
                summary.push_str(&format!(" (save error: {err})"));
            }
            let mut outcome = JobOutcome::simple("Match ready", summary);
            if let Some(saved_id) = res.saved_id {
                outcome = outcome
                    .with_link(format!("match/{saved_id}"))
                    .with_payload(JobPayload::MatchCompleted {
                        saved_ids: vec![saved_id],
                    });
            }
            Ok(outcome)
        },
    );
    (
        Tone::Accent,
        "⟳ Matching job post in background. You'll be notified when it's ready.".into(),
    )
}

fn start_background_match_batch(
    context: &Arc<Context>,
    asks: Vec<JobAsk>,
    cv_text: String,
    read_cv: Option<ReadCv>,
) -> (Tone, String) {
    let count = asks.len();
    let job_id = context.llm_jobs.next_job_id();
    let work_label = format!("Matching {count} job posts");
    let _ = llm_jobs::spawn(
        context,
        JobKey::MatchJobs { id: job_id },
        work_label.clone(),
        "Starting…",
        "match/shortlist",
        "Batch match failed",
        move |ctx, say| async move {
            let answers = Arc::clone(&ctx.running)
                .run(WorkKind::Matching, work_label, async {
                    match_service::match_jobs(&ctx, &asks, &cv_text, read_cv, &*say).await
                })
                .await
                .map_err(|Stopped| Stopped::SAID.to_string())?
                .map_err(|err| err.message)?;

            let mut saved_ids = Vec::new();
            let mut best: Option<(i64, String, Option<i64>)> = None;
            let mut failed = 0usize;
            for ans in answers {
                match ans {
                    Ok(a) => {
                        if let Some(id) = a.result.saved_id {
                            saved_ids.push(id);
                        }
                        let pct = a.result.score.percent;
                        if best.as_ref().is_none_or(|(b, ..)| pct > *b) {
                            best = Some((pct, a.result.heading.clone(), a.result.saved_id));
                        }
                    }
                    Err(_) => failed += 1,
                }
            }
            let succeeded = count.saturating_sub(failed);
            let mut msg = format!("Matched {succeeded} of {count} job posts.");
            if let Some((pct, ref heading, _)) = best {
                msg.push_str(&format!(" Best: {pct}% — {heading}."));
            }
            if failed > 0 {
                msg.push_str(&format!(" {failed} failed."));
            }
            let link = if saved_ids.len() == 1 {
                format!("match/{}", saved_ids[0])
            } else {
                "match/shortlist".to_string()
            };
            Ok(JobOutcome::simple("Batch match finished", msg)
                .with_link(link)
                .with_payload(JobPayload::MatchCompleted { saved_ids }))
        },
    );
    (
        Tone::Accent,
        format!("⟳ Matching {count} job posts in background. You'll be notified when done."),
    )
}

fn finished_notice_tone(job: &FinishedJob) -> Tone {
    if job.ok { Tone::Ok } else { Tone::Err }
}

/// Navigation outcome from Shortlist screens when user clicks a cross-screen action.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum Outcome {
    Back(Option<String>),
    OpenLanguageModels,
}

fn list_meta(list: &str) -> (&'static str, &'static str, &'static str) {
    LISTS
        .iter()
        .copied()
        .find(|(name, ..)| *name == list)
        .unwrap_or(LISTS[0])
}

fn tag_tone(tag: &str, percent: i64) -> Tone {
    match tag {
        "top" => Tone::Ok,
        "good" => Tone::Accent,
        "poor" => Tone::Err,
        _ if percent >= 75 => Tone::Ok,
        _ if percent >= 55 => Tone::Accent,
        _ => Tone::Muted,
    }
}

/// Interactive Shortlist & match lists browser. Defaults to `SHORTLIST`.
pub(super) async fn browse(context: &Arc<Context>, initial_list: &'static str) -> Result<Outcome, String> {
    browse_with_query(context, initial_list, String::new()).await
}

/// Prompt for a search query first (invoked by `/` from the dashboard), then browse matching jobs.
pub(super) async fn browse_search(context: &Arc<Context>, initial_list: &'static str) -> Result<Outcome, String> {
    ui::draw_banner(Some("Search saved matches"));
    match ui::input("Search title or company", "Leave empty to browse all", "", true) {
        Ok(query) => browse_with_query(context, initial_list, query).await,
        Err(Abort::Back | Abort::Later) => Ok(Outcome::Back(None)),
        Err(Abort::Error(err)) => Err(err),
    }
}

async fn browse_with_query(
    context: &Arc<Context>,
    initial_list: &'static str,
    initial_search: String,
) -> Result<Outcome, String> {
    let (mut current_list, _, _) = list_meta(initial_list);
    let mut sort = context.saved_match_sort();
    let mut search = initial_search;
    let mut after_stack: Vec<String> = vec![String::new()];
    let mut notice: Option<(Tone, String)> = None;

    loop {
        let after = after_stack.last().cloned().unwrap_or_default();
        let counts = jobfinder::matches::match_model::list_counts(context.db())
            .await
            .map_err(|e| e.to_string())?;
        let page = match_service::search_saved_matches(context, Some(current_list), &after, sort, &search)
            .await
            .map_err(|e| e.message)?;
        let (_, list_label, empty_text) = list_meta(current_list);

        let subtitle = if search.trim().is_empty() {
            format!("{list_label} · {sort}")
        } else {
            format!("{list_label} · {sort} · filter: \"{}\"", search.trim())
        };
        ui::draw_banner(Some(&subtitle));

        if let Some((tone, msg)) = notice.take() {
            ui::notice(tone, &msg);
            println!();
        }
        let finished_jobs = context.llm_jobs.take_all_finished();
        if !finished_jobs.is_empty() {
            for job in finished_jobs {
                ui::notice(finished_notice_tone(&job), &format!("{}: {}", job.title, job.message));
            }
            println!();
        }
        let active_jobs = context.llm_jobs.active();
        ui::show_bg_jobs(context, None);

        // Compact counts summary across all 6 lists.
        let summary_parts: Vec<String> = LISTS
            .iter()
            .map(|(key, label, _)| {
                let count = counts.iter().find(|(k, _)| k == key).map_or(0, |(_, c)| *c);
                if *key == current_list {
                    format!("[{label}: {count}]")
                } else {
                    format!("{label}: {count}")
                }
            })
            .collect();
        ui::paragraph(&summary_parts.join("  ·  "), Tone::Muted);
        println!();

        if page.matches.is_empty() {
            let empty_msg = if !search.trim().is_empty() {
                "No matches fit that search."
            } else {
                empty_text
            };
            ui::notice(Tone::Muted, empty_msg);
        } else {
            let rows: Vec<Vec<Cell>> = page
                .matches
                .iter()
                .map(|row| {
                    let mut status_parts = match_tag_for_jobs(&active_jobs, row.id);
                    if !row.done.is_empty() {
                        status_parts.push(row.done.clone());
                    }
                    if !row.opening.is_empty() {
                        status_parts.push(row.opening.clone());
                    }
                    let status = if status_parts.is_empty() {
                        row.saved_on.clone()
                    } else {
                        format!("{} · {}", status_parts.join(" · "), row.saved_on)
                    };
                    vec![
                        Cell::styled(format!("#{}", row.id), Tone::Accent),
                        Cell::styled(format!("{}%", row.percent), tag_tone(&row.tag, row.percent)),
                        Cell::styled(row.title.clone(), Tone::Bright),
                        Cell::styled(status, if row.closed { Tone::Warn } else { Tone::Muted }),
                    ]
                })
                .collect();
            ui::table(&["ID", "Score", "Match", "Status / Saved"], &rows);
        }
        println!();

        #[derive(Clone)]
        enum Pick {
            Open(i64),
            Refresh,
            NextPage(String),
            PrevPage,
            SwitchList,
            ChangeSort,
            Search,
            ClearSearch,
            ReevaluateMany,
            CheckOpen,
            MatchNew,
            Back,
        }

        let mut options: Vec<Choice<Pick>> = Vec::new();
        for row in &page.matches {
            let active_tags = match_tag_for_jobs(&active_jobs, row.id);
            let bg_tag = if active_tags.is_empty() {
                String::new()
            } else {
                format!(" [⟳ {}]", active_tags.join(", "))
            };
            let extra = if !row.done.is_empty() {
                format!(" [{}]", row.done)
            } else if row.closed {
                " [closed]".into()
            } else {
                String::new()
            };
            options.push(Choice::new(
                Pick::Open(row.id),
                format!("#{} · {}% · {}{}{}", row.id, row.percent, row.title, bg_tag, extra),
            ));
        }
        if !active_jobs.is_empty() {
            options.push(Choice::new(Pick::Refresh, "↻ Refresh list (background AI running)"));
        }
        if let Some(next) = page.next_after.clone() {
            options.push(Choice::new(Pick::NextPage(next), "Next page →"));
        }
        if after_stack.len() > 1 {
            options.push(Choice::new(Pick::PrevPage, "← Previous page"));
        }
        options.push(Choice::new(
            Pick::SwitchList,
            format!("Switch list (current: {list_label})…"),
        ));
        options.push(Choice::new(Pick::ChangeSort, format!("Sort order ({sort})…")));
        options.push(Choice::new(Pick::Search, "Search by title or company…"));
        if !search.trim().is_empty() {
            options.push(Choice::new(Pick::ClearSearch, "Clear search filter"));
        }
        options.push(Choice::new(Pick::ReevaluateMany, "Re-evaluate multiple matches…"));
        options.push(Choice::new(Pick::CheckOpen, "Check which jobs are still open"));
        options.push(Choice::new(Pick::MatchNew, "Match a new job (single or batch)…"));
        options.push(Choice::new(Pick::Back, "← Back to dashboard"));

        let chosen = match ui::choose(list_label, &options, Some(0)) {
            Ok(pick) => pick,
            Err(Abort::Back | Abort::Later) => return Ok(Outcome::Back(None)),
            Err(Abort::Error(err)) => return Err(err),
        };

        match chosen {
            Pick::Back => return Ok(Outcome::Back(None)),
            Pick::Refresh => continue,
            Pick::Open(id) => match Box::pin(open_match(context, id)).await? {
                Outcome::OpenLanguageModels => return Ok(Outcome::OpenLanguageModels),
                Outcome::Back(msg) => {
                    if let Some(msg) = msg {
                        notice = Some((Tone::Ok, msg));
                    }
                }
            },
            Pick::NextPage(next) => after_stack.push(next),
            Pick::PrevPage => {
                if after_stack.len() > 1 {
                    after_stack.pop();
                }
            }
            Pick::SwitchList => {
                let list_choices: Vec<Choice<&'static str>> = LISTS
                    .iter()
                    .map(|(key, label, _)| {
                        let count = counts.iter().find(|(k, _)| k == key).map_or(0, |(_, c)| *c);
                        Choice::new(*key, format!("{label} ({count})"))
                    })
                    .collect();
                let def = LISTS.iter().position(|(key, ..)| *key == current_list).or(Some(0));
                if let Ok(picked) = ui::choose("Choose match list", &list_choices, def) {
                    current_list = picked;
                    after_stack.truncate(1);
                }
            }
            Pick::ChangeSort => {
                let sort_choices: Vec<Choice<SortOrder>> = SORT_ORDERS
                    .iter()
                    .map(|&order| Choice::new(order, order.to_string()))
                    .collect();
                let def = SORT_ORDERS.iter().position(|&o| o == sort).or(Some(0));
                if let Ok(picked) = ui::choose("Sort matches by", &sort_choices, def) {
                    sort = picked;
                    context.set_saved_match_sort(sort);
                    after_stack.truncate(1);
                }
            }
            Pick::Search => match ui::input("Search title or company", "Leave empty to show all", &search, true) {
                Ok(q) => {
                    search = q;
                    after_stack.truncate(1);
                }
                Err(Abort::Back) => {}
                Err(Abort::Later) => return Ok(Outcome::Back(None)),
                Err(Abort::Error(err)) => return Err(err),
            },
            Pick::ClearSearch => {
                search.clear();
                after_stack.truncate(1);
            }
            Pick::ReevaluateMany => {
                #[derive(Clone, Copy)]
                enum ReevalMode {
                    PickFromPage,
                    EnterIds,
                    Back,
                }
                let mode = if page.matches.is_empty() {
                    ReevalMode::EnterIds
                } else {
                    let modes = vec![
                        Choice::new(
                            ReevalMode::PickFromPage,
                            format!("Select from this page ({} matches)…", page.matches.len()),
                        ),
                        Choice::new(ReevalMode::EnterIds, "Enter match IDs (e.g. 1743, 1744, 1745)…"),
                        Choice::new(ReevalMode::Back, "← Back"),
                    ];
                    match ui::choose("Re-evaluate multiple matches", &modes, Some(0)) {
                        Ok(m) => m,
                        Err(Abort::Back) => ReevalMode::Back,
                        Err(Abort::Later) => return Ok(Outcome::Back(None)),
                        Err(Abort::Error(err)) => return Err(err),
                    }
                };
                match mode {
                    ReevalMode::PickFromPage => {
                        let choices: Vec<Choice<i64>> = page
                            .matches
                            .iter()
                            .map(|row| {
                                Choice::new(
                                    row.id,
                                    format!("#{} · {}% · {}", row.id, row.percent, row.title),
                                )
                            })
                            .collect();
                        match ui::choose_many("Select matches to re-evaluate", &choices, &[]) {
                            Ok(ids) if !ids.is_empty() => {
                                notice = Some(start_background_reevaluate_many(context, ids));
                            }
                            Ok(_) | Err(Abort::Back) => {}
                            Err(Abort::Later) => return Ok(Outcome::Back(None)),
                            Err(Abort::Error(err)) => return Err(err),
                        }
                    }
                    ReevalMode::EnterIds => {
                        match ui::input("Match IDs to re-evaluate", "e.g. 1743, 1744, 1745", "", false) {
                            Ok(typed) => match parse_match_ids(&typed) {
                                Ok(ids) => notice = Some(start_background_reevaluate_many(context, ids)),
                                Err(err) => notice = Some((Tone::Warn, err)),
                            },
                            Err(Abort::Back) => {}
                            Err(Abort::Later) => return Ok(Outcome::Back(None)),
                            Err(Abort::Error(err)) => return Err(err),
                        }
                    }
                    ReevalMode::Back => {}
                }
            }
            Pick::CheckOpen => {
                let checked = ui::spin(
                    "Checking whether your jobs are still open…",
                    Box::pin(context.running.within(still_open::check_now(context))),
                )
                .await;
                match checked {
                    Ok(said) => notice = Some((Tone::Ok, said)),
                    Err(err) => notice = Some((Tone::Err, err.message)),
                }
            }
            Pick::MatchNew => match Box::pin(match_new(context)).await? {
                Outcome::OpenLanguageModels => return Ok(Outcome::OpenLanguageModels),
                Outcome::Back(msg) => {
                    if let Some(msg) = msg {
                        notice = Some((Tone::Ok, msg));
                    }
                }
            },
        }
    }
}

/// Open a saved match by ID in the full detail screen.
pub(super) async fn open_match(context: &Arc<Context>, id: i64) -> Result<Outcome, String> {
    let result = match_service::saved_result(context, id)
        .await
        .map_err(|e| e.message)?;
    Box::pin(view_result(context, result)).await
}

/// Interactive Match Detail screen (used for both saved matches and fresh matches).
pub(super) async fn view_result(context: &Arc<Context>, mut result: MatchResult) -> Result<Outcome, String> {
    let mut notice: Option<(Tone, String)> = None;
    let mut edited_app: Option<String> = None;
    let mut edited_resume: Option<String> = None;
    let mut notes = String::new();
    let mut doc_state = DocSession::from_result(&result);

    loop {
        let mut match_jobs = Vec::new();
        let mut reeval_step = None;
        if let Some(id) = result.saved_id {
            let completed = context.llm_jobs.take_finished_for_match(id);
            if !completed.is_empty() {
                let mut reload_from_db = false;
                for done in completed {
                    let tone = finished_notice_tone(&done);
                    let summary = format!("{}: {}", done.title, done.message);
                    match done.payload {
                        JobPayload::DocumentWritten {
                            kind,
                            boxes,
                            comparison,
                            revised_before,
                            ..
                        } => {
                            doc_state.apply_write_parts(&boxes, comparison, revised_before.map(|b| (kind, b)));
                            edited_app = doc_state.text_of(APPLICATION);
                            edited_resume = doc_state.text_of(RESUME);
                            reload_from_db = true;
                        }
                        JobPayload::MatchReevaluated { .. } => {
                            reload_from_db = true;
                        }
                        _ => {}
                    }
                    notice = Some((tone, summary));
                }
                if reload_from_db && let Ok(fresh) = match_service::saved_result(context, id).await {
                    result = fresh;
                    doc_state.refresh_from_result(&result);
                }
            }
            match_jobs = context.llm_jobs.active_for_match(id);
            reeval_step = context.llm_jobs.step_of(&JobKey::ReevaluateMatch { match_id: id });
        }

        let heading = if result.heading.is_empty() {
            "Match result".to_string()
        } else {
            result.heading.clone()
        };
        let title_line = match result.saved_id {
            Some(id) => format!("Shortlist · #{id} · {heading}"),
            None => format!("Match result · {heading}"),
        };
        ui::draw_banner(Some(&title_line));

        if let Some((tone, msg)) = notice.take() {
            ui::notice(tone, &msg);
            println!();
        }
        if !match_jobs.is_empty() {
            let summary: Vec<String> = match_jobs
                .iter()
                .map(|j| format!("{} ({})", j.label, j.step))
                .collect();
            ui::notice(
                Tone::Accent,
                &format!(
                    "⟳ Generating in background: {}. Press ← Back to browse other matches.",
                    summary.join(" · ")
                ),
            );
            println!();
        }
        ui::show_bg_jobs(context, result.saved_id);

        // Core match summary table.
        let score_line = format!(
            "{}% {} ({})",
            result.score.percent, result.score.tag_name, result.parts
        );
        let mut kv = vec![("Score", score_line, tag_tone(&result.score.tag, result.score.percent))];
        if !result.saved_at.is_empty() {
            kv.push(("Saved", result.saved_at.clone(), Tone::Normal));
        }
        if !result.applied_on.is_empty() {
            kv.push(("Applied", format!("✓ Applied {}", result.applied_on), Tone::Ok));
        }
        if let Some(opening) = &result.opening {
            kv.push((
                "Status",
                opening.text.clone(),
                if opening.closed { Tone::Err } else { Tone::Normal },
            ));
        }
        if let Some(reject) = &result.reject
            && reject.rejected
        {
            let why = if reject.note.is_empty() {
                "Rejected".to_string()
            } else {
                reject.note.clone()
            };
            kv.push(("Shortlist", why, Tone::Warn));
        }
        if !result.job_url.is_empty() {
            kv.push(("URL", result.job_url.clone(), Tone::Muted));
        }
        // Verdicts count bar.
        if !result.filters.is_empty() {
            let counts: Vec<String> = result
                .filters
                .iter()
                .map(|f| format!("{}: {}", f.label, f.count))
                .collect();
            kv.push(("Verdicts", counts.join("  ·  "), Tone::Normal));
        }
        if !result.laya.text.is_empty() {
            kv.push((
                "Laya",
                result.laya.text.clone(),
                if result.laya.failed { Tone::Warn } else { Tone::Accent },
            ));
        }
        if !result.soft_skills.is_empty() {
            kv.push((
                "Soft skills",
                format!("{} (not scored)", result.soft_skills.join(", ")),
                Tone::Muted,
            ));
        }
        if let Some(cv_found) = &result.cv_found {
            kv.push(("CV read", cv_found.status.clone(), Tone::Muted));
        }
        ui::kv_table(&kv);

        if let Some(disq) = &result.disqualifier {
            println!();
            let mut lines = vec![disq.heading.to_string()];
            for item in &disq.lines {
                if item.reason.is_empty() {
                    lines.push(format!("• {}", item.text));
                } else {
                    lines.push(format!("• {} — {}", item.text, item.reason));
                }
            }
            if !disq.note.is_empty() {
                lines.push(disq.note.to_string());
            }
            ui::card(Some("Likely disqualifier"), &lines, Tone::Warn);
        }

        if let Some(apply) = &result.apply {
            println!();
            let mut lines = Vec::new();
            if !apply.note.is_empty() {
                lines.push(apply.note.clone());
            }
            if !apply.email.is_empty() {
                lines.push(format!("Send it to: {}", apply.email));
            }
            if !apply.subject.is_empty() {
                lines.push(format!("Subject line: {}", apply.subject));
            }
            if !apply.keyword.is_empty() {
                lines.push(format!("Include: {}", apply.keyword));
            }
            if !apply.asks.is_empty() {
                lines.push(apply.asks.clone());
            }
            for quote in &apply.lines {
                lines.push(format!("\"{quote}\""));
            }
            ui::card(
                Some(apply.heading),
                &lines,
                if apply.trap { Tone::Warn } else { Tone::Accent },
            );
        }

        println!();

        #[derive(Clone, Copy)]
        enum Action {
            WatchLive,
            Refresh,
            Verdicts,
            JobAd,
            OpenUrl,
            Documents,
            Apply,
            Joblog,
            MarkApplied,
            Reevaluate,
            Recordings,
            CopyPrompt,
            KeepOpen,
            MarkUnavailable,
            Reject,
            BringBack,
            Back,
        }

        let mut options = Vec::new();
        if !match_jobs.is_empty() {
            let first = &match_jobs[0];
            let chars = context.llm_jobs.output_chars(&first.key);
            let activity = modal::format_activity(first.started_at, None, chars);
            options.push(Choice::new(
                Action::WatchLive,
                format!("⠋ Watch live AI output (modal · {} · {activity})…", first.step),
            ));
            options.push(Choice::new(Action::Refresh, "↻ Refresh status"));
        }
        options.push(Choice::new(Action::Verdicts, "Verdicts & requirement breakdown…"));
        options.push(Choice::new(Action::JobAd, "Read full job ad text"));
        if match_service::is_link(&result.job_url) {
            options.push(Choice::new(Action::OpenUrl, "Open job post in browser ↗"));
        }
        if let Some(id) = result.saved_id {
            let doc_summary = doc_state.summary_with_jobs(&match_jobs);
            options.push(Choice::new(
                Action::Documents,
                format!("Documents (Application & Résumé){doc_summary}…"),
            ));
            options.push(Choice::new(Action::Apply, "Apply (delivery, email draft, replies)…"));
            options.push(Choice::new(Action::Joblog, "Jobnet joblog (status, fields, PDFs)…"));
            if result.applied_on.is_empty() {
                options.push(Choice::new(Action::MarkApplied, "Mark as applied"));
            }
            options.push(Choice::new(
                Action::Reevaluate,
                if reeval_step.is_some() {
                    "↻ Refresh (re-evaluating in background…)"
                } else {
                    "Re-evaluate match (in background)"
                },
            ));
            options.push(Choice::new(Action::Recordings, "Calls & notes (audio recordings)…"));
            options.push(Choice::new(Action::CopyPrompt, "Copy match as AI prompt"));
            if result.opening.as_ref().is_some_and(|o| o.closed) {
                options.push(Choice::new(Action::KeepOpen, "Mark as still open"));
            } else {
                options.push(Choice::new(
                    Action::MarkUnavailable,
                    "Mark as unavailable (no longer open)",
                ));
            }
            if let Some(reject) = &result.reject {
                if reject.rejected {
                    options.push(Choice::new(Action::BringBack, "Bring back to Shortlist"));
                } else {
                    options.push(Choice::new(Action::Reject, "Not interested (reject with reason)…"));
                }
            }
            let _ = id;
        }
        options.push(Choice::new(Action::Back, "← Back"));

        let action = match ui::choose("Match actions", &options, Some(0)) {
            Ok(a) => a,
            Err(Abort::Back | Abort::Later) => return Ok(Outcome::Back(None)),
            Err(Abort::Error(err)) => return Err(err),
        };

        match action {
            Action::Back => return Ok(Outcome::Back(None)),
            Action::WatchLive => {
                let first_key = match_jobs.first().map(|j| j.key.clone());
                let _ = modal::run_live_modal(context, first_key);
                continue;
            }
            Action::Refresh => continue,
            Action::Verdicts => {
                if browse_verdicts(context, &result).await?
                    && let Some(id) = result.saved_id
                {
                    notice = Some(start_background_reevaluate(context, id, &heading));
                }
            }
            Action::JobAd => {
                let _ = ui::pager(&format!("Job ad · {heading}"), &result.job_text);
            }
            Action::OpenUrl => match ui::open_in_browser(&result.job_url) {
                Ok(()) => notice = Some((Tone::Ok, "Opened job post in browser.".into())),
                Err(err) => notice = Some((Tone::Warn, err)),
            },
            Action::Documents => {
                if let Some(id) = result.saved_id {
                    match Box::pin(documents_menu(
                        context,
                        id,
                        &heading,
                        &mut notes,
                        &mut doc_state,
                        &mut edited_app,
                        &mut edited_resume,
                    ))
                    .await?
                    {
                        DocNav::Back(msg) => {
                            if let Some(msg) = msg {
                                notice = Some((Tone::Ok, msg));
                            }
                            if let Ok(fresh) = match_service::saved_result(context, id).await {
                                result = fresh;
                                doc_state.refresh_from_result(&result);
                            }
                        }
                        DocNav::OpenMatch(other_id) => {
                            if let Outcome::OpenLanguageModels = Box::pin(open_match(context, other_id)).await? {
                                return Ok(Outcome::OpenLanguageModels);
                            }
                        }
                        DocNav::OpenLanguageModels => return Ok(Outcome::OpenLanguageModels),
                    }
                }
            }
            Action::Apply => {
                if let Some(id) = result.saved_id {
                    let app_text = edited_app
                        .clone()
                        .or_else(|| doc_state.text_of(APPLICATION));
                    let res_text = edited_resume
                        .clone()
                        .or_else(|| doc_state.text_of(RESUME));
                    if let Some(msg) = Box::pin(apply_menu(context, id, &heading, app_text, res_text)).await? {
                        notice = Some((Tone::Ok, msg));
                    }
                }
            }
            Action::Joblog => {
                if let Some(id) = result.saved_id {
                    let app_text = edited_app
                        .clone()
                        .or_else(|| doc_state.text_of(APPLICATION))
                        .unwrap_or_default();
                    let res_text = edited_resume
                        .clone()
                        .or_else(|| doc_state.text_of(RESUME))
                        .unwrap_or_default();
                    if let Some(msg) = Box::pin(joblog_menu(context, id, &heading, &app_text, &res_text)).await? {
                        notice = Some((Tone::Ok, msg));
                    }
                    if let Ok(fresh) = match_service::saved_result(context, id).await {
                        result.applied_on = fresh.applied_on;
                    }
                }
            }
            Action::MarkApplied => {
                if let Some(id) = result.saved_id {
                    match match_service::mark_applied(context, id).await {
                        Ok(applied) => {
                            result.applied_on = applied.applied_on.clone();
                            let msg = if applied.applied_on.is_empty() {
                                format!("Marked as {}.", applied.status)
                            } else {
                                format!("Marked as {} ({}).", applied.status, applied.applied_on)
                            };
                            notice = Some((Tone::Ok, msg));
                        }
                        Err(err) => notice = Some((Tone::Err, err.message)),
                    }
                }
            }
            Action::Reevaluate => {
                if let Some(id) = result.saved_id {
                    if reeval_step.is_some() {
                        // Just loop to check if it finished and reload fresh data.
                        continue;
                    }
                    notice = Some(start_background_reevaluate(context, id, &heading));
                }
            }
            Action::Recordings => {
                if let Some(id) = result.saved_id {
                    Box::pin(recordings_menu(context, id, &heading)).await?;
                }
            }
            Action::CopyPrompt => {
                if let Some(id) = result.saved_id {
                    let app_text = edited_app
                        .clone()
                        .or_else(|| doc_state.text_of(APPLICATION))
                        .unwrap_or_default();
                    let res_text = edited_resume
                        .clone()
                        .or_else(|| doc_state.text_of(RESUME))
                        .unwrap_or_default();
                    match match_service::chat_prompt(context, id, &app_text, &res_text).await {
                        Ok(prompt) => match ui::copy_to_clipboard(&prompt) {
                            Ok(_) => {
                                notice = Some((
                                    Tone::Ok,
                                    "Copied as a prompt: paste it into your preferred chatbot.".into(),
                                ))
                            }
                            Err(_) => {
                                let _ = ui::pager("Match AI prompt", &prompt);
                            }
                        },
                        Err(err) => notice = Some((Tone::Err, err.message)),
                    }
                }
            }
            Action::KeepOpen => {
                if let Some(id) = result.saved_id {
                    match still_open::keep_open(context, id).await {
                        Ok(()) => {
                            result.opening = None;
                            notice = Some((
                                Tone::Ok,
                                "Marked as still open: it is back in your lists, and JobFinder won't check it again."
                                    .into(),
                            ));
                        }
                        Err(err) => notice = Some((Tone::Err, err.message)),
                    }
                }
            }
            Action::MarkUnavailable => {
                if let Some(id) = result.saved_id {
                    match still_open::mark_unavailable(context, id).await {
                        Ok(()) => {
                            if let Ok(fresh) = match_service::saved_result(context, id).await {
                                result = fresh;
                            }
                            notice = Some((
                                Tone::Ok,
                                "Marked as unavailable: moved to No longer open.".into(),
                            ));
                        }
                        Err(err) => notice = Some((Tone::Err, err.message)),
                    }
                }
            }
            Action::Reject => {
                if let Some(id) = result.saved_id
                    && let Some(msg) = reject_flow(context, id, &heading).await?
                {
                    if let Ok(fresh) = match_service::saved_result(context, id).await {
                        result = fresh;
                    }
                    notice = Some((Tone::Ok, msg));
                }
            }
            Action::BringBack => {
                if let Some(id) = result.saved_id {
                    match match_service::reject(context, id, &[], &[], true).await {
                        Ok(RejectOutcome::Done(msg)) => {
                            if let Ok(fresh) = match_service::saved_result(context, id).await {
                                result = fresh;
                            }
                            notice = Some((
                                Tone::Ok,
                                msg.unwrap_or("Brought back to your Shortlist.").to_string(),
                            ));
                        }
                        Ok(RejectOutcome::Unfinished(problem)) => notice = Some((Tone::Warn, problem)),
                        Err(err) => notice = Some((Tone::Err, err.message)),
                    }
                }
            }
        }
    }
}

fn profile_kind_for_section(heading: &str) -> Option<&'static str> {
    let lower = heading.to_lowercase();
    if lower.contains("location") || lower.contains("level") {
        return None;
    }
    if lower.contains("language") {
        Some("language")
    } else {
        Some("skill")
    }
}

/// Returns `Ok(true)` if the user added items to their CV profile and asked to re-evaluate right away.
async fn browse_verdicts(context: &Context, result: &MatchResult) -> Result<bool, String> {
    let mut filter = "all";
    let mut notice: Option<(Tone, String)> = None;
    loop {
        let subtitle = format!("Verdicts · filter: {filter}");
        ui::draw_banner(Some(&subtitle));
        if let Some((tone, msg)) = notice.take() {
            ui::notice(tone, &msg);
            println!();
        }

        let addable: Vec<(&'static str, String, String)> = result
            .sections
            .iter()
            .filter_map(|section| {
                let kind = profile_kind_for_section(&section.heading)?;
                Some((section, kind))
            })
            .flat_map(|(section, kind)| {
                section.rows.iter().filter(|item| item.verdict != "met").map(move |item| {
                    (
                        kind,
                        item.text.clone(),
                        format!("[{}] {} · {}", item.verdict.to_uppercase(), section.heading, item.text),
                    )
                })
            })
            .collect();

        let text = format_verdicts(&result.sections, filter);
        let mut options: Vec<Choice<&'static str>> = vec![Choice::new("__view__", "View verdicts in pager")];
        if !addable.is_empty() {
            options.push(Choice::new(
                "__add_missing__",
                format!("+ Add missing/partial items to CV profile ({})…", addable.len()),
            ));
        }
        options.push(Choice::new("__add_custom__", "+ Add custom skills to CV profile…"));
        options.push(Choice::new("all", "Filter: All"));
        for f in &result.filters {
            if f.key != "all" {
                options.push(Choice::new(f.key, format!("Filter: {} ({})", f.label, f.count)));
            }
        }
        options.push(Choice::new("__back__", "← Back to match"));

        // Show compact preview table right on screen.
        let mut rows = Vec::new();
        for section in &result.sections {
            for item in &section.rows {
                if filter != "all" && item.verdict != filter {
                    continue;
                }
                let tone = match item.verdict {
                    "met" => Tone::Ok,
                    "partial" => Tone::Warn,
                    _ => Tone::Err,
                };
                rows.push(vec![
                    Cell::styled(item.verdict.to_uppercase(), tone),
                    Cell::plain(section.heading.clone()),
                    Cell::styled(item.text.clone(), Tone::Bright),
                    Cell::styled(item.reason.clone(), Tone::Muted),
                ]);
                if rows.len() >= 15 {
                    break;
                }
            }
            if rows.len() >= 15 {
                break;
            }
        }
        if rows.is_empty() {
            ui::notice(Tone::Muted, "No requirements match this filter.");
        } else {
            ui::table(&["Verdict", "Group", "Requirement", "Reason"], &rows);
        }
        println!();

        match ui::choose("Verdicts", &options, Some(0)) {
            Ok("__back__") | Err(Abort::Back | Abort::Later) => return Ok(false),
            Ok("__view__") => {
                let _ = ui::pager("Requirement verdicts", &text);
            }
            Ok("__add_missing__") => {
                let choices: Vec<Choice<usize>> = addable
                    .iter()
                    .enumerate()
                    .map(|(idx, (_, _, label))| Choice::new(idx, label.clone()))
                    .collect();
                match ui::choose_many("Select items to add to your CV profile", &choices, &[]) {
                    Ok(picked) if !picked.is_empty() => {
                        let mut skills = Vec::new();
                        let mut languages = Vec::new();
                        for idx in picked {
                            let (kind, item_text, _) = &addable[idx];
                            if *kind == "language" {
                                languages.push(item_text.clone());
                            } else {
                                skills.push(item_text.clone());
                            }
                        }
                        let mut added = 0usize;
                        if !skills.is_empty() {
                            added += profile_model::add_lines(context.db(), "skill", &skills)
                                .await
                                .map_err(|e| e.to_string())?;
                        }
                        if !languages.is_empty() {
                            added += profile_model::add_lines(context.db(), "language", &languages)
                                .await
                                .map_err(|e| e.to_string())?;
                        }
                        if added == 0 {
                            notice = Some((Tone::Muted, "All selected items are already in your CV profile.".into()));
                        } else if result.saved_id.is_some()
                            && matches!(
                                ui::confirm(
                                    &format!("Added {added} item(s) to your CV profile. Re-evaluate this match now?"),
                                    true,
                                    "Re-evaluate now",
                                    "Later",
                                ),
                                Ok(true)
                            )
                        {
                            return Ok(true);
                        } else {
                            notice = Some((
                                Tone::Ok,
                                format!("Added {added} item(s) to your CV profile."),
                            ));
                        }
                    }
                    Ok(_) | Err(Abort::Back) => {}
                    Err(Abort::Later) => return Ok(false),
                    Err(Abort::Error(err)) => return Err(err),
                }
            }
            Ok("__add_custom__") => {
                match ui::input(
                    "Skills to add (comma-separated)",
                    "e.g. MySQL, Redis, SOLID principles, webhooks",
                    "",
                    false,
                ) {
                    Ok(typed) => {
                        let items = profile_model::parse_list_items(&typed);
                        if items.is_empty() {
                            continue;
                        }
                        let added = profile_model::add_lines(context.db(), "skill", &items)
                            .await
                            .map_err(|e| e.to_string())?;
                        if added == 0 {
                            notice = Some((Tone::Muted, "Those skills are already in your CV profile.".into()));
                        } else if result.saved_id.is_some()
                            && matches!(
                                ui::confirm(
                                    &format!("Added {added} skill(s) to your CV profile. Re-evaluate this match now?"),
                                    true,
                                    "Re-evaluate now",
                                    "Later",
                                ),
                                Ok(true)
                            )
                        {
                            return Ok(true);
                        } else {
                            notice = Some((Tone::Ok, format!("Added {added} skill(s) to your CV profile.")));
                        }
                    }
                    Err(Abort::Back) => {}
                    Err(Abort::Later) => return Ok(false),
                    Err(Abort::Error(err)) => return Err(err),
                }
            }
            Ok(key) => filter = key,
            Err(Abort::Error(err)) => return Err(err),
        }
    }
}

fn format_verdicts(sections: &[Section], filter: &str) -> String {
    let mut out = String::new();
    for section in sections {
        let matching: Vec<&VerdictRow> = section
            .rows
            .iter()
            .filter(|r| filter == "all" || r.verdict == filter)
            .collect();
        if matching.is_empty() {
            continue;
        }
        out.push_str(&format!("## {}", section.heading));
        if !section.note.is_empty() {
            out.push_str(&format!(" ({})", section.note));
        }
        out.push('\n');
        for row in matching {
            push_verdict_row(&mut out, row, 0);
        }
        out.push('\n');
    }
    if out.is_empty() {
        out.push_str("No requirements match this filter.\n");
    }
    out
}

fn push_verdict_row(out: &mut String, row: &VerdictRow, depth: usize) {
    let indent = "  ".repeat(depth);
    out.push_str(&format!(
        "{indent}[{}] {}\n",
        row.verdict.to_uppercase(),
        row.text
    ));
    if !row.reason.is_empty() {
        out.push_str(&format!("{indent}    Reason: {}\n", row.reason));
    }
    if !row.evidence.is_empty() {
        out.push_str(&format!("{indent}    CV evidence: \"{}\"\n", row.evidence));
    }
    if !row.decided_by.is_empty() {
        out.push_str(&format!("{indent}    Decided by: {}\n", row.decided_by));
    }
    for alt in &row.alternatives {
        push_verdict_row(out, alt, depth + 1);
    }
}

async fn reject_flow(context: &Context, id: i64, heading: &str) -> Result<Option<String>, String> {
    let mut selected_reasons: Vec<String> = Vec::new();
    let mut notes: Vec<(String, String)> = Vec::new();

    loop {
        ui::draw_banner(Some(&format!("Not interested · {heading}")));
        let choices: Vec<Choice<&'static str>> = reject_reason::REASONS
            .iter()
            .map(|&(code, label)| Choice::new(code, label))
            .collect();
        let pre: Vec<usize> = reject_reason::REASONS
            .iter()
            .enumerate()
            .filter_map(|(i, &(code, _))| selected_reasons.iter().any(|r| r == code).then_some(i))
            .collect();

        let picked = match ui::choose_many("Why are you not interested?", &choices, &pre) {
            Ok(v) => v,
            Err(Abort::Back | Abort::Later) => return Ok(None),
            Err(Abort::Error(err)) => return Err(err),
        };
        if picked.is_empty() {
            ui::notice(Tone::Warn, "Select at least one reason (or press Esc to cancel).");
            let _ = ui::pause("Press Enter to try again");
            continue;
        }
        selected_reasons = picked.iter().map(|s| (*s).to_string()).collect();

        notes.clear();
        for &code in &picked {
            let label = reject_reason::REASONS
                .iter()
                .find(|(c, _)| *c == code)
                .map_or(code, |(_, l)| *l);
            let required = code == "other";
            let prompt = if required {
                format!("Note for \"{label}\" (required)")
            } else {
                format!("Optional note for \"{label}\"")
            };
            match ui::input(&prompt, "Leave empty to skip", "", true) {
                Ok(note) => {
                    if !note.trim().is_empty() {
                        notes.push((
                            code.to_string(),
                            note.chars().take(reject_reason::NOTE_MAX).collect(),
                        ));
                    }
                }
                Err(Abort::Back) => break,
                Err(Abort::Later) => return Ok(None),
                Err(Abort::Error(err)) => return Err(err),
            }
        }

        match match_service::reject(context, id, &selected_reasons, &notes, false).await {
            Ok(RejectOutcome::Done(msg)) => {
                return Ok(Some(msg.unwrap_or("Rejected.").to_string()));
            }
            Ok(RejectOutcome::Unfinished(problem)) => {
                ui::notice(Tone::Warn, &problem);
                let _ = ui::pause("Press Enter to adjust");
            }
            Err(err) => return Err(err.message),
        }
    }
}

// ---------------------------------------------------------------------------
// Documents (Application & Résumé, Revise with feedback, Diff, PDFs)
// ---------------------------------------------------------------------------

struct DocSession {
    boxes: Vec<DocEntry>,
    comparison: Option<Result<ResumeComparison, String>>,
    notes_max: usize,
    error: String,
}

struct DocEntry {
    doc: DocumentBox,
    edited: String,
    last_feedback: String,
    last_changes: Option<Vec<Change>>,
    verified: bool,
}

impl DocSession {
    fn from_result(result: &MatchResult) -> Self {
        let Some(docs) = &result.documents else {
            return Self {
                boxes: Vec::new(),
                comparison: None,
                notes_max: 2000,
                error: String::new(),
            };
        };
        Self {
            boxes: docs
                .boxes
                .iter()
                .cloned()
                .map(|doc| DocEntry {
                    edited: doc.text.clone(),
                    doc,
                    last_feedback: String::new(),
                    last_changes: None,
                    verified: false,
                })
                .collect(),
            comparison: None,
            notes_max: docs.notes_max,
            error: docs.error.clone(),
        }
    }

    fn refresh_from_result(&mut self, result: &MatchResult) {
        let Some(docs) = &result.documents else {
            return;
        };
        for fresh in &docs.boxes {
            if let Some(existing) = self.boxes.iter_mut().find(|b| b.doc.kind == fresh.kind) {
                existing.doc.off = fresh.off;
                existing.doc.off_note = fresh.off_note.clone();
                if existing.doc.written_at != fresh.written_at {
                    existing.edited = fresh.text.clone();
                    existing.doc = fresh.clone();
                    existing.verified = false;
                }
            }
        }
    }

    fn apply_write_parts(
        &mut self,
        boxes: &[DocumentBox],
        comparison: Option<Result<ResumeComparison, String>>,
        revised_kind: Option<(&str, String)>,
    ) {
        for fresh in boxes {
            if let Some(existing) = self.boxes.iter_mut().find(|b| b.doc.kind == fresh.kind) {
                if existing.doc.written_at != fresh.written_at {
                    if let Some((rk, before)) = &revised_kind
                        && *rk == fresh.kind
                    {
                        existing.last_changes = Some(text_changes::changes(before, &fresh.text));
                        existing.last_feedback.clear();
                    }
                    existing.edited = fresh.text.clone();
                    existing.doc = fresh.clone();
                    existing.verified = false;
                } else {
                    existing.doc.off = fresh.off;
                    existing.doc.off_note = fresh.off_note.clone();
                }
            }
        }
        if let Some(cmp) = comparison {
            self.comparison = Some(cmp);
        }
    }

    fn drain_finished_for_match(
        &mut self,
        context: &Context,
        id: i64,
        edited_app: Option<&mut Option<String>>,
        edited_resume: Option<&mut Option<String>>,
    ) -> Vec<(Tone, String)> {
        let mut notices = Vec::new();
        for done in context.llm_jobs.take_finished_for_match(id) {
            let tone = finished_notice_tone(&done);
            let msg = format!("{}: {}", done.title, done.message);
            if let JobPayload::DocumentWritten {
                kind,
                boxes,
                comparison,
                revised_before,
                ..
            } = done.payload
            {
                self.apply_write_parts(&boxes, comparison, revised_before.map(|b| (kind, b)));
            }
            notices.push((tone, msg));
        }
        if let Some(app) = edited_app {
            *app = self.text_of(APPLICATION);
        }
        if let Some(res) = edited_resume {
            *res = self.text_of(RESUME);
        }
        notices
    }

    fn text_of(&self, kind: &str) -> Option<String> {
        self.boxes
            .iter()
            .find(|b| b.doc.kind == kind)
            .map(|b| b.edited.clone())
            .filter(|t| !t.trim().is_empty())
    }

    fn summary_with_jobs(&self, match_jobs: &[llm_jobs::ActiveJob]) -> String {
        let mut parts: Vec<String> = self
            .boxes
            .iter()
            .filter(|b| !b.edited.trim().is_empty())
            .map(|b| {
                if b.doc.kind == APPLICATION {
                    "app".to_string()
                } else {
                    "résumé".to_string()
                }
            })
            .collect();
        for job in match_jobs {
            if let JobKey::DocumentWrite { kind, .. } = job.key {
                parts.push(if kind == APPLICATION {
                    "⟳ writing app".to_string()
                } else {
                    "⟳ writing résumé".to_string()
                });
            }
        }
        if parts.is_empty() {
            String::new()
        } else {
            format!(" [{}]", parts.join(", "))
        }
    }
}

enum DocNav {
    Back(Option<String>),
    OpenMatch(i64),
    OpenLanguageModels,
}

async fn documents_menu(
    context: &Arc<Context>,
    id: i64,
    heading: &str,
    notes: &mut String,
    session: &mut DocSession,
    edited_app: &mut Option<String>,
    edited_resume: &mut Option<String>,
) -> Result<DocNav, String> {
    let mut notice: Option<(Tone, String)> = None;

    loop {
        let completed = session.drain_finished_for_match(
            context,
            id,
            Some(&mut *edited_app),
            Some(&mut *edited_resume),
        );
        if !completed.is_empty()
            && let Ok(fresh) = match_service::saved_result(context, id).await
        {
            session.refresh_from_result(&fresh);
            *edited_app = session.text_of(APPLICATION);
            *edited_resume = session.text_of(RESUME);
        }

        ui::draw_banner(Some(&format!("Documents · #{id} · {heading}")));
        if !session.error.is_empty() {
            ui::notice(Tone::Warn, &session.error);
            println!();
        }
        if let Some((tone, msg)) = notice.take() {
            ui::notice(tone, &msg);
            println!();
        }
        if !completed.is_empty() {
            for (tone, msg) in completed {
                ui::notice(tone, &msg);
            }
            println!();
        }

        let match_jobs = context.llm_jobs.active_for_match(id);
        let any_doc_running = match_jobs
            .iter()
            .any(|j| matches!(j.key, JobKey::DocumentWrite { .. }));
        ui::show_bg_jobs(context, Some(id));

        let mut rows = Vec::new();
        for entry in &session.boxes {
            let write_step = context.llm_jobs.step_of(&JobKey::DocumentWrite {
                match_id: id,
                kind: entry.doc.kind,
            });
            let (status, tone) = if let Some(step) = write_step {
                (format!("⟳ {step}"), Tone::Accent)
            } else if entry.doc.off {
                (format!("Off ({})", entry.doc.off_note), Tone::Muted)
            } else if entry.edited.trim().is_empty() {
                ("Not written yet".into(), Tone::Muted)
            } else {
                let words = entry.edited.split_whitespace().count();
                let earlier = if entry.doc.earlier.is_empty() {
                    String::new()
                } else {
                    format!(" · {} earlier", entry.doc.earlier.len())
                };
                (format!("✓ {words} words{earlier}"), Tone::Ok)
            };
            rows.push(vec![
                Cell::styled(entry.doc.title, Tone::Bright),
                Cell::styled(status, tone),
            ]);
        }
        ui::table(&["Document", "Status"], &rows);

        if !notes.trim().is_empty() {
            println!();
            ui::notice(Tone::Muted, &format!("AI notes: {}", ui::fit_width(notes, 64)));
        }

        if let Some(cmp) = &session.comparison {
            println!();
            match cmp {
                Ok(cmp) => {
                    ui::notice(Tone::Ok, &format!("Tailored résumé comparison: {}", cmp.line));
                }
                Err(why) => ui::notice(Tone::Warn, &format!("Comparison unavailable: {why}")),
            }
        }
        println!();

        #[derive(Clone)]
        enum Pick {
            WatchLive,
            Refresh,
            WriteNow(usize),
            OpenDoc(usize),
            EditNotes,
            OpenComparison(i64),
            LanguageModels,
            Back,
        }

        let mut options = Vec::new();
        if any_doc_running {
            let first = match_jobs
                .iter()
                .find(|j| matches!(j.key, JobKey::DocumentWrite { .. }));
            let detail = first
                .map(|j| {
                    let chars = context.llm_jobs.output_chars(&j.key);
                    format!("{} · {}", j.step, modal::format_activity(j.started_at, None, chars))
                })
                .unwrap_or_else(|| "writing in background".into());
            options.push(Choice::new(
                Pick::WatchLive,
                format!("⠋ Watch live AI output (modal · {detail})…"),
            ));
            options.push(Choice::new(Pick::Refresh, "↻ Refresh status"));
        }
        for (idx, entry) in session.boxes.iter().enumerate() {
            let write_step = context.llm_jobs.step_of(&JobKey::DocumentWrite {
                match_id: id,
                kind: entry.doc.kind,
            });
            if let Some(step) = write_step {
                options.push(Choice::new(
                    Pick::OpenDoc(idx),
                    format!("{} — ⟳ {step}", entry.doc.title),
                ));
            } else if entry.edited.trim().is_empty() && !entry.doc.off && entry.doc.earlier.is_empty() {
                options.push(Choice::new(
                    Pick::WriteNow(idx),
                    format!("{} — {} (in background)", entry.doc.title, entry.doc.write),
                ));
            } else {
                let verb = if entry.edited.trim().is_empty() {
                    entry.doc.write
                } else {
                    "Open / edit / export"
                };
                options.push(Choice::new(
                    Pick::OpenDoc(idx),
                    format!("{} — {verb}", entry.doc.title),
                ));
            }
        }
        options.push(Choice::new(
            Pick::EditNotes,
            if notes.trim().is_empty() {
                "Add AI notes for writing…"
            } else {
                "Edit AI notes for writing…"
            },
        ));
        if let Some(Ok(cmp)) = &session.comparison {
            options.push(Choice::new(
                Pick::OpenComparison(cmp.open_id),
                format!("Open tailored résumé's match (#{})", cmp.open_id),
            ));
        }
        if session.boxes.iter().any(|b| b.doc.off) {
            options.push(Choice::new(
                Pick::LanguageModels,
                "Configure Language models (enable writing)…",
            ));
        }
        options.push(Choice::new(Pick::Back, "← Back to match"));

        match ui::choose("Documents", &options, Some(0)) {
            Ok(Pick::Back) | Err(Abort::Back | Abort::Later) => {
                *edited_app = session.text_of(APPLICATION);
                *edited_resume = session.text_of(RESUME);
                return Ok(DocNav::Back(None));
            }
            Ok(Pick::WatchLive) => {
                let first_key = match_jobs
                    .iter()
                    .find(|j| matches!(j.key, JobKey::DocumentWrite { .. }))
                    .map(|j| j.key.clone());
                let _ = modal::run_live_modal(context, first_key);
                continue;
            }
            Ok(Pick::Refresh) => continue,
            Ok(Pick::LanguageModels) => return Ok(DocNav::OpenLanguageModels),
            Ok(Pick::OpenComparison(open_id)) => return Ok(DocNav::OpenMatch(open_id)),
            Ok(Pick::EditNotes) => {
                let editor = preferences::preferred_editor(context.db()).await;
                match ui::edit_in_editor_with(notes, ".txt", Some(&editor)) {
                    Ok(updated) => {
                        *notes = updated.trim().chars().take(session.notes_max).collect();
                        notice = Some((Tone::Ok, "Updated AI writing notes.".into()));
                    }
                    Err(Abort::Back) => {}
                    Err(Abort::Later) => return Ok(DocNav::Back(None)),
                    Err(Abort::Error(err)) => notice = Some((Tone::Err, err)),
                }
            }
            Ok(Pick::WriteNow(idx)) => {
                let kind = session.boxes[idx].doc.kind;
                let key = JobKey::DocumentWrite { match_id: id, kind };
                notice = Some(start_background_write(
                    context,
                    id,
                    heading,
                    notes,
                    kind,
                    None,
                    None,
                ));
                let _ = modal::run_live_modal(context, Some(key));
            }
            Ok(Pick::OpenDoc(idx)) => {
                let kind = session.boxes[idx].doc.kind;
                match Box::pin(single_document_menu(context, id, heading, notes, session, idx)).await? {
                    DocNav::Back(msg) => {
                        if let Some(msg) = msg {
                            notice = Some((Tone::Ok, msg));
                        }
                        if kind == APPLICATION {
                            *edited_app = session.text_of(APPLICATION);
                        } else {
                            *edited_resume = session.text_of(RESUME);
                        }
                    }
                    other => return Ok(other),
                }
            }
            Err(Abort::Error(err)) => return Err(err),
        }
    }
}

async fn single_document_menu(
    context: &Arc<Context>,
    id: i64,
    heading: &str,
    notes: &str,
    session: &mut DocSession,
    idx: usize,
) -> Result<DocNav, String> {
    let mut notice: Option<(Tone, String)> = None;
    let contact = profile::contact(context.db()).await.ok().flatten();

    loop {
        let editor = preferences::preferred_editor(context.db()).await;
        let completed = session.drain_finished_for_match(context, id, None, None);
        if !completed.is_empty()
            && let Ok(fresh) = match_service::saved_result(context, id).await
        {
            session.refresh_from_result(&fresh);
        }

        let entry = &session.boxes[idx];
        let kind = entry.doc.kind;
        let title = entry.doc.title;
        let has_text = !entry.edited.trim().is_empty();
        let write_step = context.llm_jobs.step_of(&JobKey::DocumentWrite {
            match_id: id,
            kind,
        });

        ui::draw_banner(Some(&format!("{title} · #{id} · {heading}")));
        if let Some((tone, msg)) = notice.take() {
            ui::notice(tone, &msg);
            println!();
        }
        if !completed.is_empty() {
            for (tone, msg) in completed {
                ui::notice(tone, &msg);
            }
            println!();
        }
        if let Some(step) = &write_step {
            ui::notice(
                Tone::Accent,
                &format!("⟳ Generating {title} in background ({step}). You can go back and will be notified when done."),
            );
            println!();
        }
        if entry.doc.off {
            ui::notice(Tone::Warn, &entry.doc.off_note);
            println!();
        }
        if let Some(send_to) = &entry.doc.send_to {
            ui::notice(
                Tone::Muted,
                &format!("Send to: {} · Subject: {}", send_to.email, send_to.subject),
            );
            println!();
        }
        if let Some(kw) = &entry.doc.keywords {
            ui::notice(Tone::Accent, &kw.summary);
            if !entry.doc.left_out.is_empty() {
                ui::paragraph(&entry.doc.left_out, Tone::Muted);
            }
            println!();
        }
        if entry.doc.structured && entry.edited.trim() != entry.doc.text.trim() {
            ui::notice(
                Tone::Warn,
                "Note: This tailored résumé has structured fields; Save as PDF lays out the structured version.",
            );
            println!();
        }
        let employer_email: Option<String> = entry.doc.send_to.as_ref().map(|s| s.email.clone());
        let review_report = if has_text {
            document_check::scan(kind, &entry.edited, contact.as_ref(), employer_email.as_deref())
        } else {
            ReviewReport::default()
        };
        if has_text {
            render_review_notice(title, &review_report, entry.verified);
            println!();
        }

        #[derive(Clone, Copy)]
        enum Action {
            WatchLive,
            Refresh,
            Open,
            Write,
            ToggleVerified,
            Copy,
            SavePdf,
            CommentAndRevise,
            ViewDiff,
            EarlierVersions,
            LanguageModels,
            Back,
        }

        let doc_write_key = JobKey::DocumentWrite { match_id: id, kind };
        let has_recent_stream = context.llm_jobs.output_snapshot(&doc_write_key).is_some();

        let mut options = Vec::new();
        if let Some(step) = write_step.as_deref() {
            let chars = context.llm_jobs.output_chars(&doc_write_key);
            let suffix = if chars > 0 {
                format!("{step} · {chars} chars")
            } else {
                step.to_string()
            };
            options.push(Choice::new(
                Action::WatchLive,
                format!("⠋ Watch live AI output (modal · {suffix})…"),
            ));
            options.push(Choice::new(Action::Refresh, "↻ Refresh status"));
        } else if has_recent_stream {
            options.push(Choice::new(Action::WatchLive, "View last AI generation output (modal)…"));
        }
        if has_text {
            options.push(Choice::new(Action::Open, "Open"));
        }
        if !entry.doc.off {
            let label = if write_step.is_some() {
                format!("⟳ {title} running in background…")
            } else if has_text {
                "Write it again (AI, in background)".to_string()
            } else {
                format!("{} (in background)", entry.doc.write)
            };
            options.push(Choice::new(Action::Write, label));
        } else {
            options.push(Choice::new(
                Action::LanguageModels,
                "Open Language models to enable writing…",
            ));
        }
        if has_text {
            options.push(Choice::new(
                Action::ToggleVerified,
                if entry.verified {
                    "✓ Marked as checked (uncheck)"
                } else {
                    "Mark as checked (reviewed before sending)"
                },
            ));
            options.push(Choice::new(Action::Copy, "Copy to clipboard"));
            options.push(Choice::new(Action::SavePdf, "Save as PDF…"));
            if !entry.doc.off {
                options.push(Choice::new(
                    Action::CommentAndRevise,
                    "Comment & revise (AI, in background)…",
                ));
            }
            if entry.last_changes.is_some() {
                options.push(Choice::new(Action::ViewDiff, "View changes from previous version"));
            }
        }
        if !entry.doc.earlier.is_empty() {
            options.push(Choice::new(
                Action::EarlierVersions,
                format!("Earlier versions ({})…", entry.doc.earlier.len()),
            ));
        }
        options.push(Choice::new(Action::Back, "← Back to Documents"));

        let picked = match ui::choose(title, &options, Some(0)) {
            Ok(a) => a,
            Err(Abort::Back | Abort::Later) => return Ok(DocNav::Back(None)),
            Err(Abort::Error(err)) => return Err(err),
        };

        match picked {
            Action::Back => return Ok(DocNav::Back(None)),
            Action::WatchLive => {
                let _ = modal::run_live_modal(context, Some(doc_write_key));
                continue;
            }
            Action::Refresh => continue,
            Action::LanguageModels => return Ok(DocNav::OpenLanguageModels),
            Action::Open => {
                let current = session.boxes[idx].edited.clone();
                match ui::edit_in_editor_with(&current, ".txt", Some(&editor)) {
                    Ok(updated) => {
                        if updated != current {
                            session.boxes[idx].edited = updated;
                            notice = Some((Tone::Ok, format!("Updated text from {editor}.")));
                        }
                    }
                    Err(Abort::Back) => {}
                    Err(Abort::Later) => return Ok(DocNav::Back(None)),
                    Err(Abort::Error(err)) => notice = Some((Tone::Err, err)),
                }
            }
            Action::Write => {
                if write_step.is_some() {
                    let _ = modal::run_live_modal(context, Some(doc_write_key));
                    continue;
                }
                if has_text {
                    match ui::confirm(
                        "Replace the current text with a freshly written version?",
                        false,
                        "Write it again",
                        "Cancel",
                    ) {
                        Ok(true) => {}
                        Ok(false) | Err(Abort::Back) => continue,
                        Err(Abort::Later) => return Ok(DocNav::Back(None)),
                        Err(Abort::Error(err)) => return Err(err),
                    }
                }
                notice = Some(start_background_write(
                    context,
                    id,
                    heading,
                    notes,
                    kind,
                    None,
                    None,
                ));
                let _ = modal::run_live_modal(context, Some(doc_write_key));
            }
            Action::ToggleVerified => {
                session.boxes[idx].verified = !session.boxes[idx].verified;
                notice = Some(if session.boxes[idx].verified {
                    (Tone::Ok, format!("{title} marked as checked."))
                } else {
                    (Tone::Muted, format!("{title} marked as unverified."))
                });
            }
            Action::Copy => {
                if !confirm_single_doc_before_action(
                    "copying",
                    title,
                    &mut session.boxes[idx],
                    contact.as_ref(),
                    employer_email.as_deref(),
                    &editor,
                )? {
                    continue;
                }
                let text = session.boxes[idx].edited.clone();
                match ui::copy_to_clipboard(&text) {
                    Ok(_) => notice = Some((Tone::Ok, "Copied to clipboard.".into())),
                    Err(err) => notice = Some((Tone::Warn, err)),
                }
            }
            Action::SavePdf => {
                if !confirm_single_doc_before_action(
                    "saving PDF",
                    title,
                    &mut session.boxes[idx],
                    contact.as_ref(),
                    employer_email.as_deref(),
                    &editor,
                )? {
                    continue;
                }
                let edited = session.boxes[idx].edited.clone();
                if let Some(msg) = save_pdf_flow(context, id, kind, &edited, None).await? {
                    notice = Some((Tone::Ok, msg));
                }
            }
            Action::CommentAndRevise => {
                if write_step.is_some() {
                    let _ = modal::run_live_modal(context, Some(doc_write_key));
                    continue;
                }
                let initial = session.boxes[idx].last_feedback.clone();
                let feedback = match ui::input(
                    "Comment",
                    "Feedback to generate a better revised version",
                    &initial,
                    false,
                ) {
                    Ok(text) => text.trim().to_string(),
                    Err(Abort::Back) => continue,
                    Err(Abort::Later) => return Ok(DocNav::Back(None)),
                    Err(Abort::Error(err)) => return Err(err),
                };
                if feedback.is_empty() {
                    continue;
                }
                let before = session.boxes[idx].edited.clone();
                session.boxes[idx].last_feedback = feedback.clone();
                let revision = Revision {
                    previous: before.clone(),
                    comments: vec![Comment::general(feedback)],
                };
                notice = Some(start_background_write(
                    context,
                    id,
                    heading,
                    notes,
                    kind,
                    Some(revision),
                    Some(before),
                ));
                let _ = modal::run_live_modal(context, Some(doc_write_key));
            }
            Action::ViewDiff => {
                if let Some(changes) = &session.boxes[idx].last_changes {
                    let rendered = render_diff(changes);
                    let _ = ui::pager("Changes from previous version", &rendered);
                }
            }
            Action::EarlierVersions => {
                earlier_versions_menu(context, id, &session.boxes[idx].doc).await?;
            }
        }
    }
}

fn render_diff(changes: &[Change]) -> String {
    let mut out = String::new();
    for change in changes {
        match change {
            Change::Same(text) => out.push_str(text),
            Change::Added(text) => out.push_str(&format!("[+ {text} +]")),
            Change::Removed(text) => out.push_str(&format!("[- {text} -]")),
        }
    }
    out
}

async fn earlier_versions_menu(context: &Context, id: i64, doc: &DocumentBox) -> Result<(), String> {
    let mut notice: Option<(Tone, String)> = None;
    loop {
        ui::draw_banner(Some(&format!("Earlier versions · {}", doc.title)));
        if let Some((tone, msg)) = notice.take() {
            ui::notice(tone, &msg);
            println!();
        }
        let mut options: Vec<Choice<Option<usize>>> = doc
            .earlier
            .iter()
            .enumerate()
            .map(|(idx, v)| {
                let by = if v.written_by.is_empty() {
                    String::new()
                } else {
                    format!(" · {}", v.written_by)
                };
                Choice::new(Some(idx), format!("{} (#{}){by}", v.written_at, v.id))
            })
            .collect();
        options.push(Choice::new(None, "← Back to document"));

        let Some(idx) = (match ui::choose("Earlier versions", &options, Some(0)) {
            Ok(v) => v,
            Err(Abort::Back | Abort::Later) => return Ok(()),
            Err(Abort::Error(err)) => return Err(err),
        }) else {
            return Ok(());
        };
        let version = &doc.earlier[idx];

        #[derive(Clone, Copy)]
        enum Pick {
            Read,
            Copy,
            SavePdf,
            Back,
        }
        let sub = vec![
            Choice::new(Pick::Read, "Read version"),
            Choice::new(Pick::Copy, "Copy to clipboard"),
            Choice::new(Pick::SavePdf, "Save as PDF…"),
            Choice::new(Pick::Back, "← Back"),
        ];
        match ui::choose(&format!("Version #{}", version.id), &sub, Some(0)) {
            Ok(Pick::Read) => {
                let mut body = String::new();
                if !version.written_by.is_empty() {
                    body.push_str(&format!("Written by: {}\n", version.written_by));
                }
                if !version.notes.is_empty() {
                    body.push_str(&format!("Notes: {}\n", version.notes));
                }
                if !body.is_empty() {
                    body.push('\n');
                }
                body.push_str(&version.text);
                let _ = ui::pager(&format!("{} ({})", doc.title, version.written_at), &body);
            }
            Ok(Pick::Copy) => match ui::copy_to_clipboard(&version.text) {
                Ok(_) => notice = Some((Tone::Ok, "Copied version to clipboard.".into())),
                Err(err) => notice = Some((Tone::Warn, err)),
            },
            Ok(Pick::SavePdf) => {
                if let Some(msg) = save_pdf_flow(context, id, doc.kind, "", Some(version.id)).await? {
                    notice = Some((Tone::Ok, msg));
                }
            }
            Ok(Pick::Back) | Err(Abort::Back | Abort::Later) => {}
            Err(Abort::Error(err)) => return Err(err),
        }
    }
}

async fn save_pdf_flow(
    context: &Context,
    id: i64,
    kind: &str,
    edited: &str,
    document_id: Option<i64>,
) -> Result<Option<String>, String> {
    let made = match_service::pdf(context, id, kind, edited, document_id)
        .await
        .map_err(|e| e.message)?;
    let default_dir = jobfinder::preferences::pdf_save_dir(context.db()).await;
    let default_path = default_dir.join(&made.name);
    let chosen = match ui::input(
        "Save PDF to path",
        &default_path.display().to_string(),
        &default_path.display().to_string(),
        false,
    ) {
        Ok(p) if !p.trim().is_empty() => jobfinder::preferences::expand_tilde(&p),
        Ok(_) | Err(Abort::Back | Abort::Later) => return Ok(None),
        Err(Abort::Error(err)) => return Err(err),
    };
    if let Some(parent) = chosen.parent()
        && !parent.as_os_str().is_empty()
    {
        std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
    }
    std::fs::write(&chosen, &made.bytes).map_err(|e| format!("Could not write {}: {e}", chosen.display()))?;
    Ok(Some(format!("Saved PDF to {}.", chosen.display())))
}

fn render_review_notice(title: &str, report: &ReviewReport, verified: bool) {
    if !report.is_clean() {
        let tone = if report.warnings() > 0 { Tone::Warn } else { Tone::Accent };
        ui::notice(tone, &format!("Pre-send check ({title}): {}", report.summary()));
        for finding in &report.findings {
            let mark = if finding.severity == Severity::Warning { "!" } else { "•" };
            ui::paragraph(
                &format!("  [{mark}] {}: {}", finding.category, finding.message),
                if finding.severity == Severity::Warning {
                    Tone::Warn
                } else {
                    Tone::Normal
                },
            );
        }
    } else if verified {
        ui::notice(Tone::Ok, &format!("✓ {title} checked in this session."));
    } else {
        ui::notice(
            Tone::Muted,
            &format!("Reminder: review {title} for skills, dates, and Danish/English phrasing before sending."),
        );
    }
}

fn render_apply_review_banner(reports: &[(&'static str, ReviewReport)], verified: bool) {
    let total_warnings: usize = reports.iter().map(|(_, r)| r.warnings()).sum();
    let total_hints: usize = reports.iter().map(|(_, r)| r.hints()).sum();
    if total_warnings == 0 && total_hints == 0 {
        if verified {
            ui::notice(Tone::Ok, "✓ Application & résumé verified before sending.");
        } else {
            ui::notice(
                Tone::Accent,
                "Pre-send check: no automatic pitfalls found — remember to review both résumé and application before sending.",
            );
        }
        return;
    }
    let tone = if total_warnings > 0 { Tone::Warn } else { Tone::Accent };
    ui::notice(
        tone,
        &format!("Pre-send check: {total_warnings} warning(s), {total_hints} hint(s) across your drafts:"),
    );
    for (kind, report) in reports {
        for finding in &report.findings {
            let mark = if finding.severity == Severity::Warning { "!" } else { "•" };
            ui::paragraph(
                &format!(
                    "  [{mark}] {} · {}: {}",
                    doc_label(kind),
                    finding.category,
                    finding.message
                ),
                if finding.severity == Severity::Warning {
                    Tone::Warn
                } else {
                    Tone::Normal
                },
            );
        }
    }
}

fn confirm_single_doc_before_action(
    action_gerund: &str,
    title: &str,
    entry: &mut DocEntry,
    contact: Option<&Contact>,
    employer_email: Option<&str>,
    editor: &str,
) -> Result<bool, String> {
    loop {
        let report = document_check::scan(entry.doc.kind, &entry.edited, contact, employer_email);
        if entry.verified && report.is_clean() {
            return Ok(true);
        }
        ui::draw_banner(Some(&format!("Verify {title} before {action_gerund}")));
        render_review_notice(title, &report, entry.verified);
        println!();
        #[derive(Clone, Copy)]
        enum Gate {
            Edit,
            Proceed,
            Cancel,
        }
        let opts = vec![
            Choice::new(Gate::Edit, format!("Open in {} to review & edit…", ui::fit_width(editor, 28))),
            Choice::new(Gate::Proceed, format!("I've checked {title} — continue {action_gerund}")),
            Choice::new(Gate::Cancel, "← Cancel"),
        ];
        match ui::choose("Pre-send verification", &opts, Some(0)) {
            Ok(Gate::Edit) => match ui::edit_in_editor_with(&entry.edited, ".txt", Some(editor)) {
                Ok(updated) => entry.edited = updated,
                Err(Abort::Back | Abort::Later) => {}
                Err(Abort::Error(err)) => return Err(err),
            },
            Ok(Gate::Proceed) => {
                entry.verified = true;
                return Ok(true);
            }
            Ok(Gate::Cancel) | Err(Abort::Back | Abort::Later) => return Ok(false),
            Err(Abort::Error(err)) => return Err(err),
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn confirm_apply_before_send(
    action_gerund: &str,
    fields: &[application_delivery::Field],
    values: &mut [String],
    edited_application: &mut Option<String>,
    edited_resume: &mut Option<String>,
    contact: Option<&Contact>,
    employer_email: Option<&str>,
    editor: &str,
    verified: &mut bool,
) -> Result<bool, String> {
    loop {
        let current_app = fields
            .iter()
            .zip(values.iter())
            .find(|(f, _)| f.multiline)
            .map(|(_, v)| v.as_str())
            .filter(|v| !v.trim().is_empty())
            .or(edited_application.as_deref());
        let reports = document_check::scan_both(current_app, edited_resume.as_deref(), contact, employer_email);
        let has_findings = reports.iter().any(|(_, r)| !r.is_clean());
        if *verified && !has_findings {
            return Ok(true);
        }
        if reports.is_empty() {
            return Ok(true);
        }

        ui::draw_banner(Some(&format!("Verify documents before {action_gerund}")));
        render_apply_review_banner(&reports, *verified);
        println!();

        #[derive(Clone, Copy)]
        enum Gate {
            EditApp,
            EditResume,
            Proceed,
            Cancel,
        }
        let mut opts = Vec::new();
        if current_app.is_some() {
            opts.push(Choice::new(
                Gate::EditApp,
                format!("Review & edit application in {}…", ui::fit_width(editor, 28)),
            ));
        }
        if edited_resume.as_deref().is_some_and(|t| !t.trim().is_empty()) {
            opts.push(Choice::new(
                Gate::EditResume,
                format!("Review & edit résumé in {}…", ui::fit_width(editor, 28)),
            ));
        }
        opts.push(Choice::new(
            Gate::Proceed,
            format!("I've checked the résumé & application — continue {action_gerund}"),
        ));
        opts.push(Choice::new(Gate::Cancel, "← Cancel"));

        match ui::choose("Pre-send verification", &opts, Some(0)) {
            Ok(Gate::EditApp) => {
                let initial = current_app.unwrap_or("").to_string();
                match ui::edit_in_editor_with(&initial, ".txt", Some(editor)) {
                    Ok(updated) => {
                        for (f, v) in fields.iter().zip(values.iter_mut()) {
                            if f.multiline {
                                *v = updated.clone();
                            }
                        }
                        *edited_application = Some(updated);
                    }
                    Err(Abort::Back | Abort::Later) => {}
                    Err(Abort::Error(err)) => return Err(err),
                }
            }
            Ok(Gate::EditResume) => {
                let initial = edited_resume.clone().unwrap_or_default();
                match ui::edit_in_editor_with(&initial, ".txt", Some(editor)) {
                    Ok(updated) => *edited_resume = Some(updated),
                    Err(Abort::Back | Abort::Later) => {}
                    Err(Abort::Error(err)) => return Err(err),
                }
            }
            Ok(Gate::Proceed) => {
                *verified = true;
                return Ok(true);
            }
            Ok(Gate::Cancel) | Err(Abort::Back | Abort::Later) => return Ok(false),
            Err(Abort::Error(err)) => return Err(err),
        }
    }
}

// ---------------------------------------------------------------------------
// Apply Delivery (email draft, mailto, employer site, PDFs, profile links, replies)
// ---------------------------------------------------------------------------

async fn apply_menu(
    context: &Arc<Context>,
    id: i64,
    heading: &str,
    mut edited_application: Option<String>,
    mut edited_resume: Option<String>,
) -> Result<Option<String>, String> {
    let delivery = match_service::application_delivery(context, id)
        .await
        .map_err(|e| e.message)?;
    let mail_ov = mail_service::overview(context).await.ok();
    let contact = profile::contact(context.db()).await.ok().flatten();
    if (edited_application.is_none() || edited_resume.is_none())
        && let Ok(saved) = match_service::saved_result(context, id).await
        && let Some(docs) = saved.documents
    {
        for b in docs.boxes {
            if b.kind == APPLICATION && edited_application.is_none() && !b.text.trim().is_empty() {
                edited_application = Some(b.text);
            } else if b.kind == RESUME && edited_resume.is_none() && !b.text.trim().is_empty() {
                edited_resume = Some(b.text);
            }
        }
    }
    let mut values: Vec<String> = delivery
        .fields
        .iter()
        .map(|f| {
            if f.multiline
                && let Some(app) = edited_application.as_deref().filter(|t| !t.trim().is_empty())
            {
                app.to_string()
            } else {
                f.value.clone()
            }
        })
        .collect();
    let mut notice: Option<(Tone, String)> = None;
    let mut pre_send_verified = false;

    let (driver_label, supports_draft, supports_inbox) = match &mail_ov {
        Some(ov) if ov.status.available => (
            ov.status.driver_label.clone(),
            ov.status.capabilities.create_draft,
            ov.status.capabilities.read_inbox,
        ),
        _ => ("email app".to_string(), false, false),
    };

    loop {
        let editor = preferences::preferred_editor(context.db()).await;
        ui::draw_banner(Some(&format!("{} · #{id} · {heading}", delivery.heading)));
        ui::paragraph(&delivery.intro, Tone::Muted);
        if !delivery.asks.is_empty() {
            ui::notice(Tone::Accent, &delivery.asks);
        }
        let employer_email: Option<String> = delivery
            .fields
            .iter()
            .zip(&values)
            .find(|(f, _)| f.id == "delivery-to")
            .map(|(_, v)| v.trim().to_string())
            .filter(|v| !v.is_empty());
        let current_app = delivery
            .fields
            .iter()
            .zip(&values)
            .find(|(f, _)| f.multiline)
            .map(|(_, v)| v.as_str())
            .filter(|v| !v.trim().is_empty())
            .or(edited_application.as_deref());
        let reports = document_check::scan_both(
            current_app,
            edited_resume.as_deref(),
            contact.as_ref(),
            employer_email.as_deref(),
        );
        if !reports.is_empty() {
            println!();
            render_apply_review_banner(&reports, pre_send_verified);
        }
        println!();
        if let Some((tone, msg)) = notice.take() {
            ui::notice(tone, &msg);
            println!();
        }

        let kv: Vec<(&str, String, Tone)> = delivery
            .fields
            .iter()
            .zip(&values)
            .map(|(f, v)| {
                let shown = if v.trim().is_empty() {
                    "(empty)".into()
                } else {
                    ui::fit_width(v, 54)
                };
                (
                    f.label.as_str(),
                    shown,
                    if v.trim().is_empty() { Tone::Muted } else { Tone::Bright },
                )
            })
            .collect();
        if !kv.is_empty() {
            ui::kv_table(&kv);
            println!();
        }

        #[derive(Clone)]
        enum Pick {
            CreateDraft,
            OpenPrimary,
            CheckReplies,
            Field(usize),
            SavePdf(usize),
            CopyLink(usize),
            Back,
        }

        let mut options = Vec::new();
        if delivery.by == EMAIL && supports_draft {
            options.push(Choice::new(
                Pick::CreateDraft,
                format!("Create draft in {driver_label} (with PDFs)"),
            ));
        }
        if let Some(open) = &delivery.open {
            options.push(Choice::new(Pick::OpenPrimary, format!("{} ↗", open.label)));
        }
        if supports_inbox {
            options.push(Choice::new(Pick::CheckReplies, "Check inbox for company replies"));
        }
        for (idx, field) in delivery.fields.iter().enumerate() {
            options.push(Choice::new(Pick::Field(idx), format!("Copy / edit: {}", field.label)));
        }
        for (idx, file) in delivery.files.iter().enumerate() {
            let suffix = if file.ready { "" } else { " (not ready)" };
            options.push(Choice::new(
                Pick::SavePdf(idx),
                format!("Save PDF: {}{suffix}", file.label),
            ));
        }
        for (idx, link) in delivery.links.iter().enumerate() {
            options.push(Choice::new(
                Pick::CopyLink(idx),
                format!("Copy profile link: {} ({})", link.label, ui::fit_width(&link.value, 36)),
            ));
        }
        options.push(Choice::new(Pick::Back, "← Back to match"));

        match ui::choose(delivery.heading, &options, Some(0)) {
            Ok(Pick::Back) | Err(Abort::Back | Abort::Later) => return Ok(None),
            Ok(Pick::CreateDraft) => {
                if !confirm_apply_before_send(
                    "creating the email draft",
                    &delivery.fields,
                    &mut values,
                    &mut edited_application,
                    &mut edited_resume,
                    contact.as_ref(),
                    employer_email.as_deref(),
                    &editor,
                    &mut pre_send_verified,
                )? {
                    continue;
                }
                let find = |fid: &str| {
                    delivery
                        .fields
                        .iter()
                        .zip(&values)
                        .find(|(f, _)| f.id == fid)
                        .map(|(_, v)| v.clone())
                        .unwrap_or_default()
                };
                let req = ApplicationDraftRequest {
                    match_id: id,
                    to: find("delivery-to"),
                    subject: find("delivery-subject"),
                    body: find("delivery-body"),
                    edited_application: edited_application.clone(),
                    edited_resume: edited_resume.clone(),
                    dry_run: false,
                };
                let res = ui::spin(
                    &format!("Creating draft in {driver_label}…"),
                    Box::pin(mail_service::create_application_draft(context, req)),
                )
                .await;
                match res {
                    Ok(out) => notice = Some((Tone::Ok, out.summary)),
                    Err(err) => notice = Some((Tone::Err, err.message)),
                }
            }
            Ok(Pick::OpenPrimary) => {
                if !confirm_apply_before_send(
                    "opening the application link",
                    &delivery.fields,
                    &mut values,
                    &mut edited_application,
                    &mut edited_resume,
                    contact.as_ref(),
                    employer_email.as_deref(),
                    &editor,
                    &mut pre_send_verified,
                )? {
                    continue;
                }
                let href = if delivery.by == EMAIL {
                    let find = |fid: &str| {
                        delivery
                            .fields
                            .iter()
                            .zip(&values)
                            .find(|(f, _)| f.id == fid)
                            .map(|(_, v)| v.clone())
                            .unwrap_or_default()
                    };
                    application_delivery::mailto(find("delivery-to").trim(), find("delivery-subject").trim())
                } else {
                    delivery.open.as_ref().map(|o| o.href.clone()).unwrap_or_default()
                };
                match ui::open_in_browser(&href) {
                    Ok(()) => notice = Some((Tone::Ok, "Opened in your default app.".into())),
                    Err(err) => notice = Some((Tone::Warn, err)),
                }
            }
            Ok(Pick::CheckReplies) => {
                let res = ui::spin(
                    "Checking inbox for replies…",
                    Box::pin(mail_service::search_match_replies(context, id)),
                )
                .await;
                match res {
                    Ok(found) => {
                        if found.messages.is_empty() {
                            notice = Some((Tone::Muted, "No replies found in cached inbox for this match.".into()));
                        } else {
                            let mut opts: Vec<Choice<Option<usize>>> = found
                                .messages
                                .iter()
                                .enumerate()
                                .map(|(i, m)| {
                                    let date = m.date.split('T').next().unwrap_or(&m.date);
                                    Choice::new(Some(i), format!("{date} · {} — {}", m.from, m.subject))
                                })
                                .collect();
                            opts.push(Choice::new(None, "← Back"));
                            if let Ok(Some(i)) = ui::choose("Company replies", &opts, Some(0)) {
                                let msg = &found.messages[i];
                                match mail_service::read_message(context, &msg.id).await {
                                    Ok(detail) => {
                                        let body = format!(
                                            "Subject: {}\nFrom:    {}\nDate:    {}\n\n{}",
                                            detail.summary.subject,
                                            detail.summary.from,
                                            detail.summary.date,
                                            detail.text_body
                                        );
                                        let _ = ui::pager(&detail.summary.subject, &body);
                                    }
                                    Err(err) => notice = Some((Tone::Err, err.message)),
                                }
                            }
                        }
                    }
                    Err(err) => notice = Some((Tone::Err, err.message)),
                }
            }
            Ok(Pick::Field(idx)) => {
                let field = &delivery.fields[idx];
                let mut sub = vec![Choice::new(0, "Copy value to clipboard".to_string())];
                if field.multiline {
                    sub.push(Choice::new(4, "Open".to_string()));
                } else {
                    sub.push(Choice::new(1, "Edit value".to_string()));
                    sub.push(Choice::new(2, "View full value".to_string()));
                }
                sub.push(Choice::new(3, "← Back".to_string()));
                match ui::choose(&field.label, &sub, Some(0)) {
                    Ok(0) => match ui::copy_to_clipboard(&values[idx]) {
                        Ok(_) => notice = Some((Tone::Ok, format!("Copied {}.", field.label))),
                        Err(err) => notice = Some((Tone::Warn, err)),
                    },
                    Ok(1) => {
                        if let Ok(val) = ui::input(&field.label, "", &values[idx], true) {
                            values[idx] = val;
                        }
                    }
                    Ok(4) => match ui::edit_in_editor_with(&values[idx], ".txt", Some(&editor)) {
                        Ok(val) => {
                            if val != values[idx] {
                                values[idx] = val.clone();
                                edited_application = Some(val);
                                notice = Some((Tone::Ok, format!("Updated {} from {editor}.", field.label)));
                            }
                        }
                        Err(Abort::Back) => {}
                        Err(Abort::Later) => return Ok(None),
                        Err(Abort::Error(err)) => notice = Some((Tone::Err, err)),
                    },
                    Ok(2) => {
                        let _ = ui::pager(&field.label, &values[idx]);
                    }
                    _ => {}
                }
            }
            Ok(Pick::SavePdf(idx)) => {
                let file = &delivery.files[idx];
                if !file.ready {
                    notice = Some((Tone::Warn, file.missing.to_string()));
                } else {
                    if (file.kind == APPLICATION || file.kind == RESUME)
                        && !confirm_apply_before_send(
                            "saving the PDF",
                            &delivery.fields,
                            &mut values,
                            &mut edited_application,
                            &mut edited_resume,
                            contact.as_ref(),
                            employer_email.as_deref(),
                            &editor,
                            &mut pre_send_verified,
                        )?
                    {
                        continue;
                    }
                    let edited = if file.kind == APPLICATION {
                        edited_application.as_deref().unwrap_or("")
                    } else if file.kind == RESUME {
                        edited_resume.as_deref().unwrap_or("")
                    } else {
                        ""
                    };
                    if let Some(msg) = save_pdf_flow(context, id, file.kind, edited, None).await? {
                        notice = Some((Tone::Ok, msg));
                    }
                }
            }
            Ok(Pick::CopyLink(idx)) => {
                let link = &delivery.links[idx];
                match ui::copy_to_clipboard(&link.value) {
                    Ok(_) => notice = Some((Tone::Ok, format!("Copied {} link.", link.label))),
                    Err(err) => notice = Some((Tone::Warn, err)),
                }
            }
            Err(Abort::Error(err)) => return Err(err),
        }
    }
}

// ---------------------------------------------------------------------------
// Jobnet Joblog (CVR address enrichment, status, logged toggle, fields, PDFs, AI prompt)
// ---------------------------------------------------------------------------

async fn joblog_menu(
    context: &Context,
    id: i64,
    heading: &str,
    edited_application: &str,
    edited_resume: &str,
) -> Result<Option<String>, String> {
    let mut panel = match_service::joblog_panel(context, id)
        .await
        .map_err(|e| e.message)?;
    let cvr_note = enrich_with_cvr(&mut panel).await;
    let mut values: Vec<Vec<String>> = panel
        .sections
        .iter()
        .map(|s| {
            s.fields
                .iter()
                .map(|f| {
                    if f.choice {
                        f.options
                            .iter()
                            .find(|o| o.chosen)
                            .map_or("", |o| o.value)
                            .to_string()
                    } else {
                        f.value.clone()
                    }
                })
                .collect()
        })
        .collect();
    let mut notice: Option<(Tone, String)> = None;

    loop {
        ui::draw_banner(Some(&format!("Jobnet joblog · #{id} · {heading}")));
        if let Some((tone, msg)) = notice.take() {
            ui::notice(tone, &msg);
            println!();
        }
        if let Some(note) = &cvr_note {
            ui::notice(Tone::Muted, note);
        }

        let current_status = current_joblog_status(&panel, &values);
        let status_label = joblog::search_status(current_status).unwrap_or(current_status);
        let logged_text = if panel.logged.checked {
            if panel.logged.at.is_empty() {
                "✓ Entered on Jobnet".into()
            } else {
                format!("✓ Entered on {}", panel.logged.at)
            }
        } else {
            "Not entered on Jobnet yet".into()
        };
        ui::kv_table(&[
            ("Application status", status_label.to_string(), Tone::Accent),
            ("Jobnet joblog", logged_text, if panel.logged.checked { Tone::Ok } else { Tone::Muted }),
        ]);
        println!();

        #[derive(Clone)]
        enum Pick {
            SetStatus,
            ToggleLogged,
            BrowseFields,
            SavePdf(usize),
            CopyPrompt,
            ViewPrompt,
            Back,
        }

        let mut options = vec![
            Choice::new(Pick::SetStatus, format!("Change status ({status_label})…")),
            Choice::new(
                Pick::ToggleLogged,
                if panel.logged.checked {
                    "Uncheck \"Entered on Jobnet\""
                } else {
                    "Check \"Entered on Jobnet\""
                },
            ),
            Choice::new(Pick::BrowseFields, "Copy / edit Jobnet form fields…"),
        ];
        for (idx, file) in panel.files.iter().enumerate() {
            let ready = if file.ready { "" } else { " (not ready)" };
            options.push(Choice::new(
                Pick::SavePdf(idx),
                format!("Save PDF: {}{ready}", file.label),
            ));
        }
        options.push(Choice::new(Pick::CopyPrompt, "Copy Jobnet AI prompt to clipboard"));
        options.push(Choice::new(Pick::ViewPrompt, "View Jobnet AI prompt"));
        options.push(Choice::new(Pick::Back, "← Back to match"));

        match ui::choose("Jobnet joblog", &options, Some(0)) {
            Ok(Pick::Back) | Err(Abort::Back | Abort::Later) => return Ok(None),
            Ok(Pick::SetStatus) => {
                let status_opts: Vec<Choice<&'static str>> = joblog::SEARCH_STATUSES
                    .iter()
                    .map(|&(code, label)| Choice::new(code, label))
                    .collect();
                let def = joblog::SEARCH_STATUSES
                    .iter()
                    .position(|(code, _)| *code == current_status)
                    .or(Some(0));
                if let Ok(new_status) = ui::choose("Application status", &status_opts, def) {
                    match match_service::save_joblog_status_synced(
                        context,
                        id,
                        new_status,
                        panel.logged.checked,
                        false,
                        None,
                    )
                    .await
                    {
                        Ok(logged) => {
                            panel.logged = logged;
                            update_joblog_values(&panel, &mut values, new_status);
                            notice = Some((Tone::Ok, "Saved status with the match.".into()));
                        }
                        Err(err) => notice = Some((Tone::Err, err.message)),
                    }
                }
            }
            Ok(Pick::ToggleLogged) => {
                let next_logged = !panel.logged.checked;
                match match_service::save_joblog_status_synced(
                    context,
                    id,
                    current_status,
                    next_logged,
                    next_logged,
                    None,
                )
                .await
                {
                    Ok(logged) => {
                        panel.logged = logged;
                        update_joblog_values(&panel, &mut values, current_status);
                        notice = Some((Tone::Ok, "Saved Jobnet status.".into()));
                    }
                    Err(err) => notice = Some((Tone::Err, err.message)),
                }
            }
            Ok(Pick::BrowseFields) => {
                let editor = preferences::preferred_editor(context.db()).await;
                browse_joblog_fields(&panel, &mut values, &editor)?;
            }
            Ok(Pick::SavePdf(idx)) => {
                let file = &panel.files[idx];
                if !file.ready {
                    notice = Some((Tone::Warn, file.title.to_string()));
                } else {
                    let edited = if file.kind == APPLICATION {
                        edited_application
                    } else if file.kind == RESUME {
                        edited_resume
                    } else {
                        ""
                    };
                    if let Some(msg) = save_pdf_flow(context, id, file.kind, edited, None).await? {
                        notice = Some((Tone::Ok, msg));
                    }
                }
            }
            Ok(Pick::CopyPrompt) => {
                let prompt = build_joblog_prompt(&panel, &values);
                match ui::copy_to_clipboard(&prompt) {
                    Ok(_) => notice = Some((Tone::Ok, "Copied Jobnet AI prompt to clipboard.".into())),
                    Err(_) => {
                        let _ = ui::pager("Jobnet AI prompt", &prompt);
                    }
                }
            }
            Ok(Pick::ViewPrompt) => {
                let prompt = build_joblog_prompt(&panel, &values);
                let _ = ui::pager("Jobnet AI prompt", &prompt);
            }
            Err(Abort::Error(err)) => return Err(err),
        }
    }
}

async fn enrich_with_cvr(panel: &mut JoblogPanel) -> Option<String> {
    let find = |name: &str| {
        panel
            .sections
            .iter()
            .flat_map(|s| &s.fields)
            .find(|f| f.name == name)
            .map(|f| f.value.trim().to_string())
    };
    let address: Option<CvrAddress> = match (find(CVR_POSTCODE), find(CVR_COMPANY)) {
        (Some(postcode), Some(company)) if postcode.is_empty() && !company.is_empty() => {
            ui::spin("Looking up company address in CVR…", cvr::registered_address(&company)).await
        }
        _ => None,
    };
    let address = address?;
    for field in panel.sections.iter_mut().flat_map(|s| &mut s.fields) {
        match field.name {
            CVR_POSTCODE => field.value = address.postal_code_and_city.clone(),
            CVR_ADDRESS if field.value.is_empty() && !address.address.is_empty() => {
                field.value = address.address.clone();
            }
            CVR_COUNTRY if field.value.is_empty() => field.value = "Danmark".into(),
            CVR_UNKNOWN_POSTCODE => {
                for opt in &mut field.options {
                    opt.chosen = opt.value == "no";
                }
            }
            _ => {}
        }
    }
    Some(address.note())
}

fn current_joblog_status(panel: &JoblogPanel, values: &[Vec<String>]) -> &'static str {
    for (section, vals) in panel.sections.iter().zip(values) {
        for (field, val) in section.fields.iter().zip(vals) {
            if field.choose
                && let Some((code, _)) = joblog::SEARCH_STATUSES.iter().find(|(c, _)| *c == val.as_str())
            {
                return code;
            }
        }
    }
    joblog::SEARCH_STATUSES[0].0
}

fn update_joblog_values(panel: &JoblogPanel, values: &mut [Vec<String>], status: &str) {
    for (section, vals) in panel.sections.iter().zip(values.iter_mut()) {
        for (field, val) in section.fields.iter().zip(vals.iter_mut()) {
            if field.choose {
                *val = status.to_string();
            } else if field.name == "submissionDate" {
                *val = panel.logged.applied_on.clone();
            }
        }
    }
}

fn build_joblog_prompt(panel: &JoblogPanel, values: &[Vec<String>]) -> String {
    let sections: Vec<(&str, Vec<(&str, String)>)> = panel
        .sections
        .iter()
        .zip(values)
        .map(|(section, vals)| {
            let fields = section
                .fields
                .iter()
                .zip(vals)
                .map(|(field, val)| {
                    let said = if field.choice {
                        field
                            .options
                            .iter()
                            .find(|o| o.value == val.as_str())
                            .map(|o| o.prompt.clone())
                            .unwrap_or_default()
                    } else {
                        val.clone()
                    };
                    (field.label, said)
                })
                .collect();
            (section.heading, fields)
        })
        .collect();
    joblog_panel::ai_prompt(&sections)
}

fn browse_joblog_fields(panel: &JoblogPanel, values: &mut [Vec<String>], editor: &str) -> Result<(), String> {
    let mut notice: Option<(Tone, String)> = None;
    loop {
        ui::draw_banner(Some("Jobnet joblog · Form fields"));
        if let Some((tone, msg)) = notice.take() {
            ui::notice(tone, &msg);
            println!();
        }
        let mut options: Vec<Choice<Option<(usize, usize)>>> = Vec::new();
        for (si, (section, vals)) in panel.sections.iter().zip(values.iter()).enumerate() {
            for (fi, (field, val)) in section.fields.iter().zip(vals.iter()).enumerate() {
                if field.choose {
                    continue;
                }
                let shown = if field.choice {
                    field
                        .options
                        .iter()
                        .find(|o| o.value == val.as_str())
                        .map_or(val.as_str(), |o| o.text)
                } else {
                    val.as_str()
                };
                options.push(Choice::new(
                    Some((si, fi)),
                    format!("{} · {}: {}", section.heading, field.label, ui::fit_width(shown, 40)),
                ));
            }
        }
        options.push(Choice::new(None, "← Back to Jobnet joblog"));

        let Some((si, fi)) = (match ui::choose("Select field to copy or edit", &options, Some(0)) {
            Ok(v) => v,
            Err(Abort::Back | Abort::Later) => return Ok(()),
            Err(Abort::Error(err)) => return Err(err),
        }) else {
            return Ok(());
        };
        let field = &panel.sections[si].fields[fi];
        let sub = vec![
            Choice::new(0, "Copy value to clipboard".to_string()),
            Choice::new(
                1,
                if field.multiline {
                    format!("Open in {}…", ui::fit_width(editor, 28))
                } else {
                    "Edit value".to_string()
                },
            ),
            Choice::new(2, "← Back".to_string()),
        ];
        match ui::choose(field.label, &sub, Some(0)) {
            Ok(0) => match ui::copy_to_clipboard(&values[si][fi]) {
                Ok(_) => notice = Some((Tone::Ok, format!("Copied {}.", field.label))),
                Err(err) => notice = Some((Tone::Warn, err)),
            },
            Ok(1) => {
                if field.choice {
                    let opts: Vec<Choice<String>> = field
                        .options
                        .iter()
                        .map(|o| Choice::new(o.value.to_string(), o.text))
                        .collect();
                    if let Ok(v) = ui::choose(field.label, &opts, Some(0)) {
                        values[si][fi] = v;
                    }
                } else if field.multiline {
                    if let Ok(v) = ui::edit_in_editor_with(&values[si][fi], ".txt", Some(editor)) {
                        values[si][fi] = if field.left.is_some() {
                            v.chars().take(joblog::MAX_NOTES).collect()
                        } else {
                            v
                        };
                    }
                } else if let Ok(v) = ui::input(field.label, "", &values[si][fi], true) {
                    values[si][fi] = v;
                }
            }
            _ => {}
        }
    }
}

// ---------------------------------------------------------------------------
// Calls & Notes (Audio Recordings + Local Whisper Transcription)
// ---------------------------------------------------------------------------

async fn recordings_menu(context: &Arc<Context>, match_id: i64, heading: &str) -> Result<(), String> {
    let mut notice: Option<(Tone, String)> = None;
    let home = dirs::home_dir().unwrap_or_else(|| PathBuf::from("."));

    loop {
        let rows = recording_service::of_match(context, match_id)
            .await
            .map_err(|e| e.message)?;

        ui::draw_banner(Some(&format!("Calls & notes · #{match_id} · {heading}")));
        ui::paragraph(
            "Recordings of calls and voice messages about this job, transcribed locally with Whisper.",
            Tone::Muted,
        );
        println!();
        if let Some((tone, msg)) = notice.take() {
            ui::notice(tone, &msg);
            println!();
        }

        if rows.is_empty() {
            ui::notice(Tone::Muted, "No recordings yet.");
        } else {
            let table_rows: Vec<Vec<Cell>> = rows
                .iter()
                .map(|r| {
                    vec![
                        Cell::styled(r.title.clone(), Tone::Bright),
                        Cell::styled(
                            if r.transcribed { "✓ Transcribed" } else { "Needs transcription" },
                            if r.transcribed { Tone::Ok } else { Tone::Warn },
                        ),
                        Cell::plain(ui::fit_width(&r.transcript, 44)),
                    ]
                })
                .collect();
            ui::table(&["Recording", "Status", "Transcript"], &table_rows);
        }
        println!();

        #[derive(Clone, Copy)]
        enum Pick {
            AddBrowse,
            AddPath,
            Open(usize),
            Back,
        }

        let mut options = vec![
            Choice::new(Pick::AddBrowse, "Add a recording (browse)…"),
            Choice::new(Pick::AddPath, "Add a recording (enter path)…"),
        ];
        for (idx, r) in rows.iter().enumerate() {
            options.push(Choice::new(Pick::Open(idx), format!("Open: {}", r.title)));
        }
        options.push(Choice::new(Pick::Back, "← Back to match"));

        match ui::choose("Calls & notes", &options, Some(0)) {
            Ok(Pick::Back) | Err(Abort::Back | Abort::Later) => return Ok(()),
            Ok(Pick::AddBrowse) => match ui::pick_file("Choose audio recording", &home, false) {
                Ok(path) => {
                    let res = ui::spin(
                        "Adding & transcribing recording with Whisper…",
                        Box::pin(context.running.within(recording_service::add_file(context, match_id, &path))),
                    )
                    .await;
                    match res {
                        Ok(_) => notice = Some((Tone::Ok, "Recording added and transcribed.".into())),
                        Err(err) => notice = Some((Tone::Err, err.message)),
                    }
                }
                Err(Abort::Back) => {}
                Err(Abort::Later) => return Ok(()),
                Err(Abort::Error(err)) => return Err(err),
            },
            Ok(Pick::AddPath) => match ui::input("Audio file path", &home.display().to_string(), "", false) {
                Ok(raw) if !raw.trim().is_empty() => {
                    let path = PathBuf::from(raw.trim());
                    let res = ui::spin(
                        "Adding & transcribing recording with Whisper…",
                        Box::pin(context.running.within(recording_service::add_file(context, match_id, &path))),
                    )
                    .await;
                    match res {
                        Ok(_) => notice = Some((Tone::Ok, "Recording added and transcribed.".into())),
                        Err(err) => notice = Some((Tone::Err, err.message)),
                    }
                }
                Ok(_) | Err(Abort::Back) => {}
                Err(Abort::Later) => return Ok(()),
                Err(Abort::Error(err)) => return Err(err),
            },
            Ok(Pick::Open(idx)) => {
                let rec = &rows[idx];
                #[derive(Clone, Copy)]
                enum Sub {
                    Read,
                    Copy,
                    Transcribe,
                    Delete,
                    Back,
                }
                let mut sub = vec![
                    Choice::new(Sub::Read, "Read full transcript"),
                    Choice::new(Sub::Copy, "Copy transcript to clipboard"),
                ];
                if !rec.transcribed {
                    sub.push(Choice::new(Sub::Transcribe, "Transcribe again"));
                }
                sub.push(Choice::new(Sub::Delete, "Delete recording"));
                sub.push(Choice::new(Sub::Back, "← Back"));

                match ui::choose(&rec.title, &sub, Some(0)) {
                    Ok(Sub::Read) => {
                        let _ = ui::pager(&rec.title, &rec.transcript);
                    }
                    Ok(Sub::Copy) => match ui::copy_to_clipboard(&rec.transcript) {
                        Ok(_) => notice = Some((Tone::Ok, "Copied transcript.".into())),
                        Err(err) => notice = Some((Tone::Warn, err)),
                    },
                    Ok(Sub::Transcribe) => {
                        let res = ui::spin(
                            "Transcribing recording…",
                            Box::pin(context.running.within(recording_service::transcribe(context, rec.id))),
                        )
                        .await;
                        match res {
                            Ok(()) => notice = Some((Tone::Ok, "Recording transcribed.".into())),
                            Err(err) => notice = Some((Tone::Err, err.message)),
                        }
                    }
                    Ok(Sub::Delete) => {
                        if matches!(ui::confirm("Delete this recording?", false, "Delete", "Cancel"), Ok(true)) {
                            match recording_service::delete(context, rec.id).await {
                                Ok(()) => notice = Some((Tone::Ok, "Recording deleted.".into())),
                                Err(err) => notice = Some((Tone::Err, err.message)),
                            }
                        }
                    }
                    _ => {}
                }
            }
            Err(Abort::Error(err)) => return Err(err),
        }
    }
}

// ---------------------------------------------------------------------------
// Manual Single & Batch Job Matching (`Match a job`)
// ---------------------------------------------------------------------------

struct QueuedJob {
    label: String,
    job_url: String,
    job_text: String,
}

/// Match one or more job posts against your profile or a custom CV, with ranked batch view.
pub(super) async fn match_new(context: &Arc<Context>) -> Result<Outcome, String> {
    let saved_profile = profile::text_for_user(context.db()).await.ok().flatten();
    let mut use_profile = saved_profile.is_some();
    let mut custom_cv = String::new();
    let mut custom_cv_name = String::new();
    let mut read_cv: Option<ReadCv> = None;
    let mut jobs: Vec<QueuedJob> = Vec::new();
    let mut notice: Option<(Tone, String)> = None;
    let home = dirs::home_dir().unwrap_or_else(|| PathBuf::from("."));

    loop {
        let cv_text = if use_profile {
            saved_profile.as_deref().unwrap_or("")
        } else {
            custom_cv.as_str()
        };

        ui::draw_banner(Some("Match a job"));
        if let Some((tone, msg)) = notice.take() {
            ui::notice(tone, &msg);
            println!();
        }
        let completed_matches = context
            .llm_jobs
            .take_finished_matching(|j| matches!(j.key, JobKey::MatchJobs { .. }));
        if !completed_matches.is_empty() {
            for done in completed_matches {
                ui::notice(finished_notice_tone(&done), &format!("{}: {}", done.title, done.message));
            }
            println!();
        }
        ui::show_bg_jobs(context, None);

        let cv_label = if use_profile && saved_profile.is_some() {
            "Saved profile from setup".to_string()
        } else if !custom_cv.trim().is_empty() {
            let chars = custom_cv.chars().count();
            if custom_cv_name.is_empty() {
                format!("Custom CV ({chars} chars)")
            } else {
                format!("{custom_cv_name} ({chars} chars)")
            }
        } else {
            "No CV selected yet".to_string()
        };
        let mut summary = vec![(
            "CV",
            cv_label,
            if cv_text.trim().is_empty() { Tone::Warn } else { Tone::Ok },
        )];
        summary.push((
            "Job posts",
            if jobs.is_empty() {
                "None added yet".into()
            } else {
                format!("{} queued (max {MAX_JOBS})", jobs.len())
            },
            if jobs.is_empty() { Tone::Muted } else { Tone::Accent },
        ));
        ui::kv_table(&summary);

        if !jobs.is_empty() {
            println!();
            let job_rows: Vec<Vec<Cell>> = jobs
                .iter()
                .enumerate()
                .map(|(i, j)| {
                    vec![
                        Cell::styled(format!("#{}", i + 1), Tone::Accent),
                        Cell::styled(j.label.clone(), Tone::Bright),
                        Cell::plain(format!("{} chars", j.job_text.chars().count())),
                    ]
                })
                .collect();
            ui::table(&["#", "Job post", "Length"], &job_rows);
        }
        println!();

        #[derive(Clone, Copy)]
        enum Pick {
            RunMatch,
            AddUrl,
            AddPaste,
            AddFile,
            RemoveJob,
            UseProfile,
            CvFile,
            CvPaste,
            Back,
        }

        let mut options = Vec::new();
        if !jobs.is_empty() && !cv_text.trim().is_empty() {
            let label = if jobs.len() == 1 {
                "Run match in background →".into()
            } else {
                format!("Match {} jobs in background →", jobs.len())
            };
            options.push(Choice::new(Pick::RunMatch, label));
        }
        if jobs.len() < MAX_JOBS {
            options.push(Choice::new(Pick::AddUrl, "Add job post from URL (fetch)…"));
            options.push(Choice::new(Pick::AddPaste, "Add job post by pasting text…"));
            options.push(Choice::new(Pick::AddFile, "Add job post from file (PDF/text)…"));
        }
        if !jobs.is_empty() {
            options.push(Choice::new(Pick::RemoveJob, "Remove a queued job post…"));
        }
        if saved_profile.is_some() && !use_profile {
            options.push(Choice::new(Pick::UseProfile, "Switch back to saved profile CV"));
        }
        options.push(Choice::new(Pick::CvFile, "Choose another CV file (PDF/text)…"));
        options.push(Choice::new(Pick::CvPaste, "Paste another CV text…"));
        options.push(Choice::new(Pick::Back, "← Back"));

        let action = match ui::choose("Match a job", &options, Some(0)) {
            Ok(a) => a,
            Err(Abort::Back | Abort::Later) => return Ok(Outcome::Back(None)),
            Err(Abort::Error(err)) => return Err(err),
        };

        match action {
            Pick::Back => return Ok(Outcome::Back(None)),
            Pick::UseProfile => {
                use_profile = true;
                read_cv = None;
                notice = Some((Tone::Ok, "Using saved profile.".into()));
            }
            Pick::CvFile => match pick_text_file(context, "Select CV file (PDF or text)", &home).await {
                Ok(Some((name, text))) => {
                    custom_cv = text;
                    custom_cv_name = name;
                    use_profile = false;
                    read_cv = None;
                    notice = Some((Tone::Ok, format!("Loaded CV from {custom_cv_name}.")));
                }
                Ok(None) => {}
                Err(err) => notice = Some((Tone::Err, err)),
            },
            Pick::CvPaste => match ui::write_text("Paste CV text", "Paste your CV here…") {
                Ok(text) if !text.trim().is_empty() => {
                    custom_cv = text;
                    custom_cv_name.clear();
                    use_profile = false;
                    read_cv = None;
                    notice = Some((Tone::Ok, "Loaded pasted CV.".into()));
                }
                Ok(_) | Err(Abort::Back) => {}
                Err(Abort::Later) => return Ok(Outcome::Back(None)),
                Err(Abort::Error(err)) => return Err(err),
            },
            Pick::AddUrl => match ui::input("Job post URL", "https://…", "", false) {
                Ok(url) if !url.trim().is_empty() => {
                    let url = url.trim().to_string();
                    if !match_service::is_link(&url) {
                        notice = Some((Tone::Warn, "Paste a link starting with http:// or https://.".into()));
                        continue;
                    }
                    let fetched = ui::spin(
                        "Fetching job post…",
                        Box::pin(context.running.within(match_service::fetch_job(context, &url))),
                    )
                    .await;
                    match fetched {
                        Ok(page) => {
                            let chars = page.text.chars().count();
                            jobs.push(QueuedJob {
                                label: page.url.clone(),
                                job_url: page.url,
                                job_text: page.text,
                            });
                            notice = Some((Tone::Ok, format!("Fetched job post ({chars} chars).")));
                        }
                        Err(err) => notice = Some((Tone::Err, err.message)),
                    }
                }
                Ok(_) | Err(Abort::Back) => {}
                Err(Abort::Later) => return Ok(Outcome::Back(None)),
                Err(Abort::Error(err)) => return Err(err),
            },
            Pick::AddPaste => match ui::write_text("Paste job post text", "Paste the job description…") {
                Ok(text) if !text.trim().is_empty() => {
                    let first_line = text
                        .lines()
                        .map(str::trim)
                        .find(|l| !l.is_empty())
                        .unwrap_or("Pasted job post");
                    jobs.push(QueuedJob {
                        label: ui::fit_width(first_line, 44),
                        job_url: String::new(),
                        job_text: text,
                    });
                    notice = Some((Tone::Ok, "Added pasted job post.".into()));
                }
                Ok(_) | Err(Abort::Back) => {}
                Err(Abort::Later) => return Ok(Outcome::Back(None)),
                Err(Abort::Error(err)) => return Err(err),
            },
            Pick::AddFile => match pick_text_file(context, "Select job post file (PDF or text)", &home).await {
                Ok(Some((name, text))) => {
                    jobs.push(QueuedJob {
                        label: name.clone(),
                        job_url: String::new(),
                        job_text: text,
                    });
                    notice = Some((Tone::Ok, format!("Added job post from {name}.")));
                }
                Ok(None) => {}
                Err(err) => notice = Some((Tone::Err, err)),
            },
            Pick::RemoveJob => {
                let mut opts: Vec<Choice<Option<usize>>> = jobs
                    .iter()
                    .enumerate()
                    .map(|(i, j)| Choice::new(Some(i), format!("#{}: {}", i + 1, j.label)))
                    .collect();
                opts.push(Choice::new(None, "Cancel"));
                if let Ok(Some(i)) = ui::choose("Remove which job post?", &opts, Some(0)) {
                    jobs.remove(i);
                }
            }
            Pick::RunMatch => {
                if jobs.len() == 1 {
                    let job = jobs.remove(0);
                    notice = Some(start_background_match_single(
                        context,
                        job.label,
                        job.job_text,
                        job.job_url,
                        cv_text.to_string(),
                        read_cv.clone(),
                    ));
                } else {
                    let asks: Vec<JobAsk> = jobs
                        .drain(..)
                        .map(|j| JobAsk {
                            job_text: j.job_text,
                            job_url: j.job_url,
                        })
                        .collect();
                    notice = Some(start_background_match_batch(
                        context,
                        asks,
                        cv_text.to_string(),
                        read_cv.clone(),
                    ));
                }
            }
        }
    }
}

async fn pick_text_file(context: &Context, header: &str, home: &Path) -> Result<Option<(String, String)>, String> {
    let path = match ui::pick_file(header, home, false) {
        Ok(p) => p,
        Err(Abort::Back | Abort::Later) => return Ok(None),
        Err(Abort::Error(err)) => return Err(err),
    };
    let name = path
        .file_name()
        .unwrap_or(path.as_os_str())
        .to_string_lossy()
        .into_owned();
    let bytes = std::fs::read(&path).map_err(|e| format!("Couldn't read {}: {e}", path.display()))?;
    if bytes.len() > match_service::MAX_PDF_BYTES {
        return Err("Choose a PDF or text file under 20 MB.".into());
    }
    let text = if bytes.starts_with(b"%PDF-") {
        ui::spin("Extracting text from PDF…", Box::pin(match_service::read_pdf(context, bytes)))
            .await
            .map_err(|e| e.message)?
    } else {
        String::from_utf8(bytes).map_err(|e| format!("File must be UTF-8 text or PDF: {e}"))?
    };
    Ok(Some((name, text)))
}

/// Choose a match from Shortlist / All (used by Mail draft creation and similar prompts).
pub(super) async fn pick_match_id(context: &Context, header: &str) -> Result<Option<i64>, String> {
    let shortlist = match_service::search_saved_matches(context, Some(SHORTLIST), "", SortOrder::Best, "")
        .await
        .map_err(|e| e.message)?;
    let list = if shortlist.matches.is_empty() {
        match_service::search_saved_matches(context, Some("all"), "", SortOrder::Best, "")
            .await
            .map_err(|e| e.message)?
    } else {
        shortlist
    };
    let mut options: Vec<Choice<Option<i64>>> = list
        .matches
        .iter()
        .map(|row| Choice::new(Some(row.id), format!("#{} · {}% · {}", row.id, row.percent, row.title)))
        .collect();
    options.push(Choice::new(Some(-1), "Enter a match ID manually…"));
    options.push(Choice::new(None, "← Cancel"));

    match ui::choose(header, &options, Some(0)) {
        Ok(Some(-1)) => match ui::input("Match ID", "Numeric ID", "", false) {
            Ok(raw) if !raw.trim().is_empty() => raw
                .trim()
                .parse::<i64>()
                .map(Some)
                .map_err(|_| "Enter a numeric match ID.".to_string()),
            Ok(_) | Err(Abort::Back | Abort::Later) => Ok(None),
            Err(Abort::Error(err)) => Err(err),
        },
        Ok(id) => Ok(id),
        Err(Abort::Back | Abort::Later) => Ok(None),
        Err(Abort::Error(err)) => Err(err),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_list_meta_is_shortlist() {
        let (key, label, _) = list_meta(SHORTLIST);
        assert_eq!(key, SHORTLIST);
        assert_eq!(label, "Shortlist");

        let (fallback_key, fallback_label, _) = list_meta("nonexistent");
        assert_eq!(fallback_key, SHORTLIST);
        assert_eq!(fallback_label, "Shortlist");
    }

    #[test]
    fn renders_word_diffs_clearly() {
        let rendered = render_diff(&[
            Change::Same("Hello ".into()),
            Change::Removed("old ".into()),
            Change::Added("new ".into()),
            Change::Same("world".into()),
        ]);
        assert_eq!(rendered, "Hello [- old  -][+ new  +]world");
    }

    #[test]
    fn formats_verdicts_with_filter_and_alternatives() {
        let sections = vec![Section {
            heading: "Requirements".into(),
            note: String::new(),
            rows: vec![
                VerdictRow {
                    verdict: "met",
                    text: "Rust".into(),
                    reason: "5 years in CV".into(),
                    evidence: "Built Rust services".into(),
                    decided_by: "taxonomy, exact".into(),
                    alternatives: vec![],
                },
                VerdictRow {
                    verdict: "missing",
                    text: "Kubernetes".into(),
                    reason: "Not mentioned".into(),
                    evidence: String::new(),
                    decided_by: "model".into(),
                    alternatives: vec![],
                },
            ],
        }];
        let only_missing = format_verdicts(&sections, "missing");
        assert!(only_missing.contains("[MISSING] Kubernetes"));
        assert!(!only_missing.contains("[MET] Rust"));

        let all = format_verdicts(&sections, "all");
        assert!(all.contains("[MET] Rust"));
        assert!(all.contains("CV evidence: \"Built Rust services\""));
    }

    #[test]
    fn match_tag_for_jobs_lists_active_doc_writes_and_reevals() {
        let jobs = vec![
            llm_jobs::ActiveJob {
                key: JobKey::DocumentWrite {
                    match_id: 42,
                    kind: RESUME,
                },
                label: "Tailored résumé (#42)".into(),
                step: "Tailoring…".into(),
                link: "match/42".into(),
                started_at: 0,
            },
            llm_jobs::ActiveJob {
                key: JobKey::DocumentWrite {
                    match_id: 42,
                    kind: APPLICATION,
                },
                label: "Job application (#42)".into(),
                step: "Writing…".into(),
                link: "match/42".into(),
                started_at: 0,
            },
            llm_jobs::ActiveJob {
                key: JobKey::ReevaluateMatch { match_id: 7 },
                label: "Re-evaluating #7".into(),
                step: "Matching…".into(),
                link: "match/7".into(),
                started_at: 0,
            },
        ];
        assert_eq!(
            match_tag_for_jobs(&jobs, 42),
            vec!["writing résumé…".to_string(), "writing app…".to_string()]
        );
        assert_eq!(match_tag_for_jobs(&jobs, 7), vec!["re-evaluating…".to_string()]);
        assert!(match_tag_for_jobs(&jobs, 99).is_empty());
    }

    #[test]
    fn parse_match_ids_accepts_hashes_commas_spaces_and_deduplicates() {
        assert_eq!(parse_match_ids("#1743, 1744 1745; #1744").unwrap(), vec![1743, 1744, 1745]);
        assert!(parse_match_ids("   ").is_err());
        assert!(parse_match_ids("1744, nope").is_err());
        assert!(parse_match_ids("0").is_err());
    }
}
