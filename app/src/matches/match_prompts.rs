//! The three language-model reads the matching runs on: a job post into its requirements list, a CV
//! into a profile, and a verdict on each requirement the taxonomy couldn't decide. Each takes the
//! Llm to call, so the caller decides which key it runs on.

use serde::Deserialize;
use serde_json::{Value, json};

use super::{Job, Profile, seniority};
use crate::llm::{Effort, Llm, LlmException};

const READ_JOB: &str = r#"You read job posts (often Danish) for a candidate and list what the employer asks for. Use only what the post says.

requirements is one list of what a candidate must or should have. Keep each entry atomic: one skill, tool, language, certificate, education, amount of experience or trait ("Erfaring med PHP og Laravel" is two entries).
- value names it as the post does, without qualifiers like "erfaring med" or "kendskab til".
- kind: skill, education, certificate, experience, language, soft_skill for personal traits ("selvstændig", "god til at samarbejde"), or location for where the candidate must live or show up. Hybrid and on-site jobs require a location entry even when attendance is stated only in a label. Include the workplace named for this role and the attendance required ("On site in Aarhus 3 days a week"). If the office location is unstated, say so in value ("Hybrid work; office location not stated"). A mailing address by itself is no attendance requirement. Fully remote work has no office requirement, but a stated residency restriction still counts. Ignore locations and work arrangements for other listings on the page.
- required is false for nice-to-haves ("en fordel", "gerne", "a plus").
- Alternatives share an alt_group label ("pædagog eller pædagogisk assistent": two entries, alt_group "a"; "uddannet kok eller 5 års erfaring": an education and an experience entry, alt_group "b"); alt_group is empty otherwise.
- min_years: the years of experience asked for ("et par år" = 2, "flere års" = 3, none stated = 0).
- For a duration, retain its exact scope in value ("5+ years in backend development", "at least 2 years in a senior role making architecture decisions"). Keep separate thresholds separate. Use a generic years-of-experience value only when the post asks for total professional experience.
- min_level: the level asked for, in English, when the post states one ("flydende" = "fluent", "modersmål" = "native", "kandidat" = "master's degree", "senior"); empty otherwise.

working_language: the language the job is done in, named in English ("Danish", "English", "Finnish"). It is the language the post's own sentences are written in, even when the post never asks for it: a post in Finnish expects a Finnish speaker. Only when the post names another working language ("our working language is English", "you don't need to speak Danish") is it that one. Judge it from the post's own text, not from a job board's buttons around it.

level: the career level the post is for, when it says so: "student" (studiejob, studentermedhjælper, elev, lærling), "intern" (praktik, internship), "graduate" (nyuddannet, trainee), "junior", "senior" or "lead" (lead, principal, teamleder); empty when it states none or several.

field: the role's functional field or discipline in English, a few words ("software development", "civil construction, earthworks and sewer", "elder care", "retail"). Name the role's own craft rather than the employer's industry when they differ (a software developer at a construction company is "software development"); empty when the post doesn't say.

responsibilities: at most 6, a few words each.
job_title_en and english: the job title and each value in English (the same text when it already is English).
If the text is not a job post (for example a loading placeholder, cookie notice, error page or expired archive notice), leave job_title, job_title_en, company, field, requirements and responsibilities empty."#;

const READ_CV: &str = r#"You read a CV and list what it shows the candidate can do. Use only what the CV says or directly shows: a bullet like "Upgraded Symfony from 6 to 7" shows Symfony and PHP.

Keep each skill atomic (one technology, tool, method or language per item) and name it as commonly written ("Laravel", "Kubernetes", "CI/CD").
Name each list by the kind of term it holds: title (job titles held), skill, language, certificate (certifications), education.
experience_years: total years of professional work, from the dates of the jobs only: not education, studies or the candidate's own projects, and overlapping jobs counted once.
location: where the candidate lives, as the CV gives it (town and postcode as written); empty when it doesn't say.
Include the languages the CV is written in or names.
text_en: the whole CV as plain English text, translated if it is in another language, otherwise as given; keep every fact, drop layout."#;

