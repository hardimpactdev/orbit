//! This node's part of a transfer over the bulk lane ([`orbit_agent::lane`]): the Hub's public key it pins, and
//! `bulk.offer`, `bulk.fetch` and `bulk.release`. The node serves an artifact it staged to the one node the Hub's ticket
//! names, or reads one as that node and holds it for the order that uses it. Until its ticket ends, the firewall admits
//! that node's addresses to the bulk port ([`grants`]). The offer is stored beside the artifact, so a restarted agent goes
//! on with it.
//!
//! The bulk port is open only on the addresses that the Hub's snapshot names for peers ([`Listeners`]).
//!
//! `node.converge` and `role.add` carry the key ([`HubKey`]). A node without one takes no ticket, so the Hub sends it none
//! of these orders until it reports the key it pinned.

use std::collections::{BTreeMap, BTreeSet};
use std::net::{Ipv4Addr, SocketAddrV4, TcpListener};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use chrono::DateTime;
use orbit_agent::bus::HubOrigin;
use orbit_agent::lane::{HubKey, Lane, mismatch};
use orbit_bulk::Error;
use orbit_bulk::staging::Stored;
use orbit_proto::bulk::{Fetch, HUB_KEY_VAR, Offer, PEER_PATH, Release, parse_hub_key};
use orbit_proto::{ActionError, hub_url};
use serde::de::DeserializeOwned;
use serde_json::{Value, json};

use super::firewall::grants::{self, BULK, End, Tuple};
use super::{Context, firewall, role::parse_env_file, roles::Settings};

/// In a staged artifact's folder: its [`Offer`].
const OFFER: &str = "offer.json";
/// The longest one fetch may take.
const FETCH: Duration = Duration::from_secs(3600);
/// How long this node waits before it tries an address again that is not up.
const REOPEN: Duration = Duration::from_secs(5);
/// How often it looks after open ones.
const LOOK: Duration = Duration::from_secs(60);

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

/// Lets `from` in to this node's addresses for `artifact` until its ticket ends. An address that the Hub names later is
/// added then ([`serve`]).
fn admit(
    settings: &Settings,
    artifact: &str,
    from: &[Ipv4Addr],
    expires_at: i64,
) -> Result<(), String> {
    let port = firewall::bulk_port(settings);
    let tuples: Vec<_> = grants::peer_addresses(settings)
        .into_iter()
        .flat_map(|destination| {
            from.iter().map(move |&source| Tuple {
                source,
                destination,
                port,
            })
        })
        .collect();
    let until = DateTime::from_timestamp(expires_at, 0).ok_or("the ticket has no readable end")?;
    grants::grant(
        settings,
        &format!("{BULK}{artifact}"),
        &tuples,
        End::Until(until),
    )
}

/// Removes a staged artifact and its offer. Every part may be gone already.
fn drop_staged(lane: &Lane, artifact: &str) -> Result<(), Error> {
    lane.stop_offer(artifact);
    lane.staged().remove(artifact)
}

/// [`drop_staged`], and ends what the offer admitted.
fn withdraw(lane: &Lane, settings: &Settings, artifact: &str) -> Result<(), Error> {
    let removed = drop_staged(lane, artifact);
    grants::release(settings, &format!("{BULK}{artifact}")).map_err(Error::Local)?;
    removed
}

