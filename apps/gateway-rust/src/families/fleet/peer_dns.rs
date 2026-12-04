//! Public admission for one managed WireGuard peer.
use std::{
    fs::{self, OpenOptions, TryLockError},
    net::SocketAddr,
    os::unix::fs::OpenOptionsExt,
    path::PathBuf,
};

use laravel::axum::{
    body::Bytes,
    extract::{ConnectInfo, Path},
    http::{HeaderMap, StatusCode, Uri},
    response::Response,
};
use laravel::db::AnyTransaction;
use serde_json::json;

use crate::{
    activity_http::{
        Answer, NodeRow, active_peer, error, gateway_db, gateway_response, request_id,
        target_access,
    },
    credential_admission::{self, Replay},
    engine,
    firewall::{now, operation_data},
    public_http::{
        CommandAudit, PublicInput, idempotency_key, operation_fingerprint, operation_replay,
    },
};

const COMMAND: &str = "fleet:peer-dns:reconcile";
const KIND: &str = "fleet.peer_dns";

pub(super) async fn start(
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    Path(node): Path<String>,
    uri: Uri,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let id = request_id(&headers);
    let response_id = id.clone();
    let task = laravel::task::spawn(async move {
        let input = match PublicInput::from_http(&headers, &uri, body) {
            Ok(input) => input,
            Err(answer) => {
                return Ok(CommandAudit::refuse_unparsed(
                    COMMAND,
                    &id,
                    peer,
                    &laravel::axum::http::Method::POST,
                    &uri,
                    answer,
                )
                .await);
            }
        };
        let audit = CommandAudit::start(COMMAND, &id, peer, &uri, &input.fields).await?;
        let mut subject = None;
        let result = admit(peer, &node, &headers, &input.bytes, &id, &mut subject).await;
        let (status, body, _) = crate::public_http::command_answer(&id, COMMAND, result);
        audit.finish(subject, status.as_u16(), &body).await?;
        Ok(crate::activity_http::respond(status, &id, body))
    });
    let outcome = task
        .await
        .unwrap_or_else(|_| Err(engine::fail("Peer DNS admission task did not complete")));
    outcome.unwrap_or_else(|err| gateway_response(COMMAND, &response_id, Err(err)))
}

