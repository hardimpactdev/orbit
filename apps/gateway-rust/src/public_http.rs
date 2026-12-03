//! Public request input and command audit shared by HTTP operation handlers.
use std::error::Error as StdError;
use std::io::Write as _;
use std::net::SocketAddr;
use std::time::Instant;

use laravel::axum::body::Bytes;
use laravel::axum::http::{HeaderMap, Method, StatusCode, Uri};
use laravel::db::sqlx;
use serde_json::{Map, Value, json};

use crate::activity_http::{Answer, error, gateway_db};

/// The managed Unix listener uses stderr for its journal. The syslog priority prefix makes this an
/// error in systemd. The chain uses typed diagnostics because free-form error messages can include
/// SQL, bound values, or upstream response bodies.
pub(crate) fn report_failure(
    request_id: &str,
    route: &str,
    status: StatusCode,
    code: Option<&str>,
    error: Option<&laravel::Error>,
) {
    let record = json!({
        "message": "Gateway front door request failed",
        "level": "error",
        "runtime": "rust",
        "request_id": request_id,
        "route": route,
        "status": status.as_u16(),
        "code": code,
        "error_type": error.map(laravel::Error::type_name),
        "origin": error.and_then(laravel::Error::location).map(ToString::to_string),
        "error_chain": error.map(|error| error.chain().map(diagnostic_cause).collect::<Vec<_>>()),
    });
    let _ = writeln!(std::io::stderr().lock(), "<3>{record}");
}

fn diagnostic_cause(cause: &(dyn StdError + 'static)) -> Value {
    if let Some(error) = cause.downcast_ref::<sqlx::Error>() {
        if let Some(database) = error.as_database_error() {
            let reason = ["no such table", "no such column", "database is locked"]
                .into_iter()
                .find(|prefix| database.message().starts_with(prefix));
            return json!({
                "type": "database",
                "code": database.code().and_then(|code| code.parse::<u32>().ok()),
                "kind": format!("{:?}", database.kind()),
                "reason": reason,
            });
        }
        let reason = match error {
            sqlx::Error::PoolTimedOut => "connection pool timed out",
            sqlx::Error::PoolClosed => "connection pool closed",
            sqlx::Error::ColumnDecode { .. } => "column decode failed",
            sqlx::Error::ColumnNotFound(_) => "column not found",
            sqlx::Error::RowNotFound => "row not found",
            _ => "SQLx error",
        };
        return json!({"type": "database", "reason": reason});
    }
    if let Some(error) = cause.downcast_ref::<std::io::Error>() {
        return json!({"type": "io", "kind": format!("{:?}", error.kind()), "os_code": error.raw_os_error()});
    }
    if let Some(error) = cause.downcast_ref::<tokio::task::JoinError>() {
        return json!({"type": "task", "panicked": error.is_panic(), "cancelled": error.is_cancelled()});
    }
    json!({"type": "redacted"})
}

/// The PHP SAPI can consume multipart bytes before Laravel forwards the request.
#[derive(Clone, Copy)]
pub struct OriginalMultipartLength(pub u64);

pub fn is_multipart(headers: &HeaderMap) -> bool {
    headers
        .get("content-type")
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.split(';').next())
        .is_some_and(|media| media.trim().eq_ignore_ascii_case("multipart/form-data"))
}

pub fn has_request_body(
    headers: &HeaderMap,
    original: Option<OriginalMultipartLength>,
    bytes: &[u8],
) -> bool {
    !bytes.is_empty() || (is_multipart(headers) && original.is_some_and(|length| length.0 > 0))
}

pub struct PublicInput {
    pub bytes: Bytes,
    pub fields: Value,
    pub body_error: Option<String>,
}

