//! The job searches as the Job searches screen calls them (search_service, scan_service): made,
//! listed, scanned only with a model and a profile, and a dismissed post's match rejected with it.

use std::sync::{Arc, LazyLock};

use jobfinder::account::account_model;
use jobfinder::account::key_vault::KeyVault;
use jobfinder::context::Context;
use jobfinder::db;
use jobfinder::job_scan::scan_service;
use jobfinder::job_scan::search_service::{self, SaveError, SearchForm};
use jobfinder::matches::match_service;
use jobfinder::service_error::ErrorKind;
use jobfinder::taxonomy::Taxonomy;
use sqlx::Executor;

static TAXONOMY: LazyLock<Arc<Taxonomy>> = LazyLock::new(|| Arc::new(Taxonomy::load()));

/// The work on a new database: nothing in it but the local user.
async fn context() -> Arc<Context> {
    let db = db::open_in_memory().await.unwrap();
    Arc::new(Context::new(db, TAXONOMY.clone(), KeyVault::with_key_in_memory()))
}

fn form(name: &str, keywords: &str) -> SearchForm {
    SearchForm {
        name: name.to_string(),
        keywords: keywords.to_string(),
        tailor_from_score: "60".to_string(),
        active: "1".to_string(),
        ..SearchForm::new_search()
    }
}

#[tokio::test]
async fn a_job_search_is_made_listed_and_scanned_only_with_a_model_and_a_profile() {
    let context = context().await;
    // The form says what's wrong.
    let Err(SaveError::Invalid(errors)) = search_service::save(&context, 0, &form("Backend", "")).await else {
        panic!("a search without keywords is refused");
    };
    assert!(errors.contains(&"Say what to look for.".to_string()), "{errors:?}");

    let saved = SearchForm {
        location: "Odense".to_string(),
        remote_ok: "1".to_string(),
        skipped_sites: "jobnet.dk".to_string(),
        ..form("Backend", "PHP udvikler")
    };
    let Ok((id, said)) = search_service::save(&context, 0, &saved).await else {
        panic!("the search is saved");
    };
    assert!(said.starts_with("Your job search is saved."), "{said}");
    let page = search_service::search_page(&context, id, false, "").await.unwrap();
    assert!(
        page.summary
            .line
            .starts_with("PHP udvikler · Odense · remote too · skips jobnet.dk · tailors from 60"),
        "{}",
        page.summary.line
    );
    assert!(page.posts.is_empty());
    let list = search_service::searches(&context).await.unwrap();
    assert_eq!(list.searches[0].name, "Backend");
    assert!(
        list.searches[0].meta.contains("0 found, 0 matched · not scanned yet"),
        "{}",
        list.searches[0].meta
    );

    // Without a model picked for evaluating job posts, nothing is scanned.
    let no_model = scan_service::scan_now(Arc::clone(&context)).await.unwrap_err();
    assert!(
        no_model.message.contains("Pick one on the API key page."),
        "{}",
        no_model.message
    );

    // A model scans too, once there is a profile to match with.
    account_model::save(
        context.db(),
        &context.key_vault,
        "local",
        "stand-in",
        "http://127.0.0.1:9/v1",
        "",
    )
    .await
    .unwrap();
    let no_profile = scan_service::scan_now(Arc::clone(&context)).await.unwrap_err();
    assert!(
        no_profile.message.contains("Read your CV in setup first."),
        "{}",
        no_profile.message
    );
    let runs: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM job_search_runs")
        .fetch_one(context.db())
        .await
        .unwrap();
    assert_eq!(runs, 0);

    let unknown = search_service::search_page(&context, 99, false, "")
        .await
        .err()
        .unwrap();
    assert_eq!(unknown.kind, ErrorKind::NotFound);
}

