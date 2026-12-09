use axum::{Json, extract::Path, response::Response};
use laravel::{container::Inject, db::Connection};
use orbit_extension::{
    Host, HostResult, InstanceFacts, Refusal, RestrictedProxy, RouteCreate, RoutePublication,
    RouteTarget,
};
use serde::Serialize;

use crate::{
    SLUG, STACK_LOCK,
    plausible::Plausible,
    stack,
    store::{self, Stack, Tracking},
};

const EVENT_PATH: &str = "/api/event";
const SCRIPT_PATH: &str = "/js/script.js";

#[derive(Serialize)]
pub(super) struct ResponseBody {
    data: Status,
}

#[derive(Serialize)]
struct Status {
    instance_id: i64,
    enabled: bool,
    domain: Option<String>,
    dashboard_url: Option<String>,
    hosts: Vec<TrackingHost>,
    snippet: Option<String>,
}

#[derive(Serialize)]
struct TrackingHost {
    domain: String,
    route_id: i64,
    node: String,
    publication: String,
    status: String,
    script_url: String,
    event_url: String,
}

pub(super) async fn show(
    host: Inject<dyn Host>,
    Path(id): Path<i64>,
) -> HostResult<Json<ResponseBody>> {
    let instance = instance(&*host, id).await?;
    let db = host.database()?;
    let mut status = Status {
        instance_id: id,
        enabled: false,
        domain: instance.domain,
        dashboard_url: None,
        hosts: Vec::new(),
        snippet: None,
    };
    if let Some(tracking) = store::tracking(&db, id).await? {
        status.domain = Some(tracking.domain.clone());
        if let Some(placement) = store::stack(&db).await? {
            status.dashboard_url =
                Some(format!("https://{}/{}", placement.domain, tracking.domain));
        }
        if let Some(route) = host.route(&tracking.host).await?
            && route.restricted_proxy.is_some()
        {
            let script_url = format!("https://{}{SCRIPT_PATH}", route.domain);
            let event_url = format!("https://{}{EVENT_PATH}", route.domain);
            status.enabled = enabled(&tracking, &route);
            if status.enabled {
                status.snippet = Some(format!(
                    "<script defer data-domain=\"{}\" data-api=\"{event_url}\" src=\"{script_url}\"></script>",
                    tracking.domain
                ));
            }
            status.hosts.push(TrackingHost {
                domain: route.domain,
                route_id: route.id,
                node: route.node,
                publication: route.publication,
                status: route.status,
                script_url,
                event_url,
            });
        }
    }
    Ok(Json(ResponseBody { data: status }))
}

pub(super) async fn enable(host: Inject<dyn Host>, Path(id): Path<i64>) -> HostResult<Response> {
    let lock = host.try_lock(SLUG, STACK_LOCK)?;
    let instance_lock = host.try_lock(SLUG, &instance_lock_key(id))?;
    let instance = instance(&*host, id).await?;
    if !instance.production {
        return Err(Refusal::conflict(
            "analytics.production_required",
            "Only production Instances can enable tracking.",
        ));
    }
    let domain_required = || {
        Refusal::conflict(
            "analytics.domain_required",
            "Tracking requires an active production Instance Route.",
        )
    };
    let domain = instance
        .domain
        .filter(|_| instance.status == "active")
        .ok_or_else(domain_required)?;
    let source = host
        .route(&domain)
        .await?
        .filter(|route| route.instance_id == Some(id) && route.status == "active")
        .ok_or_else(domain_required)?;
    let tracking_host = format!("analytics.{domain}");
    if tracking_host.len() > 253 || tracking_host.starts_with("analytics.*.") {
        return Err(Refusal::conflict(
            "analytics.domain_invalid",
            "The Instance domain must allow a tracking hostname prefixed with analytics.",
        ));
    }
    let db = host.database()?;
    let binding = store::tracking(&db, id).await?;
    if binding
        .as_ref()
        .is_some_and(|tracking| tracking.domain != domain)
    {
        return Err(Refusal::conflict(
            "analytics.domain_changed",
            "Disable tracking before selecting a different Instance domain.",
        ));
    }
    let current = host.route(&tracking_host).await?;
    if current
        .as_ref()
        .is_some_and(|route| binding.is_none() || route.restricted_proxy.is_none())
    {
        return Err(Refusal::conflict(
            "analytics.host_taken",
            "The tracking hostname already has a Route.",
        ));
    }
    let (placement, plausible) = connect(&*host, &db).await?;
    let publication = if source.publication == "public" {
        RoutePublication::Public
    } else {
        RoutePublication::Private
    };
    let policy = RestrictedProxy::new(vec!["/js/*".into(), EVENT_PATH.into()], placement.domain);
    let request = RouteCreate {
        domain: tracking_host,
        publication,
        target: RouteTarget::RestrictedProxy {
            node: source.node,
            upstream: format!("https://{}", plausible.destination),
            policy,
        },
    };
    let job_host = host.clone();
    host.start_operation(
        "instance_analytics.enable",
        lock,
        Box::pin(async move {
            let _instance_lock = instance_lock;
            provision(&db, id, domain, &request.domain, binding, &plausible).await?;
            if current.is_some_and(|route| route.status == "active") {
                return Ok(());
            }
            let (_, operation) = job_host.route_create(request).await?;
            stack::settled(&*job_host, operation).await
        }),
    )
    .await
}

