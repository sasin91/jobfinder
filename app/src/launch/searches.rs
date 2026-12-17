//! Job searches screen: list, create/edit/delete searches, scan now, view found posts,
//! scan timeline & LLM call details, add job URL, retry/dismiss posts, and sign-in browser.

use std::sync::Arc;

use jobfinder::context::Context;
use jobfinder::job_scan::job_scan_model::{FAILED, MATCHED, NOT_A_JOB};
use jobfinder::job_scan::job_search_summary::RunState;
use jobfinder::job_scan::scan_service;
use jobfinder::job_scan::scan_timeline::ScanTimeline;
use jobfinder::job_scan::search_service::{self, SaveError, SearchForm};
use jobfinder::llm_jobs::{self, JobKey, JobOutcome, StartOutcome};
use jobfinder::matches::dates;

use super::shortlist;
use super::ui::{self, Abort, Cell, Choice, Tone};

const MAX_EXCHANGE_CHARS: usize = 12_000;

/// Job searches list hub.
pub(super) async fn run(context: &Arc<Context>) -> Result<Option<String>, String> {
    let mut notice: Option<(Tone, String)> = None;

    loop {
        let list = search_service::searches(context).await.map_err(|e| e.message)?;

        ui::draw_banner(Some("Job searches"));
        if let Some((tone, msg)) = notice.take() {
            ui::notice(tone, &msg);
            println!();
        }
        if let Some(problem) = &list.problem {
            ui::notice(Tone::Warn, problem);
            println!();
        }
        for paused in &list.paused_sites {
            ui::notice(Tone::Warn, paused);
        }
        if !list.paused_sites.is_empty() {
            println!();
        }

        if list.searches.is_empty() {
            ui::notice(Tone::Muted, "No job searches yet. Create one to start scanning.");
        } else {
            let rows: Vec<Vec<Cell>> = list
                .searches
                .iter()
                .map(|s| {
                    let (chip, tone) = match &s.chip {
                        Some(c) if c.class == "warn" => (c.label, Tone::Warn),
                        Some(c) => (c.label, Tone::Muted),
                        None => ("Active", Tone::Ok),
                    };
                    vec![
                        Cell::styled(s.name.clone(), Tone::Bright),
                        Cell::styled(chip, tone),
                        Cell::plain(s.meta.clone()),
                    ]
                })
                .collect();
            ui::table(&["Search", "State", "Details"], &rows);
        }
        println!();

        #[derive(Clone, Copy)]
        enum Pick {
            Open(i64),
            Create,
            ScanNow,
            SignIn,
            Back,
        }

        let mut options = Vec::new();
        for s in &list.searches {
            let suffix = s.chip.as_ref().map(|c| format!(" [{}]", c.label)).unwrap_or_default();
            options.push(Choice::new(Pick::Open(s.id), format!("{}{suffix}", s.name)));
        }
        options.push(Choice::new(Pick::Create, "+ New job search…"));
        if !list.searches.is_empty() {
            options.push(Choice::new(Pick::ScanNow, "Scan now"));
        }
        options.push(Choice::new(
            Pick::SignIn,
            "Sign in to job sites (LinkedIn / Indeed browser)",
        ));
        options.push(Choice::new(Pick::Back, "← Back to dashboard"));

        match ui::choose("Job searches", &options, Some(0)) {
            Ok(Pick::Back) | Err(Abort::Back | Abort::Later) => return Ok(None),
            Ok(Pick::Create) => {
                if let Some((id, msg)) = Box::pin(edit_search(context, 0)).await? {
                    notice = Some((Tone::Ok, msg));
                    if id > 0 {
                        Box::pin(open_search(context, id)).await?;
                    }
                }
            }
            Ok(Pick::Open(id)) => {
                if let Some(msg) = Box::pin(open_search(context, id)).await? {
                    notice = Some((Tone::Ok, msg));
                }
            }
            Ok(Pick::ScanNow) => {
                if let Ok(Some(running)) = scan_service::running_scan(context).await {
                    notice = Some((
                        Tone::Accent,
                        format!("A scan is already running ({}).", running.search_name),
                    ));
                    if running.search_id > 0 {
                        Box::pin(open_search(context, running.search_id)).await?;
                    }
                    continue;
                }
                match scan_service::scan_now(Arc::clone(context)).await {
                    Ok(said) => notice = Some((Tone::Ok, said.to_string())),
                    Err(err) => notice = Some((Tone::Err, err.message)),
                }
            }
            Ok(Pick::SignIn) => match search_service::open_sign_in(context) {
                Ok(msg) => notice = Some((Tone::Ok, msg.to_string())),
                Err(err) => notice = Some((Tone::Err, err.message)),
            },
            Err(Abort::Error(err)) => return Err(err),
        }
    }
}

