use std::net::SocketAddr;

use laravel::{
    axum::{
        body::Bytes,
        extract::{ConnectInfo, Path},
        http::{HeaderMap, StatusCode, Uri},
        response::Response,
    },
    db::AnyTransaction,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json, value::to_raw_value};

use crate::{
    activity_http::{
        Answer, NodeRow, active_peer, allows_serving, error, gateway_db, request_id, respond,
    },
    credential_admission::{self, Operation, Replay, Request},
    families::instance::{admission, alias_intents},
    node_work_admission::{self, Work},
    public_http::{
        CommandAudit, PublicInput, accepted_operation, operation_fingerprint_preserving_fractions,
        replay_operation_answer, required_idempotency_key,
    },
};

use super::launch::development_unit;

const KIND: &str = "instance.complete";
const COMMAND: &str = "conn:instance:complete";

pub(super) async fn complete(
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    Path(selector): Path<String>,
    uri: Uri,
    headers: HeaderMap,
    bytes: Bytes,
) -> Response {
    let request_id = request_id(&headers);
    let response_id = request_id.clone();
    laravel::task::spawn(async move {
        let input = PublicInput::from_http(&headers, &uri, bytes);
        let answer =
            match CommandAudit::start(COMMAND, &request_id, peer, &uri, &input.fields).await {
                Ok(audit) => {
                    let answer = admit_http(peer, &selector, &headers, &input, &request_id)
                        .await
                        .unwrap_or_else(|err| {
                            crate::public_http::report_failure(
                                &request_id,
                                COMMAND,
                                StatusCode::INTERNAL_SERVER_ERROR,
                                Some("gateway.unhandled"),
                                Some(&err),
                            );
                            unhandled()
                        });
                    if audit
                        .finish(None, answer.0.as_u16(), &answer.1)
                        .await
                        .is_err()
                    {
                        tracing::error!(
                            %request_id,
                            "Conn Instance completion Activity completion failed"
                        );
                    }
                    answer
                }
                Err(err) => {
                    crate::public_http::report_failure(
                        &request_id,
                        COMMAND,
                        StatusCode::INTERNAL_SERVER_ERROR,
                        Some("gateway.unhandled"),
                        Some(&err),
                    );
                    unhandled()
                }
            };
        respond(answer.0, &request_id, answer.1)
    })
    .await
    .unwrap_or_else(|_| {
        let answer = unhandled();
        respond(answer.0, &response_id, answer.1)
    })
}

async fn admit_http(
    peer: SocketAddr,
    selector: &str,
    headers: &HeaderMap,
    input: &PublicInput,
    request_id: &str,
) -> laravel::Result<Answer> {
    let caller = match active_peer(peer).await? {
        Ok(caller) => caller,
        Err(answer) => return Ok(answer),
    };
    if !super::enabled().await? {
        return Ok(error(
            StatusCode::CONFLICT,
            "extension.disabled",
            "The conn extension is disabled.",
            json!({}),
        ));
    }
    if selector.is_empty() || !selector.bytes().all(|b| b.is_ascii_digit()) {
        return Ok(super::missing());
    }
    let Some(instance_id) = selector.parse::<i64>().ok().filter(|id| *id > 0) else {
        return Ok(super::missing());
    };
    let db = gateway_db()?;
    let Some(serving) = db
        .query(
            "select n.id, n.name from instances i join nodes n on n.id = i.node_id where i.id = ?",
        )
        .bind(instance_id)
        .select_one_as::<NodeRow>()
        .await?
    else {
        return Ok(super::missing());
    };
    if !allows_serving(caller.id, serving.id).await? {
        return Ok(super::denied(&caller, Some(&serving)));
    }
    let key = match required_idempotency_key(headers) {
        Ok(key) => key.to_owned(),
        Err(answer) => return Ok(answer),
    };
    let fingerprint = operation_fingerprint_preserving_fractions(
        Some((caller.id, COMMAND)),
        &format!(
            r#"{{"instance_id":{}}}"#,
            crate::php_json::encode(&json!(selector))
        ),
        &input.bytes,
    );
    {
        let mut tx = db.begin().await?;
        if let Some(answer) =
            replay_operation_answer(&mut tx, KIND, &key, &fingerprint, request_id).await?
        {
            return Ok(answer);
        }
    }
    if has_request_fields(input) {
        return Ok(error(
            StatusCode::UNPROCESSABLE_ENTITY,
            "validation.failed",
            "Instance completion takes no options or body fields.",
            json!({}),
        ));
    }
    let Some(answer) = credential_admission::send(&Request {
        request_id: request_id.to_owned(),
        caller: caller.id,
        replay: Some(Replay { key, fingerprint }),
        operation: Operation::ConnAliasComplete { instance_id },
    })
    .await
    else {
        return Ok(error(
            StatusCode::SERVICE_UNAVAILABLE,
            "conn.gateway_unavailable",
            "The Gateway could not reach the handler for this family.",
            json!({}),
        ));
    };
    Ok(answer)
}

