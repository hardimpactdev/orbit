//! Publishes the GitHub App webhook as a managed public Route.

use chrono::Utc;
use orbit_hub_core::firewall::paths;
use orbit_hub_core::state::{GitHubWebhookCleanup, GitHubWebhookRoute};
use orbit_proto::action;
use serde_json::json;

use super::{
    ApiError, ApiResult, CreateBody, DestroyBody, ExtensionRoute, Route, RouteOwner,
    create_operation, db_err, destroy_operation, ensure_route_free, find,
    guard_ingress_route_addition, kind, require_active, serving_node, site,
};
use crate::{
    AppState,
    db::{self, routes as rdb},
    locks::{Key, ResourceKind},
    operations::{self, JobError, JobResult},
};

/// Creates the public, path-locked App webhook Route or reuses the active matching Route.
pub async fn ensure(
    state: &AppState,
    domain: String,
    node: String,
    hub: std::net::IpAddr,
) -> ApiResult<GitHubWebhookRoute> {
    let upstream = format!("https://{}", std::net::SocketAddr::new(hub, 443));
    let policy = orbit_proto::ingress::RestrictedProxy::new(
        vec![
            db::github::WEBHOOK_PATH.into(),
            db::github::CI_RUNNER_LEASE_PATH.into(),
        ],
        format!("hub.{}", state.domain_suffix),
    );
    if let Some(route) = rdb::by_domain(&domain).await?
        && route.github_webhook
        && route.status == "active"
    {
        ensure_route_free(state, route.id)?;
        if route.node == node
            && route.upstream.as_deref() == Some(&upstream)
            && route.restricted_proxy.as_ref() == Some(&policy)
        {
            return Ok(GitHubWebhookRoute {
                id: route.id,
                operation: None,
                previous: None,
            });
        }
        // Domain uniqueness means a change to an existing hostname republishes the same Route.
        let mut candidate = route.clone();
        candidate.node = node;
        candidate.upstream = Some(upstream);
        candidate.restricted_proxy = Some(policy);
        let operation = republish_github_webhook(state, route.clone(), candidate).await?;
        return Ok(GitHubWebhookRoute {
            id: route.id,
            operation: Some(operation),
            previous: Some(route),
        });
    }
    let (id, operation) = create_operation(
        state,
        CreateBody {
            domain,
            publication: Some("public".into()),
            instance_id: None,
            node: Some(node),
            upstream: Some(upstream),
            web_root: None,
            process_id: None,
            ingress_node_id: None,
            edge_cache: None,
            edge_cache_purge_on_deploy: None,
        },
        RouteOwner::GitHubWebhook,
        Some(policy),
    )
    .await?;
    Ok(GitHubWebhookRoute {
        id,
        operation: Some(operation),
        previous: None,
    })
}

/// Restores the published destination for an existing webhook hostname after GitHub rejects the change.
pub async fn restore(state: &AppState, previous: Route) -> ApiResult<()> {
    let current = find(&previous.id.to_string()).await?;
    let operation = republish_github_webhook(state, current, previous).await?;
    wait_github_webhook_route(state, operation).await
}

async fn republish_github_webhook(
    state: &AppState,
    previous: Route,
    candidate: Route,
) -> ApiResult<db::Operation> {
    let operation = crate::api::transaction(async || {
        let current = rdb::get(previous.id)
            .await?
            .filter(|route| route.github_webhook);
        if current.as_ref() != Some(&previous) {
            return Err(ApiError::conflict(
                "operation.target_busy",
                "The webhook Route changed.",
            ));
        }
        require_active(&previous)?;
        ensure_route_free(state, previous.id)?;
        serving_node(state, &previous.node).await?;
        let serving = serving_node(state, &candidate.node).await?;
        require_ingress(&serving)?;
        guard_ingress_route_addition(&candidate.node, "public").await?;
        operations::record(
            &candidate.node,
            kind::UPDATE,
            json!({
                "route_id": previous.id,
                "domain": previous.domain,
                "publication": "public",
                "previous": {"domain": previous.domain, "publication": "public"}
            }),
        )
        .await
        .map_err(ApiError::from)
    })
    .await?;
    operations::run(state, operation.clone(), |state| async move {
        apply_github_webhook_route(&state, &previous, &candidate).await
    });
    Ok(operation)
}