impl PublicInput {
    pub fn from_http(headers: &HeaderMap, uri: &Uri, bytes: Bytes) -> Self {
        let is_trimmed = |b: &u8| matches!(b, b' ' | b'\t' | b'\n' | b'\r' | 0 | 0x0b);
        let media = headers
            .get("content-type")
            .and_then(|value| value.to_str().ok())
            .unwrap_or_default()
            .to_ascii_lowercase();
        let mut body_error = None;
        let body = if media.contains("/json") || media.contains("+json") {
            if bytes.iter().all(is_trimmed) {
                Value::Null
            } else {
                match serde_json::from_slice::<Value>(&bytes) {
                    Ok(Value::Object(map)) => Value::Object(map),
                    Ok(Value::Array(items)) if items.is_empty() => Value::Null,
                    Ok(_) | Err(_) => {
                        body_error =
                            Some("The request body must be a valid JSON object.".to_owned());
                        Value::Null
                    }
                }
            }
        } else if media.split(';').next().map(str::trim)
            == Some("application/x-www-form-urlencoded")
        {
            match std::str::from_utf8(&bytes) {
                Ok(text) => match crate::read_audit::query_values(Some(text)) {
                    Ok(mut value) => {
                        collapse_php_lists_nested(&mut value);
                        value
                    }
                    Err(err) => {
                        body_error = Some(err);
                        Value::Null
                    }
                },
                Err(_) => {
                    body_error = Some("The form request body could not be parsed.".to_owned());
                    Value::Null
                }
            }
        } else if is_multipart(headers) {
            if bytes.is_empty() {
                body_error = Some("The multipart request body could not be parsed.".to_owned());
                Value::Null
            } else {
                match multipart_fields(headers, &bytes) {
                    Ok(mut value) => {
                        collapse_php_lists_nested(&mut value);
                        value
                    }
                    Err(err) => {
                        body_error = Some(err);
                        Value::Null
                    }
                }
            }
        } else {
            if !bytes.iter().all(is_trimmed) {
                body_error = Some("The request body media type is unsupported.".to_owned());
            }
            Value::Null
        };
        let mut fields = body.as_object().cloned().unwrap_or_default();
        match crate::read_audit::query_values(uri.query()) {
            Ok(mut query_value) => {
                collapse_php_lists_nested(&mut query_value);
                if let Value::Object(query) = query_value {
                    for (name, value) in query {
                        fields.entry(name).or_insert(value);
                    }
                }
            }
            Err(err) => {
                if body_error.is_none() {
                    body_error = Some(err);
                }
            }
        }
        let mut fields = Value::Object(fields);
        clean(&mut fields);
        Self {
            bytes,
            fields,
            body_error,
        }
    }
}

/// Converts nested PHP list-maps (`{"0": a, "1": b}`) built by `parse_str` / multipart decoding
/// into JSON arrays while leaving the top-level field object intact.
fn collapse_php_lists_nested(value: &mut Value) {
    if let Value::Object(root) = value {
        for child in root.values_mut() {
            collapse_php_lists(child);
        }
    }
}

fn collapse_php_lists(value: &mut Value) {
    let Value::Object(map) = value else {
        return;
    };
    for child in map.values_mut() {
        collapse_php_lists(child);
    }
    if !map.is_empty()
        && map
            .keys()
            .enumerate()
            .all(|(index, key)| key == &index.to_string())
    {
        let items: Vec<Value> = std::mem::take(map).into_values().collect();
        *value = Value::Array(items);
    }
}

fn multipart_boundary(content_type: &str) -> Option<String> {
    let (_, params) = content_type.split_once(';')?;
    for param in params.split(';') {
        let Some((name, raw)) = param.split_once('=') else {
            continue;
        };
        if !name.trim().eq_ignore_ascii_case("boundary") {
            continue;
        }
        let raw = raw.trim();
        let boundary = if let Some(inner) = raw.strip_prefix('"').and_then(|s| s.strip_suffix('"'))
        {
            unescape_quoted(inner)
        } else {
            raw.to_owned()
        };
        if !boundary.is_empty() && !boundary.bytes().any(|b| b == b'\r' || b == b'\n') {
            return Some(boundary);
        }
        return None;
    }
    None
}

fn unescape_quoted(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut chars = raw.chars();
    while let Some(ch) = chars.next() {
        if ch == '\\' {
            if let Some(escaped) = chars.next() {
                out.push(escaped);
            }
        } else {
            out.push(ch);
        }
    }
    out
}