/// View all new posts discovered during one or more runs of a scan (opened from a scan notification).
pub(super) async fn open_scan_posts(context: &Arc<Context>, run_ids: &[i64]) -> Result<Option<String>, String> {
    let mut show_dismissed = false;
    let mut notice: Option<(Tone, String)> = None;

    loop {
        let page = search_service::scan_posts(context, run_ids, show_dismissed)
            .await
            .map_err(|e| e.message)?;

        let when = page
            .runs
            .iter()
            .filter_map(|r| r.finished_at.or(Some(r.started_at)))
            .max()
            .map(dates::short_moment);
        let subtitle = match when {
            Some(moment) => format!("Scan posts · {moment}"),
            None => "Scan posts".into(),
        };
        ui::draw_banner(Some(&subtitle));

        if let Some((tone, msg)) = notice.take() {
            ui::notice(tone, &msg);
            println!();
        }
        ui::show_bg_jobs(context, None);

        let matched_count = page
            .posts
            .iter()
            .filter(|p| p.card.status == MATCHED)
            .count();
        let failed_count = page
            .posts
            .iter()
            .filter(|p| p.card.status == FAILED || p.card.status == NOT_A_JOB)
            .count();
        let mut summary = format!(
            "{} post(s) across {} search(es) · {matched_count} matched",
            page.posts.len(),
            page.runs.len().max(1)
        );
        if failed_count > 0 {
            summary.push_str(&format!(" · {failed_count} failed/skipped"));
        }
        if !show_dismissed && page.dismissed_count > 0 {
            summary.push_str(&format!(" · {} dismissed hidden", page.dismissed_count));
        }
        ui::paragraph(&summary, Tone::Muted);
        println!();

        if !page.runs.is_empty() && page.runs.len() <= 8 {
            let run_rows: Vec<Vec<Cell>> = page
                .runs
                .iter()
                .map(|r| {
                    let run_posts: Vec<_> = page
                        .posts
                        .iter()
                        .filter(|p| p.search_id == r.job_search_id)
                        .collect();
                    let best = run_posts
                        .iter()
                        .filter_map(|p| p.card.score.as_ref().map(|s| s.percent))
                        .max();
                    let best_cell = match best {
                        Some(pct) => Cell::styled(
                            format!("{pct}%"),
                            if pct >= 70 { Tone::Ok } else { Tone::Accent },
                        ),
                        None if !r.error.is_empty() => Cell::styled("Error", Tone::Warn),
                        None => Cell::styled("—", Tone::Muted),
                    };
                    vec![
                        Cell::styled(r.search_name.clone(), Tone::Bright),
                        Cell::plain(r.posts_found.to_string()),
                        Cell::styled(r.posts_new.to_string(), if r.posts_new > 0 { Tone::Ok } else { Tone::Muted }),
                        best_cell,
                    ]
                })
                .collect();
            ui::table(&["Search", "Found", "New", "Best"], &run_rows);
            println!();
        }

        if page.posts.is_empty() {
            ui::notice(Tone::Muted, "No posts recorded for this scan.");
            println!();
        }

        #[derive(Clone, Copy)]
        enum Pick {
            Post(usize),
            ReevaluateMany,
            ToggleDismissed,
            AllSearches,
            Refresh,
            Back,
        }

        let matched_choices: Vec<Choice<i64>> = page
            .posts
            .iter()
            .filter_map(|item| {
                let mid = item
                    .card
                    .match_link
                    .as_ref()
                    .and_then(|l| l.url.trim_start_matches('/').strip_prefix("match/"))
                    .and_then(|rest| rest.parse::<i64>().ok())?;
                let tag = match &item.card.score {
                    Some(s) => format!("{:>3}%", s.percent),
                    None => item.card.status_name.clone(),
                };
                Some(Choice::new(mid, format!("#{mid} · [{tag}] {}", item.card.heading)))
            })
            .collect();

        let show_search_name = page.runs.len() > 1;
        let mut options = Vec::new();
        for (idx, item) in page.posts.iter().enumerate() {
            let post = &item.card;
            let tag = match &post.score {
                Some(s) => format!("{:>3}%", s.percent),
                None => post.status_name.clone(),
            };
            let mut label = format!("[{tag}] {}", post.heading);
            if let Some(first_meta) = post.meta.split(" · ").next()
                && !first_meta.is_empty()
                && !first_meta.starts_with("found ")
            {
                label.push_str(&format!(" · {first_meta}"));
            }
            if show_search_name {
                label.push_str(&format!("  ({})", item.search_name));
            }
            if !post.disqualifier.is_empty() {
                label.push_str(&format!(" · {}", post.disqualifier));
            }
            if !post.error.is_empty() {
                label.push_str(&format!(" · {}", post.error));
            }
            options.push(Choice::new(Pick::Post(idx), label));
        }
        if !matched_choices.is_empty() {
            options.push(Choice::new(
                Pick::ReevaluateMany,
                format!("Re-evaluate multiple posts ({} matched)…", matched_choices.len()),
            ));
        }
        if page.dismissed_count > 0 || show_dismissed {
            options.push(Choice::new(
                Pick::ToggleDismissed,
                if show_dismissed {
                    "Hide dismissed posts".to_string()
                } else {
                    format!("Show dismissed posts ({})", page.dismissed_count)
                },
            ));
        }
        options.push(Choice::new(Pick::AllSearches, "Open Job searches"));
        options.push(Choice::new(Pick::Refresh, "Refresh"));
        options.push(Choice::new(Pick::Back, "← Back to dashboard"));

        let header = if page.posts.is_empty() {
            "Scan posts".to_string()
        } else {
            format!("New posts ({})", page.posts.len())
        };
        match ui::choose(&header, &options, Some(0)) {
            Ok(Pick::Back) | Err(Abort::Back | Abort::Later) => return Ok(None),
            Ok(Pick::Refresh) => {}
            Ok(Pick::ReevaluateMany) => {
                match ui::choose_many("Select scan posts to re-evaluate", &matched_choices, &[]) {
                    Ok(ids) if !ids.is_empty() => {
                        notice = Some(shortlist::start_background_reevaluate_many(context, ids));
                    }
                    Ok(_) | Err(Abort::Back) => {}
                    Err(Abort::Later) => return Ok(None),
                    Err(Abort::Error(err)) => return Err(err),
                }
            }
            Ok(Pick::ToggleDismissed) => show_dismissed = !show_dismissed,
            Ok(Pick::AllSearches) => return Box::pin(run(context)).await,
            Ok(Pick::Post(idx)) => {
                let item = &page.posts[idx];
                let post = &item.card;
                #[derive(Clone, Copy)]
                enum Sub {
                    OpenMatch,
                    OpenUrl,
                    Retry,
                    Dismiss,
                    OpenSearch,
                    Back,
                }
                let match_id = post
                    .match_link
                    .as_ref()
                    .and_then(|l| l.url.trim_start_matches('/').strip_prefix("match/"))
                    .and_then(|rest| rest.parse::<i64>().ok());

                ui::draw_banner(Some(&post.heading));
                let mut info = vec![format!("Search: {}", item.search_name)];
                if let Some(score) = &post.score {
                    info.push(format!("Score: {}% ({})", score.percent, score.tag));
                } else {
                    info.push(format!("Status: {}", post.status_name));
                }
                if !post.meta.is_empty() {
                    info.push(post.meta.clone());
                }
                if !post.disqualifier.is_empty() {
                    info.push(post.disqualifier.clone());
                }
                if !post.error.is_empty() {
                    info.push(format!("Error: {}", post.error));
                }
                ui::card(None, &info, Tone::Normal);
                println!();

                let mut sub = Vec::new();
                if let Some(mid) = match_id {
                    let label = post
                        .match_link
                        .as_ref()
                        .map(|l| format!("{} (#{mid})", l.label))
                        .unwrap_or_else(|| format!("Open match (#{mid})"));
                    sub.push(Choice::new(Sub::OpenMatch, label));
                }
                if !post.url.is_empty() {
                    sub.push(Choice::new(Sub::OpenUrl, "Open job post in browser ↗"));
                }
                if post.can_retry {
                    sub.push(Choice::new(Sub::Retry, "Try matching again"));
                }
                sub.push(Choice::new(Sub::Dismiss, post.dismiss_label));
                sub.push(Choice::new(
                    Sub::OpenSearch,
                    format!("Open search ({})", item.search_name),
                ));
                sub.push(Choice::new(Sub::Back, "← Back to scan posts"));

                match ui::choose(&post.heading, &sub, Some(0)) {
                    Ok(Sub::OpenMatch) => {
                        if let Some(mid) = match_id {
                            let _ = Box::pin(shortlist::open_match(context, mid)).await?;
                        }
                    }
                    Ok(Sub::OpenUrl) => match ui::open_in_browser(&post.url) {
                        Ok(()) => notice = Some((Tone::Ok, "Opened job post in browser.".into())),
                        Err(err) => notice = Some((Tone::Warn, err)),
                    },
                    Ok(Sub::Retry) => match scan_service::retry(Arc::clone(context), post.id).await {
                        Ok((_, said)) => notice = Some((Tone::Ok, said.to_string())),
                        Err(err) => notice = Some((Tone::Err, err.message)),
                    },
                    Ok(Sub::Dismiss) => {
                        let undo = post.dismiss_undo == "1";
                        match search_service::dismiss(context, post.id, undo).await {
                            Ok(_) => {
                                notice = Some((
                                    Tone::Ok,
                                    if undo { "Post restored." } else { "Post dismissed." }.into(),
                                ))
                            }
                            Err(err) => notice = Some((Tone::Err, err.message)),
                        }
                    }
                    Ok(Sub::OpenSearch) => {
                        let _ = Box::pin(open_search(context, item.search_id)).await?;
                    }
                    _ => {}
                }
            }
            Err(Abort::Error(err)) => return Err(err),
        }
    }
}

