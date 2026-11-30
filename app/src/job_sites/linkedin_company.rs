//! A followed company's LinkedIn page (companies), read in JobFinder's signed-in browser like
//! LinkedIn's search (linkedin): its Jobs tab, whose posts are LinkedIn job posts, and its newest
//! updates, of which the ones saying the company is hiring are posts of their own, linked as
//! https://www.linkedin.com/feed/update/urn:li:activity:{id}/ and read in the browser when they
//! are matched.
//!
//! As with the search, what is read is found by LinkedIn's own markup, which it changes now and
//! then; these readers are untried on LinkedIn itself.

use std::sync::LazyLock;

use regex::Regex;
use scraper::{Html, Selector};

use super::ListedPost;
use super::linkedin::{self, DOMAIN, MIN_POST_TEXT, SHOWING, SITE, absolute, asks, first_line};
use super::signed_in::{Seen, SignedInBrowser};
use crate::matches::page_reader::{self, PageText};

/// A company page's slug in its link: linkedin.com/company/{slug}.
static COMPANY_SLUG: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)^(?:https?://)?(?:[a-z]{2,3}\.|www\.)?linkedin\.com/company/([^/?#]+)").expect("company slug")
});

/// An update's id in its link (feed/update/urn:li:activity:{id}) or in the feed's markup.
static UPDATE_ID: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)^https?://(?:[a-z]{2,3}\.|www\.)?linkedin\.com/feed/update/urn:li:activity:(\d+)")
        .expect("update id")
});

/// The id in an update's data-urn.
static ACTIVITY_URN: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^urn:li:activity:(\d+)$").expect("activity urn"));

/// Words of an update that says the company is hiring, in Danish and English.
static HIRING: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?i)\b(?:vi søger|søger vi|vi ansætter|ledig(?:e)? stilling|ny kollega|nye kolleger|job ?opslag|ansøgningsfrist|we're hiring|we are hiring|now hiring|join (?:our|the) team|job opening|open position|apply now)\b|#hiring\b|#job\b",
    )
    .expect("hiring words")
});

/// An update of a company's feed, with its activity id.
static UPDATE: LazyLock<Selector> =
    LazyLock::new(|| Selector::parse(r#"[data-urn^="urn:li:activity:"]"#).expect("update"));

/// Where an update has its text, tried in order.
const UPDATE_TEXT: [&str; 3] = [
    ".update-components-text",
    ".feed-shared-update-v2__description",
    ".feed-shared-inline-show-more-text",
];

/// A link of the Jobs tab to all the company's jobs: a job search for its company id (f_C).
static ALL_JOBS: LazyLock<Selector> =
    LazyLock::new(|| Selector::parse(r#"a[href*="/jobs/search/"][href*="f_C="]"#).expect("all jobs"));

/// What a Jobs tab says when the company has no job posts, in English and Danish.
static NO_JOBS: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)\b(?:no (?:open )?jobs|no job openings|isn't hiring|is not hiring|has no jobs|ingen (?:ledige )?job|ingen jobopslag|ingen ledige stillinger)\b")
        .expect("no jobs")
});

/// What a company's feed says when it has posted nothing, in English and Danish.
static NO_UPDATES: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?i)\b(?:no posts yet|hasn't posted|has not posted|no updates|ingen opslag|har ikke delt|har ikke slået)",
    )
    .expect("no updates")
});

/// Longest title kept of a hiring update: its first line, cut.
const UPDATE_TITLE: usize = 120;

/// The company page's link as LinkedIn writes it, when url is one.
pub fn company_link(url: &str) -> Option<String> {
    let slug = COMPANY_SLUG.captures(url.trim())?.get(1)?.as_str();
    Some(format!("{SITE}/company/{slug}/"))
}

/// An update's link as it is always written, when url is an update's.
pub fn update_link(url: &str) -> Option<String> {
    let id = UPDATE_ID.captures(url.trim())?.get(1)?.as_str();
    Some(update_of(id))
}

fn update_of(id: &str) -> String {
    format!("{SITE}/feed/update/urn:li:activity:{id}/")
}

