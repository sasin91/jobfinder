//! The followed_companies table.

use sqlx::{SqliteConnection, SqlitePool};

/// How following a company stands (followed_companies.status).
pub const FOLLOWING: &str = "following";
pub const CONTACTED: &str = "contacted";
pub const APPLIED: &str = "applied";
pub const NOT_NOW: &str = "not_now";

/// The statuses, in the order the screen offers them.
pub const STATUSES: [&str; 4] = [FOLLOWING, CONTACTED, APPLIED, NOT_NOW];

/// A followed company, as the Companies screen and the scan read it.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Company {
    pub id: i64,
    pub name: String,
    /// "" when it has no career page.
    pub page_url: String,
    /// "" when it isn't followed on LinkedIn.
    pub linkedin_url: String,
    pub address: String,
    pub contact: String,
    pub notes: String,
    pub status: String,
    /// yyyy-mm-dd.
    pub follow_up_on: Option<String>,
    /// The tag a match with it gets (top, good, medium, poor), when it has one.
    pub override_score: Option<String>,
    /// The search its openings go to; None for the newest active one (search_service::first_active).
    pub job_search_id: Option<i64>,
    pub page_hash: String,
    pub checked_at: Option<i64>,
    pub changed_at: Option<i64>,
    pub error: String,
}

impl Company {
    /// Whether nothing of it can be checked: a lead, kept only for its notes and follow-up.
    pub fn is_lead(&self) -> bool {
        self.page_url.is_empty() && self.linkedin_url.is_empty()
    }
}

/// What the company form saves.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct CompanyFields {
    pub name: String,
    pub page_url: String,
    pub linkedin_url: String,
    pub address: String,
    pub contact: String,
    pub notes: String,
    pub status: String,
    pub follow_up_on: Option<String>,
    pub override_score: Option<String>,
    pub job_search_id: Option<i64>,
}

/// What a check of a company found, to keep.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Checked {
    /// The career page's text's hash, "" when it has no page (or it couldn't be read: the one
    /// before is kept then).
    pub page_hash: Option<String>,
    /// Whether the page's text changed since the check before.
    pub changed: bool,
    pub error: String,
}

/// The followed companies, by name.
pub async fn companies(db: &SqlitePool) -> sqlx::Result<Vec<Company>> {
    sqlx::query_as!(
        Company,
        r#"
        SELECT id AS "id!", name, page_url, linkedin_url, address, contact, notes, status, follow_up_on,
               override_score, job_search_id, page_hash, checked_at, changed_at, error
        FROM followed_companies
        ORDER BY name COLLATE NOCASE, id
        "#
    )
    .fetch_all(db)
    .await
}

/// The company with id, if there is one.
pub async fn find(db: &SqlitePool, id: i64) -> sqlx::Result<Option<Company>> {
    sqlx::query_as!(
        Company,
        r#"
        SELECT id AS "id!", name, page_url, linkedin_url, address, contact, notes, status, follow_up_on,
               override_score, job_search_id, page_hash, checked_at, changed_at, error
        FROM followed_companies
        WHERE id = ?1
        "#,
        id
    )
    .fetch_optional(db)
    .await
}

