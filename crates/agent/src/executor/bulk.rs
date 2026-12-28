//! This node's part of a transfer over the bulk lane ([`orbit_agent::lane`]): the Hub's public key it pins, and
//! `bulk.offer`, `bulk.fetch` and `bulk.release`. The node serves an artifact it staged to the one node the Hub's ticket
//! names, or reads one as that node and holds it for the order that uses it. While an artifact is offered, the firewall
//! admits that node's addresses to the bulk port. The offer is stored beside the artifact, so a restarted agent goes on
//! with it.
//!
//! `node.converge` and `role.add` carry the key ([`HubKey`]). A node without one takes no ticket, so the Hub sends it none
//! of these orders until it reports the key it pinned.

use std::net::Ipv4Addr;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use orbit_agent::lane::{HubKey, Lane, mismatch};
use orbit_bulk::Error;
use orbit_bulk::staging::Stored;
use orbit_firewall::policy::LanPeerPort;
use orbit_proto::ActionError;
use orbit_proto::bulk::{
    Fetch, HUB_KEY_PARAM, HUB_KEY_VAR, Offer, PEER_PATH, Release, parse_hub_key,
};
use serde::de::DeserializeOwned;
use serde_json::{Value, json};

use super::{Context, firewall, role::parse_env_file, roles::Settings};

/// In a staged artifact's folder: its [`Offer`].
const OFFER: &str = "offer.json";
/// The longest one fetch may take.
const FETCH: Duration = Duration::from_secs(3600);
/// How long this node waits before it opens its bulk port again.
const REOPEN: Duration = Duration::from_secs(60);

/// This node's end of the bulk lane.
pub(super) fn lane(ctx: &Context) -> Result<&Arc<Lane>, String> {
    ctx.lane
        .as_ref()
        .ok_or_else(|| "the bulk lane is not available on this agent".to_owned())
}

/// The lane's error as an order answers it. No path reached the other end within two minutes when it has no code.
pub(super) fn error(error: &Error) -> ActionError {
    let code = match error {
        Error::Refused { code, .. } => code,
        Error::Transport(_) => "bulk.connection_failed",
        Error::Local(_) => "bulk.local_file",
    };
    ActionError::from_parts(error.to_string(), Some(code.to_owned()), None)
}

/// Refuses to start an export for the lane that its destination could not read ([`PEER_PATH`]). An export that runs or
/// ended under the order's id never gets here: that order or the journal answers.
///
/// # Errors
/// `bulk.no_path`, before anything stops.
pub(super) fn require_path(params: &Value) -> Result<(), ActionError> {
    if params[PEER_PATH] == json!(false) {
        return Err(ActionError::coded(
            "bulk.no_path",
            "the destination has no private address of this node to read the export from",
        ));
    }
    Ok(())
}

/// Reads the params of a bulk order. They hold a ticket, so the refusal quotes nothing of them.
fn read<T: DeserializeOwned>(params: &Value, order: &str) -> Result<T, ActionError> {
    T::deserialize(params).map_err(|_| format!("the params are none of a {order} order").into())
}

/// `lan_peers.json`'s entries of the addresses an offer of `artifact` admits. An artifact's name holds no colon.
fn peers_of(artifact: &str) -> String {
    format!("{}{artifact}:", firewall::BULK_LAN_PEER_PREFIX)
}

fn admit(settings: &Settings, artifact: &str, from: &[Ipv4Addr]) -> Result<(), String> {
    let port = firewall::bulk_port(settings);
    for &source in from {
        let key = format!("{}{source}", peers_of(artifact));
        firewall::set_lan_peer(settings, &key, LanPeerPort { source, port })?;
    }
    Ok(())
}

/// Removes a staged artifact, its offer and its firewall rules. Every part may be gone already.
fn drop_staged(lane: &Lane, settings: &Settings, artifact: &str) -> Result<(), Error> {
    lane.stop_offer(artifact);
    let removed = lane.staged().remove(artifact);
    firewall::remove_lan_peers_with_prefix(settings, &peers_of(artifact)).map_err(Error::Local)?;
    removed
}

