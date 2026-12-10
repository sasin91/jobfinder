//! A followed company's check, which the job scan makes at most once a day (scan_service): its
//! career page, read and compared with the text it had at the check before, and asked about
//! (the model picked for reading job posts) only when it changed; and its LinkedIn page, its Jobs
//! tab and its updates saying it is hiring, in JobFinder's signed-in browser. What it finds are
//! the scan's posts, so they are matched like any other.

use scraper::{Html, Selector};
use serde_json::{Value, json};
use sha1::{Digest, Sha1};

use super::company_model::{self as model, Checked, Company};
use super::company_service::COMPANIES_LINK;
use crate::account::task_model;
use crate::context::Context;
use crate::job_scan::job_search_rules;
use crate::job_sites::{ListedPost, linkedin, linkedin_company};
use crate::llm::Effort;
use crate::matches::{llm_key, page_reader};
use crate::notifications::{Kind, Notice};

/// How long a company goes between two checks (a day, less ten minutes, so the scan every few
/// hours that comes round the next day isn't a little too early).
pub const CHECK_EVERY_SECONDS: i64 = 86_400 - 600;

/// Links of a career page the model is shown, at most.
const MAX_LINKS: usize = 80;

/// Characters of a career page's text the model is shown, at most.
const MAX_PAGE_TEXT: usize = 12_000;

/// Openings of one career page kept, at most.
const MAX_OPENINGS: usize = 15;

/// The longest answer the model may write about a career page, in tokens.
const ANSWER_TOKENS: u32 = 2000;

/// Longest link text kept, in characters.
const LINK_TEXT: usize = 120;

/// What a check found: the posts, the steps to show in the scan's timeline (text, and whether
/// it went wrong), and what to tell the user.
#[derive(Debug, Default)]
pub struct CompanyFound {
    pub posts: Vec<ListedPost>,
    pub steps: Vec<(String, bool)>,
    pub notices: Vec<Notice>,
}

/// A link of a career page: where it goes and what it says.
#[derive(Debug, Clone, PartialEq)]
struct Link {
    url: String,
    text: String,
}

/// Checks company: its posts and steps, and the check to keep (keep) once its posts are saved,
/// so a page that is not asked about again until it changes never loses its openings.
pub async fn check(context: &Context, company: &Company) -> (CompanyFound, Checked) {
    let mut found = CompanyFound::default();
    let mut errors = Vec::new();
    let mut checked = Checked::default();
    if !company.page_url.is_empty() {
        match check_page(context, company, &mut found).await {
            Ok((hash, changed)) => {
                checked.page_hash = Some(hash);
                checked.changed = changed;
            }
            Err(why) => {
                found
                    .steps
                    .push((format!("{}'s career page: {why}", company.name), true));
                errors.push(why);
            }
        }
    }
    if !company.linkedin_url.is_empty()
        && let Err(why) = check_linkedin(context, company, &mut found).await
    {
        found.steps.push((format!("{} on LinkedIn: {why}", company.name), true));
        errors.push(why);
    }
    checked.error = job_search_rules::cut(&errors.join(" "), job_search_rules::MAX_ERROR);
    (found, checked)
}

/// Keeps company's check (followed_companies), once what it found is saved.
pub async fn keep(context: &Context, company: &Company, checked: &Checked) {
    let now = chrono::Utc::now().timestamp();
    if let Err(e) = model::checked(context.db(), company.id, checked, now).await {
        crate::log_line!("companies: company {}'s check couldn't be kept: {e}", company.id);
    }
}

/// Reads the career page; when its text changed (or it is the first look), the openings the
/// model finds on it are found's posts. Ok is the text's hash and whether it changed since the
/// check before.
async fn check_page(context: &Context, company: &Company, found: &mut CompanyFound) -> Result<(String, bool), String> {
    let (text, links) = read_page(context, &company.page_url).await?;
    let hash = page_hash(&text, &links);
    let first_look = company.page_hash.is_empty();
    if hash == company.page_hash {
        found.steps.push((
            format!("{}'s career page: no change since the last check.", company.name),
            false,
        ));
        return Ok((hash, false));
    }
    let openings = openings(context, company, &text, &links).await?;
    let said = match openings.len() {
        0 => format!("{}'s career page: read, no openings on it.", company.name),
        n => format!("{}'s career page: {n} openings.", company.name),
    };
    found.steps.push((said, false));
    if openings.is_empty() && !first_look {
        found.notices.push(page_changed(company));
    }
    found.posts.extend(openings);
    Ok((hash, !first_look))
}

