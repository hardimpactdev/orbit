//! The `ingress` playbook. The target gets its way to the upstreams and its web ports open, publishes the moving public
//! Routes and watches their DNS before the cutover moves the Routes to it; after the cutover the target drops its marks
//! and the source withdraws the moved sites while its role is still active, so a failed withdrawal leaves a removable
//! source.

use chrono::{DateTime, Utc};
use futures::future::BoxFuture;
use orbit_hub_core::firewall::paths;
use orbit_proto::action;
use serde_json::{Map, Value, json};

use super::{Admission, Movement, Playbook, busy};
use crate::{
    api::{ApiError, ApiResult, routes as route_api},
    db::{self, routes},
    operations::{
        JobError, JobResult, current_operation, db_err, load_step, record_step, send_step,
    },
};

/// Recorded before the target first publishes the moving sites: a rollback then unpublishes them.
const PUBLISHING: &str = "target.publishing";
/// Recorded once the source withdrew the moved sites.
const WITHDRAWN: &str = "source.withdrawn";

pub(super) struct Ingress;

impl Playbook for Ingress {
    fn role(&self) -> &'static str {
        "ingress"
    }

    /// Refuses the serving Hub as the target; records the source's public Routes as `route_ids`.
    fn admit<'a>(
        &'a self,
        admission: Admission<'a>,
    ) -> BoxFuture<'a, ApiResult<Map<String, Value>>> {
        Box::pin(async move {
            if admission.state.serving_node.as_deref() == Some(admission.target.name.as_str()) {
                return Err(ApiError::new(
                    axum::http::StatusCode::UNPROCESSABLE_ENTITY,
                    "node.role_conflict",
                    "The serving Hub cannot take the ingress role.",
                ));
            }
            let route_ids = moving_routes(admission.source, admission.target).await?;
            Ok(Map::from_iter([("route_ids".into(), json!(route_ids))]))
        })
    }

    /// `role.add` already makes the target a way in, and it stays one through the switch of the visitors. That order brings its firewall,
    /// so what it lets through is checked after it ([`Self::transfer`]).
    fn open<'a>(
        &'a self,
        m: &'a Movement,
    ) -> BoxFuture<'a, Result<Option<paths::Admission>, JobError>> {
        Box::pin(async move {
            let routes = moving(m, &m.from).await?;
            let turn = paths::before_moving_routes(&m.state, &m.from, &m.to, &routes);
            Ok(Some(turn.await?))
        })
    }

    /// `role.add` brings the target its firewall as an ingress node. A strict target that refuses it opens no web port.
    fn install<'a>(&'a self, m: &'a Movement) -> BoxFuture<'a, JobResult> {
        Box::pin(async move {
            match m.add_role().await {
                Ok(installed) => Ok(installed),
                Err(error) => Err(paths::refused_beside(&m.to, error).await?),
            }
        })
    }

    fn transfer<'a>(&'a self, m: &'a Movement) -> BoxFuture<'a, JobResult> {
        Box::pin(async move {
            let routes = moving(m, &m.from).await?;
            let staged = routes.as_slice();
            let _held = paths::unlocked(&m.state, move || async move {
                // A previously computed full projection must reach Caddy before we stage new sites.
                let send = route_api::claim_send(&m.state, &m.to).await?;
                // The target is about to be the way in, also when its first Route comes later.
                let opened = paths::open_moving_routes(&m.state, &m.from, &m.to, staged);
                Ok((send, opened.await?))
            })
            .await?;
            if routes.is_empty() {
                return Ok(Value::Null);
            }
            let (sites, _) = sites(m, &m.from).await?;
            let check = current_operation().ok_or("ingress relocation has no Operation")?;
            record_step(PUBLISHING, &json!({})).await?;
            send_step(
                &m.state,
                &m.to,
                action::ROUTE_CADDY_CHANGE,
                "publish",
                json!({"sites": sites, "remove": [], "check": check}),
            )
            .await?;
            Ok(Value::Null)
        })
    }

    fn verify<'a>(&'a self, m: &'a Movement) -> BoxFuture<'a, JobResult> {
        Box::pin(async move {
            if m.route_ids.is_empty() {
                return Ok(Value::Null);
            }
            let (_, names) = sites(m, &m.from).await?;
            let check = current_operation().ok_or("ingress relocation has no Operation")?;
            send_step(
                &m.state,
                &m.to,
                action::ROUTE_INGRESS_WATCH,
                "watch",
                json!(orbit_proto::ingress::Watch { names, check }),
            )
            .await
        })
    }

    fn cutover<'a>(
        &'a self,
        m: &'a Movement,
        now: DateTime<Utc>,
    ) -> BoxFuture<'a, laravel::Result<()>> {
        Box::pin(async move {
            for &id in &m.route_ids {
                routes::move_to(id, &m.to, now).await?;
            }
            Ok(())
        })
    }

    fn fence<'a>(&'a self, m: &'a Movement) -> BoxFuture<'a, Result<(), JobError>> {
        Box::pin(async move {
            if m.route_ids.is_empty() || load_step(WITHDRAWN).await?.is_some() {
                return Ok(());
            }
            let (sites, _) = sites(m, &m.to).await?;
            send_step(
                &m.state,
                &m.to,
                action::ROUTE_CADDY_CHANGE,
                "unmark-target",
                json!({"sites": sites, "remove": []}),
            )
            .await?;
            withdraw(m, &m.from, "unpublish-source").await?;
            record_step(WITHDRAWN, &json!({})).await?;
            Ok(())
        })
    }

    fn rollback<'a>(&'a self, m: &'a Movement) -> BoxFuture<'a, Result<(), JobError>> {
        Box::pin(async move {
            if !m.route_ids.is_empty() && load_step(PUBLISHING).await?.is_some() {
                withdraw(m, &m.to, "unpublish-target").await?;
            }
            Ok(())
        })
    }
}