/// Saves fields as company id (0 for a new one); its id.
pub async fn save(db: &SqlitePool, id: i64, fields: &CompanyFields, now: i64) -> sqlx::Result<i64> {
    if id == 0 {
        let added = sqlx::query!(
            r#"
            INSERT INTO followed_companies
              (name, page_url, linkedin_url, address, contact, notes, status, follow_up_on, override_score,
               job_search_id, created_at, updated_at)
            VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?11)
            "#,
            fields.name,
            fields.page_url,
            fields.linkedin_url,
            fields.address,
            fields.contact,
            fields.notes,
            fields.status,
            fields.follow_up_on,
            fields.override_score,
            fields.job_search_id,
            now
        )
        .execute(db)
        .await?;
        return Ok(added.last_insert_rowid());
    }
    // A new career page, or a new search to add its openings to, is read afresh: its first
    // check doesn't count as a change, and gives the openings already there.
    sqlx::query!(
        r#"
        UPDATE followed_companies
        SET name = ?2, page_url = ?3, linkedin_url = ?4, address = ?5, contact = ?6, notes = ?7, status = ?8,
            follow_up_on = ?9, override_score = ?10, job_search_id = ?11, updated_at = ?12,
            page_hash = CASE WHEN page_url = ?3 AND job_search_id IS ?11 THEN page_hash ELSE '' END,
            checked_at = CASE WHEN page_url = ?3 AND linkedin_url = ?4 AND job_search_id IS ?11
                THEN checked_at ELSE NULL END
        WHERE id = ?1
        "#,
        id,
        fields.name,
        fields.page_url,
        fields.linkedin_url,
        fields.address,
        fields.contact,
        fields.notes,
        fields.status,
        fields.follow_up_on,
        fields.override_score,
        fields.job_search_id,
        now
    )
    .execute(db)
    .await?;
    Ok(id)
}

/// Whether another company than id has name (compared without case).
pub async fn name_taken(db: &SqlitePool, id: i64, name: &str) -> sqlx::Result<bool> {
    sqlx::query_scalar!(
        r#"SELECT EXISTS (SELECT 1 FROM followed_companies WHERE name = ?2 COLLATE NOCASE AND id != ?1) AS "taken!: bool""#,
        id,
        name
    )
    .fetch_one(db)
    .await
}

/// The search a company without its own adds its openings to: the newest active one.
pub async fn default_search(db: &mut SqliteConnection) -> sqlx::Result<Option<i64>> {
    sqlx::query_scalar!(
        r#"SELECT id AS "id!" FROM job_searches WHERE active = 1 ORDER BY created_at DESC, id DESC LIMIT 1"#
    )
    .fetch_optional(db)
    .await
}

/// Before search id is deleted: the companies adding their openings to it have their career
/// pages read afresh, so the search they move to (the default) gets the openings already there.
pub async fn search_deleted(db: &mut SqliteConnection, id: i64) -> sqlx::Result<()> {
    sqlx::query!(
        r#"UPDATE followed_companies SET page_hash = '', checked_at = NULL WHERE job_search_id = ?1"#,
        id
    )
    .execute(db)
    .await?;
    Ok(())
}