/// Lets the destination of `offer` read its artifact until the ticket ends, and answers the artifact's name.
fn admit_offer(lane: &Arc<Lane>, settings: &Settings, offer: &Offer) -> Result<String, Error> {
    let ticket = lane.check_offer(&offer.ticket)?;
    let artifact = ticket.artifact_id.clone();
    admit(settings, &artifact, &offer.from).map_err(Error::Local)?;
    let ended = {
        let (lane, settings, artifact) = (Arc::clone(lane), settings.clone(), artifact.clone());
        move || {
            tracing::info!(%artifact, "a bulk ticket expired; dropping its artifact");
            if let Err(error) = drop_staged(&lane, &settings, &artifact) {
                tracing::warn!(%artifact, %error, "drop an expired artifact");
            }
        }
    };
    lane.offer(&ticket, ended);
    Ok(artifact)
}

/// Params [`Offer`].
pub fn offer(ctx: &Context, params: &Value) -> Result<Value, ActionError> {
    let offer: Offer = read(params, "bulk.offer")?;
    let lane = lane(ctx)?;
    let artifact = admit_offer(lane, &ctx.roles, &offer).map_err(|e| error(&e))?;
    let dir = lane.staged().dir(&artifact).map_err(|e| error(&e))?;
    let path = dir.join(OFFER);
    orbit_atomic_file::publish_file(&path, json!(offer).to_string().as_bytes(), 0o600)
        .map_err(|e| format!("write {}: {e}", path.display()))?;
    Ok(json!({"artifact": artifact}))
}

/// Params [`Fetch`]. An order that comes back after the agent restarted resumes at its last checkpoint; one that fails
/// leaves nothing.
pub fn fetch(ctx: &Context, params: &Value) -> Result<Value, ActionError> {
    let fetch: Fetch = read(params, "bulk.fetch")?;
    let expected = Stored {
        sha256: fetch.sha256,
        bytes: fetch.bytes,
    };
    lane(ctx)?
        .receive(&fetch.ticket, &expected, FETCH)
        .map_err(|e| error(&e))?;
    Ok(json!({"bytes": expected.bytes}))
}

/// Params [`Release`].
pub fn release(ctx: &Context, params: &Value) -> Result<Value, ActionError> {
    let release: Release = read(params, "bulk.release")?;
    let lane = lane(ctx)?;
    lane.discard(&release.artifact);
    drop_staged(lane, &ctx.roles, &release.artifact).map_err(|e| error(&e))?;
    Ok(json!({"artifact": release.artifact}))
}

/// Opens the bulk port on every address: a peer on the same LAN reads over that, and the firewall lets in only the peer
/// of an offer.
fn bind(settings: &Settings) -> std::io::Result<std::net::TcpListener> {
    let port = firewall::bulk_port(settings);
    let listener = std::net::TcpListener::bind((Ipv4Addr::UNSPECIFIED, port.get()))?;
    listener.set_nonblocking(true)?;
    Ok(listener)
}

/// Serves this node's staged artifacts for as long as the agent runs. A port that cannot open, or closes, is logged and
/// opened again: no peer reads from this node until then, and its other work goes on.
pub async fn serve(lane: Arc<Lane>, settings: Settings) {
    loop {
        let ended = match bind(&settings) {
            Ok(listener) => Arc::clone(&lane).listen(listener).await,
            Err(error) => format!("open the bulk port: {error}"),
        };
        tracing::error!(error = %ended, "no peer can read from this node; opening the bulk port again in a minute");
        tokio::time::sleep(REOPEN).await;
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
        let stored = lane.staged().dir(&artifact).ok();
        let Some(offer) = stored.and_then(|dir| read_offer(&dir.join(OFFER))) else {
            // The Hub has not offered it yet. The sweep takes it when it never does.
            continue;
        };
        match admit_offer(lane, settings, &offer) {
            Ok(_) => tracing::info!(%artifact, "offering a staged artifact again"),
            Err(error) => {
                tracing::info!(%artifact, %error, "dropping a staged artifact whose offer ended");
                if let Err(error) = drop_staged(lane, settings, &artifact) {
                    tracing::warn!(%artifact, %error, "drop a staged artifact");
                }
            }
        }
    }
}

