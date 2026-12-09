use axum::{Json, extract::rejection::JsonRejection, response::Response};
use laravel::container::Inject;
use orbit_extension::{Host, HostResult, Refusal};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::{
    SLUG, STACK_LOCK,
    image::{self, Version},
    stack, store,
    workload::Workload,
};

#[derive(Serialize)]
pub(super) struct CredentialsResponse {
    data: CredentialStatus,
}

#[derive(Serialize)]
struct CredentialStatus {
    configured: bool,
    driver: &'static str,
}

#[expect(
    clippy::fn_params_excessive_bools,
    reason = "The response serializes the configured flag directly."
)]
fn credential_status(configured: bool) -> Json<CredentialsResponse> {
    Json(CredentialsResponse {
        data: CredentialStatus {
            configured,
            driver: "plausible_ce",
        },
    })
}

pub(super) async fn credentials(host: Inject<dyn Host>) -> HostResult<Json<CredentialsResponse>> {
    Ok(credential_status(
        store::credentials_configured(&host.database()?).await?,
    ))
}

#[derive(Deserialize)]
pub(super) struct SetCredentials {
    api_key: String,
}

pub(super) async fn set_credentials(
    host: Inject<dyn Host>,
    input: Result<Json<SetCredentials>, JsonRejection>,
) -> HostResult<Json<CredentialsResponse>> {
    let Json(input) = input
        .ok()
        .filter(|input| {
            (8..=512).contains(&input.api_key.chars().count())
                && !input.api_key.trim().is_empty()
                && !input.api_key.contains(['\r', '\n', '\0'])
        })
        .ok_or_else(|| {
            Refusal::new(
                422,
                "validation.failed",
                "Provide a Plausible API key of 8 to 512 characters.",
            )
        })?;
    store::set_credentials(&host.database()?, input.api_key).await?;
    Ok(credential_status(true))
}

pub(super) async fn unset_credentials(
    host: Inject<dyn Host>,
) -> HostResult<Json<CredentialsResponse>> {
    store::unset_credentials(&host.database()?).await?;
    Ok(credential_status(false))
}

#[derive(Deserialize)]
pub(super) struct Enable {
    node: String,
}

pub(super) async fn enable(
    host: Inject<dyn Host>,
    input: Result<Json<Enable>, JsonRejection>,
) -> HostResult<Response> {
    let Json(input) = input
        .ok()
        .filter(|input| !input.node.trim().is_empty())
        .ok_or_else(|| Refusal::new(422, "validation.failed", "Provide a node name."))?;
    let lock = host.try_lock(SLUG, STACK_LOCK)?;
    let db = host.database()?;
    let placement = match store::stack(&db).await? {
        Some(placement) if placement.node == input.node => placement,
        Some(_) => {
            return Err(Refusal::conflict(
                "analytics.node_changed",
                "Run analytics:disable before selecting another node.",
            ));
        }
        None => store::Stack {
            node: input.node,
            domain: format!("{SLUG}.{}", host.domain_suffix()),
            deployment: Uuid::new_v4().simple().to_string(),
            route_id: None,
        },
    };
    stack::require_node(&*host, &placement.node).await?;
    stack::route(&*host, &placement).await?;
    let job_host = host.clone();
    host.start_operation(
        "analytics.enable",
        lock,
        Box::pin(async move { stack::enable(&*job_host, &db, placement).await }),
    )
    .await
}

pub(super) async fn disable(host: Inject<dyn Host>) -> HostResult<Response> {
    let lock = host.try_lock(SLUG, STACK_LOCK)?;
    let db = host.database()?;
    let job_host = host.clone();
    host.start_operation(
        "analytics.disable",
        lock,
        Box::pin(async move { stack::disable(&*job_host, &db).await }),
    )
    .await
}

#[derive(Deserialize)]
pub(super) struct Update {
    version: String,
}

pub(super) async fn update(
    host: Inject<dyn Host>,
    input: Result<Json<Update>, JsonRejection>,
) -> HostResult<Response> {
    let version: Version = input
        .ok()
        .and_then(|Json(input)| input.version.parse().ok())
        .ok_or_else(|| {
            Refusal::new(
                422,
                "validation.failed",
                "Provide a Plausible version in X.Y.Z format.",
            )
        })?;
    let lock = host.try_lock(SLUG, STACK_LOCK)?;
    let db = host.database()?;
    let placement = store::stack(&db).await?.ok_or_else(|| {
        Refusal::conflict(
            "analytics.assignment_missing",
            "Deploy Analytics before updating Plausible.",
        )
    })?;
    stack::require_node(&*host, &placement.node).await?;
    let process = host
        .process(&placement.node, &Workload::Plausible.name(&placement))
        .await?
        .filter(Workload::running)
        .ok_or_else(|| {
            Refusal::conflict(
                "analytics.runtime_unavailable",
                "Start Plausible before updating it.",
            )
        })?;
    let runtime = store::runtime(&db, &placement.node)
        .await?
        .ok_or_else(store::storage_error)?;
    if version < runtime.version {
        return Err(Refusal::new(
            422,
            "analytics.version_downgrade",
            format!(
                "Plausible {version} is older than the pinned {}.",
                runtime.version
            ),
        ));
    }
    let image = if version == runtime.version {
        runtime.image
    } else {
        image::resolve(version).await?
    };
    let job_host = host.clone();
    host.start_operation(
        "analytics.update",
        lock,
        Box::pin(async move {
            stack::update(&*job_host, &db, &placement.node, process.id, version, image).await
        }),
    )
    .await
}