/// Detail screen for a single job search: status, found posts, timeline, add URL, edit.
pub(super) async fn open_search(context: &Arc<Context>, id: i64) -> Result<Option<String>, String> {
    let mut show_dismissed = false;
    let mut after_stack: Vec<String> = vec![String::new()];
    let mut notice: Option<(Tone, String)> = None;

    loop {
        let after = after_stack.last().cloned().unwrap_or_default();
        let page = search_service::search_page(context, id, show_dismissed, &after)
            .await
            .map_err(|e| e.message)?;

        ui::draw_banner(Some(&format!("Job search · {}", page.search.name)));
        if let Some((tone, msg)) = notice.take() {
            ui::notice(tone, &msg);
            println!();
        }
        let completed_posts = context.llm_jobs.take_finished_matching(|j| {
            matches!(j.key, JobKey::AddSearchPost { search_id, .. } if search_id == id)
        });
        if !completed_posts.is_empty() {
            for done in completed_posts {
                ui::notice(
                    if done.ok { Tone::Ok } else { Tone::Err },
                    &format!("{}: {}", done.title, done.message),
                );
            }
            println!();
        }
        ui::show_bg_jobs(context, None);
        if !page.search.active {
            ui::notice(Tone::Muted, "This search is turned off (inactive).");
        }
        if !page.search.paused_reason.is_empty() {
            ui::notice(Tone::Warn, &page.search.paused_reason);
        }
        if let Some(problem) = &page.problem {
            ui::notice(Tone::Warn, problem);
        }

        let mut kv = vec![("Search", page.summary.line.clone(), Tone::Bright)];
        if let Some(last) = &page.summary.last_scan {
            let tone = match last.state {
                RunState::Running => Tone::Accent,
                RunState::Error => Tone::Err,
                RunState::Done => Tone::Ok,
            };
            kv.push(("Last scan", format!("{}: {}", last.when, last.text), tone));
            if !last.usage.is_empty() {
                kv.push(("Usage", last.usage.clone(), Tone::Muted));
            }
        }
        ui::kv_table(&kv);
        println!();

        if page.posts.is_empty() {
            ui::notice(Tone::Muted, "No posts found yet for this search.");
        } else {
            let rows: Vec<Vec<Cell>> = page
                .posts
                .iter()
                .map(|post| {
                    let (score, tone) = match &post.score {
                        Some(s) => (
                            format!("{}% {}", s.percent, s.tag),
                            if s.percent >= 70 { Tone::Ok } else { Tone::Accent },
                        ),
                        None => (
                            post.status_name.clone(),
                            if post.error.is_empty() { Tone::Muted } else { Tone::Warn },
                        ),
                    };
                    let mut detail = post.meta.clone();
                    if !post.disqualifier.is_empty() {
                        detail.push_str(&format!(" · {}", post.disqualifier));
                    }
                    if !post.error.is_empty() {
                        detail.push_str(&format!(" · {}", post.error));
                    }
                    vec![
                        Cell::styled(score, tone),
                        Cell::styled(post.heading.clone(), Tone::Bright),
                        Cell::plain(detail),
                    ]
                })
                .collect();
            ui::table(&["Score / Status", "Post", "Details"], &rows);
        }
        println!();

        #[derive(Clone)]
        enum Pick {
            Post(usize),
            NextPage(String),
            PrevPage,
            ReevaluateMany,
            ScanNow,
            AddPost,
            Timeline,
            ToggleDismissed,
            Edit,
            Refresh,
            Back,
        }

        let matched_choices: Vec<Choice<i64>> = page
            .posts
            .iter()
            .filter_map(|post| {
                let mid = post
                    .match_link
                    .as_ref()
                    .and_then(|l| l.url.trim_start_matches('/').strip_prefix("match/"))
                    .and_then(|rest| rest.parse::<i64>().ok())?;
                let tag = match &post.score {
                    Some(s) => format!("{:>3}%", s.percent),
                    None => post.status_name.clone(),
                };
                Some(Choice::new(mid, format!("#{mid} · [{tag}] {}", post.heading)))
            })
            .collect();

        let mut options = Vec::new();
        for (idx, post) in page.posts.iter().enumerate() {
            let tag = match &post.score {
                Some(s) => format!("{}%", s.percent),
                None => post.status_name.clone(),
            };
            options.push(Choice::new(
                Pick::Post(idx),
                format!("[{tag}] {}", ui::fit_width(&post.heading, 54)),
            ));
        }
        if let Some(next) = page.next_after.clone() {
            options.push(Choice::new(Pick::NextPage(next), "Next page →"));
        }
        if after_stack.len() > 1 {
            options.push(Choice::new(Pick::PrevPage, "← Previous page"));
        }
        if !matched_choices.is_empty() {
            options.push(Choice::new(
                Pick::ReevaluateMany,
                format!("Re-evaluate multiple posts ({} matched)…", matched_choices.len()),
            ));
        }
        if page.search.active && !page.scan_running {
            options.push(Choice::new(Pick::ScanNow, "Scan now"));
        }
        options.push(Choice::new(Pick::AddPost, "Add a job post URL to this search…"));
        if !page.timeline.is_empty() {
            options.push(Choice::new(Pick::Timeline, "Last scan timeline & model call details…"));
        }
        options.push(Choice::new(
            Pick::ToggleDismissed,
            if show_dismissed {
                "Hide dismissed posts"
            } else {
                "Show dismissed posts"
            },
        ));
        options.push(Choice::new(Pick::Edit, "Edit or delete this search…"));
        options.push(Choice::new(Pick::Refresh, "Refresh"));
        options.push(Choice::new(Pick::Back, "← Back to Job searches"));

        match ui::choose(&page.search.name, &options, Some(0)) {
            Ok(Pick::Back) | Err(Abort::Back | Abort::Later) => return Ok(None),
            Ok(Pick::Refresh) => {}
            Ok(Pick::NextPage(next)) => after_stack.push(next),
            Ok(Pick::PrevPage) => {
                if after_stack.len() > 1 {
                    after_stack.pop();
                }
            }
            Ok(Pick::ReevaluateMany) => {
                match ui::choose_many("Select posts to re-evaluate", &matched_choices, &[]) {
                    Ok(ids) if !ids.is_empty() => {
                        notice = Some(shortlist::start_background_reevaluate_many(context, ids));
                    }
                    Ok(_) | Err(Abort::Back) => {}
                    Err(Abort::Later) => return Ok(None),
                    Err(Abort::Error(err)) => return Err(err),
                }
            }
            Ok(Pick::ToggleDismissed) => {
                show_dismissed = !show_dismissed;
                after_stack.truncate(1);
            }
            Ok(Pick::ScanNow) => match scan_service::scan_now(Arc::clone(context)).await {
                Ok(said) => notice = Some((Tone::Ok, said.to_string())),
                Err(err) => notice = Some((Tone::Err, err.message)),
            },
            Ok(Pick::AddPost) => match ui::input("Job post URL", "https://…", "", false) {
                Ok(url) if !url.trim().is_empty() => {
                    let trimmed = url.trim().to_string();
                    let start = llm_jobs::spawn(
                        context,
                        JobKey::AddSearchPost {
                            search_id: id,
                            url: trimmed.clone(),
                        },
                        format!("Matching post ({})", ui::fit_width(&trimmed, 26)),
                        "Fetching and matching job post…",
                        "job_scan",
                        "Adding job post failed",
                        move |ctx, _say| async move {
                            let said = scan_service::add_post(Arc::clone(&ctx), id, &trimmed)
                                .await
                                .map_err(|err| err.message)?;
                            Ok(JobOutcome::simple("Job post matched", said))
                        },
                    );
                    notice = Some(match start {
                        StartOutcome::Started => (
                            Tone::Accent,
                            "⟳ Adding and matching job post in background. You'll be notified when done.".into(),
                        ),
                        StartOutcome::AlreadyRunning(step) => {
                            (Tone::Accent, format!("That job post is already being matched ({step})."))
                        }
                    });
                }
                Ok(_) | Err(Abort::Back) => {}
                Err(Abort::Later) => return Ok(None),
                Err(Abort::Error(err)) => return Err(err),
            },
            Ok(Pick::Timeline) => {
                browse_timeline(context, &page.search.name, &page.timeline).await?;
            }
            Ok(Pick::Edit) => match Box::pin(edit_search(context, id)).await? {
                Some((0, msg)) => return Ok(Some(msg)),
                Some((_, msg)) => notice = Some((Tone::Ok, msg)),
                None => {}
            },
            Ok(Pick::Post(idx)) => {
                let post = &page.posts[idx];
                #[derive(Clone, Copy)]
                enum Sub {
                    OpenMatch,
                    OpenUrl,
                    Retry,
                    Dismiss,
                    Back,
                }
                let match_id = post
                    .match_link
                    .as_ref()
                    .and_then(|l| l.url.trim_start_matches('/').strip_prefix("match/"))
                    .and_then(|rest| rest.parse::<i64>().ok());

                let mut sub = Vec::new();
                if let Some(mid) = match_id {
                    sub.push(Choice::new(Sub::OpenMatch, format!("Open match (#{mid})")));
                }
                if !post.url.is_empty() {
                    sub.push(Choice::new(Sub::OpenUrl, "Open job post in browser ↗"));
                }
                if post.can_retry {
                    sub.push(Choice::new(Sub::Retry, "Try matching again"));
                }
                sub.push(Choice::new(Sub::Dismiss, post.dismiss_label));
                sub.push(Choice::new(Sub::Back, "← Back"));

                match ui::choose(&post.heading, &sub, Some(0)) {
                    Ok(Sub::OpenMatch) => {
                        if let Some(mid) = match_id {
                            let _ = Box::pin(shortlist::open_match(context, mid)).await?;
                        }
                    }
                    Ok(Sub::OpenUrl) => match ui::open_in_browser(&post.url) {
                        Ok(()) => notice = Some((Tone::Ok, "Opened job post in browser.".into())),
                        Err(err) => notice = Some((Tone::Warn, err)),
                    },
                    Ok(Sub::Retry) => match scan_service::retry(Arc::clone(context), post.id).await {
                        Ok((_, said)) => notice = Some((Tone::Ok, said.to_string())),
                        Err(err) => notice = Some((Tone::Err, err.message)),
                    },
                    Ok(Sub::Dismiss) => {
                        let undo = post.dismiss_undo == "1";
                        match search_service::dismiss(context, post.id, undo).await {
                            Ok(_) => {
                                notice = Some((
                                    Tone::Ok,
                                    if undo { "Post restored." } else { "Post dismissed." }.into(),
                                ))
                            }
                            Err(err) => notice = Some((Tone::Err, err.message)),
                        }
                    }
                    _ => {}
                }
            }
            Err(Abort::Error(err)) => return Err(err),
        }
    }
}

