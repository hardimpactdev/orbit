//! Queue an admitted registration for the existing executor or native workflow.

use laravel::{axum::http::StatusCode, db::AnyTransaction};
use serde_json::{Value, json};

use crate::{
    activity_http::{Answer, error},
    engine, firewall_notices, firewall_swamp, public_http,
};

const KIND: &str = "instance.register";

#[allow(
    dead_code,
    reason = "The public registration handler returns the queued Operation"
)]
pub(super) struct Admitted {
    pub(super) operation: Value,
    pub(super) engine_start: Option<i64>,
}

#[allow(
    dead_code,
    reason = "Registration separates the Node capability read from its writer"
)]
pub(super) async fn qualify_protection(node: i64) -> bool {
    if !std::env::var_os("ORBIT_RUST_ENGINE_SOCKET").is_some_and(|path| !path.is_empty()) {
        return false;
    }
    tokio::time::timeout(
        std::time::Duration::from_secs(2),
        super::admission::registration_protection_available(node),
    )
    .await
    .is_ok_and(|reported| reported.unwrap_or(false))
}

#[allow(
    dead_code,
    reason = "The registration transaction supplies checked facts and captured effects"
)]
pub(super) struct Prepared<'a> {
    pub(super) instance: i64,
    pub(super) node: i64,
    pub(super) request_id: &'a str,
    pub(super) key: Option<(&'a str, &'a str)>,
    pub(super) signed_protection_qualified: bool,
    pub(super) input: &'a Value,
}