/// Removes the moving sites from `node`'s Caddy.
async fn withdraw(m: &Movement, node: &str, step: &str) -> JobResult {
    send_step(
        &m.state,
        node,
        action::ROUTE_CADDY_CHANGE,
        step,
        json!({"sites": [], "remove": m.route_ids}),
    )
    .await
}

/// The moving Routes, each still an active upstream-only public Route on `owner`.
async fn moving(m: &Movement, owner: &str) -> Result<Vec<routes::Route>, JobError> {
    let mut moving = Vec::with_capacity(m.route_ids.len());
    for &id in &m.route_ids {
        let route = routes::get(id)
            .await
            .map_err(db_err)?
            .filter(|r| {
                r.node == owner
                    && r.status == "active"
                    && r.publication == "public"
                    && r.instance_id.is_none()
                    && r.upstream.is_some()
            })
            .ok_or_else(|| format!("public Route {id} changed during relocation"))?;
        moving.push(route);
    }
    Ok(moving)
}

/// The Caddy sites and domains of the [`moving`] Routes.
async fn sites(m: &Movement, owner: &str) -> Result<(Vec<Value>, Vec<String>), JobError> {
    let (mut sites, mut names) = (Vec::new(), Vec::new());
    for route in moving(m, owner).await? {
        sites.extend(route_api::site(&route, None)?);
        names.push(route.domain);
    }
    Ok((sites, names))
}

/// The source's public Routes that move with the role. Refuses a source that would keep other Routes without another
/// Caddy role, a public Route that cannot proxy from the target, and a target already serving a public Route.
async fn moving_routes(source: &db::Node, target: &db::Node) -> ApiResult<Vec<i64>> {
    if let Some(refusal) = db::node_removal::role_refusal(&source.name, "ingress").await?
        && refusal.code == "node.has_cluster"
    {
        return Err(ApiError::conflict(refusal.code, refusal.message));
    }
    if routes::public_operation_running(&source.name).await? {
        return Err(busy());
    }
    if routes::serves_public_route(&target.name).await? {
        return Err(ApiError::validation(
            "role",
            "The ingress destination cannot serve a public Route or run its target Instance.",
        ));
    }
    let mut moving = Vec::new();
    // What the source keeps needs one of these roles there besides `ingress`.
    let mut staying: Vec<&[&str]> = Vec::new();
    for route in routes::on_node(&source.name).await? {
        if route.status == "pending" && route.publication == "public" {
            return Err(busy());
        }
        if route.status == "active" && route.publication == "public" {
            if route.instance_id.is_some()
                || !route.upstream.as_deref().is_some_and(remote_upstream)
            {
                return Err(ApiError::validation(
                    "role",
                    "An ingress Route must proxy to an upstream reachable from the destination Node.",
                ));
            }
            moving.push(route.id);
        } else if route.publication == "public" {
            staying.push(&route_api::PUBLIC_ROLES);
        } else {
            staying.push(&route_api::CADDY_ROLES);
        }
    }
    if staying.iter().any(|needed| {
        !source.roles.iter().any(|r| {
            r.status == "active" && r.role != "ingress" && needed.contains(&r.role.as_str())
        })
    }) {
        return Err(ApiError::conflict(
            "node.has_routes",
            "The source needs another active Caddy role to keep serving its other Routes.",
        ));
    }
    Ok(moving)
}

fn remote_upstream(upstream: &str) -> bool {
    let Ok(url) = reqwest::Url::parse(upstream) else {
        return false;
    };
    let Some(host) = url.host_str() else {
        return false;
    };
    let ip = host.trim_matches(['[', ']']).parse::<std::net::IpAddr>();
    if let Ok(ip) = ip {
        let ip = ip.to_canonical();
        return !ip.is_loopback() && !ip.is_unspecified() && !ip.is_multicast();
    }
    host != "localhost" && !host.ends_with(".localhost")
}
