use axum::{Json, body::Bytes, extract::Path, response::Response};
use laravel::{container::Inject, db::Connection};
use orbit_extension::{
    Host, HostResult, InstanceFacts, OperationOutput, Refusal, RestrictedProxy, RouteCreate,
    RouteFacts, RoutePublication, RouteTarget,
};
use serde::{Deserialize, Serialize};

use crate::{
    SLUG, STACK_LOCK, stack,
    store::{self, Tracking},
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
    dns: Cname,
}

#[derive(Serialize)]
struct Cname {
    #[serde(rename = "type")]
    record_type: &'static str,
    name: String,
    value: String,
}

#[derive(Serialize)]
struct Installation {
    dns: Cname,
    snippet: String,
}

impl Installation {
    fn new(domain: &str, host: &str) -> Self {
        Self {
            dns: Cname {
                record_type: "CNAME",
                name: host.into(),
                value: domain.into(),
            },
            snippet: format!(
                "<script defer data-domain=\"{domain}\" data-api=\"https://{host}{EVENT_PATH}\" src=\"https://{host}{SCRIPT_PATH}\"></script>"
            ),
        }
    }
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
            let installation = Installation::new(&tracking.domain, &route.domain);
            status.enabled = enabled(&route);
            if status.enabled {
                status.snippet = Some(installation.snippet);
            }
            status.hosts.push(TrackingHost {
                domain: route.domain,
                route_id: route.id,
                node: route.node,
                publication: route.publication,
                status: route.status,
                script_url,
                event_url,
                dns: installation.dns,
            });
        }
    }
    Ok(Json(ResponseBody { data: status }))
}

#[derive(Deserialize, Default)]
#[serde(deny_unknown_fields)]
struct Enable {
    domain: Option<String>,
}

impl Enable {
    fn parse(body: &[u8]) -> HostResult<Self> {
        if body.iter().all(u8::is_ascii_whitespace) {
            return Ok(Self::default());
        }
        let mut input: Self = serde_json::from_slice(body).map_err(|_| {
            Refusal::new(
                422,
                "validation.failed",
                "Send no body, or a JSON object with an optional domain.",
            )
        })?;
        if let Some(domain) = &mut input.domain {
            *domain = domain.trim().to_ascii_lowercase();
            if domain.is_empty() || domain.len() > 253 {
                return Err(Refusal::new(
                    422,
                    "validation.failed",
                    "Provide domain as a Route hostname.",
                ));
            }
        }
        Ok(input)
    }
}

/// Picks the Route whose visitors are tracked: a public custom proxy Route on ingress in front of the
/// Instance, or the Instance's own Route. A named domain, then a stored binding, selects explicitly.
async fn source(
    host: &dyn Host,
    instance: &InstanceFacts,
    selected: Option<&str>,
) -> HostResult<RouteFacts> {
    let domain_required = || {
        Refusal::conflict(
            "analytics.domain_required",
            "Tracking requires an active production Instance Route.",
        )
    };
    if instance.status != "active" {
        return Err(domain_required());
    }
    let direct = match &instance.domain {
        Some(domain) => host
            .route(domain)
            .await?
            .filter(|route| route.instance_id == Some(instance.id) && route.status == "active"),
        None => None,
    };
    let mut fronts = host.instance_public_proxies(instance.id).await?;
    if let Some(selected) = selected {
        return direct
            .into_iter()
            .chain(fronts)
            .find(|route| route.domain == selected)
            .ok_or_else(|| {
                Refusal::conflict(
                    "analytics.source_unavailable",
                    format!(
                        "{selected} is neither the Instance Route nor an active public Route in front of it."
                    ),
                )
            });
    }
    match fronts.len() {
        0 => direct.ok_or_else(domain_required),
        1 => Ok(fronts.remove(0)),
        _ => Err(Refusal::conflict(
            "analytics.source_ambiguous",
            format!(
                "Several public Routes serve this Instance ({}). Name the tracked domain.",
                fronts
                    .iter()
                    .map(|route| route.domain.as_str())
                    .collect::<Vec<_>>()
                    .join(", ")
            ),
        )),
    }
}

