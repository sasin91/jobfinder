//! Persistent history of finished Task Manager jobs and everything underneath them: wall & paused
//! duration, status, model calls, tokens, bytes processed/downloaded, child CPU time, and peak RAM.

use std::collections::{HashMap, HashSet};

use sqlx::{Row, Sqlite, SqlitePool, Transaction};

use super::link_in;

/// Maximum number of top-level jobs kept in `task_history`. Older roots cascade-delete their trees.
const MAX_ROOTS: i64 = 200;

/// Default number of top-level jobs fetched for the Task Manager History view.
pub const DEFAULT_LIMIT: i64 = 100;

/// How a task finished.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TaskStatus {
    Completed,
    Failed,
    Stopped,
}

impl TaskStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            TaskStatus::Completed => "completed",
            TaskStatus::Failed => "failed",
            TaskStatus::Stopped => "stopped",
        }
    }

    pub fn from_str(raw: &str) -> Self {
        match raw {
            "failed" => TaskStatus::Failed,
            "stopped" => TaskStatus::Stopped,
            _ => TaskStatus::Completed,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            TaskStatus::Completed => "Done",
            TaskStatus::Failed => "Failed",
            TaskStatus::Stopped => "Stopped",
        }
    }
}

/// Resource counters recorded on a running piece of work before roll-up.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct WorkMetrics {
    pub provider: Option<String>,
    pub model: Option<String>,
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub bytes: u64,
    pub cpu_ms: u64,
    pub peak_rss_kb: u64,
}

/// A finished piece of work with all finished children underneath it and rolled-up resource totals.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CompletedWork {
    pub kind: &'static str,
    pub what: String,
    pub status: TaskStatus,
    pub started_at: i64,
    pub finished_at: i64,
    pub duration_ms: u64,
    pub paused_ms: u64,
    pub provider: Option<String>,
    pub model: Option<String>,
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub bytes: u64,
    pub cpu_ms: u64,
    pub peak_rss_kb: u64,
    pub child_count: u64,
    pub model_calls: u64,
    pub children: Vec<CompletedWork>,
}

impl CompletedWork {
    /// Rolls up counts and resources from direct children (which already hold their own rollups).
    pub fn rollup_children(&mut self, is_model_call: bool) {
        let mut child_count = 0u64;
        let mut model_calls = u64::from(is_model_call);
        for child in &self.children {
            child_count = child_count.saturating_add(1).saturating_add(child.child_count);
            model_calls = model_calls.saturating_add(child.model_calls);
            self.input_tokens = self.input_tokens.saturating_add(child.input_tokens);
            self.output_tokens = self.output_tokens.saturating_add(child.output_tokens);
            self.bytes = self.bytes.saturating_add(child.bytes);
            self.cpu_ms = self.cpu_ms.saturating_add(child.cpu_ms);
            self.peak_rss_kb = self.peak_rss_kb.max(child.peak_rss_kb);
        }
        self.child_count = child_count;
        self.model_calls = model_calls;
    }
}

/// One persisted task row as shown in Task Manager History.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HistoryRow {
    pub id: i64,
    pub parent_id: Option<i64>,
    pub root_id: i64,
    pub depth: usize,
    pub kind: String,
    pub what: String,
    pub status: TaskStatus,
    pub started_at: i64,
    pub finished_at: i64,
    pub duration_ms: u64,
    pub paused_ms: u64,
    pub provider: Option<String>,
    pub model: Option<String>,
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub bytes: u64,
    pub cpu_ms: u64,
    pub peak_rss_kb: u64,
    pub child_count: u64,
    pub model_calls: u64,
}

impl HistoryRow {
    /// First http(s) URL in `what`, if any.
    pub fn link(&self) -> Option<&str> {
        link_in(&self.what)
    }

    /// Wall duration excluding paused time.
    pub fn active_ms(&self) -> u64 {
        self.duration_ms.saturating_sub(self.paused_ms)
    }

    /// Whether this row has child steps recorded underneath it.
    pub fn has_children(&self) -> bool {
        self.child_count > 0
    }

    /// Formatted duration string (plus paused duration when meaningful).
    pub fn duration_text(&self) -> String {
        let base = format_duration_ms(self.duration_ms);
        if self.paused_ms >= 1_000 {
            format!("{base} (paused {})", format_duration_ms(self.paused_ms))
        } else {
            base
        }
    }

