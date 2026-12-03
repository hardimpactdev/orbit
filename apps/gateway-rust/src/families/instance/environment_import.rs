//! Capture the checkout and serving release for an Instance environment import.

use laravel::{axum::http::StatusCode, db::AnyTransaction};
use serde_json::{Value, json};

use crate::activity_http::{Answer, error};
use crate::engine;

#[derive(laravel::db::FromRow)]
struct Placement {
    instance_id: i64,
    node_id: i64,
    instance_status: String,
    provisioning_step: Option<String>,
    node_status: String,
    checkout_path: Option<String>,
    user: Option<String>,
    production_user: Option<String>,
    production_home: Option<String>,
    release_started: Option<String>,
    release: Option<String>,
    root: Option<String>,
    laravel: Option<bool>,
    runtime: bool,
    development: bool,
    production: bool,
}

const PLACEMENT: &str = "select i.id as instance_id, i.node_id, i.status as instance_status, i.provisioning_step,
    n.status as node_status, i.checkout_path, n.user, i.production_user, i.production_home,
    i.production_release_started_at as release_started, i.production_release as release,
    coalesce(i.root, p.root) as root, i.source_is_laravel as laravel,
    exists(select 1 from instance_runtimes where instance_id=i.id) as runtime,
    (exists(select 1 from node_roles where node_id=n.id and role='app-dev')
        or (not exists(select 1 from node_roles where node_id=n.id and role in ('app-dev','app-prod'))
            and coalesce(json_extract(n.settings,'$.ci.places'),0)>0
            and exists(select 1 from node_roles where node_id=n.id and role='ci-runner' and status<>'removing'))) as development,
    exists(select 1 from node_roles where node_id=n.id and role='app-prod') as production
    from instances i join nodes n on n.id=i.node_id join projects p on p.id=i.project_id
    where i.id=?";

const ROUTE_CHECK: &str = "select count(*) as routes, coalesce(sum(case when
    r.status in ('active','activating') and r.replaced_by_route_id is null and r.replaces_route_id is null
    and r.failed_step is null and r.error_code is null and (
        r.replacement_step is null or (
            r.replacement_step in ('public-activated','ingress-firewall','cleanup')
            and r.publication='public' and r.node_id is null
            and exists(select 1 from clusters c where c.id=r.cluster_id and (
                r.kind='custom_proxy' or (c.state='active' and exists(
                    select 1 from node_roles a join nodes n on n.id=a.node_id
                    where a.cluster_id=c.id and a.role='router' and a.status='active' and n.status='active'))))
            and (select n.status from node_roles a join nodes n on n.id=a.node_id
                where a.cluster_id=r.cluster_id and a.role='ingress'
                and (a.status in ('active','provisioning') or (a.status='failed' and a.failed_step like 'converge:%'))
                order by a.id limit 1)='active'
        )
    ) then 0 else 1 end),0) as unready
    from routes r where r.web_root is null and exists(
        select 1 from route_targets t where t.route_id=r.id and t.instance_id=?)";

fn unavailable() -> Answer {
    error(
        StatusCode::CONFLICT,
        "env.owner_unavailable",
        "The Instance environment owner is not available for this operation.",
        json!({}),
    )
}

fn application_directory(checkout: &str, root: Option<&str>) -> String {
    let base = checkout.trim_end_matches('/');
    match root {
        None | Some("" | "." | "public") => base.to_owned(),
        Some(root) => format!("{base}/{}", root.strip_suffix("/public").unwrap_or(root)),
    }
}

fn safe_path(path: &str) -> bool {
    !path.contains(['\n', '\r'])
        && path.strip_prefix('/').is_some_and(|segments| {
            segments
                .split('/')
                .all(|segment| !matches!(segment, "" | "." | ".."))
        })
}

fn safe_user(user: &str) -> bool {
    let mut bytes = user.bytes();
    user.len() <= 32
        && bytes
            .next()
            .is_some_and(|byte| byte.is_ascii_lowercase() || byte == b'_')
        && bytes
            .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || b"_-".contains(&byte))
}

