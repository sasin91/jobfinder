//! Extract only the job details needed by Jobnet from a confirmation. Mail is never passed
//! to the language model or saved as job-post text.

use std::sync::LazyLock;

use mail_parser::MessageParser;
use regex::Regex;
use scraper::{Html, Selector};
use sha2::{Digest, Sha256};

use crate::job_sites::{indeed, jobindex, jobnet, linkedin};

static SENT: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)^din\s+ansøgning(?:\s+til\s+stillingen\s+(?:som\s+)?(?P<title>.+?))?\s+er\s+(?:blevet\s+)?sendt\s+til\b\s*[:–-]?\s*(?P<details>.*)$")
        .expect("confirmation phrase")
});
static INLINE_TITLE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)\s+(?:vedrørende|til|om)\s+stillingen\s+(?:som\s+)?").expect("title in confirmation")
});
static ROLE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)^(?:stilling(?:sbetegnelse)?|jobtitel|job)\s*:\s*(.+)$|^(?:du har søgt|din ansøgning til)\s+stillingen\s+som\s+(.+)$")
        .expect("role in confirmation")
});
static COMPANY: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)^(?:virksomhed|arbejdsgiver)\s*:\s*(.+)$").expect("employer in confirmation"));
static LINK: LazyLock<Regex> = LazyLock::new(|| Regex::new(r#"https?://[^\s<>"\]]+"#).expect("link"));
static ANCHOR: LazyLock<Selector> = LazyLock::new(|| Selector::parse("a[href]").expect("link selector"));

pub(super) struct Confirmation {
    pub receipt: String,
    pub company: String,
    pub title: String,
    pub link: Option<String>,
    pub applied_at: i64,
}

pub(super) fn read(raw: &[u8], received_at: i64) -> Option<Confirmation> {
    let message = MessageParser::default().parse(raw)?;
    let receipt = message_key(message.message_id()).unwrap_or_else(|| format!("mail:{:x}", Sha256::digest(raw)));
    decoded(
        message.subject().unwrap_or(""),
        &message.body_text(0).unwrap_or_default(),
        message.body_html(0).as_deref(),
        receipt,
        message.date().map_or(received_at, |date| date.to_timestamp()),
    )
}

pub(super) fn message_key(id: Option<&str>) -> Option<String> {
    let id = id?.trim().trim_start_matches('<').trim_end_matches('>').trim();
    (!id.is_empty()).then(|| format!("id:{:x}", Sha256::digest(id.as_bytes())))
}

pub(super) fn decoded(
    subject: &str,
    body: &str,
    html: Option<&str>,
    receipt: String,
    applied_at: i64,
) -> Option<Confirmation> {
    let subject = subject.trim();
    // Replies and forwards can quote a receipt without being a new application.
    if subject.split_once(':').is_some_and(|(prefix, _)| {
        ["re", "fw", "fwd", "sv", "vs"].contains(&prefix.trim().to_ascii_lowercase().as_str())
    }) {
        return None;
    }
    let lines: Vec<&str> = body.lines().map(str::trim).collect();
    let sent: Vec<_> = std::iter::once(subject)
        .chain(lines.iter().copied())
        .filter_map(|line| SENT.captures(line))
        .collect();
    if sent.is_empty() {
        return None;
    }
    let (link, link_title) = post_details(body, html);
    let company = lines
        .iter()
        .find_map(|line| field(&COMPANY, line))
        .or_else(|| {
            sent.iter().find_map(|details| {
                let details = details.name("details")?.as_str();
                let company = INLINE_TITLE.split(details).next().unwrap_or("");
                clean(company)
            })
        })
        .unwrap_or_default();
    if company.is_empty() && link.is_none() {
        return None;
    }
    let title = sent
        .iter()
        .find_map(|found| {
            found
                .name("title")
                .and_then(|title| clean(title.as_str()))
                .or_else(|| clean(INLINE_TITLE.split(found.name("details")?.as_str()).nth(1)?))
        })
        .or_else(|| lines.iter().find_map(|line| field(&ROLE, line)))
        .or(link_title)
        .unwrap_or_default();
    Some(Confirmation {
        receipt,
        company,
        title,
        link,
        applied_at,
    })
}

fn field(pattern: &Regex, line: &str) -> Option<String> {
    pattern
        .captures(line)?
        .iter()
        .skip(1)
        .flatten()
        .find_map(|capture| clean(capture.as_str()))
}

fn clean(value: &str) -> Option<String> {
    let value = value
        .trim()
        .trim_end_matches('.')
        .trim_matches(['"', '“', '”', '»', '«'])
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    (!value.is_empty() && value.chars().count() <= 255 && !value.contains("://")).then_some(value)
}

fn post_details(body: &str, html: Option<&str>) -> (Option<String>, Option<String>) {
    let mut posts = std::collections::BTreeMap::new();
    if let Some(html) = html {
        for anchor in Html::parse_document(html).select(&ANCHOR) {
            let Some(link) = anchor.value().attr("href").and_then(post_link) else {
                continue;
            };
            let text = anchor.text().collect::<Vec<_>>().join(" ");
            let title = clean(&text).filter(|title| {
                !matches!(
                    title.to_lowercase().as_str(),
                    "se jobbet"
                        | "se opslaget"
                        | "se jobopslaget"
                        | "se jobannoncen"
                        | "læs mere"
                        | "klik her"
                        | "jobannonce"
                        | "jobopslag"
                )
            });
            let saved = posts.entry(link).or_insert(None);
            if saved.is_none() {
                *saved = title;
            }
        }
    }
    for found in LINK.find_iter(body) {
        if let Some(link) = post_link(found.as_str().trim_end_matches(['.', ',', ')'])) {
            posts.entry(link).or_insert(None);
        }
    }
    if posts.len() == 1 {
        let (link, title) = posts.into_iter().next().expect("one post link");
        (Some(link), title)
    } else {
        (None, None)
    }
}

/// Keep only direct links to recognised job ads. Receipt links can also point to a personal
/// application, unsubscribe or tracking page, which shouldn't be sent to Jobnet.
pub(super) fn post_link(link: &str) -> Option<String> {
    jobindex::post_link(link)
        .or_else(|| linkedin::post_link(link))
        .or_else(|| indeed::post_link(link))
        .or_else(|| jobnet::post_id(link).map(|id| format!("https://jobnet.dk/find-job/{id}")))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_mime_encoded_company_and_direct_job_link() {
        let raw = concat!(
            "Subject: =?UTF-8?Q?Din_ans=C3=B8gning_er_blevet_sendt_til_=C3=86r=C3=B8_Data?=\r\n",
            "Date: Sat, 14 Nov 2026 10:14:00 +0100\r\n",
            "Message-ID: <receipt@example.test>\r\n",
            "Content-Type: text/html; charset=UTF-8\r\n",
            "Content-Transfer-Encoding: quoted-printable\r\n\r\n",
            "<p><a href=3D\"https://www.jobindex.dk/vis-job/h123?utm_source=3Dreceipt\">Backendudvikler</a></p>",
            "<a href=3D\"https://www.jobindex.dk/my-applications\">Din ansøgning</a>",
        );
        let confirmation = read(raw.as_bytes(), 1).unwrap();
        assert_eq!(confirmation.company, "Ærø Data");
        assert_eq!(confirmation.title, "Backendudvikler");
        assert_eq!(
            confirmation.link.as_deref(),
            Some("https://www.jobindex.dk/jobannonce/h123")
        );
        assert_eq!(confirmation.applied_at, 1_794_647_640);
    }

    #[test]
    fn reads_body_confirmations_and_keeps_unknown_fields_empty() {
        let raw = concat!(
            "Subject: Kvittering for din ansøgning\r\n",
            "Content-Type: text/plain; charset=UTF-8\r\n\r\n",
            "Din ansøgning til stillingen som Udvikler er sendt til Nord Data A/S.\r\n",
        );
        let confirmation = read(raw.as_bytes(), 1234).unwrap();
        assert_eq!(confirmation.company, "Nord Data A/S");
        assert_eq!(confirmation.title, "Udvikler");
        assert_eq!(confirmation.applied_at, 1234);
        let only_company = read(
            "Subject: Din ansøgning er blevet sendt til Nord Data\r\n\r\n".as_bytes(),
            1234,
        )
        .unwrap();
        assert!(only_company.title.is_empty());
    }

    #[test]
    fn ignores_replies_and_unrelated_uses_of_the_search_phrase() {
        for raw in [
            "Subject: SV: Din ansøgning er blevet sendt til Nord Data\r\n\r\nDin ansøgning er blevet sendt til Nord Data",
            "Subject: Sådan ved du om din ansøgning er blevet sendt til en virksomhed\r\n\r\n",
            "Subject: Ny besked\r\n\r\nDin faktura er blevet sendt til Nord Data",
        ] {
            assert!(read(raw.as_bytes(), 1234).is_none());
        }
    }
}
