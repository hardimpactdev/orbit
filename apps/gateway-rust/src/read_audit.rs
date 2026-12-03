//! RecordCommandActivity for a read route (GET), as it behaves for `activity:show`:
//!
//! - The row is built when the request starts (`created_at`) and written only when it ends, before the response.
//! - A failed read (status >= 400) is always written, with the middleware's `orbit.error_code` or `http.<status>`.
//! - A successful read is written once per command, caller address and path in each 60 s window
//!   (`Cache::add`, READ_SAMPLE_SECONDS) in the framework's `database` cache store, which survives restarts and is
//!   shared like PHP's. A cache failure writes the row, as in PHP.
//! - `properties` are `{method, path, input}`, sanitized (ActivityPropertiesObserver) and encoded as PHP's
//!   `json_encode` does.
//!
//! Not reproduced (see README): ActivityBroadcastObserver's record notice, ActivityShutdownFinalizer (a fatal error
//! here cannot leave a `running` row, since reads write only at the end), and the route-specific input and target
//! rules of other commands. A query beyond PHP's input bounds is recorded with `input: []` (see query_values).

use std::net::SocketAddr;
use std::time::Instant;

use serde_json::{Map, Value, json};

use crate::{php_json, sanitizer};

pub const READ_SAMPLE_SECONDS: i64 = 60;

#[derive(Debug)]
pub struct Read {
    command: &'static str,
    request_id: String,
    caller_ip: String,
    path: String,
    input: Value,
    created_at: String,
    started: Instant,
}

fn now() -> String {
    laravel::time::Timestamp::now()
        .strftime("%Y-%m-%d %H:%M:%S")
        .to_string()
}

pub fn percent_decode(raw: &str) -> String {
    let bytes = raw.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'+' => out.push(b' '),
            b'%' if i + 2 < bytes.len() => {
                match raw
                    .get(i + 1..i + 3)
                    .map(|hex| u8::from_str_radix(hex, 16))
                    .unwrap_or(Ok(b'%'))
                {
                    Ok(b) => {
                        out.push(b);
                        i += 2;
                    }
                    Err(_) => out.push(b'%'),
                }
            }
            b => out.push(b),
        }
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// PHP's `max_input_vars` and `max_input_nesting_level` in the reference runtime (FrankenPHP and CLI: 1000 and 64).
pub const MAX_INPUT_VARS: usize = 1000;
pub const MAX_INPUT_NESTING: usize = 64;

/// Inserts one `parse_str` assignment. `segments` are the bracketed keys after the root; `[]` appends at one past the
/// largest canonical integer key (else 0), and an append past i64::MAX is dropped, as PHP drops it.
fn assign(map: &mut Map<String, Value>, key: String, segments: &[String], value: Value) {
    let Some((first, rest)) = segments.split_first() else {
        map.insert(key, value);
        return;
    };
    let slot = map.entry(key).or_insert_with(|| Value::Object(Map::new()));
    if !slot.is_object() {
        *slot = Value::Object(Map::new()); // the last assignment decides the type
    }
    let Value::Object(child) = slot else { return };
    let next = if first.is_empty() {
        match child
            .keys()
            .filter_map(|k| sanitizer::canonical_int(k))
            .max()
        {
            None => "0".to_owned(),
            Some(max) => match max.checked_add(1) {
                Some(n) => n.to_string(),
                None => return,
            },
        }
    } else {
        first.clone()
    };
    assign(child, next, rest, value);
}