async fn apply_github_webhook_route(
    state: &AppState,
    previous: &Route,
    candidate: &Route,
) -> JobResult {
    let moved = previous.node != candidate.node;
    let candidate_site = site(candidate, None)?.ok_or("Webhook Route has no site")?;
    // A refusal leaves both nodes as they are: the previous site was never touched.
    let _held = paths::unlocked(state, move || async move {
        let nodes = [&previous.node, &candidate.node].into_iter();
        let keys = nodes.map(|node| Key::new(ResourceKind::RouteSend, node));
        let sends = state.locks.claim(keys, None).await;
        let sends = sends.map_err(|_| "Could not hold the webhook Route publishers")?;
        Ok((sends, paths::open_route(state, candidate).await?))
    })
    .await?;
    let outcome = async {
        operations::send_step(
            state,
            &candidate.node,
            action::ROUTE_CADDY_CHANGE,
            "publish-webhook",
            json!({"sites": [candidate_site], "remove": []}),
        )
        .await?;
        if moved {
            withdraw_github_webhook_site(state, previous, "withdraw-previous").await?;
        }
        db::transaction(async |_| {
            let now = Utc::now();
            let policy = candidate
                .restricted_proxy
                .as_ref()
                .ok_or_else(|| laravel::Error::msg("Missing webhook Route policy"))?;
            rdb::restrict_proxy(candidate.id, policy).await?;
            if !rdb::update(candidate, now).await? {
                return Err(laravel::Error::msg("Webhook Route domain reservation lost"));
            }
            if moved {
                rdb::move_to(candidate.id, &candidate.node, now).await?;
            }
            Ok(json!({"route_id": candidate.id}))
        })
        .await
        .map_err(|error| JobError::from(db_err(error)))
    }
    .await;
    if outcome.is_err() {
        let original = site(previous, None)?.ok_or("Previous webhook Route has no site")?;
        if operations::send_step(
            state,
            &previous.node,
            action::ROUTE_CADDY_CHANGE,
            "restore-previous",
            json!({"sites": [original], "remove": []}),
        )
        .await
        .is_err()
        {
            tracing::error!(
                route = previous.id,
                "Could not restore the previous webhook site"
            );
        }
        if moved
            && withdraw_github_webhook_site(state, candidate, "withdraw-candidate")
                .await
                .is_err()
        {
            tracing::error!(
                route = candidate.id,
                "Could not withdraw the candidate webhook site"
            );
        }
    }
    outcome
}

async fn withdraw_github_webhook_site(state: &AppState, route: &Route, step: &str) -> JobResult {
    operations::send_step(
        state,
        &route.node,
        action::ROUTE_CADDY_CHANGE,
        step,
        json!({"sites": [], "remove": [route.id]}),
    )
    .await
}

pub(super) fn require_ingress(node: &db::Node) -> ApiResult<()> {
    if node
        .roles
        .iter()
        .any(|role| role.role == "ingress" && role.status == "active")
    {
        return Ok(());
    }
    Err(ApiError::conflict(
        "github.ingress_unavailable",
        "Choose an online node with the active ingress role.",
    ))
}

/// Waits for the Caddy change and reports failure without surfacing agent diagnostics.
async fn wait_github_webhook_route(state: &AppState, operation: db::Operation) -> ApiResult<()> {
    let settled =
        operations::wait_settled(state, operation.id, std::time::Duration::from_secs(90)).await?;
    if settled.status == db::Status::Succeeded {
        return Ok(());
    }
    Err(ApiError::conflict(
        "github.webhook_route_failed",
        format!("Route Operation {} failed.", settled.id),
    ))
}

/// Removes selected GitHub App webhook Routes, including leftovers from interrupted changes.
pub async fn destroy(state: &AppState, cleanup: GitHubWebhookCleanup) -> ApiResult<()> {
    let ids = match cleanup {
        GitHubWebhookCleanup::Only(id) => vec![id],
        GitHubWebhookCleanup::Except(_) | GitHubWebhookCleanup::All => {
            rdb::github_webhook_route_ids().await?
        }
    };
    for id in ids {
        if matches!(cleanup, GitHubWebhookCleanup::Except(keep) if keep == id) {
            continue;
        }
        let Some(route) = rdb::get(id).await? else {
            continue;
        };
        if !route.github_webhook {
            return Err(ApiError::conflict(
                "route.target_conflict",
                "The Route does not belong to the GitHub App webhook.",
            ));
        }
        let operation = destroy_operation(
            state,
            &id.to_string(),
            DestroyBody { force: true },
            Some(ExtensionRoute),
        )
        .await?;
        wait_github_webhook_route(state, operation).await?;
    }
    Ok(())
}
