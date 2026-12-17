//! Writing the candidate's profile, ported from modules/profile/Profile_model.php: the whole
//! profile replaced with what was read from a CV, all or nothing. The desktop app has no account
//! that makes the profile row, so the first fill makes it, from the CV's name and email.

use std::collections::HashSet;

use sqlx::{Row, SqlitePool};

use super::PROFILE_ID;
use super::profile_fields::ProfileFromCv;

/// Longest CV file name kept, in characters (the VARCHAR(255) column).
const CV_NAME_LENGTH: usize = 255;

/// What the profile was last filled from, for the setup wizard.
#[derive(Debug, Clone, PartialEq)]
pub struct FilledFrom {
    pub name: String,
    /// The CV's file name, or "" when it was pasted.
    pub cv_name: String,
    /// When it was filled (unix seconds), or None when it was written by hand or imported.
    pub filled_at: Option<i64>,
}

/// The user's profile header, when they have one.
pub async fn filled_from(db: &SqlitePool) -> sqlx::Result<Option<FilledFrom>> {
    let row = sqlx::query!(r#"SELECT name, filled_from_cv_name, filled_from_cv_at FROM profile"#)
        .fetch_optional(db)
        .await?;
    Ok(row.map(|row| FilledFrom {
        name: row.name,
        cv_name: row.filled_from_cv_name,
        filled_at: row.filled_from_cv_at,
    }))
}

/// Saves the candidate's years of professional work, or clears them (None) so the count from
/// their jobs is used again. A CV read into the profile later keeps them.
pub async fn save_years_of_work(db: &SqlitePool, years: Option<i64>) -> sqlx::Result<()> {
    let now = chrono::Utc::now().timestamp();
    sqlx::query!(
        r#"UPDATE profile SET years_of_work = ?1, updated_at = ?2 WHERE id = ?3"#,
        years,
        now,
        PROFILE_ID
    )
    .execute(db)
    .await?;
    Ok(())
}

/// Summary of an experience, project, or education entry in the saved profile.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProfileEntrySummary {
    pub id: i64,
    pub section: String,
    pub title: String,
    pub organisation: String,
    pub bullets: Vec<String>,
}

/// Parses comma-, semicolon-, or newline-separated items (stripping leading bullet characters),
/// deduplicated case-insensitively while preserving order.
pub fn parse_list_items(raw: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    for line in raw.lines() {
        for part in line.split([',', ';']) {
            let trimmed = part
                .trim()
                .trim_start_matches(['-', '*', '•', '·'])
                .trim();
            if trimmed.is_empty() {
                continue;
            }
            if seen.insert(trimmed.to_lowercase()) {
                out.push(trimmed.to_string());
            }
        }
    }
    out
}

/// Parses newline-separated bullet points (preserving commas inside sentences), deduplicated
/// case-insensitively.
pub fn parse_bullet_lines(raw: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    for line in raw.lines() {
        let trimmed = line
            .trim()
            .trim_start_matches(['-', '*', '•', '·'])
            .trim();
        if trimmed.is_empty() {
            continue;
        }
        if seen.insert(trimmed.to_lowercase()) {
            out.push(trimmed.to_string());
        }
    }
    out
}

/// Lists top-level `profile_lines` (`skill`, `language`, `certificate`) with their row ids.
pub async fn list_lines(db: &SqlitePool, kind: &str) -> sqlx::Result<Vec<(i64, String)>> {
    let rows = sqlx::query(
        "SELECT id, text FROM profile_lines WHERE entry_id IS NULL AND kind = ?1 ORDER BY sort_order, id",
    )
    .bind(kind)
    .fetch_all(db)
    .await?;
    Ok(rows.into_iter().map(|r| (r.get(0), r.get(1))).collect())
}