/// The caller owns the registration writer. The Swamp workflow takes the Route
/// hold only when it reaches the publication step.
#[allow(
    dead_code,
    reason = "The public handler hands off an admission with machine effects"
)]
pub(super) async fn admit(
    tx: &mut AnyTransaction<'_>,
    prepared: Prepared<'_>,
) -> laravel::Result<Result<Admitted, Answer>> {
    let Prepared {
        instance,
        node,
        request_id,
        key,
        signed_protection_qualified,
        input,
    } = prepared;
    if let Some((key, fingerprint)) = key {
        match public_http::operation_replay(tx, KIND, key, fingerprint).await? {
            Ok(Some(id)) => {
                return Ok(Ok(Admitted {
                    operation: crate::firewall::operation_data(tx, id, true).await?,
                    engine_start: None,
                }));
            }
            Ok(None) => {}
            Err(answer) => return Ok(Err(answer)),
        }
    }
    if input["instance_id"] != instance
        || input["node_id"] != node
        || !super::admission::registration_reservation_matches(tx, instance, node, input).await?
    {
        return Ok(Err(error(
            StatusCode::CONFLICT,
            "instance.registration_conflict",
            "The checkout already belongs to another Instance intent.",
            json!({}),
        )));
    }
    let signed = signed_protection_qualified
        && super::admission::registration_protection_order(input).is_some();
    let member = input["rust_process_member"].as_i64();
    let lock = member.map(|id| format!("process:{id}"));
    if let Some(member) = member {
        let conflicting = tx.query("select exists(select 1 from operations where lock_key=?
            or (target_type='process' and target_id=? and status in ('queued','waiting','running')))")
            .bind(lock.as_deref())
            .bind(member)
            .scalar::<bool>().await?.unwrap_or_default();
        if conflicting {
            return Ok(Err(error(
                StatusCode::CONFLICT,
                "operation.target_busy",
                "Another Operation acts on this Process.",
                json!({}),
            )));
        }
    }
    if !signed {
        // Registration is a late Route writer. Its stock admission refuses
        // beside an open engine-owned Route update or destroy, even on another Node.
        let engine_route = tx.query("select id from operations where kind in ('route.update','route.destroy')
            and status in ('queued','waiting','running') and json_extract(state,'$.engine.owner')='rust'
            order by id limit 1")
            .scalar::<i64>().await?;
        if let Some(id) = engine_route {
            return Ok(Err(error(
                StatusCode::CONFLICT,
                "route.publication_held",
                "An engine-run Route update writes a Node of this Route write.",
                json!({"operation_id":id}),
            )));
        }
    }
    let deprecated = tx
        .query(
            "select exists(select 1 from deprecated_operation_versions
        where kind=? and version=1)",
        )
        .bind(KIND)
        .scalar::<bool>()
        .await?
        .unwrap_or_default();
    if deprecated {
        return Ok(Err(error(
            StatusCode::CONFLICT,
            "operation.version_deprecated",
            "This Gateway cannot admit the selected Operation version.",
            json!({}),
        )));
    }
    let at = engine::now();
    let id = tx.query("insert into operations
        (operation_version,kind,target_type,target_id,node_id,input,state,status,sequence,attempts,
         triggered_by,request_id,idempotency_key,idempotency_fingerprint,lock_key,created_at,updated_at)
        values (1,?,'instance',?,?,?,'[]','queued',1,0,'operator',?,?,?,?,?,?) returning id")
        .bind(KIND)
        .bind(instance)
        .bind(node)
        .bind(crate::php_json::encode(input))
        .bind(request_id)
        .bind(key.map(|(key, _)| key))
        .bind(key.map(|(_, fingerprint)| fingerprint))
        .bind(lock)
        .bind(&at).bind(&at)
        .insert_returning_id().await?
        .ok_or_else(|| engine::fail("engine.instance_plan_mismatch"))?;
    if signed {
        bind_protection(tx, id).await?;
    } else {
        let workflow = if member.is_some() {
            "operation-instance-register-rust-member"
        } else {
            "operation-instance-register"
        };
        firewall_swamp::start(tx, id, node, Some(workflow)).await?;
    }
    firewall_notices::operation(tx, id, true, true).await?;
    Ok(Ok(Admitted {
        operation: crate::firewall::operation_data(tx, id, false).await?,
        engine_start: signed.then_some(id),
    }))
}

async fn bind_protection(tx: &mut AnyTransaction<'_>, id: i64) -> laravel::Result<()> {
    let longest = tx
        .query(
            "select max((julianday(finished_at)-julianday(started_at))*86400)
        from operations where kind=? and status='succeeded' and started_at is not null
        and finished_at between datetime('now','-14 days') and datetime('now')
        and finished_at >= started_at and json_extract(state,'$.swamp_run_id') is not null",
        )
        .bind(KIND)
        .scalar::<Option<f64>>()
        .await?
        .flatten();
    let seconds = longest.map_or(1800, |duration| {
        ((duration * 1.5 / 60.0).ceil() as i64 * 60).max(900)
    });
    let now = engine::now_ms();
    let state = json!({"swamp_run_id":format!("engine-{id}"),"engine":{
        "owner":"rust","instance_plan":"instance.register.protect_environment",
        "admitted_ms":now,"start_pending":true,"budget_seconds":seconds,"deadline_ms":now+1000*seconds
    }});
    tx.query("update operations set state=? where id=?")
        .bind(state.to_string())
        .bind(id)
        .statement()
        .await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::activity_http::gateway_db;

    #[tokio::test]
    async fn admission_queues_the_stock_run_or_signed_protection_without_taking_a_route_hold()
    -> laravel::Result<()> {
        let file = tempfile::NamedTempFile::new()?;
        let path = format!("sqlite://{}", file.path().display());
        let application = laravel::Application::configure()
            .with_config(move |config, _| {
                config.database.add_connection(
                    "gateway",
                    laravel::config::database::ConnectionConfig::new(path),
                );
            })
            .create();
        application.scope(async || {
            let db = gateway_db()?;
            for sql in [
                "create table instances(id,project_id,node_id,status,registration_request_id,
                    registration_source_digest,checkout_path)",
                "create table nodes(id,name,user)",
                "create table operations(id integer primary key, operation_version integer, kind text,
                    target_type text,target_id integer,node_id integer,input text,state text,status text,sequence integer,
                    attempts integer,triggered_by text,request_id text,idempotency_key text,idempotency_fingerprint text,
                    lock_key text,created_at text,updated_at text,result text,current_step text,failed_step text,
                    error_code text,cancel_requested_at text,started_at text,finished_at text)",
                "create table operation_idempotency_aliases(operation_id,kind,key,fingerprint)",
                "create table deprecated_operation_versions(kind,version)",
                "create table rust_firewall_starts(operation_id)",
                "create table route_publication_holds(operation_id,node_id)",
                "insert into nodes values(2,'development','orbit')",
                "insert into instances values(4,3,2,'reserved','registration',null,'/apps/site')",
            ] {
                db.query(sql).statement().await?;
            }
            let input = json!({
                "instance_id":4,"project_id":3,"node_id":2,"registration_id":"registration",
                "source_digest":null,"checkout":"/apps/site","application":"/apps/site",
                "user":"orbit","facts":{"registered":true},"protect_environment":true,
                "run_setup":false,"setup":null,"members":[],"route_id":null,
            });
            for qualified in [false, true] {
                let mut tx = db.begin().await?;
                let key = "a".repeat(64);
                let prepare = || Prepared {
                    instance: 4, node: 2, request_id: "request",
                    signed_protection_qualified: qualified, input: &input, key: Some(("retry", &key)),
                };
                let admitted = admit(&mut tx, prepare()).await?.ok().unwrap();
                assert_eq!(admitted.operation["status"], "queued");
                let id = admitted.operation["id"].as_i64().unwrap();
                let replay = admit(&mut tx, prepare()).await?.ok().unwrap();
                assert_eq!(replay.operation["id"], id);
                assert!(replay.engine_start.is_none());
                let state = tx.query("select state from operations where id=?")
                    .bind(id).scalar::<String>().await?.unwrap();
                let state: Value = serde_json::from_str(&state)?;
                let queued = tx.query("select count(*) from rust_firewall_starts").scalar::<i64>().await?;
                if qualified {
                    assert_eq!(admitted.engine_start, Some(id));
                    assert_eq!(state["engine"]["instance_plan"], "instance.register.protect_environment");
                    assert_eq!(queued, Some(0));
                } else {
                    assert!(admitted.engine_start.is_none());
                    assert_eq!(state["swamp_start"]["workflow"], "operation-instance-register");
                    assert_eq!(queued, Some(1));
                }
                assert_eq!(tx.query("select count(*) from operations").scalar::<i64>().await?, Some(1));
                assert_eq!(tx.query("select count(*) from route_publication_holds").scalar::<i64>().await?, Some(0));
                tx.rollback().await?;
            }
            assert_eq!(db.query("select count(*) from operations").scalar::<i64>().await?, Some(0));
            assert_eq!(db.query("select count(*) from rust_firewall_starts").scalar::<i64>().await?, Some(0));
            Ok(())
        }).await
    }
}