fn find_bytes(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.is_empty() {
        return Some(0);
    }
    haystack
        .windows(needle.len())
        .position(|window| window == needle)
}

fn parse_disposition(header_value: &str) -> Option<(Option<String>, bool)> {
    let mut segments = header_value.split(';');
    let kind = segments.next()?.trim();
    if !kind.eq_ignore_ascii_case("form-data") {
        return None;
    }
    let mut name = None;
    let mut has_filename = false;
    let rest = header_value.split_once(';').map_or("", |(_, tail)| tail);
    let bytes = rest.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        while i < bytes.len() && matches!(bytes[i], b' ' | b'\t' | b';') {
            i += 1;
        }
        if i >= bytes.len() {
            break;
        }
        let key_start = i;
        while i < bytes.len() && !matches!(bytes[i], b'=' | b';') {
            i += 1;
        }
        let key = rest[key_start..i].trim();
        if i >= bytes.len() || bytes[i] == b';' {
            continue;
        }
        i += 1; // skip '='
        while i < bytes.len() && matches!(bytes[i], b' ' | b'\t') {
            i += 1;
        }
        let value = if i < bytes.len() && bytes[i] == b'"' {
            i += 1;
            let mut val = Vec::new();
            while i < bytes.len() {
                if bytes[i] == b'\\' && i + 1 < bytes.len() {
                    i += 1;
                    val.push(bytes[i]);
                    i += 1;
                } else if bytes[i] == b'"' {
                    i += 1;
                    break;
                } else {
                    val.push(bytes[i]);
                    i += 1;
                }
            }
            while i < bytes.len() && bytes[i] != b';' {
                i += 1;
            }
            String::from_utf8_lossy(&val).into_owned()
        } else {
            let val_start = i;
            while i < bytes.len() && bytes[i] != b';' {
                i += 1;
            }
            rest[val_start..i].trim().to_owned()
        };
        if key.eq_ignore_ascii_case("name") {
            name = Some(value);
        } else if key.eq_ignore_ascii_case("filename") || key.eq_ignore_ascii_case("filename*") {
            has_filename = true;
        }
    }
    Some((name, has_filename))
}

fn is_valid_delimiter_tail(tail: &[u8]) -> bool {
    if tail.starts_with(b"--") {
        return true;
    }
    let trimmed = tail
        .iter()
        .position(|b| !matches!(b, b' ' | b'\t'))
        .map_or(&tail[tail.len()..], |i| &tail[i..]);
    trimmed.starts_with(b"\r\n") || trimmed.starts_with(b"\n")
}