/// Inserts one PHP bracketed field name (`foo`, `node_ids[]`, `a[k]`) into `input`, enforcing
/// `MAX_INPUT_NESTING`.
pub(crate) fn insert_php_field(
    input: &mut Map<String, Value>,
    raw_name: &str,
    value: Value,
) -> Result<(), String> {
    let name = raw_name.trim_start_matches(' ');
    let (root, mut rest) = match name.find('[') {
        Some(i) if name[i..].contains(']') => (&name[..i], &name[i..]),
        _ => (name, ""),
    };
    let root: String = root
        .chars()
        .map(|c| if matches!(c, '.' | ' ' | '[') { '_' } else { c })
        .collect();
    if root.is_empty() {
        return Ok(());
    }
    let mut segments = Vec::new();
    while let Some(inner) = rest.strip_prefix('[') {
        let Some(end) = inner.find(']') else { break };
        if segments.len() == MAX_INPUT_NESTING {
            return Err(format!(
                "A query parameter is nested deeper than {MAX_INPUT_NESTING} levels (max_input_nesting_level)."
            ));
        }
        segments.push(inner[..end].to_owned());
        rest = &inner[end + 1..];
    }
    assign(input, root, &segments, value);
    Ok(())
}

/// `$request->query()` for a GET, after TrimStrings and ConvertEmptyStringsToNull, with PHP's `parse_str` rules: in
/// the root name `.` and space become `_` (a `[` without a closing `]` becomes `_` too); `a[]=` appends and `a[k]=`
/// sets a key, at any depth; the last assignment wins, including over a value of another type.
///
/// Bounded before anything is built: more than MAX_INPUT_VARS parameters, or a name nested deeper than
/// MAX_INPUT_NESTING, is an error. PHP instead drops the excess with a warning; this port refuses explicitly.
pub fn query_values(query: Option<&str>) -> Result<Value, String> {
    let mut input = Map::new();
    for (count, pair) in query
        .unwrap_or_default()
        .split('&')
        .filter(|p| !p.is_empty())
        .enumerate()
    {
        if count == MAX_INPUT_VARS {
            return Err(format!(
                "The query has more than {MAX_INPUT_VARS} parameters (max_input_vars)."
            ));
        }
        let (name, value) = pair.split_once('=').unwrap_or((pair, ""));
        let name = percent_decode(name);
        let value = percent_decode(value);
        let trimmed = value.trim_matches(|c: char| c.is_whitespace() || c == '\0');
        let value = if trimmed.is_empty() {
            Value::Null
        } else {
            Value::String(trimmed.to_owned())
        };
        insert_php_field(&mut input, &name, value)?;
    }
    Ok(Value::Object(input))
}

/// `$request->collect()->all()` for a GET, sanitized as RecordCommandActivity's input; `[]` for a query beyond the
/// bounds (see query_values).
fn query_input(query: Option<&str>) -> Value {
    match query_values(query) {
        Ok(Value::Object(map)) => sanitizer::sanitize_properties(map),
        _ => Value::Array(vec![]),
    }
}

impl Read {
    pub fn start(
        command: &'static str,
        request_id: &str,
        peer: SocketAddr,
        path: String,
        query: Option<&str>,
    ) -> Self {
        Self {
            command,
            request_id: request_id.to_owned(),
            caller_ip: peer.ip().to_canonical().to_string(),
            path,
            input: query_input(query),
            created_at: now(),
            started: Instant::now(),
        }
    }

    /// Writes the row when PHP would. Audit errors are logged and never change the response.
    pub async fn finish(self, status: u16, error_code: Option<&'static str>) {
        self.finish_with_target(status, error_code, None).await;
    }

