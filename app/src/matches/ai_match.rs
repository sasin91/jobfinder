//! One job post through the match, for the page's match endpoint (and the job scan to come): the
//! requirements decided by the taxonomy against the CV, the rest judged by the model (or, without
//! one, left missing as the free match leaves them), then scored and saved for the user. The job
//! post and CV come read by match_prompts or by the free reader. Never a URL.

use indexmap::IndexMap;
use serde::Serialize;
use sqlx::SqlitePool;

use super::apply_instructions::{self, ApplyInstructions};
use super::match_model::{self, NewMatch};
use super::match_prompts::{self, Judgement, Undecided};
use super::matcher::{self, Groups, LANGUAGE, LOCATION, Matcher, Score, TITLE, Verdict, Verdicts};
use super::{Job, KnownTerm, Profile, rejection_feedback};
use crate::laya::laya_client::{self, LayaClient, LayaReading};
use crate::llm::{Llm, LlmException};
use crate::taxonomy::Taxonomy;

/// Maximum requirements sent in a single judge() call so local models don't truncate or omit
/// tail verdicts on long job descriptions.
const JUDGE_BATCH_SIZE: usize = 12;

/// What a requirement the taxonomy didn't find in the CV says, when no model looked further.
const NOT_FOUND_REASON: &str =
    "Not named in the CV. With an AI key on for evaluating job posts, the AI also looks for related experience.";

/// What a location requirement nobody weighed says.
const UNWEIGHED_LOCATION_REASON: &str =
    "Check this yourself: with an AI key on for evaluating job posts, the AI weighs it against where you live.";

/// What a language requirement the taxonomy couldn't find, and nobody weighed, says.
const UNWEIGHED_LANGUAGE_REASON: &str = "Check this yourself: with an AI key on for evaluating job posts, the AI checks it against the languages your CV shows.";

/// The match's answer: the criteria, the combined verdicts and the score, with the soft skills,
/// how the post asks to be applied to, the Laya summary and, with Laya's model, its answer on that
/// summary (laya), or laya_error; saved_id once saved, or save_error when the database couldn't
/// take it (the score still comes back).
#[derive(Debug, Clone, Serialize)]
pub struct AiMatch {
    pub groups: Groups,
    pub verdicts: Verdicts,
    pub result: Score,
    pub soft_skills: Vec<String>,
    pub apply_instructions: Option<ApplyInstructions>,
    pub laya_summary: String,
    /// laya and laya_error.
    #[serde(flatten)]
    pub laya_reading: LayaReading,
    pub saved_id: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub save_error: Option<String>,
}

/// What the match needs besides the post and the CV as read.
pub struct Matching<'a> {
    pub db: &'a SqlitePool,
    pub taxonomy: &'a Taxonomy,
    pub now: i64,
    pub laya: Option<&'a LayaClient>,
}

/// The match of job with profile, judged on llm where the taxonomy can't decide, and saved when
/// the post's and the CV's texts are given. new.cv_name "" is the CV's own name.
pub async fn ai_match(
    matching: &Matching<'_>,
    llm: Option<&Llm>,
    new: NewMatch<'_>,
    profile: &Profile,
    known: IndexMap<String, KnownTerm>,
) -> Result<AiMatch, LlmException> {
    run_match(matching, None, llm, new, profile, known).await
}

/// Re-evaluates existing saved match `id` against `new` and `profile`, replacing its score,
/// verdicts, and linked CV in place while keeping its written documents, joblog status,
/// rejections, and recordings.
pub async fn reevaluate(
    matching: &Matching<'_>,
    id: i64,
    llm: Option<&Llm>,
    new: NewMatch<'_>,
    profile: &Profile,
    known: IndexMap<String, KnownTerm>,
) -> Result<AiMatch, LlmException> {
    run_match(matching, Some(id), llm, new, profile, known).await
}