#[tokio::test]
async fn dismissing_a_found_post_rejects_its_match_and_rejecting_the_match_dismisses_it() {
    let context = context().await;
    let Ok((id, _)) = search_service::save(&context, 0, &form("Backend", "PHP")).await else {
        panic!("the search is saved");
    };
    context
        .db()
        .execute(sqlx::raw_sql(
            r#"
            INSERT INTO matches (id, job_title, company, job_text, score, points, max_points, tag, created_at)
            VALUES (5, 'PHP developer', 'Acme', 'post', 0.8, 8, 10, 'good', 100);
            INSERT INTO scanned_job_posts (id, job_search_id, url, url_hash, title, status, match_id, found_at)
            VALUES (1, 1, 'https://jobnet.dk/1', 'x', 'PHP developer', 'matched', 5, 100);
            "#,
        ))
        .await
        .unwrap();
    let page = search_service::search_page(&context, id, false, "").await.unwrap();
    assert!(page.posts[0].match_link.is_some(), "the post opens its match");

    assert_eq!(search_service::dismiss(&context, 1, false).await.unwrap(), id);
    let rejected: Option<i64> = sqlx::query_scalar("SELECT rejected_at FROM matches WHERE id = 5")
        .fetch_one(context.db())
        .await
        .unwrap();
    assert!(rejected.is_some());
    search_service::dismiss(&context, 1, true).await.unwrap();
    let status = || async {
        sqlx::query_scalar::<_, String>("SELECT status FROM scanned_job_posts WHERE id = 1")
            .fetch_one(context.db())
            .await
            .unwrap()
    };
    assert_eq!(status().await, "matched");

    // Rejected on the Match screen, the post is dismissed with it.
    match_service::reject(&context, 5, &["salary".to_string()], &[], false)
        .await
        .unwrap();
    assert_eq!(status().await, "dismissed");
}

