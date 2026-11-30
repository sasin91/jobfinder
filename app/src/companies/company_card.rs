//! A followed company as a card of the Companies screen: what the screen prints of it.

use super::company_model::{self as model, Company};
use crate::dashboard::Health;
use crate::matches::{dates, match_score};

/// The words for a status (followed_companies.status).
pub fn status_label(status: &str) -> &'static str {
    match status {
        model::CONTACTED => "Contacted",
        model::APPLIED => "Applied",
        model::NOT_NOW => "Not now",
        _ => "Following",
    }
}

/// The words for an override tag, or for none.
pub fn override_label(tag: Option<&str>) -> String {
    match tag {
        Some(tag) => match_score::tag_name(tag).to_string(),
        None => "No override".to_string(),
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct CompanyCard {
    pub id: i64,
    pub name: String,
    /// "Lead" or "Following", "Contacted", …
    pub chip: &'static str,
    pub chip_health: Health,
    /// The career page and the LinkedIn page, as (label, link).
    pub links: Vec<(&'static str, String)>,
    /// "Checked 21 Oct 08:12 · page changed 20 Oct" or "Not checked yet", or, for a lead,
    /// "A lead: nothing to check".
    pub checked: String,
    /// Why the last check failed, if it did.
    pub error: Option<String>,
    /// "Talk to Mette · Vestergade 4, Odense", when either is kept.
    pub about: Option<String>,
    /// The first line of the notes.
    pub note: Option<String>,
    /// "Follow up on 2026-12-01", and whether that day has come.
    pub follow_up: Option<(String, bool)>,
    /// "Its matches count as Top match", with an override.
    pub override_line: Option<String>,
}

impl CompanyCard {
    /// The card of company, on today (yyyy-mm-dd).
    pub fn from(company: &Company, today: &str) -> Self {
        let lead = company.is_lead();
        let chip = if lead && company.status == model::FOLLOWING {
            "Lead"
        } else {
            status_label(&company.status)
        };
        let chip_health = match company.status.as_str() {
            model::APPLIED => Health::Ready,
            model::NOT_NOW => Health::Neutral,
            _ if !company.error.is_empty() => Health::Attention,
            _ => Health::Neutral,
        };
        let links = [("Career page", &company.page_url), ("LinkedIn", &company.linkedin_url)]
            .into_iter()
            .filter(|(_, link)| !link.is_empty())
            .map(|(label, link)| (label, link.clone()))
            .collect();
        let about: Vec<String> = [
            (!company.contact.is_empty()).then(|| company.contact.clone()),
            (!company.address.is_empty()).then(|| company.address.clone()),
        ]
        .into_iter()
        .flatten()
        .collect();
        CompanyCard {
            id: company.id,
            name: company.name.clone(),
            chip,
            chip_health,
            links,
            checked: checked_line(company),
            error: (!company.error.is_empty()).then(|| company.error.clone()),
            about: (!about.is_empty()).then(|| about.join(" · ")),
            note: company
                .notes
                .lines()
                .map(str::trim)
                .find(|line| !line.is_empty())
                .map(str::to_string),
            follow_up: company
                .follow_up_on
                .as_ref()
                .map(|day| (format!("Follow up on {day}"), day.as_str() <= today)),
            override_line: company
                .override_score
                .as_deref()
                .map(|tag| format!("Its matches count as {}", override_label(Some(tag)))),
        }
    }
}

/// When it was checked and when its page last changed.
fn checked_line(company: &Company) -> String {
    if company.is_lead() {
        return "A lead: nothing to check. Add its page or LinkedIn page when it has one.".to_string();
    }
    let Some(checked_at) = company.checked_at else {
        return "Not checked yet: the next job scan checks it.".to_string();
    };
    match company.changed_at {
        Some(changed_at) => format!(
            "Checked {} · page last changed {}",
            dates::short_moment(checked_at),
            dates::day(changed_at)
        ),
        None => format!("Checked {}", dates::short_moment(checked_at)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_lead_says_so_and_its_follow_up_comes() {
        let lead = Company {
            id: 2,
            name: "Cafeteket".to_string(),
            status: model::FOLLOWING.to_string(),
            contact: "Mette".to_string(),
            address: "Vestergade 4".to_string(),
            notes: "\nOpened in November.\nAsk about weekends.".to_string(),
            follow_up_on: Some("2026-12-01".to_string()),
            override_score: Some("top".to_string()),
            ..Company::default()
        };
        let card = CompanyCard::from(&lead, "2026-12-01");
        assert_eq!(card.chip, "Lead");
        assert!(card.links.is_empty());
        assert!(card.checked.starts_with("A lead"));
        assert_eq!(card.about.as_deref(), Some("Mette · Vestergade 4"));
        assert_eq!(card.note.as_deref(), Some("Opened in November."));
        assert_eq!(card.follow_up, Some(("Follow up on 2026-12-01".to_string(), true)));
        assert_eq!(card.override_line.as_deref(), Some("Its matches count as Top match"));
        assert_eq!(
            CompanyCard::from(&lead, "2026-11-30").follow_up.map(|(_, due)| due),
            Some(false)
        );
    }

    #[test]
    fn a_followed_company_shows_its_links_and_check() {
        let company = Company {
            id: 1,
            name: "Webto".to_string(),
            status: model::CONTACTED.to_string(),
            page_url: "https://webto.dk/karriere".to_string(),
            error: "The page answered HTTP 500.".to_string(),
            ..Company::default()
        };
        let card = CompanyCard::from(&company, "2026-12-01");
        assert_eq!(card.chip, "Contacted");
        assert_eq!(card.chip_health, Health::Attention);
        assert_eq!(
            card.links,
            vec![("Career page", "https://webto.dk/karriere".to_string())]
        );
        assert!(card.checked.starts_with("Not checked yet"));
    }
}
