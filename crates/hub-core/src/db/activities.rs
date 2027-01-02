//! Activity rows: one per API call, as Orbit's `activity_log` records commands. Ported from the old Rust Hub's
//! `activity_list.rs`, `activity_http.rs` and `read_audit.rs`, on Orbit's `activities` table.

use chrono::{DateTime, Utc};
use laravel::db::Row;
use orbit_hub_shared_operations::TaskTarget;
use serde::Serialize;
use serde_json::Value;

use super::{Result, sql, time, ts};

/// `SELECT <columns> FROM activities <rest>` as one `&'static str`.
macro_rules! const_format_select {
    ($rest:literal) => {
        concat!(
            "SELECT id, request_id, command, status, error_code, message, caller_node, caller_ip, target_node, ",
            "target_type, target_id, operation_id, duration_ms, exit_code, properties, created_at FROM activities ",
            $rest
        )
    };
}
/// How long a successful read of one command, caller address and path stays sampled: Orbit's read audit writes such
/// a read once per window (`READ_SAMPLE_SECONDS`), so polling does not fill the table.
pub const READ_SAMPLE_SECONDS: i64 = 60;

/// A row to record.
#[derive(Debug, Clone)]
pub struct NewActivity {
    pub request_id: String,
    pub command: String,
    pub method: String,
    pub path: String,
    pub status: &'static str,
    pub http_status: Option<u16>,
    pub error_code: Option<String>,
    pub message: Option<String>,
    /// The node the caller's WireGuard address belongs to, if any.
    pub caller_node: Option<String>,
    pub caller_ip: Option<String>,
    pub target_node: Option<String>,
    pub target_type: Option<String>,
    pub target_id: Option<String>,
    pub operation_id: Option<String>,
    pub duration_ms: i64,
    pub properties: Value,
    pub created_at: DateTime<Utc>,
}

/// A stored row, as `activity:show` answers it. `activity:list` shows [`Activity::row`].
#[derive(Debug, Clone, Serialize)]
pub struct Activity {
    pub id: i64,
    pub request_id: String,
    pub command: String,
    pub status: String,
    pub error_code: Option<String>,
    pub message: Option<String>,
    pub caller_node: Option<String>,
    pub caller_ip: Option<String>,
    pub target_node: Option<String>,
    pub target_type: Option<String>,
    pub target_id: Option<String>,
    /// The task that [`Self::task`] names, as the reader may see it ([`crate::extensions::task_targets`]).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub target: Option<TaskTarget>,
    pub operation_id: Option<String>,
    pub duration_ms: Option<i64>,
    pub exit_code: Option<i64>,
    pub properties: Value,
    pub created_at: DateTime<Utc>,
}

impl Activity {
    /// The ID of the task that the call named, if it named one.
    pub fn task(&self) -> Option<i64> {
        let id = self.target_id.as_deref()?;
        (self.target_type.as_deref() == Some("task"))
            .then(|| id.parse().ok())
            .flatten()
    }

    /// The lean list row: no request id, caller address, exit code or properties.
    pub fn row(&self) -> Value {
        let mut v = serde_json::json!(self);
        if let Value::Object(map) = &mut v {
            for key in ["request_id", "caller_ip", "exit_code", "properties"] {
                map.remove(key);
            }
        }
        v
    }
}

fn activity_row(r: &Row) -> Result<Activity> {
    let properties: String = r.try_get(14)?;
    Ok(Activity {
        id: r.try_get(0)?,
        request_id: r.try_get(1)?,
        command: r.try_get(2)?,
        status: r.try_get(3)?,
        error_code: r.try_get(4)?,
        message: r.try_get(5)?,
        caller_node: r.try_get(6)?,
        caller_ip: r.try_get(7)?,
        target_node: r.try_get(8)?,
        target_type: r.try_get(9)?,
        target_id: r.try_get(10)?,
        target: None,
        operation_id: r.try_get(11)?,
        duration_ms: r.try_get(12)?,
        exit_code: r.try_get(13)?,
        properties: serde_json::from_str(&properties)
            .ok()
            .filter(Value::is_object)
            .unwrap_or_else(|| serde_json::json!({})),
        created_at: time(r, 15)?,
    })
}

/// Whether a successful read of `command` from `caller_ip` on `path` was recorded within the sample window.
pub async fn read_sampled(
    command: &str,
    caller_ip: Option<&str>,
    path: &str,
    now: DateTime<Utc>,
) -> Result<bool> {
    let since = now - chrono::TimeDelta::seconds(READ_SAMPLE_SECONDS);
    Ok(sql(
        "SELECT 1 FROM activities WHERE command = ?1 AND caller_ip IS ?2 AND path = ?3 AND created_at >= ?4
           AND status = 'succeeded' AND method IN ('GET', 'HEAD') LIMIT 1",
    )?
    .bind(command)
    .bind(caller_ip)
    .bind(path)
    .bind(ts(since))
    .scalar::<i64>()
    .await?
    .is_some())
}