fn multipart_fields(headers: &HeaderMap, bytes: &[u8]) -> Result<Value, String> {
    let content_type = headers
        .get("content-type")
        .and_then(|value| value.to_str().ok())
        .ok_or_else(|| "Missing Content-Type header.".to_owned())?;
    let boundary =
        multipart_boundary(content_type).ok_or_else(|| "Missing multipart boundary.".to_owned())?;
    let delimiter = format!("--{boundary}");
    let delim = delimiter.as_bytes();

    // Locate the first delimiter at the start of the body or after a newline (preamble).
    let mut pos = {
        let mut cursor = 0;
        loop {
            let rel = find_bytes(&bytes[cursor..], delim)
                .ok_or_else(|| "Multipart opening boundary not found.".to_owned())?;
            let idx = cursor + rel;
            let end = idx + delim.len();
            if (idx == 0 || bytes[idx - 1] == b'\n') && is_valid_delimiter_tail(&bytes[end..]) {
                break end;
            }
            cursor = idx + 1;
        }
    };

    let mut fields = Map::new();
    let mut count = 0usize;
    loop {
        if bytes[pos..].starts_with(b"--") {
            return Ok(Value::Object(fields));
        }
        while pos < bytes.len() && matches!(bytes[pos], b' ' | b'\t') {
            pos += 1;
        }
        if bytes[pos..].starts_with(b"\r\n") {
            pos += 2;
        } else if bytes[pos..].starts_with(b"\n") {
            pos += 1;
        } else {
            return Err("Malformed multipart delimiter line ending.".to_owned());
        }

        // Find the next `\r\n--boundary` or `\n--boundary`.
        let (part_end, next_pos) = {
            let mut search = pos;
            loop {
                let rel = find_bytes(&bytes[search..], delim)
                    .ok_or_else(|| "Multipart closing boundary not found.".to_owned())?;
                let idx = search + rel;
                let end = idx + delim.len();
                if is_valid_delimiter_tail(&bytes[end..]) {
                    if idx >= pos + 2 && &bytes[idx - 2..idx] == b"\r\n" {
                        break (idx - 2, end);
                    }
                    if idx > pos && bytes[idx - 1] == b'\n' {
                        break (idx - 1, end);
                    }
                }
                search = idx + 1;
            }
        };

        let part = &bytes[pos..part_end];
        let (header_bytes, body_bytes) = if let Some(sep) = find_bytes(part, b"\r\n\r\n") {
            (&part[..sep], &part[sep + 4..])
        } else if let Some(sep) = find_bytes(part, b"\n\n") {
            (&part[..sep], &part[sep + 2..])
        } else {
            return Err("Malformed multipart part headers.".to_owned());
        };

        let header_text = String::from_utf8_lossy(header_bytes);
        let mut disposition = None;
        for line in header_text.lines() {
            if let Some((header_name, header_val)) = line.split_once(':')
                && header_name
                    .trim()
                    .eq_ignore_ascii_case("content-disposition")
            {
                disposition = parse_disposition(header_val.trim());
                break;
            }
        }
        if let Some((Some(field_name), has_filename)) = disposition {
            if count == crate::read_audit::MAX_INPUT_VARS {
                return Err(format!(
                    "The multipart body has more than {} parameters (max_input_vars).",
                    crate::read_audit::MAX_INPUT_VARS
                ));
            }
            count += 1;
            let value = if has_filename {
                Value::Null
            } else {
                let text = String::from_utf8_lossy(body_bytes);
                let trimmed = text.trim_matches(|c: char| c.is_whitespace() || c == '\0');
                if trimmed.is_empty() {
                    Value::Null
                } else {
                    Value::String(trimmed.to_owned())
                }
            };
            crate::read_audit::insert_php_field(&mut fields, &field_name, value)?;
        }
        pos = next_pos;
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

/// Laravel TopLevelJsonObjectInspector, with the empty-list exception used by
/// the empty Schedule and Route request classes.
pub fn strict_body(
    bytes: &[u8],
    allowed: &[&str],
    accepts_empty_list: bool,
) -> Result<Map<String, Value>, Answer> {
    let is_trimmed = |b: &u8| matches!(b, b' ' | b'\t' | b'\n' | b'\r' | 0 | 0x0b);
    let Some(start) = bytes.iter().position(|byte| !is_trimmed(byte)) else {
        return Ok(Map::new());
    };
    if accepts_empty_list
        && bytes[start..]
            .strip_prefix(b"[]")
            .is_some_and(|tail| tail.iter().all(is_trimmed))
    {
        return Ok(Map::new());
    }
    let invalid = |message| {
        error(
            StatusCode::UNPROCESSABLE_ENTITY,
            "validation.failed",
            "The request data is invalid.",
            json!({"body": [message]}),
        )
    };
    if !matches!(serde_json::from_slice::<Value>(bytes), Ok(Value::Object(_))) {
        return Err(invalid("The request body must be a valid JSON object."));
    }
    let Some(Value::Object(fields)) = unique_json(bytes) else {
        return Err(invalid(
            "The request body contains duplicate top-level keys.",
        ));
    };
    if fields.keys().any(|key| !allowed.contains(&key.as_str())) {
        return Err(invalid(
            "The request body contains unsupported top-level keys.",
        ));
    }
    Ok(fields)
}

pub fn select_idempotency_key<'a>(
    mut values: impl Iterator<Item = &'a str>,
) -> Result<Option<&'a str>, Answer> {
    let Some(key) = values.next() else {
        return Ok(None);
    };
    if values.next().is_none()
        && (1..=128).contains(&key.len())
        && key
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"._:-".contains(&byte))
    {
        return Ok(Some(key));
    }
    Err(error(
        StatusCode::UNPROCESSABLE_ENTITY,
        "validation.failed",
        "The request data is invalid.",
        json!({"Idempotency-Key": ["The Idempotency-Key header must have 1 to 128 characters from A-Z a-z 0-9 . _ : -."]}),
    ))
}