async fn browse_timeline(context: &Context, name: &str, timeline: &ScanTimeline) -> Result<(), String> {
    loop {
        ui::draw_banner(Some(&format!("Scan timeline · {name}")));

        let mut summary = String::new();
        let mut model_steps: Vec<(i64, String)> = Vec::new();

        for step in &timeline.steps {
            let mark = if step.failed { "✕" } else { "●" };
            summary.push_str(&format!("{mark} {} ({})  {}\n", step.at, step.took, step.text));
            if step.asked_model {
                model_steps.push((step.id, format!("{} · {}", step.at, step.text)));
            }
        }
        for post in &timeline.posts {
            summary.push_str(&format!("\n## {}\n", post.heading));
            for step in &post.steps {
                let mark = if step.failed { "✕" } else { "●" };
                summary.push_str(&format!("  {mark} {} ({})  {}\n", step.at, step.took, step.text));
                if step.asked_model {
                    model_steps.push((step.id, format!("{} · {} · {}", step.at, post.heading, step.text)));
                }
            }
        }

        let preview_lines: Vec<String> = summary.lines().take(18).map(ToOwned::to_owned).collect();
        ui::card(Some("Last scan, step by step"), &preview_lines, Tone::Normal);
        println!();

        #[derive(Clone, Copy)]
        enum Pick {
            ViewFull,
            Step(i64),
            Back,
        }
        let mut options = vec![Choice::new(Pick::ViewFull, "View full timeline in pager")];
        for (step_id, label) in &model_steps {
            options.push(Choice::new(
                Pick::Step(*step_id),
                format!("Call details: {}", ui::fit_width(label, 52)),
            ));
        }
        options.push(Choice::new(Pick::Back, "← Back to search"));

        match ui::choose("Scan timeline", &options, Some(0)) {
            Ok(Pick::Back) | Err(Abort::Back | Abort::Later) => return Ok(()),
            Ok(Pick::ViewFull) => {
                let _ = ui::pager(&format!("Scan timeline · {name}"), &summary);
            }
            Ok(Pick::Step(step_id)) => match search_service::step_exchange(context, step_id).await {
                Ok(ex) => {
                    let asked: String = ex.asked.chars().take(MAX_EXCHANGE_CHARS).collect();
                    let answered: String = ex.answered.chars().take(MAX_EXCHANGE_CHARS).collect();
                    let body = format!(
                        "=== PROMPT / REQUEST ===\n{asked}\n\n=== RESPONSE ===\n{answered}"
                    );
                    let _ = ui::pager("Model call details", &body);
                }
                Err(err) => {
                    ui::notice(Tone::Err, &err.message);
                    let _ = ui::pause("Press Enter to continue");
                }
            },
            Err(Abort::Error(err)) => return Err(err),
        }
    }
}