const JUDGE: &str = r#"You judge whether a candidate meets job requirements, from their CV alone.

First, compare the fields:
- candidate_field: the functional field(s) or discipline(s) shown by the CV's work, skills or education, in a few English words (e.g. "software development").
- job_field: the functional field or discipline of this job role itself, in a few English words — not the employer's industry when the role is in another discipline (a software developer at a construction company is "software development", whereas a project manager for earthworks and sewer is "civil construction, earthworks and sewer").
- role_field_fit:
  - "same" when the CV shows work, skills or education in job_field,
  - "adjacent" when the CV is in a closely related field where core craft transfers (e.g. software development for DevOps, QA automation, solutions architecture or IT project management),
  - "unrelated" when the job is in a completely different field (e.g. software development vs. construction, civil engineering, earthworks/sewer, healthcare, retail, warehousing or hospitality).

Then, for each requirement say:
- "met" when the CV shows it (directly, or through something that clearly includes it: Laravel shows PHP),
- "partial" when the CV shows something close or transferable in the same or an adjacent field (Vue for React, Symfony for Laravel),
- "missing" when the CV shows nothing relevant.

For a job title, both the role and the field must match. It is "met" only for the same or equivalent role in the same field, "partial" only for a related role in the same or an adjacent field, and "missing" whenever role_field_fit is "unrelated".
Leadership, management, project management and coordination do NOT transfer across unrelated fields: being a tech lead or leading software development is "missing" (neither "met" nor "partial") for leading a team, managing projects or supervising staff in an unrelated field (such as construction, civil engineering, healthcare, retail or logistics), and vice versa.
Judge responsibilities and experience in the context of job_field against concrete past duties in that field; when role_field_fit is "unrelated", domain-bound and leadership/management responsibilities or experience are "missing". Never add the job's duties, industry or working methods to the CV evidence.
For a named tool or framework, a different tool can be partial if it is transferable. Kubernetes alone does not demonstrate Docker. Laravel shows PHP, but Laravel alone does not show Symfony when Symfony is required.
For a minimum number of years, count only relevant dated work or use a stated duration in that exact scope. Count overlapping periods once. Give partial when the CV shows relevant work but the duration is unclear or falls short. Total career years do not establish years in a particular role, activity or technology.

A location requirement is about where the candidate lives, against the place and commute the post asks for:
- "met" when they satisfy the residency restriction or live within an easy commute for the attendance required,
- "partial" when either place or the feasibility of the commute is unclear,
- "missing" when the candidate fails a stated residency restriction or the required on-site attendance clearly cannot be commuted to, including an impractical cross-country commute.
Use only the places given. Its reason names the known places and what still needs checking, if anything. Never guess an office location, remote eligibility or willingness to relocate.

A language requirement is about the languages the candidate speaks, judged from "The candidate's languages" line only: it lists the languages the original CV is written in or names. The CV below may be an English translation, so the language it is written in says nothing.
- "met" when that line names the language (at the level asked, if any; the CV may say the level),
- "partial" when the CV gives it at a lower level than asked, or the line names a closely related language the candidate could work in (Norwegian or Swedish for Danish),
- "missing" otherwise: a language is no skill to infer, and Danish is no Finnish.

Be strict: a guess is "missing". For each met or partial qualification, evidence must be a short verbatim substring copied directly from the CV text below — no surrounding quotes, bullets, preamble, translation, paraphrase, or ellipsis. For location and language, use the candidate information given above the CV. Leave evidence empty when missing. reason is one short sentence in English."#;

/// The longest answer each read may write, in tokens: about twice the longest a local model wrote
/// for it in the model bake-off, so one that repeats a list until its context is full stops in a
/// few minutes instead of at the call's time limit.
const READ_JOB_TOKENS: u32 = 4096;
/// A CV's read holds its whole text again in English (text_en), so a long CV takes more.
const READ_CV_TOKENS: u32 = 8192;
const JUDGE_TOKENS: u32 = 4096;

/// What judge() says where the CV doesn't say where the candidate lives.
const LIVES_NOT_STATED: &str = "not stated";

