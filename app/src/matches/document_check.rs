//! Fast, deterministic pre-send check for AI-written applications and tailored résumés.
//!
//! Catches common local-model pitfalls before a candidate fires off a document on autopilot:
//! - Norwegian or Swedish words leaking into Danish prose (`optimalisering`, `utvikling`, `samarbeide`, ...)
//! - English possessive apostrophes in Danish (`avXperten’s` → `avXpertens`)
//! - Contact details (email, phone, location) drifting from the candidate's saved profile
//! - Unfilled placeholders (`[Name]`, `[Company]`, `TODO`, `TBD`)
//! - Repeated / looping sentences
//! - Generic cliché openings in applications
//! - Danish section headings left inside an English résumé
//! - Suspiciously short or empty drafts

use std::collections::{HashMap, HashSet};
use std::sync::LazyLock;

use regex::Regex;

use super::document_box::{APPLICATION, RESUME};
use crate::profile::Contact;

/// How serious a detected pitfall is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Severity {
    /// Likely an actual error that should be fixed before sending (wrong email, placeholder, loop).
    Warning,
    /// Worth checking with fresh eyes (Norwegian/Swedish word, apostrophe, generic opener, length).
    Hint,
}

/// One issue found in a draft application or tailored résumé.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Finding {
    pub severity: Severity,
    pub category: &'static str,
    /// Exact matched text or short excerpt, when applicable.
    pub snippet: String,
    /// Actionable message telling the user what to check or fix.
    pub message: String,
}

/// Summary of a pre-send scan over a document.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ReviewReport {
    pub findings: Vec<Finding>,
}

impl ReviewReport {
    pub fn is_clean(&self) -> bool {
        self.findings.is_empty()
    }

    pub fn warnings(&self) -> usize {
        self.findings.iter().filter(|f| f.severity == Severity::Warning).count()
    }

    pub fn hints(&self) -> usize {
        self.findings.iter().filter(|f| f.severity == Severity::Hint).count()
    }

    /// One-line summary for banners and prompts.
    pub fn summary(&self) -> String {
        if self.findings.is_empty() {
            return "No automatic pitfalls found — still worth a quick read for tone, skills, and dates.".into();
        }
        let w = self.warnings();
        let h = self.hints();
        match (w, h) {
            (w, 0) => format!("{w} warning(s) to check before sending"),
            (0, h) => format!("{h} language/style hint(s) to check before sending"),
            (w, h) => format!("{w} warning(s) and {h} hint(s) to check before sending"),
        }
    }
}

