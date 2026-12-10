//! Notifications screen (`desktop/notification_drawer.rs` parity):
//! lists newest notifications, marks them read on open, lets user open their target screen
//! or inline web links.

use jobfinder::context::Context;
use jobfinder::matches::dates;
use jobfinder::notifications::{Kind, notification_model};

use super::ui::{self, Abort, Cell, Choice, Tone};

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

        let rows: Vec<Vec<Cell>> = items
            .iter()
            .take(20)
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
        let web_url = extract_url(&item.text);

        #[derive(Clone, Copy)]
        enum Pick {
            OpenTarget,
            OpenWeb,
            ReadFull,
            Back,
        }
        let mut sub = Vec::new();
        if !item.link.trim().is_empty() {
            sub.push(Choice::new(Pick::OpenTarget, format!("Go to {}", item.link)));
        }
        if let Some(url) = &web_url {
            sub.push(Choice::new(
                Pick::OpenWeb,
                format!("Open link in browser ({}) ↗", ui::fit_width(url, 38)),
            ));
        }
        sub.push(Choice::new(Pick::ReadFull, "Read full notification text"));
        sub.push(Choice::new(Pick::Back, "← Back"));

        match ui::choose(&item.title, &sub, Some(0)) {
            Ok(Pick::OpenTarget) => return Ok(Outcome::OpenLink(item.link.clone())),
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

fn extract_url(text: &str) -> Option<String> {
    text.split_whitespace()
        .find(|w| w.starts_with("https://") || w.starts_with("http://"))
        .map(|w| w.trim_end_matches([',', '.', ')', ';']).to_owned())
}