/// "Webto's career page changed", when no opening was found on the changed page.
fn page_changed(company: &Company) -> Notice {
    Notice {
        kind: Kind::CompanyChanged,
        title: format!("{}'s career page changed", company.name),
        text: "No opening was found on it, but have a look yourself.".to_string(),
        link: format!("{COMPANIES_LINK}/{}", company.id),
        pops_up: false,
    }
}

/// The page's text and links: fetched as it is, or, when it needs its JavaScript, its text as
/// the computer's browser shows it (without links then).
async fn read_page(context: &Context, url: &str) -> Result<(String, Vec<Link>), String> {
    let fetched = page_reader::get(url, &page_reader::PAGE).await?;
    // The whole page: its openings may each be an article of their own.
    let text = page_reader::whole_text(&fetched.body, &fetched.content_type);
    if !page_reader::is_too_short(&text)
        && !page_reader::has_js_placeholder(&fetched.body, &fetched.content_type, &fetched.url, &text)
    {
        let links = page_links(&String::from_utf8_lossy(&fetched.body), &fetched.url);
        return Ok((text, links));
    }
    let page = page_reader::read(url, context.readers()).await?;
    Ok((page.text, Vec::new()))
}

/// A career page's fingerprint: sha1 of its text and where its links go, in hex, so a new
/// opening behind a link of the same words is a change too.
fn page_hash(text: &str, links: &[Link]) -> String {
    let mut urls: Vec<String> = links
        .iter()
        .map(|link| job_search_rules::normal_url(&link.url))
        .collect();
    urls.sort();
    let fingerprint = format!("{}\n{}", text.trim(), urls.join("\n"));
    Sha1::digest(fingerprint.as_bytes())
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

/// The page's links to other pages (not to itself, mail or phone), each once, at most MAX_LINKS.
fn page_links(html: &str, page_url: &str) -> Vec<Link> {
    static LINK: std::sync::LazyLock<Selector> = std::sync::LazyLock::new(|| Selector::parse("a[href]").expect("link"));
    let Ok(base) = url::Url::parse(page_url) else {
        return Vec::new();
    };
    let page = Html::parse_document(html);
    let itself = job_search_rules::normal_url(page_url);
    let mut links: Vec<Link> = Vec::new();
    for anchor in page.select(&LINK) {
        let Some(mut url) = anchor.attr("href").and_then(|href| base.join(href.trim()).ok()) else {
            continue;
        };
        url.set_fragment(None);
        let url = url.to_string();
        let normal = job_search_rules::normal_url(&url);
        if !job_search_rules::is_http_link(&url)
            || normal == itself
            || links
                .iter()
                .any(|link| job_search_rules::normal_url(&link.url) == normal)
        {
            continue;
        }
        let text = page_reader::part_text(anchor);
        let text = if text.is_empty() {
            anchor.attr("title").unwrap_or("").trim().to_string()
        } else {
            text
        };
        links.push(Link {
            url,
            text: text.chars().take(LINK_TEXT).collect(),
        });
        if links.len() >= MAX_LINKS {
            break;
        }
    }
    links
}

/// The openings the model finds on the career page, each linked to one of its links (or the page
/// itself, for one written out on it).
async fn openings(context: &Context, company: &Company, text: &str, links: &[Link]) -> Result<Vec<ListedPost>, String> {
    let llm = llm_key::llm(context, &task_model::READ_JOB)
        .await
        .map_err(|e| format!("it changed, but no model could read it: {}", e.message))?
        .llm;
    let (system, user) = openings_prompt(company, text, links);
    let answer = llm
        .structured(&system, &user, &openings_schema(), Effort::Low, ANSWER_TOKENS)
        .await
        .map_err(|e| {
            crate::log_line!("companies: reading {}'s career page: {}", company.name, e.details());
            format!("it changed, but the model couldn't read it: {}", e.message)
        })?;
    Ok(listed_openings(&answer, company, links))
}

/// The model's openings whose link is the page's or one of its links, at most MAX_OPENINGS.
fn listed_openings(answer: &Value, company: &Company, links: &[Link]) -> Vec<ListedPost> {
    let known = |url: &str| {
        let normal = job_search_rules::normal_url(url);
        normal == job_search_rules::normal_url(&company.page_url)
            || links
                .iter()
                .any(|link| job_search_rules::normal_url(&link.url) == normal)
    };
    let page = job_search_rules::normal_url(&company.page_url);
    let mut posts: Vec<ListedPost> = Vec::new();
    for opening in answer["openings"].as_array().map(Vec::as_slice).unwrap_or_default() {
        let url = opening["url"].as_str().unwrap_or("").trim();
        let title = opening["title"].as_str().unwrap_or("").trim();
        if title.is_empty() || !known(url) {
            continue;
        }
        // Each opening written out on the career page itself has a link of its own.
        let url = if job_search_rules::normal_url(url) == page {
            inline_link(&company.page_url, title)
        } else {
            url.to_string()
        };
        if posts.iter().any(|post| post.url == url) {
            continue;
        }
        posts.push(ListedPost {
            url,
            title: title.to_string(),
            company: company.name.clone(),
            location: String::new(),
        });
        if posts.len() >= MAX_OPENINGS {
            break;
        }
    }
    posts
}

/// The query parameter that tells openings written out on one career page apart.
pub const OPENING_PARAMETER: &str = "jobfinder_opening";

/// The link of an opening written out on the career page at page_url, without a page of its
/// own: the career page with the opening's title as a parameter, so each opening is a post of
/// its own (the post's url_hash), and one published later under another title is new. A site
/// ignores a parameter it doesn't know, so the link still opens the career page.
fn inline_link(page_url: &str, title: &str) -> String {
    let Ok(mut url) = url::Url::parse(page_url) else {
        return page_url.to_string();
    };
    url.set_fragment(None);
    url.query_pairs_mut()
        .append_pair(OPENING_PARAMETER, &title.to_lowercase());
    url.to_string()
}

/// The opening an inline_link names, when url is one.
pub fn inline_opening(url: &str) -> Option<String> {
    url::Url::parse(url)
        .ok()?
        .query_pairs()
        .find(|(key, _)| key == OPENING_PARAMETER)
        .map(|(_, title)| title.into_owned())
        .filter(|title| !title.trim().is_empty())
}

/// The text a post on a career page is matched on: for an opening written out on the page
/// (inline_link), a line saying which of its openings this is, then the page's text from the
/// opening's own title on (the openings above it left out), so each is extracted, matched and
/// kept apart, and its deadline is read after its own title; else text as it is.
pub fn opening_text(url: &str, text: String) -> String {
    let Some(title) = inline_opening(url) else {
        return text;
    };
    let from_title = opening_section(&text, &title).unwrap_or(&text);
    format!("The opening this is about: {title} (one of the openings on this career page).\n\n{from_title}")
}

/// text from the first line naming title (without case) on, if a line does.
fn opening_section<'a>(text: &'a str, title: &str) -> Option<&'a str> {
    let title = title.to_lowercase();
    let mut at = 0;
    for line in text.split_inclusive('\n') {
        if line.to_lowercase().contains(&title) {
            return Some(&text[at..]);
        }
        at += line.len();
    }
    None
}