/// What judge() says where the CV's read found no languages.
const LANGUAGES_NOT_STATED: &str = "none stated";

/// A requirement the taxonomy couldn't decide, for the model to judge.
#[derive(Debug, Clone, PartialEq)]
pub struct Undecided {
    pub id: String,
    pub text: String,
    pub english: Option<String>,
    pub kind: String,
    pub min_years: Option<i64>,
}

/// The model's verdict on one requirement.
#[derive(Debug, Clone, PartialEq, Deserialize)]
pub struct Judged {
    pub id: String,
    pub verdict: String,
    #[serde(default)]
    pub evidence: String,
    #[serde(default)]
    pub reason: String,
}

/// The model's judgement on a job's undecided requirements, starting with the field comparison.
#[derive(Debug, Clone, Default, PartialEq, Deserialize)]
pub struct Judgement {
    #[serde(default)]
    pub candidate_field: String,
    #[serde(default)]
    pub job_field: String,
    #[serde(default)]
    pub role_field_fit: String,
    #[serde(default)]
    pub verdicts: Vec<Judged>,
}

/// A job post as { job_title, job_title_en, company, field, requirements, responsibilities, level,
/// working_language }. The post isn't translated: written first, a translation turned the
/// requirements' own words English.
pub async fn read_job(llm: &Llm, text: &str) -> Result<Job, LlmException> {
    let answer = llm
        .structured(
            READ_JOB,
            &format!("Job post:\n\n{text}"),
            &job_schema(),
            Effort::Low,
            READ_JOB_TOKENS,
        )
        .await?;
    shaped(answer, "job post").map(clean_job)
}

/// Drops placeholder strings models sometimes return instead of empty strings ("None", "N/A",
/// "Not available") when a page has no job post.
fn clean_job(mut job: Job) -> Job {
    clear_placeholder(&mut job.job_title);
    clear_placeholder(&mut job.job_title_en);
    clear_placeholder(&mut job.company);
    clear_placeholder(&mut job.field);
    job
}

fn clear_placeholder(text: &mut String) {
    let trimmed = text.trim();
    if trimmed.is_empty()
        || matches!(
            trimmed.to_lowercase().as_str(),
            "none"
                | "n/a"
                | "na"
                | "null"
                | "unknown"
                | "not available"
                | "not specified"
                | "not stated"
                | "ingen"
                | "ikke angivet"
                | "-"
        )
    {
        text.clear();
    }
}

/// A CV as a profile: { name, location, title, skill, language, certificate, education,
/// experience_years, responsibilities, text_en }.
pub async fn read_cv(llm: &Llm, text: &str) -> Result<Profile, LlmException> {
    let answer = llm
        .structured(
            READ_CV,
            &format!("CV:\n\n{text}"),
            &cv_schema(),
            Effort::Low,
            READ_CV_TOKENS,
        )
        .await?;
    shaped(answer, "CV")
}

/// The model's verdict on each requirement the taxonomy couldn't decide. location is where the
/// candidate lives (as the CV gives it), for location requirements; "" when it isn't known.
/// languages are the ones the original CV is written in or names (Profile::language), for
/// language requirements. cv_text is the original CV when available.
pub async fn judge(
    llm: &Llm,
    job: &Job,
    items: &[Undecided],
    cv_text: &str,
    location: &str,
    languages: &[String],
) -> Result<Judgement, LlmException> {
    let user = judge_user_prompt(job, items, cv_text, location, languages);
    let answer = llm
        .structured(JUDGE, &user, &judge_schema(), Effort::Medium, JUDGE_TOKENS)
        .await?;
    shaped::<Judgement>(answer, "verdicts")
}

