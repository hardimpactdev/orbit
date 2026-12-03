//! Public request input and command audit shared by HTTP operation handlers.
use std::net::SocketAddr;
use std::time::Instant;

use laravel::axum::body::Bytes;
use laravel::axum::http::{HeaderMap, Uri};
use serde_json::{Value, json};

use crate::activity_http::gateway_db;

pub struct PublicInput {
    pub bytes: Bytes,
    pub fields: Value,
}

impl PublicInput {
    pub fn from_http(headers: &HeaderMap, uri: &Uri, bytes: Bytes) -> Self {
        let media = headers
            .get("content-type")
            .and_then(|value| value.to_str().ok())
            .unwrap_or_default()
            .to_ascii_lowercase();
        let body = if media.contains("/json") || media.contains("+json") {
            serde_json::from_slice(&bytes).unwrap_or_default()
        } else if media.split(';').next() == Some("application/x-www-form-urlencoded") {
            crate::read_audit::query_values(std::str::from_utf8(&bytes).ok()).unwrap_or_default()
        } else {
            Value::Null
        };
        let mut fields = body.as_object().cloned().unwrap_or_default();
        if let Ok(Value::Object(query)) = crate::read_audit::query_values(uri.query()) {
            for (name, value) in query {
                fields.entry(name).or_insert(value);
            }
        }
        let mut fields = Value::Object(fields);
        clean(&mut fields);
        Self { bytes, fields }
    }
}

fn clean(value: &mut Value) {
    match value {
        Value::Array(values) => values.iter_mut().for_each(clean),
        Value::Object(values) => {
            for (name, value) in values {
                if !matches!(
                    name.as_str(),
                    "current_password" | "password" | "password_confirmation"
                ) {
                    clean(value);
                }
            }
        }
        Value::String(text) => {
            *text = text.trim().to_owned();
            if text.is_empty() {
                *value = Value::Null;
            }
        }
        _ => {}
    }
}

/// PHP fingerprints duplicate top-level keys as invalid JSON, including escaped copies of a key.
pub fn unique_json(content: &[u8]) -> Option<Value> {
    use serde::de::{Deserializer, MapAccess, Visitor};
    use serde_json::Map;

    struct Fields;

    impl<'de> Visitor<'de> for Fields {
        type Value = Map<String, Value>;

        fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            formatter.write_str("a JSON object with unique fields")
        }

        fn visit_map<A: MapAccess<'de>>(self, mut source: A) -> Result<Self::Value, A::Error> {
            let mut fields = Map::new();
            while let Some((key, value)) = source.next_entry()? {
                if fields.insert(key, value).is_some() {
                    return Err(serde::de::Error::custom("duplicate top-level key"));
                }
            }
            Ok(fields)
        }
    }

    let value: Value = serde_json::from_slice(content).ok()?;
    if value.is_object() {
        let mut decoder = serde_json::Deserializer::from_slice(content);
        decoder.deserialize_map(Fields).ok().map(Value::Object)
    } else {
        Some(value)
    }
}

pub struct CommandAudit {
    id: i64,
    started: Instant,
    properties: Value,
}

fn audit_input(fields: &Value) -> Value {
    // Some PHP command policies redact the entire input to an empty list.
    match fields {
        Value::Array(values) if values.is_empty() => fields.clone(),
        _ => crate::sanitizer::sanitize_properties(fields.as_object().cloned().unwrap_or_default()),
    }
}

impl CommandAudit {
    pub async fn start(
        command: &str,
        request_id: &str,
        peer: SocketAddr,
        uri: &Uri,
        fields: &Value,
    ) -> laravel::Result<Self> {
        let started = Instant::now();
        let caller = crate::activity_http::active_peer(peer).await?.ok();
        let properties = json!({
            "method": "POST",
            "path": uri.path().trim_matches('/'),
            "input": audit_input(fields)
        });
        let id = gateway_db()?
            .query("insert into activity_log (log_name, description, event, properties, request_id, command,
                caller_node_id, caller_ip, status, created_at, updated_at)
                values ('commands', ?, 'command', ?, ?, ?, ?, ?, 'running', datetime('now'), datetime('now')) returning id")
            .bind(command)
            .bind(crate::php_json::encode(&properties))
            .bind(request_id)
            .bind(command)
            .bind(caller.map(|node| node.id))
            .bind(peer.ip().to_string())
            .insert_returning_id()
            .await?
            .ok_or_else(|| std::io::Error::other("Activity insert returned no ID"))?;
        Ok(Self {
            id,
            started,
            properties,
        })
    }

    pub fn record_input(&mut self, fields: &Value) {
        self.properties["input"] = audit_input(fields);
    }

    pub async fn finish(self, node: Option<i64>, status: u16, body: &Value) -> laravel::Result<()> {
        let code = if status >= 400 {
            Some(
                body["error"]["code"]
                    .as_str()
                    .map_or_else(|| format!("http.{status}"), str::to_owned),
            )
        } else {
            None
        };
        gateway_db()?
            .query(
                "update activity_log set status = ?, duration_ms = ?, error_code = ?, properties = ?,
                subject_type = case when ? is null then null else 'App\\Models\\Node' end,
                subject_id = ?, target_node_id = ?, updated_at = datetime('now') where id = ? and status = 'running'",
            )
            .bind(if status >= 400 { "failed" } else { "succeeded" })
            .bind(i64::try_from(self.started.elapsed().as_millis()).unwrap_or(i64::MAX))
            .bind(code)
            .bind(crate::php_json::encode(&self.properties))
            .bind(node)
            .bind(node)
            .bind(node)
            .bind(self.id)
            .statement()
            .await?;
        Ok(())
    }
}
