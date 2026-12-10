//! Followed companies screen: list, add, edit, stop following, and open career/LinkedIn links.

use jobfinder::companies::company_card::{override_label, status_label};
use jobfinder::companies::company_model::STATUSES;
use jobfinder::companies::company_service::{self, CompanyForm, MAX_NOTES, OVERRIDE_TAGS, SaveError};
use jobfinder::context::Context;
use jobfinder::job_scan::search_service;

use super::ui::{self, Abort, Cell, Choice, Tone};

/// Followed companies list hub.
pub(super) async fn run(context: &Context) -> Result<Option<String>, String> {
    let mut notice: Option<(Tone, String)> = None;

    loop {
        let cards = company_service::cards(context).await.map_err(|e| e.message)?;

        ui::draw_banner(Some("Companies"));
        ui::paragraph(
            "Followed companies are checked during scans for new openings; leads track outreach and follow-up dates.",
            Tone::Muted,
        );
        println!();
        if let Some((tone, msg)) = notice.take() {
            ui::notice(tone, &msg);
            println!();
        }

        if cards.is_empty() {
            ui::notice(Tone::Muted, "No followed companies yet.");
        } else {
            let rows: Vec<Vec<Cell>> = cards
                .iter()
                .map(|c| {
                    let mut details = vec![c.checked.clone()];
                    if let Some((follow, due)) = &c.follow_up {
                        details.push(if *due {
                            format!("DUE: {follow}")
                        } else {
                            follow.clone()
                        });
                    }
                    if let Some(about) = &c.about {
                        details.push(about.clone());
                    }
                    if let Some(ovr) = &c.override_line {
                        details.push(ovr.clone());
                    }
                    if let Some(err) = &c.error {
                        details.push(format!("Error: {err}"));
                    }
                    vec![
                        Cell::styled(c.name.clone(), Tone::Bright),
                        Cell::styled(c.chip, Tone::from_health(c.chip_health)),
                        Cell::plain(details.join(" · ")),
                    ]
                })
                .collect();
            ui::table(&["Company", "Status", "Details"], &rows);
        }
        println!();

        #[derive(Clone, Copy)]
        enum Pick {
            Add,
            Open(usize),
            Back,
        }

        let mut options = vec![Choice::new(Pick::Add, "+ Add a company…")];
        for (idx, c) in cards.iter().enumerate() {
            let due = c.follow_up.as_ref().is_some_and(|(_, d)| *d);
            let tag = if due {
                format!(" [{} · follow-up due]", c.chip)
            } else {
                format!(" [{}]", c.chip)
            };
            options.push(Choice::new(Pick::Open(idx), format!("{}{tag}", c.name)));
        }
        options.push(Choice::new(Pick::Back, "← Back to dashboard"));

        match ui::choose("Companies", &options, Some(0)) {
            Ok(Pick::Back) | Err(Abort::Back | Abort::Later) => return Ok(None),
            Ok(Pick::Add) => {
                if let Some(msg) = edit_company(context, 0).await? {
                    notice = Some((Tone::Ok, msg));
                }
            }
            Ok(Pick::Open(idx)) => {
                let card = &cards[idx];
                #[derive(Clone)]
                enum Sub {
                    Edit,
                    OpenLink(String),
                    Back,
                }
                let mut sub = vec![Choice::new(Sub::Edit, "Edit / details / stop following…")];
                for (label, url) in &card.links {
                    sub.push(Choice::new(Sub::OpenLink(url.clone()), format!("Open {label} ↗")));
                }
                sub.push(Choice::new(Sub::Back, "← Back"));

                match ui::choose(&card.name, &sub, Some(0)) {
                    Ok(Sub::Edit) => {
                        if let Some(msg) = edit_company(context, card.id).await? {
                            notice = Some((Tone::Ok, msg));
                        }
                    }
                    Ok(Sub::OpenLink(url)) => match ui::open_in_browser(&url) {
                        Ok(()) => notice = Some((Tone::Ok, "Opened link in browser.".into())),
                        Err(err) => notice = Some((Tone::Warn, err)),
                    },
                    _ => {}
                }
            }
            Err(Abort::Error(err)) => return Err(err),
        }
    }
}

