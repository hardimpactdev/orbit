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
//! here cannot leave a `running` row, since reads write only at the end), nested (`a[b]=`) query input, which is left
//! out of `input`, and the route-specific input and target rules of other commands.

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
    laravel::time::Timestamp::now().strftime("%Y-%m-%d %H:%M:%S").to_string()
}

fn percent_decode(raw: &str) -> String {
    let bytes = raw.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'+' => out.push(b' '),
            b'%' if i + 2 < bytes.len() => {
                match raw.get(i + 1..i + 3).map(|hex| u8::from_str_radix(hex, 16)).unwrap_or(Ok(b'%')) {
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

/// `$request->collect()->all()` for a GET with a flat query string, after TrimStrings and ConvertEmptyStringsToNull,
/// with PHP's `parse_str` name mangling (`.` and space become `_`; the last value wins). Bracketed names are left out.
fn query_input(query: Option<&str>) -> Value {
    let mut input = Map::new();
    for pair in query.unwrap_or_default().split('&').filter(|p| !p.is_empty()) {
        let (name, value) = pair.split_once('=').unwrap_or((pair, ""));
        let name = percent_decode(name);
        if name.is_empty() || name.contains('[') {
            continue;
        }
        let name: String = name.chars().map(|c| if c == '.' || c == ' ' { '_' } else { c }).collect();
        let value = percent_decode(value);
        let trimmed = value.trim_matches(|c: char| c.is_whitespace() || c == '\0');
        input.insert(name, if trimmed.is_empty() { Value::Null } else { Value::String(trimmed.to_owned()) });
    }
    sanitizer::sanitize_properties(input)
}

impl Read {
    pub fn start(command: &'static str, request_id: &str, peer: SocketAddr, path: String, query: Option<&str>) -> Self {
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
        let failed = status >= 400;
        if !failed && !self.sampled().await {
            return;
        }
        let error_code = failed.then(|| error_code.map_or_else(|| format!("http.{status}"), str::to_owned));
        if let Err(error) = self.write(failed, error_code).await {
            tracing::error!(%error, command = self.command, "read audit write failed");
        }
    }

    async fn sampled(&self) -> bool {
        if self.command.starts_with("schedule:") || self.command.ends_with(":credentials") {
            return true;
        }
        let key = format!("orbit:activity:read:{}|{}|{}", self.command, self.caller_ip, self.path);
        let ttl = laravel::time::ToSpan::seconds(READ_SAMPLE_SECONDS);
        match laravel::cache::add(&key, true, ttl).await {
            Ok(added) => added,
            Err(error) => {
                tracing::warn!(%error, command = self.command, "Read activity sampling failed; recording the read.");
                true
            }
        }
    }

    async fn write(&self, failed: bool, error_code: Option<String>) -> laravel::Result<()> {
        let caller_node_id: Option<i64> = laravel::db::connection("gateway")?
            .query("select id from nodes where wireguard_ip = ? and status = 'active' limit 1")
            .bind(self.caller_ip.clone())
            .scalar::<i64>()
            .await?;
        let properties = sanitizer::sanitize_properties(
            json!({"method": "GET", "path": self.path, "input": self.input}).as_object().cloned().unwrap_or_default(),
        );
        // (int) round(seconds * 1000), as PHP's duration().
        let duration_ms = i64::try_from((self.started.elapsed().as_micros() + 500) / 1000).unwrap_or(i64::MAX);
        laravel::db::connection("gateway")?
            .query(
                "insert into activity_log (log_name, description, event, properties, request_id, command, caller_node_id,
                   caller_ip, status, duration_ms, error_code, created_at, updated_at)
                 values ('commands', ?, 'command', ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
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
        let input = query_input(Some("note=Bearer+abcdefgh12345&x.y=%201%20&blank=&a[b]=c&api_token=t"));
        assert_eq!(input["note"], "Bearer [REDACTED]");
        assert_eq!(input["x_y"], "1");
        assert_eq!(input["blank"], serde_json::Value::Null);
        assert_eq!(input["api_token"], "[REDACTED]");
        assert!(input.get("a").is_none());
        assert_eq!(query_input(None), serde_json::json!([]));
    }
}