fn judge_user_prompt(job: &Job, items: &[Undecided], cv_text: &str, location: &str, languages: &[String]) -> String {
    let list = items
        .iter()
        .map(|item| {
            let english = english_suffix(&item.text, item.english.as_deref());
            let minimum = item
                .min_years
                .filter(|&years| years > 0)
                .map_or_else(String::new, |years| format!(" (minimum {years} years in this scope)"));
            format!("- [{}] ({}) {}{english}{minimum}", item.id, item.kind, item.text)
        })
        .collect::<Vec<_>>()
        .join("\n");
    let lives = if location.is_empty() {
        LIVES_NOT_STATED
    } else {
        location
    };
    let spoken = spoken_languages(languages);
    let mut header = vec![format!(
        "Job title: {}{}",
        job.job_title,
        english_suffix(&job.job_title, Some(&job.job_title_en))
    )];
    let field = job.field.trim();
    if !field.is_empty() {
        header.push(format!("Job field: {field}"));
    }
    let company = job.company.trim();
    if !company.is_empty() {
        header.push(format!("Company: {company}"));
    }
    header.push(format!("The candidate lives in: {lives}"));
    header.push(format!("The candidate's languages: {spoken}"));
    format!("{}\n\nRequirements:\n{list}\n\nCV:\n\n{cv_text}", header.join("\n"))
}

/// " (English: ...)" when an English translation is present and differs from the original text.
fn english_suffix(original: &str, english: Option<&str>) -> String {
    let Some(english) = english.map(str::trim).filter(|en| !en.is_empty()) else {
        return String::new();
    };
    if english.eq_ignore_ascii_case(original.trim()) {
        String::new()
    } else {
        format!(" (English: {english})")
    }
}

/// The candidate's languages as judge() names them: "Dansk, Engelsk", or LANGUAGES_NOT_STATED.
fn spoken_languages(languages: &[String]) -> String {
    let named: Vec<&str> = languages.iter().map(|l| l.trim()).filter(|l| !l.is_empty()).collect();
    if named.is_empty() {
        LANGUAGES_NOT_STATED.to_string()
    } else {
        named.join(", ")
    }
}

/// The model's answer as T, or an error saying it wasn't the shape asked for.
fn shaped<T: for<'de> Deserialize<'de>>(answer: Value, what: &str) -> Result<T, LlmException> {
    serde_json::from_value(answer).map_err(|e| {
        crate::log_line!("match: the model's {what} didn't have the shape asked for: {e}");
        LlmException::retryable(format!(
            "The model's reading of the {what} didn't have the shape asked for ({e}). Try again."
        ))
    })
}

/// A list of strings, as the schemas write it.
fn strings() -> Value {
    json!({ "type": "array", "items": { "type": "string" } })
}

/// One requirements list, as agreed for job_post_terms: kind, value, required, alt_group
/// (alternatives share a label), min_years and min_level. Soft skills are entries of kind
/// soft_skill.
fn job_schema() -> Value {
    let requirement = json!({
        "type": "object",
        "additionalProperties": false,
        "required": ["value", "english", "kind", "required", "alt_group", "min_years", "min_level"],
        "properties": {
            "value": { "type": "string" },
            "english": { "type": "string" },
            "kind": { "type": "string", "enum": ["skill", "education", "certificate", "experience", "language", "soft_skill", "location"] },
            "required": { "type": "boolean" },
            "alt_group": { "type": "string" },
            "min_years": { "type": "integer" },
            "min_level": { "type": "string" },
        },
    });
    json!({
        "type": "object",
        "additionalProperties": false,
        "required": ["job_title", "job_title_en", "company", "field", "requirements", "responsibilities", "level", "working_language"],
        "properties": {
            "job_title": { "type": "string" },
            "job_title_en": { "type": "string" },
            "company": { "type": "string" },
            "field": { "type": "string" },
            "requirements": { "type": "array", "items": requirement },
            "responsibilities": strings(),
            "level": { "type": "string", "enum": level_choices() },
            "working_language": { "type": "string" },
        },
    })
}

/// What extract_job's level may be: one of seniority::LEVELS, or "" for none.
fn level_choices() -> Vec<&'static str> {
    std::iter::once("").chain(seniority::LEVELS).collect()
}

