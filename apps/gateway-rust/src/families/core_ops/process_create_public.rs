//! Public Process creation across Rust receipt plans and Swamp workflows.

use std::fmt::Write as _;
use std::net::SocketAddr;

use laravel::axum::{
    body::Bytes,
    extract::{ConnectInfo, OriginalUri},
    http::{HeaderMap, HeaderValue, StatusCode, Uri, header::CONTENT_TYPE},
    response::Response,
};
use serde_json::{Value, json};

use crate::{
    activity_http::{Answer, active_peer, error, gateway_db, request_id, respond},
    firewall::operation_data,
    node_work_admission::{self, Work},
    process_admission::{
        create_target::{self, Target},
        owner,
        stage::{
            assert_fence_free, assert_not_upgrading, install_steps_for_create, render_unit_for_id,
            stage_receipt_plan, stage_swamp,
        },
    },
    public_http::{self, CommandAudit, PublicInput},
};

const KIND: &str = "process.create";

pub(super) async fn public_create(
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    OriginalUri(uri): OriginalUri,
    headers: HeaderMap,
    bytes: Bytes,
) -> Response {
    let request = request_id(&headers);
    let status = StatusCode::INTERNAL_SERVER_ERROR;
    let internal = || {
        error(
            status,
            "gateway.unhandled",
            "The gateway could not complete the request.",
            json!({}),
        )
    };
    let (normalized_multipart, multipart_error) = if is_multipart_form_data(&headers) {
        match decode_multipart_form(&headers, &bytes) {
            Ok(encoded) => (Some(encoded), None),
            Err(answer) => (None, Some(answer)),
        }
    } else {
        (None, None)
    };
    let input = if let Some(encoded) = &normalized_multipart {
        let mut synthetic = headers.clone();
        synthetic.insert(
            CONTENT_TYPE,
            HeaderValue::from_static("application/x-www-form-urlencoded"),
        );
        PublicInput::from_http(&synthetic, &uri, Bytes::from(encoded.clone()))
    } else {
        PublicInput::from_http(&headers, &uri, bytes)
    };
    let audit =
        match CommandAudit::start("process:create", &request, peer, &uri, &input.fields).await {
            Ok(audit) => audit,
            Err(failure) => {
                public_http::report_failure(
                    &request,
                    "process:create",
                    status,
                    Some("gateway.unhandled"),
                    Some(&failure),
                );
                return respond(status, &request, internal().1);
            }
        };
    let (status, body, _) = match public_admit(
        peer,
        &uri,
        &headers,
        &input,
        normalized_multipart.as_deref(),
        multipart_error,
        &request,
    )
    .await
    {
        Ok(answer) => answer,
        Err(failure) => {
            public_http::report_failure(
                &request,
                "process:create",
                status,
                Some("gateway.unhandled"),
                Some(&failure),
            );
            internal()
        }
    };
    if audit.finish(None, status.as_u16(), &body).await.is_err() {
        tracing::error!("Process create Activity completion failed");
    }
    respond(status, &request, body)
}

async fn public_admit(
    peer: SocketAddr,
    uri: &Uri,
    headers: &HeaderMap,
    input: &PublicInput,
    normalized_multipart: Option<&str>,
    multipart_error: Option<Answer>,
    request: &str,
) -> laravel::Result<Answer> {
    let caller = match active_peer(peer).await? {
        Ok(caller) => caller,
        Err(answer) => return Ok(answer),
    };
    if let Some(answer) = multipart_error {
        return Ok(answer);
    }
    let identity = match public_http::operation_identity(headers, &input.bytes, &json!({})) {
        Ok(identity) => identity,
        Err(answer) => return Ok(answer),
    };

    let mut tx = gateway_db()?.begin().await?;
    let resolved_target_id = match owner::serving_node_for_create(&mut tx, &input.fields).await? {
        Ok(Some((serving, resolved_id))) => {
            if let Err(answer) = owner::require_access(&caller, &serving).await? {
                return Ok(answer);
            }
            resolved_id
        }
        Ok(None) => None,
        Err(answer) => return Ok(answer),
    };
    if let Some(identity) = &identity
        && let Some(answer) =
            public_http::operation_replay_receipt(&mut tx, KIND, identity, request).await?
    {
        return Ok(answer);
    }
    tx.commit().await?;

    let (raw_body, content_type) = if let Some(encoded) = normalized_multipart {
        (encoded, "application/x-www-form-urlencoded")
    } else {
        (
            std::str::from_utf8(&input.bytes).unwrap_or_default(),
            headers
                .get("content-type")
                .and_then(|value| value.to_str().ok())
                .unwrap_or("application/json"),
        )
    };
    let query_string = uri.query().unwrap_or_default();
    let target = match create_target::fetch(
        raw_body,
        content_type,
        query_string,
        caller.id,
        resolved_target_id,
    )
    .await
    {
        Ok(target) => target,
        Err(answer) => return Ok(answer),
    };

    let key = identity
        .as_ref()
        .map(|value| (value.key.as_str(), value.fingerprint.as_str()));
    commit_create(target, caller.id, key, request).await
}

