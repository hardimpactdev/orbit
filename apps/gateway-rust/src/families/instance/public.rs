//! Public Instance operation ingress shared by HTTP and MCP.

use laravel::db::AnyTransaction;
use serde_json::{Value, json};

use super::{admission, environment_import, setup_admission};
use crate::{
    activity_http::{Answer, error},
    engine,
};

use std::net::SocketAddr;

use laravel::axum::{
    body::Bytes,
    extract::{ConnectInfo, Path},
    http::{HeaderMap, Method, StatusCode, Uri},
    response::Response,
};

use crate::{
    activity_http::{active_peer, allows_serving, gateway_db, request_id, respond},
    public_http::{self, ActivitySubject, CommandAudit},
};

#[derive(Clone, Copy)]
enum Endpoint {
    EnvironmentImport,
    Setup,
}

impl Endpoint {
    fn kind(self) -> &'static str {
        match self {
            Self::EnvironmentImport => "instance.env_import",
            Self::Setup => "instance.run_steps",
        }
    }

    fn command(self) -> &'static str {
        match self {
            Self::EnvironmentImport => "env:import",
            Self::Setup => "instance:setup",
        }
    }
}

#[derive(laravel::db::FromRow)]
struct Target {
    id: i64,
    node: i64,
    node_name: String,
}

struct Admission {
    answer: Answer,
    node: Option<i64>,
    instance: Option<i64>,
    engine_start: Option<i64>,
}

impl Admission {
    fn denied(answer: Answer) -> Self {
        Self {
            answer,
            node: None,
            instance: None,
            engine_start: None,
        }
    }

    fn for_target(answer: Answer, target: &Target, engine_start: Option<i64>) -> Self {
        Self {
            answer,
            node: Some(target.node),
            instance: Some(target.id),
            engine_start,
        }
    }
}

pub(super) async fn serve(
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    Path(selector): Path<String>,
    uri: Uri,
    headers: HeaderMap,
    bytes: Bytes,
) -> Response {
    let endpoint = if uri.path().ends_with("/setup") {
        Endpoint::Setup
    } else {
        Endpoint::EnvironmentImport
    };
    let request = request_id(&headers);
    let fields = admission::activity_input(endpoint.command(), &bytes).unwrap_or_else(|| json!([]));
    let outcome = async {
        let audit = CommandAudit::start_for(
            endpoint.command(),
            &request,
            peer,
            &Method::POST,
            &uri,
            &fields,
        )
        .await?;
        let admitted = match admit(endpoint, peer, &selector, &request, &headers, &bytes).await {
            Ok(admitted) => admitted,
            Err(_) => Admission::denied(unhandled()),
        };
        if let Some(id) = admitted.engine_start
            && engine::publish_start(id).await.is_err()
        {
            tracing::warn!(
                operation_id = id,
                "Instance start publication was not confirmed"
            );
        }
        let (status, body, _) = admitted.answer;
        let subject = admitted.instance.map(|id| ActivitySubject {
            model: "App\\Models\\Instance",
            id,
        });
        if audit
            .finish_subject(subject, admitted.node, status.as_u16(), &body)
            .await
            .is_err()
        {
            tracing::error!("Instance Activity completion failed");
        }
        Ok::<_, laravel::Error>((status, body))
    }
    .await;
    let (status, body) = outcome.unwrap_or_else(|_| {
        let (status, body, _) = unhandled();
        (status, body)
    });
    respond(status, &request, body)
}

async fn replay(
    tx: &mut laravel::db::AnyTransaction<'_>,
    kind: &str,
    key: &str,
    fingerprint: &str,
    request: &str,
) -> laravel::Result<Option<Answer>> {
    match public_http::operation_replay(tx, kind, key, fingerprint).await? {
        Ok(Some(id)) => {
            let data = crate::firewall::operation_data(tx, id, true).await?;
            Ok(Some((
                StatusCode::ACCEPTED,
                json!({"data": data, "meta": {"request_id": request}}),
                None,
            )))
        }
        Ok(None) => Ok(None),
        Err(answer) => Ok(Some(answer)),
    }
}