impl Placement {
    fn intent(&self, replace: bool, selection_unconfirmed: bool) -> Result<Value, Answer> {
        if self.runtime {
            return Err(error(
                StatusCode::SERVICE_UNAVAILABLE,
                "operation.kind_unavailable",
                "This command does not reach an Instance in a container yet.",
                json!({}),
            ));
        }
        let release: Value = self
            .release
            .as_deref()
            .and_then(|release| serde_json::from_str(release).ok())
            .unwrap_or_default();
        let live = release["live"].as_str();
        let has_release = self.release_started.is_some() || self.release.is_some();
        let production = self.production && !self.development;
        if !production && has_release {
            return Err(error(
                StatusCode::CONFLICT,
                "deployment.identity_invalid",
                "The recorded release belongs to a different AppProd placement.",
                json!({}),
            ));
        }
        let target = if production && (self.release_started.is_some() || live.is_some()) {
            let Some(live) = live.filter(|_| !selection_unconfirmed) else {
                return Err(error(
                    StatusCode::CONFLICT,
                    "deployment.selection_unconfirmed",
                    "Wait for the serving production release to be confirmed before changing its runtime.",
                    json!({}),
                ));
            };
            let short: String = live.chars().take(12).collect();
            Some(
                json!({"instance_id": self.instance_id, "node_id": self.node_id,
                "project": "orbit-releases", "name": format!("instance-{}-{short}", self.instance_id), "release": live}),
            )
        } else {
            None
        };
        if self.instance_status != "active"
            || self.provisioning_step.as_deref() != Some("active")
            || self.development == self.production
        {
            return Err(unavailable());
        }
        let Some(laravel) = self.laravel else {
            return Err(error(
                StatusCode::CONFLICT,
                "instance.source_profile_missing",
                "The Instance has no recorded source profile and cannot be used.",
                json!({}),
            ));
        };
        if self.node_status != "active" {
            return Err(unavailable());
        }

        let checkout = self.checkout_path.as_deref().unwrap_or_default();
        let (path, user) = if target.is_some() {
            let root = self
                .root
                .as_deref()
                .filter(|root| root.ends_with("/public"));
            (
                application_directory("/srv/workspace/current", root),
                "orbit",
            )
        } else if production {
            let home = self.production_home.as_deref().unwrap_or_default();
            if !checkout.starts_with(&format!("{home}/releases/")) {
                return Err(unavailable());
            }
            (
                home.to_owned(),
                self.production_user.as_deref().unwrap_or_default(),
            )
        } else {
            let base = if laravel {
                application_directory(checkout, self.root.as_deref())
            } else {
                checkout.to_owned()
            };
            (base, self.user.as_deref().unwrap_or_default())
        };
        if !safe_path(&path) || !safe_user(user) {
            return Err(unavailable());
        }
        let mut input = json!({"instance_id": self.instance_id, "replace": replace,
            "direct_import": {"node_id": self.node_id, "base": path, "user": user}});
        if let Some(target) = target {
            input["production_control"] = target;
        }
        Ok(input)
    }
}

/// Read the frozen import intent under the caller’s write reservation.
async fn capture(
    tx: &mut AnyTransaction<'_>,
    instance: i64,
    node: i64,
    replace: bool,
) -> laravel::Result<Result<Value, Answer>> {
    let Some(placement) = tx
        .query(PLACEMENT)
        .bind(instance)
        .select_one_as::<Placement>()
        .await?
    else {
        return Ok(Err(error(
            StatusCode::NOT_FOUND,
            "http.404",
            "Resource not found.",
            json!({}),
        )));
    };
    if placement.node_id != node {
        return Ok(Err(error(
            StatusCode::CONFLICT,
            "deployment.identity_invalid",
            "The Instance placement changed after admission.",
            json!({}),
        )));
    }
    let selection_unconfirmed = tx
        .query(
            "select exists(select 1 from operations where lock_key=?
        and json_extract(input,'$.production_release') is not null)",
        )
        .bind(format!("instance:{instance}"))
        .scalar::<bool>()
        .await?
        .unwrap_or_default();
    let input = match placement.intent(replace, selection_unconfirmed) {
        Ok(input) => input,
        Err(answer) => return Ok(Err(answer)),
    };
    #[derive(laravel::db::FromRow)]
    struct RouteCheck {
        routes: i64,
        unready: i64,
    }
    let check = tx
        .query(ROUTE_CHECK)
        .bind(instance)
        .select_one_as::<RouteCheck>()
        .await?
        .ok_or_else(|| engine::fail("engine.instance_plan_mismatch"))?;
    Ok(if check.routes > 1 || check.unready != 0 {
        Err(unavailable())
    } else {
        Ok(input)
    })
}

use std::net::SocketAddr;

use laravel::axum::{
    body::Bytes,
    extract::{ConnectInfo, Path},
    http::{HeaderMap, Method, Uri},
    response::Response,
};

use crate::{
    activity_http::{active_peer, allows_serving, gateway_db, request_id, respond},
    public_http::{self, ActivitySubject, CommandAudit, PublicInput},
};