#[tokio::test]
async fn gaming_waits_for_consent_and_routes_only_to_the_selected_saved_key() {
    use axum::{Json, Router, routing::post};
    use jobfinder::account::task_model;
    use jobfinder::game_mode::stand_in;
    use jobfinder::llm::{Adapter, Effort};
    use jobfinder::matches::llm_key;
    use serde_json::json;
    use std::time::Duration;
    let context = context().await;
    let db = context.db();
    for provider in ["local", "openai", "anthropic"] {
        account_model::save(
            db,
            &context.key_vault,
            provider,
            "fixture",
            "http://127.0.0.1:9",
            "synthetic",
        )
        .await
        .unwrap();
    }
    account_model::save_uses(
        db,
        &account_model::UseChoices {
            job_evaluation: Some("local".into()),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    context.game_mode.set_manual(true);
    let judge = || llm_key::llm(&context, &task_model::JUDGE);
    assert!(tokio::time::timeout(Duration::from_millis(100), judge()).await.is_err());
    // The actual scheduled scan waits at admission with both dormant keys.
    let scheduled = || scan_service::scan(context.clone(), scan_service::Started::BySchedule { every_hours: 2 });
    assert!(
        tokio::time::timeout(Duration::from_millis(100), scheduled())
            .await
            .is_err()
    );
    assert!(
        tokio::time::timeout(
            Duration::from_millis(100),
            match_service::extract_job(&context, "Synthetic post")
        )
        .await
        .is_err()
    );
    stand_in::choose(&context, "anthropic").await.unwrap();
    // Consent lets a scheduled scan reach the next prerequisite, without sending a request.
    assert!(scheduled().await.unwrap_err().message.contains("profile"));

    sqlx::query("UPDATE scan_preferences SET activity=json_object('phase', 'matching_post') WHERE id=1")
        .execute(db).await.unwrap();
    let mut keyed = jobfinder::task_scope::with_scan(db.clone(), judge()).await.unwrap();
    assert_eq!(keyed.written_by, "anthropic/fixture");
    let status: String = sqlx::query_scalar("SELECT activity FROM scan_preferences WHERE id=1")
        .fetch_one(db).await.unwrap();
    let status: serde_json::Value = serde_json::from_str(&status).unwrap();
    assert_eq!(status["model"], json!({
        "provider": "anthropic",
        "name": "fixture",
        "reason": "gaming_standby"
    }));
    let Adapter::Anthropic(adapter) = &mut keyed.llm.adapter else {
        panic!("wrong provider")
    };
    // Only the selected adapter is allowed to send, to this loopback mock.
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    adapter.base_url = format!("http://{}", listener.local_addr().unwrap());
    let mock = Router::new().route(
        "/v1/messages",
        post(|| async { Json(json!({"content":[{"type":"text", "text":"{\"ok\":true}"}], "stop_reason":"end_turn"})) }),
    );
    let server = tokio::spawn(async move { axum::serve(listener, mock).await.unwrap() });
    let (answer, calls) = jobfinder::llm::transcript::recording(keyed.llm.structured(
        "synthetic system",
        "synthetic CV",
        &json!({"type":"object"}),
        Effort::Low,
        64,
    ))
    .await;
    assert_eq!(answer.unwrap(), json!({"ok":true}));
    assert_eq!(calls[0].asked, "Anthropic");
    assert_eq!(calls[0].answered, "Completed");
    server.abort();
    context.key_vault.delete(db, "anthropic").await.unwrap();
    assert!(tokio::time::timeout(Duration::from_millis(100), judge()).await.is_err());
    assert!(
        tokio::time::timeout(Duration::from_millis(100), scheduled())
            .await
            .is_err()
    );
    account_model::delete_key(db, &context.key_vault, "anthropic")
        .await
        .unwrap();
    assert!(stand_in::selected(db).await.unwrap().is_none());
    assert!(tokio::time::timeout(Duration::from_millis(100), judge()).await.is_err());
    stand_in::choose(&context, "openai").await.unwrap();
    assert_eq!(judge().await.unwrap().written_by, "openai/fixture");
}

#[tokio::test]
async fn auto_write_top_matches_defaults_to_three_and_updates_from_settings_and_setup() {
    use jobfinder::setup::setup_steps;

    let context = context().await;
    assert_eq!(scan_service::auto_write_top(context.db()).await.unwrap(), 3);

    let step = setup_steps::search_step(&context).await.unwrap();
    assert_eq!(step.auto_write_top, "3");

    // Setup rejects invalid values.
    let mut setup_form = step.form.clone();
    setup_form.name = "Backend".into();
    setup_form.keywords = "Rust".into();
    let Err(SaveError::Invalid(errs)) = setup_steps::save_search(&context, &step, setup_form.clone(), "", "-2").await
    else {
        panic!("negative auto-write limit must be rejected");
    };
    assert!(errs.iter().any(|e| e.contains("0 to 100")), "{errs:?}");

    // Setup persists a valid custom limit.
    assert!(
        setup_steps::save_search(&context, &step, setup_form, "", "5")
            .await
            .is_ok()
    );
    assert_eq!(scan_service::auto_write_top(context.db()).await.unwrap(), 5);
    assert_eq!(setup_steps::search_step(&context).await.unwrap().auto_write_top, "5");

    // Settings updates it (including 0 = off) and rejects out-of-range values.
    scan_service::save_auto_write_top(context.db(), 0).await.unwrap();
    assert_eq!(scan_service::auto_write_top(context.db()).await.unwrap(), 0);
    assert!(scan_service::save_auto_write_top(context.db(), 101).await.is_err());
}

#[tokio::test]
async fn finishing_a_scan_updates_last_scan_and_clears_snooze() {
    use jobfinder::job_scan::scan_prompt;

    let context = context().await;
    let db = context.db();

    // Provide the prerequisites (an evaluation key and profile) so scan() completes cleanly.
    account_model::save(
        db,
        &context.key_vault,
        "openai",
        "gpt-5.4-mini",
        "",
        "sk-1234567890abcdef",
    )
    .await
    .unwrap();
    account_model::save_uses(
        db,
        &account_model::UseChoices {
            job_evaluation: Some("openai".into()),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    sqlx::query("INSERT INTO profile (id, name, title, location, about, created_at, updated_at) VALUES (1, 'Alex', 'Dev', 'Copenhagen', 'Rust dev', 1, 1)")
        .execute(db)
        .await
        .unwrap();

    let far_future = chrono::Utc::now().timestamp() + 14_400;
    scan_prompt::set_snooze_until(db, far_future).await.unwrap();
    assert_eq!(scan_prompt::read_state(db).await.unwrap().snooze_until, far_future);
    assert_eq!(scan_prompt::read_state(db).await.unwrap().last_scan, 0);

    let report = scan_service::scan(Arc::clone(&context), scan_service::Started::ByHand)
        .await
        .unwrap();
    assert!(report.stopped.is_none());

    let state = scan_prompt::read_state(db).await.unwrap();
    assert!(state.last_scan > 0, "last_scan should be updated after scan finishes");
    assert_eq!(state.snooze_until, 0, "snooze_until should be cleared after scan finishes");
}