async fn commit_create(
    mut target: Target,
    caller_id: i64,
    key: Option<(&str, &str)>,
    request: &str,
) -> laravel::Result<Answer> {
    let db = gateway_db()?;
    let mut tx = db.begin().await?;
    tx.query("update processes set id=id where 0")
        .statement()
        .await?;
    if let Some((key, fingerprint)) = key {
        match public_http::operation_replay(&mut tx, KIND, key, fingerprint).await? {
            Ok(Some(op)) => {
                let data = operation_data(&mut tx, op, true).await?;
                tx.commit().await?;
                return Ok(accepted(data, request));
            }
            Ok(None) => {}
            Err(answer) => return Ok(answer),
        }
    }

    if let Some(answer) = node_work_admission::check(
        &mut tx,
        Work {
            kind: KIND,
            node: target.node_id,
            input: &target.operation_input,
            parent: None,
            caller: caller_id,
            request_id: request,
        },
    )
    .await?
    {
        return Ok(answer);
    }

    let attrs = &target.process_attributes;
    let runtime_config_json = serde_json::to_string(&attrs.runtime_config)?;
    let (process_id, steps) = if target.created {
        let duplicate: Option<i64> =
            if attrs.owner_type == "instance" || attrs.owner_type == r"App\Models\Instance" {
                tx.query(
                    r"select id from processes
                  where owner_type in ('instance', 'App\Models\Instance')
                    and owner_id=? and name=? limit 1",
                )
                .bind(attrs.owner_id)
                .bind(&attrs.name)
                .scalar()
                .await?
            } else {
                tx.query(
                    "select id from processes where owner_type=? and owner_id=? and name=? limit 1",
                )
                .bind(&attrs.owner_type)
                .bind(attrs.owner_id)
                .bind(&attrs.name)
                .scalar()
                .await?
            };
        if duplicate.is_some() {
            return Ok(error(
                StatusCode::CONFLICT,
                "process.name_taken",
                &format!(
                    "Process [{}] already exists with different configuration.",
                    attrs.name
                ),
                json!({}),
            ));
        }

        let id = tx
            .query(
                "insert into processes (owner_type,owner_id,name,runtime,working_directory,
                    runtime_config,restart_policy,desired_state,status,keep_alive,
                    restart_on_deploy,failed_step,error_code,created_at,updated_at)
                 values (?,?,?,?,?,?,?,?,'provisioning',?,?,null,null,datetime('now'),datetime('now'))
                 returning id",
            )
            .bind(&attrs.owner_type)
            .bind(attrs.owner_id)
            .bind(&attrs.name)
            .bind(&attrs.runtime)
            .bind(attrs.working_directory.as_deref())
            .bind(&runtime_config_json)
            .bind(&attrs.restart_policy)
            .bind(&attrs.desired_state)
            .bind(i64::from(attrs.keep_alive))
            .bind(i64::from(attrs.restart_on_deploy))
            .insert_returning_id()
            .await?
            .ok_or_else(|| laravel::abort_with(500, "process.insert_missing"))?;

        let unit_name = if attrs.runtime == "systemd" {
            format!("orbit-process-{id}-{}.service", attrs.name)
        } else {
            format!("orbit-process-{id}-{}", attrs.name)
        };
        target.operation_input["process_id"] = json!(id);
        target.operation_input["name"] = json!(unit_name);
        if let Some(listener) = target
            .operation_input
            .get_mut("vite_plan")
            .and_then(|vp| vp.get_mut("listener"))
            .and_then(Value::as_object_mut)
        {
            listener.insert("unit".to_owned(), json!(unit_name));
            listener.insert("process_id".to_owned(), json!(id));
        }
        let steps = if let Some(template) = &target.unit_template {
            let (unit_bytes, content_hash) = render_unit_for_id(template, id);
            target.operation_input["content_hash"] = json!(content_hash);
            target.operation_input["activation_pending"] = json!(true);
            if target.rust_lifecycle {
                Some(install_steps_for_create(&unit_name, id, &unit_bytes)?)
            } else {
                None
            }
        } else {
            None
        };
        (id, steps)
    } else {
        let id = target
            .existing_id
            .ok_or_else(|| laravel::abort_with(500, "process.existing_missing"))?;
        let exists: Option<i64> = tx
            .query("select id from processes where id=?")
            .bind(id)
            .scalar()
            .await?;
        if exists.is_none() {
            return Ok(error(
                StatusCode::NOT_FOUND,
                "http.404",
                "Resource not found.",
                json!({}),
            ));
        }
        if let Err(answer) = assert_not_upgrading(&mut tx, id, &attrs.name).await? {
            return Ok(answer);
        }
        if let Err(answer) = assert_fence_free(&mut tx, id).await? {
            return Ok(answer);
        }
        tx.query(
            "update processes
             set runtime=?, working_directory=?, runtime_config=?, restart_policy=?,
                 keep_alive=?, restart_on_deploy=?, status='provisioning',
                 failed_step=null, error_code=null, updated_at=datetime('now')
             where id=?",
        )
        .bind(&attrs.runtime)
        .bind(attrs.working_directory.as_deref())
        .bind(&runtime_config_json)
        .bind(&attrs.restart_policy)
        .bind(i64::from(attrs.keep_alive))
        .bind(i64::from(attrs.restart_on_deploy))
        .bind(id)
        .statement()
        .await?;
        (id, target.steps)
    };

    let (op, publish_engine) = match steps {
        Some(steps) if !steps.is_empty() => {
            match stage_receipt_plan(
                &mut tx,
                KIND,
                process_id,
                &attrs.owner_type,
                attrs.owner_id,
                target.node_id,
                &target.operation_input,
                steps,
                target.budget_seconds,
                request,
                key,
            )
            .await?
            {
                Ok(op) => (op, true),
                Err(answer) => return Ok(answer),
            }
        }
        _ => {
            let op = stage_swamp(
                &mut tx,
                KIND,
                process_id,
                target.node_id,
                &target.operation_input,
                &target.workflow,
                request,
                key,
            )
            .await?;
            (op, false)
        }
    };

    let data = operation_data(&mut tx, op, false).await?;
    tx.commit().await?;
    if publish_engine {
        crate::engine_worker::request_start(op).await;
    }
    Ok(accepted(data, request))
}

