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
//! The placeholder is a bridge credential, but it still never enters an Operation's output, the journal or the
//! Gateway's database. [`settle`] hands the guest's model environment straight to the clone (`vmpal cp` into
//! `~/.config/orbit/model.env`) and puts only the base URL in the output.
//!
//! # Address and `pf`
//!
//! The forwarder binds `192.168.64.1:8319`, the host side of VMPal's `shared` NAT network (`vmnet`), which the clone
//! lifecycle pins. The `192.168.64.0/24` subnet is VMPal's default `vmnet` shared network; a host that moves it must
//! change [`BRIDGE`] and [`SHARED_NETWORK`] with it. That address exists only while a shared-NAT VM runs, so the bind
//! happens when a clone is registered (and again when it has stopped answering), never at agent start. Only peers in
//! `192.168.64.0/24` other than the host itself are served; the listener is not on any other interface.
//!
//! The LaunchDaemon can start before VMPal brings the bridge up, and a reboot or a wake can rebuild it. No timer
//! covers that gap. [`wake`] runs the bind check again, and the agent calls it on every event that may follow a
//! bridge change: a NATS (re)connect, a state sync, and a clone registration.
//!
//! The Gateway's model guards are followed only while a clone exists. A wake only checks the listener; the guard
//! follower restarts on a reconnect or a clone registration, never on the state sync's wake. A guard follower that
//! keeps failing the same way warns once, not on every retry.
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

/// The Instances that exist on this node, a counter that moves whenever one is registered, and one that moves on
/// every wake (a registration included).
#[derive(Debug)]
pub(crate) struct Clones {
    live: Mutex<BTreeSet<u64>>,
    registrations: watch::Sender<u64>,
    wakes: watch::Sender<u64>,
}

impl Clones {
    fn new() -> Self {
        Self {
            live: Mutex::new(BTreeSet::new()),
            registrations: watch::channel(0).0,
            wakes: watch::channel(0).0,
        }
    }

    fn live(&self) -> MutexGuard<'_, BTreeSet<u64>> {
        self.live
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Admits the Instance's placeholder, starts the guard follower if it idles, and wakes the forwarder to bind.
    pub(crate) fn register(&self, instance_id: u64) {
        self.live().insert(instance_id);
        self.registrations.send_modify(|count| *count += 1);
        self.wake();
    }

    /// Wakes the forwarder to check its listener, and to bind when it has none and a clone exists. It leaves the guard
    /// follower alone.
    pub(crate) fn wake(&self) {
        self.wakes.send_modify(|count| *count += 1);
    }

    /// Whether the Gateway's guards are worth following: only a clone's model requests need them.
    fn follows_guards(&self) -> bool {
        !self.live().is_empty()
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

    fn wakes(&self) -> watch::Receiver<u64> {
        self.wakes.subscribe()
    }
}

/// Warns about a failure once per change: the same failure again is only logged at debug level until it changes or a
/// run succeeds.
#[derive(Debug, Default)]
struct WarnOnce {
    last: Option<String>,
}

impl WarnOnce {
    /// Whether `failure` is new and deserves a warning.
    fn first(&mut self, failure: &str) -> bool {
        if self.last.as_deref() == Some(failure) {
            return false;
        }
        self.last = Some(failure.to_owned());
        true
    }

