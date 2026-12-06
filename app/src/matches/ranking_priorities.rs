//! Preferences from setup boost the list position of jobs that mention a preferred term.

use regex::Regex;
use sqlx::{SqliteConnection, SqlitePool};

use super::match_model::SCORE_DECIMALS;
use super::match_score::round_to;
use crate::service_error::{ErrorKind, ServiceError};

const MAX_LENGTH: usize = 500;
const BONUS: f64 = 0.05;

pub const LABEL: &str = "Any keywords, qualifications, or other preferences to prioritize?";
pub const EXAMPLE: &str = "e.g. PHP, AWS certification, four-day workweek";
pub const HELP: &str =
    "Optional. Separate keywords or phrases with commas. Jobs mentioning any of them get a boost in Best match order.";

pub(crate) struct Priorities<'a> {
    text: &'a str,
    pattern: Option<Regex>,
}

impl<'a> Priorities<'a> {
    pub(crate) fn checked(text: &'a str) -> Result<Self, ServiceError> {
        let text = text.trim();
        if text.chars().count() > MAX_LENGTH {
            return Err(ServiceError::new(
                ErrorKind::Invalid,
                format!("Keep ranking priorities to {MAX_LENGTH} characters."),
            ));
        }
        Ok(Self {
            text,
            pattern: pattern(text),
        })
    }

    pub(crate) async fn save(&self, db: &mut SqliteConnection) -> sqlx::Result<()> {
        let changed = sqlx::query!(
            "UPDATE onboarding SET ranking_priorities = ?1 WHERE id = 1 AND ranking_priorities <> ?1",
            self.text
        )
        .execute(&mut *db)
        .await?;
        if changed.rows_affected() == 0 {
            return Ok(());
        }
        if self.pattern.is_none() {
            sqlx::query!("UPDATE matches SET ranking_score = NULL WHERE ranking_score IS NOT NULL")
                .execute(db)
                .await?;
            return Ok(());
        }
        let jobs = sqlx::query!("SELECT id, job_title, company, job_text, score, ranking_score FROM matches")
            .fetch_all(&mut *db)
            .await?;
        for job in jobs {
            let rank = rank(
                self.pattern.as_ref(),
                job.score,
                [&job.job_title, &job.company, &job.job_text],
            );
            if rank != job.ranking_score {
                sqlx::query!("UPDATE matches SET ranking_score = ?1 WHERE id = ?2", rank, job.id)
                    .execute(&mut *db)
                    .await?;
            }
        }
        Ok(())
    }
}

pub(crate) async fn read(db: &mut SqliteConnection) -> sqlx::Result<String> {
    sqlx::query_scalar!("SELECT ranking_priorities FROM onboarding WHERE id = 1")
        .fetch_one(db)
        .await
}

pub(super) async fn load_for_batch(db: &SqlitePool) -> sqlx::Result<Option<Regex>> {
    let text = read(&mut *db.acquire().await?).await?;
    Ok(pattern(&text))
}

/// Match literal phrases, ignoring case and whitespace differences and respecting word boundaries.
pub(super) fn pattern(typed: &str) -> Option<Regex> {
    let terms = typed
        .split([',', '\n'])
        .filter_map(|term| {
            let phrase = term
                .split_whitespace()
                .map(regex::escape)
                .collect::<Vec<_>>()
                .join(r"\s+");
            (!phrase.is_empty()).then_some(phrase)
        })
        .collect::<Vec<_>>();
    if terms.is_empty() {
        return None;
    }
    Regex::new(&format!(r"(?i)(?:^|\W)(?:{})(?:\W|$)", terms.join("|"))).ok()
}

pub(super) fn rank<const N: usize>(pattern: Option<&Regex>, score: f64, fields: [&str; N]) -> Option<f64> {
    pattern
        .filter(|pattern| fields.iter().any(|field| pattern.is_match(field)))
        .map(|_| round_to(score + BONUS, SCORE_DECIMALS))
}