    /// As finish(), with CommandActivityTargetResolver's subject: (morph class, id, target node id), set when the route
    /// bound its model.
    pub async fn finish_with_target(
        self,
        status: u16,
        error_code: Option<&'static str>,
        target: Option<(&'static str, i64, Option<i64>)>,
    ) {
        let failed = status >= 400;
        if !failed && !self.sampled().await {
            return;
        }
        let error_code =
            failed.then(|| error_code.map_or_else(|| format!("http.{status}"), str::to_owned));
        if let Err(error) = self.write(failed, error_code, target).await {
            tracing::error!(%error, command = self.command, "read audit write failed");
        }
    }

    async fn sampled(&self) -> bool {
        if self.command.starts_with("schedule:") || self.command.ends_with(":credentials") {
            return true;
        }
        let key = format!(
            "orbit:activity:read:{}|{}|{}",
            self.command, self.caller_ip, self.path
        );
        let ttl = laravel::time::ToSpan::seconds(READ_SAMPLE_SECONDS);
        match laravel::cache::add(&key, true, ttl).await {
            Ok(added) => added,
            Err(error) => {
                tracing::warn!(%error, command = self.command, "Read activity sampling failed; recording the read.");
                true
            }
        }
    }

    async fn write(
        &self,
        failed: bool,
        error_code: Option<String>,
        target: Option<(&'static str, i64, Option<i64>)>,
    ) -> laravel::Result<()> {
        let caller_node_id: Option<i64> = laravel::db::connection("gateway")?
            .query("select id from nodes where wireguard_ip = ? and status = 'active' limit 1")
            .bind(self.caller_ip.clone())
            .scalar::<i64>()
            .await?;
        let properties = sanitizer::sanitize_properties(
            json!({"method": "GET", "path": self.path, "input": self.input})
                .as_object()
                .cloned()
                .unwrap_or_default(),
        );
        // (int) round(seconds * 1000), as PHP's duration().
        let duration_ms =
            i64::try_from((self.started.elapsed().as_micros() + 500) / 1000).unwrap_or(i64::MAX);
        laravel::db::connection("gateway")?
            .query(
                "insert into activity_log (log_name, description, event, properties, request_id, command, caller_node_id,
                   caller_ip, status, duration_ms, error_code, created_at, updated_at, subject_type, subject_id, target_node_id)
                 values ('commands', ?, 'command', ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
            )
            .bind(self.command)
            .bind(php_json::encode(&properties))
            .bind(self.request_id.clone())
            .bind(self.command)
            .bind(caller_node_id)
            .bind(self.caller_ip.clone())
            .bind(if failed { "failed" } else { "succeeded" })
            .bind(duration_ms)
            .bind(error_code)
            .bind(self.created_at.clone())
            .bind(now())
            .bind(target.map(|t| t.0))
            .bind(target.map(|t| t.1))
            .bind(target.and_then(|t| t.2))
            .insert()
            .await?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::query_input;

    #[test]
    fn mirrors_php_query_input() {
        let input = query_input(Some(
            "note=Bearer+abcdefgh12345&x.y=%201%20&blank=&a[b]=c&api_token=t",
        ));
        assert_eq!(input["note"], "Bearer [REDACTED]");
        assert_eq!(input["x_y"], "1");
        assert_eq!(input["blank"], serde_json::Value::Null);
        assert_eq!(input["api_token"], "[REDACTED]");
        assert_eq!(input["a"], serde_json::json!({"b": "c"}));
        assert_eq!(
            query_input(Some("limit[]=1&limit[]=2"))["limit"],
            serde_json::json!(["1", "2"])
        );
        assert_eq!(
            query_input(Some("deep[a][b]=1"))["deep"],
            serde_json::json!({"a": {"b": "1"}})
        );
        assert_eq!(
            query_input(Some("a[5]=x&a[]=y"))["a"],
            serde_json::json!({"5": "x", "6": "y"})
        );
        assert_eq!(
            query_input(Some("a[05]=x&a[]=y"))["a"],
            serde_json::json!({"05": "x", "0": "y"})
        );
        assert_eq!(
            query_input(Some("a[9223372036854775807]=x&a[]=y"))["a"],
            serde_json::json!({"9223372036854775807": "x"})
        );
        assert_eq!(
            query_input(Some("a=1&a[]=2"))["a"],
            serde_json::json!(["2"])
        );
        assert_eq!(query_input(Some("a[]=2&a=1"))["a"], "1");
        assert!(super::query_values(Some(&format!("x{}=1", "[a]".repeat(64)))).is_ok());
        assert!(super::query_values(Some(&format!("x{}=1", "[a]".repeat(65)))).is_err());
        assert!(super::query_values(Some(&vec!["a=1"; 1000].join("&"))).is_ok());
        assert!(super::query_values(Some(&vec!["a=1"; 1001].join("&"))).is_err());
        assert_eq!(query_input(None), serde_json::json!([]));
    }
}