/// Add (`id == 0`) or edit (`id > 0`) a followed company.
pub(super) async fn edit_company(context: &Context, id: i64) -> Result<Option<String>, String> {
    let mut form = if id > 0 {
        company_service::form(context, id).await.map_err(|e| e.message)?
    } else {
        CompanyForm::new_company()
    };
    let searches = search_service::search_names(context).await.unwrap_or_default();
    let mut errors: Vec<String> = Vec::new();

    loop {
        let title = if id > 0 {
            format!("Edit company · {}", form.name)
        } else {
            "Add a company".into()
        };
        ui::draw_banner(Some(&title));
        for err in &errors {
            ui::notice(Tone::Err, err);
        }
        if !errors.is_empty() {
            println!();
            errors.clear();
        }

        let search_label = form
            .job_search_id
            .and_then(|sid| searches.iter().find(|s| s.id == sid).map(|s| s.name.clone()))
            .unwrap_or_else(|| "Newest active search".into());
        let override_text = override_label((!form.override_score.is_empty()).then_some(form.override_score.as_str()));

        let kv = vec![
            ("Name", if form.name.is_empty() { "(required)".into() } else { form.name.clone() }, Tone::Bright),
            ("Career page", if form.page_url.is_empty() { "—".into() } else { form.page_url.clone() }, Tone::Normal),
            ("LinkedIn page", if form.linkedin_url.is_empty() { "—".into() } else { form.linkedin_url.clone() }, Tone::Normal),
            ("Location", if form.address.is_empty() { "—".into() } else { form.address.clone() }, Tone::Normal),
            ("Contact", if form.contact.is_empty() { "—".into() } else { form.contact.clone() }, Tone::Normal),
            ("Status", status_label(&form.status).to_string(), Tone::Accent),
            ("Follow up on", if form.follow_up_on.is_empty() { "—".into() } else { form.follow_up_on.clone() }, Tone::Normal),
            ("Score override", override_text, Tone::Normal),
            ("Add openings to", search_label, Tone::Normal),
            ("Notes", if form.notes.trim().is_empty() { "—".into() } else { ui::fit_width(&form.notes, 48) }, Tone::Muted),
        ];
        ui::kv_table(&kv);
        println!();

        #[derive(Clone, Copy)]
        enum Pick {
            Save,
            QuickFill,
            Name,
            CareerUrl,
            LinkedInUrl,
            Address,
            Contact,
            Status,
            FollowUp,
            Override,
            Search,
            Notes,
            Delete,
            Cancel,
        }

        let mut options = vec![
            Choice::new(Pick::Save, "Save company"),
            Choice::new(Pick::QuickFill, "Fill main fields (name, URLs, status)…"),
            Choice::new(Pick::Name, "Edit name…"),
            Choice::new(Pick::CareerUrl, "Edit career page URL…"),
            Choice::new(Pick::LinkedInUrl, "Edit LinkedIn company URL…"),
            Choice::new(Pick::Address, "Edit location…"),
            Choice::new(Pick::Contact, "Edit contact person…"),
            Choice::new(Pick::Status, "Change status…"),
            Choice::new(Pick::FollowUp, "Set follow-up date (yyyy-mm-dd)…"),
            Choice::new(Pick::Override, "Set match score override…"),
            Choice::new(Pick::Search, "Choose job search for openings…"),
            Choice::new(Pick::Notes, "Edit notes…"),
        ];
        if id > 0 {
            options.push(Choice::new(Pick::Delete, "Stop following this company"));
        }
        options.push(Choice::new(Pick::Cancel, "← Cancel"));

        let def = if id == 0 && form.name.is_empty() { 1 } else { 0 };
        match ui::choose(&title, &options, Some(def)) {
            Ok(Pick::Cancel) | Err(Abort::Back | Abort::Later) => return Ok(None),
            Ok(Pick::QuickFill) => {
                let Ok(name) = ui::input("Company name", "e.g. Acme", &form.name, false) else { continue };
                let Ok(page) = ui::input("Career page URL (optional)", "https://…", &form.page_url, true) else { continue };
                let Ok(li) = ui::input("LinkedIn company URL (optional)", "https://linkedin.com/company/…", &form.linkedin_url, true) else { continue };
                form.name = name;
                form.page_url = page;
                form.linkedin_url = li;
            }
            Ok(Pick::Name) => {
                if let Ok(v) = ui::input("Company name", "e.g. Acme", &form.name, false) {
                    form.name = v;
                }
            }
            Ok(Pick::CareerUrl) => {
                if let Ok(v) = ui::input("Career page URL", "https://…", &form.page_url, true) {
                    form.page_url = v;
                }
            }
            Ok(Pick::LinkedInUrl) => {
                if let Ok(v) = ui::input("LinkedIn company page URL", "https://linkedin.com/company/…", &form.linkedin_url, true) {
                    form.linkedin_url = v;
                }
            }
            Ok(Pick::Address) => {
                if let Ok(v) = ui::input("Where it is", "City or address", &form.address, true) {
                    form.address = v;
                }
            }
            Ok(Pick::Contact) => {
                if let Ok(v) = ui::input("Who to talk to", "Name or role", &form.contact, true) {
                    form.contact = v;
                }
            }
            Ok(Pick::Status) => {
                let opts: Vec<Choice<&'static str>> = STATUSES
                    .iter()
                    .map(|&s| Choice::new(s, status_label(s)))
                    .collect();
                let cur = STATUSES.iter().position(|s| *s == form.status).or(Some(0));
                if let Ok(s) = ui::choose("How it stands", &opts, cur) {
                    form.status = s.to_string();
                }
            }
            Ok(Pick::FollowUp) => {
                if let Ok(v) = ui::input("Follow up on", "yyyy-mm-dd (leave empty to clear)", &form.follow_up_on, true) {
                    form.follow_up_on = v;
                }
            }
            Ok(Pick::Override) => {
                let mut opts = vec![Choice::new(String::new(), "No override")];
                for tag in OVERRIDE_TAGS {
                    opts.push(Choice::new(tag.to_string(), override_label(Some(tag))));
                }
                if let Ok(v) = ui::choose("Score its matches as", &opts, Some(0)) {
                    form.override_score = v;
                }
            }
            Ok(Pick::Search) => {
                let mut opts = vec![Choice::new(None, "Newest active search")];
                for s in &searches {
                    let suffix = if s.active { "" } else { " (off)" };
                    opts.push(Choice::new(Some(s.id), format!("{}{suffix}", s.name)));
                }
                if let Ok(v) = ui::choose("Add its openings to", &opts, Some(0)) {
                    form.job_search_id = v;
                }
            }
            Ok(Pick::Notes) => {
                if let Ok(v) = ui::write_text_initial("Notes", "Outreach notes, contacts, details…", &form.notes) {
                    form.notes = v.chars().take(MAX_NOTES).collect();
                }
            }
            Ok(Pick::Save) => match company_service::save(context, id, &form).await {
                Ok((_, msg)) => return Ok(Some(msg)),
                Err(SaveError::Invalid(errs)) => errors = errs,
                Err(SaveError::Failed(err)) => return Err(err.message),
            },
            Ok(Pick::Delete) => {
                if matches!(
                    ui::confirm("Stop following this company?", false, "Stop following", "Cancel"),
                    Ok(true)
                ) {
                    match company_service::delete(context, id).await {
                        Ok(msg) => return Ok(Some(msg.to_string())),
                        Err(err) => errors = vec![err.message],
                    }
                }
            }
            Err(Abort::Error(err)) => return Err(err),
        }
    }
}