fn read_offer(path: &Path) -> Option<Offer> {
    serde_json::from_slice(&std::fs::read(path).ok()?).ok()
}

/// Pins the Hub's public key an order that configures the node carries, in the agent's environment file and for the
/// running agent. A node that pinned one keeps it and refuses an order with another. An order without one, from a Hub
/// that has none yet, changes nothing.
pub(super) fn pin_hub_key(ctx: &Context, params: &Value) -> Result<(), ActionError> {
    let path = PathBuf::from(format!("{}/agent.env", ctx.roles.etc()));
    pin_in(&path, &ctx.hub_key, params)
}

fn pin_in(path: &Path, pinned: &HubKey, params: &Value) -> Result<(), ActionError> {
    let key = match params.get(HUB_KEY_PARAM) {
        None | Some(Value::Null) => return Ok(()),
        // Another type is as malformed as another text.
        Some(key) => key.as_str().unwrap_or_default(),
    };
    let new = pinned.pin(key, |key| {
        // The file may hold a pin this agent did not start with. It counts too.
        if holds_another(path, key)? {
            return Err(mismatch());
        }
        crate::hub_switch::persist_bootstrap_var(path, HUB_KEY_VAR, key)
            .map_err(|e| ActionError::coded("hub_key.save_failed", format_args!("{e:#}")))
    })?;
    if new {
        tracing::info!("pinned the Hub's public key");
    }
    Ok(())
}