async fn run_match(
    matching: &Matching<'_>,
    existing_id: Option<i64>,
    llm: Option<&Llm>,
    new: NewMatch<'_>,
    profile: &Profile,
    known: IndexMap<String, KnownTerm>,
) -> Result<AiMatch, LlmException> {
    let job = new.job;
    let matcher = Matcher::new(matching.taxonomy, profile.clone(), known);
    let groups = matcher::criteria_for_post(job, new.job_text);
    let mut verdicts = Verdicts::new();
    let mut undecided = Vec::new();
    for unit in matcher::units(&groups) {
        // With a model available, judge the job title in context of the role's field so generic
        // leadership titles ("Teamleder", "Projektleder") never auto-match across unrelated fields.
        let decided = if llm.is_some() && unit.kind == TITLE {
            None
        } else {
            matcher.decide(unit)
        };
        match decided {
            Some(verdict) => {
                verdicts.insert(unit.id.clone(), verdict);
            }
            None => undecided.push(Undecided {
                id: unit.id.clone(),
                text: unit.text.clone(),
                english: unit.english.clone(),
                kind: unit.kind.clone(),
                min_years: unit.min_years,
            }),
        }
    }
    let mut field_mismatch = None;
    match llm {
        Some(llm) if !undecided.is_empty() => {
            let cv_text = if new.cv_text.trim().is_empty() {
                &profile.text_en
            } else {
                new.cv_text
            };
            let cv_for_evidence = CvEvidence::new(cv_text);
            let mut judged_answers: IndexMap<String, match_prompts::Judged> = IndexMap::new();
            for (batch_idx, batch) in undecided.chunks(JUDGE_BATCH_SIZE).enumerate() {
                let judgement = match_prompts::judge(
                    llm,
                    job,
                    batch,
                    cv_text,
                    profile.location.trim(),
                    &profile.language,
                )
                .await?;
                if batch_idx == 0 {
                    field_mismatch = unrelated_field_reason(&judgement);
                }
                for answer in judgement.verdicts {
                    if batch.iter().any(|u| u.id == answer.id) {
                        judged_answers.entry(answer.id.clone()).or_insert(answer);
                    }
                }
            }
            // Retry once for any requirements the model omitted from its JSON response.
            let omitted: Vec<Undecided> = undecided
                .iter()
                .filter(|u| !judged_answers.contains_key(&u.id))
                .cloned()
                .collect();
            if !omitted.is_empty() {
                for batch in omitted.chunks(JUDGE_BATCH_SIZE) {
                    if let Ok(retry) = match_prompts::judge(
                        llm,
                        job,
                        batch,
                        cv_text,
                        profile.location.trim(),
                        &profile.language,
                    )
                    .await
                    {
                        for answer in retry.verdicts {
                            if batch.iter().any(|u| u.id == answer.id) {
                                judged_answers.entry(answer.id.clone()).or_insert(answer);
                            }
                        }
                    }
                }
            }
            for unit in undecided {
                if let Some(answer) = judged_answers.get(&unit.id) {
                    let verdict = grounded_verdict(&unit, answer, &cv_for_evidence, field_mismatch.as_deref());
                    verdicts.insert(unit.id, verdict);
                } else if unit.kind == LOCATION {
                    verdicts.insert(
                        unit.id,
                        matcher::location_to_check("The match could not verify the commute."),
                    );
                }
            }
        }
        _ => {
            for unit in undecided {
                let verdict = match unit.kind.as_str() {
                    LOCATION => matcher::location_to_check(UNWEIGHED_LOCATION_REASON),
                    LANGUAGE => unweighed(UNWEIGHED_LANGUAGE_REASON),
                    _ => not_found(),
                };
                verdicts.insert(unit.id, verdict);
            }
        }
    }
    let cv_name = if new.cv_name.is_empty() {
        profile.name.as_str()
    } else {
        new.cv_name
    };
    Ok(score_and_save(
        matching,
        existing_id,
        NewMatch { cv_name, ..new },
        groups,
        &verdicts,
        field_mismatch.as_deref(),
    )
    .await)
}

const STOP_WORDS: &[&str] = &[
    "a", "an", "the", "and", "or", "of", "in", "on", "at", "to", "for", "with", "by", "from", "as", "is", "are",
    "was", "were", "be", "been", "being", "have", "has", "had", "that", "this", "it", "i", "my", "we", "into", "up",
    "og", "på", "til", "med", "af", "en", "et", "den", "det", "de", "som", "fra", "ved", "har", "er", "var",
];

struct CvEvidence {
    tokens: Vec<String>,
    lines: Vec<Vec<String>>,
}

impl CvEvidence {
    fn new(cv_text: &str) -> Self {
        let tokens = evidence_tokens(cv_text);
        let lines = cv_text
            .lines()
            .flat_map(|line| line.split(['.', '!', '?']))
            .map(evidence_tokens)
            .filter(|line| !line.is_empty())
            .collect();
        Self { tokens, lines }
    }