    /// Compact, human-readable resource summary for this job (and everything underneath it).
    pub fn resource_summary(&self) -> String {
        let mut parts = Vec::new();
        if self.child_count > 0 {
            parts.push(if self.child_count == 1 {
                "1 step".to_string()
            } else {
                format!("{} steps", self.child_count)
            });
        }
        if self.model_calls > 0 && self.kind != "Model call" {
            parts.push(if self.model_calls == 1 {
                "1 LLM call".to_string()
            } else {
                format!("{} LLM calls", self.model_calls)
            });
        }
        if self.kind == "Model call"
            && let Some(provider) = self.provider.as_deref()
            && !provider.is_empty()
        {
            parts.push(provider.to_string());
        }
        if self.input_tokens > 0 || self.output_tokens > 0 {
            parts.push(format!(
                "{} in / {} out tok",
                format_count(self.input_tokens),
                format_count(self.output_tokens)
            ));
        }
        if self.bytes > 0 {
            parts.push(format_bytes(self.bytes));
        }
        if self.cpu_ms > 0 {
            parts.push(format!("CPU {}", format_duration_ms(self.cpu_ms)));
        }
        if self.peak_rss_kb > 0 {
            parts.push(format!("RAM {}", format_bytes(self.peak_rss_kb.saturating_mul(1024))));
        }
        parts.join(" · ")
    }
}

/// Persists a finished root task and its entire subtree in one SQLite transaction, pruning old roots.
pub async fn save(db: &SqlitePool, root: &CompletedWork) -> Result<i64, sqlx::Error> {
    let mut tx = crate::db::write_transaction(db).await?;
    let root_id = insert_node(&mut tx, None, None, 0, root).await?;
    sqlx::query("UPDATE task_history SET root_id = ? WHERE id = ?")
        .bind(root_id)
        .bind(root_id)
        .execute(&mut *tx)
        .await?;
    insert_children(&mut tx, root_id, root_id, 1, &root.children).await?;
    prune_old_roots(&mut tx).await?;
    tx.commit().await?;
    Ok(root_id)
}

fn insert_children<'a>(
    tx: &'a mut Transaction<'_, Sqlite>,
    parent_id: i64,
    root_id: i64,
    depth: usize,
    children: &'a [CompletedWork],
) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<(), sqlx::Error>> + Send + 'a>> {
    Box::pin(async move {
        for child in children {
            let child_id = insert_node(tx, Some(parent_id), Some(root_id), depth, child).await?;
            if !child.children.is_empty() {
                insert_children(tx, child_id, root_id, depth + 1, &child.children).await?;
            }
        }
        Ok(())
    })
}

async fn insert_node(
    tx: &mut Transaction<'_, Sqlite>,
    parent_id: Option<i64>,
    root_id: Option<i64>,
    depth: usize,
    node: &CompletedWork,
) -> Result<i64, sqlx::Error> {
    let result = sqlx::query(
        "INSERT INTO task_history (
            parent_id, root_id, depth, kind, what, status,
            started_at, finished_at, duration_ms, paused_ms,
            provider, model, input_tokens, output_tokens, bytes,
            cpu_ms, peak_rss_kb, child_count, model_calls
        ) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
    )
    .bind(parent_id)
    .bind(root_id)
    .bind(i64::try_from(depth).unwrap_or(0))
    .bind(node.kind)
    .bind(&node.what)
    .bind(node.status.as_str())
    .bind(node.started_at)
    .bind(node.finished_at)
    .bind(to_i64(node.duration_ms))
    .bind(to_i64(node.paused_ms))
    .bind(node.provider.as_deref())
    .bind(node.model.as_deref())
    .bind(to_i64(node.input_tokens))
    .bind(to_i64(node.output_tokens))
    .bind(to_i64(node.bytes))
    .bind(to_i64(node.cpu_ms))
    .bind(to_i64(node.peak_rss_kb))
    .bind(to_i64(node.child_count))
    .bind(to_i64(node.model_calls))
    .execute(&mut **tx)
    .await?;
    Ok(result.last_insert_rowid())
}

async fn prune_old_roots(tx: &mut Transaction<'_, Sqlite>) -> Result<(), sqlx::Error> {
    sqlx::query(
        "DELETE FROM task_history
         WHERE parent_id IS NULL
           AND id NOT IN (
               SELECT id FROM task_history
               WHERE parent_id IS NULL
               ORDER BY started_at DESC, id DESC
               LIMIT ?
           )",
    )
    .bind(MAX_ROOTS)
    .execute(&mut **tx)
    .await?;
    Ok(())
}