/// The company's job posts on LinkedIn (company_url its page's link): its Jobs tab's, and, when
/// the tab links to all of them, that search's too (the tab may show only a few).
pub async fn jobs(browser: &SignedInBrowser, company_url: &str, company: &str) -> Result<Vec<ListedPost>, String> {
    let page = company_link(company_url).ok_or_else(|| format!("{company_url} isn't a LinkedIn company page."))?;
    let tab = browser.read(DOMAIN, &format!("{page}jobs/"), SHOWING, jobs_tab).await?;
    let mut posts = match tab.all_jobs {
        Some(all_jobs) => match browser.read(DOMAIN, &all_jobs, SHOWING, linkedin::listed).await {
            Ok(all) => merged(tab.posts, all),
            // The tab's own posts are still worth matching; the failure is logged, not lost.
            Err(error) if !tab.posts.is_empty() => {
                crate::log_line!(
                    "linkedin: {company}'s full LinkedIn jobs list couldn't be read ({error}); kept the Jobs tab's."
                );
                tab.posts
            }
            Err(error) => return Err(error),
        },
        None => tab.posts,
    };
    for post in &mut posts {
        if post.company.is_empty() {
            post.company = company.to_string();
        }
    }
    Ok(posts)
}

/// The Jobs tab's posts and then the full list's, each post once (by link).
fn merged(tab: Vec<ListedPost>, all: Vec<ListedPost>) -> Vec<ListedPost> {
    let mut posts = tab;
    for post in all {
        if !posts.iter().any(|known| known.url == post.url) {
            posts.push(post);
        }
    }
    posts
}

/// The company's newest updates that say it is hiring, as posts.
pub async fn hiring_updates(
    browser: &SignedInBrowser,
    company_url: &str,
    company: &str,
) -> Result<Vec<ListedPost>, String> {
    let page = company_link(company_url).ok_or_else(|| format!("{company_url} isn't a LinkedIn company page."))?;
    let updates = browser.read(DOMAIN, &format!("{page}posts/"), SHOWING, feed).await?;
    Ok(updates
        .into_iter()
        .filter(|(_, text)| HIRING.is_match(text))
        .map(|(id, text)| ListedPost {
            url: update_of(&id),
            title: first_line(&text).chars().take(UPDATE_TITLE).collect(),
            company: company.to_string(),
            location: String::new(),
        })
        .collect())
}

/// The update at url (update_link's), read in browser to be matched.
pub async fn read_update(browser: &SignedInBrowser, url: &str) -> Result<PageText, String> {
    browser.read(DOMAIN, url, SHOWING, update_page).await
}

/// What LinkedIn asked for instead of the page (asks), for any page's reader.
fn same_ask<T>(asked: Seen<()>) -> Seen<T> {
    match asked {
        Seen::SignIn => Seen::SignIn,
        Seen::Check => Seen::Check,
        Seen::Blocked => Seen::Blocked,
        Seen::Shown(()) | Seen::NotYet => Seen::NotYet,
    }
}

/// What a company's Jobs tab shows: its posts, and its link to all of them.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct JobsTab {
    pub posts: Vec<ListedPost>,
    pub all_jobs: Option<String>,
}

/// Whether the page says it has nothing (empty, NO_JOBS or NO_UPDATES): only then is an empty
/// list an answer, not a page whose list is still loading.
fn says_none(page: &Html, empty: &Regex) -> bool {
    empty.is_match(&page.root_element().text().collect::<Vec<_>>().join(" "))
}

/// The Jobs tab's posts and its link to all of them, once they show, or none once the tab says
/// the company has none; NotYet until then, as its list loads after the page.
pub fn jobs_tab(location: &str, html: &str) -> Seen<JobsTab> {
    if let Some(asked) = asks(location) {
        return same_ask(asked);
    }
    let page = Html::parse_document(html);
    let all_jobs = page
        .select(&ALL_JOBS)
        .next()
        .and_then(|link| link.attr("href"))
        .map(absolute);
    let posts = match linkedin::listed(location, html) {
        Seen::Shown(posts) => posts,
        _ => Vec::new(),
    };
    if posts.is_empty() && all_jobs.is_none() && !says_none(&page, &NO_JOBS) {
        return Seen::NotYet;
    }
    Seen::Shown(JobsTab { posts, all_jobs })
}

