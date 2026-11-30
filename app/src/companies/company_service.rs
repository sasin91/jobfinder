//! The followed companies' work: the Companies screen's list and form, the override score a
//! match with a followed company gets (score_override), and the follow-up days the scan tells
//! of (tell_follow_ups).

use sqlx::SqlitePool;

use super::company_card::CompanyCard;
use super::company_model::{self as model, Company, CompanyFields, STATUSES};
use super::company_names;
use crate::context::Context;
use crate::job_scan::job_search_rules::{self, MAX_FIELD, MAX_NAME, MAX_URL};
use crate::matches::match_score;
use crate::matches::matcher::Score;
use crate::notifications::{self, Kind, Notice};
use crate::service_error::{ErrorKind, ServiceError};

/// Longest notes kept of a company, in characters.
pub const MAX_NOTES: usize = 4000;

/// The tags a company's override score can be, best first (matcher::match_tag's).
pub const OVERRIDE_TAGS: [&str; 4] = ["top", "good", "medium", "poor"];

/// The override tags whose matches get their résumé and application written whatever the
/// search's "write from" score.
const WRITTEN_FOR: [&str; 2] = ["top", "good"];

/// The window's link to the Companies screen; a company's is "companies/{id}".
pub const COMPANIES_LINK: &str = "companies";

/// Seconds in a day.
const DAY_SECONDS: i64 = 86_400;

/// The date format of follow_up_on.
const DATE_FORMAT: &str = "%Y-%m-%d";

/// What LinkedIn's company pages start with.
const LINKEDIN_COMPANY: &str = "linkedin.com/company/";

/// The company form, as the screen fills it.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct CompanyForm {
    pub name: String,
    pub page_url: String,
    pub linkedin_url: String,
    pub address: String,
    pub contact: String,
    pub notes: String,
    pub status: String,
    /// yyyy-mm-dd, or "".
    pub follow_up_on: String,
    /// One of OVERRIDE_TAGS, or "" for none.
    pub override_score: String,
    /// The search its openings go to, or None for the newest active one.
    pub job_search_id: Option<i64>,
}

impl CompanyForm {
    /// A new company's form.
    pub fn new_company() -> Self {
        CompanyForm {
            status: model::FOLLOWING.to_string(),
            ..CompanyForm::default()
        }
    }

    /// A followed company's form.
    pub fn of(company: &Company) -> Self {
        CompanyForm {
            name: company.name.clone(),
            page_url: company.page_url.clone(),
            linkedin_url: company.linkedin_url.clone(),
            address: company.address.clone(),
            contact: company.contact.clone(),
            notes: company.notes.clone(),
            status: company.status.clone(),
            follow_up_on: company.follow_up_on.clone().unwrap_or_default(),
            override_score: company.override_score.clone().unwrap_or_default(),
            job_search_id: company.job_search_id,
        }
    }
}

/// The followed companies, by name.
pub async fn companies(context: &Context) -> Result<Vec<Company>, ServiceError> {
    Ok(model::companies(context.db()).await?)
}

/// The Companies screen's list: each company's card, by name.
pub async fn cards(context: &Context) -> Result<Vec<CompanyCard>, ServiceError> {
    let today = chrono::Local::now().format(DATE_FORMAT).to_string();
    Ok(companies(context)
        .await?
        .iter()
        .map(|company| CompanyCard::from(company, &today))
        .collect())
}

/// Company id's form, or a new company's for 0.
pub async fn form(context: &Context, id: i64) -> Result<CompanyForm, ServiceError> {
    if id == 0 {
        return Ok(CompanyForm::new_company());
    }
    let company = model::find(context.db(), id).await?.ok_or_else(not_found)?;
    Ok(CompanyForm::of(&company))
}

/// link as it is kept: "" for none, https:// added to one typed without it.
fn link(text: &str) -> String {
    let text = text.trim();
    if text.is_empty() || text.contains("://") {
        text.to_string()
    } else {
        format!("https://{text}")
    }
}