/// Whether the environment file at `path` pins anything but `key`.
fn holds_another(path: &Path, key: &str) -> Result<bool, ActionError> {
    let text = match std::fs::read_to_string(path) {
        Ok(text) => text,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(e) => {
            return Err(ActionError::coded(
                "hub_key.save_failed",
                format_args!("read {}: {e}", path.display()),
            ));
        }
    };
    Ok(parse_env_file(&text)
        .get(HUB_KEY_VAR)
        .is_some_and(|held| !held.is_empty() && parse_hub_key(held) != parse_hub_key(key)))
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::PermissionsExt as _;

    use serde_json::json;

    use super::*;

    const ENV: &str = "ORBIT_NATS_URL=nats://10.6.0.1:4222\nORBIT_NODE=app-1\n";

    fn order(key: &str) -> Value {
        json!({"roles": [], "hub_public_key": key})
    }

    #[test]
    fn the_first_key_lands_in_the_environment_file_and_another_never_replaces_it() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("agent.env");
        std::fs::write(&path, ENV).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
        let read = || std::fs::read_to_string(&path).unwrap();
        let (one, two) = ("A".repeat(43), format!("B{}", "A".repeat(42)));
        let pinned = HubKey::default();

        // An earlier Hub sends no key; a malformed one is refused.
        pin_in(&path, &pinned, &json!({"roles": []})).unwrap();
        for bad in [
            json!({"hub_public_key": "short"}),
            json!({"hub_public_key": 7}),
        ] {
            let error = pin_in(&path, &pinned, &bad).unwrap_err();
            assert_eq!(error.code(), "hub_key.invalid");
        }
        assert_eq!((read(), pinned.get()), (ENV.to_owned(), None));

        for _ in 0..2 {
            pin_in(&path, &pinned, &order(&one)).unwrap();
            assert_eq!(read(), format!("{ENV}ORBIT_HUB_PUBLIC_KEY={one}\n"));
        }
        let mode = std::fs::metadata(&path).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);

        // The running agent refuses another key, and so does one that started before the file named the pin.
        for pinned in [pinned, HubKey::default()] {
            let error = pin_in(&path, &pinned, &order(&two)).unwrap_err();
            assert_eq!(error.code(), "hub_key.mismatch");
            assert_eq!(read(), format!("{ENV}ORBIT_HUB_PUBLIC_KEY={one}\n"));
        }
    }

    /// The Hub sends an agent these orders because it announces the lane; each is one it knows and refuses without a lane.
    #[test]
    fn the_agent_announces_the_lane_and_knows_its_orders() {
        use orbit_proto::action;

        assert!(orbit_proto::CAPABILITIES.contains(&orbit_proto::BULK_LANE_CAPABILITY));
        let ctx = crate::executor::tests::ctx();
        let ticket = "synthetic-ticket";
        for (kind, params) in [
            (action::BULK_OFFER, json!({"ticket": ticket, "from": []})),
            (
                action::BULK_FETCH,
                json!({"ticket": ticket, "sha256": "a".repeat(64), "bytes": 1}),
            ),
            (action::BULK_RELEASE, json!({"artifact": "transfer-1"})),
            // Params that do not parse are refused without a word of them.
            (
                action::BULK_OFFER,
                json!({"ticket": ticket, "from": ticket}),
            ),
            (action::BULK_FETCH, json!({"ticket": [ticket]})),
        ] {
            let request = orbit_proto::ActionRequest {
                id: uuid::Uuid::new_v4(),
                kind: kind.into(),
                params,
            };
            let result = crate::executor::dispatch(&ctx, &request);
            assert!(!result.ok, "{kind}");
            assert_ne!(result.error_code.as_deref(), Some("action.unknown"));
            assert!(!format!("{result:?}").contains(ticket), "{result:?}");
        }
    }

    /// An export its destination could not read is refused before its params are even read, so nothing stopped.
    #[test]
    fn an_export_without_a_path_never_starts() {
        use orbit_proto::action;

        let ctx = crate::executor::tests::ctx();
        for kind in [
            action::INSTANCE_TRANSFER_EXPORT,
            action::DATABASE_SERVER_TRANSFER_EXPORT,
        ] {
            for (params, no_path) in [
                (json!({"carrier": "bulk", "peer_path": false}), true),
                (json!({"carrier": "bulk"}), false),
            ] {
                let request = orbit_proto::ActionRequest {
                    id: uuid::Uuid::new_v4(),
                    kind: kind.into(),
                    params,
                };
                let result = crate::executor::dispatch(&ctx, &request);
                assert!(!result.ok, "{kind}");
                let code = result.error_code.as_deref();
                assert_eq!(code == Some("bulk.no_path"), no_path, "{kind}: {result:?}");
            }
        }
    }

    /// A staged export stays offered across a restart, which closes the bulk port to former peers first, and goes with its
    /// rules on release. What a failed or finished transfer left on a destination goes with the same order. This node's
    /// firewall was never restored, so no rule reaches the host's.
    #[test]
    fn an_offer_survives_a_restart_and_a_release_leaves_nothing() {
        use orbit_bulk::identity::Principal;
        use orbit_bulk::ticket::{Kind, Mode, Ticket};
        use orbit_proto::bulk::{SignedTicket, encode_hub_key};

        let hub = ed25519_dalek::SigningKey::from_bytes(&[4; 32]);
        let key = HubKey::new(parse_hub_key(&encode_hub_key(
            &hub.verifying_key().to_bytes(),
        )));
        let mut ctx = crate::executor::tests::ctx();
        let state = PathBuf::from(&ctx.roles.state);
        std::fs::create_dir_all(&state).unwrap();
        let lane = || {
            let silent: orbit_agent::lane::Ask =
                Box::new(|_| Box::pin(async { Err(Error::Transport("no Hub".into())) }));
            Lane::new("a", silent, key.clone(), &state)
        };
        ctx.lane = Some(lane());
        let file = state.join("export");
        std::fs::write(&file, b"export").unwrap();
        let artifact = Stored::of(&mut std::fs::File::open(&file).unwrap(), 6).unwrap();
        ctx.lane
            .as_ref()
            .unwrap()
            .stage("transfer-1", &file, &artifact)
            .unwrap();
        let now = orbit_bulk::now();
        let ticket = |expires_at| {
            let ticket = Ticket {
                v: Ticket::version(),
                ticket_id: "t".into(),
                artifact_id: "transfer-1".into(),
                kind: Kind::InstanceExport,
                mode: Mode::PeerPull,
                write_once: false,
                source: Principal::Node("a".into()),
                dest: Principal::Node("b".into()),
                sha256: Some(artifact.sha256.clone()),
                max_bytes: 6,
                issued_at: now - 10,
                expires_at,
                peer_endpoints: Vec::new(),
            };
            SignedTicket(ticket.sign(&hub))
        };
        let port = orbit_proto::firewall::BULK_PEER_PORT;
        let stored = |keys: &[&str]| {
            let peer = LanPeerPort {
                source: Ipv4Addr::new(10, 44, 0, 2),
                port,
            };
            let rules: std::collections::BTreeMap<_, _> =
                keys.iter().map(|key| (*key, peer)).collect();
            let body = serde_json::to_vec(&rules).unwrap();
            std::fs::write(state.join("lan_peers.json"), body).unwrap();
        };
        let peers = || std::fs::read_to_string(state.join("lan_peers.json")).unwrap();
        let staged = |ctx: &Context| ctx.lane.as_ref().unwrap().staged().names().unwrap();

        let answer = offer(
            &ctx,
            &json!({"ticket": ticket(now + 600), "from": ["10.44.0.2"]}),
        )
        .unwrap();
        assert_eq!(answer, json!({"artifact": "transfer-1"}));

        stored(&["bulk:former:10.44.0.2", "incus-peer:w"]);
        ctx.lane = Some(lane());
        resume(ctx.lane.as_ref().unwrap(), &ctx.roles);
        assert_eq!(staged(&ctx), ["transfer-1"]);
        assert!(!peers().contains("bulk:") && peers().contains("incus-peer:w"));

        stored(&[
            "bulk:transfer-1:10.44.0.2",
            "bulk:transfer-2:10.44.0.2",
            "incus-peer:w",
        ]);

        let received = ctx.lane.as_ref().unwrap().received().clone();
        received.incoming("transfer-1", artifact.clone()).unwrap();
        for _ in 0..2 {
            release(&ctx, &json!({"artifact": "transfer-1"})).unwrap();
            assert!(staged(&ctx).is_empty() && received.names().unwrap().is_empty());
            assert!(!peers().contains("bulk:transfer-1:"), "{}", peers());
            assert!(peers().contains("bulk:transfer-2:") && peers().contains("incus-peer:w"));
        }
        let _ = std::fs::remove_dir_all(&state);
    }

    #[test]
    fn converge_and_role_add_refuse_another_key_before_they_change_anything() {
        let mut ctx = crate::executor::tests::ctx();
        ctx.hub_key = HubKey::new(Some([0; 32]));
        let two = format!("B{}", "A".repeat(42));
        for (kind, params) in [
            ("node.converge", order(&two)),
            ("role.add", json!({"role": "hub", "hub_public_key": two})),
        ] {
            let result = crate::executor::dispatch(
                &ctx,
                &orbit_proto::ActionRequest {
                    id: uuid::Uuid::new_v4(),
                    kind: kind.into(),
                    params,
                },
            );
            assert!(!result.ok, "{kind}: {result:?}");
            assert_eq!(
                result.error_code.as_deref(),
                Some("hub_key.mismatch"),
                "{kind}"
            );
        }
        assert_eq!(ctx.hub_key.get(), Some([0; 32]));
        assert!(!Path::new(&ctx.roles.state).exists());
    }
}
