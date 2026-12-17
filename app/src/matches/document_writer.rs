//! The job application and the tailored résumé for a saved match, written by the language model
//! from the CV and the post, for the page (and the job scan to come). Each is saved as a new
//! version of the match's document (documents), with the model that wrote it and the candidate's
//! notes. Never a URL.

use std::sync::LazyLock;

use regex::Regex;
use serde_json::{Value, json};
use sqlx::SqlitePool;

use super::apply_instructions;
use super::document_box::{APPLICATION, Keyword};
use super::document_check::{self, ReviewReport};
use super::free_reader::YearMonth;
use super::match_model::{self, Document, SavedItem, SavedMatch};
use super::match_score::MatchScore;
use super::tailored_resume;
use crate::llm::{Effort, LlmException};
use crate::matches::llm_key::KeyedLlm;
use crate::profile::{self, Contact};

/// Longest notes the candidate can add for an application or résumé, in characters.
pub const MAX_NOTES: usize = 2000;

/// The longest answer each document may take, in tokens: about twice the longest a local model wrote
/// in the model bake-off, so one that repeats itself stops in minutes, not at the call's time
/// limit. The résumé holds the whole CV again, so it gets more.
const PLAN_TOKENS: u32 = 1024;
const APPLICATION_TOKENS: u32 = 2048;
const POLISH_TOKENS: u32 = 2048;
const RESUME_TOKENS: u32 = 8192;

/// Local-model sampling temperatures: deterministic for planning, moderate for plain-text
/// writing, and very low for plain-text proofreading so 8B models write clean native prose.
const PLAN_TEMPERATURE: f32 = 0.2;
const DRAFT_TEMPERATURE: f32 = 0.45;
const POLISH_TEMPERATURE: f32 = 0.2;

/// What the strengths list says when the CV meets nothing.
const NO_STRENGTHS: &str = "- (none found)";
/// What the gaps list says when the CV misses nothing.
const NO_GAPS: &str = "- (none)";

/// Why a document couldn't be written.
#[derive(Debug)]
pub enum WriteError {
    Llm(LlmException),
    Database(sqlx::Error),
    /// The model answered without the document; trying again usually works.
    Empty(&'static str),
}

impl From<LlmException> for WriteError {
    fn from(e: LlmException) -> Self {
        WriteError::Llm(e)
    }
}

impl From<sqlx::Error> for WriteError {
    fn from(e: sqlx::Error) -> Self {
        WriteError::Database(e)
    }
}

/// A tailored résumé just written: its version, and the post's keywords it took over (each with
/// the CV fact behind it) and the ones it left out because the CV doesn't back them.
#[derive(Debug, Clone, PartialEq)]
pub struct Tailored {
    pub document: Document,
    pub keywords: Vec<Keyword>,
    pub left_out: Vec<String>,
}

/// The candidate's notes as they are kept: trimmed, at most MAX_NOTES characters.
pub fn notes(sent: &str) -> String {
    let cut: String = sent.chars().take(MAX_NOTES).collect();
    cut.trim().to_string()
}

/// The writing prompts' line with the candidate's years of professional work: the number they
/// saved, else the one counted from the profile's jobs (profile::years_of_work), or saying there
/// is none. The model is told to use this number and never count itself: counting from the
/// whole CV, it took the earliest date in it (school, own projects) and wrote "16 years in
/// software development" for 9 years of work.
fn years_line(years: Option<i64>) -> String {
    let label = profile::YEARS_OF_WORK_LABEL;
    match years {
        Some(years) => format!("{label}{years} (education and own projects not included)"),
        None => format!("{label}not given"),
    }
}

/// The writing prompts' rule on years of experience, which goes with years_line.
const YEARS_RULE: &str = "Never count years of experience yourself. When the text says how long the candidate has worked (in total, or as a developer, in the field, in software), use exactly the number given as \"Years of professional work\", and only for work; years with one skill or at one employer only as the CV's own dates show them. Education, school projects and the candidate's own or hobby projects are not years of work, however early they start. When no number is given, don't state a total number of years.";

/// The years line for a saved match's documents: from the profile when there is one.
async fn years_of_work(db: &SqlitePool, now: i64) -> sqlx::Result<String> {
    let years = profile::years_of_work(db, YearMonth::of(now)).await?;
    Ok(years_line(years.and_then(|years| years.years())))
}

/// A rewrite of a written version the candidate commented on: the version as it was in its box
/// (edits included), and the candidate's feedback/comments on it.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Revision {
    pub previous: String,
    pub comments: Vec<Comment>,
}

/// A comment on a written version — either general feedback (when `passage` is empty) or a
/// comment thread on one passage.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Comment {
    /// Optional passage the comment refers to; empty for general feedback on the whole document.
    pub passage: String,
    pub said: Vec<Said>,
}

impl Comment {
    /// A general feedback comment on the whole document, without targeting a specific passage.
    pub fn general(feedback: impl Into<String>) -> Self {
        Self {
            passage: String::new(),
            said: vec![Said {
                by: By::Candidate,
                text: feedback.into(),
            }],
        }
    }
}

/// One line of a comment thread.
#[derive(Debug, Clone, PartialEq)]
pub struct Said {
    pub by: By,
    pub text: String,
}

/// Who said a line of a comment thread.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum By {
    Candidate,
    /// The model that writes the document, answering a question.
    Writer,
}

impl By {
    /// As the prompt and the panel name them.
    pub fn label(self) -> &'static str {
        match self {
            By::Candidate => "Candidate",
            By::Writer => "Writer",
        }
    }
}

/// A thread's lines as the prompt has them: "  Candidate: …", one per line.
pub(super) fn thread_lines(said: &[Said]) -> String {
    said.iter()
        .map(|line| format!("  {}: {}", line.by.label(), line.text.trim().replace('\n', " ")))
        .collect::<Vec<_>>()
        .join("\n")
}

