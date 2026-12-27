//! `bulk.offer`, `bulk.fetch` and `bulk.release`: this node serves an artifact it staged to the one node the Hub's ticket
//! names, or reads one as that node and holds it for the order that uses it. While an artifact is offered, the firewall
//! admits that node's addresses to the bulk port.
//! The offer is stored beside the artifact, so a restarted agent goes on with it.

use std::net::Ipv4Addr;
use std::num::NonZeroU16;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use orbit_agent::lane::Lane;
use orbit_bulk::Error;
use orbit_bulk::staging::Stored;
use orbit_firewall::policy::LanPeerPort;
use orbit_proto::ActionError;
use orbit_proto::bulk::{Fetch, Offer, Release};
use serde_json::{Value, json};

use super::{Context, firewall, roles::Settings};

/// In a staged artifact's folder: its [`Offer`].
const OFFER: &str = "offer.json";
/// The longest one download may take.
const FETCH: Duration = Duration::from_secs(3600);

/// This node's end of the bulk lane.
pub(super) fn lane(ctx: &Context) -> Result<&Arc<Lane>, String> {
    ctx.lane
        .as_ref()
        .ok_or_else(|| "the bulk lane is not available on this agent".to_owned())
}

pub(super) fn error(error: &Error) -> ActionError {
    let message = error.to_string();
    match error.code() {
        Some(code) => ActionError::from_parts(message, Some(code.to_owned()), None),
        None => ActionError::from(message),
    }
}

/// `firewall.json`'s LAN peer entry of one address an offer admits.
fn peer_key(artifact: &str, address: Ipv4Addr) -> String {
    format!("{}{artifact}:{address}", firewall::BULK_LAN_PEER_PREFIX)
}

fn admit(settings: &Settings, artifact: &str, from: &[Ipv4Addr]) -> Result<(), String> {
    let port = firewall::bulk_port(settings);
    for &source in from {
        let peer = LanPeerPort { source, port };
        firewall::set_lan_peer(settings, &peer_key(artifact, source), peer)?;
    }
    Ok(())
}

/// Removes an artifact, its offer and its firewall rules. Every part may be gone already.
fn drop_artifact(lane: &Lane, settings: &Settings, artifact: &str) -> Result<(), Error> {
    lane.stop_offer(artifact);
    let prefix = format!("{}{artifact}:", firewall::BULK_LAN_PEER_PREFIX);
    let closed = firewall::remove_lan_peers_with_prefix(settings, &prefix).map_err(Error::Local);
    lane.staged().remove(artifact)?;
    closed.map(drop)
}

fn serve(lane: &Arc<Lane>, settings: &Settings, offer: &Offer) -> Result<String, Error> {
    let ticket = lane.check_offer(&offer.ticket)?;
    admit(settings, &ticket.artifact_id, &offer.from).map_err(Error::Local)?;
    let ended = {
        let (lane, settings) = (Arc::clone(lane), settings.clone());
        let artifact = ticket.artifact_id.clone();
        move || {
            tracing::info!(%artifact, "a bulk ticket expired; dropping its artifact");
            if let Err(error) = drop_artifact(&lane, &settings, &artifact) {
                tracing::warn!(%artifact, %error, "drop an expired artifact");
            }
        }
    };
    lane.offer(&ticket, ended);
    Ok(ticket.artifact_id.clone())
}

/// Pins the Hub's public key an order that configures the node carries, in the agent's environment file and for the
/// running agent. A node that pinned one keeps it and refuses an order with another.
pub(super) fn pin_hub_key(ctx: &Context, params: &Value) -> Result<(), String> {
    let (Some(lane), Some(key)) = (&ctx.lane, params[orbit_proto::bulk::HUB_KEY_PARAM].as_str())
    else {
        return Ok(());
    };
    let path = std::path::PathBuf::from(format!("{}/agent.env", ctx.roles.etc()));
    let pinned = lane.hub_key().pin(key, || {
        crate::hub_switch::persist_bootstrap_var(&path, orbit_proto::bulk::HUB_KEY_VAR, key)
            .map_err(|e| format!("hub_key.save_failed: {e:#}"))
    })?;
    if pinned {
        tracing::info!("pinned the Hub's public key");
    }
    Ok(())
}