/// The answer asked about a career page: its openings, each with its title and link.
fn openings_schema() -> Value {
    json!({
        "type": "object",
        "additionalProperties": false,
        "required": ["openings"],
        "properties": {
            "openings": {
                "type": "array",
                "items": {
                    "type": "object",
                    "additionalProperties": false,
                    "required": ["title", "url"],
                    "properties": {
                        "title": { "type": "string" },
                        "url": { "type": "string" },
                    },
                },
            },
        },
    })
}

/// The instructions and question about company's career page: its text and its links.
fn openings_prompt(company: &Company, text: &str, links: &[Link]) -> (String, String) {
    let system = format!(
        "You read a company's career page and list the specific job openings it has.

- An opening is one position the company is hiring for now, with a title (\"PHP-udvikler\", \"Café helper\").
- Not openings: a page saying there are no open positions (\"ingen ledige stillinger\"), an invitation to send an unsolicited application (\"uopfordret ansøgning\"), general pages about working there, news, blog posts or the company's own products.
- url is the link of the opening's own page, copied exactly from the links listed. For an opening written out on the career page itself without a page of its own, url is the career page's address.
- At most {MAX_OPENINGS} openings. Answer with an empty list when there are none."
    );
    let links = if links.is_empty() {
        "(none read)".to_string()
    } else {
        links
            .iter()
            .map(|link| format!("- {} ({})", link.text, link.url))
            .collect::<Vec<_>>()
            .join("\n")
    };
    let text: String = text.chars().take(MAX_PAGE_TEXT).collect();
    let user = format!(
        "Company: {}\nCareer page: {}\n\nThe page's text:\n{text}\n\nThe page's links:\n{links}",
        company.name, company.page_url
    );
    (system, user)
}

/// The company's LinkedIn job posts and updates saying it is hiring, read in JobFinder's
/// signed-in browser, unless it is paused on LinkedIn (Job searches says why).
async fn check_linkedin(context: &Context, company: &Company, found: &mut CompanyFound) -> Result<(), String> {
    let Some(browser) = context.signed_in.as_ref() else {
        return Err("JobFinder has no signed-in browser here to read LinkedIn in.".to_string());
    };
    if let Some(paused) = browser.pause_of(linkedin::DOMAIN) {
        found
            .steps
            .push((format!("{} on LinkedIn: skipped: {paused}", company.name), false));
        return Ok(());
    }
    // The Jobs tab and the updates are read apart: what one found is kept when the other fails.
    let jobs = linkedin_company::jobs(browser, &company.linkedin_url, &company.name).await;
    let updates = linkedin_company::hiring_updates(browser, &company.linkedin_url, &company.name).await;
    let mut failed = Vec::new();
    for (what, read) in [("job posts", jobs), ("updates saying they're hiring", updates)] {
        match read {
            Ok(posts) => {
                found
                    .steps
                    .push((format!("{} on LinkedIn: {} {what}.", company.name, posts.len()), false));
                found.posts.extend(posts);
            }
            Err(why) => failed.push(format!("its {what} couldn't be read: {why}")),
        }
    }
    if failed.is_empty() {
        Ok(())
    } else {
        Err(failed.join(" "))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ephort() -> Company {
        Company {
            id: 1,
            name: "Ephort".to_string(),
            page_url: "https://ephort.dk/karriere".to_string(),
            ..Company::default()
        }
    }

    #[test]
    fn a_pages_links_are_whole_and_listed_once() {
        let html = r#"<html><body>
            <a href="/karriere/udviklerjob">Bliv en del af Danmarks stærkeste udvikler-team</a>
            <a href="https://ephort.dk/karriere/udviklerjob#top">again</a>
            <a href="/karriere">itself</a>
            <a href="mailto:job@ephort.dk">mail</a>
            <a href="uopfordret" title="Søg uopfordret"></a>
          </body></html>"#;
        let links = page_links(html, "https://ephort.dk/karriere");
        assert_eq!(
            links,
            vec![
                Link {
                    url: "https://ephort.dk/karriere/udviklerjob".to_string(),
                    text: "Bliv en del af Danmarks stærkeste udvikler-team".to_string(),
                },
                Link {
                    url: "https://ephort.dk/uopfordret".to_string(),
                    text: "Søg uopfordret".to_string(),
                },
            ]
        );
    }

    #[test]
    fn only_openings_linked_to_the_page_or_its_links_are_kept() {
        let links = vec![Link {
            url: "https://ephort.dk/karriere/php-udvikler".to_string(),
            text: "PHP-udvikler".to_string(),
        }];
        let answer = json!({"openings": [
            {"title": "PHP-udvikler", "url": "https://ephort.dk/karriere/php-udvikler"},
            {"title": "Made up", "url": "https://ephort.dk/job/42"},
            {"title": "Kok", "url": "https://ephort.dk/karriere/"},
            {"title": "", "url": "https://ephort.dk/karriere"},
        ]});
        let posts = listed_openings(&answer, &ephort(), &links);
        assert_eq!(posts.len(), 2);
        assert_eq!(posts[0].title, "PHP-udvikler");
        assert_eq!(posts[0].company, "Ephort");
        assert_eq!(posts[1].url, "https://ephort.dk/karriere?jobfinder_opening=kok");
    }

    #[test]
    fn openings_written_out_on_the_page_are_posts_of_their_own() {
        let answer = json!({"openings": [
            {"title": "Kok", "url": "https://ephort.dk/karriere"},
            {"title": "Tjener", "url": "https://ephort.dk/karriere"},
            {"title": "kok", "url": "https://ephort.dk/karriere"},
        ]});
        let posts = listed_openings(&answer, &ephort(), &[]);
        let urls: Vec<&str> = posts.iter().map(|post| post.url.as_str()).collect();
        assert_eq!(
            urls,
            vec![
                "https://ephort.dk/karriere?jobfinder_opening=kok",
                "https://ephort.dk/karriere?jobfinder_opening=tjener",
            ]
        );
        assert_ne!(job_search_rules::url_hash(urls[0]), job_search_rules::url_hash(urls[1]));
    }

    #[test]
    fn an_inline_openings_text_says_which_it_is() {
        let url = "https://ephort.dk/karriere?jobfinder_opening=kok";
        assert_eq!(inline_opening(url).as_deref(), Some("kok"));
        assert!(
            opening_text(url, "Vi søger en kok og en tjener.".to_string())
                .starts_with("The opening this is about: kok")
        );
        let page = "Ledige stillinger\nTjener\nAnsøgningsfrist 1. december\nKok\nAnsøgningsfrist 15. januar\n";
        let text = opening_text(url, page.to_string());
        assert!(text.ends_with("\n\nKok\nAnsøgningsfrist 15. januar\n"), "{text}");
        assert!(!text.contains("1. december"));
        let plain = "https://ephort.dk/karriere/kok";
        assert_eq!(opening_text(plain, "x".to_string()), "x");
    }

    #[test]
    fn a_new_link_behind_the_same_words_is_a_change() {
        let link = |url: &str| Link {
            url: url.to_string(),
            text: "Udvikler".to_string(),
        };
        let text = "Ledige stillinger: Udvikler";
        assert_ne!(
            page_hash(text, &[link("https://ephort.dk/job/1")]),
            page_hash(text, &[link("https://ephort.dk/job/2")])
        );
        assert_eq!(
            page_hash(text, &[link("https://ephort.dk/job/1"), link("https://ephort.dk/a")]),
            page_hash(text, &[link("https://ephort.dk/a"), link("https://ephort.dk/job/1")])
        );
    }

    #[test]
    fn the_same_text_hashes_the_same() {
        assert_eq!(
            page_hash("Vi har pt. ingen ledige stillinger.", &[]),
            page_hash(" Vi har pt. ingen ledige stillinger.\n", &[])
        );
        assert_ne!(page_hash("a", &[]), page_hash("b", &[]));
    }

    #[test]
    fn the_prompt_has_the_page_and_its_links() {
        let links = vec![Link {
            url: "https://ephort.dk/karriere/uopfordret".to_string(),
            text: "Søg uopfordret".to_string(),
        }];
        let (system, user) = openings_prompt(&ephort(), "Vi søger altid talenter.", &links);
        assert!(system.contains("uopfordret ansøgning"));
        assert!(user.contains("Career page: https://ephort.dk/karriere"));
        assert!(user.contains("- Søg uopfordret (https://ephort.dk/karriere/uopfordret)"));
    }
}