const KIND: &str = "instance.env_import";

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
    let request = request_id(&headers);
    let input = PublicInput::from_http(&headers, &uri, bytes);
    let outcome = async {
        let audit =
            CommandAudit::start("env:import", &request, peer, Method::POST, &uri, &input).await?;
        let admitted = match admit(peer, &selector, &request, &headers, &input.bytes).await {
            Ok(admitted) => admitted,
            Err(_) => Admission::denied(unhandled()),
        };
        if let Some(id) = admitted.engine_start
            && engine::publish_start(id).await.is_err()
        {
            tracing::warn!(
                operation_id = id,
                "Instance import start publication was not confirmed"
            );
        }
        let (status, body, _) = admitted.answer;
        let subject = admitted.instance.map(|id| ActivitySubject {
            model: "App\\Models\\Instance",
            id,
        });
        if audit
            .finish(subject, admitted.node, status.as_u16(), &body)
            .await
            .is_err()
        {
            tracing::error!("Instance import Activity completion failed");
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

fn unhandled() -> Answer {
    error(
        StatusCode::INTERNAL_SERVER_ERROR,
        "gateway.unhandled",
        "The gateway could not complete the request.",
        json!({}),
    )
}

async fn admit(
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
    let id = selector
        .parse::<i64>()
        .ok()
        .filter(|id| *id > 0 && id.to_string() == selector);
    let db = gateway_db()?;
    let mut targets = db
        .query(
            "select i.id, n.id as node, n.name as node_name
        from instances i join nodes n on i.node_id=n.id
        where i.id=? or (? is null and exists(select 1 from route_targets t
          join routes r on t.route_id=r.id where t.instance_id=i.id and r.domain=?))
        order by i.id limit 2",
        )
        .bind(id)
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

    let keys: Vec<String> = headers
        .get_all("idempotency-key")
        .iter()
        .map(|value| value.to_str().unwrap_or_default().to_owned())
        .collect();
    let keyed = if keys.is_empty() {
        None
    } else {
        let key = match public_http::idempotency_key(&keys) {
            Ok(key) => key,
            Err(answer) => return Ok(Admission::for_target(answer, &target, None)),
        };
        let fingerprint =
            public_http::operation_fingerprint(&format!(r#"{{"instance":{}}}"#, target.id), body);
        if let Some(answer) = public_http::replay(KIND, key, &fingerprint, request).await? {
            return Ok(Admission::for_target(answer, &target, None));
        }
        Some((key, fingerprint))
    };
    let replace = match super::admission::environment_import_fields(body) {
        Ok(fields) => fields
            .get("replace")
            .and_then(Value::as_bool)
            .unwrap_or_default(),
        Err((field, message)) => {
            return Ok(Admission::for_target(
                error(
                    StatusCode::UNPROCESSABLE_ENTITY,
                    "validation.failed",
                    "The request data is invalid.",
                    json!({field: [message]}),
                ),
                &target,
                None,
            ));
        }
    };

    let signed_available = !replace
        && std::env::var_os("ORBIT_RUST_ENGINE_SOCKET").is_some_and(|path| !path.is_empty())
        && super::admission::environment_import_available(target.node)
            .await
            .unwrap_or(false);
    let mut tx = db.begin().await?;
    engine::claim(&mut tx, 0).await?;
    if let Some((key, fingerprint)) = &keyed
        && let Some(answer) = public_http::replay(KIND, key, fingerprint, request).await?
    {
        return Ok(Admission::for_target(answer, &target, None));
    }
    let mut input = match capture(&mut tx, target.id, target.node, replace).await? {
        Ok(input) => input,
        Err(answer) => return Ok(Admission::for_target(answer, &target, None)),
    };
    let deprecated = tx
        .query(
            "select exists(select 1 from deprecated_operation_versions where kind=? and version=1)",
        )
        .bind(KIND)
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
    let signed = signed_available && eligible_for_signed(&mut tx, target.id).await?;
    if signed {
        input["node_id"] = json!(target.node);
    }
    let now = engine::now();
    let id = tx
        .query(
            "insert into operations
        (operation_version, kind, target_type, target_id, node_id, input, state, status, sequence,
        attempts, request_id, idempotency_key, idempotency_fingerprint, created_at, updated_at)
        values (1, ?, 'instance', ?, ?, ?, '[]', 'queued', 1, 0, ?, ?, ?, ?, ?) returning id",
        )
        .bind(KIND)
        .bind(target.id)
        .bind(target.node)
        .bind(crate::php_json::encode(&input))
        .bind(request)
        .bind(keyed.as_ref().map(|(key, _)| *key))
        .bind(keyed.as_ref().map(|(_, fingerprint)| fingerprint))
        .bind(&now)
        .bind(&now)
        .insert_returning_id()
        .await?
        .ok_or_else(|| engine::fail("engine.instance_plan_mismatch"))?;
    if signed {
        bind_signed(&mut tx, id).await?;
    } else {
        crate::firewall_swamp::start(
            &mut tx,
            id,
            target.node,
            Some("operation-instance-env-import"),
        )
        .await?;
    }
    crate::firewall_notices::operation(&mut tx, id, true, true).await?;
    let data = crate::operation_show::admission_data(&mut tx, id, false).await?;
    tx.commit().await?;
    Ok(Admission::for_target(
        (
            StatusCode::ACCEPTED,
            json!({"data":data,"meta":{"request_id":request}}),
            None,
        ),
        &target,
        signed.then_some(id),
    ))
}

async fn eligible_for_signed(tx: &mut AnyTransaction<'_>, instance: i64) -> laravel::Result<bool> {
    Ok(tx.query("select exists(select 1 from instances i join nodes n on i.node_id=n.id
        where i.id=? and i.source_is_laravel=0 and n.user<>'root'
        and exists(select 1 from node_roles where node_id=n.id and role='app-dev' and status='active'))")
        .bind(instance).scalar::<bool>().await?.unwrap_or_default())
}

async fn bind_signed(tx: &mut AnyTransaction<'_>, operation: i64) -> laravel::Result<()> {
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
    let state = json!({"swamp_run_id": format!("engine-{operation}"),
        "engine": {"owner": "rust", "admitted_ms": now, "start_pending": true,
            "instance_plan": "instance.env_import.host", "seal_recipient": engine::seal_recipient()?,
            "budget_seconds": seconds, "deadline_ms": now + 1000 * seconds}});
    tx.query("update operations set state=?, sequence=2 where id=?")
        .bind(crate::php_json::encode(&state))
        .bind(operation)
        .statement()
        .await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn development() -> Placement {
        Placement {
            instance_id: 7,
            node_id: 4,
            instance_status: "active".into(),
            provisioning_step: Some("active".into()),
            node_status: "active".into(),
            checkout_path: Some("/home/orbit/site".into()),
            user: Some("orbit".into()),
            production_user: None,
            production_home: None,
            release_started: None,
            release: None,
            root: Some("app/public".into()),
            laravel: Some(true),
            runtime: false,
            development: true,
            production: false,
        }
    }

    #[test]
    fn import_freezes_the_application_path_and_preserves_replace() {
        let mut placement = development();
        let intent = placement.intent(true, false).unwrap();
        assert_eq!(intent["replace"], true);
        assert_eq!(
            intent["direct_import"],
            json!({
                "node_id": 4, "base": "/home/orbit/site/app", "user": "orbit"
            })
        );
        placement.laravel = Some(false);
        assert_eq!(
            placement.intent(false, false).unwrap()["direct_import"]["base"],
            "/home/orbit/site"
        );
        placement.runtime = true;
        assert_eq!(
            placement.intent(false, false).unwrap_err().1["error"]["code"],
            "operation.kind_unavailable"
        );
    }

    #[test]
    fn production_uses_the_confirmed_release_or_the_admitted_home() {
        let mut placement = development();
        placement.production = true;
        placement.development = false;
        placement.production_home = Some("/srv/site".into());
        placement.production_user = Some("deployer".into());
        placement.checkout_path = Some("/srv/site/releases/initial".into());
        let ordinary = placement.intent(false, false).unwrap();
        assert_eq!(
            ordinary["direct_import"],
            json!({
                "node_id": 4, "base": "/srv/site", "user": "deployer"
            })
        );
        placement.release_started = Some("2026-12-03 15:00:00".into());
        let unavailable = placement.intent(false, false).unwrap_err();
        assert_eq!(
            unavailable.1["error"]["code"],
            "deployment.selection_unconfirmed"
        );
        placement.release = Some(r#"{"live":"aaaabbbbccccddddeeeeffff0000111122223333"}"#.into());
        let serving = placement.intent(true, false).unwrap();
        assert_eq!(
            serving["production_control"]["name"],
            "instance-7-aaaabbbbcccc"
        );
        assert_eq!(
            serving["direct_import"],
            json!({
                "node_id": 4, "base": "/srv/workspace/current/app", "user": "orbit"
            })
        );
        assert!(placement.intent(false, true).is_err());
    }
}