/// Common Norwegian (Bokmål/Nynorsk) and Swedish words that local LLMs slip into Danish drafts.
/// Every entry must NOT be a standard Danish word so false positives stay near zero.
const NORDIC_LEAKS: &[(&str, &str, &str)] = &[
    // Norwegian -> Danish
    ("optimalisering", "Norwegian", "optimering"),
    ("optimalisere", "Norwegian", "optimere"),
    ("optimaliserer", "Norwegian", "optimerer"),
    ("optimaliserte", "Norwegian", "optimerede"),
    ("optimalisert", "Norwegian", "optimeret"),
    ("utvikling", "Norwegian", "udvikling"),
    ("utvikle", "Norwegian", "udvikle"),
    ("utvikler", "Norwegian", "udvikler"),
    ("utviklet", "Norwegian", "udviklet"),
    ("videreutvikling", "Norwegian", "videreudvikling"),
    ("videreutvikle", "Norwegian", "videreudvikle"),
    ("samarbeide", "Norwegian", "samarbejde"),
    ("samarbeider", "Norwegian", "samarbejder"),
    ("samarbeidet", "Norwegian", "samarbejdet"),
    ("arbeidsgiver", "Norwegian", "arbejdsgiver"),
    ("arbeidsplass", "Norwegian", "arbejdsplads"),
    ("arbeidsoppgaver", "Norwegian", "arbejdsopgaver"),
    ("arbeidsmiljø", "Norwegian", "arbejdsmiljø"),
    ("prosjekt", "Norwegian", "projekt"),
    ("prosjekter", "Norwegian", "projekter"),
    ("prosjektleder", "Norwegian", "projektleder"),
    ("selvstendig", "Norwegian", "selvstændig"),
    ("tilgjengelig", "Norwegian", "tilgængelig"),
    ("gjennom", "Norwegian", "gennem"),
    ("gjennomføre", "Norwegian", "gennemføre"),
    ("gjennomført", "Norwegian", "gennemført"),
    ("mulighet", "Norwegian", "mulighed"),
    ("muligheter", "Norwegian", "muligheder"),
    ("utfordring", "Norwegian", "udfordring"),
    ("utfordringer", "Norwegian", "udfordringer"),
    ("kunnskap", "Norwegian", "viden / kundskab"),
    ("kunnskaper", "Norwegian", "kundskaber"),
    ("søknad", "Norwegian", "ansøgning"),
    ("avdeling", "Norwegian", "afdeling"),
    ("oppgave", "Norwegian", "opgave"),
    ("oppgaver", "Norwegian", "opgaver"),
    ("bidra", "Norwegian", "bidrage"),
    ("utdanning", "Norwegian", "uddannelse"),
    ("verktøy", "Norwegian", "værktøj"),
    ("bærekraftig", "Norwegian", "bæredygtig"),
    ("pålitelig", "Norwegian", "pålidelig"),
    ("nettverk", "Norwegian", "netværk"),
    ("tilbakemelding", "Norwegian", "tilbagemelding / feedback"),
    ("ansatt", "Norwegian", "ansat"),
    ("løsningerne", "Norwegian", "løsningerne"),
    ("erfaringene", "Norwegian", "erfaringerne"),
    ("løsningsforslag", "Norwegian", "løsningsforslag"),
    // Swedish -> Danish
    ("erfarenhet", "Swedish", "erfaring"),
    ("utveckling", "Swedish", "udvikling"),
    ("utvecklare", "Swedish", "udvikler"),
    ("samarbete", "Swedish", "samarbejde"),
    ("företag", "Swedish", "virksomhed"),
    ("ansökan", "Swedish", "ansøgning"),
    ("möjlighet", "Swedish", "mulighed"),
    ("självständig", "Swedish", "selvstændig"),
    ("lösning", "Swedish", "løsning"),
    ("lösningar", "Swedish", "løsninger"),
    ("kostnad", "Norwegian/Swedish", "omkostning"),
    ("kostnader", "Norwegian/Swedish", "omkostninger"),
    ("kostnadsbesparelse", "Norwegian/Swedish", "omkostningsbesparelse"),
    ("kostnadsbesparelser", "Norwegian/Swedish", "omkostningsbesparelser"),
    ("kosteffektiv", "non-standard", "omkostningseffektiv"),
    ("kosteffektive", "non-standard", "omkostningseffektive"),
    ("kosteffektivitet", "non-standard", "omkostningseffektivitet"),
    // Common LLM Danish typos / calques observed in local 8B drafts
    ("uploaderede", "typo", "uploadede"),
    ("videlevering", "typo", "videolevering"),
    ("kodesource", "calque", "kodebase"),
    ("flybokingsystem", "typo", "flybookingsystem"),
    ("flybokingsystemer", "typo", "flybookingsystemer"),
    ("flybogningssystem", "typo", "flybookingsystem"),
    ("flybogningssystemer", "typo", "flybookingsystemer"),
    ("atgivende", "non-word", "rewrite opening cleanly in Danish"),
    ("omkræver", "non-word", "pakker ind / wrapper"),
];

const DANISH_MARKERS: &[&str] = &[
    "jeg",
    "med",
    "til",
    "og",
    "fra",
    "som",
    "har",
    "den",
    "det",
    "på",
    "samt",
    "hvor",
    "stilling",
    "stillingen",
    "kære",
    "venlig",
    "hilsen",
    "virksomhed",
    "udvikling",
];

const ENGLISH_MARKERS: &[&str] = &[
    "the",
    "and",
    "with",
    "from",
    "that",
    "this",
    "experience",
    "software",
    "developer",
    "engineer",
    "team",
    "skills",
    "education",
    "sincerely",
    "dear",
    "built",
    "developed",
    "maintained",
];

const DANISH_HEADINGS: &[&str] = &["Erfaring", "Projekter", "Kompetencer", "Uddannelse", "Sprog"];