/// After the default search changed from before: the companies without their own search have
/// their career pages read afresh, so the openings already there go to the new one.
pub async fn default_search_changed(db: &mut SqliteConnection, before: Option<i64>) -> sqlx::Result<()> {
    if default_search(&mut *db).await? == before {
        return Ok(());
    }
    sqlx::query!(r#"UPDATE followed_companies SET page_hash = '', checked_at = NULL WHERE job_search_id IS NULL"#)
        .execute(db)
        .await?;
    Ok(())
}

/// Stops following company id; whether there was one.
pub async fn delete(db: &SqlitePool, id: i64) -> sqlx::Result<bool> {
    let deleted = sqlx::query!(r#"DELETE FROM followed_companies WHERE id = ?1"#, id)
        .execute(db)
        .await?;
    Ok(deleted.rows_affected() > 0)
}

/// The companies a scan of search_id checks: the ones whose openings go to it (one without a
/// search goes to the newest active one, search_service::first_active), with a page or a
/// LinkedIn page, not set to "not now", and not checked since checked_before.
pub async fn due_for_check(db: &SqlitePool, search_id: i64, checked_before: i64) -> sqlx::Result<Vec<Company>> {
    sqlx::query_as!(
        Company,
        r#"
        SELECT id AS "id!", name, page_url, linkedin_url, address, contact, notes, status, follow_up_on,
               override_score, job_search_id, page_hash, checked_at, changed_at, error
        FROM followed_companies
        WHERE (job_search_id = ?1
               OR (job_search_id IS NULL AND ?1 = (
                 SELECT id FROM job_searches WHERE active = 1 ORDER BY created_at DESC, id DESC LIMIT 1
               )))
          AND (page_url != '' OR linkedin_url != '')
          AND status != 'not_now'
          AND (checked_at IS NULL OR checked_at < ?2)
        ORDER BY checked_at IS NOT NULL, checked_at, id
        "#,
        search_id,
        checked_before
    )
    .fetch_all(db)
    .await
}

/// Keeps what the check of company id found at now.
pub async fn checked(db: &SqlitePool, id: i64, found: &Checked, now: i64) -> sqlx::Result<()> {
    let changed_at = found.changed.then_some(now);
    sqlx::query!(
        r#"
        UPDATE followed_companies
        SET page_hash = COALESCE(?2, page_hash), checked_at = ?3, changed_at = COALESCE(?4, changed_at), error = ?5
        WHERE id = ?1
        "#,
        id,
        found.page_hash,
        now,
        changed_at,
        found.error
    )
    .execute(db)
    .await?;
    Ok(())
}

/// The companies with an override score, as (name, tag).
pub async fn overrides(db: &SqlitePool) -> sqlx::Result<Vec<(String, String)>> {
    let rows = sqlx::query!(
        r#"
        SELECT name, override_score AS "override_score!"
        FROM followed_companies
        WHERE override_score IS NOT NULL
        "#
    )
    .fetch_all(db)
    .await?;
    Ok(rows.into_iter().map(|row| (row.name, row.override_score)).collect())
}

/// The companies whose follow-up day is today (yyyy-mm-dd) or past, not set to "not now", and
/// not told about since since: each is told once a day at most.
pub async fn follow_ups_due(db: &SqlitePool, today: &str, since: i64) -> sqlx::Result<Vec<Company>> {
    sqlx::query_as!(
        Company,
        r#"
        SELECT c.id AS "id!", c.name, c.page_url, c.linkedin_url, c.address, c.contact, c.notes, c.status,
               c.follow_up_on, c.override_score, c.job_search_id, c.page_hash, c.checked_at, c.changed_at, c.error
        FROM followed_companies c
        WHERE c.follow_up_on IS NOT NULL AND c.follow_up_on <= ?1
          AND c.status != 'not_now'
          AND NOT EXISTS (
            SELECT 1 FROM notifications n
            WHERE n.kind = 'follow_up' AND n.link = 'companies/' || c.id AND n.created_at >= ?2
          )
        ORDER BY c.follow_up_on, c.id
        "#,
        today,
        since
    )
    .fetch_all(db)
    .await
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fields(name: &str) -> CompanyFields {
        CompanyFields {
            name: name.to_string(),
            status: FOLLOWING.to_string(),
            ..CompanyFields::default()
        }
    }

    #[tokio::test]
    async fn a_lead_is_kept_but_never_due_for_a_check() {
        let db = crate::db::open_in_memory().await.expect("db");
        let id = save(&db, 0, &fields("Cafeteket"), 10).await.expect("saved");
        let saved = find(&db, id).await.expect("read").expect("there");
        assert!(saved.is_lead());
        sqlx::query!(
            r#"INSERT INTO job_searches (id, name, keywords, created_at, updated_at) VALUES (7, 'x', 'y', 0, 0)"#
        )
        .execute(&db)
        .await
        .expect("search");
        assert!(due_for_check(&db, 7, 100).await.expect("due").is_empty());
    }

    #[tokio::test]
    async fn a_company_with_a_page_is_checked_once_until_checked_before_passes() {
        let db = crate::db::open_in_memory().await.expect("db");
        sqlx::query!(
            r#"INSERT INTO job_searches (id, name, keywords, created_at, updated_at) VALUES (7, 'x', 'y', 0, 0)"#
        )
        .execute(&db)
        .await
        .expect("search");
        let id = save(
            &db,
            0,
            &CompanyFields {
                page_url: "https://ephort.dk/karriere".to_string(),
                ..fields("Ephort")
            },
            10,
        )
        .await
        .expect("saved");
        assert_eq!(due_for_check(&db, 7, 100).await.expect("due").len(), 1);
        let found = Checked {
            page_hash: Some("abc".to_string()),
            changed: false,
            error: String::new(),
        };
        checked(&db, id, &found, 100).await.expect("checked");
        assert!(due_for_check(&db, 7, 100).await.expect("due").is_empty());
        assert_eq!(due_for_check(&db, 7, 101).await.expect("due").len(), 1);
        // Another search than the newest active one doesn't check it.
        assert!(due_for_check(&db, 8, 101).await.expect("due").is_empty());
        // A new page starts over.
        let moved = CompanyFields {
            page_url: "https://ephort.dk/job".to_string(),
            ..fields("Ephort")
        };
        save(&db, id, &moved, 120).await.expect("saved");
        let saved = find(&db, id).await.expect("read").expect("there");
        assert_eq!(saved.page_hash, "");
        assert_eq!(saved.checked_at, None);
        // So does a new search to add its openings to: the openings already there go to it.
        checked(&db, id, &found, 130).await.expect("checked");
        let to_search = CompanyFields {
            job_search_id: Some(7),
            ..moved.clone()
        };
        save(&db, id, &to_search, 140).await.expect("saved");
        let saved = find(&db, id).await.expect("read").expect("there");
        assert_eq!(saved.page_hash, "");
        assert_eq!(saved.checked_at, None);
        // Saving it unchanged keeps the check.
        checked(&db, id, &found, 150).await.expect("checked");
        save(&db, id, &to_search, 160).await.expect("saved");
        let saved = find(&db, id).await.expect("read").expect("there");
        assert_eq!(saved.page_hash, "abc");
        assert_eq!(saved.checked_at, Some(150));
    }

    #[tokio::test]
    async fn a_new_default_search_reads_the_pages_of_companies_without_their_own_afresh() {
        let db = crate::db::open_in_memory().await.expect("db");
        sqlx::query!(
            r#"INSERT INTO job_searches (id, name, keywords, created_at, updated_at) VALUES (7, 'x', 'y', 0, 0)"#
        )
        .execute(&db)
        .await
        .expect("search");
        let page = |name: &str| CompanyFields {
            page_url: format!("https://{name}.dk/karriere"),
            ..fields(name)
        };
        let default = save(&db, 0, &page("webto"), 10).await.expect("saved");
        let own = save(
            &db,
            0,
            &CompanyFields {
                job_search_id: Some(7),
                ..page("ephort")
            },
            10,
        )
        .await
        .expect("saved");
        let found = Checked {
            page_hash: Some("abc".to_string()),
            changed: false,
            error: String::new(),
        };
        for id in [default, own] {
            checked(&db, id, &found, 100).await.expect("checked");
        }
        // The in-memory pool holds one connection: each step takes it and gives it back.
        let before = default_search(&mut db.acquire().await.expect("conn"))
            .await
            .expect("read");
        assert_eq!(before, Some(7));
        // Unchanged: both keep their check.
        default_search_changed(&mut db.acquire().await.expect("conn"), before)
            .await
            .expect("kept");
        assert_eq!(find(&db, default).await.expect("read").expect("there").page_hash, "abc");
        sqlx::query!(
            r#"INSERT INTO job_searches (id, name, keywords, created_at, updated_at) VALUES (8, 'z', 'y', 5, 5)"#
        )
        .execute(&db)
        .await
        .expect("search");
        default_search_changed(&mut db.acquire().await.expect("conn"), before)
            .await
            .expect("reset");
        let reset = find(&db, default).await.expect("read").expect("there");
        assert_eq!((reset.page_hash.as_str(), reset.checked_at), ("", None));
        assert_eq!(find(&db, own).await.expect("read").expect("there").page_hash, "abc");
    }

    #[tokio::test]
    async fn names_are_taken_without_case() {
        let db = crate::db::open_in_memory().await.expect("db");
        let id = save(&db, 0, &fields("Webto"), 10).await.expect("saved");
        assert!(name_taken(&db, 0, "webto").await.expect("read"));
        assert!(!name_taken(&db, id, "WEBTO").await.expect("read"));
    }
}