/// Appends new top-level `profile_lines` (`skill`, `language`, `certificate`), skipping any
/// that already exist (case-insensitively). Returns how many rows were inserted.
pub async fn add_lines(db: &SqlitePool, kind: &str, items: &[String]) -> sqlx::Result<usize> {
    let mut tx = crate::db::write_transaction(db).await?;
    let existing_rows = sqlx::query(
        "SELECT text, sort_order FROM profile_lines WHERE entry_id IS NULL AND kind = ?1 ORDER BY sort_order, id",
    )
    .bind(kind)
    .fetch_all(&mut *tx)
    .await?;

    let mut seen: HashSet<String> = HashSet::new();
    let mut next_order: i64 = 0;
    for row in existing_rows {
        let text: String = row.get(0);
        let order: i64 = row.get(1);
        seen.insert(text.trim().to_lowercase());
        next_order = next_order.max(order + 1);
    }

    let mut added = 0usize;
    for item in items {
        let trimmed = item.trim();
        if trimmed.is_empty() || !seen.insert(trimmed.to_lowercase()) {
            continue;
        }
        sqlx::query(
            "INSERT INTO profile_lines (entry_id, kind, text, sort_order) VALUES (NULL, ?1, ?2, ?3)",
        )
        .bind(kind)
        .bind(trimmed)
        .bind(next_order)
        .execute(&mut *tx)
        .await?;
        next_order += 1;
        added += 1;
    }

    if added > 0 {
        let now = chrono::Utc::now().timestamp();
        sqlx::query("UPDATE profile SET updated_at = ?1 WHERE id = ?2")
            .bind(now)
            .bind(PROFILE_ID)
            .execute(&mut *tx)
            .await?;
    }
    tx.commit().await?;
    Ok(added)
}

/// Removes top-level `profile_lines` by id. Returns how many rows were deleted.
pub async fn remove_lines(db: &SqlitePool, ids: &[i64]) -> sqlx::Result<usize> {
    if ids.is_empty() {
        return Ok(0);
    }
    let mut tx = crate::db::write_transaction(db).await?;
    let mut removed = 0usize;
    for id in ids {
        let res = sqlx::query("DELETE FROM profile_lines WHERE id = ?1 AND entry_id IS NULL")
            .bind(*id)
            .execute(&mut *tx)
            .await?;
        removed += res.rows_affected() as usize;
    }
    if removed > 0 {
        let now = chrono::Utc::now().timestamp();
        sqlx::query("UPDATE profile SET updated_at = ?1 WHERE id = ?2")
            .bind(now)
            .bind(PROFILE_ID)
            .execute(&mut *tx)
            .await?;
    }
    tx.commit().await?;
    Ok(removed)
}

/// Lists saved experience, project, and education entries with their bullets.
pub async fn list_entries(db: &SqlitePool) -> sqlx::Result<Vec<ProfileEntrySummary>> {
    let rows = sqlx::query(
        "SELECT id, section, title, organisation FROM profile_entries ORDER BY section, sort_order, id",
    )
    .fetch_all(db)
    .await?;
    let mut entries = Vec::with_capacity(rows.len());
    for row in rows {
        let id: i64 = row.get(0);
        let bullets: Vec<String> = sqlx::query_scalar(
            "SELECT text FROM profile_lines WHERE entry_id = ?1 AND kind = 'bullet' ORDER BY sort_order, id",
        )
        .bind(id)
        .fetch_all(db)
        .await?;
        entries.push(ProfileEntrySummary {
            id,
            section: row.get(1),
            title: row.get(2),
            organisation: row.get(3),
            bullets,
        });
    }
    Ok(entries)
}

/// Appends bullet lines to an existing profile entry, skipping case-insensitive duplicates.
pub async fn add_entry_bullets(db: &SqlitePool, entry_id: i64, bullets: &[String]) -> sqlx::Result<usize> {
    let mut tx = crate::db::write_transaction(db).await?;
    let existing_rows = sqlx::query(
        "SELECT text, sort_order FROM profile_lines WHERE entry_id = ?1 AND kind = 'bullet' ORDER BY sort_order, id",
    )
    .bind(entry_id)
    .fetch_all(&mut *tx)
    .await?;

    let mut seen: HashSet<String> = HashSet::new();
    let mut next_order: i64 = 0;
    for row in existing_rows {
        let text: String = row.get(0);
        let order: i64 = row.get(1);
        seen.insert(text.trim().to_lowercase());
        next_order = next_order.max(order + 1);
    }

    let mut added = 0usize;
    for bullet in bullets {
        let trimmed = bullet.trim();
        if trimmed.is_empty() || !seen.insert(trimmed.to_lowercase()) {
            continue;
        }
        sqlx::query(
            "INSERT INTO profile_lines (entry_id, kind, text, sort_order) VALUES (?1, 'bullet', ?2, ?3)",
        )
        .bind(entry_id)
        .bind(trimmed)
        .bind(next_order)
        .execute(&mut *tx)
        .await?;
        next_order += 1;
        added += 1;
    }

    if added > 0 {
        let now = chrono::Utc::now().timestamp();
        sqlx::query("UPDATE profile_entries SET updated_at = ?1 WHERE id = ?2")
            .bind(now)
            .bind(entry_id)
            .execute(&mut *tx)
            .await?;
        sqlx::query("UPDATE profile SET updated_at = ?1 WHERE id = ?2")
            .bind(now)
            .bind(PROFILE_ID)
            .execute(&mut *tx)
            .await?;
    }
    tx.commit().await?;
    Ok(added)
}