const GENERIC_OPENERS: &[&str] = &[
    "jeg skriver for at søge",
    "med stor interesse har jeg læst",
    "hermed min ansøgning",
    "i am writing to apply",
    "i am writing to express my interest",
    "i am excited to apply",
    "my name is ",
    "mit navn er ",
    "jeg er ",
];

static PLACEHOLDER_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)\[(?:name|navn|company|virksomhed|dato|date|email|phone|telefon|your [^\]]+|insert [^\]]+|stilling|job title)\]|<(?:company|name|virksomhed|navn)>|\b(?:TODO|TBD|XXXX)\b")
        .expect("placeholder regex")
});

static EMAIL_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)\b[a-z0-9._%+\-]+@[a-z0-9.\-]+\.[a-z]{2,}\b").expect("email regex"));

static APOSTROPHE_S_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"\b([\p{L}\p{N}_\-]{2,})['’]s\b").expect("apostrophe-s regex")
});

static DANISH_WRONG_DIN_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)\bdin\s+(team|fokus|selskab|produktionsselskab|voksende\s+[^\s.,]+selskab)\b")
        .expect("danish din regex")
});

static WORD_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\b[\p{L}]+\b").expect("word regex"));

/// Scans `text` (for `kind`: `APPLICATION` or `RESUME`) and returns detected pitfalls.
/// `contact` is the candidate's saved profile contact (when available); `employer_email` is the
/// employer's application email (if known) so it isn't flagged as a mismatched candidate email.
pub fn scan(kind: &str, text: &str, contact: Option<&Contact>, employer_email: Option<&str>) -> ReviewReport {
    let mut findings = Vec::new();
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return ReviewReport { findings };
    }

    let words: Vec<&str> = trimmed.split_whitespace().collect();
    let looks_danish = is_likely_danish(trimmed);
    let looks_english = !looks_danish && is_likely_english(trimmed);

    check_placeholders(trimmed, &mut findings);
    check_contact_drift(kind, trimmed, contact, employer_email, &mut findings);
    check_repetition(trimmed, &mut findings);

    if looks_danish {
        check_nordic_leaks(trimmed, &mut findings);
        check_danish_apostrophe_s(trimmed, &mut findings);
        check_danish_pronouns(trimmed, &mut findings);
    }

    if kind == APPLICATION {
        check_application_length(&words, &mut findings);
        check_generic_opener(trimmed, &mut findings);
    } else if kind == RESUME && looks_english {
        check_danish_headings_in_english_resume(trimmed, &mut findings);
    }

    findings.sort_by_key(|f| f.severity);
    ReviewReport { findings }
}

/// Convenience helper scanning both application and résumé texts (whichever are non-empty).
pub fn scan_both(
    application: Option<&str>,
    resume: Option<&str>,
    contact: Option<&Contact>,
    employer_email: Option<&str>,
) -> Vec<(&'static str, ReviewReport)> {
    let mut out = Vec::new();
    if let Some(app) = application.map(str::trim).filter(|t| !t.is_empty()) {
        out.push((APPLICATION, scan(APPLICATION, app, contact, employer_email)));
    }
    if let Some(res) = resume.map(str::trim).filter(|t| !t.is_empty()) {
        out.push((RESUME, scan(RESUME, res, contact, employer_email)));
    }
    out
}

fn is_likely_danish(text: &str) -> bool {
    let mut da_hits = 0usize;
    let mut en_hits = 0usize;
    for m in WORD_RE.find_iter(text) {
        let w = m.as_str().to_lowercase();
        if DANISH_MARKERS.contains(&w.as_str()) {
            da_hits += 1;
        }
        if ENGLISH_MARKERS.contains(&w.as_str()) {
            en_hits += 1;
        }
    }
    da_hits >= 3 && da_hits >= en_hits
}

fn is_likely_english(text: &str) -> bool {
    let mut en_hits = 0usize;
    for m in WORD_RE.find_iter(text) {
        let w = m.as_str().to_lowercase();
        if ENGLISH_MARKERS.contains(&w.as_str()) {
            en_hits += 1;
        }
    }
    en_hits >= 4
}