    /// Checks that the model's evidence is grounded in the CV, tolerating harmless formatting
    /// changes (quotes, bullet prefixes, trailing periods, punctuation, ellipses, preambles, or
    /// minor verb inflections) while still rejecting invented facts or words copied from the job ad.
    fn verify(&self, raw_evidence: &str, raw_reason: &str) -> Option<String> {
        let cleaned = strip_outer_wrappers(raw_evidence);
        if !cleaned.is_empty() && self.matches_quote(cleaned) {
            return Some(cleaned.to_string());
        }
        // Fallback: if the model placed a verbatim CV quote inside `reason`, verify and recover it.
        for quoted in extract_quoted_spans(raw_reason) {
            let trimmed = strip_outer_wrappers(quoted);
            let toks = evidence_tokens(trimmed);
            if toks.len() >= 2 && self.matches_quote(trimmed) {
                return Some(trimmed.to_string());
            }
        }
        None
    }

    fn matches_quote(&self, text: &str) -> bool {
        let whole = evidence_tokens(text);
        if whole.is_empty() {
            return false;
        }
        if self.contains_contiguous(&whole) {
            return true;
        }
        // Check after stripping a short preamble like "Experience: ..." or "Lead Developer: ...".
        if let Some((_, rest)) = text.split_once(": ") {
            let rest_clean = strip_outer_wrappers(rest);
            let rest_tokens = evidence_tokens(rest_clean);
            if !rest_tokens.is_empty() && self.contains_contiguous(&rest_tokens) {
                return true;
            }
        }
        // Handle multi-excerpt evidence joined by ellipses, semicolons, pipes, or newlines.
        let segments: Vec<&str> = text
            .split("...")
            .flat_map(|part| part.split(['…', ';', '|', '\n']))
            .map(strip_outer_wrappers)
            .filter(|s| !evidence_tokens(s).is_empty())
            .collect();
        if segments.len() > 1 {
            return segments.iter().all(|seg| self.matches_single_segment(seg));
        }
        self.matches_single_segment(text)
    }

    fn matches_single_segment(&self, segment: &str) -> bool {
        let body = segment
            .split_once(": ")
            .map(|(_, rest)| strip_outer_wrappers(rest))
            .filter(|rest| !evidence_tokens(rest).is_empty())
            .unwrap_or(segment);
        let tokens = evidence_tokens(body);
        if tokens.is_empty() {
            return false;
        }
        if self.contains_contiguous(&tokens) {
            return true;
        }
        self.matches_near_verbatim_line(&tokens)
    }

    fn contains_contiguous(&self, needle: &[String]) -> bool {
        !needle.is_empty()
            && self.tokens.len() >= needle.len()
            && self.tokens.windows(needle.len()).any(|window| window == needle)
    }

    fn matches_near_verbatim_line(&self, quote_tokens: &[String]) -> bool {
        let content: Vec<&str> = quote_tokens
            .iter()
            .map(String::as_str)
            .filter(|tok| !STOP_WORDS.contains(tok))
            .collect();
        // Single-word quotes must match contiguously in the CV; near-matching requires >= 2 content words.
        if content.len() < 2 {
            return false;
        }
        let required = if content.len() <= 3 {
            content.len()
        } else {
            (content.len() * 3).div_ceil(4)
        };
        self.lines.iter().any(|line| {
            let matched = content
                .iter()
                .filter(|wanted| line.iter().any(|have| token_matches(wanted, have)))
                .count();
            matched >= required
        })
    }
}

fn strip_outer_wrappers(text: &str) -> &str {
    text.trim()
        .trim_matches(['"', '\'', '“', '”', '‘', '’', '«', '»', '`'])
        .trim()
}

fn evidence_tokens(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    for ch in text.chars() {
        if ch.is_alphanumeric() || matches!(ch, '+' | '#') {
            for lc in ch.to_lowercase() {
                cur.push(lc);
            }
        } else if !cur.is_empty() {
            out.push(std::mem::take(&mut cur));
        }
    }
    if !cur.is_empty() {
        out.push(cur);
    }
    out
}

fn token_matches(a: &str, b: &str) -> bool {
    if a == b {
        return true;
    }
    if a.len() < 4 || b.len() < 4 {
        return false;
    }
    simple_stem(a) == simple_stem(b)
}

fn simple_stem(word: &str) -> &str {
    for suffix in ["ing", "ied", "ed", "ies", "es", "s"] {
        if let Some(base) = word.strip_suffix(suffix)
            && base.len() >= 3
        {
            return base;
        }
    }
    word
}