pub fn idempotency_key(headers: &HeaderMap) -> Result<Option<&str>, Answer> {
    select_idempotency_key(
        headers
            .get_all("idempotency-key")
            .iter()
            .map(|value| value.to_str().unwrap_or_default()),
    )
}

pub fn operation_fingerprint(caller: Option<(i64, &str)>, target: &str, bytes: &[u8]) -> String {
    fingerprint(caller, target, bytes, false)
}

pub fn operation_fingerprint_preserving_fractions(
    caller: Option<(i64, &str)>,
    target: &str,
    bytes: &[u8],
) -> String {
    fingerprint(caller, target, bytes, true)
}

fn fingerprint(
    caller: Option<(i64, &str)>,
    target: &str,
    bytes: &[u8],
    preserve_fractions: bool,
) -> String {
    use sha2::Digest as _;
    let caller = caller.map_or_else(String::new, |(id, command)| {
        format!(
            r#""caller_node_id":{id},"command":{},"#,
            crate::php_json::encode(&json!(command))
        )
    });
    let identity = format!(
        r#"{{{caller}"target":{},"input":{}}}"#,
        target,
        crate::php_json::encode(&json!(fingerprint_input(bytes, preserve_fractions))),
    );
    hex::encode(sha2::Sha256::digest(identity))
}

pub async fn operation_replay(
    tx: &mut laravel::db::AnyTransaction<'_>,
    kind: &str,
    key: &str,
    fingerprint: &str,
) -> laravel::Result<Result<Option<i64>, Answer>> {
    #[derive(laravel::db::FromRow)]
    struct Keyed {
        id: i64,
        fingerprint: Option<String>,
    }
    let row = tx.query(
        "select id, idempotency_fingerprint as fingerprint from operations where kind=? and idempotency_key=?
         union all select operation_id as id, fingerprint from operation_idempotency_aliases where kind=? and key=? limit 1",
    ).bind(kind).bind(key).bind(kind).bind(key).select_one_as::<Keyed>().await?;
    Ok(match row {
        None => Ok(None),
        Some(row) if row.fingerprint.as_deref() == Some(fingerprint) => Ok(Some(row.id)),
        Some(_) => Err(error(
            StatusCode::CONFLICT,
            "operation.idempotency_conflict",
            "This operation kind already has the Idempotency-Key with another target or input.",
            json!({}),
        )),
    })
}

fn fingerprint_input(content: &[u8], preserve_fractions: bool) -> String {
    use sha2::Digest as _;
    fn canonical(value: &Value) -> Value {
        match value {
            Value::Object(map) => {
                let mut keys: Vec<&String> = map.keys().collect();
                keys.sort();
                Value::Object(
                    keys.into_iter()
                        .map(|k| (k.clone(), canonical(&map[k])))
                        .collect(),
                )
            }
            Value::Array(items) => Value::Array(items.iter().map(canonical).collect()),
            other => other.clone(),
        }
    }
    match crate::public_http::unique_json(content) {
        Some(value) if preserve_fractions => {
            crate::php_json::encode_preserving_fractions(&canonical(&value))
        }
        Some(value) => crate::php_json::encode(&canonical(&value)),
        None => format!(
            "invalid-json:{}",
            hex::encode(sha2::Sha256::digest(content))
        ),
    }
}

pub async fn replay_operation_answer(
    tx: &mut laravel::db::AnyTransaction<'_>,
    kind: &str,
    key: &str,
    fingerprint: &str,
    request_id: &str,
) -> laravel::Result<Option<Answer>> {
    match operation_replay(tx, kind, key, fingerprint).await? {
        Ok(Some(id)) => accepted_operation(tx, id, true, request_id).await.map(Some),
        Ok(None) => Ok(None),
        Err(answer) => Ok(Some(answer)),
    }
}

