use laravel::{axum::http::StatusCode, db::AnyTransaction};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json, value::to_raw_value};

use crate::{
    activity_http::{Answer, error},
    credential_admission::Replay,
    families::instance::{admission, alias_intents},
    node_work_admission::{self, Work},
    public_http::{accepted_operation, replay_operation_answer},
};

use super::launch::development_unit;

const KIND: &str = "instance.complete";

/// Admit a keyed completion after ingress checked the caller's access to the
/// Instance. Route capture consumes the refreshed Process records.
#[allow(
    dead_code,
    reason = "The public completion handler supplies the Route plan builder"
)]
pub(super) async fn admit(
    tx: &mut AnyTransaction<'_>,
    caller: i64,
    instance: i64,
    request_id: &str,
    replay: &Replay,
    signed_executor_qualified: bool,
    publication: Option<alias_intents::route::Capture<'_>>,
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
    if tx.query("select id from operations where lock_key=? and status in ('queued','running','waiting') limit 1")
        .bind(&lock).scalar::<i64>().await?.is_some()
    {
        return Ok((error(
            StatusCode::CONFLICT,
            "operation.target_busy",
            "Another Operation owns this target.",
            json!({}),
        ), None));
    }

    let mut admission = tx.begin().await?;
    let units = development_unit::refresh_retry(&mut admission, instance).await?;
    let publication = if let Some(route) = source.create_input["route_id"].as_i64() {
        let already_published = admission
            .query("select sites_published from routes where id=?")
            .bind(route)
            .scalar::<bool>()
            .await?;
        match already_published {
            Some(true) => None,
            Some(false) => {
                publication
                    .ok_or_else(|| laravel::abort_with(503, "caddy.contributions_unavailable"))?
                    .plan(&mut admission, route, instance)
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
    if let Some(answer) = node_work_admission::check(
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
    let now = crate::engine::now();
    let id = admission.query("insert into operations
        (kind,operation_version,child_versions,target_type,target_id,node_id,lock_key,input,state,
         status,sequence,attempts,triggered_by,request_id,idempotency_key,idempotency_fingerprint,created_at,updated_at)
        values (?,1,'[]','instance',?,?,?,?,'[]','queued',1,0,?,?,?,?,?,?) returning id")
        .bind(KIND).bind(instance).bind(source.node_id).bind(lock).bind(stored_input(&input)?)
        .bind(format!("node:{caller}")).bind(request_id).bind(&replay.key).bind(&replay.fingerprint)
        .bind(&now).bind(&now).insert_returning_id().await?
        .ok_or_else(|| crate::engine::fail("engine.instance_plan_mismatch"))?;
    let start =
        alias_intents::bind_completion(&mut admission, id, &input, 1800, signed_executor_qualified)
            .await?;
    crate::firewall_notices::operation(&mut admission, id, true, true).await?;
    let answer = accepted_operation(&mut admission, id, false, request_id).await?;
    admission.commit().await?;
    Ok((answer, start))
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
        assert!(stored.contains(r#"{"id":5,"name":"worker.service","content":"unit","environment":null,"desired":"stopped"}"#));
        assert_eq!(serde_json::from_str::<Value>(&stored)?, input);
        Ok(())
    }
}