async fn admit(
    peer: SocketAddr,
    selector: &str,
    headers: &HeaderMap,
    body: &[u8],
    id: &str,
    subject: &mut Option<i64>,
) -> laravel::Result<Answer> {
    let caller = match active_peer(peer).await? {
        Ok(caller) => caller,
        Err(answer) => return Ok(answer),
    };
    let db = gateway_db()?;
    let node = match find_node(selector).await? {
        Ok(node) => node,
        Err(answer) => return Ok(answer),
    };
    *subject = Some(node.id);
    if let Some(answer) = target_access(&caller, node.id, &node.name).await? {
        return Ok(answer);
    }
    let key = match idempotency_key(headers) {
        Ok(key) => key,
        Err(answer) => return Ok(answer),
    };
    let fingerprint =
        key.map(|_| operation_fingerprint(None, &format!(r#"{{"node":{}}}"#, node.id), body));
    let identity = key.zip(fingerprint.as_deref());
    let mut tx = db.begin().await?;
    if let Some(answer) = replay(&mut tx, identity, id).await? {
        return Ok(answer);
    }
    tx.commit().await?;

    Ok(credential_admission::send(&credential_admission::Request {
        request_id: id.to_owned(),
        caller: caller.id,
        replay: key.zip(fingerprint).map(|(key, fingerprint)| Replay {
            key: key.to_owned(),
            fingerprint,
        }),
        operation: credential_admission::Operation::FleetPeerDns { node: node.id },
    })
    .await
    .unwrap_or_else(credential_admission::unavailable))
}

pub(crate) async fn commit(
    node: i64,
    caller: i64,
    retry: Option<&Replay>,
    id: &str,
) -> laravel::Result<Answer> {
    let db = gateway_db()?;
    let caller = match crate::activity_http::active_caller(caller).await? {
        Ok(caller) => caller,
        Err(answer) => return Ok(answer),
    };
    let node = match find_node(&node.to_string()).await? {
        Ok(node) => node,
        Err(answer) => return Ok(answer),
    };
    if let Some(answer) = target_access(&caller, node.id, &node.name).await? {
        return Ok(answer);
    }
    let (key, fingerprint) = retry
        .map(|value| (value.key.as_str(), value.fingerprint.as_str()))
        .unzip();
    let home = std::env::var_os("ORBIT_HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("/var/lib/orbit"));
    let dir = home.join("peer-configuration-locks");
    fs::create_dir_all(&dir)?;
    let guard = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .open(dir.join(format!("{}.lock", node.id)))?;
    match guard.try_lock() {
        Ok(()) => {}
        Err(TryLockError::WouldBlock) => return Ok(busy()),
        Err(TryLockError::Error(error)) => return Err(error.into()),
    }

    let mut tx = db.begin().await?;
    tx.query("update nodes set id = id where id = ?")
        .bind(node.id)
        .statement()
        .await?;
    if let Some(answer) = replay(&mut tx, key.zip(fingerprint), id).await? {
        return Ok(answer);
    }
    let held = tx.query("select 1 from operations o where o.kind in ('fleet.peer_dns','node.converge','node.remove')
        and (o.status in ('queued','running','waiting') or (json_extract(o.state,'$.native_timeout') is not null and o.lock_key is not null))
        and exists(select 1 from json_each(coalesce(json_extract(o.input,'$.peer_configuration_nodes'),
            case when o.kind = 'node.remove' then json_extract(o.input,'$.participant_node_ids') end,
            case when o.kind = 'node.converge' and json_extract(o.input,'$._converge.network.base') = 1 then '[]' else json_array(o.node_id) end))
            where value = ?) limit 1")
        .bind(node.id).scalar::<i64>().await?;
    if held.is_some() {
        return Ok(busy());
    }
    let intent = match super::peer_dns_policy::intent(&mut tx, node.id).await? {
        Ok(intent) => intent,
        Err(answer) => return Ok(answer),
    };
    let lock = format!("peer_dns:{}", node.id);
    let at = now();
    let input = json!({"peer_configuration_nodes": [node.id], "intent": intent});
    let operation = tx.query("insert into operations
        (operation_version,child_versions,kind,target_type,target_id,node_id,lock_key,input,state,status,sequence,attempts,
        triggered_by,request_id,idempotency_key,idempotency_fingerprint,created_at,updated_at)
        values (1,'[]',?,'peer_dns',?,?,?,?,'[]','queued',1,0,?,?,?,?,?,?) returning id")
        .bind(KIND).bind(node.id).bind(node.id).bind(&lock).bind(input.to_string())
        .bind(&caller.name).bind(id).bind(key).bind(fingerprint).bind(&at).bind(&at)
        .insert_returning_id().await?.ok_or_else(|| engine::fail("Peer DNS Operation was not returned"))?;
    crate::firewall_notices::operation(&mut tx, operation, true, true).await?;
    let plan = match super::peer_dns_worker::qualify(operation, node.id, &input["intent"]).await {
        Ok(plan) => plan,
        Err(answer) => return Ok(answer),
    };
    if let Some(plan) = &plan {
        super::peer_dns_worker::bind(&mut tx, operation, node.id, &lock, &at, plan).await?;
    } else {
        crate::firewall_swamp::start(
            &mut tx,
            operation,
            node.id,
            Some("operation-fleet-peer-dns"),
        )
        .await?;
    }
    let reply = accepted(&mut tx, operation, false, id).await?;
    tx.commit().await?;
    if plan.is_some()
        && let Err(error) = engine::publish_start(operation).await
    {
        crate::public_http::report_failure(
            id,
            COMMAND,
            StatusCode::SERVICE_UNAVAILABLE,
            Some("engine.start_unconfirmed"),
            Some(&error),
        );
    }
    Ok(reply)
}

async fn find_node(selector: &str) -> laravel::Result<Result<NodeRow, Answer>> {
    let node = gateway_db()?
        .query("select id, name from nodes where id = ?")
        .bind(selector)
        .select_one_as::<NodeRow>()
        .await?;
    Ok(node.ok_or_else(|| {
        error(
            StatusCode::NOT_FOUND,
            "http.404",
            "Resource not found.",
            json!({}),
        )
    }))
}

async fn replay(
    tx: &mut AnyTransaction<'_>,
    identity: Option<(&str, &str)>,
    id: &str,
) -> laravel::Result<Option<Answer>> {
    let Some((key, fingerprint)) = identity else {
        return Ok(None);
    };
    match operation_replay(tx, KIND, key, fingerprint).await? {
        Ok(Some(operation)) => accepted(tx, operation, true, id).await.map(Some),
        Ok(None) => Ok(None),
        Err(answer) => Ok(Some(answer)),
    }
}

async fn accepted(
    tx: &mut AnyTransaction<'_>,
    operation: i64,
    replay: bool,
    id: &str,
) -> laravel::Result<Answer> {
    let data = operation_data(tx, operation, replay).await?;
    Ok((
        StatusCode::ACCEPTED,
        json!({"data":data, "meta":{"request_id":id}}),
        None,
    ))
}

fn busy() -> Answer {
    error(
        StatusCode::CONFLICT,
        "vpn.peer_dns_busy",
        "Another Operation owns the WireGuard peer configuration.",
        json!({}),
    )
}