pub fn required_idempotency_key(headers: &HeaderMap) -> Result<&str, Answer> {
    idempotency_key(headers)?.ok_or_else(|| {
        error(
            StatusCode::UNPROCESSABLE_ENTITY,
            "validation.failed",
            "The request data is invalid.",
            json!({"Idempotency-Key": ["Idempotency-Key is required."]}),
        )
    })
}

pub async fn accepted_operation(
    tx: &mut laravel::db::AnyTransaction<'_>,
    id: i64,
    replayed: bool,
    request_id: &str,
) -> laravel::Result<Answer> {
    let data = crate::firewall::operation_data(tx, id, replayed).await?;
    Ok((
        StatusCode::ACCEPTED,
        json!({"data": data, "meta": {"request_id": request_id}}),
        None,
    ))
}

/// Stage a committed native start for the Gateway worker. The existing outbox
/// dispatches Operation IDs, and the worker resolves the pinned workflow.
pub async fn stage_native_start(
    tx: &mut laravel::db::AnyTransaction<'_>,
    id: i64,
    state: &Value,
) -> laravel::Result<()> {
    tx.query("update operations set state = ? where id = ?")
        .bind(state.to_string())
        .bind(id)
        .statement()
        .await?;
    tx.query("insert into rust_firewall_starts (operation_id) values (?)")
        .bind(id)
        .statement()
        .await?;
    Ok(())
}

pub fn validation_error(field: &str, message: &str) -> Answer {
    error(
        StatusCode::UNPROCESSABLE_ENTITY,
        "validation.failed",
        "The request data is invalid.",
        json!({field: [message]}),
    )
}

pub fn operation_identity(
    headers: &HeaderMap,
    bytes: &[u8],
    target: &Value,
) -> Result<Option<crate::credential_admission::Replay>, Answer> {
    Ok(
        idempotency_key(headers)?.map(|key| crate::credential_admission::Replay {
            key: key.to_owned(),
            fingerprint: operation_fingerprint(None, &crate::php_json::encode(target), bytes),
        }),
    )
}

pub async fn operation_receipt(
    tx: &mut laravel::db::AnyTransaction<'_>,
    id: i64,
    request_id: &str,
) -> laravel::Result<Answer> {
    let data = crate::firewall::operation_data(tx, id, true).await?;
    Ok((
        StatusCode::ACCEPTED,
        json!({"data":data,"meta":{"request_id":request_id}}),
        None,
    ))
}

pub async fn operation_replay_receipt(
    tx: &mut laravel::db::AnyTransaction<'_>,
    kind: &str,
    identity: &crate::credential_admission::Replay,
    request_id: &str,
) -> laravel::Result<Option<Answer>> {
    match operation_replay(tx, kind, &identity.key, &identity.fingerprint).await? {
        Ok(Some(id)) => operation_receipt(tx, id, request_id).await.map(Some),
        Ok(None) => Ok(None),
        Err(answer) => Ok(Some(answer)),
    }
}