fn extract_quoted_spans(text: &str) -> Vec<&str> {
    let mut spans = Vec::new();
    let bytes = text.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        let rest = &text[i..];
        let close = if rest.starts_with('"') {
            Some(('"', 1))
        } else if rest.starts_with('“') {
            Some(('”', '“'.len_utf8()))
        } else if rest.starts_with('«') {
            Some(('»', '«'.len_utf8()))
        } else if rest.starts_with('\'') && (i == 0 || !bytes[i - 1].is_ascii_alphanumeric()) {
            Some(('\'', 1))
        } else {
            None
        };
        if let Some((end_ch, open_len)) = close {
            let start = i + open_len;
            if let Some(rel_end) = text[start..].find(end_ch) {
                let candidate = &text[start..start + rel_end];
                if !candidate.trim().is_empty() {
                    spans.push(candidate);
                }
                i = start + rel_end + end_ch.len_utf8();
                continue;
            }
        }
        i += rest.chars().next().map_or(1, char::len_utf8);
    }
    spans
}

fn unrelated_field_reason(judgement: &Judgement) -> Option<String> {
    if !judgement.role_field_fit.trim().eq_ignore_ascii_case("unrelated") {
        return None;
    }
    let candidate = judgement.candidate_field.trim();
    let job = judgement.job_field.trim();
    let reason = match (candidate.is_empty(), job.is_empty()) {
        (false, false) => format!("The CV is in a different field ({candidate}) than this role ({job})."),
        (true, false) => format!("The CV does not show experience in this role's field ({job})."),
        _ => "The CV is in an unrelated field for this role.".to_string(),
    };
    Some(reason)
}

fn grounded_verdict(
    unit: &Undecided,
    answer: &match_prompts::Judged,
    cv: &CvEvidence,
    field_mismatch: Option<&str>,
) -> Verdict {
    let mut verdict = Verdict {
        verdict: answer.verdict.clone(),
        by: "llm".into(),
        method: "judgement".into(),
        evidence: answer.evidence.clone(),
        reason: answer.reason.clone(),
    };
    if let Some(reason) = field_mismatch
        && matches!(verdict.verdict.as_str(), "met" | "partial")
        && matches!(unit.kind.as_str(), TITLE | "responsibility" | "experience")
    {
        verdict.verdict = "missing".into();
        verdict.evidence.clear();
        verdict.reason = reason.into();
        return verdict;
    }
    // Location and language use the structured candidate details, rather than CV excerpts.
    if matches!(verdict.verdict.as_str(), "met" | "partial") && !matches!(unit.kind.as_str(), LOCATION | LANGUAGE) {
        if let Some(verified) = cv.verify(&answer.evidence, &answer.reason) {
            verdict.evidence = verified;
        } else {
            crate::log_line!(
                "match: unverified CV evidence for {} ({}): evidence={:?}",
                unit.id,
                unit.text,
                answer.evidence
            );
            verdict.verdict = "missing".into();
            verdict.evidence.clear();
            verdict.reason = "The model did not provide a verifiable excerpt from the CV.".into();
        }
    }
    verdict
}

/// The verdicts scored, and saved as a new match or replacing `existing_id`.
async fn score_and_save(
    matching: &Matching<'_>,
    existing_id: Option<i64>,
    new: NewMatch<'_>,
    groups: Groups,
    verdicts: &Verdicts,
    field_mismatch: Option<&str>,
) -> AiMatch {
    let verdicts = matcher::combine(&groups, verdicts);
    let mut score = matcher::score(&groups, &verdicts);
    if let Some(reason) = field_mismatch
        && score.index > matcher::DISQUALIFIED_INDEX
    {
        score.index = matcher::DISQUALIFIED_INDEX;
        score.tag = matcher::match_tag(score.index).to_string();
        score.feedback_note = Some(reason.to_string());
    }
    rejection_feedback::adjust_excluding(matching.db, new.job, &mut score, existing_id).await;
    // A followed company's override score has the last word on the tag, not on the percent.
    crate::companies::company_service::score_override(matching.db, &new.job.company, &mut score).await;
    let laya_summary = matcher::laya_summary(new.job, &groups, &verdicts);
    // Laya's own reading of the verdicts, with its model; the score comes back without it if
    // Laya fails.
    let laya_reading = laya_client::reading(matching.laya, &laya_summary).await;
    let mut answer = AiMatch {
        laya_summary,
        soft_skills: matcher::soft_skills(new.job),
        apply_instructions: apply_instructions::read(new.job_text),
        laya_reading,
        saved_id: None,
        save_error: None,
        groups,
        verdicts,
        result: score,
    };
    if new.job_text.trim().is_empty() || new.cv_text.trim().is_empty() {
        return answer;
    }
    match existing_id {
        None => {
            let saved = match_model::save(
                matching.db,
                new,
                &answer.groups,
                &answer.verdicts,
                &answer.result,
                matching.now,
            )
            .await;
            match saved {
                Ok(id) => answer.saved_id = Some(id),
                Err(e) => {
                    crate::log_line!("match (saving a match): {e}");
                    answer.save_error = Some(format!("The match wasn't saved: {e}"));
                }
            }
        }
        Some(id) => {
            let replaced = match_model::replace_evaluation(
                matching.db,
                id,
                new,
                &answer.groups,
                &answer.verdicts,
                &answer.result,
                matching.now,
            )
            .await;
            match replaced {
                Ok(true) => answer.saved_id = Some(id),
                Ok(false) => {
                    answer.save_error = Some("That match was no longer found.".to_string());
                }
                Err(e) => {
                    crate::log_line!("match (re-evaluating match {id}): {e}");
                    answer.save_error = Some(format!("The match wasn't saved: {e}"));
                }
            }
        }
    }
    answer
}