/// What the form says is wrong, or the fields to save.
pub fn checked(form: &CompanyForm) -> Result<CompanyFields, Vec<String>> {
    let mut errors = Vec::new();
    let length = |text: &str| text.trim().chars().count();
    let page_url = link(&form.page_url);
    let linkedin_url = link(&form.linkedin_url);
    if length(&form.name) == 0 {
        errors.push("Give the company a name.".to_string());
    } else if length(&form.name) > MAX_NAME {
        errors.push(format!("Keep the name to {MAX_NAME} characters."));
    }
    if !page_url.is_empty() && (!job_search_rules::is_http_link(&page_url) || url::Url::parse(&page_url).is_err()) {
        errors.push("The career page isn't a web address.".to_string());
    }
    if !linkedin_url.is_empty() && !linkedin_url.to_lowercase().contains(LINKEDIN_COMPANY) {
        errors.push("The LinkedIn page is a company's page: linkedin.com/company/….".to_string());
    } else if linkedin_url.chars().count() > MAX_URL {
        errors.push("The LinkedIn address is too long.".to_string());
    }
    for (said, text) in [("where it is", &form.address), ("who to talk to", &form.contact)] {
        if length(text) > MAX_FIELD {
            errors.push(format!("Keep {said} to {MAX_FIELD} characters."));
        }
    }
    if length(&form.notes) > MAX_NOTES {
        errors.push(format!("Keep the notes to {MAX_NOTES} characters."));
    }
    if !STATUSES.contains(&form.status.as_str()) {
        errors.push("Pick how following the company stands.".to_string());
    }
    let follow_up_on = form.follow_up_on.trim();
    if !follow_up_on.is_empty() && chrono::NaiveDate::parse_from_str(follow_up_on, DATE_FORMAT).is_err() {
        errors.push("Write the follow-up day as yyyy-mm-dd, like 2026-12-01.".to_string());
    }
    let override_score = form.override_score.trim();
    if !override_score.is_empty() && !OVERRIDE_TAGS.contains(&override_score) {
        errors.push("Pick a score to use, or none.".to_string());
    }
    if !errors.is_empty() {
        return Err(errors);
    }
    let given = |text: &str| (!text.is_empty()).then(|| text.to_string());
    Ok(CompanyFields {
        name: form.name.trim().to_string(),
        page_url,
        linkedin_url,
        address: form.address.trim().to_string(),
        contact: form.contact.trim().to_string(),
        notes: form.notes.trim().to_string(),
        status: form.status.clone(),
        follow_up_on: given(follow_up_on),
        override_score: given(override_score),
        job_search_id: form.job_search_id,
    })
}

/// Why a company couldn't be saved: what is wrong with the form, or the app's own failure.
pub enum SaveError {
    Invalid(Vec<String>),
    Failed(ServiceError),
}

impl From<ServiceError> for SaveError {
    fn from(e: ServiceError) -> Self {
        SaveError::Failed(e)
    }
}

impl From<sqlx::Error> for SaveError {
    fn from(e: sqlx::Error) -> Self {
        SaveError::Failed(e.into())
    }
}

/// Saves the form as company id (a new one when 0); Ok is its id and what to say.
pub async fn save(context: &Context, id: i64, form: &CompanyForm) -> Result<(i64, String), SaveError> {
    let db = context.db();
    let fields = checked(form).map_err(SaveError::Invalid)?;
    if id != 0 && model::find(db, id).await?.is_none() {
        return Err(SaveError::Failed(not_found()));
    }
    if model::name_taken(db, id, &fields.name).await? {
        return Err(SaveError::Invalid(vec![format!("You follow {} already.", fields.name)]));
    }
    let now = chrono::Utc::now().timestamp();
    let id = model::save(db, id, &fields, now).await?;
    let said = if fields.page_url.is_empty() && fields.linkedin_url.is_empty() {
        format!(
            "{} is saved as a lead: there is nothing to check, so add a link when it gets one.",
            fields.name
        )
    } else {
        format!("{} is saved. The job scan checks it once a day.", fields.name)
    };
    Ok((id, said))
}

/// Stops following company id.
pub async fn delete(context: &Context, id: i64) -> Result<&'static str, ServiceError> {
    if !model::delete(context.db(), id).await? {
        return Err(not_found());
    }
    Ok("The company isn't followed any more. Matches found there stay in your match lists.")
}

fn not_found() -> ServiceError {
    ServiceError::new(ErrorKind::NotFound, "That company was not found.")
}

/// The override tag of the followed company that company (a post's) is, if it has one, with
/// the followed company's name.
pub async fn override_of(db: &SqlitePool, company: &str) -> Option<(String, String)> {
    let overrides = match model::overrides(db).await {
        Ok(overrides) => overrides,
        Err(e) => {
            crate::log_line!("companies: the override scores couldn't be read: {e}");
            return None;
        }
    };
    overrides
        .into_iter()
        .find(|(name, _)| company_names::same_company(name, company))
}

/// score with the override tag of the followed company the post's company is, when it has one:
/// the percent stays the matcher's, and the note says why the tag is another.
pub async fn score_override(db: &SqlitePool, company: &str, score: &mut Score) {
    let Some((name, tag)) = override_of(db, company).await else {
        return;
    };
    let note = format!(
        "{name} is a company you follow, so its matches count as {}.",
        match_score::tag_name(&tag)
    );
    score.feedback_note = Some(match score.feedback_note.take() {
        Some(before) => format!("{before} {note}"),
        None => note,
    });
    score.tag = tag;
}