pub struct CommandAudit {
    id: i64,
    started: Instant,
    properties: Value,
    tool_command: bool,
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
        Self::start_for(command, request_id, peer, &Method::POST, uri, fields).await
    }

    pub async fn start_for(
        command: &str,
        request_id: &str,
        peer: SocketAddr,
        method: &Method,
        uri: &Uri,
        fields: &Value,
    ) -> laravel::Result<Self> {
        let started = Instant::now();
        let caller = crate::activity_http::active_peer(peer).await?.ok();
        let tool_command = command.starts_with("tool:");
        let properties = if tool_command {
            json!({"input": []})
        } else {
            json!({
                "method": method.as_str(),
                "path": uri.path().trim_matches('/'),
                "input": audit_input(fields)
            })
        };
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
            tool_command,
        })
    }

    pub fn record_input(&mut self, fields: &Value) {
        if !self.tool_command {
            self.properties["input"] = audit_input(fields);
        }
    }

    pub async fn finish(self, node: Option<i64>, status: u16, body: &Value) -> laravel::Result<()> {
        self.finish_subject(node.map(|id| ("App\\Models\\Node", id, node)), status, body)
            .await
    }

    pub async fn finish_tool(
        mut self,
        subject: Option<(&str, i64)>,
        target_node: Option<i64>,
        tool_projection: Option<Value>,
        status: u16,
        body: &Value,
    ) -> laravel::Result<()> {
        if let Some(projection) = tool_projection {
            self.properties["tool"] = projection;
        }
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
                subject_type = ?,
                subject_id = ?, target_node_id = ?, updated_at = datetime('now') where id = ? and status = 'running'",
            )
            .bind(if status >= 400 { "failed" } else { "succeeded" })
            .bind(i64::try_from(self.started.elapsed().as_millis()).unwrap_or(i64::MAX))
            .bind(code)
            .bind(crate::php_json::encode(&self.properties))
            .bind(subject.map(|(model, _)| model))
            .bind(subject.map(|(_, id)| id))
            .bind(target_node)
            .bind(self.id)
            .statement()
            .await?;
        Ok(())
    }

    pub async fn finish_subject(
        self,
        subject: Option<(&str, i64, Option<i64>)>,
        status: u16,
        body: &Value,
    ) -> laravel::Result<()> {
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
                subject_type = ?,
                subject_id = ?, target_node_id = ?, updated_at = datetime('now') where id = ? and status = 'running'",
            )
            .bind(if status >= 400 { "failed" } else { "succeeded" })
            .bind(i64::try_from(self.started.elapsed().as_millis()).unwrap_or(i64::MAX))
            .bind(code)
            .bind(crate::php_json::encode(&self.properties))
            .bind(subject.filter(|_| !self.tool_command).map(|(model, _, _)| model))
            .bind(subject.filter(|_| !self.tool_command).map(|(_, id, _)| id))
            .bind(subject.and_then(|(_, _, node)| node))
            .bind(self.id)
            .statement()
            .await?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn multipart_uses_original_length_only_from_trusted_ingress() {
        let mut headers = super::HeaderMap::new();
        headers.insert(
            "content-type",
            "Multipart/Form-Data; boundary=orbit".parse().unwrap(),
        );
        headers.insert("x-orbit-ingress-multipart-length", "99".parse().unwrap());

        assert!(!super::has_request_body(&headers, None, b""));
        assert!(!super::has_request_body(
            &headers,
            Some(super::OriginalMultipartLength(0)),
            b""
        ));
        assert!(super::has_request_body(
            &headers,
            Some(super::OriginalMultipartLength(99)),
            b""
        ));
        assert!(super::has_request_body(&headers, None, b"bytes"));

        headers.insert("content-type", "application/json".parse().unwrap());
        assert!(!super::has_request_body(
            &headers,
            Some(super::OriginalMultipartLength(99)),
            b""
        ));
    }

    use super::*;

    #[test]
    fn caller_bound_fingerprint_matches_php_field_order() {
        use sha2::Digest as _;
        assert_eq!(
            super::operation_fingerprint(Some((7, "websocket:app:rotate")), r#"{"websocket_app":"demo"}"#, b"{}"),
            hex::encode(sha2::Sha256::digest(br#"{"caller_node_id":7,"command":"websocket:app:rotate","target":{"websocket_app":"demo"},"input":"{}"}"#)),
        );
    }

    #[test]
    fn strict_body_distinguishes_invalid_shape_duplicate_and_unknown_keys() {
        for (input, message) in [
            (
                r#"{"unknown":"#,
                "The request body must be a valid JSON object.",
            ),
            (
                r#"{"unknown":1,"\u0075nknown":2}"#,
                "The request body contains duplicate top-level keys.",
            ),
            (
                r#"{"unknown":1}"#,
                "The request body contains unsupported top-level keys.",
            ),
        ] {
            let (status, body, _) = strict_body(input.as_bytes(), &["name"], false).unwrap_err();
            assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
            assert_eq!(body["error"]["details"]["body"][0], message);
        }
        assert!(strict_body(b"\t[]\r\n", &[], true).unwrap().is_empty());
        assert!(strict_body(b"[]", &[], false).is_err());
        assert_eq!(
            strict_body(br#"{"name":"web"}"#, &["name"], false).unwrap()["name"],
            "web"
        );
    }

    #[test]
    fn multipart_form_decodes_bracketed_node_ids_and_detects_malformed_bodies() {
        let mut headers = HeaderMap::new();
        headers.insert(
            "content-type",
            r#"multipart/form-data; boundary="----OrbitBoundary42""#
                .parse()
                .unwrap(),
        );
        let body = concat!(
            "------OrbitBoundary42\r\n",
            "Content-Disposition: form-data; name=\"node_ids[]\"\r\n",
            "\r\n",
            "7\r\n",
            "------OrbitBoundary42\r\n",
            "Content-Disposition: form-data; name=\"node_ids[]\"\r\n",
            "\r\n",
            "11\r\n",
            "------OrbitBoundary42--\r\n",
        );
        let uri: Uri = "/api/v1/fleet/reboot".parse().unwrap();
        let input = PublicInput::from_http(&headers, &uri, Bytes::from_static(body.as_bytes()));
        assert!(input.body_error.is_none());
        assert_eq!(input.fields["node_ids"], json!(["7", "11"]));

        // Truncated multipart body (missing closing boundary) must record a body error.
        let truncated = "------OrbitBoundary42\r\nContent-Disposition: form-data; name=\"node_ids[]\"\r\n\r\n7\r\n";
        let bad = PublicInput::from_http(&headers, &uri, Bytes::from_static(truncated.as_bytes()));
        assert!(bad.body_error.is_some());

        // Consumed multipart body (empty bytes from PHP ingress, with or without Content-Length)
        // must also record a body error so optional target lists never become None.
        let consumed = PublicInput::from_http(&headers, &uri, Bytes::new());
        assert!(consumed.body_error.is_some());

        // URL-encoded form arrays also collapse to JSON arrays for validation.
        let mut form_headers = HeaderMap::new();
        form_headers.insert(
            "content-type",
            "application/x-www-form-urlencoded".parse().unwrap(),
        );
        let form = PublicInput::from_http(&form_headers, &uri, Bytes::from_static(b"node_ids[]=7"));
        assert!(form.body_error.is_none());
        assert_eq!(form.fields["node_ids"], json!(["7"]));
    }

    #[test]
    fn public_input_records_malformed_json_and_over_limit_form_errors() {
        let uri: Uri = "/api/v1/fleet/reboot".parse().unwrap();

        let mut json_headers = HeaderMap::new();
        json_headers.insert("content-type", "application/json".parse().unwrap());
        for valid in [b"".as_slice(), b"   ", b"{}", b"[]", br#"{"node_ids":[7]}"#] {
            let input = PublicInput::from_http(&json_headers, &uri, Bytes::copy_from_slice(valid));
            assert!(
                input.body_error.is_none(),
                "expected valid JSON body {:?} to have no body_error",
                String::from_utf8_lossy(valid),
            );
        }
        for invalid in [br#"{"node_ids":[7"#.as_slice(), b"[7]", b"123", b"not-json"] {
            let input =
                PublicInput::from_http(&json_headers, &uri, Bytes::copy_from_slice(invalid));
            assert!(
                input.body_error.is_some(),
                "expected invalid JSON body {:?} to record body_error",
                String::from_utf8_lossy(invalid),
            );
        }

        let mut form_headers = HeaderMap::new();
        form_headers.insert(
            "content-type",
            "application/x-www-form-urlencoded".parse().unwrap(),
        );
        let over_limit = (1..=1001)
            .map(|id| format!("node_ids[]={id}"))
            .collect::<Vec<_>>()
            .join("&");
        let over_limit_input = PublicInput::from_http(&form_headers, &uri, Bytes::from(over_limit));
        assert!(over_limit_input.body_error.is_some());

        let invalid_utf8_input =
            PublicInput::from_http(&form_headers, &uri, Bytes::from_static(b"node_ids[]=\xff"));
        assert!(invalid_utf8_input.body_error.is_some());
    }
}