/// Params [`Offer`].
pub fn offer(ctx: &Context, params: &Value) -> Result<Value, ActionError> {
    let offer: Offer =
        serde_json::from_value(params.clone()).map_err(|e| format!("invalid bulk offer: {e}"))?;
    let lane = lane(ctx)?;
    let artifact = serve(lane, &ctx.roles, &offer).map_err(|e| error(&e))?;
    let path = lane
        .staged()
        .dir(&artifact)
        .map_err(|e| error(&e))?
        .join(OFFER);
    orbit_atomic_file::publish_file(&path, params.to_string().as_bytes(), 0o600)
        .map_err(|e| format!("write {}: {e}", path.display()))?;
    Ok(json!({"artifact": artifact}))
}

/// Params [`Fetch`]. An order that comes back after the agent restarted resumes at its last checkpoint.
pub fn fetch(ctx: &Context, params: &Value) -> Result<Value, ActionError> {
    let fetch: Fetch =
        serde_json::from_value(params.clone()).map_err(|e| format!("invalid bulk fetch: {e}"))?;
    let expected = Stored {
        sha256: fetch.sha256,
        bytes: fetch.bytes,
    };
    lane(ctx)?
        .receive(&fetch.ticket, &expected, FETCH)
        .map_err(|e| match e {
            // Every path failed for two minutes: the Hub names the failure after its own operation.
            Error::Transport(_) => {
                ActionError::from_parts(e.to_string(), Some("bulk.connection_failed".into()), None)
            }
            e => error(&e),
        })?;
    Ok(json!({"bytes": expected.bytes}))
}

/// Params [`Release`].
pub fn release(ctx: &Context, params: &Value) -> Result<Value, ActionError> {
    let release: Release =
        serde_json::from_value(params.clone()).map_err(|e| format!("invalid bulk release: {e}"))?;
    let lane = lane(ctx)?;
    drop_artifact(lane, &ctx.roles, &release.artifact).map_err(|e| error(&e))?;
    lane.discard(&release.artifact);
    Ok(json!({"artifact": release.artifact}))
}

/// Opens the bulk port, on every address: a peer on the same LAN reads over that, and the firewall lets in only the peer of an
/// offer. The agent works without it, and no peer reads from it then.
pub fn bind(settings: &Settings) -> Option<std::net::TcpListener> {
    let port: NonZeroU16 = firewall::bulk_port(settings);
    let bound = std::net::TcpListener::bind((Ipv4Addr::UNSPECIFIED, port.get()))
        .and_then(|listener| listener.set_nonblocking(true).map(|()| listener));
    match bound {
        Ok(listener) => Some(listener),
        Err(error) => {
            tracing::error!(%port, %error, "cannot open the bulk port; no peer can read from this node");
            None
        }
    }
}

/// Goes on with the offers a former run of the agent stored, and drops the expired ones with their firewall rules.
pub fn resume(lane: &Arc<Lane>, settings: &Settings) {
    if let Err(error) =
        firewall::remove_lan_peers_with_prefix(settings, firewall::BULK_LAN_PEER_PREFIX)
    {
        tracing::warn!(%error, "close the bulk port to former peers");
    }
    for artifact in lane.staged().names().unwrap_or_default() {
        let Some(offer) = lane
            .staged()
            .dir(&artifact)
            .ok()
            .and_then(|dir| read_offer(&dir.join(OFFER)))
        else {
            // The Hub has not offered it yet. The sweep takes it when it never does.
            continue;
        };
        match serve(lane, settings, &offer) {
            Ok(_) => tracing::info!(%artifact, "offering a staged artifact again"),
            Err(error) => {
                tracing::info!(%artifact, %error, "dropping a staged artifact whose offer ended");
                if let Err(error) = drop_artifact(lane, settings, &artifact) {
                    tracing::warn!(%artifact, %error, "drop a staged artifact");
                }
            }
        }
    }
}

fn read_offer(path: &Path) -> Option<Offer> {
    serde_json::from_slice(&std::fs::read(path).ok()?).ok()
}