fn has_request_fields(input: &PublicInput) -> bool {
    if input
        .fields
        .as_object()
        .is_some_and(|fields| !fields.is_empty())
    {
        return true;
    }
    if !input.bytes.is_empty()
        && let Ok(Value::Array(items)) = serde_json::from_slice::<Value>(&input.bytes)
        && !items.is_empty()
    {
        return true;
    }
    false
}

/// Private-worker admission entrypoint for `conn:instance:complete`.
pub(crate) async fn commit(
    request_id: &str,
    caller: i64,
    replay: Option<Replay>,
    instance_id: i64,
) -> laravel::Result<Answer> {
    let Some(replay) = replay.filter(|_| instance_id > 0) else {
        return Ok(error(
            StatusCode::BAD_REQUEST,
            "operation.admission_invalid",
            "The worker admission request is invalid.",
            json!({}),
        ));
    };
    let db = gateway_db()?;
    let prepared_route = {
        #[derive(laravel::db::FromRow)]
        struct RouteHint {
            node_id: i64,
            route_id: Option<i64>,
        }
        let hint = db
            .query(
                "select i.node_id,
                    (select json_extract(o.input, '$.route_id') from operations o
                     where o.kind='instance.create' and o.target_type='instance' and o.target_id=i.id
                     order by o.id desc limit 1) as route_id
                 from instances i where i.id = ?",
            )
            .bind(instance_id)
            .select_one_as::<RouteHint>()
            .await?;
        if let Some(hint) = hint
            && let Some(route_id) = hint.route_id
            && db
                .query("select sites_published from routes where id=?")
                .bind(route_id)
                .scalar::<bool>()
                .await?
                == Some(false)
        {
            Some(alias_intents::route::prepare_contributions(&db, hint.node_id).await?)
        } else {
            None
        }
    };

    let _writer = crate::engine::WRITER.lock().await;
    let mut tx = db.begin().await?;
    crate::engine::claim(&mut tx, 0).await?;
    let (answer, start) = admit_inner(
        &mut tx,
        caller,
        instance_id,
        request_id,
        &replay,
        false,
        prepared_route.as_ref(),
    )
    .await?;
    tx.commit().await?;
    if let Some(id) = start {
        let _ = crate::engine::publish_start(id).await;
    }
    Ok(answer)
}