fn check_placeholders(text: &str, findings: &mut Vec<Finding>) {
    let mut seen = HashSet::new();
    for m in PLACEHOLDER_RE.find_iter(text) {
        let snippet = m.as_str().to_string();
        if seen.insert(snippet.to_lowercase()) {
            findings.push(Finding {
                severity: Severity::Warning,
                category: "Placeholder",
                message: format!("Unfilled placeholder \"{snippet}\" — replace or remove before sending."),
                snippet,
            });
        }
    }
}

fn check_contact_drift(
    kind: &str,
    text: &str,
    contact: Option<&Contact>,
    employer_email: Option<&str>,
    findings: &mut Vec<Finding>,
) {
    let Some(contact) = contact else {
        return;
    };
    let expected_email = contact.email.trim().to_lowercase();
    let employer = employer_email.map(|e| e.trim().to_lowercase()).unwrap_or_default();
    if !expected_email.is_empty() {
        let mut seen = HashSet::new();
        for m in EMAIL_RE.find_iter(text) {
            let found = m.as_str().to_lowercase();
            if found != expected_email && found != employer && seen.insert(found.clone()) {
                findings.push(Finding {
                    severity: Severity::Warning,
                    category: "Email typo",
                    snippet: m.as_str().to_string(),
                    message: format!(
                        "Email \"{}\" differs from your profile email \"{}\".",
                        m.as_str(),
                        contact.email.trim()
                    ),
                });
            }
        }
    }

    let expected_loc = contact.location.trim();
    if kind == RESUME && !expected_loc.is_empty() {
        let lower_text = text.to_lowercase();
        // Match either the full location or any significant token (postcode or town name, len >= 4).
        let loc_tokens: Vec<String> = expected_loc
            .split(|c: char| !c.is_alphanumeric())
            .filter(|t| t.chars().count() >= 4)
            .map(|t| t.to_lowercase())
            .collect();
        let has_location = lower_text.contains(&expected_loc.to_lowercase())
            || (!loc_tokens.is_empty() && loc_tokens.iter().any(|t| lower_text.contains(t.as_str())));
        if !has_location {
            findings.push(Finding {
                severity: Severity::Warning,
                category: "Location",
                snippet: expected_loc.to_string(),
                message: format!(
                    "Your profile location \"{expected_loc}\" is missing from the résumé — verify it wasn't replaced with the employer's city."
                ),
            });
        }
    }
}

fn check_nordic_leaks(text: &str, findings: &mut Vec<Finding>) {
    let lookup: HashMap<&str, (&str, &str)> = NORDIC_LEAKS
        .iter()
        .filter(|(word, _, suggestion)| *word != *suggestion)
        .map(|&(word, lang, suggestion)| (word, (lang, suggestion)))
        .collect();
    let mut seen = HashSet::new();
    for m in WORD_RE.find_iter(text) {
        let raw = m.as_str();
        let lower = raw.to_lowercase();
        if let Some(&(lang, suggestion)) = lookup.get(lower.as_str())
            && seen.insert(lower)
        {
            findings.push(Finding {
                severity: Severity::Hint,
                category: "Language leak",
                snippet: raw.to_string(),
                message: format!("{lang} word \"{raw}\" — in Danish use \"{suggestion}\"."),
            });
        }
    }
}

fn check_danish_pronouns(text: &str, findings: &mut Vec<Finding>) {
    let mut seen = HashSet::new();
    for caps in DANISH_WRONG_DIN_RE.captures_iter(text) {
        let full = caps.get(0).map(|m| m.as_str()).unwrap_or_default();
        let noun = caps.get(1).map(|m| m.as_str()).unwrap_or_default();
        if seen.insert(full.to_lowercase()) {
            findings.push(Finding {
                severity: Severity::Hint,
                category: "Danish grammar",
                snippet: full.to_string(),
                message: format!(
                    "\"{full}\" has wrong gender/number when addressing a company — use \"jeres {noun}\"."
                ),
            });
        }
    }
}