fn unhandled() -> Answer {
    error(
        StatusCode::INTERNAL_SERVER_ERROR,
        "gateway.unhandled",
        "The gateway could not complete the request.",
        json!({}),
    )
}

async fn admit(
    endpoint: Endpoint,
    peer: SocketAddr,
    selector: &str,
    request: &str,
    headers: &HeaderMap,
    body: &[u8],
) -> laravel::Result<Admission> {
    let caller = match active_peer(peer).await? {
        Ok(caller) => caller,
        Err(answer) => return Ok(Admission::denied(answer)),
    };
    let kind = endpoint.kind();
    let id = selector
        .parse::<i64>()
        .ok()
        .filter(|id| *id > 0 && id.to_string() == selector);
    let db = gateway_db()?;
    let mut targets = db
        .query(
            "select i.id, n.id as node, n.name as node_name
        from instances i join nodes n on i.node_id=n.id
        where i.id=? or (? and ? is null and exists(select 1 from route_targets t
          join routes r on t.route_id=r.id where t.instance_id=i.id and r.domain=?))
        order by i.id limit 2",
        )
        .bind(id)
        .bind(matches!(endpoint, Endpoint::EnvironmentImport))
        .bind(id)
        .bind(selector)
        .select_as::<Target>()
        .await?;
    if targets.len() > 1 {
        return Ok(Admission::denied(error(
            StatusCode::CONFLICT,
            "env.target_ambiguous",
            "The environment target matches multiple Instances.",
            json!({}),
        )));
    }
    let Some(target) = targets.pop() else {
        return Ok(Admission::denied(error(
            StatusCode::NOT_FOUND,
            "http.404",
            "Resource not found.",
            json!({}),
        )));
    };
    if !allows_serving(caller.id, target.node).await? {
        return Ok(Admission::for_target(
            error(
                StatusCode::FORBIDDEN,
                "node_access.required",
                "Node access is required.",
                json!({"consumer_node": {"id": caller.id, "name": caller.name},
                "serving_node": {"id": target.node, "name": target.node_name}}),
            ),
            &target,
            None,
        ));
    }

    let keyed = match public_http::idempotency_key(headers) {
        Ok(Some(key)) => {
            let fingerprint = public_http::operation_fingerprint(
                None,
                &format!(r#"{{"instance":{}}}"#, target.id),
                body,
            );
            let mut tx = db.begin().await?;
            let answer = replay(&mut tx, kind, key, &fingerprint, request).await?;
            tx.commit().await?;
            if let Some(answer) = answer {
                return Ok(Admission::for_target(answer, &target, None));
            }
            Some((key, fingerprint))
        }
        Ok(None) => None,
        Err(answer) => return Ok(Admission::for_target(answer, &target, None)),
    };
    let replace = match endpoint {
        Endpoint::Setup => false,
        Endpoint::EnvironmentImport => match admission::environment_import_fields(body) {
            Ok(fields) => fields
                .get("replace")
                .and_then(Value::as_bool)
                .unwrap_or_default(),
            Err(answer) => return Ok(Admission::for_target(answer, &target, None)),
        },
    };

    let engine_configured =
        std::env::var_os("ORBIT_RUST_ENGINE_SOCKET").is_some_and(|path| !path.is_empty());
    let signed_available = matches!(endpoint, Endpoint::EnvironmentImport)
        && !replace
        && engine_configured
        && admission::environment_import_available(target.node)
            .await
            .unwrap_or(false);
    let mut tx = db.begin().await?;
    engine::claim(&mut tx, 0).await?;
    if let Some((key, fingerprint)) = &keyed
        && let Some(answer) = replay(&mut tx, kind, key, fingerprint, request).await?
    {
        return Ok(Admission::for_target(answer, &target, None));
    }
    let capture = match endpoint {
        Endpoint::EnvironmentImport => {
            environment_import::capture(&mut tx, target.id, target.node, replace).await?
        }
        Endpoint::Setup => setup_admission::capture(&mut tx, target.id, target.node).await?,
    };
    let mut input = match capture {
        Ok(input) => input,
        Err(answer) => return Ok(Admission::for_target(answer, &target, None)),
    };
    let deprecated = tx
        .query(
            "select exists(select 1 from deprecated_operation_versions where kind=? and version=1)",
        )
        .bind(kind)
        .scalar::<bool>()
        .await?
        .unwrap_or_default();
    if deprecated {
        return Ok(Admission::for_target(
            error(
                StatusCode::CONFLICT,
                "operation.version_deprecated",
                "This Gateway cannot admit the selected Operation version.",
                json!({}),
            ),
            &target,
            None,
        ));
    }
    let signed = signed_available
        && environment_import::signed_checkout(&mut tx, target.id, target.node)
            .await?
            .is_some();
    let local_setup =
        matches!(endpoint, Endpoint::Setup) && engine_configured && input["steps"] == json!([]);
    let workflow = match endpoint {
        Endpoint::EnvironmentImport => "operation-instance-env-import",
        Endpoint::Setup => "operation-instance-setup-direct",
    };
    if signed {
        input["node_id"] = json!(target.node);
    }
    let now = engine::now();
    let id = tx
        .query(
            "insert into operations
        (operation_version, kind, target_type, target_id, node_id, input, state, status, sequence,
        attempts, triggered_by, request_id, idempotency_key, idempotency_fingerprint, created_at, updated_at)
        values (1, ?, 'instance', ?, ?, ?, '[]', 'queued', 1, 0, ?, ?, ?, ?, ?, ?) returning id",
        )
        .bind(kind)
        .bind(target.id)
        .bind(target.node)
        .bind(crate::php_json::encode(&input))
        .bind(matches!(endpoint, Endpoint::Setup).then_some(caller.name.as_str()))
        .bind(request)
        .bind(keyed.as_ref().map(|(key, _)| *key))
        .bind(keyed.as_ref().map(|(_, fingerprint)| fingerprint))
        .bind(&now)
        .bind(&now)
        .insert_returning_id()
        .await?
        .ok_or_else(|| engine::fail("engine.instance_plan_mismatch"))?;
    if signed || local_setup {
        bind_worker(&mut tx, id, kind, signed).await?;
    } else {
        crate::firewall_swamp::start(&mut tx, id, target.node, Some(workflow)).await?;
    }
    crate::firewall_notices::operation(&mut tx, id, true, true).await?;
    let data = crate::firewall::operation_data(&mut tx, id, false).await?;
    tx.commit().await?;
    Ok(Admission::for_target(
        (
            StatusCode::ACCEPTED,
            json!({"data":data,"meta":{"request_id":request}}),
            None,
        ),
        &target,
        (signed || local_setup).then_some(id),
    ))
}

async fn bind_worker(
    tx: &mut AnyTransaction<'_>,
    operation: i64,
    kind: &str,
    signed: bool,
) -> laravel::Result<()> {
    let longest = tx
        .query(
            "select max((julianday(finished_at)-julianday(started_at))*86400)
        from operations where kind=? and status='succeeded' and started_at is not null
        and finished_at between datetime('now','-14 days') and datetime('now')
        and finished_at >= started_at and json_extract(state,'$.swamp_run_id') is not null",
        )
        .bind(kind)
        .scalar::<Option<f64>>()
        .await?
        .flatten();
    let seconds = longest.map_or(1800, |duration| {
        ((duration * 1.5 / 60.0).ceil() as i64 * 60).max(900)
    });
    let now = engine::now_ms();
    let mut state = json!({"swamp_run_id": format!("engine-{operation}"),
        "engine": {"owner": "rust", "admitted_ms": now, "start_pending": true,
            "budget_seconds": seconds, "deadline_ms": now + 1000 * seconds}});
    if signed {
        state["engine"]["instance_plan"] = json!("instance.env_import.host");
        state["engine"]["seal_recipient"] = json!(engine::seal_recipient()?);
    } else {
        state["engine"]["local_plan"] = json!("instance.run_steps.empty_setup");
    }
    tx.query("update operations set state=?, sequence=2 where id=?")
        .bind(crate::php_json::encode(&state))
        .bind(operation)
        .statement()
        .await?;
    Ok(())
}