/// Whether a match with company gets its documents written whatever the search's
/// "write from" score: a followed company's override says Top or Good.
pub async fn writes_documents_for(db: &SqlitePool, company: &str) -> bool {
    override_of(db, company)
        .await
        .is_some_and(|(_, tag)| WRITTEN_FOR.contains(&tag.as_str()))
}

/// Tells of each followed company whose follow-up day came (once a day): "Follow up: Cafeteket".
/// Logged when it can't be read; telling is never why a scan fails.
pub async fn tell_follow_ups(context: &Context) {
    let now = chrono::Local::now();
    let today = now.format(DATE_FORMAT).to_string();
    let since = chrono::Utc::now().timestamp() - DAY_SECONDS;
    let due = match model::follow_ups_due(context.db(), &today, since).await {
        Ok(due) => due,
        Err(e) => {
            crate::log_line!("companies: the follow-ups couldn't be read: {e}");
            return;
        }
    };
    notifications::tell_all(context, due.iter().map(follow_up).collect()).await;
}

/// "Follow up: Cafeteket", with who to talk to or the notes' first line.
pub fn follow_up(company: &Company) -> Notice {
    let first_note = company.notes.lines().next().unwrap_or("").trim();
    let text = [company.contact.trim(), first_note]
        .into_iter()
        .find(|text| !text.is_empty())
        .unwrap_or("Today is the day you set to follow up.")
        .to_string();
    Notice {
        kind: Kind::FollowUp,
        title: format!("Follow up: {}", company.name),
        text,
        link: format!("{COMPANIES_LINK}/{}", company.id),
        pops_up: true,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_form_says_whats_wrong_with_it() {
        let form = CompanyForm {
            linkedin_url: "linkedin.com/in/someone".to_string(),
            follow_up_on: "1/12".to_string(),
            override_score: "best".to_string(),
            ..CompanyForm::default()
        };
        assert_eq!(
            checked(&form).unwrap_err(),
            vec![
                "Give the company a name.",
                "The LinkedIn page is a company's page: linkedin.com/company/….",
                "Pick how following the company stands.",
                "Write the follow-up day as yyyy-mm-dd, like 2026-12-01.",
                "Pick a score to use, or none.",
            ]
        );
    }

    #[test]
    fn a_lead_needs_only_a_name_and_links_get_https() {
        let lead = checked(&CompanyForm {
            name: " Cafeteket ".to_string(),
            ..CompanyForm::new_company()
        })
        .expect("a lead");
        assert_eq!(lead.name, "Cafeteket");
        assert_eq!(lead.page_url, "");
        assert_eq!(lead.override_score, None);
        let followed = checked(&CompanyForm {
            name: "Webto".to_string(),
            page_url: "webto.dk/karriere".to_string(),
            linkedin_url: "https://www.linkedin.com/company/webto-dk/".to_string(),
            follow_up_on: "2026-12-01".to_string(),
            override_score: "top".to_string(),
            ..CompanyForm::new_company()
        })
        .expect("followed");
        assert_eq!(followed.page_url, "https://webto.dk/karriere");
        assert_eq!(followed.follow_up_on.as_deref(), Some("2026-12-01"));
        assert_eq!(followed.override_score.as_deref(), Some("top"));
    }

    fn medium(index: f64) -> Score {
        Score {
            rank: 0,
            total: 0,
            index,
            tag: "medium".to_string(),
            parts: Default::default(),
            feedback_note: None,
        }
    }

    #[tokio::test]
    async fn a_followed_companys_override_tags_its_matches_wherever_found() {
        let db = crate::db::open_in_memory().await.expect("db");
        let fields = CompanyFields {
            name: "Cafeteket".to_string(),
            status: model::FOLLOWING.to_string(),
            override_score: Some("top".to_string()),
            ..CompanyFields::default()
        };
        model::save(&db, 0, &fields, 1).await.expect("saved");
        let mut score = medium(0.41);
        score_override(&db, "Cafeteket ApS", &mut score).await;
        assert_eq!(score.tag, "top");
        assert_eq!(score.index, 0.41);
        assert!(score.feedback_note.as_deref().unwrap_or("").contains("Top match"));
        assert!(writes_documents_for(&db, "cafeteket").await);
        let mut other = medium(0.41);
        score_override(&db, "Ephort", &mut other).await;
        assert_eq!(other.tag, "medium");
        assert!(!writes_documents_for(&db, "Ephort").await);
    }

    #[test]
    fn a_follow_up_says_who_to_talk_to() {
        let company = Company {
            id: 3,
            name: "Cafeteket".to_string(),
            contact: "Ask for Mette".to_string(),
            ..Company::default()
        };
        let notice = follow_up(&company);
        assert_eq!(notice.title, "Follow up: Cafeteket");
        assert_eq!(notice.text, "Ask for Mette");
        assert_eq!(notice.link, "companies/3");
    }
}