/// A company feed's updates, as (activity id, text), once they show, or none once the feed says
/// there are none.
pub fn feed(location: &str, html: &str) -> Seen<Vec<(String, String)>> {
    if let Some(asked) = asks(location) {
        return same_ask(asked);
    }
    let page = Html::parse_document(html);
    let mut updates: Vec<(String, String)> = Vec::new();
    for update in page.select(&UPDATE) {
        let Some(id) = update
            .attr("data-urn")
            .and_then(|urn| ACTIVITY_URN.captures(urn))
            .and_then(|found| found.get(1))
            .map(|id| id.as_str().to_string())
        else {
            continue;
        };
        let text = update_text(update).unwrap_or_else(|| page_reader::part_text(update));
        if !text.is_empty() && !updates.iter().any(|(known, _)| *known == id) {
            updates.push((id, text));
        }
    }
    if updates.is_empty() && !says_none(&page, &NO_UPDATES) {
        return Seen::NotYet;
    }
    Seen::Shown(updates)
}

/// An update's own text, without its likes and comments.
fn update_text(update: scraper::ElementRef<'_>) -> Option<String> {
    UPDATE_TEXT.iter().find_map(|selector| {
        let selector = Selector::parse(selector).ok()?;
        update
            .select(&selector)
            .map(page_reader::part_text)
            .find(|text| !text.is_empty())
    })
}

