//! The `:8319` model forwarder for macOS VMPal clones.
//!
//! A clone never holds an AI provider credential. It holds a per-clone HMAC placeholder
//! ([`orbit_ai_forwarder::placeholder`]) and the base URL `http://192.168.64.1:8319`. This module runs the portable
//! [`orbit_ai_forwarder::Forwarder`] on that address, so a clone's model request takes the same path as a Linux Incus
//! container's: the forwarder verifies the placeholder, asks the Gateway's task guard for the Instance's `TaskPolicy`
//! decision (model allow-list and request budget) and relays to the Gateway's `/__orbit/ai-router`, which alone
//! injects the real credential. Nothing here duplicates the proxy.
//!
//! # Identity
//!
//! The placeholder names the Instance as `instance-<id>`, the identity the Gateway keys its guards and task policies
//! by on every node. The clone's VMPal name (`orbit-task-<id>`) never reaches the Gateway.
//!
//! # Lifecycle
//!
//! A placeholder's HMAC is stateless, so [`Clones`] holds the Instances that exist on this node and the forwarder
//! refuses the placeholder of any other ([`orbit_ai_forwarder::Forwarder::with_identity_check`]).
//! `instance.create` registers the Instance when its clone runs, and `instance.destroy` or a failed create revokes
//! it ([`settle`]). After an agent restart the registry is rebuilt from the clones VMPal still lists.
//!
//! # Address and `pf`
//!
//! The forwarder binds `192.168.64.1:8319`, the host side of VMPal's `shared` NAT network (`vmnet`), which the clone
//! lifecycle pins. That address exists only while a shared-NAT VM runs, so the bind happens when a clone is
//! registered (and again when it has stopped answering), never at agent start. Only peers in `192.168.64.0/24`
//! other than the host itself are served; the listener is not on any other interface.
//!
//! macOS needs no `pf` rule for this: `pf` is disabled by default and Orbit installs no anchor, so the clone's
//! connection to the bridge address reaches the listener out of the box. A host that enables `pf` with a default
//! `block in` must add `pass in on bridge100 proto tcp to 192.168.64.1 port 8319`.

// On Linux this module builds only for its tests, which leaves the macOS-only entry points unused.
#![cfg_attr(not(target_os = "macos"), allow(dead_code))]

use std::collections::BTreeSet;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::{LazyLock, Mutex, MutexGuard};
use std::time::Duration;

use anyhow::Context as _;
use orbit_ai_forwarder::{
    Forwarder, PORT, TaskGuardClient, connection_options, container_environment, follow,
    node_proof, placeholder,
};
use orbit_proto::{ActionError, action, subject};
use serde_json::{Value, json};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::watch;
use zeroize::Zeroizing;

/// The host side of VMPal's `shared` NAT network: the address clones reach the host on.
pub(crate) const BRIDGE: Ipv4Addr = Ipv4Addr::new(192, 168, 64, 1);
/// The first three octets of the `shared` network, a `/24`.
const SHARED_NETWORK: [u8; 3] = [192, 168, 64];
/// How long a probe of our own listener may take before the listener counts as dead.
const PROBE_LIMIT: Duration = Duration::from_secs(2);

/// The identity the Gateway knows an Instance by.
pub(crate) fn identity(instance_id: u64) -> String {
    format!("instance-{instance_id}")
}

/// Whether `ip` is a clone: on the `shared` network and not the host's own bridge address.
fn clone_peer(ip: IpAddr) -> bool {
    matches!(ip, IpAddr::V4(v4) if v4 != BRIDGE && v4.octets()[..3] == SHARED_NETWORK)
}

/// The Instances that exist on this node, and a counter that moves whenever one is registered.
#[derive(Debug)]
pub(crate) struct Clones {
    live: Mutex<BTreeSet<u64>>,
    registrations: watch::Sender<u64>,
}

impl Clones {
    fn new() -> Self {
        Self {
            live: Mutex::new(BTreeSet::new()),
            registrations: watch::channel(0).0,
        }
    }