fn accepted(data: Value, request: &str) -> Answer {
    (
        StatusCode::ACCEPTED,
        json!({"data": data, "meta": {"request_id": request}}),
        None,
    )
}

fn is_multipart_form_data(headers: &HeaderMap) -> bool {
    headers.get_all(CONTENT_TYPE).iter().any(|value| {
        value
            .to_str()
            .ok()
            .and_then(|media| media.split(';').next())
            .is_some_and(|media| media.trim().eq_ignore_ascii_case("multipart/form-data"))
    })
}

fn invalid_multipart() -> Answer {
    error(
        StatusCode::UNPROCESSABLE_ENTITY,
        "validation.failed",
        "The request data is invalid.",
        json!({"body": ["The multipart request body is empty or invalid."]}),
    )
}

fn decode_multipart_form(headers: &HeaderMap, bytes: &[u8]) -> Result<String, Answer> {
    let Some(boundary) = extract_boundary(headers) else {
        return Err(invalid_multipart());
    };
    if bytes.is_empty() {
        return Err(invalid_multipart());
    }

    let delimiter = format!("--{boundary}");
    let delim = delimiter.as_bytes();
    let mut rest = if let Some(after) = bytes.strip_prefix(delim) {
        after
    } else if let Some(pos) = find_next_delimiter(bytes, delim) {
        let after_nl = strip_leading_newline(&bytes[pos..]).ok_or_else(invalid_multipart)?;
        after_nl.strip_prefix(delim).ok_or_else(invalid_multipart)?
    } else {
        return Err(invalid_multipart());
    };

    let mut pairs: Vec<(String, String)> = Vec::new();
    loop {
        if rest.starts_with(b"--") {
            break;
        }
        rest = strip_leading_newline(rest).ok_or_else(invalid_multipart)?;
        let Some(next_delim) = find_next_delimiter(rest, delim) else {
            return Err(invalid_multipart());
        };
        let part = &rest[..next_delim];
        let (part_headers, part_body) = split_part_headers(part).ok_or_else(invalid_multipart)?;
        if let Some(field_name) = parse_form_field_name(part_headers)? {
            if pairs.len() >= crate::read_audit::MAX_INPUT_VARS {
                return Err(invalid_multipart());
            }
            let value = std::str::from_utf8(part_body)
                .map_err(|_| invalid_multipart())?
                .to_owned();
            pairs.push((field_name, value));
        }
        let after_nl = strip_leading_newline(&rest[next_delim..]).ok_or_else(invalid_multipart)?;
        rest = after_nl.strip_prefix(delim).ok_or_else(invalid_multipart)?;
    }

    let mut encoded = String::new();
    for (index, (name, value)) in pairs.iter().enumerate() {
        if index > 0 {
            encoded.push('&');
        }
        percent_encode_into(&mut encoded, name);
        encoded.push('=');
        percent_encode_into(&mut encoded, value);
    }
    Ok(encoded)
}