fn check_danish_apostrophe_s(text: &str, findings: &mut Vec<Finding>) {
    // Common English contractions/terms that may legitimately appear inside Danish tech posts.
    const ALLOWED: &[&str] = &["it", "that", "what", "let", "there", "here", "who", "he", "she", "don", "doesn"];
    let mut seen = HashSet::new();
    for caps in APOSTROPHE_S_RE.captures_iter(text) {
        let full = caps.get(0).map(|m| m.as_str()).unwrap_or_default();
        let stem = caps.get(1).map(|m| m.as_str()).unwrap_or_default();
        let lower_stem = stem.to_lowercase();
        if ALLOWED.contains(&lower_stem.as_str()) || lower_stem.ends_with('s') {
            continue;
        }
        if seen.insert(full.to_lowercase()) {
            findings.push(Finding {
                severity: Severity::Hint,
                category: "Danish genitive",
                snippet: full.to_string(),
                message: format!(
                    "English possessive \"{full}\" — Danish genitive normally omits the apostrophe (\"{stem}s\")."
                ),
            });
        }
    }
}

fn check_repetition(text: &str, findings: &mut Vec<Finding>) {
    let mut seen = HashSet::new();
    for sentence in text.split(['.', '!', '?', '\n']) {
        let norm: String = sentence.split_whitespace().collect::<Vec<_>>().join(" ");
        if norm.chars().count() < 45 {
            continue;
        }
        let key = norm.to_lowercase();
        if !seen.insert(key) {
            let preview: String = norm.chars().take(64).collect();
            findings.push(Finding {
                severity: Severity::Warning,
                category: "Repetition",
                snippet: preview.clone(),
                message: format!("Repeated sentence detected (\"{preview}…\") — possible model loop."),
            });
            break;
        }
    }
}

fn check_application_length(words: &[&str], findings: &mut Vec<Finding>) {
    if words.len() < 120 {
        findings.push(Finding {
            severity: Severity::Warning,
            category: "Length",
            snippet: format!("{} words", words.len()),
            message: format!(
                "Application is very short ({} words; target is 250–400) — check that it didn't cut off.",
                words.len()
            ),
        });
    } else if words.len() > 550 {
        findings.push(Finding {
            severity: Severity::Hint,
            category: "Length",
            snippet: format!("{} words", words.len()),
            message: format!(
                "Application is long ({} words; target is 250–400) — consider trimming.",
                words.len()
            ),
        });
    }
}

fn check_generic_opener(text: &str, findings: &mut Vec<Finding>) {
    // Check the first non-greeting line (skip "Kære ..." / "Dear ..." / "Emne: ..." / "Subject: ...").
    let first_body = text
        .lines()
        .map(str::trim)
        .find(|line| {
            if line.is_empty() {
                return false;
            }
            let lower = line.to_lowercase();
            !(lower.starts_with("kære ")
                || lower.starts_with("dear ")
                || lower.starts_with("hej ")
                || lower.starts_with("emne:")
                || lower.starts_with("subject:"))
        })
        .unwrap_or_default();
    let lower = first_body.to_lowercase();
    if let Some(phrase) = GENERIC_OPENERS.iter().find(|p| lower.starts_with(**p)) {
        let preview: String = first_body.chars().take(60).collect();
        findings.push(Finding {
            severity: Severity::Hint,
            category: "Opening",
            snippet: preview,
            message: format!("Opens with generic phrasing (\"{phrase}…\") — consider a sharper opening."),
        });
    }
}