/// Recent top-level jobs, newest first.
pub async fn recent_roots(db: &SqlitePool, limit: i64) -> Result<Vec<HistoryRow>, sqlx::Error> {
    let rows = sqlx::query(
        "SELECT id, parent_id, root_id, depth, kind, what, status,
                started_at, finished_at, duration_ms, paused_ms,
                provider, model, input_tokens, output_tokens, bytes,
                cpu_ms, peak_rss_kb, child_count, model_calls
         FROM task_history
         WHERE parent_id IS NULL
         ORDER BY started_at DESC, id DESC
         LIMIT ?",
    )
    .bind(limit.max(1))
    .fetch_all(db)
    .await?;
    rows.iter().map(row_from_sql).collect()
}

/// Every row in one job's tree (root + all descendants), in pre-order traversal order.
pub async fn subtree(db: &SqlitePool, root_id: i64) -> Result<Vec<HistoryRow>, sqlx::Error> {
    let rows = sqlx::query(
        "SELECT id, parent_id, root_id, depth, kind, what, status,
                started_at, finished_at, duration_ms, paused_ms,
                provider, model, input_tokens, output_tokens, bytes,
                cpu_ms, peak_rss_kb, child_count, model_calls
         FROM task_history
         WHERE root_id = ?
         ORDER BY id ASC",
    )
    .bind(root_id)
    .fetch_all(db)
    .await?;
    rows.iter().map(row_from_sql).collect()
}

/// Visible history rows for a collapsible tree view: recent roots, plus descendants of any node
/// whose `id` is in `expanded`.
pub async fn visible_rows(
    db: &SqlitePool,
    expanded: &HashSet<i64>,
    limit: i64,
) -> Result<Vec<HistoryRow>, sqlx::Error> {
    let roots = recent_roots(db, limit).await?;
    let mut out = Vec::with_capacity(roots.len());
    for root in roots {
        let root_id = root.id;
        let is_expanded = expanded.contains(&root_id) && root.has_children();
        out.push(root);
        if is_expanded {
            let tree = subtree(db, root_id).await?;
            let mut by_parent: HashMap<i64, Vec<HistoryRow>> = HashMap::new();
            for node in tree {
                if let Some(pid) = node.parent_id {
                    by_parent.entry(pid).or_default().push(node);
                }
            }
            append_expanded(&by_parent, root_id, expanded, &mut out);
        }
    }
    Ok(out)
}

fn append_expanded(
    by_parent: &HashMap<i64, Vec<HistoryRow>>,
    parent_id: i64,
    expanded: &HashSet<i64>,
    out: &mut Vec<HistoryRow>,
) {
    let Some(children) = by_parent.get(&parent_id) else {
        return;
    };
    for child in children {
        let child_id = child.id;
        let expand_child = expanded.contains(&child_id) && child.has_children();
        out.push(child.clone());
        if expand_child {
            append_expanded(by_parent, child_id, expanded, out);
        }
    }
}

/// IDs of every node with children in one root's subtree (for "expand all" on a job).
pub async fn expandable_ids(db: &SqlitePool, root_id: i64) -> Result<Vec<i64>, sqlx::Error> {
    sqlx::query_scalar("SELECT id FROM task_history WHERE root_id = ? AND child_count > 0 ORDER BY id ASC")
        .bind(root_id)
        .fetch_all(db)
        .await
}

/// Total number of stored top-level jobs.
pub async fn root_count(db: &SqlitePool) -> Result<i64, sqlx::Error> {
    sqlx::query_scalar("SELECT COUNT(*) FROM task_history WHERE parent_id IS NULL")
        .fetch_one(db)
        .await
}

/// Deletes all recorded task history.
pub async fn clear(db: &SqlitePool) -> Result<u64, sqlx::Error> {
    let res = sqlx::query("DELETE FROM task_history").execute(db).await?;
    Ok(res.rows_affected())
}