fn extract_boundary(headers: &HeaderMap) -> Option<String> {
    for value in headers.get_all(CONTENT_TYPE) {
        let Ok(raw) = value.to_str() else {
            continue;
        };
        let mut segments = split_semicolon_params(raw);
        let media = segments.next()?.trim();
        if !media.eq_ignore_ascii_case("multipart/form-data") {
            continue;
        }
        for param in segments {
            let Some((key, val)) = param.split_once('=') else {
                continue;
            };
            if key.trim().eq_ignore_ascii_case("boundary") {
                let boundary = unquote_param(val.trim());
                if !boundary.is_empty() {
                    return Some(boundary);
                }
            }
        }
    }
    None
}

fn strip_leading_newline(bytes: &[u8]) -> Option<&[u8]> {
    bytes
        .strip_prefix(b"\r\n")
        .or_else(|| bytes.strip_prefix(b"\n"))
}

fn find_next_delimiter(haystack: &[u8], delim: &[u8]) -> Option<usize> {
    let mut i = 0;
    while i < haystack.len() {
        if haystack[i..].starts_with(b"\r\n") && haystack[i + 2..].starts_with(delim) {
            return Some(i);
        }
        if haystack[i] == b'\n' && haystack[i + 1..].starts_with(delim) {
            return Some(i);
        }
        i += 1;
    }
    None
}

fn split_part_headers(part: &[u8]) -> Option<(&str, &[u8])> {
    if let Some(pos) = part.windows(4).position(|window| window == b"\r\n\r\n") {
        let headers = std::str::from_utf8(&part[..pos]).ok()?;
        return Some((headers, &part[pos + 4..]));
    }
    if let Some(pos) = part.windows(2).position(|window| window == b"\n\n") {
        let headers = std::str::from_utf8(&part[..pos]).ok()?;
        return Some((headers, &part[pos + 2..]));
    }
    None
}

fn parse_form_field_name(headers: &str) -> Result<Option<String>, Answer> {
    for line in headers.lines() {
        let line = line.trim_end_matches('\r');
        let Some((header_name, header_value)) = line.split_once(':') else {
            continue;
        };
        if !header_name
            .trim()
            .eq_ignore_ascii_case("content-disposition")
        {
            continue;
        }
        let mut segments = split_semicolon_params(header_value);
        let Some(disposition) = segments.next() else {
            return Err(invalid_multipart());
        };
        if !disposition.trim().eq_ignore_ascii_case("form-data") {
            return Ok(None);
        }
        let mut field_name = None;
        let mut is_file = false;
        for param in segments {
            let Some((key, val)) = param.split_once('=') else {
                continue;
            };
            let key = key.trim();
            if key.eq_ignore_ascii_case("name") {
                field_name = Some(unquote_param(val.trim()));
            } else if key.eq_ignore_ascii_case("filename") || key.eq_ignore_ascii_case("filename*")
            {
                is_file = true;
            }
        }
        if is_file {
            return Ok(None);
        }
        return Ok(field_name.filter(|name| !name.is_empty()));
    }
    Ok(None)
}