/// Updates the `about` summary on the saved profile.
pub async fn update_about(db: &SqlitePool, about: &str) -> sqlx::Result<()> {
    let now = chrono::Utc::now().timestamp();
    sqlx::query("UPDATE profile SET about = ?1, updated_at = ?2 WHERE id = ?3")
        .bind(about.trim())
        .bind(now)
        .bind(PROFILE_ID)
        .execute(db)
        .await?;
    Ok(())
}

/// Replaces the user's whole profile with what was read from a CV (profile_fields::from_cv),
/// making it when there is none. The name, email and phone are only changed where the CV has
/// them.
pub async fn replace_from_cv(db: &SqlitePool, profile: &ProfileFromCv, cv_name: &str) -> sqlx::Result<()> {
    let now = chrono::Utc::now().timestamp();
    let cv_name: String = cv_name.trim().chars().take(CV_NAME_LENGTH).collect();
    let mut tx = crate::db::write_transaction(db).await?;
    sqlx::query!(
        r#"
        INSERT INTO profile (id, name, email, phone, title, location, about, filled_from_cv_name, filled_from_cv_at, created_at, updated_at)
        VALUES (?1, ?2, ?3, NULLIF(?4, ''), ?5, ?6, ?7, ?8, ?9, ?9, ?9)
        ON CONFLICT (id) DO UPDATE SET
          name = CASE WHEN excluded.name <> '' THEN excluded.name ELSE profile.name END,
          email = CASE WHEN excluded.email <> '' THEN excluded.email ELSE profile.email END,
          phone = COALESCE(excluded.phone, profile.phone),
          title = excluded.title, location = excluded.location, about = excluded.about,
          filled_from_cv_name = excluded.filled_from_cv_name, filled_from_cv_at = excluded.filled_from_cv_at,
          updated_at = excluded.updated_at
        "#,
        PROFILE_ID,
        profile.name,
        profile.email,
        profile.phone,
        profile.title,
        profile.location,
        profile.about,
        cv_name,
        now
    )
    .execute(&mut *tx)
    .await?;
    // The lines go with their entries (ON DELETE CASCADE); the skills and the like by hand.
    sqlx::query!(r#"DELETE FROM profile_entries"#).execute(&mut *tx).await?;
    sqlx::query!(r#"DELETE FROM profile_lines"#).execute(&mut *tx).await?;
    for (sort_order, entry) in (0_i64..).zip(&profile.entries) {
        let entry_id = sqlx::query_scalar!(
            r#"
            INSERT INTO profile_entries
              (section, title, organisation, location, url, started_on, ended_on, summary, note, sort_order, created_at, updated_at)
            VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?11)
            RETURNING id AS "id!: i64"
            "#,
            entry.section,
            entry.title,
            entry.organisation,
            entry.location,
            entry.url,
            entry.started_on,
            entry.ended_on,
            entry.summary,
            entry.note,
            sort_order,
            now
        )
        .fetch_one(&mut *tx)
        .await?;
        insert_lines(&mut tx, Some(entry_id), "bullet", &entry.bullets).await?;
    }
    for (kind, items) in &profile.lines {
        insert_lines(&mut tx, None, kind, items).await?;
    }
    tx.commit().await
}

async fn insert_lines(
    tx: &mut sqlx::Transaction<'_, sqlx::Sqlite>,
    entry_id: Option<i64>,
    kind: &str,
    items: &[String],
) -> sqlx::Result<()> {
    for (sort_order, text) in (0_i64..).zip(items) {
        sqlx::query!(
            r#"INSERT INTO profile_lines (entry_id, kind, text, sort_order) VALUES (?1, ?2, ?3, ?4)"#,
            entry_id,
            kind,
            text,
            sort_order
        )
        .execute(&mut **tx)
        .await?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db;
    use crate::matches::free_reader::YearMonth;
    use crate::profile::profile_fields::ProfileEntry;
    use crate::profile::{text_for_user, text_for_user_at};
    use sqlx::Executor;

    fn read() -> ProfileFromCv {
        ProfileFromCv {
            name: "Mette Sørensen".to_string(),
            email: "mette@example.com".to_string(),
            phone: String::new(),
            title: "Udvikler".to_string(),
            location: "Slagelse".to_string(),
            about: "Jeg bygger ting.".to_string(),
            entries: vec![ProfileEntry {
                section: "experience".to_string(),
                title: "Udvikler".to_string(),
                organisation: "Firma".to_string(),
                location: String::new(),
                url: String::new(),
                started_on: Some("2017-01-01".to_string()),
                ended_on: None,
                summary: String::new(),
                note: String::new(),
                bullets: vec!["Byggede en API".to_string()],
            }],
            lines: vec![
                ("skill", vec!["PHP".to_string()]),
                ("language", vec![]),
                ("certificate", vec![]),
            ],
        }
    }

    #[tokio::test]
    async fn a_cv_makes_the_candidate_and_their_profile() {
        let db = db::open_in_memory().await.unwrap();
        assert_eq!(filled_from(&db).await.unwrap(), None);
        replace_from_cv(&db, &read(), "cv.pdf").await.unwrap();
        assert_eq!(
            text_for_user_at(&db, YearMonth { year: 2026, month: 11 })
                .await
                .unwrap()
                .unwrap(),
            "Mette Sørensen\nUdvikler\nSlagelse · mette@example.com\nYears of professional work: 9\n\nJeg bygger ting.\n\n\
             Experience\n\nUdvikler · Firma\nJanuary 2017 – now\n- Byggede en API\n\nSkills\n- PHP"
        );
        let filled = filled_from(&db).await.unwrap().unwrap();
        assert_eq!(
            (filled.name.as_str(), filled.cv_name.as_str()),
            ("Mette Sørensen", "cv.pdf")
        );
        assert!(filled.filled_at.is_some());
    }

    #[tokio::test]
    async fn filling_again_replaces_the_profile_and_keeps_what_the_cv_leaves_out() {
        let db = db::open_in_memory().await.unwrap();
        db.execute(sqlx::raw_sql(
            "INSERT INTO profile (id, name, email, phone, created_at, updated_at)
             VALUES (1, 'Mette', 'old@example.com', '12345678', 0, 0);",
        ))
        .await
        .unwrap();
        replace_from_cv(&db, &read(), "").await.unwrap();
        let mut again = read();
        again.email = String::new();
        again.entries[0].title = "Lead".to_string();
        replace_from_cv(&db, &again, "new.pdf").await.unwrap();
        let text = text_for_user(&db).await.unwrap().unwrap();
        assert!(text.contains("12345678 · mette@example.com"), "{text}");
        assert!(
            text.contains("Lead · Firma") && !text.contains("Udvikler · Firma"),
            "{text}"
        );
    }

    #[tokio::test]
    async fn profile_dataset_helpers_add_deduplicate_and_remove_items() {
        let db = db::open_in_memory().await.unwrap();
        replace_from_cv(&db, &read(), "cv.pdf").await.unwrap();

        let parsed = parse_list_items("- MySQL, Redis; mysql\n• SOLID principles\n");
        assert_eq!(parsed, vec!["MySQL", "Redis", "SOLID principles"]);

        let added = add_lines(&db, "skill", &parsed).await.unwrap();
        assert_eq!(added, 3);
        // Case-insensitive duplicates (including existing "PHP") are skipped.
        assert_eq!(
            add_lines(&db, "skill", &["php".into(), "REDIS".into(), "Webhooks".into()])
                .await
                .unwrap(),
            1
        );

        let skills = list_lines(&db, "skill").await.unwrap();
        let names: Vec<&str> = skills.iter().map(|(_, t)| t.as_str()).collect();
        assert_eq!(names, vec!["PHP", "MySQL", "Redis", "SOLID principles", "Webhooks"]);

        let redis_id = skills.iter().find(|(_, t)| t == "Redis").unwrap().0;
        assert_eq!(remove_lines(&db, &[redis_id]).await.unwrap(), 1);
        let after_remove = list_lines(&db, "skill").await.unwrap();
        assert!(!after_remove.iter().any(|(_, t)| t == "Redis"));

        let entries = list_entries(&db).await.unwrap();
        assert_eq!(entries.len(), 1);
        let bullets = parse_bullet_lines("- Built zero-downtime MySQL migrations, transactions, and locks\n- Byggede en API\n");
        assert_eq!(add_entry_bullets(&db, entries[0].id, &bullets).await.unwrap(), 1);

        update_about(&db, "Backend engineer specializing in PHP, MySQL, and Redis.")
            .await
            .unwrap();
        let full = text_for_user(&db).await.unwrap().unwrap();
        assert!(full.contains("MySQL"));
        assert!(full.contains("Webhooks"));
        assert!(full.contains("Built zero-downtime MySQL migrations, transactions, and locks"));
        assert!(full.contains("Backend engineer specializing in PHP, MySQL, and Redis."));
    }
}