async fn admit_inner(
    tx: &mut AnyTransaction<'_>,
    caller: i64,
    instance: i64,
    request_id: &str,
    replay: &Replay,
    signed_executor_qualified: bool,
    prepared_route: Option<&alias_intents::route::PreparedRouteContributions>,
) -> laravel::Result<(Answer, Option<i64>)> {
    if let Some(answer) =
        replay_operation_answer(tx, KIND, &replay.key, &replay.fingerprint, request_id).await?
    {
        return Ok((answer, None));
    }

    let registered = tx
        .query("select id from conn_environments where instance_id=? limit 1")
        .bind(instance)
        .scalar::<i64>()
        .await?
        .is_some();
    let source = match admission::prepare_complete(tx, instance, registered).await? {
        Ok(source) => source,
        Err(answer) => return Ok((answer, None)),
    };

    let lock = format!("instance:{instance}");
    if tx
        .query(
            "select id from operations where lock_key=? and status in ('queued','running','waiting') limit 1",
        )
        .bind(&lock)
        .scalar::<i64>()
        .await?
        .is_some()
    {
        return Ok((
            error(
                StatusCode::CONFLICT,
                "operation.target_busy",
                "Another Operation owns this target.",
                json!({}),
            ),
            None,
        ));
    }

    let mut admission = tx.begin().await?;
    let units = development_unit::capture_for_development(&mut admission, instance, false).await?;
    let publication = if let Some(route) = source.create_input["route_id"].as_i64() {
        let already_published = admission
            .query("select sites_published from routes where id=?")
            .bind(route)
            .scalar::<bool>()
            .await?;
        match already_published {
            Some(true) => None,
            Some(false) => {
                let prepared = prepared_route
                    .ok_or_else(|| laravel::abort_with(503, "caddy.contributions_unavailable"))?;
                alias_intents::route::capture_unpublished(&mut admission, route, instance, prepared)
                    .await?
            }
            None => {
                admission.rollback().await?;
                return Ok((super::missing(), None));
            }
        }
    } else {
        None
    };
    let input = alias_intents::completion(instance, &source, units, publication)?;
    if let Some(answer) =
        alias_intents::refuse_beside_engine_route_write(&mut admission, &input).await?
    {
        admission.rollback().await?;
        return Ok((answer, None));
    }
    if let Some(answer) = node_work_admission::check_on_worker(
        &mut admission,
        Work {
            kind: KIND,
            node: source.node_id,
            input: &input,
            parent: None,
            caller,
            request_id,
        },
    )
    .await?
    {
        admission.rollback().await?;
        return Ok((answer, None));
    }
    let write_nodes = alias_intents::write_nodes(&input);
    let write_nodes_json = (!write_nodes.is_empty())
        .then(|| serde_json::to_string(&write_nodes))
        .transpose()?;
    let now = crate::engine::now();
    let id = admission
        .query(
            "insert into operations
        (kind,operation_version,child_versions,target_type,target_id,node_id,lock_key,input,write_nodes,state,
         status,sequence,attempts,triggered_by,request_id,idempotency_key,idempotency_fingerprint,created_at,updated_at)
        values (?,1,'[]','instance',?,?,?,?,?,'[]','queued',1,0,?,?,?,?,?,?) returning id",
        )
        .bind(KIND)
        .bind(instance)
        .bind(source.node_id)
        .bind(lock)
        .bind(stored_input(&input)?)
        .bind(write_nodes_json)
        .bind(format!("node:{caller}"))
        .bind(request_id)
        .bind(&replay.key)
        .bind(&replay.fingerprint)
        .bind(&now)
        .bind(&now)
        .insert_returning_id()
        .await?
        .ok_or_else(|| crate::engine::fail("engine.instance_plan_mismatch"))?;
    let ready = alias_intents::admit_completion_publication(&mut admission, id, &input).await?;
    let start = if ready {
        admission::bind_prepared(
            &mut admission,
            id,
            admission::PreparedPlan::Complete {
                signed_executor_qualified,
            },
            1800,
        )
        .await?;
        admission
            .query("select id from operations where id=? and json_extract(state,'$.engine.owner')='rust'")
            .bind(id)
            .scalar::<i64>()
            .await?
    } else {
        None
    };
    crate::firewall_notices::operation(&mut admission, id, true, true).await?;
    let answer = accepted_operation(&mut admission, id, false, request_id).await?;
    admission.commit().await?;
    Ok((answer, start))
}

fn unhandled() -> Answer {
    error(
        StatusCode::INTERNAL_SERVER_ERROR,
        "gateway.unhandled",
        "The gateway could not complete the request.",
        json!({}),
    )
}

// The native PHP worker compares each Process unit as an ordered PHP array.
#[derive(Deserialize, Serialize)]
struct ProcessUnit {
    id: i64,
    name: String,
    content: String,
    environment: Option<String>,
    desired: String,
}

fn stored_input(input: &Value) -> laravel::Result<String> {
    use serde_json::value::RawValue;
    use std::collections::BTreeMap;

    let invalid = || crate::engine::fail("engine.instance_plan_mismatch");
    let raw_fields = |value: &Value| -> laravel::Result<BTreeMap<String, Box<RawValue>>> {
        value
            .as_object()
            .ok_or_else(invalid)?
            .iter()
            .map(|(key, value)| Ok((key.to_owned(), to_raw_value(value)?)))
            .collect()
    };
    let mut stored = raw_fields(input)?;
    let mut provisioning = raw_fields(&input["direct_provisioning"])?;
    let original_container = &input["direct_provisioning"]["container"];
    let mut container = raw_fields(original_container)?;
    let units: Vec<ProcessUnit> = serde_json::from_value(original_container["processes"].clone())?;
    container.insert("processes".into(), to_raw_value(&units)?);
    provisioning.insert("container".into(), to_raw_value(&container)?);
    stored.insert("direct_provisioning".into(), to_raw_value(&provisioning)?);
    Ok(serde_json::to_string(&stored)?)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stored_units_keep_the_field_order_checked_by_php() -> laravel::Result<()> {
        let input = json!({"direct_provisioning":{"container":{"processes":[
            {"id":5,"name":"worker.service","content":"unit","environment":null,"desired":"stopped"}
        ]}}});
        let stored = stored_input(&input)?;
        assert!(stored.contains(
            r#"{"id":5,"name":"worker.service","content":"unit","environment":null,"desired":"stopped"}"#
        ));
        assert_eq!(serde_json::from_str::<Value>(&stored)?, input);
        Ok(())
    }
}