    fn live(&self) -> MutexGuard<'_, BTreeSet<u64>> {
        self.live
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Admits the Instance's placeholder and wakes the forwarder to bind.
    pub(crate) fn register(&self, instance_id: u64) {
        self.live().insert(instance_id);
        self.registrations.send_modify(|count| *count += 1);
    }

    /// Refuses the Instance's placeholder from now on.
    pub(crate) fn revoke(&self, instance_id: u64) {
        self.live().remove(&instance_id);
    }

    /// Whether `identity` is `instance-<id>` of an Instance that exists on this node.
    pub(crate) fn admits(&self, identity_name: &str) -> bool {
        identity_name
            .strip_prefix("instance-")
            .and_then(|digits| digits.parse::<u64>().ok())
            .is_some_and(|id| identity(id) == identity_name && self.live().contains(&id))
    }

    fn registrations(&self) -> watch::Receiver<u64> {
        self.registrations.subscribe()
    }
}

static CLONES: LazyLock<Clones> = LazyLock::new(Clones::new);

/// The `instance_id` of an order's params.
fn instance_id(params: &Value) -> Option<u64> {
    params.get("instance_id")?.as_u64()
}

/// What a clone is told: the base URL, the placeholder and the environment a guest's model clients read.
fn guest_wiring(seed: &str, instance_id: u64) -> Value {
    let token = placeholder(seed, &identity(instance_id));
    json!({
        "base_url": format!("http://{BRIDGE}:{PORT}"),
        "env": container_environment(BRIDGE, &token),
        "token": token,
    })
}

/// Applies an `instance.create` or `instance.destroy` outcome to `clones` and, for a created clone, adds the
/// `ai_router` wiring to its output.
///
/// A created Instance is registered. A failed create revokes it, because the lifecycle already removed the clone. A
/// destroy revokes it whatever the outcome, so a clone that could not be deleted still stops reaching the Gateway.
/// `seed` is read only for a created clone; when it cannot be read the output has no `ai_router`.
pub(crate) fn settle(
    clones: &Clones,
    kind: &str,
    params: &Value,
    outcome: Result<Value, ActionError>,
    seed: impl FnOnce() -> anyhow::Result<Zeroizing<String>>,
) -> Result<Value, ActionError> {
    let Some(id) = instance_id(params) else {
        return outcome;
    };
    match (kind, outcome) {
        (action::INSTANCE_CREATE, Ok(mut output)) => {
            match seed() {
                Ok(seed) => {
                    if let Some(object) = output.as_object_mut() {
                        object.insert("ai_router".into(), guest_wiring(&seed, id));
                    }
                }
                Err(error) => {
                    tracing::warn!(%error, instance_id = id, "no model forwarding for the clone: node key unreadable");
                }
            }
            clones.register(id);
            Ok(output)
        }
        (action::INSTANCE_CREATE | action::INSTANCE_DESTROY, outcome) => {
            clones.revoke(id);
            outcome
        }
        (_, outcome) => outcome,
    }
}

/// [`settle`] on the node's registry, reading the seed from the node's nkey file.
pub(crate) fn settle_order(
    nkey_path: &std::path::Path,
    kind: &str,
    params: &Value,
    outcome: Result<Value, ActionError>,
) -> Result<Value, ActionError> {
    settle(&CLONES, kind, params, outcome, || {
        crate::credentials::nats_seed(nkey_path).map(Zeroizing::new)
    })
}

/// Registers the Instances whose clones VMPal still lists, after an agent restart.
pub(crate) fn restore(instance_ids: impl IntoIterator<Item = u64>) {
    for id in instance_ids {
        CLONES.register(id);
    }
}

/// What the forwarder needs to reach the Gateway.
pub(crate) struct Settings {
    pub(crate) seed: Zeroizing<String>,
    pub(crate) node: String,
    pub(crate) nats_url: String,
    pub(crate) subject_prefix: String,
}

/// Follows the Gateway's guards and serves the bridge for as long as the agent runs.
///
/// Its own NATS connection carries the guards and the task guard checks, as the Linux forwarder process does.
pub(crate) async fn run(settings: Settings) {
    if let Err(error) = supervise(&settings, &CLONES).await {
        tracing::error!(%error, "model forwarder stopped");
    }
}