async fn provision(
    db: &Connection,
    id: i64,
    domain: String,
    tracking_host: &str,
    binding: Option<Tracking>,
    plausible: &Plausible,
) -> HostResult<()> {
    match binding {
        Some(binding) if binding.provisioned => return Ok(()),
        // Reconcile an earlier attempt whose response or database commit did not reach us.
        Some(_) if plausible.exists(&domain).await? => {
            return store::mark_provisioned(db, id).await;
        }
        Some(_) => (),
        None => {
            if plausible.exists(&domain).await? {
                return Err(Refusal::conflict(
                    "analytics.site_taken",
                    "A Plausible site already uses the Instance domain.",
                ));
            }
            let binding = Tracking {
                domain: domain.clone(),
                host: tracking_host.into(),
                provisioned: false,
            };
            store::begin_tracking(db, id, &binding).await?;
        }
    }
    let status = plausible.create(&domain).await?;
    if status.is_success() {
        return store::mark_provisioned(db, id).await;
    }
    // A definite refusal did not create a site. A transport or server failure may have done so.
    if status.is_client_error() {
        store::remove_tracking(db, id).await?;
    }
    Err(crate::plausible::rejected(status))
}

pub(super) async fn disable(host: Inject<dyn Host>, Path(id): Path<i64>) -> HostResult<Response> {
    let lock = host.try_lock(SLUG, STACK_LOCK)?;
    let instance_lock = host.try_lock(SLUG, &instance_lock_key(id))?;
    instance(&*host, id).await?;
    let db = host.database()?;
    let job_host = host.clone();
    host.start_operation(
        "instance_analytics.disable",
        lock,
        Box::pin(async move {
            let _instance_lock = instance_lock;
            remove(&*job_host, &db, id).await
        }),
    )
    .await
}

pub(super) async fn teardown(id: i64) -> HostResult<()> {
    let host = laravel::resolve::<dyn Host>()
        .await
        .map_err(|_| store::storage_error())?;
    let _lock = host.lock(SLUG, &instance_lock_key(id)).await?;
    remove(&*host, &host.database()?, id).await
}

async fn remove(host: &dyn Host, db: &Connection, id: i64) -> HostResult<()> {
    let Some(tracking) = store::tracking(db, id).await? else {
        return Ok(());
    };
    if let Some(route) = host.route(&tracking.host).await?
        && route.restricted_proxy.is_some()
    {
        stack::settled(host, host.route_destroy(route.id).await?).await?;
    }
    let (_, plausible) = connect(host, db).await?;
    plausible.remove(&tracking.domain).await?;
    store::remove_tracking(db, id).await
}

fn instance_lock_key(id: i64) -> String {
    format!("instance:{id}")
}

pub(super) async fn instance(host: &dyn Host, id: i64) -> HostResult<InstanceFacts> {
    host.instance(id)
        .await?
        .ok_or_else(|| Refusal::new(404, "not_found", format!("Instance {id} not found.")))
}

pub(super) fn enabled(tracking: &Tracking, route: &orbit_extension::RouteFacts) -> bool {
    tracking.provisioned && route.status == "active" && route.restricted_proxy.is_some()
}

async fn connect(host: &dyn Host, db: &Connection) -> HostResult<(Stack, Plausible)> {
    let placement = store::stack(db).await?.ok_or_else(|| {
        Refusal::conflict(
            "analytics.assignment_missing",
            "Deploy Analytics before managing Instance tracking.",
        )
    })?;
    if stack::route(host, &placement)
        .await?
        .is_none_or(|route| route.status != "active")
    {
        return Err(Refusal::conflict(
            "analytics.runtime_unavailable",
            "Publish the Plausible service Route before managing Instance tracking.",
        ));
    }
    let key = store::api_key(db).await?.ok_or_else(|| {
        Refusal::conflict(
            "analytics.credentials_missing",
            "Configure a Plausible API key with access to manage sites.",
        )
    })?;
    let plausible = Plausible::connect(host, &placement, key).await?;
    Ok((placement, plausible))
}