fn row_from_sql(row: &sqlx::sqlite::SqliteRow) -> Result<HistoryRow, sqlx::Error> {
    let id: i64 = row.try_get("id")?;
    let root_id: Option<i64> = row.try_get("root_id")?;
    let status: String = row.try_get("status")?;
    Ok(HistoryRow {
        id,
        parent_id: row.try_get("parent_id")?,
        root_id: root_id.unwrap_or(id),
        depth: usize::try_from(row.try_get::<i64, _>("depth")?).unwrap_or(0),
        kind: row.try_get("kind")?,
        what: row.try_get("what")?,
        status: TaskStatus::from_str(&status),
        started_at: row.try_get("started_at")?,
        finished_at: row.try_get("finished_at")?,
        duration_ms: from_i64(row.try_get("duration_ms")?),
        paused_ms: from_i64(row.try_get("paused_ms")?),
        provider: row.try_get("provider")?,
        model: row.try_get("model")?,
        input_tokens: from_i64(row.try_get("input_tokens")?),
        output_tokens: from_i64(row.try_get("output_tokens")?),
        bytes: from_i64(row.try_get("bytes")?),
        cpu_ms: from_i64(row.try_get("cpu_ms")?),
        peak_rss_kb: from_i64(row.try_get("peak_rss_kb")?),
        child_count: from_i64(row.try_get("child_count")?),
        model_calls: from_i64(row.try_get("model_calls")?),
    })
}

fn to_i64(value: u64) -> i64 {
    i64::try_from(value).unwrap_or(i64::MAX)
}

fn from_i64(value: i64) -> u64 {
    u64::try_from(value.max(0)).unwrap_or(0)
}

/// Human-friendly duration from milliseconds: `"380 ms"`, `"4.2 s"`, `"2m 14s"`, `"1h 04m"`.
pub fn format_duration_ms(ms: u64) -> String {
    if ms < 1_000 {
        format!("{ms} ms")
    } else if ms < 60_000 {
        let tenths = (ms + 50) / 100;
        let secs = tenths / 10;
        let frac = tenths % 10;
        if secs >= 60 {
            "1m 00s".to_string()
        } else if frac == 0 {
            format!("{secs} s")
        } else {
            format!("{secs}.{frac} s")
        }
    } else {
        let total_secs = ms / 1_000;
        let hours = total_secs / 3_600;
        let mins = (total_secs % 3_600) / 60;
        let secs = total_secs % 60;
        if hours > 0 {
            format!("{hours}h {mins:02}m")
        } else {
            format!("{mins}m {secs:02}s")
        }
    }
}

/// Compact token/item count: `"850"`, `"1.2k"`, `"42.3k"`, `"1.4M"`.
pub fn format_count(n: u64) -> String {
    if n >= 1_000_000 {
        format!("{:.1}M", n as f64 / 1_000_000.0)
    } else if n >= 1_000 {
        format!("{:.1}k", n as f64 / 1_000.0)
    } else {
        n.to_string()
    }
}