async fn supervise(settings: &Settings, clones: &'static Clones) -> anyhow::Result<()> {
    let seed = settings.seed.as_str();
    let proof = node_proof(
        &nkeys::KeyPair::from_seed(seed)?,
        &settings.subject_prefix,
        &settings.node,
    )?;
    let (options, connection) = connection_options(seed.to_owned(), subject::inbox(&settings.node));
    let client = options
        .connect(&settings.nats_url)
        .await
        .context("connect the model forwarder to NATS")?;
    let (current, snapshot) = watch::channel(None);
    let mut registrations = clones.registrations();

    let guards = {
        let (client, prefix, node) = (
            client.clone(),
            settings.subject_prefix.clone(),
            settings.node.clone(),
        );
        let mut connection_changes = connection.clone();
        let mut registered = clones.registrations();
        async move {
            // The guard follower ends only on a malformed Gateway message. Retry on the next reconnect or clone
            // rather than on a timer.
            loop {
                if let Err(error) =
                    follow(&client, &prefix, &node, connection.clone(), current.clone()).await
                {
                    tracing::warn!(%error, "model guards stopped; waiting for a reconnect or a clone");
                }
                tokio::select! {
                    changed = connection_changes.changed() => if changed.is_err() { return },
                    changed = registered.changed() => if changed.is_err() { return },
                }
            }
        }
    };
    tokio::pin!(guards);

    let mut serving: Option<tokio::task::JoinHandle<()>> = None;
    // Clones restored at startup are already running, so their bridge exists before any new registration.
    let mut restored = !clones.live().is_empty();
    let outcome = loop {
        if !std::mem::take(&mut restored) {
            tokio::select! {
                () = &mut guards => break Err(anyhow::anyhow!("the model guard follower ended")),
                changed = registrations.changed() => {
                    if changed.is_err() {
                        break Ok(());
                    }
                }
            }
        }
        if serving.as_ref().is_some_and(|task| !task.is_finished()) && reachable().await {
            continue;
        }
        if let Some(task) = serving.take() {
            task.abort();
        }
        let listener = match TcpListener::bind((BRIDGE, PORT)).await {
            Ok(listener) => listener,
            Err(error) => {
                tracing::warn!(%error, "bind the model forwarder to {BRIDGE}:{PORT}; retrying at the next clone");
                continue;
            }
        };
        let task_guards =
            TaskGuardClient::new(client.clone(), &settings.subject_prefix, &settings.node);
        let forwarder = match Forwarder::new(seed.to_owned(), &proof, snapshot.clone(), task_guards)
        {
            Ok(forwarder) => forwarder.with_identity_check(move |id| clones.admits(id)),
            Err(error) => break Err(error),
        };
        serving = Some(tokio::spawn(async move {
            if let Err(error) = forwarder.serve(listener, clone_peer).await {
                tracing::error!(%error, "model forwarder listener stopped");
            }
        }));
        tracing::info!(address = %SocketAddr::from((BRIDGE, PORT)), "model forwarder listening");
    };
    if let Some(task) = serving {
        task.abort();
    }
    outcome
}