pub(super) async fn enable(
    host: Inject<dyn Host>,
    Path(id): Path<i64>,
    body: Bytes,
) -> HostResult<Response> {
    let input = Enable::parse(&body)?;
    let lock = host.try_lock(SLUG, STACK_LOCK)?;
    let instance_lock = host.try_lock(SLUG, &instance_lock_key(id))?;
    let instance = instance(&*host, id).await?;
    if !instance.production {
        return Err(Refusal::conflict(
            "analytics.production_required",
            "Only production Instances can enable tracking.",
        ));
    }
    let db = host.database()?;
    let binding = store::tracking(&db, id).await?;
    if let (Some(tracking), Some(requested)) = (&binding, &input.domain)
        && &tracking.domain != requested
    {
        return Err(Refusal::conflict(
            "analytics.domain_changed",
            "Disable tracking before selecting a different Instance domain.",
        ));
    }
    let selected = input
        .domain
        .as_deref()
        .or(binding.as_ref().map(|tracking| tracking.domain.as_str()));
    let source = source(&*host, &instance, selected).await?;
    let domain = source.domain.clone();
    let tracking_host = format!("analytics.{domain}");
    if tracking_host.len() > 253 || tracking_host.starts_with("analytics.*.") {
        return Err(Refusal::conflict(
            "analytics.domain_invalid",
            "The Instance domain must allow a tracking hostname prefixed with analytics.",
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
    let placement = store::stack(&db).await?.ok_or_else(|| {
        Refusal::conflict(
            "analytics.assignment_missing",
            "Deploy Analytics before managing Instance tracking.",
        )
    })?;
    if stack::route(&*host, &placement)
        .await?
        .is_none_or(|route| route.status != "active")
    {
        return Err(Refusal::conflict(
            "analytics.runtime_unavailable",
            "Publish the Plausible service Route before managing Instance tracking.",
        ));
    }
    let destination = host.private_route_tls(&placement.node).await?.destination;
    let publication = if source.publication == "public" {
        RoutePublication::Public
    } else {
        RoutePublication::Private
    };
    let output = OperationOutput::new(Installation::new(&domain, &tracking_host))?;
    let tracking = Tracking {
        domain,
        host: tracking_host.clone(),
    };
    let policy = RestrictedProxy::new(vec!["/js/*".into(), EVENT_PATH.into()], placement.domain);
    let request = RouteCreate {
        domain: tracking_host,
        publication,
        target: RouteTarget::RestrictedProxy {
            node: source.node,
            upstream: format!("https://{destination}"),
            policy,
        },
    };
    let job_host = host.clone();
    host.start_operation_with_output(
        "instance_analytics.enable",
        lock,
        Box::pin(async move {
            let _instance_lock = instance_lock;
            if binding.is_none() {
                store::record_tracking(&db, id, &tracking).await?;
            }
            if current.is_none_or(|route| route.status != "active") {
                let (_, operation) = job_host.route_create(request).await?;
                stack::settled(&*job_host, operation).await?;
            }
            Ok(output)
        }),
    )
    .await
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
            withdraw(&*job_host, &db, id).await
        }),
    )
    .await
}

pub(super) async fn teardown(id: i64) -> HostResult<()> {
    let host = laravel::resolve::<dyn Host>()
        .await
        .map_err(|_| store::storage_error())?;
    let _lock = host.lock(SLUG, &instance_lock_key(id)).await?;
    withdraw(&*host, &host.database()?, id).await
}

async fn withdraw(host: &dyn Host, db: &Connection, id: i64) -> HostResult<()> {
    let Some(tracking) = store::tracking(db, id).await? else {
        return Ok(());
    };
    if let Some(route) = host.route(&tracking.host).await?
        && route.restricted_proxy.is_some()
    {
        stack::settled(host, host.route_destroy(route.id).await?).await?;
    }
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

pub(super) fn enabled(route: &RouteFacts) -> bool {
    route.status == "active" && route.restricted_proxy.is_some()
}
