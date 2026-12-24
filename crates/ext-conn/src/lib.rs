//! The `conn` extension: what Conn devices read from the Gateway besides held sessions.
//!
//! Profiles: a profile is a named settings document that the nodes bound to it share (Conn on the Mac, the Mini and
//! the iPhone). Its sections are versioned one by one, so devices that change different sections never conflict.
//!
//! | Command | Route | MCP tool |
//! | --- | --- | --- |
//! | `conn:me` | `GET /conn/me` | `conn-me` |
//! | `conn:me:profile` | `PUT /conn/me/profile` | `conn-me-profile` |
//! | `conn:profile:list` | `GET /conn/profiles` | `conn-profile-list` |
//! | `conn:profile:create` | `POST /conn/profiles` | `conn-profile-create` |
//! | `conn:profile:settings:show` | `GET /conn/profiles/{profile}/settings` | `conn-profile-settings-show` |
//! | `conn:profile:settings:patch` | `PATCH /conn/profiles/{profile}/settings` | `conn-profile-settings-patch` |

use axum::{Extension as RequestExtension, Json, body::Bytes, extract::Path, http::StatusCode};
use futures::future::BoxFuture;
use laravel::{container::Inject, db::Migrations};
use orbit_extension::{Api, Caller, Extension, Host, HostResult, Refusal, Registry};
use serde_json::Value;

mod legacy;
mod profiles;
mod sections;
mod store;
mod validation;

laravel::db::migrations!(fn conn_migrations = "database/migrations");

/// The extension's switch slug.
pub const SLUG: &str = "conn";

#[derive(Debug)]
struct Conn;

impl Extension for Conn {
    fn slug(&self) -> &'static str {
        SLUG
    }

    fn description(&self) -> &'static str {
        "Conn devices share their settings through profiles."
    }

    fn routes(&self, route: &mut Api<'_>) {
        route.defined(&orbit_hub_shared_operations::conn_me::OPERATION, me);
        route.put("conn:me:profile", "/conn/me/profile", bind);
        route.get("conn:profile:list", "/conn/profiles", list);
        route.post("conn:profile:create", "/conn/profiles", create);
        route.get(
            "conn:profile:settings:show",
            "/conn/profiles/{profile}/settings",
            show,
        );
        route.patch(
            "conn:profile:settings:patch",
            "/conn/profiles/{profile}/settings",
            patch,
        );
    }

    fn migrations(&self) -> Migrations {
        conn_migrations()
    }

    fn live_event_types(&self) -> orbit_extension::live::EventTypes {
        orbit_extension::live::EventTypes {
            profile: &[profiles::PROFILE_UPDATED],
            ..Default::default()
        }
    }

    fn realtime_profile<'a>(&'a self, node: &'a str) -> BoxFuture<'a, HostResult<Option<i64>>> {
        Box::pin(store::binding(node))
    }

    fn registered_panel<'a>(
        &'a self,
        node: &'a str,
        panel_id: &'a str,
    ) -> BoxFuture<'a, HostResult<Option<orbit_extension::RegisteredPanel>>> {
        Box::pin(registered_panel(node, panel_id))
    }
}

/// The Orbit panel `panel_id` in the profile `node` is bound to now. An unbound node registers no panel.
async fn registered_panel(
    node: &str,
    panel_id: &str,
) -> HostResult<Option<orbit_extension::RegisteredPanel>> {
    let Some(profile) = store::binding(node).await? else {
        return Ok(None);
    };
    Ok(store::by_id(profile)
        .await?
        .and_then(|profile| sections::registered_orbit_panel(&profile.settings, panel_id)))
}

/// Adds the conn extension to the Gateway's registry.
pub fn register(registry: &mut Registry) {
    registry.register(Conn);
}

fn json_body(body: &Bytes) -> Result<Value, Refusal> {
    serde_json::from_slice(body)
        .map_err(|_| Refusal::new(422, "validation.failed", "The request body must be JSON."))
}

fn caller_node(caller: Option<&RequestExtension<Caller>>) -> Result<&str, Refusal> {
    caller
        .and_then(|RequestExtension(caller)| caller.node())
        .ok_or_else(|| {
            Refusal::new(
                403,
                "peer.identity_unknown",
                "Active WireGuard peer identity required.",
            )
        })
}

/// The calling node and whether it holds Gateway authority.
async fn viewer<'c>(
    host: &dyn Host,
    caller: Option<&'c RequestExtension<Caller>>,
) -> Result<profiles::Viewer<'c>, Refusal> {
    let node = caller_node(caller)?;
    let admin = match caller {
        Some(RequestExtension(caller)) => host.gateway_access(caller).await?,
        None => false,
    };
    Ok(profiles::Viewer { node, admin })
}

async fn me(caller: Option<RequestExtension<Caller>>) -> Result<Json<Value>, Refusal> {
    profiles::me(caller_node(caller.as_ref())?).await.map(Json)
}

async fn bind(
    host: Inject<dyn Host>,
    caller: Option<RequestExtension<Caller>>,
    body: Bytes,
) -> Result<Json<Value>, Refusal> {
    let viewer = viewer(&*host, caller.as_ref()).await?;
    profiles::bind(&*host, viewer, &json_body(&body)?)
        .await
        .map(Json)
}

async fn list(
    host: Inject<dyn Host>,
    caller: Option<RequestExtension<Caller>>,
) -> Result<Json<Value>, Refusal> {
    let viewer = viewer(&*host, caller.as_ref()).await?;
    profiles::list(viewer).await.map(Json)
}

async fn create(
    host: Inject<dyn Host>,
    caller: Option<RequestExtension<Caller>>,
    body: Bytes,
) -> Result<(StatusCode, Json<Value>), Refusal> {
    let viewer = viewer(&*host, caller.as_ref()).await?;
    let profile = profiles::create(viewer, &json_body(&body)?).await?;
    Ok((StatusCode::CREATED, Json(profile)))
}

async fn show(
    host: Inject<dyn Host>,
    caller: Option<RequestExtension<Caller>>,
    Path(profile): Path<String>,
) -> Result<Json<Value>, Refusal> {
    let viewer = viewer(&*host, caller.as_ref()).await?;
    profiles::show(&*host, viewer, &profile).await.map(Json)
}

async fn patch(
    host: Inject<dyn Host>,
    caller: Option<RequestExtension<Caller>>,
    Path(profile): Path<String>,
    body: Bytes,
) -> Result<Json<Value>, Refusal> {
    let viewer = viewer(&*host, caller.as_ref()).await?;
    profiles::patch(&*host, viewer, &profile, &json_body(&body)?)
        .await
        .map(Json)
}