fn check_danish_headings_in_english_resume(text: &str, findings: &mut Vec<Finding>) {
    let found: Vec<&str> = text
        .lines()
        .map(str::trim)
        .filter(|line| DANISH_HEADINGS.contains(line))
        .collect();
    if !found.is_empty() {
        let list = found.join(", ");
        findings.push(Finding {
            severity: Severity::Warning,
            category: "Mixed language",
            snippet: list.clone(),
            message: format!("Danish section heading(s) ({list}) left inside an English résumé."),
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_contact() -> Contact {
        Contact {
            name: "Anders Møller".into(),
            email: "anders.moller@example.dk".into(),
            phone: "+45 20 11 22 33".into(),
            title: "Senior AL Developer".into(),
            location: "8900 Randers".into(),
            about: String::new(),
        }
    }

    #[test]
    fn catches_norwegian_words_apostrophe_and_email_typo_in_danish_application() {
        let letter = "\
Kære Frederik Nielsen,

Jeg er Anders Møller og har arbejdet med optimalisering og videreutvikling af avXperten’s Business Central løsning gennem mange år. \
I min rolle har jeg bygget integrationer til webshops og sikret drift og kvalitet i tæt samarbejde med kolleger og ledelse. \
Jeg har erfaring med AL, SQL Server og REST API-integrationer og tager gerne ejerskab fra første design til produktion. \
Derudover trives jeg med frie rammer, tæt sparring med forretningen og langvarigt ejerskab over komplekse ERP-løsninger. \
Jeg ser frem til at høre fra jer og drøfte, hvordan jeg kan bidrage til jeres udviklingsteam fremover.

Venlig hilsen
Anders Møller
ander.moller@example.dk";

        let report = scan(APPLICATION, letter, Some(&sample_contact()), Some("jobs@avxperten.dk"));
        let cats: Vec<&str> = report.findings.iter().map(|f| f.category).collect();
        assert!(cats.contains(&"Email typo"), "expected email typo: {cats:?}");
        assert!(cats.contains(&"Language leak"), "expected Norwegian leak: {cats:?}");
        assert!(cats.contains(&"Danish genitive"), "expected apostrophe-s: {cats:?}");
        assert!(cats.contains(&"Opening"), "expected generic opener: {cats:?}");
        assert!(
            report.findings.iter().any(|f| f.snippet == "optimalisering" && f.message.contains("optimering")),
            "findings: {:?}",
            report.findings
        );
    }

    #[test]
    fn allows_employer_email_without_false_positive() {
        let letter = "Kære team,\n\nHer er en dansk tekst med mange ord. ".repeat(15)
            + "Send svar til anders.moller@example.dk eller jobs@avxperten.dk.";
        let report = scan(APPLICATION, &letter, Some(&sample_contact()), Some("jobs@avxperten.dk"));
        assert!(!report.findings.iter().any(|f| f.category == "Email typo"));
    }

    #[test]
    fn catches_missing_location_and_danish_headings_in_english_resume() {
        let resume = "\
Anders Møller
8500 Grenaa · anders.moller@example.dk

Erfaring
Senior ERP Consultant with experience in software development, REST APIs, and team collaboration.

Kompetencer
Business Central, AL, SQL Server

Uddannelse
Computer Science, Erhvervsakademi Aarhus";

        let report = scan(RESUME, resume, Some(&sample_contact()), None);
        assert!(report.findings.iter().any(|f| f.category == "Location"));
        assert!(report.findings.iter().any(|f| f.category == "Mixed language"));
    }

    #[test]
    fn catches_placeholders_and_repetition_loops() {
        let text = "\
Dear [Company],

I built REST API integrations between Business Central and two webshops reducing manual order corrections by 70 percent. \
I built REST API integrations between Business Central and two webshops reducing manual order corrections by 70 percent.";
        let report = scan(APPLICATION, text, None, None);
        assert!(report.findings.iter().any(|f| f.category == "Placeholder"));
        assert!(report.findings.iter().any(|f| f.category == "Repetition"));
    }

    #[test]
    fn clean_danish_text_has_no_false_positives() {
        let text = "\
Kære Frederik Nielsen,

At videreudvikle en forretningskritisk Business Central-løsning med direkte API-kobling til webshoppen er præcis den type opgave, jeg har specialiseret mig i hos Nordjysk ERP-Hus. \
Her har jeg siden 2021 haft ansvaret for opgraderinger og optimering af on-prem og SaaS-installationer i AL samt bygget REST-integrationer, der sænkede manuelle ordrekorrektioner med 70 procent. \
Tidligere vedligeholdt jeg lagermoduler og driftskritiske kørsler i Dynamics NAV 2018 sammen med lagerchefen hos Midtjysk Logistik. \
Jeg sætter pris på tæt samarbejde med både ledelse og kolleger om løsningsdesign og prioritering og tager gerne ejerskab for kvaliteten hele vejen i drift. \
Med otte års professionel erfaring og bopæl i Randers passer det lange ejerskab hos avXperten rigtig godt til mit næste skridt. \
Jeg uddyber gerne mine erfaringer over en kop kaffe eller et kort opkald.

Venlig hilsen
Anders Møller
+45 20 11 22 33
anders.moller@example.dk";
        let report = scan(APPLICATION, text, Some(&sample_contact()), None);
        assert!(report.is_clean(), "unexpected findings: {:?}", report.findings);
    }
}
