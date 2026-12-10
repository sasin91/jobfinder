//! Taxonomy screen (`desktop/taxonomy_screen.rs`): search labels, filter by status,
//! sort, inspect sightings ("Why"), approve, reject, rename/edit, and copy.

use std::sync::Arc;

use jobfinder::context::Context;
use jobfinder::matches::dates;
use jobfinder::taxonomy_store::{self, ACTIVE, CANDIDATE, ListedLabel, REJECTED, Review, SHIPPED};

use super::shortlist;
use super::ui::{self, Abort, Cell, Choice, Tone};

#[derive(Clone, Copy, PartialEq, Eq)]
enum Filter {
    All,
    Candidate,
    Active,
    Rejected,
    Shipped,
}

impl Filter {
    fn label(self) -> &'static str {
        match self {
            Self::All => "All",
            Self::Candidate => "Candidate",
            Self::Active => "Active",
            Self::Rejected => "Rejected",
            Self::Shipped => "Shipped",
        }
    }

    fn matches(self, item: &ListedLabel) -> bool {
        match self {
            Self::All => true,
            Self::Candidate => item.status == CANDIDATE,
            Self::Active => item.status == ACTIVE && item.source != SHIPPED,
            Self::Rejected => item.status == REJECTED,
            Self::Shipped => item.source == SHIPPED,
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum SortBy {
    SightingsDesc,
    LabelAsc,
    StatusAsc,
}

impl SortBy {
    fn label(self) -> &'static str {
        match self {
            Self::SightingsDesc => "Most seen",
            Self::LabelAsc => "Label A–Z",
            Self::StatusAsc => "Status",
        }
    }
}

pub(super) async fn run(context: &Arc<Context>) -> Result<Option<String>, String> {
    let mut query = String::new();
    let mut filter = Filter::All;
    let mut sort = SortBy::SightingsDesc;
    let mut notice: Option<(Tone, String)> = None;

    loop {
        let mut labels = if query.trim().is_empty() {
            taxonomy_store::learned_labels(context.db())
                .await
                .map_err(|e| e.to_string())?
        } else {
            taxonomy_store::find_labels(context.db(), query.trim())
                .await
                .map_err(|e| e.to_string())?
        };
        labels.retain(|l| filter.matches(l));
        match sort {
            SortBy::SightingsDesc => labels.sort_by(|a, b| b.sightings.cmp(&a.sightings).then(a.text.cmp(&b.text))),
            SortBy::LabelAsc => labels.sort_by_key(|a| a.text.to_lowercase()),
            SortBy::StatusAsc => labels.sort_by(|a, b| a.status.cmp(&b.status).then(b.sightings.cmp(&a.sightings))),
        }

        let subtitle = if query.trim().is_empty() {
            format!("Taxonomy · {} · {}", filter.label(), sort.label())
        } else {
            format!("Taxonomy · {} · search: \"{}\"", filter.label(), query.trim())
        };
        ui::draw_banner(Some(&subtitle));
        if let Some((tone, msg)) = notice.take() {
            ui::notice(tone, &msg);
            println!();
        }

        if labels.is_empty() {
            ui::notice(Tone::Muted, "No taxonomy labels match the current filter/search.");
        } else {
            let rows: Vec<Vec<Cell>> = labels
                .iter()
                .take(20)
                .map(|l| {
                    let status_text = if l.source == SHIPPED {
                        "shipped"
                    } else {
                        l.status.as_str()
                    };
                    let tone = match status_text {
                        ACTIVE => Tone::Ok,
                        CANDIDATE => Tone::Accent,
                        REJECTED => Tone::Err,
                        _ => Tone::Muted,
                    };
                    let name = if l.term_label.is_empty() || l.term_label.eq_ignore_ascii_case(&l.text) {
                        l.text.clone()
                    } else {
                        format!("{} → {}", l.text, l.term_label)
                    };
                    vec![
                        Cell::styled(name, Tone::Bright),
                        Cell::styled(status_text, tone),
                        Cell::plain(l.lang.clone()),
                        Cell::plain(l.sightings.to_string()),
                    ]
                })
                .collect();
            ui::table(&["Label → Term", "Status", "Lang", "Seen"], &rows);
            if labels.len() > 20 {
                ui::paragraph(&format!("Showing top 20 of {} labels (search to narrow).", labels.len()), Tone::Muted);
            }
        }
        println!();

        #[derive(Clone, Copy)]
        enum Pick {
            Inspect(usize),
            Search,
            ClearSearch,
            ChangeFilter,
            ChangeSort,
            Back,
        }

        let mut options = Vec::new();
        for (idx, l) in labels.iter().take(25).enumerate() {
            let st = if l.source == SHIPPED { "shipped" } else { l.status.as_str() };
            options.push(Choice::new(
                Pick::Inspect(idx),
                format!("{} [{} · seen {}]", l.text, st, l.sightings),
            ));
        }
        options.push(Choice::new(Pick::Search, "Search learned & shipped labels…"));
        if !query.trim().is_empty() {
            options.push(Choice::new(Pick::ClearSearch, "Clear search"));
        }
        options.push(Choice::new(
            Pick::ChangeFilter,
            format!("Filter by status ({})…", filter.label()),
        ));
        options.push(Choice::new(Pick::ChangeSort, format!("Sort ({})…", sort.label())));
        options.push(Choice::new(Pick::Back, "← Back"));

        match ui::choose("Taxonomy", &options, Some(0)) {
            Ok(Pick::Back) | Err(Abort::Back | Abort::Later) => return Ok(None),
            Ok(Pick::Search) => {
                if let Ok(q) = ui::input("Search taxonomy", "Skill, title, or language", &query, true) {
                    query = q;
                }
            }
            Ok(Pick::ClearSearch) => query.clear(),
            Ok(Pick::ChangeFilter) => {
                let filters = [
                    Filter::All,
                    Filter::Candidate,
                    Filter::Active,
                    Filter::Rejected,
                    Filter::Shipped,
                ];
                let opts: Vec<Choice<Filter>> = filters.iter().map(|&f| Choice::new(f, f.label())).collect();
                let cur = filters.iter().position(|&f| f == filter).or(Some(0));
                if let Ok(f) = ui::choose("Filter labels", &opts, cur) {
                    filter = f;
                }
            }
            Ok(Pick::ChangeSort) => {
                let sorts = [SortBy::SightingsDesc, SortBy::LabelAsc, SortBy::StatusAsc];
                let opts: Vec<Choice<SortBy>> = sorts.iter().map(|&s| Choice::new(s, s.label())).collect();
                let cur = sorts.iter().position(|&s| s == sort).or(Some(0));
                if let Ok(s) = ui::choose("Sort labels by", &opts, cur) {
                    sort = s;
                }
            }
            Ok(Pick::Inspect(idx)) => {
                let label = &labels[idx];
                if let Some(msg) = Box::pin(label_actions(context, label)).await? {
                    notice = Some((Tone::Ok, msg));
                }
            }
            Err(Abort::Error(err)) => return Err(err),
        }
    }
}

async fn label_actions(context: &Arc<Context>, label: &ListedLabel) -> Result<Option<String>, String> {
    #[derive(Clone, Copy)]
    enum Action {
        Sightings,
        Approve,
        Reject,
        Rename,
        Copy,
        Back,
    }

    let mut options = Vec::new();
    if label.sightings > 0 {
        options.push(Choice::new(
            Action::Sightings,
            format!("Why? View {} sighting(s)…", label.sightings),
        ));
    }
    if label.source != SHIPPED {
        if label.status != ACTIVE {
            options.push(Choice::new(Action::Approve, "Approve label"));
        }
        if label.status != REJECTED {
            options.push(Choice::new(Action::Reject, "Reject label"));
        }
        options.push(Choice::new(Action::Rename, "Rename / edit label…"));
    }
    options.push(Choice::new(Action::Copy, "Copy label text"));
    options.push(Choice::new(Action::Back, "← Back"));

    match ui::choose(&format!("{} ({})", label.text, label.term_label), &options, Some(0)) {
        Ok(Action::Back) | Err(Abort::Back | Abort::Later) => Ok(None),
        Ok(Action::Copy) => match ui::copy_to_clipboard(&label.text) {
            Ok(_) => Ok(Some(format!("Copied \"{}\".", label.text))),
            Err(err) => Err(err),
        },
        Ok(Action::Approve) => taxonomy_store::review(context, label.id, Review::Approve)
            .await
            .map(Some),
        Ok(Action::Reject) => taxonomy_store::review(context, label.id, Review::Reject)
            .await
            .map(Some),
        Ok(Action::Rename) => match ui::input("New label text", "", &label.text, false) {
            Ok(new_text) if !new_text.trim().is_empty() => {
                taxonomy_store::review(context, label.id, Review::Rename(new_text))
                    .await
                    .map(Some)
            }
            Ok(_) | Err(Abort::Back | Abort::Later) => Ok(None),
            Err(Abort::Error(err)) => Err(err),
        },
        Ok(Action::Sightings) => {
            let sightings = taxonomy_store::sightings(context.db(), label.id)
                .await
                .map_err(|e| e.to_string())?;
            let mut body = String::new();
            for s in &sightings {
                body.push_str(&format!(
                    "#{} · {} · {} — {} ({}, {})\n",
                    s.match_id,
                    dates::short_moment(s.seen_at),
                    s.job_title,
                    s.company,
                    s.learned_from,
                    s.model
                ));
                if let Some(v) = &s.verdict {
                    body.push_str(&format!("  Verdict: {v}\n"));
                }
                if let Some(ev) = &s.evidence
                    && !ev.is_empty()
                {
                    body.push_str(&format!("  Evidence: \"{ev}\"\n"));
                }
                if let Some(r) = &s.reason
                    && !r.is_empty()
                {
                    body.push_str(&format!("  Reason: {r}\n"));
                }
                if let Some(url) = &s.job_url {
                    body.push_str(&format!("  URL: {url}\n"));
                }
                body.push('\n');
            }
            let _ = ui::pager(&format!("Sightings · {}", label.text), &body);

            let mut jump: Vec<Choice<Option<i64>>> = sightings
                .iter()
                .map(|s| Choice::new(Some(s.match_id), format!("Open match #{}: {} ({})", s.match_id, s.job_title, s.company)))
                .collect();
            jump.push(Choice::new(None, "← Back to Taxonomy"));
            if let Ok(Some(mid)) = ui::choose("Jump to a sighting match?", &jump, Some(jump.len() - 1)) {
                let _ = Box::pin(shortlist::open_match(context, mid)).await?;
            }
            Ok(None)
        }
        Err(Abort::Error(err)) => Err(err),
    }
}
