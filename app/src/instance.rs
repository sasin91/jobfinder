//! One JobFinder per database: a second start on the same database opens the one that runs
//! instead of failing on its port. The running app says which database it runs on at
//! GET instance; a start asks that first (running_on). A start on the same database then asks
//! the running one's window to come to the front (bring_to_front, POST instance/front).

use std::sync::Arc;
use std::time::Duration;

use axum::Json;
use axum::extract::{Query, State};
use axum::http::{HeaderMap, StatusCode, header};
use serde::{Deserialize, Serialize};

use crate::server::AppState;

/// Where the running app answers which database it runs on.
pub const PATH: &str = "/instance";

/// Where a start asks the running app to bring its window to the front.
pub const FRONT_PATH: &str = "/instance/front";

/// Where JobFinder's terminal UI reads the desktop's live tasks.
pub const TASKS_PATH: &str = "/instance/tasks";

/// What instance answers as app, so another program on the port isn't taken for JobFinder.
const APP: &str = "jobfinder";

/// How long a start waits for a JobFinder on its port to answer: it answers in milliseconds, and
/// nothing on the port answers at once.
const ASK_TIMEOUT: Duration = Duration::from_secs(2);

/// GET instance's answer.
#[derive(Debug, Serialize, Deserialize)]
pub struct Instance {
    pub app: String,
    /// The database's full path, as the setup wizard shows it.
    pub database: String,
}

/// What runs on the port a start wants.
#[derive(Debug, PartialEq)]
pub enum Running {
    /// No JobFinder: nothing, or another program (which the start's own bind then says).
    None,
    /// A JobFinder on this database.
    Same,
    /// A JobFinder on another database, at this path.
    Other { database: String },
}

/// GET instance: this app, and the database it runs on.
pub async fn answer(State(state): State<Arc<AppState>>) -> Json<Instance> {
    Json(Instance {
        app: APP.to_string(),
        database: state.context.database.path.clone(),
    })
}

/// What bringing the desktop window to the front should show.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FrontTarget {
    Window,
    TaskManager,
    Page(String),
}

/// POST instance/front: brings the window to the front; 404 when this app runs without one (in
/// the browser), so the start opens the page instead.
#[derive(Deserialize)]
pub struct FrontRequest {
    #[serde(default)]
    task_manager: bool,
    #[serde(default)]
    link: Option<String>,
}

pub async fn front(State(state): State<Arc<AppState>>, Query(request): Query<FrontRequest>) -> StatusCode {
    let target = if let Some(link) = request
        .link
        .map(|value| value.trim().chars().filter(|ch| !ch.is_control()).take(120).collect::<String>())
        .filter(|value| !value.is_empty())
    {
        FrontTarget::Page(link)
    } else if request.task_manager {
        FrontTarget::TaskManager
    } else {
        FrontTarget::Window
    };
    match &state.front {
        Some(window) if window.send(target).is_ok() => StatusCode::NO_CONTENT,
        _ => StatusCode::NOT_FOUND,
    }
}

#[derive(Deserialize, Serialize)]
pub struct TaskRequest {
    database: String,
}

#[derive(Deserialize, Serialize)]
pub struct LiveTask {
    pub depth: usize,
    pub kind: String,
    pub what: String,
    pub process_id: Option<u32>,
    pub started_at: Option<i64>,
    pub paused: bool,
    pub stopping: bool,
}

pub async fn tasks(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Json(request): Json<TaskRequest>,
) -> Result<Json<Vec<LiveTask>>, StatusCode> {
    let origin = format!("http://127.0.0.1:{}", state.port);
    if headers.get(header::ORIGIN).is_none_or(|value| value != origin.as_str()) {
        return Err(StatusCode::FORBIDDEN);
    }
    if compared(state.context.database.path.clone(), &request.database) != Running::Same {
        return Err(StatusCode::NOT_FOUND);
    }
    let rows = crate::task_manager::local_rows(&state.context);
    Ok(Json(
        rows.into_iter()
            .map(|row| LiveTask {
                depth: row.depth,
                kind: row.kind.to_owned(),
                what: row.what,
                process_id: row.process_id,
                started_at: row.started_at,
                paused: row.paused,
                stopping: row.stopping,
            })
            .collect(),
    ))
}