fn not_found() -> Verdict {
    Verdict {
        verdict: "missing".to_string(),
        by: "taxonomy".to_string(),
        method: "not_found".to_string(),
        evidence: String::new(),
        reason: NOT_FOUND_REASON.to_string(),
    }
}

/// A language requirement nobody weighed (no AI key on for evaluating job posts):
/// partial, so it's shown without capping the score, with the reason saying why.
fn unweighed(reason: &str) -> Verdict {
    Verdict {
        verdict: "partial".to_string(),
        reason: reason.to_string(),
        ..not_found()
    }
}

/// What Laya's English checkpoint reads, shown under the AI match: both texts and the verdicts, in
/// the saved order, pretty-printed with four spaces. The post is in its own language when it
/// wasn't translated (a model's read no longer is).
pub fn laya_input(job: &Job, job_text: &str, profile: &Profile, cv_text: &str, summary: &str) -> String {
    let cv = if profile.text_en.is_empty() {
        cv_text
    } else {
        &profile.text_en
    };
    let quoted = |text: &str| serde_json::Value::from(text).to_string();
    format!(
        "{{\n    \"job\": {},\n    \"cv\": {},\n    \"summary\": {}\n}}",
        quoted(if job.text_en.is_empty() { job_text } else { &job.text_en }),
        quoted(cv),
        quoted(summary)
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_model_verdict_needs_an_excerpt_from_the_cv() {
        let unit = Undecided {
            id: "a0".into(),
            text: "Lead a backend engineering team".into(),
            english: None,
            kind: "responsibility".into(),
            min_years: None,
        };
        let answer = match_prompts::Judged {
            id: unit.id.clone(),
            verdict: "met".into(),
            evidence: "Led development in the backend engineering team".into(),
            reason: "Shown in the CV.".into(),
        };
        let cv = CvEvidence::new("Software developer\nLed a team of\n four software engineers.");
        let verdict = grounded_verdict(&unit, &answer, &cv, None);
        assert_eq!(verdict.verdict, "missing");
        assert!(verdict.evidence.is_empty());

        let transferable = match_prompts::Judged {
            verdict: "partial".into(),
            evidence: "“Led a team of four software engineers”".into(),
            ..answer
        };
        assert_eq!(grounded_verdict(&unit, &transferable, &cv, None).verdict, "partial");
    }

    #[test]
    fn evidence_verification_tolerates_local_model_formatting_and_inflections() {
        let cv = CvEvidence::new(
            "Jonas Hansen\nSoftware developer\n\n\
             I have been working with PHP and Laravel since 2015.\n\n\
             Tech Lead · Syncronet\n\
             - Migrated from a traditional PHP web host to VPS servers, setting up, managing, and monitoring infrastructure including DNS and Let's Encrypt SSL\n\
             - Rebuilt a procedural PHP platform in Laravel within the first year, after joining as a junior developer\n\
             - Maintained and upgraded the Laravel platform up to version 8, including a comprehensive PHPUnit test suite",
        );
        let unit = Undecided {
            id: "r0".into(),
            text: "PHP 8.x".into(),
            english: None,
            kind: "skill".into(),
            min_years: None,
        };
        let check = |evidence: &str, reason: &str| {
            grounded_verdict(
                &unit,
                &match_prompts::Judged {
                    id: unit.id.clone(),
                    verdict: "met".into(),
                    evidence: evidence.into(),
                    reason: reason.into(),
                },
                &cv,
                None,
            )
        };

        // Single quotes, trailing period on a period-less bullet, dash vs middle dot, curly apostrophe.
        assert_eq!(check("'Rebuilt a procedural PHP platform in Laravel.'", "Shown.").verdict, "met");
        assert_eq!(check("Tech Lead - Syncronet.", "Shown.").verdict, "met");
        assert_eq!(check("DNS and Let’s Encrypt SSL", "Shown.").verdict, "met");
        // Preamble and compound quotes with ellipses or semicolons.
        assert_eq!(
            check("Experience: Rebuilt a procedural PHP platform in Laravel", "Shown.").verdict,
            "met"
        );
        assert_eq!(
            check(
                "I have been working with PHP and Laravel since 2015... Maintained and upgraded the Laravel platform up to version 8",
                "Shown."
            )
            .verdict,
            "met"
        );
        // Minor verb inflection / dropped article by an 8B local model.
        assert_eq!(check("Worked with PHP and Laravel since 2015", "Shown.").verdict, "met");
        assert_eq!(
            check("Set up, managed, and monitored VPS infrastructure including DNS and Let's Encrypt SSL", "Shown.")
                .verdict,
            "met"
        );
        // Quoted CV excerpt recovered from `reason` when `evidence` was left empty.
        let recovered = check("", "CV states 'I have been working with PHP and Laravel since 2015'.");
        assert_eq!(recovered.verdict, "met");
        assert_eq!(recovered.evidence, "I have been working with PHP and Laravel since 2015");

        // Hallucinated facts are still rejected.
        assert_eq!(check("Built Redis message queues with PHPStan", "Shown.").verdict, "missing");
        assert_eq!(check("See CV", "Candidate knows PHP.").verdict, "missing");
    }

    #[test]
    fn tech_lead_experience_does_not_meet_leadership_roles_in_unrelated_fields() {
        let judgement = Judgement {
            candidate_field: "software development".into(),
            job_field: "civil construction, earthworks and sewer".into(),
            role_field_fit: "unrelated".into(),
            verdicts: vec![],
        };
        let mismatch = unrelated_field_reason(&judgement).expect("unrelated field");
        let cv = CvEvidence::new(
            "Tech Lead\nLed development in close collaboration with the CTO, incorporating regular feedback and code review",
        );

        // Even if the model mistakenly returns "met" or "partial" using a real CV quote,
        // grounded_verdict downgrades role-bound items to "missing" when the field is unrelated.
        for (id, kind, text, model_verdict) in [
            ("t0", TITLE, "Projektleder til jord/kloak og anlæg", "met"),
            ("a0", "responsibility", "Lead a municipal home-care team", "partial"),
            ("r0", "experience", "Erfaring med projektledelse", "met"),
        ] {
            let unit = Undecided {
                id: id.into(),
                text: text.into(),
                english: None,
                kind: kind.into(),
                min_years: None,
            };
            let answer = match_prompts::Judged {
                id: id.into(),
                verdict: model_verdict.into(),
                evidence: "Led development in close collaboration with the CTO, incorporating regular feedback and code review".into(),
                reason: "Shows leadership in a project role.".into(),
            };
            let checked = grounded_verdict(&unit, &answer, &cv, Some(&mismatch));
            assert_eq!(checked.verdict, "missing", "{kind}: {text}");
            assert!(checked.evidence.is_empty());
            assert_eq!(checked.reason, mismatch);
        }

        // Languages still stand even when the role is in an unrelated field.
        let language = Undecided {
            id: "w0".into(),
            text: "Danish".into(),
            english: Some("Danish".into()),
            kind: LANGUAGE.into(),
            min_years: None,
        };
        let danish = match_prompts::Judged {
            id: "w0".into(),
            verdict: "met".into(),
            evidence: "Danish".into(),
            reason: "The candidate speaks Danish.".into(),
        };
        assert_eq!(
            grounded_verdict(&language, &danish, &cv, Some(&mismatch)).verdict,
            "met"
        );

        // Adjacent fields (e.g. software dev -> IT project manager) are not downgraded.
        let adjacent = Judgement {
            candidate_field: "software development".into(),
            job_field: "IT project management".into(),
            role_field_fit: "adjacent".into(),
            verdicts: vec![],
        };
        assert!(unrelated_field_reason(&adjacent).is_none());
    }
}
