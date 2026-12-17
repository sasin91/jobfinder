//! Notifications screen:
//! lists newest notifications, marks them read on open, lets user open their target screen
//! or inline web links.

use jobfinder::context::Context;
use jobfinder::job_scan::job_scan_model;
use jobfinder::matches::dates;
use jobfinder::notifications::{Kind, notification_model::{self, Notification}};

use super::ui::{self, Abort, Cell, Choice, Layout, Tone};

/// Outcome of the Notifications screen: either back or navigate to a JobFinder deep-link.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum Outcome {
    Back,
    OpenLink(String),
}

fn kind_tone(kind: Option<Kind>) -> Tone {
    match kind {
        Some(Kind::GoodMatch | Kind::ScanFinished | Kind::ApplicationReply | Kind::GenerationDone) => Tone::Ok,
        Some(Kind::ScanFailed | Kind::JobsClosed | Kind::FollowUp | Kind::GenerationFailed) => Tone::Warn,
        Some(Kind::CompanyChanged) | None => Tone::Accent,
    }
}

pub(super) async fn run(context: &Context) -> Result<Outcome, String> {
    let items = notification_model::newest(context.db())
        .await
        .map_err(|e| e.to_string())?;
    let unread_ids: Vec<i64> = items.iter().filter(|n| !n.read).map(|n| n.id).collect();
    if let Some(first) = items.first() {
        let now = chrono::Utc::now().timestamp();
        let _ = notification_model::mark_read(context.db(), first.id, now).await;
    }

    let mut notice: Option<(Tone, String)> = None;
    loop {
        ui::draw_banner(Some("Notifications"));
        if let Some((tone, msg)) = notice.take() {
            ui::notice(tone, &msg);
            println!();
        }
        if items.is_empty() {
            ui::notice(
                Tone::Muted,
                &format!(
                    "No notifications yet. Notifications are kept for {} days.",
                    notification_model::KEEP_DAYS
                ),
            );
            let _ = ui::pause("Press Enter to return");
            return Ok(Outcome::Back);
        }

        let layout = Layout::measure();
        let table_limit = (usize::from(layout.rows).saturating_sub(18) / 2).clamp(4, 15);
        let rows: Vec<Vec<Cell>> = items
            .iter()
            .take(table_limit)
            .map(|n| {
                let marker = if unread_ids.contains(&n.id) { "●" } else { "·" };
                vec![
                    Cell::styled(marker, kind_tone(n.kind)),
                    Cell::styled(dates::short_moment(n.created_at), Tone::Muted),
                    Cell::styled(n.title.clone(), Tone::Bright),
                    Cell::plain(ui::fit_width(&n.text, 44)),
                ]
            })
            .collect();
        ui::table(&["", "When", "Title", "Details"], &rows);
        println!();

        let mut options: Vec<Choice<Option<usize>>> = items
            .iter()
            .enumerate()
            .map(|(i, n)| {
                let dot = if unread_ids.contains(&n.id) { "● " } else { "  " };
                Choice::new(
                    Some(i),
                    format!("{dot}{} · {}", dates::short_moment(n.created_at), n.title),
                )
            })
            .collect();
        options.push(Choice::new(None, "← Back to dashboard"));

        let Some(idx) = (match ui::choose("Open a notification", &options, Some(0)) {
            Ok(v) => v,
            Err(Abort::Back | Abort::Later) => return Ok(Outcome::Back),
            Err(Abort::Error(err)) => return Err(err),
        }) else {
            return Ok(Outcome::Back);
        };

        let item = &items[idx];
        let prev_scan_at = items[idx + 1..]
            .iter()
            .find(|n| matches!(n.kind, Some(Kind::ScanFinished | Kind::ScanFailed)))
            .map(|n| n.created_at);
        let target_link = resolve_target_link(context, item, prev_scan_at).await;
        let web_url = extract_url(&item.text);

        ui::draw_banner(Some(&item.title));
        let card_lines: Vec<String> = if item.text.trim().is_empty() {
            vec!["(No additional details)".into()]
        } else {
            item.text.lines().map(ToOwned::to_owned).collect()
        };
        ui::card(Some(&dates::short_moment(item.created_at)), &card_lines, kind_tone(item.kind));
        println!();

        #[derive(Clone, Copy)]
        enum Pick {
            OpenTarget,
            OpenWeb,
            ReadFull,
            Back,
        }
        let mut sub = Vec::new();
        if !target_link.trim().is_empty() {
            sub.push(Choice::new(Pick::OpenTarget, link_label(item, &target_link)));
        }
        if let Some(url) = &web_url {
            sub.push(Choice::new(
                Pick::OpenWeb,
                format!("Open link in browser ({}) ↗", ui::fit_width(url, 38)),
            ));
        }
        sub.push(Choice::new(Pick::ReadFull, "Read full notification text in pager"));
        sub.push(Choice::new(Pick::Back, "← Back to notifications"));

        match ui::choose("Action", &sub, Some(0)) {
            Ok(Pick::OpenTarget) => return Ok(Outcome::OpenLink(target_link)),
            Ok(Pick::OpenWeb) => {
                if let Some(url) = web_url {
                    match ui::open_in_browser(&url) {
                        Ok(()) => notice = Some((Tone::Ok, "Opened link in browser.".into())),
                        Err(err) => notice = Some((Tone::Warn, err)),
                    }
                }
            }
            Ok(Pick::ReadFull) => {
                let body = format!(
                    "{}\n{}\n\n{}",
                    item.title,
                    dates::short_moment(item.created_at),
                    item.text
                );
                let _ = ui::pager(&item.title, &body);
            }
            _ => {}
        }
    }
}

async fn resolve_target_link(context: &Context, item: &Notification, prev_scan_at: Option<i64>) -> String {
    let trimmed = item.link.trim().trim_start_matches('/');
    if item.kind == Some(Kind::ScanFinished)
        && trimmed == "job_scan"
        && !item.title.contains("nothing new")
        && let Ok(run_ids) = job_scan_model::run_ids_around(context.db(), item.created_at, prev_scan_at).await
        && !run_ids.is_empty()
    {
        let ids = run_ids
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>()
            .join(",");
        return format!("job_scan/posts?runs={ids}");
    }
    item.link.clone()
}

fn link_label(item: &Notification, target_link: &str) -> String {
    let trimmed = target_link.trim().trim_start_matches('/');
    let page = trimmed.split(['?', '#']).next().unwrap_or(trimmed);
    match page {
        "job_scan/posts" => {
            if let Some(rest) = item.title.strip_prefix("Job scan: ")
                && rest.contains("new post")
            {
                format!("View {rest}")
            } else {
                "View new posts from this scan".into()
            }
        }
        "job_scan" => "View Job searches".into(),
        "" | "match" | "match/shortlist" => "View Shortlist".into(),
        p if p.starts_with("match/") => "Open match".into(),
        "companies" => "View Companies".into(),
        p if p.starts_with("companies/") => "Open company".into(),
        "account" => "Open Language models".into(),
        "writing" => "Open Writing & profile".into(),
        _ => format!("Go to {target_link}"),
    }
}

fn extract_url(text: &str) -> Option<String> {
    text.split_whitespace()
        .find(|w| w.starts_with("https://") || w.starts_with("http://"))
        .map(|w| w.trim_end_matches([',', '.', ')', ';']).to_owned())
}