/// Whether something still answers on the bridge address. A listener bound to a `vmnet` bridge that was torn down
/// and rebuilt answers nothing, and must be bound again.
async fn reachable() -> bool {
    matches!(
        tokio::time::timeout(PROBE_LIMIT, TcpStream::connect((BRIDGE, PORT))).await,
        Ok(Ok(_))
    )
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    const SEED: &str = "SUAEXAMPLEEXAMPLEEXAMPLE";

    fn seed() -> anyhow::Result<Zeroizing<String>> {
        Ok(Zeroizing::new(SEED.to_owned()))
    }

    fn created() -> Result<Value, ActionError> {
        Ok(json!({"platform": "macos", "clone": "orbit-task-7"}))
    }

    fn failed() -> Result<Value, ActionError> {
        Err(ActionError::coded("validation.failed", "no"))
    }

    #[test]
    fn only_clones_on_the_shared_network_are_served() {
        let ip = |text: &str| text.parse::<IpAddr>().expect("address");
        assert!(clone_peer(ip("192.168.64.9")));
        assert!(clone_peer(ip("192.168.64.254")));
        assert!(!clone_peer(ip("192.168.64.1")));
        assert!(!clone_peer(ip("192.168.65.9")));
        assert!(!clone_peer(ip("127.0.0.1")));
        assert!(!clone_peer(ip("10.44.0.2")));
        assert!(!clone_peer(ip("::ffff:192.168.64.9")));
    }

    #[test]
    fn the_gateways_instance_identity_is_what_is_admitted() {
        let clones = Clones::new();
        clones.register(7);
        assert!(clones.admits("instance-7"));
        for other in [
            "instance-8",
            "orbit-task-7",
            "instance-07",
            "instance-+7",
            "instance-",
            "7",
        ] {
            assert!(!clones.admits(other), "{other}");
        }
        clones.revoke(7);
        assert!(!clones.admits("instance-7"));
    }

    #[test]
    fn a_created_clone_is_registered_and_told_only_a_placeholder() {
        let clones = Clones::new();
        let params = json!({"instance_id": 7});
        let output = settle(&clones, action::INSTANCE_CREATE, &params, created(), seed).unwrap();
        assert!(clones.admits("instance-7"));
        let wiring = &output["ai_router"];
        let token = placeholder(SEED, "instance-7");
        assert_eq!(wiring["base_url"], "http://192.168.64.1:8319");
        assert_eq!(wiring["token"], token.as_str());
        let env = wiring["env"].as_str().unwrap();
        assert!(env.contains("ANTHROPIC_BASE_URL=http://192.168.64.1:8319\n"));
        assert!(env.contains(&format!("ANTHROPIC_AUTH_TOKEN={token}\n")));
        assert!(env.contains("GROK_MODELS_BASE_URL=http://192.168.64.1:8319/v1\n"));
        // The HMAC key never leaves the host, in the output or in the token.
        assert!(!output.to_string().contains(SEED));
    }

    #[test]
    fn a_failed_create_leaves_no_registration_even_after_an_earlier_one() {
        let clones = Clones::new();
        clones.register(7);
        let params = json!({"instance_id": 7});
        let error = settle(&clones, action::INSTANCE_CREATE, &params, failed(), seed).unwrap_err();
        assert_eq!(error.code(), "validation.failed");
        assert!(!clones.admits("instance-7"));
    }

    #[test]
    fn destroy_revokes_even_when_the_clone_could_not_be_deleted() {
        let clones = Clones::new();
        clones.register(7);
        clones.register(8);
        let params = json!({"instance_id": 7});
        settle(&clones, action::INSTANCE_DESTROY, &params, failed(), seed).unwrap_err();
        assert!(!clones.admits("instance-7"));
        assert!(clones.admits("instance-8"));
        let output = settle(&clones, action::INSTANCE_DESTROY, &params, created(), seed).unwrap();
        assert!(output.get("ai_router").is_none());
    }

    #[test]
    fn an_unreadable_key_registers_the_clone_without_wiring() {
        let clones = Clones::new();
        let params = json!({"instance_id": 7});
        let output = settle(&clones, action::INSTANCE_CREATE, &params, created(), || {
            anyhow::bail!("missing")
        })
        .unwrap();
        assert!(output.get("ai_router").is_none());
        assert!(clones.admits("instance-7"));
    }

    #[test]
    fn orders_without_an_instance_id_or_of_another_kind_change_nothing() {
        let clones = Clones::new();
        clones.register(7);
        let none = json!({});
        settle(&clones, action::INSTANCE_DESTROY, &none, created(), seed).unwrap();
        settle(
            &clones,
            action::PING,
            &json!({"instance_id": 7}),
            created(),
            seed,
        )
        .unwrap();
        assert!(clones.admits("instance-7"));
    }

    #[test]
    fn registering_moves_the_counter_the_forwarder_waits_on() {
        let clones = Clones::new();
        let mut seen = clones.registrations();
        assert!(!seen.has_changed().unwrap());
        clones.register(7);
        assert!(seen.has_changed().unwrap());
        seen.mark_unchanged();
        clones.revoke(7);
        assert!(!seen.has_changed().unwrap());
    }
}