/// Lets the destination of `offer` read its artifact until the ticket ends, and answers the artifact's name.
fn admit_offer(lane: &Arc<Lane>, settings: &Settings, offer: &Offer) -> Result<String, Error> {
    let ticket = lane.check_offer(&offer.ticket)?;
    let artifact = ticket.artifact_id.clone();
    admit(settings, &artifact, &offer.from, ticket.expires_at).map_err(Error::Local)?;
    let ended = {
        let (lane, artifact) = (Arc::clone(lane), artifact.clone());
        move || {
            tracing::info!(%artifact, "a bulk ticket expired; dropping its artifact");
            // The grant ends by itself: a transfer that still runs goes on.
            if let Err(error) = drop_staged(&lane, &artifact) {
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
    let ticket = lane.check_offer(&offer.ticket).map_err(|e| error(&e))?;
    let staged = lane.staged().dir(&ticket.artifact_id);
    let path = staged.map_err(|e| error(&e))?.join(OFFER);
    // First: whoever follows a change of this node's addresses must find it.
    orbit_atomic_file::publish_file(&path, json!(offer).to_string().as_bytes(), 0o600)
        .map_err(|e| format!("write {}: {e}", path.display()))?;
    let artifact = admit_offer(lane, &ctx.roles, &offer).map_err(|e| {
        let _ = std::fs::remove_file(&path);
        error(&e)
    })?;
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
    withdraw(lane, &ctx.roles, &release.artifact).map_err(|e| error(&e))?;
    Ok(json!({"artifact": release.artifact}))
}

/// The bulk port on each of this node's addresses that peers dial, and on no other. A transfer goes on over its connection
/// when its listener closes.
#[derive(Default)]
struct Listeners(BTreeMap<SocketAddrV4, Listening>);

enum Listening {
    Open(tokio::task::JoinHandle<()>),
    /// Why it is not, so that the log says it once.
    Closed(String),
}

impl Drop for Listening {
    fn drop(&mut self) {
        if let Self::Open(task) = self {
            task.abort();
        }
    }
}

impl Listeners {
    /// Opens what of `wanted` is not open and closes everything else. One that cannot open keeps none of the others
    /// waiting. Answers whether it opened any.
    fn follow(
        &mut self,
        wanted: &BTreeSet<SocketAddrV4>,
        serve: impl Fn(TcpListener) -> tokio::task::JoinHandle<()>,
    ) -> bool {
        self.0.retain(|address, _| wanted.contains(address));
        let mut opened = false;
        for &address in wanted {
            let held = self.0.get(&address);
            if matches!(held, Some(Listening::Open(task)) if !task.is_finished()) {
                continue;
            }
            let now = match bind(address) {
                Ok(listener) => {
                    tracing::info!(%address, "the bulk port is open");
                    opened = true;
                    Listening::Open(serve(listener))
                }
                Err(error) => {
                    let error = error.to_string();
                    if !matches!(held, Some(Listening::Closed(known)) if *known == error) {
                        tracing::warn!(%address, %error, "no peer can read from this node at this address yet");
                    }
                    Listening::Closed(error)
                }
            };
            self.0.insert(address, now);
        }
        opened
    }

    fn complete(&self) -> bool {
        let mut all = self.0.values();
        all.all(|listening| matches!(listening, Listening::Open(_)))
    }
}

fn bind(address: SocketAddrV4) -> std::io::Result<TcpListener> {
    if address.ip().is_unspecified() {
        return Err(std::io::Error::other(
            "a wildcard is none of this node's addresses",
        ));
    }
    let listener = TcpListener::bind(address)?;
    listener.set_nonblocking(true)?;
    Ok(listener)
}

/// Where this node listens for its peers now. Nowhere before the first snapshot that names its addresses.
fn addresses(settings: &Settings) -> BTreeSet<SocketAddrV4> {
    let port = firewall::bulk_port(settings).get();
    grants::peer_addresses(settings)
        .into_iter()
        .map(|ip| SocketAddrV4::new(ip, port))
        .collect()
}

/// Serves this node's staged artifacts for as long as the agent runs, on the addresses that the Hub names. It follows
/// their changes, for the offers that run too, and tries one that is not up again.
pub async fn serve(lane: Arc<Lane>, settings: Settings) {
    let mut listeners = Listeners::default();
    let mut last = BTreeSet::new();
    loop {
        let mut changed = std::pin::pin!(grants::changed());
        changed.as_mut().enable();
        let wanted = addresses(&settings);
        let opened = listeners.follow(&wanted, |listener| {
            let lane = Arc::clone(&lane);
            tokio::spawn(async move {
                let ended = lane.listen(listener).await;
                tracing::error!(error = %ended, "a bulk listener ended");
            })
        });
        if opened || wanted != last {
            let (lane, settings) = (Arc::clone(&lane), settings.clone());
            let done = tokio::task::spawn_blocking(move || readmit(&lane, &settings)).await;
            match done.map_err(|e| e.to_string()).flatten() {
                Ok(()) => last = wanted,
                Err(error) => {
                    tracing::warn!(%error, "let peers in at this node's changed addresses");
                }
            }
        }
        // An offer that could not move along yet is tried again as soon as an address that is not up.
        let done = listeners.complete() && addresses(&settings) == last;
        let pause = if done { LOOK } else { REOPEN };
        let _ = tokio::time::timeout(pause, changed).await;
    }
}

/// Admits the peer of every stored offer to the addresses this node has now.
fn readmit(lane: &Lane, settings: &Settings) -> Result<(), String> {
    for artifact in lane.staged().names().unwrap_or_default() {
        let stored = lane.staged().dir(&artifact).ok();
        if let Some(offer) = stored.and_then(|dir| read_offer(&dir.join(OFFER)))
            && let Ok(ticket) = lane.check_offer(&offer.ticket)
        {
            admit(settings, &artifact, &offer.from, ticket.expires_at)?;
        }
    }
    grants::refresh(settings)
}

/// Goes on with the offers a former run of the agent stored, and drops the expired ones with what they admitted.
pub fn resume(lane: &Arc<Lane>, settings: &Settings) {
    let mut offered = BTreeSet::new();
    for artifact in lane.staged().names().unwrap_or_default() {
        let stored = lane.staged().dir(&artifact).ok();
        let Some(offer) = stored.and_then(|dir| read_offer(&dir.join(OFFER))) else {
            // The Hub has not offered it yet. The sweep takes it when it never does.
            continue;
        };
        match admit_offer(lane, settings, &offer) {
            Ok(_) => {
                tracing::info!(%artifact, "offering a staged artifact again");
                offered.insert(format!("{BULK}{artifact}"));
            }
            Err(error) => {
                tracing::info!(%artifact, %error, "dropping a staged artifact whose offer ended");
                if let Err(error) = drop_staged(lane, &artifact) {
                    tracing::warn!(%artifact, %error, "drop a staged artifact");
                }
            }
        }
    }
    let former = |owner: &str| owner.starts_with(BULK) && !offered.contains(owner);
    if let Err(error) = grants::release_all(settings, former) {
        tracing::warn!(%error, "close the bulk port to former peers");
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

/// Keeps the Hub's HTTP origin that an order which configures the node carries, in the agent's environment file and for the
/// running agent, which goes to the message bus with it. Another origin takes the place of the one before.
pub(super) fn keep_hub_url(ctx: &Context, params: &Value) -> Result<(), ActionError> {
    let path = PathBuf::from(format!("{}/agent.env", ctx.roles.etc()));
    keep_in(&path, &ctx.hub_origin, params)
}

fn keep_in(path: &Path, origin: &HubOrigin, params: &Value) -> Result<(), ActionError> {
    origin.keep_ordered(params, |url| {
        crate::hub_switch::persist_bootstrap_var(path, hub_url::VAR, url)
            .map_err(|e| ActionError::coded("hub_url.save_failed", format_args!("{e:#}")))
    })
}

fn pin_in(path: &Path, pinned: &HubKey, params: &Value) -> Result<(), ActionError> {
    pinned.pin_ordered(params, |key| {
        // The file may hold a pin this agent did not start with. It counts too.
        if holds_another(path, key)? {
            return Err(mismatch());
        }
        crate::hub_switch::persist_bootstrap_var(path, HUB_KEY_VAR, key)
            .map_err(|e| ActionError::coded("hub_key.save_failed", format_args!("{e:#}")))
    })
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

    /// The Hub's origin is saved before anything says that the node keeps it, and a new one replaces the last. What is no origin, and
    /// what cannot be saved, changes neither the file nor the running agent.
    #[test]
    fn the_hub_url_is_saved_whole_before_it_is_reported_and_a_new_one_replaces_it() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("agent.env");
        std::fs::write(&path, ENV).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
        let read = || std::fs::read_to_string(&path).unwrap();
        let told = |url: Value| json!({"roles": [], "hub_url": url});
        let origin = HubOrigin::read(None);
        for nothing in [json!({"roles": []}), told(Value::Null)] {
            keep_in(&path, &origin, &nothing).unwrap();
        }
        for bad in [
            json!("https://synthetic-user:synthetic-secret@hub.orbit"),
            json!("https://hub.orbit\nORBIT_NODE=other"),
            json!("hub.orbit"),
            json!(""),
            json!(7),
        ] {
            let error = keep_in(&path, &origin, &told(bad)).unwrap_err();
            assert_eq!(error.code(), "hub_url.invalid");
            assert!(!error.to_string().contains("synthetic"), "{error}");
        }
        assert_eq!((read(), origin.get()), (ENV.to_owned(), None));

        let first = "https://hub.example.com:8443";
        for _ in 0..2 {
            keep_in(
                &path,
                &origin,
                &told(json!("https://Hub.Example.com:8443/")),
            )
            .unwrap();
            assert_eq!(read(), format!("{ENV}ORBIT_HUB_URL={first}\n"));
            assert_eq!(origin.get().as_deref(), Some(first));
        }
        // No file can be written there, and the node goes on with what it has.
        let nowhere = path.join("agent.env");
        let error = keep_in(&nowhere, &origin, &told(json!("https://hub.orbit"))).unwrap_err();
        assert_eq!(error.code(), "hub_url.save_failed");
        assert_eq!(origin.get().as_deref(), Some(first));
        keep_in(&path, &origin, &told(json!("https://hub.orbit"))).unwrap();
        assert_eq!(read(), format!("{ENV}ORBIT_HUB_URL=https://hub.orbit\n"));
        assert_eq!(origin.get().as_deref(), Some("https://hub.orbit"));
        let mode = std::fs::metadata(&path).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);

        // The next start finds it, as one that the bootstrap wrote. A damaged one counts as none, and the agent starts.
        let held = |text: &str| parse_env_file(text).get(hub_url::VAR).cloned();
        let next = HubOrigin::read(held(&read()).as_deref());
        assert_eq!(next.get().as_deref(), Some("https://hub.orbit"));
        assert_eq!(HubOrigin::read(Some("https://hub.orbit/path")).get(), None);
    }

    #[test]
    fn converge_and_role_add_refuse_a_wrong_hub_url_before_they_change_anything() {
        let ctx = crate::executor::tests::ctx();
        let url = "https://hub.orbit/synthetic";
        for (kind, params) in [
            ("node.converge", json!({"roles": [], "hub_url": url})),
            ("role.add", json!({"role": "hub", "hub_url": url})),
        ] {
            let request = orbit_proto::ActionRequest {
                id: uuid::Uuid::new_v4(),
                kind: kind.into(),
                params,
            };
            let result = crate::executor::dispatch(&ctx, &request);
            let code = result.error_code.as_deref();
            assert_eq!(code, Some("hub_url.invalid"), "{kind}: {result:?}");
            assert!(!result.error.unwrap().contains("synthetic"));
        }
        assert_eq!(ctx.hub_origin.get(), None);
        assert!(!Path::new(&ctx.roles.state).exists());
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

    /// A staged export stays offered across a restart, which closes the bulk port to former peers, and goes with its grant
    /// on release. What a failed or finished transfer left on a destination goes with the same order. This node's
    /// firewall was never restored, so no grant reaches the host's.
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
        let stored = |owners: &[&str]| {
            let until = json!({"until": DateTime::from_timestamp(now + 600, 0)});
            let owners: serde_json::Map<_, _> = owners
                .iter()
                .map(|owner| ((*owner).to_owned(), until.clone()))
                .collect();
            let tuple = json!({
                "source": "10.44.0.2", "destination": "10.44.0.1", "port": 4460, "owners": owners,
            });
            let body = json!({"grants": [tuple]}).to_string();
            std::fs::create_dir_all(state.join("firewall")).unwrap();
            std::fs::write(state.join("firewall/grants.json"), body).unwrap();
        };
        let owners = || std::fs::read_to_string(state.join("firewall/grants.json")).unwrap();
        let staged = |ctx: &Context| ctx.lane.as_ref().unwrap().staged().names().unwrap();

        let answer = offer(
            &ctx,
            &json!({"ticket": ticket(now + 600), "from": ["10.44.0.2"]}),
        )
        .unwrap();
        assert_eq!(answer, json!({"artifact": "transfer-1"}));

        stored(&["bulk:former", "bulk:transfer-1", "incus-peer:w"]);
        ctx.lane = Some(lane());
        resume(ctx.lane.as_ref().unwrap(), &ctx.roles);
        assert_eq!(staged(&ctx), ["transfer-1"]);
        assert!(!owners().contains("bulk:former") && owners().contains("incus-peer:w"));
        assert!(
            owners().contains("bulk:transfer-1"),
            "it stays open meanwhile"
        );

        stored(&["bulk:transfer-1", "bulk:transfer-2", "incus-peer:w"]);

        let received = ctx.lane.as_ref().unwrap().received().clone();
        received.incoming("transfer-1", artifact.clone()).unwrap();
        for _ in 0..2 {
            release(&ctx, &json!({"artifact": "transfer-1"})).unwrap();
            assert!(staged(&ctx).is_empty() && received.names().unwrap().is_empty());
            assert!(!owners().contains("bulk:transfer-1"), "{}", owners());
            assert!(owners().contains("bulk:transfer-2") && owners().contains("incus-peer:w"));
        }
        let _ = std::fs::remove_dir_all(&state);
    }

    fn listeners() -> (
        Listeners,
        impl Fn(TcpListener) -> tokio::task::JoinHandle<()>,
    ) {
        // Greets whoever connects, and keeps the connection for as long as they do.
        let serve = |listener: TcpListener| {
            let listener = tokio::net::TcpListener::from_std(listener).unwrap();
            tokio::spawn(async move {
                while let Ok((mut stream, _)) = listener.accept().await {
                    tokio::spawn(async move {
                        let (mut read, mut write) = stream.split();
                        let _ = tokio::io::copy(&mut read, &mut write).await;
                    });
                }
            })
        };
        (Listeners::default(), serve)
    }

    async fn echoes(stream: &mut tokio::net::TcpStream) -> bool {
        use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
        let mut byte = [7];
        stream.write_all(&byte).await.is_ok() && stream.read_exact(&mut byte).await.is_ok()
    }

    /// The addresses of a node with WireGuard only, with WireGuard and a LAN, and with a private host address only, as the
    /// Hub names them. Here they are loopback ones, which the machine holds.
    #[tokio::test]
    async fn the_bulk_port_is_open_on_the_named_addresses_and_follows_them() {
        let port = {
            let free = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            free.local_addr().unwrap().port()
        };
        let [wireguard, lan, host] = [2, 3, 4].map(|last| Ipv4Addr::new(127, 0, 0, last));
        let set = |ips: &[Ipv4Addr]| -> BTreeSet<_> {
            ips.iter().map(|ip| SocketAddrV4::new(*ip, port)).collect()
        };
        let connect = async |ip| tokio::net::TcpStream::connect((ip, port)).await;
        let (mut listeners, serve) = listeners();
        assert!(!listeners.follow(&set(&[]), &serve) && listeners.complete());
        for named in [vec![wireguard], vec![wireguard, lan], vec![host]] {
            assert!(listeners.follow(&set(&named), &serve) && listeners.complete());
            tokio::task::yield_now().await;
            for ip in [Ipv4Addr::LOCALHOST, wireguard, lan, host] {
                assert_eq!(
                    connect(ip).await.is_ok(),
                    named.contains(&ip),
                    "{named:?} {ip}"
                );
            }
            assert!(!listeners.follow(&set(&named), &serve), "a repeat");
        }
        // A transfer that runs finishes on its connection when the address goes.
        let mut running = connect(host).await.unwrap();
        assert!(echoes(&mut running).await);
        assert!(listeners.follow(&set(&[lan]), &serve));
        tokio::task::yield_now().await;
        assert!(connect(host).await.is_err() && echoes(&mut running).await);
    }

    #[tokio::test]
    async fn one_missing_address_does_not_stop_the_others() {
        let here = std::net::TcpListener::bind("127.0.0.2:0").unwrap();
        let taken = here.local_addr().unwrap().port();
        // No interface holds this one, and the other is taken for now.
        let missing = SocketAddrV4::new(Ipv4Addr::new(192, 0, 2, 1), taken);
        let busy = SocketAddrV4::new(Ipv4Addr::new(127, 0, 0, 2), taken);
        let free = SocketAddrV4::new(Ipv4Addr::new(127, 0, 0, 3), taken);
        let wanted = BTreeSet::from([missing, busy, free]);
        let (mut listeners, serve) = listeners();
        assert!(listeners.follow(&wanted, &serve));
        assert!(!listeners.complete());
        assert!(tokio::net::TcpStream::connect(free).await.is_ok());
        drop(here);
        assert!(listeners.follow(&wanted, &serve), "tried again");
        assert!(tokio::net::TcpStream::connect(busy).await.is_ok());
        assert!(!listeners.complete());
    }

    /// A lane with one staged artifact, offered to the node at `from`.
    fn offered(state: &Path, from: &[&str]) -> Arc<Lane> {
        use orbit_bulk::identity::Principal;
        use orbit_bulk::ticket::{Kind, Mode, Ticket};
        use orbit_proto::bulk::SignedTicket;

        let hub = ed25519_dalek::SigningKey::from_bytes(&[4; 32]);
        let silent: orbit_agent::lane::Ask =
            Box::new(|_| Box::pin(async { Err(Error::Transport("no Hub".into())) }));
        let key = HubKey::new(Some(hub.verifying_key().to_bytes()));
        let lane = Lane::new("a", silent, key, state);
        let file = state.join("export");
        std::fs::write(&file, b"export").unwrap();
        let artifact = Stored::of(&mut std::fs::File::open(&file).unwrap(), 6).unwrap();
        lane.stage("transfer-1", &file, &artifact).unwrap();
        let ticket = Ticket {
            v: Ticket::version(),
            ticket_id: "t".into(),
            artifact_id: "transfer-1".into(),
            kind: Kind::InstanceExport,
            mode: Mode::PeerPull,
            write_once: false,
            source: Principal::Node("a".into()),
            dest: Principal::Node("b".into()),
            sha256: Some(artifact.sha256),
            max_bytes: 6,
            issued_at: orbit_bulk::now(),
            expires_at: orbit_bulk::now() + 600,
            peer_endpoints: Vec::new(),
        };
        let offer = Offer {
            ticket: SignedTicket(ticket.sign(&hub)),
            from: from.iter().map(|ip| ip.parse().unwrap()).collect(),
        };
        let path = lane.staged().dir("transfer-1").unwrap().join(OFFER);
        std::fs::write(path, json!(offer).to_string()).unwrap();
        lane
    }

    /// The node's first address opens the port at once, with no restart. When the address changes during a transfer, new
    /// connections to the former one stop, the transfer goes on, and its early release ends it.
    #[test]
    #[ignore = "requires root and ip, and makes disposable network namespaces"]
    fn a_transfer_goes_on_over_an_address_change_in_a_real_kernel() {
        use std::os::fd::AsRawFd as _;
        use std::process::Command;

        use crate::executor::firewall::tests::{release_for_real, send_for_real, snapshot};

        let run = |args: &str| {
            let mut command = Command::new("ip");
            assert!(
                command.args(args.split(' ')).status().unwrap().success(),
                "{args}"
            );
        };
        // SAFETY: unshare takes only flags and changes the calling test thread's namespace.
        assert_eq!(unsafe { libc::unshare(libc::CLONE_NEWNET) }, 0);
        let own = std::fs::read_link("/proc/thread-self/ns/net").unwrap();
        let mut peer = Command::new("unshare")
            .args(["--net", "sleep", "60"])
            .spawn()
            .unwrap();
        let there = format!("/proc/{}/ns/net", peer.id());
        while std::fs::read_link(&there).is_ok_and(|ns| ns == own) {
            std::thread::yield_now();
        }
        run("link set lo up");
        run(&format!(
            "link add eth9 type veth peer eth0 netns {}",
            peer.id()
        ));
        run("address add 192.168.6.10/24 dev eth9");
        run("address add 192.168.7.10/24 dev eth9");
        run("link set eth9 up");
        let file = std::fs::File::open(&there).unwrap();
        let within = |work: &(dyn Fn() -> Option<std::net::TcpStream> + Sync)| {
            std::thread::scope(|scope| {
                let there = scope.spawn(|| {
                    // SAFETY: file is a live network namespace descriptor, and only this thread moves into it.
                    assert_eq!(
                        unsafe { libc::setns(file.as_raw_fd(), libc::CLONE_NEWNET) },
                        0
                    );
                    work()
                });
                there.join().unwrap()
            })
        };
        within(&|| {
            run("address add 192.168.6.11/24 dev eth0");
            run("address add 192.168.7.11/24 dev eth0");
            run("link set eth0 up");
            None
        });
        let [former, new] = [[192, 168, 6, 10], [192, 168, 7, 10]].map(Ipv4Addr::from);
        let connect = |ip: Ipv4Addr| {
            let to = SocketAddrV4::new(ip, 4460).into();
            within(&|| std::net::TcpStream::connect_timeout(&to, Duration::from_millis(400)).ok())
        };

        let ctx = crate::executor::tests::ctx();
        let roles = &ctx.roles;
        std::fs::create_dir_all(&roles.state).unwrap();
        let lane = offered(Path::new(&roles.state), &["192.168.6.11", "192.168.7.11"]);
        let blindly = |blind, revision, own: &[Ipv4Addr]| {
            let mut next = snapshot(revision, Vec::new(), Vec::new());
            next.peer_addresses = own.iter().copied().collect();
            send_for_real(roles, next, blind);
        };
        let send = |revision, own: &[Ipv4Addr]| blindly(false, revision, own);
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        runtime.block_on(async {
            let settle = || tokio::time::sleep(Duration::from_millis(300));
            // It starts on a node that nobody could dial yet.
            send(1, &[]);
            let serving = tokio::spawn(serve(Arc::clone(&lane), roles.clone()));
            settle().await;
            assert!(connect(former).is_none());
            send(2, &[former]);
            settle().await;
            assert!(
                connect(former).is_some(),
                "the first address opens the port"
            );
            // The address changes while the node cannot read its own network, and a grant is open. No other change follows.
            blindly(true, 3, &[new]);
            settle().await;
            assert!(connect(new).is_some(), "it serves the new address");
            assert!(connect(former).is_none());
            drop(TcpListener::bind((former, 4460)).expect("the former listener is gone"));
            send(4, &[former]);
            settle().await;
            assert!(connect(former).is_some() && connect(new).is_none());
            serving.abort();
            let _ = serving.await;

            // The same listeners and grants, with a server that answers what it reads.
            let (mut listeners, echo) = listeners();
            let mut follow = || {
                assert!(listeners.follow(&addresses(roles), &echo));
                readmit(&lane, roles).unwrap();
            };
            follow();
            let running = connect(former).unwrap();
            running.set_nonblocking(true).unwrap();
            let mut running = tokio::net::TcpStream::from_std(running).unwrap();
            assert!(echoes(&mut running).await);
            send(5, &[new]);
            follow();
            settle().await;
            // Somebody else listens there now. It is the firewall that keeps the peer out.
            let _other = std::net::TcpListener::bind((former, 4460)).unwrap();
            assert!(connect(former).is_none() && connect(new).is_some());
            for _ in 0..20 {
                assert!(echoes(&mut running).await, "the transfer goes on");
            }
            release_for_real(roles, "bulk:transfer-1");
            let ended = tokio::time::timeout(Duration::from_secs(1), echoes(&mut running)).await;
            assert!(
                !ended.unwrap_or(false) && connect(new).is_none(),
                "released early"
            );
        });
        let _ = peer.kill();
        let _ = peer.wait();
        let _ = std::fs::remove_dir_all(&roles.state);
    }

    #[test]
    fn bulk_never_binds_a_wildcard() {
        let any = SocketAddrV4::new(Ipv4Addr::UNSPECIFIED, 0);
        assert!(bind(any).is_err());
        // Before the first snapshot that names an address, it listens nowhere.
        let ctx = crate::executor::tests::ctx();
        assert!(addresses(&ctx.roles).is_empty());
        let folder = Path::new(&ctx.roles.state).join("firewall");
        std::fs::create_dir_all(&folder).unwrap();
        let held = json!({
            "mode": "enforce", "revision": 3, "rules": [], "transport_ports": null, "cluster_lan": [],
            "peer_addresses": ["10.44.0.1", "192.168.6.10"],
        });
        std::fs::write(folder.join("rules.json"), held.to_string()).unwrap();
        let named = ["10.44.0.1:4460", "192.168.6.10:4460"].map(|text| text.parse().unwrap());
        assert_eq!(addresses(&ctx.roles), BTreeSet::from(named));
        let _ = std::fs::remove_dir_all(&ctx.roles.state);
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