fn split_semicolon_params(input: &str) -> impl Iterator<Item = &str> {
    let mut parts = Vec::new();
    let mut start = 0;
    let mut in_quotes = false;
    let mut escaped = false;
    for (idx, ch) in input.char_indices() {
        if escaped {
            escaped = false;
            continue;
        }
        match ch {
            '\\' if in_quotes => escaped = true,
            '"' => in_quotes = !in_quotes,
            ';' if !in_quotes => {
                parts.push(&input[start..idx]);
                start = idx + 1;
            }
            _ => {}
        }
    }
    parts.push(&input[start..]);
    parts.into_iter()
}

fn unquote_param(raw: &str) -> String {
    let Some(inner) = raw.strip_prefix('"').and_then(|s| s.strip_suffix('"')) else {
        return raw.to_owned();
    };
    let mut out = String::with_capacity(inner.len());
    let mut escaped = false;
    for ch in inner.chars() {
        if escaped {
            out.push(ch);
            escaped = false;
        } else if ch == '\\' {
            escaped = true;
        } else {
            out.push(ch);
        }
    }
    out
}

fn percent_encode_into(out: &mut String, input: &str) {
    for &byte in input.as_bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'.' | b'_' | b'~') {
            out.push(byte as char);
        } else {
            let _ = write!(out, "%{byte:02X}");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::process_admission::stage::UnitTemplate;

    #[test]
    fn renders_unit_with_real_id_and_managed_env_hash() {
        let tpl = UnitTemplate {
            before_id: "[Unit]\nDescription=Orbit process worker\n".to_owned(),
            between: "\n[Service]\n".to_owned(),
            after_env: Some("\nExecStart=/bin/true\n".to_owned()),
            managed_env_body: Some("FOO=\"bar\"\n".to_owned()),
        };
        let (unit, hash) = render_unit_for_id(&tpl, 42);
        assert!(unit.contains("X-Orbit-Process-ID=42"));
        assert!(unit.contains("EnvironmentFile=/etc/orbit/processes/42/"));
        assert_eq!(hash.len(), 64);

        let steps = install_steps_for_create("orbit-process-42-worker.service", 42, &unit).unwrap();
        assert_eq!(steps.len(), 7);
        assert_eq!(steps[0].name, "publish-unit");
        assert_eq!(steps[0].spec["input"]["expect_absent"], true);
        assert_eq!(steps[4].name, "final-stop");
        assert_eq!(steps[4].spec["input"]["final_stop"], true);
        assert_eq!(steps[5].name, "verify-unit");
        assert_eq!(steps[5].spec["expect"]["active_state"], "inactive");
    }

    #[test]
    fn decodes_valid_multipart_form_fields_into_urlencoded() {
        let mut headers = HeaderMap::new();
        headers.insert(
            CONTENT_TYPE,
            HeaderValue::from_static(r#"Multipart/Form-Data; boundary="orbit-fields""#),
        );
        let body = concat!(
            "--orbit-fields\r\n",
            "Content-Disposition: form-data; name=\"target_type\"\r\n\r\n",
            "node\r\n",
            "--orbit-fields\r\n",
            "Content-Disposition: form-data; name=\"target_id\"\r\n\r\n",
            "1\r\n",
            "--orbit-fields\r\n",
            "Content-Disposition: form-data; name=\"command[]\"\r\n\r\n",
            "/bin/true\r\n",
            "--orbit-fields\r\n",
            "Content-Disposition: form-data; name=\"upload\"; filename=\"a.txt\"\r\n",
            "Content-Type: text/plain\r\n\r\n",
            "ignored-file\r\n",
            "--orbit-fields--\r\n",
        );

        let encoded = decode_multipart_form(&headers, body.as_bytes()).unwrap();
        assert_eq!(
            encoded,
            "target_type=node&target_id=1&command%5B%5D=%2Fbin%2Ftrue"
        );
    }

    #[test]
    fn rejects_empty_or_unterminated_multipart_bodies() {
        let mut headers = HeaderMap::new();
        headers.insert(
            CONTENT_TYPE,
            HeaderValue::from_static("multipart/form-data; boundary=fields"),
        );

        let empty = decode_multipart_form(&headers, b"").unwrap_err();
        assert_eq!(empty.0, StatusCode::UNPROCESSABLE_ENTITY);

        let truncated = decode_multipart_form(
            &headers,
            b"--fields\r\nContent-Disposition: form-data; name=\"name\"\r\n\r\nworker\r\n",
        )
        .unwrap_err();
        assert_eq!(truncated.0, StatusCode::UNPROCESSABLE_ENTITY);
    }
}