fn cv_schema() -> Value {
    json!({
        "type": "object",
        "additionalProperties": false,
        "required": ["name", "location", "title", "skill", "language", "certificate", "education", "experience_years", "responsibilities", "text_en"],
        "properties": {
            "name": { "type": "string" },
            "location": { "type": "string" },
            "text_en": { "type": "string" },
            "title": strings(),
            "skill": strings(),
            "language": strings(),
            "certificate": strings(),
            "education": strings(),
            "experience_years": { "type": "integer" },
            "responsibilities": strings(),
        },
    })
}

fn judge_schema() -> Value {
    json!({
        "type": "object",
        "additionalProperties": false,
        "required": ["candidate_field", "job_field", "role_field_fit", "verdicts"],
        "properties": {
            "candidate_field": { "type": "string" },
            "job_field": { "type": "string" },
            "role_field_fit": { "type": "string", "enum": ["same", "adjacent", "unrelated"] },
            "verdicts": {
                "type": "array",
                "items": {
                    "type": "object",
                    "additionalProperties": false,
                    "required": ["id", "verdict", "evidence", "reason"],
                    "properties": {
                        "id": { "type": "string" },
                        "verdict": { "type": "string", "enum": ["met", "partial", "missing"] },
                        "evidence": {
                            "type": "string",
                            "description": "Short verbatim substring copied directly from the CV text below (no quotes, bullets, preamble, or ellipsis); empty string when verdict is missing."
                        },
                        "reason": { "type": "string" },
                    },
                },
            },
        },
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_judge_gets_the_cvs_own_languages() {
        let languages = vec!["Dansk".to_string(), " ".to_string(), "Engelsk".to_string()];
        assert_eq!(spoken_languages(&languages), "Dansk, Engelsk");
        assert_eq!(spoken_languages(&[]), LANGUAGES_NOT_STATED);
    }

    #[test]
    fn the_judge_prompt_includes_english_title_field_and_company() {
        let job = Job {
            job_title: "Projektleder til jord/kloak og anlæg".into(),
            job_title_en: "Project manager for earthworks, sewer and civil engineering".into(),
            field: "civil construction, earthworks and sewer".into(),
            company: "Jysk Erhverv & Råhus A/S".into(),
            ..Job::default()
        };
        let items = [
            Undecided {
                id: "t0".into(),
                text: job.job_title.clone(),
                english: Some(job.job_title_en.clone()),
                kind: "title".into(),
                min_years: None,
            },
            Undecided {
                id: "w0".into(),
                text: "Danish".into(),
                english: Some("Danish".into()),
                kind: "language".into(),
                min_years: None,
            },
        ];
        let prompt = judge_user_prompt(&job, &items, "Tech Lead", "", &["Danish".into()]);
        assert!(prompt.contains(
            "Job title: Projektleder til jord/kloak og anlæg (English: Project manager for earthworks, sewer and civil engineering)"
        ));
        assert!(prompt.contains("Job field: civil construction, earthworks and sewer"));
        assert!(prompt.contains("Company: Jysk Erhverv & Råhus A/S"));
        assert!(prompt.contains(
            "- [t0] (title) Projektleder til jord/kloak og anlæg (English: Project manager for earthworks, sewer and civil engineering)"
        ));
        assert!(prompt.contains("- [w0] (language) Danish\n"));
        assert!(!prompt.contains("(English: Danish)"));
    }

    #[test]
    fn judge_schema_compares_fields_before_verdicts() {
        let schema = judge_schema();
        let keys: Vec<&str> = schema["properties"]
            .as_object()
            .unwrap()
            .keys()
            .map(String::as_str)
            .collect();
        assert_eq!(keys, ["candidate_field", "job_field", "role_field_fit", "verdicts"]);
    }

    #[test]
    fn placeholder_job_fields_are_cleared() {
        let cleaned = clean_job(Job {
            job_title: "None".into(),
            job_title_en: "N/A".into(),
            company: "KARSBERG".into(),
            field: "Not available".into(),
            ..Job::default()
        });
        assert_eq!(cleaned.job_title, "");
        assert_eq!(cleaned.job_title_en, "");
        assert_eq!(cleaned.company, "KARSBERG");
        assert_eq!(cleaned.field, "");
    }
}