    fn clear(&mut self) {
        self.last = None;
    }
}

static CLONES: LazyLock<Clones> = LazyLock::new(Clones::new);

/// Makes the forwarder check its listener now. Cheap and idempotent: with a live listener or no clone it does nothing.
pub(crate) fn wake() {
    CLONES.wake();
}

/// The `instance_id` of an order's params.
fn instance_id(params: &Value) -> Option<u64> {
    params.get("instance_id")?.as_u64()
}

/// The base URL a clone's model clients use.
fn base_url() -> String {
    format!("http://{BRIDGE}:{PORT}")
}

/// Applies an `instance.create` or `instance.destroy` outcome to `clones` and, for a created clone, delivers its
/// model environment.
///
/// A created Instance is registered. `deliver(instance_id, env)` puts the environment, which holds the clone's
/// placeholder, in the running clone; the output gets only `ai_router: {base_url}`, and only once delivery worked, so
/// the placeholder never reaches the Operation's output. A failed create revokes the registration, because the
/// lifecycle already removed the clone. A destroy revokes it whatever the outcome, so a clone that could not be
/// deleted still stops reaching the Gateway. `seed` is read only for a created clone; when it cannot be read, or the
/// delivery fails, the output has no `ai_router`.
pub(crate) fn settle(
    clones: &Clones,
    kind: &str,
    params: &Value,
    outcome: Result<Value, ActionError>,
    seed: impl FnOnce() -> anyhow::Result<Zeroizing<String>>,
    deliver: impl FnOnce(u64, &str) -> Result<(), String>,
) -> Result<Value, ActionError> {
    let Some(id) = instance_id(params) else {
        return outcome;
    };
    match (kind, outcome) {
        (action::INSTANCE_CREATE, Ok(mut output)) => {
            match seed() {
                Ok(seed) => {
                    let token = Zeroizing::new(placeholder(&seed, &identity(id)));
                    let env = Zeroizing::new(container_environment(BRIDGE, &token));
                    match deliver(id, &env) {
                        Ok(()) => {
                            if let Some(object) = output.as_object_mut() {
                                object.insert("ai_router".into(), json!({"base_url": base_url()}));
                            }
                        }
                        Err(error) => {
                            tracing::warn!(%error, instance_id = id, "no model forwarding for the clone: the model environment was not delivered");
                        }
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
    deliver: impl FnOnce(u64, &str) -> Result<(), String>,
) -> Result<Value, ActionError> {
    settle(
        &CLONES,
        kind,
        params,
        outcome,
        || crate::credentials::nats_seed(nkey_path).map(Zeroizing::new),
        deliver,
    )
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
    let mut wakes = clones.wakes();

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
            // rather than on a timer. With no clone it idles until the first registration.
            let mut warned = WarnOnce::default();
            loop {
                if clones.follows_guards() {
                    match follow(&client, &prefix, &node, connection.clone(), current.clone()).await
                    {
                        Ok(()) => warned.clear(),
                        Err(error) => {
                            let error = error.to_string();
                            if warned.first(&error) {
                                tracing::warn!(%error, "model guards stopped; waiting for a reconnect or a clone");
                            } else {
                                tracing::debug!(%error, "model guards stopped again");
                            }
                        }
                    }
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
                changed = wakes.changed() => {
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
            // The listener is dropped only when the aborted task has finished; binding first would hit `EADDRINUSE`.
            task.abort();
            let _ = task.await;
        }
        if clones.live().is_empty() {
            // No clone runs, so no bridge exists to bind; the next registration wakes this loop.
            continue;
        }
        let listener = match TcpListener::bind((BRIDGE, PORT)).await {
            Ok(listener) => listener,
            Err(error) => {
                tracing::warn!(%error, "bind the model forwarder to {BRIDGE}:{PORT}; retrying at the next wake");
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
        let _ = task.await;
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
    use std::cell::RefCell;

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

    /// A delivery that records what the clone was given.
    fn deliver_into(
        sink: &RefCell<Vec<(u64, String)>>,
    ) -> impl FnOnce(u64, &str) -> Result<(), String> + '_ {
        move |id, env| {
            sink.borrow_mut().push((id, env.to_owned()));
            Ok(())
        }
    }

    fn no_delivery(_: u64, _: &str) -> Result<(), String> {
        panic!("nothing to deliver");
    }

    #[test]
    fn a_created_clone_gets_its_placeholder_directly_and_the_output_only_the_base_url() {
        let clones = Clones::new();
        let params = json!({"instance_id": 7});
        let delivered = RefCell::new(Vec::new());
        let output = settle(
            &clones,
            action::INSTANCE_CREATE,
            &params,
            created(),
            seed,
            deliver_into(&delivered),
        )
        .unwrap();
        assert!(clones.admits("instance-7"));
        assert_eq!(
            output["ai_router"],
            json!({"base_url": "http://192.168.64.1:8319"})
        );
        let token = placeholder(SEED, "instance-7");
        let delivered = delivered.borrow();
        let [(id, env)] = delivered.as_slice() else {
            panic!("one delivery, got {delivered:?}");
        };
        assert_eq!(*id, 7);
        assert!(env.contains("ANTHROPIC_BASE_URL=http://192.168.64.1:8319\n"));
        assert!(env.contains(&format!("ANTHROPIC_AUTH_TOKEN={token}\n")));
        assert!(env.contains("GROK_MODELS_BASE_URL=http://192.168.64.1:8319/v1\n"));
        // Neither the placeholder nor the HMAC key reaches the Operation's output.
        let output = output.to_string();
        assert!(!output.contains(token.as_str()));
        assert!(!output.contains(SEED));
        assert!(!output.contains("ANTHROPIC"));
    }

    #[test]
    fn a_failed_create_leaves_no_registration_even_after_an_earlier_one() {
        let clones = Clones::new();
        clones.register(7);
        let params = json!({"instance_id": 7});
        let error = settle(
            &clones,
            action::INSTANCE_CREATE,
            &params,
            failed(),
            seed,
            no_delivery,
        )
        .unwrap_err();
        assert_eq!(error.code(), "validation.failed");
        assert!(!clones.admits("instance-7"));
    }

    #[test]
    fn destroy_revokes_even_when_the_clone_could_not_be_deleted() {
        let clones = Clones::new();
        clones.register(7);
        clones.register(8);
        let params = json!({"instance_id": 7});
        let destroy = |outcome| {
            settle(
                &clones,
                action::INSTANCE_DESTROY,
                &params,
                outcome,
                seed,
                no_delivery,
            )
        };
        destroy(failed()).unwrap_err();
        assert!(!clones.admits("instance-7"));
        assert!(clones.admits("instance-8"));
        let output = destroy(created()).unwrap();
        assert!(output.get("ai_router").is_none());
    }

    #[test]
    fn an_unreadable_key_registers_the_clone_without_wiring() {
        let clones = Clones::new();
        let params = json!({"instance_id": 7});
        let output = settle(
            &clones,
            action::INSTANCE_CREATE,
            &params,
            created(),
            || anyhow::bail!("missing"),
            no_delivery,
        )
        .unwrap();
        assert!(output.get("ai_router").is_none());
        assert!(clones.admits("instance-7"));
    }

    #[test]
    fn a_failed_delivery_registers_the_clone_without_wiring() {
        let clones = Clones::new();
        let params = json!({"instance_id": 7});
        let output = settle(
            &clones,
            action::INSTANCE_CREATE,
            &params,
            created(),
            seed,
            |_, _| Err("guest unreachable".into()),
        )
        .unwrap();
        assert!(output.get("ai_router").is_none());
        assert!(clones.admits("instance-7"));
    }

    #[test]
    fn orders_without_an_instance_id_or_of_another_kind_change_nothing() {
        let clones = Clones::new();
        clones.register(7);
        let none = json!({});
        settle(
            &clones,
            action::INSTANCE_DESTROY,
            &none,
            created(),
            seed,
            no_delivery,
        )
        .unwrap();
        settle(
            &clones,
            action::PING,
            &json!({"instance_id": 7}),
            created(),
            seed,
            no_delivery,
        )
        .unwrap();
        assert!(clones.admits("instance-7"));
    }

    /// A wake (such as the 30 s state sync) checks the listener only: the guard follower is not restarted.
    #[test]
    fn waking_moves_only_the_wake_counter_without_admitting_anyone() {
        let clones = Clones::new();
        let woken = clones.wakes();
        let registered = clones.registrations();
        clones.wake();
        assert!(woken.has_changed().unwrap());
        assert!(!registered.has_changed().unwrap());
        assert!(!clones.admits("instance-7"));
    }

    #[test]
    fn registering_moves_both_counters_the_forwarder_waits_on() {
        let clones = Clones::new();
        let mut registered = clones.registrations();
        let mut woken = clones.wakes();
        assert!(!registered.has_changed().unwrap());
        clones.register(7);
        assert!(registered.has_changed().unwrap());
        assert!(woken.has_changed().unwrap());
        registered.mark_unchanged();
        woken.mark_unchanged();
        clones.revoke(7);
        assert!(!registered.has_changed().unwrap());
        assert!(!woken.has_changed().unwrap());
    }

    /// An idle node follows no guards; the first clone starts the follower and the last one leaving idles it again.
    #[test]
    fn guards_are_followed_only_while_a_clone_exists() {
        let clones = Clones::new();
        assert!(!clones.follows_guards());
        clones.wake();
        assert!(!clones.follows_guards());
        clones.register(7);
        assert!(clones.follows_guards());
        clones.revoke(7);
        assert!(!clones.follows_guards());
    }

    #[test]
    fn a_repeated_failure_warns_once_per_change() {
        let mut warned = WarnOnce::default();
        assert!(warned.first("request timed out"));
        assert!(!warned.first("request timed out"));
        assert!(!warned.first("request timed out"));
        assert!(warned.first("no responders"));
        assert!(warned.first("request timed out"));
        warned.clear();
        assert!(warned.first("request timed out"));
    }
}