/// An update's page, once its text shows: its first line as the title.
pub fn update_page(location: &str, html: &str) -> Seen<PageText> {
    if let Some(asked) = asks(location) {
        return same_ask(asked);
    }
    let page = Html::parse_document(html);
    let Some(update) = page.select(&UPDATE).next() else {
        return Seen::NotYet;
    };
    // The update's own text box, once it shows, is the whole update however short; without
    // it, the update's text counts only once there is enough of it to be more than a frame.
    let text = match update_text(update) {
        Some(text) => text,
        None => {
            let text = page_reader::part_text(update);
            if text.chars().count() < MIN_POST_TEXT / 2 {
                return Seen::NotYet;
            }
            text
        }
    };
    Seen::Shown(PageText {
        title: first_line(&text),
        text,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn listed(url: &str) -> ListedPost {
        ListedPost {
            url: url.to_string(),
            title: String::new(),
            company: String::new(),
            location: String::new(),
        }
    }

    #[test]
    fn a_short_update_is_read_once_its_text_shows() {
        let url = "https://www.linkedin.com/feed/update/urn:li:activity:7/";
        let loading = r#"<div data-urn="urn:li:activity:7"><span>Webto</span></div>"#;
        assert!(matches!(update_page(url, loading), Seen::NotYet));
        let shown = r#"<div data-urn="urn:li:activity:7"><div class="update-components-text">We're hiring a PHP developer! Apply now: https://webto.dk/job</div></div>"#;
        let Seen::Shown(page) = update_page(url, shown) else {
            panic!("a short update with its text is shown");
        };
        assert_eq!(
            page.title,
            "We're hiring a PHP developer! Apply now: https://webto.dk/job"
        );
    }

    #[test]
    fn the_full_jobs_list_adds_to_the_tabs_previews_once() {
        let tab = vec![listed("https://www.linkedin.com/jobs/view/1/")];
        let all = vec![
            listed("https://www.linkedin.com/jobs/view/1/"),
            listed("https://www.linkedin.com/jobs/view/2/"),
        ];
        let urls: Vec<String> = merged(tab, all).into_iter().map(|post| post.url).collect();
        assert_eq!(
            urls,
            [
                "https://www.linkedin.com/jobs/view/1/",
                "https://www.linkedin.com/jobs/view/2/"
            ]
        );
    }

    #[test]
    fn company_pages_and_updates_are_always_linked_the_same_way() {
        let ephort = Some("https://www.linkedin.com/company/ephort/".to_string());
        assert_eq!(company_link("https://www.linkedin.com/company/ephort/"), ephort);
        assert_eq!(company_link("linkedin.com/company/ephort/about?x=1"), ephort);
        assert_eq!(company_link("https://dk.linkedin.com/company/ephort"), ephort);
        assert_eq!(company_link("https://www.linkedin.com/in/someone/"), None);
        assert_eq!(
            update_link("https://www.linkedin.com/feed/update/urn:li:activity:7123/?utm=x"),
            Some("https://www.linkedin.com/feed/update/urn:li:activity:7123/".to_string())
        );
        assert_eq!(update_link("https://www.linkedin.com/jobs/view/1/"), None);
    }

    #[test]
    fn a_jobs_tab_lists_its_posts_or_links_to_all_of_them() {
        let html = r#"<html><body><h1>Ephort</h1>
            <a href="/jobs/view/4012345678/">PHP-udvikler</a></body></html>"#;
        let Seen::Shown(tab) = jobs_tab("https://www.linkedin.com/company/ephort/jobs/", html) else {
            panic!("the tab shows");
        };
        assert_eq!(tab.posts[0].url, "https://www.linkedin.com/jobs/view/4012345678/");
        let html = r#"<html><body><h1>Ephort</h1>
            <a href="/jobs/search/?f_C=123&geoId=1">See all jobs</a></body></html>"#;
        let Seen::Shown(tab) = jobs_tab("https://www.linkedin.com/company/ephort/jobs/", html) else {
            panic!("the tab shows");
        };
        assert!(tab.posts.is_empty());
        assert_eq!(
            tab.all_jobs.as_deref(),
            Some("https://www.linkedin.com/jobs/search/?f_C=123&geoId=1")
        );
        let loading = r#"<html><body><h1>Webto</h1><p>About us</p></body></html>"#;
        assert_eq!(
            jobs_tab("https://www.linkedin.com/company/webto-dk/jobs/", loading),
            Seen::NotYet
        );
        let empty = r#"<html><body><h1>Webto</h1><p>There are no jobs right now.</p></body></html>"#;
        assert_eq!(
            jobs_tab("https://www.linkedin.com/company/webto-dk/jobs/", empty),
            Seen::Shown(JobsTab::default())
        );
        assert_eq!(
            jobs_tab("https://www.linkedin.com/company/x/jobs/", "<html><body></body></html>"),
            Seen::NotYet
        );
        assert_eq!(jobs_tab("https://www.linkedin.com/login", ""), Seen::SignIn);
    }

    #[test]
    fn only_updates_saying_the_company_hires_are_posts() {
        let html = r#"<html><body><h1>Zeuthen</h1>
            <div data-urn="urn:li:activity:7001"><div class="update-components-text">Vi søger en ny kollega til vores team i Odense!</div><span>12 likes</span></div>
            <div data-urn="urn:li:activity:7002"><div class="update-components-text">Se vores nye hjemmeside for Bager Hansen.</div></div>
            <div data-urn="urn:li:activity:7001"><div class="update-components-text">twice</div></div>
          </body></html>"#;
        let Seen::Shown(updates) = feed("https://www.linkedin.com/company/zeuthen/posts/", html) else {
            panic!("the feed shows");
        };
        assert_eq!(updates.len(), 2);
        assert_eq!(updates[0].1, "Vi søger en ny kollega til vores team i Odense!");
        let hiring: Vec<_> = updates.iter().filter(|(_, text)| HIRING.is_match(text)).collect();
        assert_eq!(hiring.len(), 1);
        assert_eq!(hiring[0].0, "7001");
        assert!(HIRING.is_match("We're hiring a frontend developer #hiring"));
        let loading = r#"<html><body><h1>Zeuthen</h1></body></html>"#;
        assert_eq!(
            feed("https://www.linkedin.com/company/zeuthen/posts/", loading),
            Seen::NotYet
        );
        let none = r#"<html><body><h1>Zeuthen</h1><p>Zeuthen hasn't posted yet</p></body></html>"#;
        assert_eq!(
            feed("https://www.linkedin.com/company/zeuthen/posts/", none),
            Seen::Shown(Vec::new())
        );
    }
}