pub fn live_task_client() -> Result<reqwest::Client, reqwest::Error> {
    reqwest::Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(Duration::from_millis(350))
        .build()
}

/// Polls the selected desktop directly over loopback.
pub async fn live_tasks(client: &reqwest::Client, port: u16, database: &str) -> Option<Vec<LiveTask>> {
    const MAX_RESPONSE_BYTES: usize = 512 * 1024;
    let origin = format!("http://127.0.0.1:{port}");
    let mut response = client
        .post(format!("{origin}{TASKS_PATH}"))
        .header(reqwest::header::ORIGIN, &origin)
        .json(&TaskRequest {
            database: database.to_owned(),
        })
        .send()
        .await
        .ok()?
        .error_for_status()
        .ok()?;
    let mut body = Vec::new();
    while let Some(chunk) = response.chunk().await.ok()? {
        if chunk.len() > MAX_RESPONSE_BYTES - body.len() {
            return None;
        }
        body.extend_from_slice(&chunk);
    }
    serde_json::from_slice(&body).ok()
}

/// Asks the JobFinder on 127.0.0.1:port to bring its window to the front; false when it has no
/// window or didn't answer.
pub async fn bring_to_front(port: u16, task_manager: bool) -> bool {
    let target = if task_manager {
        FrontTarget::TaskManager
    } else {
        FrontTarget::Window
    };
    bring_to_front_target(port, &target).await
}

/// Asks the JobFinder on 127.0.0.1:port to bring its window to the front and navigate to target.
pub async fn bring_to_front_target(port: u16, target: &FrontTarget) -> bool {
    let Ok(client) = reqwest::Client::builder().no_proxy().timeout(ASK_TIMEOUT).build() else {
        return false;
    };
    let own_page = format!("http://127.0.0.1:{port}");
    let params: [(&str, &str); 1] = match target {
        FrontTarget::Window => [("task_manager", "false")],
        FrontTarget::TaskManager => [("task_manager", "true")],
        FrontTarget::Page(link) => [("link", link.as_str())],
    };
    let Ok(url) = reqwest::Url::parse_with_params(&format!("{own_page}{FRONT_PATH}"), &params) else {
        return false;
    };
    let sent = client
        .post(url)
        // The server takes changes only from its own pages (server::allowed).
        .header(reqwest::header::ORIGIN, &own_page)
        .send()
        .await;
    sent.is_ok_and(|response| response.status() == StatusCode::NO_CONTENT)
}

/// Whether a JobFinder answers on 127.0.0.1:port, and on which database; database is this
/// start's, as DatabaseFile::path shows it.
pub async fn running_on(port: u16, database: &str) -> Running {
    let Ok(client) = reqwest::Client::builder().no_proxy().timeout(ASK_TIMEOUT).build() else {
        return Running::None;
    };
    let url = format!("http://127.0.0.1:{port}{PATH}");
    let answer = match client.get(&url).send().await {
        Ok(response) if response.status().is_success() => response.json::<Instance>().await.ok(),
        _ => None,
    };
    match answer {
        Some(instance) if instance.app == APP => compared(instance.database, database),
        _ => Running::None,
    }
}

/// Same when running is database, ignoring case on Windows, where paths do.
fn compared(running: String, database: &str) -> Running {
    let same = if cfg!(windows) {
        running.eq_ignore_ascii_case(database)
    } else {
        running == database
    };
    if same {
        Running::Same
    } else {
        Running::Other { database: running }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_same_database_is_the_same_path() {
        assert_eq!(
            compared("/home/a/jobfinder.sqlite".to_string(), "/home/a/jobfinder.sqlite"),
            Running::Same
        );
        assert_eq!(
            compared("/home/a/other.sqlite".to_string(), "/home/a/jobfinder.sqlite"),
            Running::Other {
                database: "/home/a/other.sqlite".to_string()
            }
        );
    }

    #[tokio::test]
    async fn nothing_on_the_port_is_no_jobfinder() {
        // Port 1 (tcpmux) is privileged and unused on a desktop.
        assert_eq!(running_on(1, "x").await, Running::None);
    }
}