/// Create (`id == 0`) or edit (`id > 0`) a job search. Returns `Some((saved_id_or_0_if_deleted, message))`.
pub(super) async fn edit_search(context: &Context, id: i64) -> Result<Option<(i64, String)>, String> {
    let mut form = if id > 0 {
        let existing = search_service::search(context, id).await.map_err(|e| e.message)?;
        SearchForm::of(&existing)
    } else {
        SearchForm::new_search()
    };
    let has_profile = search_service::has_profile(context).await.unwrap_or(false);
    let mut errors: Vec<String> = Vec::new();

    loop {
        let heading = if id > 0 { "Edit job search" } else { "New job search" };
        ui::draw_banner(Some(heading));
        if !has_profile {
            ui::notice(
                Tone::Warn,
                "No CV profile imported yet. Import your CV in Setup so scans can match posts.",
            );
            println!();
        }
        for err in &errors {
            ui::notice(Tone::Err, err);
        }
        if !errors.is_empty() {
            println!();
            errors.clear();
        }

        let auto_write_top = scan_service::auto_write_top(context.db())
            .await
            .unwrap_or(scan_service::DEFAULT_AUTO_WRITE_TOP);
        let kv = vec![
            ("Name", if form.name.is_empty() { "(required)".into() } else { form.name.clone() }, Tone::Bright),
            ("Keywords", if form.keywords.is_empty() { "(required)".into() } else { form.keywords.clone() }, Tone::Normal),
            ("Location", if form.location.is_empty() { "Anywhere".into() } else { form.location.clone() }, Tone::Normal),
            ("Remote jobs", if form.remote_ok == "1" { "Yes".into() } else { "No".into() }, Tone::Normal),
            ("Sites to skip", if form.skipped_sites.trim().is_empty() { "None".into() } else { form.skipped_sites.lines().collect::<Vec<_>>().join(", ") }, Tone::Muted),
            (
                "Auto-write from",
                if form.tailor_from_score == "101" {
                    "Manual only (101)".into()
                } else if auto_write_top == 0 {
                    format!("{}% (top limit is 0 in Settings)", form.tailor_from_score)
                } else {
                    format!("{}% (top {} per scan)", form.tailor_from_score, auto_write_top)
                },
                Tone::Normal,
            ),
            ("Active", if form.active == "1" { "Yes (scanned)".into() } else { "Off".into() }, if form.active == "1" { Tone::Ok } else { Tone::Muted }),
        ];
        ui::kv_table(&kv);
        println!();

        #[derive(Clone, Copy)]
        enum Pick {
            Save,
            EditAll,
            Name,
            Keywords,
            Location,
            Remote,
            Skipped,
            Tailor,
            Active,
            Delete,
            Cancel,
        }

        let mut options = vec![
            Choice::new(Pick::Save, "Save job search"),
            Choice::new(Pick::EditAll, "Edit all fields in sequence…"),
            Choice::new(Pick::Name, "Edit name…"),
            Choice::new(Pick::Keywords, "Edit keywords…"),
            Choice::new(Pick::Location, "Edit location…"),
            Choice::new(
                Pick::Remote,
                if form.remote_ok == "1" {
                    "Remote jobs: Yes (toggle to No)"
                } else {
                    "Remote jobs: No (toggle to Yes)"
                },
            ),
            Choice::new(Pick::Skipped, "Edit sites to skip…"),
            Choice::new(Pick::Tailor, "Edit auto-write score threshold (0–100, or 101 manual)…"),
            Choice::new(
                Pick::Active,
                if form.active == "1" {
                    "Scan this search: Active (toggle to Off)"
                } else {
                    "Scan this search: Off (toggle to Active)"
                },
            ),
        ];
        if id > 0 {
            options.push(Choice::new(Pick::Delete, "Delete this job search"));
        }
        options.push(Choice::new(Pick::Cancel, "← Cancel"));

        let default_idx = if id == 0 && form.name.is_empty() { 1 } else { 0 };
        match ui::choose(heading, &options, Some(default_idx)) {
            Ok(Pick::Cancel) | Err(Abort::Back | Abort::Later) => return Ok(None),
            Ok(Pick::Name) => {
                if let Ok(v) = ui::input("Search name", "e.g. Backend developer", &form.name, false) {
                    form.name = v;
                }
            }
            Ok(Pick::Keywords) => {
                if let Ok(v) = ui::input("Keywords", "Comma-separated titles or skills", &form.keywords, false) {
                    form.keywords = v;
                }
            }
            Ok(Pick::Location) => {
                if let Ok(v) = ui::input("Location", "City or region (optional)", &form.location, true) {
                    form.location = v;
                }
            }
            Ok(Pick::Remote) => {
                form.remote_ok = if form.remote_ok == "1" { "" } else { "1" }.into();
            }
            Ok(Pick::Skipped) => {
                if let Ok(v) = ui::write_text_initial(
                    "Sites to skip (one domain per line)",
                    "e.g. indeed.com",
                    &form.skipped_sites,
                ) {
                    form.skipped_sites = v;
                }
            }
            Ok(Pick::Tailor) => {
                if let Ok(v) = ui::input(
                    "Auto-write score threshold",
                    "0–100, or 101 for manual only",
                    &form.tailor_from_score,
                    false,
                ) {
                    form.tailor_from_score = v;
                }
            }
            Ok(Pick::Active) => {
                form.active = if form.active == "1" { "" } else { "1" }.into();
            }
            Ok(Pick::EditAll) => {
                let Ok(name) = ui::input("Search name", "e.g. Backend developer", &form.name, false) else {
                    continue;
                };
                let Ok(keywords) = ui::input("Keywords", "Comma-separated titles or skills", &form.keywords, false) else {
                    continue;
                };
                let Ok(location) = ui::input("Location", "City or region (optional)", &form.location, true) else {
                    continue;
                };
                let Ok(remote) = ui::confirm("Include remote jobs?", form.remote_ok == "1", "Yes", "No") else {
                    continue;
                };
                let Ok(tailor) = ui::input(
                    "Auto-write score threshold",
                    "0–100, or 101 for manual only",
                    &form.tailor_from_score,
                    false,
                ) else {
                    continue;
                };
                let Ok(active) = ui::confirm("Scan this search automatically?", form.active == "1", "Active", "Off")
                else {
                    continue;
                };
                form.name = name;
                form.keywords = keywords;
                form.location = location;
                form.remote_ok = if remote { "1" } else { "" }.into();
                form.tailor_from_score = tailor;
                form.active = if active { "1" } else { "" }.into();
            }
            Ok(Pick::Save) => match search_service::save(context, id, &form).await {
                Ok((saved_id, msg)) => return Ok(Some((saved_id, msg.to_string()))),
                Err(SaveError::Invalid(errs)) => errors = errs,
                Err(SaveError::Failed(err)) => return Err(err.message),
            },
            Ok(Pick::Delete) => {
                if matches!(
                    ui::confirm("Delete this job search and its found posts?", false, "Delete search", "Cancel"),
                    Ok(true)
                ) {
                    match search_service::delete(context, id).await {
                        Ok(msg) => return Ok(Some((0, msg.to_string()))),
                        Err(err) => errors = vec![err.message],
                    }
                }
            }
            Err(Abort::Error(err)) => return Err(err),
        }
    }
}