/// Compact byte size: `"512 B"`, `"142 KB"`, `"1.8 MB"`, `"2.4 GB"`.
pub fn format_bytes(bytes: u64) -> String {
    const KB: f64 = 1024.0;
    const MB: f64 = 1024.0 * 1024.0;
    const GB: f64 = 1024.0 * 1024.0 * 1024.0;
    let b = bytes as f64;
    if b >= GB {
        format!("{:.1} GB", b / GB)
    } else if b >= MB {
        format!("{:.1} MB", b / MB)
    } else if b >= KB {
        format!("{} KB", (bytes + 512) / 1024)
    } else {
        format!("{bytes} B")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn formats_durations_counts_and_bytes() {
        assert_eq!(format_duration_ms(0), "0 ms");
        assert_eq!(format_duration_ms(380), "380 ms");
        assert_eq!(format_duration_ms(4_210), "4.2 s");
        assert_eq!(format_duration_ms(12_000), "12 s");
        assert_eq!(format_duration_ms(134_000), "2m 14s");
        assert_eq!(format_duration_ms(3_840_000), "1h 04m");

        assert_eq!(format_count(850), "850");
        assert_eq!(format_count(1_250), "1.2k");
        assert_eq!(format_count(42_340), "42.3k");
        assert_eq!(format_count(1_450_000), "1.4M");

        assert_eq!(format_bytes(512), "512 B");
        assert_eq!(format_bytes(145_408), "142 KB");
        assert_eq!(format_bytes(1_887_437), "1.8 MB");
    }

    #[tokio::test]
    async fn saves_and_expands_nested_history_tree_with_rollups() {
        let db = crate::db::open_in_memory().await.unwrap();
        let mut model_call = CompletedWork {
            kind: "Model call",
            what: "gpt-5.4-mini".into(),
            status: TaskStatus::Completed,
            started_at: 1_700_000_002,
            finished_at: 1_700_000_006,
            duration_ms: 4_200,
            paused_ms: 0,
            provider: Some("OpenAI".into()),
            model: Some("gpt-5.4-mini".into()),
            input_tokens: 3_100,
            output_tokens: 620,
            bytes: 0,
            cpu_ms: 0,
            peak_rss_kb: 0,
            child_count: 0,
            model_calls: 0,
            children: vec![],
        };
        model_call.rollup_children(true);

        let mut pdf = CompletedWork {
            kind: "PDF reader",
            what: "142 KB".into(),
            status: TaskStatus::Completed,
            started_at: 1_700_000_001,
            finished_at: 1_700_000_002,
            duration_ms: 220,
            paused_ms: 0,
            provider: None,
            model: None,
            input_tokens: 0,
            output_tokens: 0,
            bytes: 145_408,
            cpu_ms: 110,
            peak_rss_kb: 24_576,
            child_count: 0,
            model_calls: 0,
            children: vec![],
        };
        pdf.rollup_children(false);

        let mut matching = CompletedWork {
            kind: "Matching",
            what: "https://example.com/job/1".into(),
            status: TaskStatus::Completed,
            started_at: 1_700_000_001,
            finished_at: 1_700_000_006,
            duration_ms: 5_000,
            paused_ms: 0,
            provider: None,
            model: None,
            input_tokens: 0,
            output_tokens: 0,
            bytes: 0,
            cpu_ms: 0,
            peak_rss_kb: 0,
            child_count: 0,
            model_calls: 0,
            children: vec![pdf, model_call],
        };
        matching.rollup_children(false);

        let mut scan = CompletedWork {
            kind: "Job scan",
            what: "Manual scan".into(),
            status: TaskStatus::Completed,
            started_at: 1_700_000_000,
            finished_at: 1_700_000_010,
            duration_ms: 10_000,
            paused_ms: 2_000,
            provider: None,
            model: None,
            input_tokens: 0,
            output_tokens: 0,
            bytes: 0,
            cpu_ms: 0,
            peak_rss_kb: 0,
            child_count: 0,
            model_calls: 0,
            children: vec![matching],
        };
        scan.rollup_children(false);

        let root_id = save(&db, &scan).await.unwrap();
        assert_eq!(root_count(&db).await.unwrap(), 1);

        // Collapsed: only root shows, with rolled-up totals.
        let collapsed = visible_rows(&db, &HashSet::new(), 20).await.unwrap();
        assert_eq!(collapsed.len(), 1);
        let root = &collapsed[0];
        assert_eq!(root.id, root_id);
        assert_eq!(root.child_count, 3);
        assert_eq!(root.model_calls, 1);
        assert_eq!(root.input_tokens, 3_100);
        assert_eq!(root.output_tokens, 620);
        assert_eq!(root.bytes, 145_408);
        assert_eq!(root.cpu_ms, 110);
        assert_eq!(root.peak_rss_kb, 24_576);
        assert_eq!(root.duration_text(), "10 s (paused 2 s)");
        assert!(root.resource_summary().contains("3 steps"));
        assert!(root.resource_summary().contains("1 LLM call"));
        assert!(root.resource_summary().contains("3.1k in / 620 out tok"));

        // Expanding root shows Matching (depth 1), still hiding Matching's children.
        let mut expanded = HashSet::from([root_id]);
        let level1 = visible_rows(&db, &expanded, 20).await.unwrap();
        assert_eq!(level1.len(), 2);
        assert_eq!((level1[1].depth, level1[1].kind.as_str()), (1, "Matching"));

        // Expanding Matching too reveals PDF reader & Model call (depth 2).
        expanded.insert(level1[1].id);
        let level2 = visible_rows(&db, &expanded, 20).await.unwrap();
        assert_eq!(level2.len(), 4);
        assert_eq!(
            level2.iter().map(|r| (r.depth, r.kind.as_str())).collect::<Vec<_>>(),
            vec![(0, "Job scan"), (1, "Matching"), (2, "PDF reader"), (2, "Model call")]
        );

        assert!(clear(&db).await.unwrap() >= 1);
        assert_eq!(root_count(&db).await.unwrap(), 0);
    }
}
