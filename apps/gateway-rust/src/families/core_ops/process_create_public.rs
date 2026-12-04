//! Public Process creation across Rust receipt plans and Swamp workflows.

use std::net::SocketAddr;

use laravel::axum::{
    body::Bytes,
    extract::{ConnectInfo, OriginalUri},
    http::{HeaderMap, StatusCode},
    response::Response,
};
use serde_json::{Value, json};

use super::activity_target::{Subject, Target as ActivityTarget};
use crate::{
    activity_http::{Answer, active_peer, error, gateway_db, request_id, respond},
    firewall::operation_data,
    node_work_admission::{self, Work},
    process_admission::{
        self,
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
    let input = PublicInput::from_http(&headers, &uri, bytes);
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
    let mut subject =
        ActivityTarget::ProcessInput(&input.fields["target_type"], &input.fields["target_id"])
            .subject()
            .await;
    let (status, body, _) = match public_admit(
        peer,
        &headers,
        &input,
        uri.query().unwrap_or_default(),
        &request,
        &mut subject,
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
    if audit
        .finish_subject(subject, status.as_u16(), &body)
        .await
        .is_err()
    {
        tracing::error!("Process create Activity completion failed");
    }
    respond(status, &request, body)
}

async fn public_admit(
    peer: SocketAddr,
    headers: &HeaderMap,
    input: &PublicInput,
    query_string: &str,
    request: &str,
    subject: &mut Option<Subject>,
) -> laravel::Result<Answer> {
    let deadline = public_http::admission_deadline(
        headers,
        "x-orbit-admission-deadline-ms",
        std::time::Duration::from_secs(15),
    );
    let caller = match active_peer(peer).await? {
        Ok(caller) => caller,
        Err(answer) => return Ok(answer),
    };
    if let Err(answer) = super::reject_multipart(headers) {
        return Ok(answer);
    }
    let identity = match public_http::operation_identity(headers, &input.bytes, &json!([])) {
        Ok(identity) => identity,
        Err(answer) => return Ok(answer),
    };

    let mut tx = gateway_db()?.begin().await?;
    let (authorized_node, resolved_target_id) =
        match owner::serving_node_for_create(&mut tx, &input.fields).await? {
            Ok(Some((serving, resolved_id))) => {
                if let Some(id) = resolved_id {
                    *subject =
                        ActivityTarget::ProcessInput(&input.fields["target_type"], &json!(id))
                            .subject()
                            .await;
                }
                if let Err(answer) = owner::require_access(&caller, &serving).await? {
                    return Ok(answer);
                }
                (Some(serving.id), resolved_id)
            }
            Ok(None) => (None, None),
            Err(answer) => return Ok(answer),
        };
    if authorized_node.is_some()
        && let Some(identity) = &identity
        && let Some(answer) =
            public_http::operation_replay_receipt(&mut tx, KIND, identity, request).await?
    {
        return Ok(answer);
    }
    tx.commit().await?;

    let raw_body = std::str::from_utf8(&input.bytes).unwrap_or_default();
    let content_type = headers
        .get("content-type")
        .and_then(|value| value.to_str().ok())
        .unwrap_or("application/json");
    let qualification = create_target::fetch(
        raw_body,
        content_type,
        query_string,
        caller.id,
        resolved_target_id,
    );
    let target = match tokio::time::timeout_at(deadline, qualification).await {
        Ok(Ok(target)) => target,
        Ok(Err(answer)) => return Ok(answer),
        Err(_) => return Ok(process_admission::target_unavailable()),
    };

    if authorized_node != Some(target.node_id) {
        let Some(serving) = gateway_db()?
            .query("select id, name from nodes where id=?")
            .bind(target.node_id)
            .select_one_as::<crate::activity_http::NodeRow>()
            .await?
        else {
            return Ok(owner::not_found());
        };
        if let Err(answer) = owner::require_access(&caller, &serving).await? {
            return Ok(answer);
        }
    }

    let key = identity
        .as_ref()
        .map(|value| (value.key.as_str(), value.fingerprint.as_str()));
    commit_create(target, caller.id, key, request, deadline).await
}

async fn commit_create(
    mut target: Target,
    caller_id: i64,
    key: Option<(&str, &str)>,
    request: &str,
    deadline: tokio::time::Instant,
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

    process_admission::stage::commit(tx, op, request, deadline, publish_engine).await
}

fn accepted(data: Value, request: &str) -> Answer {
    (
        StatusCode::ACCEPTED,
        json!({"data": data, "meta": {"request_id": request}}),
        None,
    )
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
}