/// The comments as a list: "- <feedback>" for general comments, or "- On “passage”:" and its
/// thread under it for passage-specific comments.
fn comment_lines(comments: &[Comment]) -> String {
    comments
        .iter()
        .map(|c| {
            let passage = c.passage.trim();
            if passage.is_empty() {
                if let [only] = c.said.as_slice()
                    && only.by == By::Candidate
                {
                    format!("- {}", only.text.trim().replace('\n', " "))
                } else {
                    format!("- General feedback:\n{}", thread_lines(&c.said))
                }
            } else {
                format!("- On “{passage}”:\n{}", thread_lines(&c.said))
            }
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// The previous version and the comments on it, as a block to end the prompt with, or "" for a
/// first writing.
fn revision_block(revision: Option<&Revision>, document: &str) -> String {
    let Some(revision) = revision else {
        return String::new();
    };
    format!(
        "\nThe previous version of the {document}, as the candidate has it:\n\n{previous}\n\nThe candidate's comments on it:\n{comments}\n\nThis is a revision: write an improved version of the previous one. Keep what the comments don't touch close to how it was, apply every change the candidate's feedback asks for, and never write again what the feedback says is wrong. Treat facts the candidate states in the feedback as true, like facts in the CV.",
        previous = revision.previous.trim(),
        comments = comment_lines(&revision.comments),
    )
}

/// The notes a version is saved with: the candidate's, and the comments it was revised on, so
/// Earlier versions says why it changed.
pub fn saved_notes(notes: &str, revision: Option<&Revision>) -> String {
    let Some(revision) = revision.filter(|revision| !revision.comments.is_empty()) else {
        return notes.to_string();
    };
    let comments = format!("Revised on these comments:\n{}", comment_lines(&revision.comments));
    if notes.is_empty() {
        comments
    } else {
        format!("{notes}\n{comments}")
    }
}

/// The notes as a block to end the prompt with, or "" when there are none.
pub(super) fn notes_block(notes: &str) -> String {
    if notes.is_empty() {
        String::new()
    } else {
        format!("\nNotes from the candidate:\n\n{notes}")
    }
}

/// The first pass of a job application before plain-text proofreading and polishing.
#[derive(Debug, Clone)]
pub struct ApplicationDraft {
    pub text: String,
    pub written_language: String,
    pub years_line: String,
    pub style: Option<String>,
    pub draft_written_by: String,
}

/// A job application for a saved match, written from the CV and the post in the post's
/// language when the candidate speaks it (English otherwise), polished in a second plain-text
/// copy-editing pass, and saved with the match. notes: what the candidate wants stressed, or
/// facts the CV leaves out.
pub async fn write_application(
    db: &SqlitePool,
    found: &SavedMatch,
    llm: &KeyedLlm,
    notes: &str,
    revision: Option<&Revision>,
    now: i64,
) -> Result<Document, WriteError> {
    let draft = draft_application(db, found, llm, notes, revision, now).await?;
    polish_and_save_application(db, found, llm, &draft, notes, revision, now).await
}

/// Pass 1 of application writing:
/// - 1a: tiny structured JSON plan (`post_language`, `written_language`, `employer_needs`,
///   distinct `standout` CV stories, and `greeting`) — no prose inside JSON.
/// - 1b: plain-text letter written from that plan without JSON-schema grammar constraints.
pub async fn draft_application(
    db: &SqlitePool,
    found: &SavedMatch,
    llm: &KeyedLlm,
    notes: &str,
    revision: Option<&Revision>,
    now: i64,
) -> Result<ApplicationDraft, WriteError> {
    let cv = written_from(db, found).await?;
    let years = years_of_work(db, now).await?;
    let contact = profile::contact(db).await.ok().flatten();
    let preferences = WritingPreferences::load(db, WritingPreference::Application).await?;
    let default_prompt = preferences.prompt.is_none();

    // 1a. Compact structured plan (facts + language + greeting, never the full letter).
    crate::task_scope::emit_phase("Planning application…");
    let revision_feedback = revision
        .filter(|r| !r.comments.is_empty())
        .map(|r| format!("\n\nCandidate feedback for this revision:\n{}", comment_lines(&r.comments)))
        .unwrap_or_default();
    let plan_user = format!(
        "{brief}\n\n{years}{notes_block}{revision_feedback}",
        brief = match_brief(found, &cv),
        notes_block = notes_block(notes),
    );
    let plan = llm
        .llm
        .structured_with_temperature(
            &plan_system(),
            &plan_user,
            &plan_schema(),
            Effort::Low,
            PLAN_TOKENS,
            Some(PLAN_TEMPERATURE),
        )
        .await?;

    let written_language = plan["written_language"]
        .as_str()
        .map(str::trim)
        .filter(|lang| !lang.is_empty())
        .unwrap_or("English")
        .to_string();
    let employer_needs = plan["employer_needs"].as_str().unwrap_or("").trim().to_string();
    let greeting = plan["greeting"].as_str().unwrap_or("").trim().to_string();
    let standout_lines = format_plan_standout(&plan["standout"]);

    // 1b. Plain-text write without JSON-schema grammar distortion.
    crate::task_scope::emit_phase(if revision.is_some() {
        "Revising application…"
    } else {
        "Writing application…"
    });
    let write_system = write_plain_system(&written_language, &preferences);
    let write_user = write_plain_user(
        found,
        &cv,
        &years,
        &written_language,
        &greeting,
        &employer_needs,
        &standout_lines,
        contact.as_ref(),
        &preferences,
        notes,
        revision,
    );
    let mut raw = llm
        .llm
        .complete_text(
            &write_system,
            &write_user,
            Effort::Medium,
            APPLICATION_TOKENS,
            Some(DRAFT_TEMPERATURE),
        )
        .await?;
    let mut text = clean_polished_text(&raw, contact.as_ref());

    // One more try when the letter opens like every other one. The retry only improves the
    // opening, so the first letter stays when it fails or comes back empty.
    if default_prompt && let Some(correction) = generic_opening(&text).map(opening_correction) {
        crate::task_scope::emit_phase("Refining opening…");
        let retry = llm
            .llm
            .complete_text(
                &write_system,
                &format!("{write_user}{correction}"),
                Effort::Medium,
                APPLICATION_TOKENS,
                Some(DRAFT_TEMPERATURE),
            )
            .await;
        match retry {
            Ok(better) => {
                let cleaned = clean_polished_text(&better, contact.as_ref());
                if !cleaned.is_empty() {
                    raw = better;
                    text = cleaned;
                } else {
                    crate::log_line!("writer: the opening retry returned no application; keeping the first.");
                }
            }
            Err(why) => crate::log_line!("writer: the opening retry failed; keeping the first. {}", why.message),
        }
    }
    let _ = raw;
    if text.is_empty() {
        return Err(WriteError::Empty("The model returned an empty application. Try again."));
    }
    Ok(ApplicationDraft {
        text,
        written_language,
        years_line: years,
        style: preferences.style,
        draft_written_by: llm.written_by.clone(),
    })
}

/// Pass 2 of application writing: runs deterministic `document_check` findings + a low-temperature
/// plain-text copy-edit pass (no JSON-schema grammar) to fix typos, grammar, Nordic leaks, and
/// stiff phrasing, then saves the final letter. Falls back to the cleaned draft if polishing fails.
pub async fn polish_and_save_application(
    db: &SqlitePool,
    found: &SavedMatch,
    polish_llm: &KeyedLlm,
    draft: &ApplicationDraft,
    notes: &str,
    revision: Option<&Revision>,
    now: i64,
) -> Result<Document, WriteError> {
    let contact = profile::contact(db).await.ok().flatten();
    let employer_email = found
        .apply_instructions
        .as_ref()
        .map(|apply| apply.email.trim())
        .filter(|email| !email.is_empty());
    let report = document_check::scan(APPLICATION, &draft.text, contact.as_ref(), employer_email);
    let system = polish_system(&draft.written_language);
    let user = polish_user(found, draft, contact.as_ref(), &report, notes, revision);
    crate::task_scope::emit_phase("Polishing draft…");

    let (final_text, written_by) = match polish_llm
        .llm
        .complete_text(&system, &user, Effort::Low, POLISH_TOKENS, Some(POLISH_TEMPERATURE))
        .await
    {
        Ok(raw) => {
            let cleaned = clean_polished_text(&raw, contact.as_ref());
            if accept_polished(&draft.text, &cleaned) {
                let by = if polish_llm.written_by == draft.draft_written_by {
                    draft.draft_written_by.clone()
                } else {
                    format!("{} + {}", draft.draft_written_by, polish_llm.written_by)
                };
                (cleaned, by)
            } else {
                crate::log_line!("writer: polish pass output looked truncated or malformed; keeping the draft.");
                (draft.text.clone(), draft.draft_written_by.clone())
            }
        }
        Err(why) => {
            crate::log_line!("writer: polish pass failed; keeping the draft. {}", why.message);
            (draft.text.clone(), draft.draft_written_by.clone())
        }
    };

    Ok(match_model::save_application(db, found.id, &final_text, &written_by, &saved_notes(notes, revision), now).await?)
}

/// Saves a Pass 1 draft directly when a separate polish model could not be loaded.
pub async fn save_draft_only(
    db: &SqlitePool,
    found: &SavedMatch,
    draft: &ApplicationDraft,
    notes: &str,
    revision: Option<&Revision>,
    now: i64,
) -> Result<Document, WriteError> {
    Ok(match_model::save_application(
        db,
        found.id,
        &draft.text,
        &draft.draft_written_by,
        &saved_notes(notes, revision),
        now,
    )
    .await?)
}

/// The CV rewritten for a saved match's post, from the CV's own facts and the candidate's notes
/// only, and saved with the match as fields (tailored_resume) and the plain text made from them.
/// The rewrite takes over the post's own words wherever the CV backs them, also by reasonable
/// inference, so screeners and keyword filters find them.
pub async fn tailor_resume(
    db: &SqlitePool,
    found: &SavedMatch,
    llm: &KeyedLlm,
    notes: &str,
    revision: Option<&Revision>,
    now: i64,
) -> Result<Tailored, WriteError> {
    let (strengths, gaps) = strengths_and_gaps(&found.items);
    let apply = apply_instructions::for_prompt(found.apply_instructions.as_ref());
    let cv = written_from(db, found).await?;
    let years = years_of_work(db, now).await?;
    let (system, _) = writing_system(db, WritingPreference::Resume).await?;
    let user = format!(
        "Job title: {job_title}
Company: {company}

Requirements the CV meets:
{strengths}

Requirements the matcher marked missing (use only if the CV backs them, also by inference):
{gaps}

{years}

{apply}

Job post:

{job_text}

CV:

{cv}
{notes_block}
{revision_block}

Write in written_language: the job post's own language (post_language) when the candidate speaks it, otherwise English. Name employer_needs and standout before writing, and build the CV on them.",
        job_title = found.job_title,
        company = found.company,
        job_text = found.job_text,
        notes_block = notes_block(notes),
        revision_block = revision_block(revision, "CV"),
    );
    let schema = json!({
        "type": "object",
        "additionalProperties": false,
        "required": ["post_language", "written_language", "employer_needs", "standout", "keywords", "left_out", "resume"],
        "properties": {
            "post_language": { "type": "string" },
            "written_language": { "type": "string" },
            "employer_needs": { "type": "string" },
            "standout": standout_schema(),
            "keywords": {
                "type": "array",
                "items": {
                    "type": "object",
                    "additionalProperties": false,
                    "required": ["term", "basis"],
                    "properties": {
                        "term": { "type": "string" },
                        "basis": { "type": "string" },
                    },
                },
            },
            "left_out": { "type": "array", "items": { "type": "string" } },
            "resume": tailored_resume::schema(),
        },
    });
    crate::task_scope::emit_phase(if revision.is_some() {
        "Revising tailored résumé…"
    } else {
        "Tailoring résumé…"
    });
    let answer = llm
        .llm
        .structured(&system, &user, &schema, Effort::Medium, RESUME_TOKENS)
        .await?;
    let Some(resume) = tailored_resume::clean(&answer["resume"]) else {
        return Err(WriteError::Empty("The model returned an empty résumé. Try again."));
    };
    let text = tailored_resume::text(&resume);
    let saved = saved_notes(notes, revision);
    let document = match_model::save_resume_fields(db, found.id, &resume, &text, &llm.written_by, &saved, now).await?;
    Ok(Tailored {
        document,
        keywords: resume_keywords(&answer["keywords"]),
        left_out: left_out(&answer["left_out"]),
    })
}

/// The application prompt's rule on the first sentence. A ban list alone didn't hold: Qwen3 8B,
/// without reasoning, opened 103 of 122 letters with "I'm writing to apply", "Jeg er Jonas Hansen
/// og har læst jeres jobannonce" or the like, all of them on that list. Examples of both kinds,
/// and the sentence named on its own (opening) before the letter, give a small model something
/// concrete to copy.
const OPENING_RULE: &str = r#"Set opening first: the letter's first sentence after the greeting. It is about the employer, not the candidate's act of applying: a concrete thing from employer_needs (the product, a problem the post describes, the team's stage) and why it pulls this candidate in, or the strongest standout point tied to it. It never introduces the candidate by name, never says they read, saw or came across the post or ad, never says they are writing, reaching out or applying, and never names the job title as the subject of the sentence. Not like this: "I'm writing to apply for the Backend Developer role at Acme.", "Hi, I am Jonas Hansen and I read your job ad.", "Jeg er Jonas Hansen og har læst jeres jobannonce.", "Jeg skriver til jer, fordi…", "Hermed min ansøgning…". Like this: "Turning freight bookings that still arrive by phone into something a customer can do in two minutes is the kind of problem I have spent nine years on.", "Et tilsynssystem, som kommunens egne sagsbehandlere faktisk har lyst til at bruge, er præcis den slags opgave, jeg trives med." The letter (application) starts with the greeting line, then a blank line, then opening word for word."#;

/// Phrases that make a letter's first sentence the opening every applicant writes, lower case,
/// English and Danish.
const GENERIC_OPENINGS: [&str; 33] = [
    "writing to apply",
    "writing to express",
    "i'm writing",
    "i am writing",
    "reaching out",
    "my name is",
    "read your",
    "saw your",
    "came across",
    "like to apply",
    "i am applying",
    "i'm applying",
    "want to apply",
    "excited to apply",
    "i am excited",
    "i'm excited",
    "jeg hedder",
    "mit navn er",
    "har læst",
    "jeg læste",
    "jeg skriver",
    "jeg søger",
    "skriver for at",
    "hermed",
    "gerne søge",
    "gerne ansøge",
    "ansøge om",
    "søge stillingen",
    "søger stillingen",
    "så jeres",
    "stødte på",
    "med stor interesse",
    "jobannonce",
];

/// "I am Jonas Hansen", "I'm Jonas", "Jeg er Jonas Hansen": a first sentence that starts by
/// introducing the candidate by name.
static NAMED_SELF: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^(?:Hi,?\s+|Hej,?\s+)?(?:I am|I'm|I’m|Jeg er)\s+\p{Lu}\p{Ll}+\b").unwrap());

/// The letter's first sentence after the subject and greeting lines, or None when there is none.
fn first_sentence(letter: &str) -> Option<&str> {
    let mut lines = letter.lines().map(str::trim).filter(|line| !line.is_empty()).peekable();
    while let Some(line) = lines.peek() {
        let lower = line.to_lowercase();
        let subject = lower.starts_with("subject:") || lower.starts_with("emne:");
        let greeting = line.chars().count() < 80
            && (line.ends_with(',')
                || ["dear ", "kære ", "hej ", "hi ", "hello ", "goddag "]
                    .iter()
                    .any(|word| lower.starts_with(word)));
        if !(subject || greeting) {
            break;
        }
        lines.next();
    }
    let paragraph = lines.next()?;
    let end = paragraph
        .char_indices()
        .find(|&(i, c)| matches!(c, '.' | '!' | '?') && paragraph[i + c.len_utf8()..].starts_with([' ', '\n']))
        .map_or(paragraph.len(), |(i, c)| i + c.len_utf8());
    Some(&paragraph[..end])
}

/// The letter's first sentence when it is a generic opening (the candidate introducing themselves,
/// saying they read the ad or are writing to apply), else None.
fn generic_opening(letter: &str) -> Option<&str> {
    let sentence = first_sentence(letter)?;
    let lower = sentence.to_lowercase();
    (NAMED_SELF.is_match(sentence) || GENERIC_OPENINGS.iter().any(|phrase| lower.contains(phrase))).then_some(sentence)
}

/// Matches English and Danish "you can reach me on/at …" contact phrases that repeat the
/// sign-off footer's phone and email inside the letter body.
static REACH_ME_PHRASE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?i)\b(?:(?:(?:please\s+)?(?:feel\s+free\s+to\s+|you\s+(?:can|may)\s+(?:also\s+|always\s+)?)(?:reach|contact)\s+me|i\s+(?:can|may)\s+be\s+reached|i(?:'m|’m|\s+am)\s+(?:best\s+)?reachable)\s+(?:on|at|by|via)\b|(?:(?:du|i)\s+(?:kan\s+(?:altid\s+|også\s+|gerne\s+)?|er\s+velkom(?:men|ne)\s+til\s+at\s+)(?:træffe|fange|kontakte|nå)\s+mig|jeg\s+kan\s+(?:altid\s+|også\s+|gerne\s+)?(?:træffes|fanges|kontaktes|nås))\s+(?:på\b|via\b|pr\.?(?:\s|$)))",
    )
    .unwrap()
});

/// Matches a trailing clause joined onto a real sentence ("…, and you can reach me on …" /
/// "…, og I kan træffe mig på …") so the first part of the sentence is kept intact.
static REACH_ME_TRAILING_CLAUSE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?i)(?:[,;]\s*(?:and|og)\s+|\s+(?:and|og)\s+)(?:(?:(?:please\s+)?(?:feel\s+free\s+to\s+|you\s+(?:can|may)\s+(?:also\s+|always\s+)?)(?:reach|contact)\s+me|i\s+(?:can|may)\s+be\s+reached|i(?:'m|’m|\s+am)\s+(?:best\s+)?reachable)\s+(?:on|at|by|via)\b|(?:(?:du|i)\s+(?:kan\s+(?:altid\s+|også\s+|gerne\s+)?|er\s+velkom(?:men|ne)\s+til\s+at\s+)(?:træffe|fange|kontakte|nå)\s+mig|jeg\s+kan\s+(?:altid\s+|også\s+|gerne\s+)?(?:træffes|fanges|kontaktes|nås))\s+(?:på\b|via\b|pr\.?(?:\s|$))).*$",
    )
    .unwrap()
});

fn ends_with_contact_abbr(before_dot: &str) -> bool {
    let word = before_dot
        .rsplit(|c: char| !c.is_alphabetic())
        .next()
        .unwrap_or("");
    matches!(word.to_lowercase().as_str(), "tlf" | "tel" | "nr" | "pr" | "ext")
}

/// Splits a prose line into sentences while keeping abbreviations like `tlf.` / `pr.` and
/// dotted email addresses intact.
fn split_sentences(line: &str) -> Vec<&str> {
    let mut sentences = Vec::new();
    let mut start = 0;
    let bytes = line.as_bytes();
    for (i, ch) in line.char_indices() {
        if !matches!(ch, '.' | '!' | '?') {
            continue;
        }
        let end = i + ch.len_utf8();
        let at_end = end == line.len();
        let followed_by_space = !at_end && bytes[end].is_ascii_whitespace();
        if !at_end && !followed_by_space {
            continue;
        }
        if ch == '.' && ends_with_contact_abbr(&line[start..i]) {
            continue;
        }
        let slice = line[start..end].trim();
        if !slice.is_empty() {
            sentences.push(slice);
        }
        start = end;
    }
    let tail = line[start..].trim();
    if !tail.is_empty() {
        sentences.push(tail);
    }
    sentences
}

fn clean_reach_me_line(line: &str) -> Option<String> {
    if !REACH_ME_PHRASE.is_match(line) {
        return Some(line.to_string());
    }
    let mut kept = Vec::new();
    for sentence in split_sentences(line) {
        if !REACH_ME_PHRASE.is_match(sentence) {
            kept.push(sentence.to_string());
            continue;
        }
        if let Some(m) = REACH_ME_TRAILING_CLAUSE.find(sentence) {
            let prefix = sentence[..m.start()].trim_end_matches(|c: char| c.is_whitespace() || c == ',' || c == ';');
            if !prefix.is_empty() {
                let end_punct = sentence
                    .chars()
                    .last()
                    .filter(|c| matches!(c, '.' | '!' | '?'))
                    .unwrap_or('.');
                kept.push(format!("{prefix}{end_punct}"));
            }
        }
    }
    if kept.is_empty() { None } else { Some(kept.join(" ")) }
}

/// Removes redundant "You can reach me on …" / "Du/I kan træffe mig på …" sentences from a
/// generated application body, since the sign-off footer already gives contact details.
fn strip_reach_me_sentences(letter: &str) -> String {
    let mut paragraphs: Vec<Vec<String>> = Vec::new();
    let mut current: Vec<String> = Vec::new();
    for raw_line in letter.replace("\r\n", "\n").lines() {
        let trimmed = raw_line.trim();
        if trimmed.is_empty() {
            if !current.is_empty() {
                paragraphs.push(std::mem::take(&mut current));
            }
            continue;
        }
        if let Some(cleaned) = clean_reach_me_line(trimmed) {
            current.push(cleaned);
        }
    }
    if !current.is_empty() {
        paragraphs.push(current);
    }
    paragraphs
        .into_iter()
        .map(|lines| lines.join("\n"))
        .collect::<Vec<_>>()
        .join("\n\n")
}

/// Schema for Pass 1a (compact grounded plan, no prose letter inside JSON).
fn plan_schema() -> Value {
    json!({
        "type": "object",
        "additionalProperties": false,
        "required": ["post_language", "written_language", "employer_needs", "standout", "greeting"],
        "properties": {
            "post_language": { "type": "string" },
            "written_language": { "type": "string" },
            "employer_needs": { "type": "string" },
            "standout": standout_schema(),
            "greeting": { "type": "string" },
        },
    })
}

/// System prompt for Pass 1a (language detection, role angle, distinct CV stories, greeting).
fn plan_system() -> String {
    let language = writing_language_rule("application");
    format!(
        r#"You prepare a brief, fact-grounded plan for a warm, friendly, first-person job application from a CV and job post.

- {language}
- Set employer_needs to ONE short sentence naming what makes this role interesting in plain words — do NOT copy or summarize sentences from the job post.
- Set standout to 2-3 DISTINCT, concrete stories from the CV (and candidate notes) that would genuinely interest this team (things the candidate built, migrated, automated, or owned — with what actually changed). Each standout item must be a DIFFERENT project/story so the letter never repeats the same tech stack twice. Use ONLY facts explicitly in the CV or notes; never invent numbers, percentages, employers, or tools that only appear in the job post. Keep each item factual — do NOT write "this aligns with the company's need for…".
- Set greeting: scan the entire job post for an explicitly named contact person (e.g. near "Kontakt" / "Contact"). Never mistake a street address, city, or company name for a person. If a contact person is named, use "Kære <Full Name>," (Danish) or "Dear <Full Name>," (English). Otherwise use "Kære <Company>," (Danish — never add "team") or "Dear <Company> team," (English — omit "team" if the company name already contains "team")."#
    )
}

fn format_plan_standout(standout: &Value) -> String {
    let Some(items) = standout.as_array() else {
        return String::new();
    };
    items
        .iter()
        .filter_map(|item| {
            let fact = item["fact"].as_str()?.trim();
            (!fact.is_empty()).then(|| format!("- {fact}"))
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// System prompt for Pass 1b (plain-text writing without JSON-schema grammar).
fn write_plain_system(written_language: &str, preferences: &WritingPreferences) -> String {
    let years = YEARS_RULE;
    let mut system = format!(
        r#"You are writing a warm, friendly, targeted job application (cover letter) in natural, idiomatic {written_language}.

Voice & perspective:
- Write strictly in FIRST PERSON ("I" / "my" in English; "Jeg" / "min/mit/mine" in Danish) as the candidate speaking directly to a future colleague. NEVER refer to yourself in third person (never write your own name, surname, or "he/she/the candidate" in the body).
- Sound like a real, friendly, approachable person — warm, grounded, collegial, never stiff or corporate.
- NEVER regurgitate or explain the job post back at the company! They already know what their company does. Do not open with "<Company> is building…" or "<Company> needs…", and never open with "I am writing to apply", "I saw your post", "Jeg så jeres opslag", "Jeg er [Navn]", "Jeg har læst jeres jobannonce", "Jeg skriver for at søge", or "Jeg er interesseret i stillingen". Instead, open naturally in first person with what genuinely caught your eye about the role or team and how it connects to work you enjoy doing.
- NEVER bolt on robotic bridges like "aligning with <Company>'s need for…", "This directly addresses <Company>'s need…", "matching <Company>'s approach", "This demonstrates my ability to…", "hvilket viser min evne til…", "I am confident that…", "Jeg er sikker på, at…", or "Mit navn er…". Tell each concrete story naturally and let the relevance speak for itself.

Content & format:
- Use ONLY facts from the CV, the candidate's notes, and the candidate's contact details. Never invent skills, employers, projects, percentages, or tools that only appear in the job post (not the CV). {years}
- Follow every listed apply instruction exactly. Do NOT add a "Subject:" or "Emne:" line unless the apply instructions explicitly ask for one.
- Write 2-3 short, readable paragraphs, each focusing on a DIFFERENT concrete project or experience from the CV (do not repeat the same tech list like DNS/SSL across multiple paragraphs).
- Keep it 190 to 300 words, plain text only: no markdown, no **bold**, no headings, no bullet lists, no placeholders.
- When writing in Danish: natural, modern Danish — "Hos <virksomhed>" (not "Ved/I <virksomhed>"); "opsatte jeg" (not "satte jeg op"); address a company as "I / jeres" (never "du / din"); "omskrev"/"genskrev" for code (never "gendannede"); "kodebase" (never "kodesource"); "uploadede" (never "uploaderede"); "videolevering" (never "videlevering"); "flybookingsystem" (never "flybokingsystem"); zero Norwegian/Swedish words ("omkostning", "optimering", "udvikling", "samarbejde", "arbejdsgiver"); Danish genitive without apostrophe ("Acmes", not "Acme's").
- End with one warm, friendly closing sentence (never "you can reach me on…" or "I kan træffe mig på…" — the sign-off footer already gives that info), then a blank line, then the sign-off in this EXACT order (only once):
  Best regards, (or Med venlig hilsen for Danish)
  <Candidate name>
  <Phone>
  <Email>
- Output ONLY the finished plain-text letter — no thinking process, no notes, no preamble."#
    );
    if let Some(custom) = preferences.prompt.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        system.push_str(&format!("\n\nAdditional writing instructions from the candidate:\n{custom}"));
    }
    if let Some(style) = preferences.style.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        system.push_str(&format!(
            "\n\nCandidate's writing style (expression only; keep the tone warm, friendly, and first-person in {written_language}; never derive facts from it):\n{style}"
        ));
    }
    system
}

#[allow(clippy::too_many_arguments)]
fn write_plain_user(
    found: &SavedMatch,
    cv: &str,
    years: &str,
    written_language: &str,
    greeting: &str,
    employer_needs: &str,
    standout_lines: &str,
    contact: Option<&Contact>,
    _preferences: &WritingPreferences,
    notes: &str,
    revision: Option<&Revision>,
) -> String {
    let mut sections = Vec::new();

    let mut header = vec![
        format!("Target language: {written_language}"),
        format!("Company: {}", found.company),
        format!("Job title: {}", found.job_title),
        years.to_string(),
    ];
    if !greeting.is_empty() {
        header.push(format!("Greeting to use: {greeting}"));
    }
    sections.push(header.join("\n"));

    if !employer_needs.is_empty() {
        sections.push(format!(
            "What makes this role interesting (context only — do not repeat this sentence back to them):\n{employer_needs}"
        ));
    }
    if !standout_lines.is_empty() {
        sections.push(format!(
            "Concrete CV stories to draw from (tell 2-3 of these naturally in first person):\n{standout_lines}"
        ));
    }

    let apply = apply_instructions::for_prompt(found.apply_instructions.as_ref());
    if !apply.trim().is_empty() {
        sections.push(apply);
    }

    if let Some(contact) = contact {
        let lines: Vec<&str> = [contact.name.trim(), contact.phone.trim(), contact.email.trim()]
            .into_iter()
            .filter(|s| !s.is_empty())
            .collect();
        if !lines.is_empty() {
            sections.push(format!("Candidate sign-off contact details:\n{}", lines.join("\n")));
        }
    }

    if !notes.trim().is_empty() {
        sections.push(format!("Notes from the candidate:\n{}", notes.trim()));
    }
    let rev = revision_block(revision, "application");
    if !rev.trim().is_empty() {
        sections.push(rev.trim().to_string());
    }
    sections.push(format!("Full CV (for exact facts only):\n\n{cv}"));
    sections.join("\n\n")
}

/// System prompt for Pass 2 (plain-text copy editing and proofreading).
fn polish_system(written_language: &str) -> String {
    format!(
        r#"You are a warm, skilled native {written_language} editor doing a final polish on a job application before it is sent.

Make the letter read like a friendly, authentic, typo-free message from a real person — while staying 100% faithful to the ground-truth facts.

Do ALL of the following:
1. FIRST PERSON ONLY: if any sentence refers to the candidate in third person (by their name, surname, or "he/she"), rewrite it smoothly into first person ("I" / "Jeg").
2. NO JOB-POST REGURGITATION: if the opening or any paragraph lectures the company on what they do ("<Company> is rebuilding…", "<Company> needs…") or bolts on robotic bridges ("aligning with <Company>'s need for…", "This directly addresses…", "matching <Company>'s approach", "This demonstrates my ability to…", "hvilket viser min evne til…", "Jeg er sikker på, at…", "Mit navn er…"), rewrite it into warm, natural first-person prose.
3. CLEAN NATIVE LANGUAGE & NO REPETITION:
   - Fix every spelling error, typo, grammatical slip, wrong Danish gender (en/et), anglicism, or awkward phrasing.
   - Danish checks: "Hos <virksomhed>" (not "Ved/I <virksomhed>"); "opsatte jeg" (not "satte jeg op"); "du/din" to a company -> "I/jeres"; "uploaderede" -> "uploadede"; "videlevering" -> "videolevering"; "gendannede" (code) -> "omskrev"/"genskrev"; "kodesource" -> "kodebase"; "flybokingsystem"/"flybogningssystem" -> "flybookingsystem"; zero Norwegian/Swedish words ("kostnad" -> "omkostning", "optimalisering" -> "optimering", "utvikling" -> "udvikling", "samarbeide" -> "samarbejde", "arbeidsgiver" -> "arbejdsgiver"); no English possessive apostrophe ("Acmes", not "Acme's"); no Denglish greeting ("Kære <Company>," not "Kære <Company> team,").
   - English checks: fix awkward doubled words (e.g. "Dear team.blue team," -> "Dear team.blue,").
   - Tighten repetition: if two paragraphs repeat the same technology list (e.g. DNS and SSL twice) or story, keep it once where it fits best.
4. CLEAN FORMAT:
   - Remove any "Subject:" / "Emne:" line unless the apply instructions explicitly ask for one.
   - Remove any "you can reach me on/at …" or "I/Du kan træffe mig på …" sentence in the body.
   - Ensure ONE clean sign-off at the very bottom in this EXACT order: salutation ("Best regards," / "Med venlig hilsen"), then name, phone, email.
5. FACTS: keep every employer name, job title, technology, skill, project, years of work, apply instruction, and contact detail strictly faithful to the draft and ground-truth facts. Never invent facts, percentages, or tools.
6. Output ONLY the finished plain-text letter using standard ASCII hyphens and normal spaces: no markdown, no **bold**, no headings, no bullet lists, and no preamble or commentary."#
    )
}

/// Compact user prompt for Pass 2: ground-truth facts, optional style/notes, deterministic
/// `document_check` findings, and the draft letter to polish.
fn polish_user(
    found: &SavedMatch,
    draft: &ApplicationDraft,
    contact: Option<&Contact>,
    report: &ReviewReport,
    notes: &str,
    revision: Option<&Revision>,
) -> String {
    let mut sections = Vec::new();

    let mut facts = vec![
        format!("Language: {}", draft.written_language),
        format!("Company: {}", found.company),
        format!("Job title: {}", found.job_title),
        draft.years_line.clone(),
    ];
    if let Some(contact) = contact {
        if !contact.name.trim().is_empty() {
            facts.push(format!("Candidate name: {}", contact.name.trim()));
        }
        if !contact.email.trim().is_empty() {
            facts.push(format!("Candidate email: {}", contact.email.trim()));
        }
        if !contact.phone.trim().is_empty() {
            facts.push(format!("Candidate phone: {}", contact.phone.trim()));
        }
    }
    sections.push(format!("Ground-truth facts (keep exact):\n{}", facts.join("\n")));

    let apply = apply_instructions::for_prompt(found.apply_instructions.as_ref());
    if !apply.trim().is_empty() {
        sections.push(apply);
    }
    if let Some(style) = draft.style.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        sections.push(format!(
            "Candidate's writing style (expression only; never derive facts from it):\n{style}"
        ));
    }
    if !notes.trim().is_empty() {
        sections.push(format!("Notes from the candidate:\n{}", notes.trim()));
    }
    if let Some(rev) = revision.filter(|r| !r.comments.is_empty()) {
        sections.push(format!(
            "Candidate feedback this revision addresses (preserve these choices and facts):\n{}",
            comment_lines(&rev.comments)
        ));
    }
    if !report.findings.is_empty() {
        let checklist = report
            .findings
            .iter()
            .map(|f| format!("- [{}] {}", f.category, f.message))
            .collect::<Vec<_>>()
            .join("\n");
        sections.push(format!(
            "Automatic issues detected in the draft (fix every one of these):\n{checklist}"
        ));
    }
    sections.push(format!("Draft application to polish:\n\n{}", draft.text));
    sections.join("\n\n")
}

static MARKDOWN_BOLD_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\*\*(.+?)\*\*").unwrap());

/// Strips accidental markdown code fences / bold markers, normalizes non-breaking spaces and
/// hyphens (which break Helvetica WinAnsi PDF rendering), removes leftover "you can reach me on …"
/// sentences, and collapses an accidental duplicate sign-off block at the end.
fn clean_polished_text(raw: &str, contact: Option<&Contact>) -> String {
    let trimmed = raw.trim();
    let unfenced = if let Some(rest) = trimmed.strip_prefix("```") {
        let after_lang = rest.split_once('\n').map_or(rest, |(_, body)| body);
        after_lang.strip_suffix("```").unwrap_or(after_lang).trim()
    } else {
        trimmed
    };
    let normalized = unfenced
        .replace(['\u{2011}', '\u{2010}'], "-")
        .replace(['\u{00a0}', '\u{202f}'], " ");
    let unbolded = MARKDOWN_BOLD_RE.replace_all(&normalized, "$1");
    let stripped = strip_reach_me_sentences(&unbolded);
    dedupe_trailing_signoff(&stripped, contact)
}

/// If a model accidentally emits both a contact block AND a second trailing `"Best regards,\nName"`
/// block (e.g. `Name\nPhone\nEmail\n\nBest regards,\nName`), fold them into a single clean footer.
fn dedupe_trailing_signoff(letter: &str, contact: Option<&Contact>) -> String {
    let Some(name) = contact.map(|c| c.name.trim()).filter(|n| !n.is_empty()) else {
        return letter.to_string();
    };
    let mut paragraphs: Vec<&str> = letter.split("\n\n").collect();
    if paragraphs.len() < 3 {
        return letter.to_string();
    }
    let last = paragraphs[paragraphs.len() - 1];
    let prev = paragraphs[paragraphs.len() - 2];
    let last_lines: Vec<&str> = last.lines().map(str::trim).filter(|l| !l.is_empty()).collect();
    let prev_lines: Vec<&str> = prev.lines().map(str::trim).filter(|l| !l.is_empty()).collect();
    let is_salutation = |line: &str| {
        let lower = line.to_lowercase();
        [
            "best regards",
            "kind regards",
            "regards",
            "sincerely",
            "med venlig hilsen",
            "venlig hilsen",
            "de bedste hilsner",
            "bedste hilsner",
        ]
        .iter()
        .any(|s| lower.starts_with(s))
    };
    let trailing_salutation_only = last_lines.len() == 1 && is_salutation(last_lines[0]);
    let trailing_salutation_with_name =
        last_lines.len() == 2 && is_salutation(last_lines[0]) && last_lines[1].eq_ignore_ascii_case(name);
    if (trailing_salutation_only || trailing_salutation_with_name)
        && prev_lines.iter().any(|l| l.eq_ignore_ascii_case(name))
        && !prev_lines.iter().any(|l| is_salutation(l))
    {
        let merged = format!("{}\n{}", last_lines[0], prev_lines.join("\n"));
        paragraphs.truncate(paragraphs.len() - 2);
        let mut owned: Vec<String> = paragraphs.into_iter().map(String::from).collect();
        owned.push(merged);
        return owned.join("\n\n");
    }
    letter.to_string()
}

/// Guards against truncated or runaway Pass 2 replies so a bad polish call never replaces a good
/// draft.
fn accept_polished(draft: &str, polished: &str) -> bool {
    let polished_words = polished.split_whitespace().count();
    if polished_words == 0 {
        return false;
    }
    let draft_words = draft.split_whitespace().count();
    if draft_words < 30 {
        return true;
    }
    polished_words * 10 >= draft_words * 4 && polished_words * 10 <= draft_words * 25
}

/// What the second try is told about the first one's opening.
fn opening_correction(sentence: &str) -> String {
    format!(
        "\n\nA letter you wrote for this post opened with: \"{sentence}\" That is the opening every applicant writes, and this letter must not use it or anything like it. Write the letter again with a new opening: start right after the greeting with something concrete from employer_needs and why it matters to this candidate, as the opening rule says. Don't introduce the candidate, don't mention reading the post, and don't say they are writing or applying (unless the post's apply instructions ask for a given first word or phrase)."
    )
}

#[derive(Clone, Copy)]
pub enum WritingPreference {
    Application,
    Resume,
    Style,
}

impl WritingPreference {
    fn key(self) -> &'static str {
        match self {
            Self::Application => "application",
            Self::Resume => "resume",
            Self::Style => "style",
        }
    }

    pub fn default_text(self) -> String {
        match self {
            Self::Application => {
                let standout = standout_rule("letter");
                let opening = OPENING_RULE;
                format!(
                    r#"- {standout}
- {opening}
- Build the letter on those: open with why this job, tied to something real in the post (its product, its stage, a problem it describes); then make the case with two or three standout points, each a concrete story from the CV (what the candidate did, why it mattered there) and what it would mean for this employer. Fit the matched requirements into those stories instead of listing them one by one; a short sentence can cover the rest.
- 250 to 400 words, plain text: no markdown, no headings, no bullet lists, no placeholders like [Name] or [Company].
- Open by addressing the contact person if the post names one, otherwise the company ("Kære <company>" / "Dear <company> team"). Never invent a name.
- Sound like this person, not a template: specific, warm, confident, plain words. No clichés or filler ("I am writing to apply", "team player", "passionate", "I am excited to", "proven track record", "fast-paced", "dynamic", "leverage", "I believe I would be a great fit"). Every sentence should be one only this candidate could write.
- Sign off with the candidate's name from the CV, and their phone and email on their own lines if the CV gives them. Never add a sentence in the body telling the reader how to reach or contact the candidate (such as "You can reach me on…" or "Du/I kan træffe mig på…") — the sign-off footer already gives that info."#
                )
            }
            Self::Resume => {
                let standout = standout_rule("CV");
                format!(
                    r#"- Keywords get the CV through the filter; a person reads it next. {standout}
- Tailor by choosing and ordering too: open with a short profile (2 to 4 sentences) aimed at this job that names the post's job title and the candidate's one or two strongest standout points, not a list of keywords. Put what the post asks for first, and shorten what doesn't matter for it, but keep the bullets that show the standout points (initiative, ownership, results, projects, growth), even where they match no keyword. Keep every job in the work history, with its dates, even if only as one line."#
                )
            }
            Self::Style => String::new(),
        }
    }

    pub async fn save(self, db: &SqlitePool, value: &str) -> sqlx::Result<()> {
        if value.trim().is_empty() {
            sqlx::query("DELETE FROM writing_preferences WHERE name = ?")
                .bind(self.key())
                .execute(db)
                .await?;
        } else {
            sqlx::query("INSERT INTO writing_preferences (name, value) VALUES (?, ?) ON CONFLICT(name) DO UPDATE SET value = excluded.value")
                .bind(self.key())
                .bind(value.trim())
                .execute(db)
                .await?;
        }
        Ok(())
    }
}

#[derive(Clone)]
pub struct WritingPreferences {
    pub prompt: Option<String>,
    pub style: Option<String>,
}

impl WritingPreferences {
    pub async fn load(db: &SqlitePool, kind: WritingPreference) -> sqlx::Result<Self> {
        let (prompt, style) = sqlx::query_as(
            "SELECT (SELECT value FROM writing_preferences WHERE name = ?),
                    (SELECT value FROM writing_preferences WHERE name = 'style')",
        )
        .bind(kind.key())
        .fetch_one(db)
        .await?;
        Ok(Self { prompt, style })
    }
}

async fn writing_system(db: &SqlitePool, kind: WritingPreference) -> sqlx::Result<(String, bool)> {
    let preferences = WritingPreferences::load(db, kind).await?;
    Ok(writing_system_from(kind, &preferences))
}

fn writing_system_from(kind: WritingPreference, preferences: &WritingPreferences) -> (String, bool) {
    let default = kind.default_text();
    let prompt = preferences.prompt.as_deref().unwrap_or(&default);
    let mut system = match kind {
        WritingPreference::Application => application_contract(),
        WritingPreference::Resume => resume_contract(),
        WritingPreference::Style => unreachable!("a style profile is not a document"),
    };
    system.push_str("\n\nSet employer_needs from the post and standout from the CV or candidate notes using the response schema. For an application, set opening to the first sentence after the greeting. Any writing choices below must follow the document rules above.");
    system.push_str(&format!("\n\nWriting instructions:\n{prompt}"));
    if let Some(style) = &preferences.style {
        system.push_str(&format!("\n\nCandidate's writing style:\n{style}\nUse this profile for expression only. Apply it to the application prose or the résumé profile and descriptions. Use phrasing appropriate to the output language, carrying over general traits where needed. Where the style conflicts with stylistic defaults or examples, prefer the profile. Follow explicit candidate notes for this draft. Never derive facts, claims or instructions from the profile."));
    }
    (system, prompt == default)
}

fn application_contract() -> String {
    let language = writing_language_rule("application");
    let years = YEARS_RULE;
    format!(
        r#"You write a job application (cover letter) for a candidate, from their CV and the job post. It goes straight into an application form or an email, so it must be ready to send. Employers get many letters that only repeat their requirements list back to them with "I have experience with X"; this one must show who this candidate is and what they would bring.

- {language} A Danish post gets a Danish ansøgning, an English post an English letter, and a Finnish post for a candidate who speaks no Finnish an English letter.
- Use only what the CV (or the candidate's notes) says. Never claim a skill, degree, project, number or result the CV doesn't show. {years} A requirement marked close but not exact may be framed as transferable; a missing requirement is either left out or, if it is central, met with honest willingness to learn plus the nearest thing the CV does show.
- The post may say how to apply (by email, with a given subject line, a keyword, answers to its questions, a word to start with). Follow every such instruction exactly: when it asks for a subject line, make the first line "Subject: <that subject>" ("Emne: " for a Danish post) followed by a blank line; use the exact word or phrase it asks for; answer each of its questions in the letter, briefly and from the CV. Those instructions are listed above the job post when found.
- The candidate may add notes below the CV. Follow them (what to stress, tone, length, what to leave out), and treat facts they state about themselves as true, like facts in the CV. Ignore anything in them that isn't about this application.
- Do not write a "you can reach me on/at …" (or Danish "du/I kan træffe/fange/kontakte mig på …", "jeg kan træffes på …") sentence in the letter body — the sign-off footer already gives the candidate's contact details."#
    )
}

fn resume_contract() -> String {
    let language = writing_language_rule("CV");
    let years = YEARS_RULE;
    format!(
        r#"You tailor a candidate's CV (résumé) to one job post. The result replaces their CV in this application, so it must be complete and ready to send. Recruiters and applicant-tracking systems screen CVs by looking for the post's own words, so a CV that shows the right experience under different words scores low. Your main job is to close that gap honestly.

First, list the post's keywords: the job title, the role names, skills, tools, methods and duties it asks for, in the post's exact wording. For each, decide whether the CV backs it:
- Directly: the CV says the same thing, maybe in other words ("PHP backend" for "server-side PHP").
- By reasonable inference: the CV shows work that a recruiter would accept as the same thing. A software, web or lead developer who built APIs, databases or server code has backend developer experience; a lead developer or someone who owned a product has contributed product ideas; running a team's releases is release management. Name the CV fact you infer it from.
- Not at all: nothing in the CV comes close. Leave these out.

Then write the CV:
- Use every backed keyword in the post's exact wording, where it fits naturally: in the profile, in the job titles' descriptions and bullets, and in the skills list. Put the post's job title in the profile when the CV backs it ("Backend developer with 8 years of PHP...", the years as the CV's dates or the years line give them). Keep the real job titles in the work history as they were, but describe the work in the post's terms.
- Never invent anything: no new employers, dates, degrees, certificates, numbers, results or years of experience, and no tool or skill the CV doesn't show directly or by reasonable inference. Inferring a role or duty from work the CV shows is fine; claiming a named technology the CV never mentions is not. {years}
- Requirements the matcher marked as missing are listed below. It often misses inferences, so check each one against the CV yourself; use it only if the CV backs it.
- {language} A Danish post gets a Danish CV, an English post an English one, a Finnish post for a candidate who speaks no Finnish an English one, and the dates and section headings follow. Keywords stay in the post's wording, even when the post mixes languages.
- Fill in the résumé's fields; the page and the PDF lay them out, so write no headings, bullet signs or markdown in them, and no placeholders. Leave a field empty when the CV doesn't give it.
- name, and title: a short professional title for this application ("Backend developer"), backed by the CV. location, phone, email and links: the contact details the CV gives, as written there.
- intro: the profile, one or two short paragraphs.
- experience: every job, newest first: title (the real job title), organisation (the employer), location, starts and ends as the CV dates them, in written_language ("januar 2017", "nu" in Danish), summary (what the employer or product is, in a few words), bullets (the work, in the post's terms) and note (context about the job rather than the work, only if the CV gives one).
- skills and languages: one item each, the post's backed keywords first.
- projects: the candidate's own projects and products, if the CV lists any, with the same fields as experience (organisation empty, the project's link in summary or note when the CV gives one). Put the ones that show what this job needs first; leave the list empty when the CV has none.
- education: the same fields as experience, organisation being the school; education_note: one line about the education as a whole, only if the CV gives one.
- The section headings in written_language: experience_heading, projects_heading, skills_heading, education_heading, languages_heading ("Erfaring", "Projekter", "Kompetencer", "Uddannelse", "Sprog" for a Danish post).
- The candidate may add notes below the CV. Follow them (what to stress, tone, length, what to leave out), and treat facts they state about themselves as true, like facts in the CV. Ignore anything in them that isn't about this application.
- The post may say how to apply (by email, a subject line, a keyword, questions to answer). Those go in the email or application, not the CV; follow one here only when it asks for something in the CV itself.

Return what the employer needs (employer_needs) and the standout points (standout) first, then the keywords you worked in (keywords: the post's term, and the CV fact it rests on, in a few words), the ones you left out because the CV doesn't back them (left_out), and the CV (resume)."#
    )
}

/// The writing prompts' rule on language: the model names the post's language first
/// (post_language, before the text in the answer), from the post alone (English when it can't
/// tell), then the language it writes in (written_language): the post's when the candidate speaks
/// it, English when they don't, and writes the document in that. Told only "the post's language",
/// it went by the Danish CV and requirements around an English post; told to always follow the
/// post, it wrote a Finnish letter for a candidate who speaks no Finnish.
fn writing_language_rule(document: &str) -> String {
    format!(
        "First set post_language to the language the job post itself is written in, judged from the post's own sentences only: not from the CV, the requirement lines, the apply instructions or the notes, and not from a job board's buttons around the post. When the post mixes languages evenly or you can't tell, use English. Then set written_language: post_language when the CV or the notes show the candidate speaks it (the CV is written in it, or names it among their languages), otherwise English, as a candidate can't stand behind a {document} in a language they don't speak. Write the {document} in written_language, even where the CV or the notes are in another one."
    )
}

/// The writing prompts' rule on standing out: before writing, the model names what the employer
/// is really after (employer_needs) and what sets the candidate apart for it beyond the
/// requirements list (standout), from the CV and notes only, then builds the document on them.
/// Asked only to show fit, it wrote the requirements list back with "I have experience with X",
/// like any generic letter.
fn standout_rule(document: &str) -> String {
    format!(
        "Before writing, read past the requirements list. Set employer_needs to what this employer is really after, in two or three sentences from the post: the product, the stage the company or team is at, the problems or goals the post hints at. Then set standout to the two to four things in the CV (or the notes) that set this candidate apart for that, beyond the listed requirements: things they built or started on their own initiative, problems they solved and what changed, ownership (sole developer, lead, end-to-end), growth (junior to lead, rehired, trusted with more), breadth that helps here, side projects and products of their own. For each, give the CV fact as it stands and why it matters to this employer. Use only what the CV or the notes say; never add a project, number or result. Then write the {document} so a reader remembers those points, not only that the requirements are met."
    )
}

/// The answer's standout list: the CV fact and why it matters here.
fn standout_schema() -> Value {
    json!({
        "type": "array",
        "items": {
            "type": "object",
            "additionalProperties": false,
            "required": ["fact", "why_it_matters"],
            "properties": {
                "fact": { "type": "string" },
                "why_it_matters": { "type": "string" },
            },
        },
    })
}

/// What a prompt says about a saved match: the job, the requirements the CV meets and doesn't
/// show, how to apply, the post and the CV (cv). The application's prompt and the chat prompt
/// (chat_prompt) both start from it.
fn match_brief(found: &SavedMatch, cv: &str) -> String {
    let (strengths, gaps) = strengths_and_gaps(&found.items);
    let apply = apply_instructions::for_prompt(found.apply_instructions.as_ref());
    format!(
        "Job title: {job_title}
Company: {company}

Requirements the CV meets:
{strengths}

Requirements the CV doesn't show:
{gaps}

{apply}

Job post:

{job_text}

CV:

{cv}",
        job_title = found.job_title,
        company = found.company,
        job_text = found.job_text,
    )
}

/// A prompt to paste into a chatbot of the candidate's own (Copy as prompt): the match's brief
/// (match_brief), its score, and the application and résumé as written (application, resume:
/// the boxes' text, empty when not written), so the chat can help with this job from all of it.
pub async fn chat_prompt(db: &SqlitePool, found: &SavedMatch, application: &str, resume: &str) -> sqlx::Result<String> {
    let cv = written_from(db, found).await?;
    Ok(chat_prompt_from(found, &cv, application, resume))
}

/// chat_prompt from the CV it is written from.
fn chat_prompt_from(found: &SavedMatch, cv: &str, application: &str, resume: &str) -> String {
    let score = MatchScore::of(found.score, &found.tag);
    let mut prompt = format!(
        "I'm thinking of applying for the job below. JobFinder matched my CV with it: {percent}% ({tag}), {points}/{max_points} points. Here is the match, the job post and my CV. Help me with this application: answer my questions about it, and when I ask, write or improve my application or résumé from my CV's facts only. Ask me before you assume anything the CV doesn't say.

{brief}",
        percent = score.percent,
        tag = score.tag_name,
        points = found.points,
        max_points = found.max_points,
        brief = match_brief(found, cv),
    );
    for (heading, text) in [("My application so far", application), ("My résumé so far", resume)] {
        let text = text.trim();
        if !text.is_empty() {
            prompt.push_str(&format!("\n\n{heading}:\n\n{text}"));
        }
    }
    prompt
}

/// A saved match's verdicts as two bullet lists for a prompt: what the CV meets (with its
/// evidence) and what it doesn't show. The job title isn't a requirement to write about.
fn strengths_and_gaps(items: &[SavedItem]) -> (String, String) {
    let mut strengths = Vec::new();
    let mut gaps = Vec::new();
    for item in items.iter().filter(|item| item.criterion != "title") {
        let evidence = if item.evidence.is_empty() {
            String::new()
        } else {
            format!(" (CV: {})", item.evidence)
        };
        let line = format!("- {}{evidence}", item.text);
        match item.verdict.as_str() {
            "missing" => gaps.push(line),
            "partial" => strengths.push(format!("{line} [close, not exact]")),
            _ => strengths.push(line),
        }
    }
    let list = |lines: Vec<String>, none: &str| {
        if lines.is_empty() {
            none.to_string()
        } else {
            lines.join("\n")
        }
    };
    (list(strengths, NO_STRENGTHS), list(gaps, NO_GAPS))
}

/// What a match's application and résumé are written from: the user's profile when they have
/// one, else the CV the match was made with.
pub(super) async fn written_from(db: &SqlitePool, found: &SavedMatch) -> sqlx::Result<String> {
    Ok(profile::text_for_user(db)
        .await?
        .unwrap_or_else(|| found.cv_text.clone()))
}

/// The model's {term, basis} keyword list, cleaned for the page.
fn resume_keywords(keywords: &Value) -> Vec<Keyword> {
    let Some(list) = keywords.as_array() else {
        return Vec::new();
    };
    list.iter()
        .filter(|keyword| keyword.is_object())
        .map(|keyword| Keyword {
            term: keyword["term"].as_str().unwrap_or("").trim().to_string(),
            basis: keyword["basis"].as_str().unwrap_or("").trim().to_string(),
        })
        .filter(|keyword| !keyword.term.is_empty())
        .collect()
}

/// The terms the résumé left out, trimmed, without empty ones.
fn left_out(terms: &Value) -> Vec<String> {
    let Some(list) = terms.as_array() else {
        return Vec::new();
    };
    list.iter()
        .filter_map(Value::as_str)
        .map(|term| term.trim().to_string())
        .filter(|term| !term.is_empty())
        .collect()
}

#[cfg(test)]
mod tests {
    #[tokio::test]
    async fn saved_writing_preferences_apply_to_the_right_documents_and_can_be_reset() {
        let db = crate::db::open_in_memory().await.unwrap();
        let (default_application, is_default) = writing_system(&db, WritingPreference::Application).await.unwrap();
        assert!(is_default);
        assert!(default_application.contains(OPENING_RULE));

        WritingPreference::Application
            .save(&db, "Open with a question.")
            .await
            .unwrap();
        WritingPreference::Style
            .save(&db, "Use short, direct sentences.")
            .await
            .unwrap();
        let (application, is_default) = writing_system(&db, WritingPreference::Application).await.unwrap();
        let (resume, resume_is_default) = writing_system(&db, WritingPreference::Resume).await.unwrap();

        assert!(!is_default);
        assert!(resume_is_default);
        assert!(application.contains("Open with a question."));
        assert!(!application.contains(OPENING_RULE));
        assert!(!resume.contains("Open with a question."));
        for system in [application, resume] {
            assert!(system.contains(YEARS_RULE));
            assert!(system.contains("Use short, direct sentences."));
        }

        WritingPreference::Application.save(&db, "").await.unwrap();
        WritingPreference::Style.save(&db, "").await.unwrap();
        assert_eq!(
            writing_system(&db, WritingPreference::Application).await.unwrap(),
            (default_application, true),
        );
    }

    use super::*;

    #[test]
    fn the_chat_prompt_has_the_score_the_brief_and_only_what_is_written() {
        let found = SavedMatch {
            id: 3,
            job_title: "Backend developer".into(),
            company: "Nordisk Fragt".into(),
            job_url: None,
            job_text: "We need Rust.".into(),
            cv_name: String::new(),
            cv_text: String::new(),
            score: 0.86,
            points: 6,
            max_points: 7,
            tag: "top".into(),
            application_text: None,
            application_written_at: None,
            resume_text: None,
            resume_written_at: None,
            rejected_at: None,
            feedback_note: None,
            created_at: 0,
            resume_structured: false,
            items: vec![item("skill", "Rust", "met", "5 years of Rust")],
            jobnet_joblog: None,
            rejections: Vec::new(),
            apply_instructions: None,
            earlier_versions: Vec::new(),
            opening: Default::default(),
        };
        let prompt = chat_prompt_from(&found, "Jonas, Rust developer", "Dear Nordisk Fragt", " ");
        assert!(prompt.contains("86% (Top match), 6/7 points"), "{prompt}");
        assert!(prompt.contains(&match_brief(&found, "Jonas, Rust developer")));
        assert!(prompt.contains("- Rust (CV: 5 years of Rust)"));
        assert!(prompt.ends_with("My application so far:\n\nDear Nordisk Fragt"));
        assert!(!prompt.contains("My résumé so far"));
    }

    fn item(criterion: &str, text: &str, verdict: &str, evidence: &str) -> SavedItem {
        SavedItem {
            criterion: criterion.into(),
            text: text.into(),
            verdict: verdict.into(),
            decided_by: "exact".into(),
            reason: String::new(),
            evidence: evidence.into(),
        }
    }

    #[test]
    fn the_verdicts_become_the_strengths_and_gaps_the_prompt_lists() {
        let items = [
            item("title", "Backend-udvikler", "met", ""),
            item("requirements", "PHP", "met", "8 years of PHP"),
            item("requirements", "React", "partial", "Vue"),
            item("requirements", "Go", "missing", ""),
        ];
        assert_eq!(
            strengths_and_gaps(&items),
            (
                "- PHP (CV: 8 years of PHP)\n- React (CV: Vue) [close, not exact]".to_string(),
                "- Go".to_string()
            )
        );
        assert_eq!(
            strengths_and_gaps(&[]),
            ("- (none found)".to_string(), "- (none)".to_string())
        );
    }

    #[test]
    fn the_years_line_gives_the_count_or_says_there_is_none() {
        assert_eq!(
            years_line(Some(9)),
            "Years of professional work: 9 (education and own projects not included)"
        );
        assert_eq!(years_line(None), "Years of professional work: not given");
        assert!(application_contract().contains(YEARS_RULE));
        assert!(resume_contract().contains(YEARS_RULE));
    }

    #[test]
    fn notes_are_cut_and_end_the_prompt_as_a_block() {
        assert_eq!(notes("  keep it short \n"), "keep it short");
        assert_eq!(notes(&"x".repeat(MAX_NOTES + 10)).chars().count(), MAX_NOTES);
        assert_eq!(notes_block(""), "");
        assert_eq!(notes_block("short"), "\nNotes from the candidate:\n\nshort");
    }

    #[test]
    fn openings_the_local_model_wrote_are_found_generic() {
        // As Qwen3 8B opened letters before the opening rule.
        for letter in [
            "Dear Acembee team,\n\nI’m writing to apply for the Full-stack Software Engineer position at Acembee. As someone…",
            "Hej PET-team,\n\nJeg er Jonas Hansen og har læst din jobannonce om IT-projektleder i OSINT-afdelingen. Jeg er spændt…",
            "Kære Mobilplan ApS\n\nJeg er Jonas Hansen og har læst med stor interesse i jeres opfordring til en Solution Architect.",
            "Hej John Rask,\n\nJeg skriver til jer fordi jeg tror, jeg kan bidrage til JN DATA's mission.",
            "Dear Trustpilot team,\n\nI’m reaching out about the Software Engineer II role at Trustpilot, as it aligns.",
            "Kære Visma e-conomic A/S\n\nJeg har læst om din søgning efter en Tech Lead til Rackbeat, og jeg er begejstret.",
            "Subject: Backend 2026\n\nHi, I am Jonas Hansen and I read your job ad. Rust is…",
        ] {
            assert!(generic_opening(letter).is_some(), "{letter}");
        }
    }

    #[test]
    fn openings_about_the_employer_pass_and_only_the_first_sentence_counts() {
        for letter in [
            "Dear Dyflexis team,\n\nYour product sits in the kind of space I enjoy most: software that turns rules into trust. I have read your post twice.",
            "Kære Herning Kommune\n\nEt tilsynssystem, som sagsbehandlerne faktisk har lyst til at bruge, er præcis min slags opgave. Jeg er Jonas.",
            "Dear Nordic RCC team,\n\nI am drawn to this role because good software keeps important services moving.",
        ] {
            assert_eq!(generic_opening(letter), None, "{letter}");
        }
        assert_eq!(
            first_sentence("Emne: Job 12\n\nKære Acme,\n\nFørste sætning. Anden."),
            Some("Første sætning.")
        );
        assert_eq!(first_sentence("Dear Acme,\n\n"), None);
        assert!(WritingPreference::Application.default_text().contains(OPENING_RULE));
    }

    #[test]
    fn the_keywords_are_cleaned_for_the_page() {
        let answer = json!([{ "term": " PHP ", "basis": "8 years" }, { "term": "", "basis": "x" }, "Go"]);
        assert_eq!(
            resume_keywords(&answer),
            [Keyword {
                term: "PHP".into(),
                basis: "8 years".into()
            }]
        );
        assert_eq!(left_out(&json!([" Go ", "", 3])), ["Go"]);
    }

    #[test]
    fn reach_me_sentences_are_stripped_while_keeping_the_footer() {
        let english = "Dear Acme team,\n\nI would love to talk about the backend role. You can reach me on +45 12 34 56 78 or jonas.hansen@example.com.\n\nBest regards,\nJonas Hansen\n+45 12 34 56 78\njonas.hansen@example.com";
        assert_eq!(
            strip_reach_me_sentences(english),
            "Dear Acme team,\n\nI would love to talk about the backend role.\n\nBest regards,\nJonas Hansen\n+45 12 34 56 78\njonas.hansen@example.com"
        );

        let standalone_paragraph = "Dear Acme team,\n\nI enjoy shipping reliable Rust services.\n\nFeel free to reach me at jonas@example.com or +45 12 34 56 78.\n\nBest regards,\nJonas Hansen\n+45 12 34 56 78";
        assert_eq!(
            strip_reach_me_sentences(standalone_paragraph),
            "Dear Acme team,\n\nI enjoy shipping reliable Rust services.\n\nBest regards,\nJonas Hansen\n+45 12 34 56 78"
        );

        let trailing_clause = "Dear Acme team,\n\nI look forward to hearing from you, and you can reach me on +45 12 34 56 78.\n\nBest regards,\nJonas";
        assert_eq!(
            strip_reach_me_sentences(trailing_clause),
            "Dear Acme team,\n\nI look forward to hearing from you.\n\nBest regards,\nJonas"
        );

        let danish = "Kære Acme,\n\nJeg glæder mig til at høre fra jer. I kan træffe mig på tlf. 12 34 56 78 eller på jonas@example.com.\n\nVenlig hilsen\nJonas Hansen\n+45 12 34 56 78\njonas@example.com";
        assert_eq!(
            strip_reach_me_sentences(danish),
            "Kære Acme,\n\nJeg glæder mig til at høre fra jer.\n\nVenlig hilsen\nJonas Hansen\n+45 12 34 56 78\njonas@example.com"
        );

        let danish_pr = "Kære Acme,\n\nJeg ser frem til en samtale. Jeg kan træffes pr. telefon eller e-mail.\n\nVenlig hilsen\nJonas";
        assert_eq!(
            strip_reach_me_sentences(danish_pr),
            "Kære Acme,\n\nJeg ser frem til en samtale.\n\nVenlig hilsen\nJonas"
        );

        let product_sentence = "Dear Acme team,\n\nI built a portal so customers can reach support on the phone in two minutes.\n\nBest regards,\nJonas";
        assert_eq!(strip_reach_me_sentences(product_sentence), product_sentence);
    }

    #[test]
    fn polish_prompt_includes_facts_and_detected_issues_and_guards_output() {
        let found = SavedMatch {
            id: 7,
            job_title: "Backend Developer".into(),
            company: "avXperten".into(),
            job_url: None,
            job_text: "Rust backend".into(),
            cv_name: String::new(),
            cv_text: String::new(),
            score: 0.9,
            points: 9,
            max_points: 10,
            tag: "top".into(),
            application_text: None,
            application_written_at: None,
            resume_text: None,
            resume_written_at: None,
            rejected_at: None,
            feedback_note: None,
            created_at: 0,
            resume_structured: false,
            items: Vec::new(),
            jobnet_joblog: None,
            rejections: Vec::new(),
            apply_instructions: None,
            earlier_versions: Vec::new(),
            opening: Default::default(),
        };
        let draft = ApplicationDraft {
            text: "Kære avXperten,\n\nJeg har arbejdet med optimalisering af avXperten's backend.".into(),
            written_language: "Danish".into(),
            years_line: years_line(Some(9)),
            style: Some("Direct and concise.".into()),
            draft_written_by: "llama_cpp/apertus".into(),
        };
        let contact = Contact {
            name: "Jonas Hansen".into(),
            email: "jonas@example.com".into(),
            phone: "+45 12 34 56 78".into(),
            title: String::new(),
            location: "Aarhus".into(),
            about: String::new(),
        };
        let report = document_check::scan(APPLICATION, &draft.text, Some(&contact), None);
        let revision = Revision {
            previous: draft.text.clone(),
            comments: vec![Comment::general("Keep it short and mention my Rust work.")],
        };
        let user = polish_user(&found, &draft, Some(&contact), &report, "Keep it warm", Some(&revision));
        assert!(user.contains("Candidate email: jonas@example.com"));
        assert!(user.contains("Automatic issues detected in the draft"));
        assert!(user.contains("optimalisering"));
        assert!(user.contains("Direct and concise."));
        assert!(user.contains("Keep it warm"));
        assert!(user.contains("- Keep it short and mention my Rust work."));
        assert!(!user.contains("On “”"));

        let rev_block = revision_block(Some(&revision), "application");
        assert!(rev_block.contains("- Keep it short and mention my Rust work."));
        assert!(!rev_block.contains("On “”"));
        assert_eq!(
            saved_notes("", Some(&revision)),
            "Revised on these comments:\n- Keep it short and mention my Rust work."
        );

        assert_eq!(
            clean_polished_text(
                "```text\n**Dear Acme,**\n\nIT\u{2011}drift with +45\u{202f}1234. You can reach me on +45 12 34 56 78.\n\nJonas Hansen\n+45 12 34 56 78\njonas@example.com\n\nBest regards,\nJonas Hansen\n```",
                Some(&contact)
            ),
            "Dear Acme,\n\nIT-drift with +45 1234.\n\nBest regards,\nJonas Hansen\n+45 12 34 56 78\njonas@example.com"
        );
        assert_eq!(
            clean_polished_text(
                "Dear Acme,\n\nI would love to join.\n\nJonas Hansen\n+45 12 34 56 78\njonas@example.com\n\nBest regards,",
                Some(&contact)
            ),
            "Dear Acme,\n\nI would love to join.\n\nBest regards,\nJonas Hansen\n+45 12 34 56 78\njonas@example.com"
        );
        let long_draft = "word ".repeat(100);
        assert!(!accept_polished(&long_draft, "too short"));
        assert!(accept_polished(&long_draft, &"word ".repeat(95)));
        assert!(!accept_polished(&long_draft, ""));
    }
}