/// Records `a`, work of the Hub itself unless it names a node, and counts its command ([`super::counters`]) in one
/// transaction. Successful reads are sampled, so they do not count.
pub async fn insert(a: &NewActivity) -> Result<i64> {
    insert_from(a, super::counters::HUB).await
}

/// Records `a`, a request from outside, as [`insert`] does. One without a node was refused before its caller was known, so it
/// never counts as the Hub's own work.
pub async fn insert_request(a: &NewActivity) -> Result<i64> {
    insert_from(a, super::counters::UNKNOWN).await
}

/// `nobody` is the caller that `a` counts for when it names no node.
async fn insert_from(a: &NewActivity, nobody: &'static str) -> Result<i64> {
    // On the heap: deep jobs record an activity too, and their stack has no room for a transaction more.
    Box::pin(super::transaction(async |_| insert_in_tx(a, nobody).await)).await
}

async fn insert_in_tx(a: &NewActivity, nobody: &'static str) -> Result<i64> {
    let id = sql(
        "INSERT INTO activities (request_id, command, method, path, status, http_status, error_code, message,
             caller_ip, target_node, target_type, target_id, operation_id, duration_ms, properties, created_at, caller_node)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17) RETURNING id",
    )?
    .bind(&a.request_id)
    .bind(&a.command)
    .bind(&a.method)
    .bind(&a.path)
    .bind(a.status)
    .bind(a.http_status.map(i64::from))
    .bind(&a.error_code)
    .bind(&a.message)
    .bind(&a.caller_ip)
    .bind(&a.target_node)
    .bind(&a.target_type)
    .bind(&a.target_id)
    .bind(&a.operation_id)
    .bind(a.duration_ms)
    .bind(a.properties.to_string())
    .bind(ts(a.created_at))
    .bind(&a.caller_node)
    .scalar::<i64>()
    .await?
    .ok_or_else(|| laravel::Error::msg("INSERT RETURNING gave no id"))?;
    // Clients hear of changes and failures, not of successful reads or of reading the activity log itself.
    let read = a.status == "succeeded" && matches!(a.method.as_str(), "GET" | "HEAD");
    if !read && !a.command.starts_with("activity:") {
        crate::realtime::created(crate::realtime::Record::Activity(id)).await?;
    }
    if !read {
        super::counters::count_command(a, nobody).await?;
    }
    Ok(id)
}

pub async fn get(id: i64) -> Result<Option<Activity>> {
    const Q: &str = const_format_select!("WHERE id = ?1");
    sql(Q)?
        .bind(id)
        .select_one()
        .await?
        .as_ref()
        .map(activity_row)
        .transpose()
}

/// activity:list's filters. Every given filter must hold.
#[derive(Debug, Default)]
pub struct Filter<'a> {
    pub since: Option<DateTime<Utc>>,
    pub target_type: Option<&'a str>,
    pub target_id: Option<&'a str>,
    pub caller_node: Option<&'a str>,
    pub command: Option<&'a str>,
    pub status: Option<&'a str>,
    pub request_id: Option<&'a str>,
    pub include_reads: bool,
    /// Only rows older than this id (the cursor).
    pub before: Option<i64>,
}

/// Newest first. `target_type=node` with a `target_id` also matches rows whose target node is that node.
pub async fn list(f: &Filter<'_>, limit: usize) -> Result<Vec<Activity>> {
    const Q: &str = const_format_select!(
        "WHERE (?1 IS NULL OR created_at >= ?1)
           AND (?2 IS NULL OR (?3 IS NULL AND target_type = ?2)
                OR (target_type = ?2 AND target_id = ?3) OR (?2 = 'node' AND target_node = ?3))
           AND (?4 IS NULL OR caller_node = ?4)
           AND (?5 IS NULL OR command = ?5)
           AND (?6 IS NULL OR status = ?6)
           AND (?7 IS NULL OR request_id = ?7)
           AND (?8 OR status <> 'succeeded' OR method NOT IN ('GET', 'HEAD'))
           AND (?9 IS NULL OR id < ?9)
         ORDER BY id DESC LIMIT ?10"
    );
    sql(Q)?
        .bind(f.since.map(ts))
        .bind(f.target_type)
        .bind(f.target_id)
        .bind(f.caller_node)
        .bind(f.command)
        .bind(f.status)
        .bind(f.request_id)
        .bind(f.include_reads)
        .bind(f.before)
        .bind(limit as i64)
        .select()
        .await?
        .iter()
        .map(activity_row)
        .collect()
}
