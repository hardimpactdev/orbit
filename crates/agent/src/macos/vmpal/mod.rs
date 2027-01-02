//! macOS VMPal clone lifecycle covering creation, sleep, wake, destruction and startup reconciliation. The task orders
//! (`instance.task_sync`, `instance.task_merge_base`, `instance.check`, `instance.task_verify`, `instance.task_export`) run in the clone through
//! `vmpal exec` and `vmpal cp`.
//!
//! A task Instance on a Mac is a VMPal clone of a validated `vm_template`, named `orbit-task-<instance_id>`, in
//! VMPal's `shared` (NAT) network mode with the guest's Conn Server forwarded to the Hub's `conn.port` on loopback,
//! and published on `conn.listen` at that port by the agent's private route ([`route`]). VMPal
//! addresses every VM by name: `clone <template> --name <clone>` and `delete <clone> --force --permanently`. The guest
//! holds no WireGuard, enrollment or GitHub credentials.
//!
//! Command building, JSON parsing, validation, VM-limit detection, the orphan diff and every task order are plain code over
//! the [`lifecycle::Host`] trait, so they build and test on Linux too; only [`system`] touches the machine.
//!
//! Before orders or route recovery, reconcile only stopped task clones with trusted local reservations.
//! The Node's complete Instance inventory includes parked and in-flight VMs. The Conn relay inventory
//! omits these and must never authorize deletion.

// On Linux this module builds only for its tests, which leaves the macOS-only entry points unused.
#![cfg_attr(not(target_os = "macos"), allow(dead_code))]

mod check;
mod cli;
mod export;
mod git;
pub(super) mod guest;
mod lifecycle;
mod link;
mod names;
mod parse;
mod ports;
mod route;
mod scratch;
#[cfg(all(test, target_os = "macos"))]
mod smoke;
#[cfg(test)]
mod smoke_git;
#[cfg(test)]
mod startup_tests;
mod system;
pub(crate) mod tunnel;

use std::net::{Ipv4Addr, SocketAddrV4};
use std::path::Path;
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use orbit_proto::{ActionError, instance_inventory};
use serde_json::Value;

#[cfg(test)]
pub(crate) use cli::{STAND_IN, StandIn, VmpalCommand};
/// Real VM routes for the tests of a drop, which covers more than VMs.
#[cfg(all(test, target_os = "macos"))]
pub(crate) use route::{Key as RouteKey, fake as fake_route};
// The Linux build of this module has no order consumer to hold a sink.
#[cfg_attr(not(target_os = "macos"), allow(unused_imports))]
pub(crate) use export::{BundleSink, JetStreamSink, LaneSink};
use git::Origin;
pub(crate) use guest::{HostSource, VmGuest};
#[cfg(all(test, target_os = "macos"))]
pub(crate) use lifecycle::CmdOutput;
use lifecycle::Services;
pub(crate) use lifecycle::Templates;
#[cfg(target_os = "macos")]
pub(super) use lifecycle::template;
pub(crate) use lifecycle::{Host, ModelFiles, Ownership, clone_address, clone_instances};
// Only the macOS agent's UDP relay wiring (`clones.rs`) looks clone ownership up from outside.
#[cfg(target_os = "macos")]
pub(crate) use lifecycle::clone_ownership;
#[cfg(test)]
pub(crate) use lifecycle::{create as create_guest, fake};
pub(crate) use link::Links;
#[cfg(target_os = "macos")]
pub(crate) use link::dir as link_dir;
pub(crate) use ports::{MIN_PORT, Ports, Reservation};
use route::Key;
pub(crate) use route::Routes;
pub(crate) use system::SystemHost;
#[cfg(target_os = "macos")]
pub(crate) use tunnel::tunnel_admit;
#[cfg(all(test, target_os = "macos"))]
pub(crate) use {route::Admitter, tunnel::TunnelAdmitter, tunnel::tests as tunnel_tests};

/// The host side of VMPal's `shared` NAT network: the address clones reach the host on.
pub(crate) const BRIDGE: Ipv4Addr = Ipv4Addr::new(192, 168, 64, 1);
/// The internet door on the same bridge as the services forwarder.
pub(super) const INTERNET: SocketAddrV4 = SocketAddrV4::new(BRIDGE, orbit_proxy::PORT);

/// What the Conn relay needs of this Mac's guests, and the workspace it finds in them.
#[cfg_attr(not(target_os = "macos"), allow(unused_imports))]
pub(crate) use guest::GUEST_CONN_WORKSPACE_ROOT;
pub(crate) type SystemGuest = VmGuest<RunAs>;

/// Resolves the account that owns the VMs for each run.
pub(crate) struct RunAs(Box<dyn Fn() -> Result<Option<u32>, String> + Send + Sync>);

impl HostSource for RunAs {
    fn host(&self) -> Result<Box<dyn Host>, String> {
        (self.0)().map(|run_as| Box::new(SystemHost::new(run_as)) as Box<dyn Host>)
    }
}

/// The Conn relay's access to the clones: `run_as` names the uid that owns them, as in [`create`].
pub(crate) fn guest(
    state_dir: &Path,
    run_as: impl Fn() -> Result<Option<u32>, String> + Send + Sync + 'static,
) -> SystemGuest {
    VmGuest::new(RunAs(Box::new(run_as)), Ports::new(state_dir))
}

/// One VM operation at a time: the host runs at most 2 VMs.
static VM_OPERATIONS: Mutex<()> = Mutex::new(());

fn operations() -> &'static Mutex<()> {
    #[cfg(test)]
    if let Some(host) = STAND_IN.get() {
        return &host.operations;
    }
    &VM_OPERATIONS
}

pub(super) fn exclusive() -> MutexGuard<'static, ()> {
    operations()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

fn done(elapsed: Duration) -> Value {
    orbit_proto::phases::entry(orbit_proto::phases::State::Done, elapsed)
}

/// Runs a macOS `instance.create` order. `run_as` is the `primary_user`'s uid under the root daemon. `model` admits the
/// clone's AI forwarder identity and answers its model files; the caller revokes that identity when the create fails.
///
/// The Instance's private endpoint `conn.listen:conn.port` is held before the clone is made, so an unsafe or occupied
/// endpoint refuses the order before anything else runs. It refuses every connection until the create has shown that
/// VMPal's forward reaches this clone's own Conn Server; only then does it forward, and the create answers only once
/// the server answers through it. The clone's forward port, the endpoint and the server's environment id are then reserved, so the relay
/// can reach the server and a restart can publish it again. An order with `remote_control.port` holds a second endpoint
/// on the same address at that port the same way, forwarding to the guest's Remote Control, and it is reserved with the
/// first. Before the clone is configured the Instance's state link socket listens ([`link`]), owned by `run_as`, and
/// `Configure` forwards the guest's vsock port into it. A failed create leaves no VM, no route, no link socket and no
/// reservation.
pub(crate) fn create(
    run_as: Option<u32>,
    state_dir: &Path,
    routes: &Routes,
    links: &Links,
    model: &lifecycle::ModelProvider<'_>,
    params: &Value,
) -> Result<Value, ActionError> {
    let wait = Instant::now();
    let _exclusive = exclusive();
    #[cfg(target_os = "macos")]
    template::allow_task(state_dir)?;
    let lock_wait = wait.elapsed();
    let origin = git::MirrorOrigin::new(state_dir);
    let environment = |port: u16| {
        orbit_agent::conn_guest::environment(std::net::SocketAddrV4::new(
            std::net::Ipv4Addr::LOCALHOST,
            port,
        ))
    };
    let services = Services {
        model,
        environment: &environment,
        origin: &origin,
        owner: run_as,
        state: state_dir,
        vm_link: None,
    };
    let mut receipt = reserving(
        &SystemHost::new(run_as),
        &Ports::new(state_dir),
        routes,
        links,
        &services,
        params,
    )?;
    receipt["phases"]["lock_wait"] = done(lock_wait);
    Ok(receipt)
}

/// The blocking worker shares a single budget across discovery, the Hub read and deletion.
pub(super) struct TaskSweep<'a> {
    pub host: &'a dyn Host,
    pub cancel: &'a tokio_util::sync::CancellationToken,
    pub deadline: Instant,
    pub state_dir: &'a Path,
    pub routes: &'a Routes,
    pub links: &'a Links,
}

/// Startup must not queue behind a long-running VM operation or recover a poisoned lock.
pub(super) fn try_exclusive() -> Result<MutexGuard<'static, ()>, String> {
    operations()
        .try_lock()
        .map_err(|_| "VM operations unavailable".to_owned())
}

/// Runs on a blocking worker, holding the same guard as create until all cleanup has settled. `fetch` brings the Hub's answer to
/// one [`instance_inventory::Request`] of `node`, who the agent is there.
pub(super) fn reconcile_task_orphans(
    _guard: MutexGuard<'static, ()>,
    sweep: &TaskSweep<'_>,
    node: &str,
    fetch: impl FnOnce(Vec<u8>) -> Result<Vec<u8>, String>,
) -> Result<Vec<u64>, String> {
    lifecycle::reconcile_orphans(sweep, || {
        let request = instance_inventory::Request::fresh();
        let reply = fetch(serde_json::to_vec(&request).map_err(|e| e.to_string())?)?;
        request.validate(node, &reply).map_err(str::to_owned)
    })
}

/// Deletes the converge work and verify clones an earlier agent process left behind, at agent startup. Task clones,
/// templates and user VMs stay. Holds the VM operation lock, so no create or destroy runs meanwhile. Setting `cancel`
/// kills the running VMPal command and fails the rest at once.
pub(crate) fn sweep_converge_orphans(
    run_as: Option<u32>,
    cancel: Arc<AtomicBool>,
) -> Result<Vec<String>, String> {
    // A create can hold the lock for minutes. Honour cancellation before
    // queueing, as well as in SystemHost when each command runs.
    if cancel.load(std::sync::atomic::Ordering::Acquire) {
        return Err("cancelled".into());
    }
    let _exclusive = exclusive();
    lifecycle::sweep_converge_orphans(&SystemHost::with_cancel(run_as, Some(cancel)))
}

/// How long the node state waits for VMPal's list of templates: well inside the state's freshness window and the
/// `node.doctor` deadline.
const TEMPLATE_LIST_LIMIT: Duration = Duration::from_secs(5);

/// The sealed templates this Mac holds, with what refreshes recorded in `state_dir`, for its node state. A read-only list, so it does not wait for a running create.
/// The list is killed after [`TEMPLATE_LIST_LIMIT`] or once `cancel` is set.
pub(crate) fn vm_templates(
    run_as: Option<u32>,
    state_dir: &Path,
    cancel: Arc<AtomicBool>,
) -> Result<Templates, String> {
    lifecycle::vm_templates(&template_host(run_as, cancel), state_dir)
}

/// Whether this Mac has the VMPal CLI.
pub(crate) fn installed() -> bool {
    Path::new(cli::VMPAL_CLI).is_file()
}

fn template_host(run_as: Option<u32>, cancel: Arc<AtomicBool>) -> SystemHost {
    SystemHost::with_cancel(run_as, Some(cancel)).capped(TEMPLATE_LIST_LIMIT)
}

pub(crate) fn sleep(
    run_as: Option<u32>,
    routes: &Routes,
    params: &Value,
) -> Result<Value, ActionError> {
    let _exclusive = exclusive();
    lifecycle::sleep(&SystemHost::new(run_as), routes, params)
}

pub(crate) fn wake(
    run_as: Option<u32>,
    state_dir: &Path,
    routes: &Routes,
    params: &Value,
) -> Result<Value, ActionError> {
    let _exclusive = exclusive();
    #[cfg(target_os = "macos")]
    template::allow_task(state_dir)?;
    lifecycle::wake(
        &SystemHost::new(run_as),
        &Ports::new(state_dir),
        routes,
        params,
    )
}

/// Runs a macOS `instance.wake_task` order ([`lifecycle::wake_task`]).
pub(crate) fn wake_task(
    run_as: Option<u32>,
    state_dir: &Path,
    routes: &Routes,
    params: &Value,
) -> Result<Value, ActionError> {
    let _exclusive = exclusive();
    #[cfg(target_os = "macos")]
    template::allow_task(state_dir)?;
    lifecycle::wake_task(
        &SystemHost::new(run_as),
        &Ports::new(state_dir),
        routes,
        params,
    )
}

/// Runs a macOS `instance.destroy` order: the Instance is durably marked as tearing down, its private route and
/// connections close, then the clone goes, and with it the reservation and the mark. A destroy that fails keeps both,
/// so no reconciliation or restart publishes the clone again and the destroy can be retried. The state link's listener,
/// its links and its socket close with the route.
pub(crate) fn destroy(
    run_as: Option<u32>,
    state_dir: &Path,
    routes: &Routes,
    links: &Links,
    params: &Value,
) -> Result<Value, ActionError> {
    let wait = Instant::now();
    let _exclusive = exclusive();
    let lock_wait = wait.elapsed();
    let mut receipt = releasing(
        &SystemHost::new(run_as),
        &Ports::new(state_dir),
        routes,
        links,
        &git::MirrorOrigin::new(state_dir),
        params,
    )?;
    receipt["phases"]["lock_wait"] = done(lock_wait);
    Ok(receipt)
}

/// Rechecks every active private Conn route against live tunnel evidence and closes affected listeners and streams.
/// Never acquires [`VM_OPERATIONS`] or calls VMPal, so invalidation is never blocked by long VM operations or failed
/// inventory.
pub(crate) fn revalidate_routes(routes: &Routes) -> Vec<u64> {
    routes.revalidate()
}

/// Brings the private routes in line with this Mac's trusted records: active routes are rechecked against live tunnel
/// evidence first (even when VMPal's list cannot be read), every clone VMPal lists that holds a full reservation and is
/// not tearing down gets its route once its tunnel is verified and its Conn Server names the recorded environment
/// inside the guest and through the forward, and a route whose clone or reservation is gone, or whose teardown began,
/// closes. It never removes a clone or a reservation. Every listed clone that is not tearing down also listens for its
/// state link again, owned by `run_as`, and the link sockets of clones that are gone are removed ([`Links::recover`]).
/// Answers the Instances whose routes still wait.
///
/// # Errors
/// VMPal's list cannot be read; invalidated live routes have already been closed, and no recovery runs then.
pub(crate) fn recover_routes(
    run_as: Option<u32>,
    state_dir: &Path,
    routes: &Routes,
    links: &Links,
) -> Result<Vec<u64>, String> {
    let _exclusive = exclusive();
    let host = SystemHost::new(run_as);
    let ports = Ports::new(state_dir);
    // Recheck live routes before consulting VMPal so failed inventory never keeps an invalid route open.
    routes.revalidate();
    let clones = lifecycle::clone_instances(&host)?;
    linking(&clones, &ports, links, run_as);
    recovering_listed(&host, &ports, routes, clones)
}

/// Listens for the state link of every clone in `clones` that is not tearing down, and removes the other sockets.
fn linking(clones: &[u64], ports: &Ports, links: &Links, owner: Option<u32>) {
    let live: Vec<u64> = clones
        .iter()
        .copied()
        .filter(|instance| !ports.tearing_down(*instance))
        .collect();
    links.recover(&live, owner);
}

/// The Conn relay's `conn.session_revoke` for the clone of the order's Instance, through its forward.
pub(crate) fn session_revoke(guest: &SystemGuest, params: &Value) -> Result<Value, String> {
    let p: orbit_agent::conn_guest::RevokeParams =
        serde_json::from_value(params.clone()).map_err(|e| format!("invalid params: {e}"))?;
    p.check()?;
    guest.session_revoke(&p)
}

/// `remote_control.drop_peer`: closes the live Remote Control connections from `peer_ip` to Instance `instance_id`, or
/// to every Instance when it is absent, and refuses that peer there for [`route::DROP_REFUSAL`]. Answers `{"dropped"}`.
///
/// # Errors
/// `remote_control.params_invalid` when `peer_ip` is not an IPv4 address or `instance_id` is not an Instance id.
#[cfg(test)]
pub(crate) fn drop_peer(routes: &Routes, params: &Value) -> Result<Value, ActionError> {
    drop_peer_with_host(routes, params, |_| Ok(()))
}

pub(crate) fn drop_peer_with_host(
    routes: &Routes,
    params: &Value,
    host: impl FnOnce(Ipv4Addr) -> std::io::Result<()>,
) -> Result<Value, ActionError> {
    let invalid = |message: &str| ActionError::coded("remote_control.params_invalid", message);
    let peer = params["peer_ip"]
        .as_str()
        .and_then(|ip| ip.parse::<Ipv4Addr>().ok())
        .ok_or_else(|| invalid("peer_ip must be an IPv4 address"))?;
    let instance = match &params["instance_id"] {
        Value::Null => None,
        id => Some(
            id.as_u64()
                .ok_or_else(|| invalid("instance_id must be an Instance id"))?,
        ),
    };
    // VM revocation must still take effect if the host cannot persist its block.
    let dropped = routes.drop_peer(instance, peer);
    if instance.is_none() {
        host(peer).map_err(|_| {
            ActionError::coded(
                "remote_control.revocation_failed",
                "could not persist host Remote Control revocation",
            )
        })?;
    }
    Ok(serde_json::json!({"dropped": dropped}))
}

fn reserving(
    host: &dyn Host,
    ports: &Ports,
    routes: &Routes,
    links: &Links,
    services: &Services<'_>,
    params: &Value,
) -> Result<Value, ActionError> {
    let Some(instance) = params["instance_id"].as_u64() else {
        return lifecycle::create(host, services, params);
    };
    // Nothing of an earlier attempt outlives a failed create: no route, no link socket, no reservation.
    let abandon = |error: ActionError| -> ActionError {
        routes.close(instance);
        links.close(instance);
        match ports.release(instance) {
            Ok(()) => error,
            Err(cleanup) => ActionError::from_parts(
                format!(
                    "{}; cannot remove the Conn forward port: {cleanup}",
                    error.message()
                ),
                Some(error.code().to_owned()),
                Some("cleanup".into()),
            ),
        }
    };
    let hold = Instant::now();
    let held = endpoint(params).and_then(|at| {
        hold_route(routes, instance, at)?;
        let remote_control = remote_control_endpoint(params, at)?;
        if let Some(rc) = remote_control {
            hold_route(routes, Key::remote_control(instance), rc)?;
        }
        Ok((at, remote_control))
    });
    let (at, remote_control) = match held {
        Ok(held) => held,
        Err(error) => return Err(abandon(error)),
    };
    let socket = match links.listen(instance, services.owner) {
        Ok(socket) => socket,
        Err(error) => {
            return Err(abandon(ActionError::from_parts(
                format!("cannot listen for the VM state link: {error}"),
                None,
                Some("network".into()),
            )));
        }
    };
    let held = hold.elapsed();
    let services = Services {
        vm_link: Some(&socket),
        ..*services
    };
    // The create checks that the forward answers the id the clone's server names inside the guest.
    let mut created = lifecycle::create(host, &services, params).map_err(abandon)?;
    let environment = created["conn"]["environment_id"]
        .as_str()
        .unwrap_or_default()
        .to_owned();
    let route = Instant::now();
    let ready = routes
        .activate(instance)
        .and_then(|()| route::same_environment(at, &environment))
        .map_err(|e| format!("the advertised Conn endpoint {at} is not usable: {e}"))
        .and_then(|()| match remote_control {
            Some(rc) => routes
                .activate(Key::remote_control(instance))
                .map_err(|e| format!("the Remote Control endpoint {rc} is not usable: {e}")),
            None => Ok(()),
        })
        .and_then(|()| {
            created["phases"]["route"] = done(held + route.elapsed());
            let reserve = Instant::now();
            let reservation = Reservation {
                port: at.port(),
                listen: *at.ip(),
                environment,
                remote_control: remote_control.map(|rc| rc.port()),
            };
            ports
                .reserve(instance, &reservation)
                .map_err(|e| format!("cannot record the Conn forward port: {e}"))?;
            created["phases"]["reserve"] = done(reserve.elapsed());
            Ok(())
        });
    match ready {
        Ok(()) => Ok(created),
        Err(reason) => {
            routes.close(instance);
            Err(abandon(cleanup_after(
                host,
                services.origin,
                instance,
                reason,
            )))
        }
    }
}

/// The advertised private endpoint the order names: `conn.listen` at `conn.port`.
fn endpoint(params: &Value) -> Result<SocketAddrV4, ActionError> {
    let listen: Ipv4Addr = params["conn"]["listen"]
        .as_str()
        .and_then(|listen| listen.parse().ok())
        .ok_or_else(|| {
            ActionError::coded(
                "validation.failed",
                "conn.listen must be the node's private IPv4 address",
            )
        })?;
    let port = params["conn"]["port"]
        .as_u64()
        .and_then(|port| u16::try_from(port).ok())
        .filter(|port| *port >= MIN_PORT)
        .ok_or_else(|| {
            ActionError::coded(
                "validation.failed",
                format!(
                    "conn.port must be {MIN_PORT} or higher: the host binds it without privilege"
                ),
            )
        })?;
    Ok(SocketAddrV4::new(listen, port))
}

/// The private endpoint of the guest's Remote Control the order names: `conn.listen` at `remote_control.port`, or
/// none when the order reserves no Remote Control.
fn remote_control_endpoint(
    params: &Value,
    conn: SocketAddrV4,
) -> Result<Option<SocketAddrV4>, ActionError> {
    let remote_control = &params["remote_control"];
    if remote_control.is_null() {
        return Ok(None);
    }
    let port = remote_control["port"]
        .as_u64()
        .and_then(|port| u16::try_from(port).ok())
        .filter(|port| *port >= MIN_PORT && *port != conn.port())
        .ok_or_else(|| {
            ActionError::coded(
                "validation.failed",
                format!("remote_control.port must be {MIN_PORT} or higher and not conn.port"),
            )
        })?;
    Ok(Some(SocketAddrV4::new(*conn.ip(), port)))
}

/// Holds one of the Instance's endpoints. An unsafe address is the order's fault; anything else is the host's.
fn hold_route(routes: &Routes, key: impl Into<Key>, at: SocketAddrV4) -> Result<(), ActionError> {
    routes.hold(key, at).map_err(|error| {
        if error.starts_with("conn.listen_unsafe") {
            ActionError::coded("validation.failed", error)
        } else {
            ActionError::from_parts(error, None, Some("network".into()))
        }
    })
}

fn releasing(
    host: &dyn Host,
    ports: &Ports,
    routes: &Routes,
    links: &Links,
    origin: &dyn Origin,
    params: &Value,
) -> Result<Value, ActionError> {
    let teardown = Instant::now();
    let instance = params["instance_id"].as_u64();
    if let Some(instance) = instance {
        // The mark comes first: once the route closes, nothing may publish the clone again.
        ports.begin_teardown(instance).map_err(|error| {
            ActionError::from_parts(
                format!("cannot record the teardown: {error}"),
                None,
                Some("cleanup".into()),
            )
        })?;
        routes.close(instance);
        links.close(instance);
    }
    let teardown = teardown.elapsed();
    let mut removed = lifecycle::destroy(host, origin, params)?;
    if let Some(instance) = instance {
        removed["phases"]["teardown"] = done(teardown);
        let release_start = Instant::now();
        release(ports, instance)?;
        removed["phases"]["release"] = done(release_start.elapsed());
    }
    Ok(removed)
}

#[cfg(test)]
fn recovering(host: &dyn Host, ports: &Ports, routes: &Routes) -> Result<Vec<u64>, String> {
    // Recheck live routes before consulting VMPal so failed inventory never keeps an invalid route open.
    routes.revalidate();
    let clones = lifecycle::clone_instances(host)?;
    recovering_listed(host, ports, routes, clones)
}

/// [`recover_routes`] once VMPal listed `clones`.
fn recovering_listed(
    host: &dyn Host,
    ports: &Ports,
    routes: &Routes,
    clones: Vec<u64>,
) -> Result<Vec<u64>, String> {
    for instance in routes.instances() {
        // An Instance's routes open and close together: one left without the other is closed and recovered whole.
        let complete = ports.reservation(instance).is_some_and(|reservation| {
            routes.at(instance).is_some()
                && reservation.remote_control.is_none()
                    == routes.at(Key::remote_control(instance)).is_none()
        });
        if !clones.contains(&instance) || !complete || ports.tearing_down(instance) {
            routes.close(instance);
        }
    }
    let open = routes.instances();
    let mut candidates = Vec::new();
    for instance in clones.into_iter().filter(|id| !open.contains(id)) {
        if ports.tearing_down(instance) {
            continue;
        }
        let Some(reservation) = ports.reservation(instance) else {
            tracing::warn!(
                instance,
                "the clone records no private Conn endpoint; it is reachable only through Orbit's relay"
            );
            continue;
        };
        candidates.push((instance, reservation));
    }
    if candidates.is_empty() {
        return Ok(Vec::new());
    }
    let addrs: Vec<Ipv4Addr> = candidates.iter().map(|(_, res)| res.listen).collect();
    let admitted = routes.check_batch(&addrs);
    let mut waiting = Vec::new();
    for (instance, reservation) in candidates {
        if let Some(Err(error)) = admitted.get(&reservation.listen) {
            tracing::warn!(instance, %error, "the Conn private route waits");
            waiting.push(instance);
            continue;
        }
        let recovered = lifecycle::guest_environment(host, &names::clone_name(instance), 2)
            .and_then(|inside| {
                if inside.id == reservation.environment {
                    Ok(())
                } else {
                    Err(format!(
                        "conn.environment_mismatch: the clone of instance {instance} names another environment"
                    ))
                }
            })
            .and_then(|()| open_private_routes(routes, instance, &reservation));
        if let Err(error) = recovered {
            routes.close(instance);
            tracing::warn!(instance, %error, "the private routes wait");
            waiting.push(instance);
        }
    }
    Ok(waiting)
}

/// The guest has proved its identity. Check the loopback forward before publishing either service.
fn open_private_routes(
    routes: &Routes,
    instance: u64,
    reservation: &Reservation,
) -> Result<(), String> {
    if routes.at(instance) == Some(reservation.private()) {
        route::same_environment(
            SocketAddrV4::new(Ipv4Addr::LOCALHOST, reservation.port),
            &reservation.environment,
        )?;
    } else {
        routes.recover(instance, reservation.private(), &reservation.environment)?;
    }
    // Configure pinned both forwards together.
    let key = Key::remote_control(instance);
    if let Some(rc) = reservation.remote_control()
        && routes.at(key) != Some(rc)
    {
        routes.open(key, rc)?;
    }
    Ok(())
}

fn release(ports: &Ports, instance: u64) -> Result<(), ActionError> {
    ports.release(instance).map_err(|error| {
        ActionError::from_parts(
            format!("cannot remove the Conn forward port: {error}"),
            None,
            Some("cleanup".into()),
        )
    })
}

/// A VM that runs without a recorded port is unreachable: remove it, so the order's retry starts clean.
fn cleanup_after(
    host: &dyn Host,
    origin: &dyn Origin,
    instance: u64,
    reason: String,
) -> ActionError {
    let removal = lifecycle::destroy(host, origin, &serde_json::json!({"instance_id": instance}));
    let detail = match removal {
        Ok(_) => reason,
        Err(error) => format!("{reason}; the clone is still there: {}", error.message()),
    };
    ActionError::from_parts(detail, None, Some("network".into()))
}

// The task orders below run in a booted clone and take no part in the lifecycle's one-at-a-time rule: a check runs for up
// to an hour, and the tasks of two clones run side by side.

/// Runs a macOS `instance.task_verify` order.
pub(crate) fn task_verify(run_as: Option<u32>, params: &Value) -> Result<Value, ActionError> {
    git::verify(&SystemHost::new(run_as), params)
}

/// Runs a macOS `instance.check` order.
pub(crate) fn check(run_as: Option<u32>, params: &Value) -> Result<Value, ActionError> {
    check::run(&SystemHost::new(run_as), params)
}

pub(crate) fn task_sync(
    run_as: Option<u32>,
    state_dir: &Path,
    params: &Value,
) -> Result<Value, ActionError> {
    git::sync_head(
        &SystemHost::new(run_as),
        &git::MirrorOrigin::new(state_dir),
        run_as,
        params,
    )
}

/// Runs a macOS `instance.task_merge_base` order. Its mirrors live under `state_dir`.
pub(crate) fn task_merge_base(
    run_as: Option<u32>,
    state_dir: &Path,
    params: &Value,
) -> Result<Value, ActionError> {
    git::merge_base(
        &SystemHost::new(run_as),
        &git::MirrorOrigin::new(state_dir),
        run_as,
        params,
    )
}

/// Runs a macOS `instance.task_export` order, uploading the verified bundle through `sink`.
pub(crate) fn task_export(
    run_as: Option<u32>,
    sink: &dyn BundleSink,
    params: &Value,
) -> Result<Value, ActionError> {
    export::run(&SystemHost::new(run_as), run_as, sink, params)
}

#[cfg(test)]
mod tests {
    use std::net::TcpListener;

    use super::lifecycle::fake::{FakeHost, FakeOrigin, exit_error, model_files, ok};
    use super::route::fake::{
        FakeGuest, assert_holder_accepts, bind_released, claim, claim_released, claimed,
        claimed_guest, echo, ended, holder, open_stream, own_port, refused, refuses_now,
        retry_taken_port, routes_for, stand_in, status, unreachable,
    };
    use super::*;
    use serde_json::json;

    const HELD: &str = "34b47148-e42d-4eb9-ba80-136a207be51f";

    /// Link sockets in a folder of their own, served by a runtime of their own.
    struct TestLinks {
        links: Links,
        _dir: tempfile::TempDir,
        _runtime: tokio::runtime::Runtime,
    }

    impl std::ops::Deref for TestLinks {
        type Target = Links;

        fn deref(&self) -> &Links {
            &self.links
        }
    }

    fn test_links() -> TestLinks {
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .enable_all()
            .build()
            .unwrap();
        let dir = tempfile::tempdir().unwrap();
        TestLinks {
            links: Links::new(
                dir.path().to_path_buf(),
                runtime.handle().clone(),
                Arc::new(tokio::sync::Notify::new()),
            ),
            _dir: dir,
            _runtime: runtime,
        }
    }

    #[test]
    fn route_recovery_listens_for_every_listed_clone_that_is_not_tearing_down() {
        let state = tempfile::tempdir().unwrap();
        let ports = Ports::new(state.path());
        let links = test_links();
        // A socket an earlier process left for a clone that is gone.
        std::fs::create_dir_all(links.socket(9).parent().unwrap()).unwrap();
        std::fs::write(links.socket(9), b"").unwrap();
        ports.begin_teardown(8).unwrap();
        linking(&[7, 8], &ports, &links, None);
        assert!(links.socket(7).exists());
        assert!(
            !links.socket(8).exists(),
            "a clone tearing down gets no link"
        );
        assert!(!links.socket(9).exists());
        // Recovery again keeps the listener it opened.
        linking(&[7], &ports, &links, None);
        assert!(links.socket(7).exists());
        std::os::unix::net::UnixStream::connect(links.socket(7)).unwrap();
    }

    #[test]
    fn phases_match_linux_receipts_to_the_nearest_tenth() {
        assert_eq!(
            done(Duration::from_millis(1260)),
            json!({"state": "done", "seconds": 1.3, "ms": 1260})
        );
    }

    fn order(listen: Ipv4Addr, port: u16) -> Value {
        order_for(7, listen, port)
    }

    fn order_for(instance: u64, listen: Ipv4Addr, port: u16) -> Value {
        json!({
            "instance_id": instance,
            "vm_template": {"name": "mac-base"},
            "conn": {"listen": listen.to_string(), "port": port, "label": "x.shop", "title": "Shop"},
        })
    }

    /// A Mac with the template and routes that admit the stand-in private address. Its clones' servers name `env-1`
    /// inside the guest unless a test says otherwise, and the create reads the forward on real loopback sockets, where a
    /// test puts a fake guest or an unrelated service.
    struct Mac {
        host: FakeHost,
        ports: Ports,
        routes: Routes,
        /// Probed in the middle of a create, after the clone booted: whether the private endpoint reached nothing then.
        probe: std::cell::Cell<Option<SocketAddrV4>>,
        refused_during: std::cell::RefCell<Vec<bool>>,
        links: TestLinks,
        _state: tempfile::TempDir,
    }

    impl Mac {
        fn new(listen: Ipv4Addr) -> Self {
            let state = tempfile::tempdir().unwrap();
            Self {
                host: FakeHost::with_template("mac-base"),
                ports: Ports::new(state.path()),
                routes: routes_for(listen),
                probe: std::cell::Cell::new(None),
                refused_during: std::cell::RefCell::default(),
                links: test_links(),
                _state: state,
            }
        }

        fn create(&self, params: &Value) -> Result<Value, ActionError> {
            let model = |instance, address: Option<&str>| {
                if let Some(at) = self.probe.get() {
                    self.refused_during.borrow_mut().push(unreachable(at));
                }
                model_files(instance, address)
            };
            let environment = |port| {
                orbit_agent::conn_guest::environment(SocketAddrV4::new(Ipv4Addr::LOCALHOST, port))
            };
            let origin = FakeOrigin::default();
            let services = super::lifecycle::Services {
                model: &model,
                environment: &environment,
                origin: &origin,
                owner: None,
                state: Path::new("/nonexistent"),
                vm_link: None,
            };
            reserving(
                &self.host,
                &self.ports,
                &self.routes,
                &self.links,
                &services,
                params,
            )
        }

        fn destroy(&self, instance: u64) -> Result<Value, ActionError> {
            releasing(
                &self.host,
                &self.ports,
                &self.routes,
                &self.links,
                &FakeOrigin::default(),
                &json!({"instance_id": instance}),
            )
        }

        fn cloned(&self) -> bool {
            self.host
                .runs
                .borrow()
                .iter()
                .any(|run| matches!(run, super::cli::VmpalCommand::Clone { .. }))
        }
    }

    #[test]
    fn a_create_publishes_the_thread_on_the_advertised_address_and_a_destroy_removes_it() {
        let Some((_, listen)) = stand_in() else {
            return;
        };
        let (_guest, claim) = claimed(
            listen,
            || FakeGuest::start("env-1", &[HELD]),
            |guest| guest.forward.port(),
            refuses_now,
        );
        let at = claim.at;
        let port = at.port();
        let mac = Mac::new(listen);
        mac.probe.set(Some(at));
        let created = mac.create(&order(listen, port)).unwrap();
        assert_eq!(
            *mac.refused_during.borrow(),
            [true],
            "the endpoint forwards nothing while the clone is unverified"
        );
        assert_eq!(created["conn"]["environment_id"], "env-1");
        for phase in ["clone", "route", "reserve"] {
            assert_eq!(created["phases"][phase]["state"], "done");
        }
        assert_eq!(
            mac.ports.reservation(7),
            Some(Reservation {
                port,
                listen,
                environment: "env-1".into(),
                remote_control: None,
            })
        );
        // The relay's own path is unchanged: VMPal's loopback forward.
        assert_eq!(mac.ports.get(7), Some(port));
        // The guest's state link is forwarded into the Instance's socket, which listens before the clone is configured.
        let socket = mac.links.socket(7);
        assert!(socket.exists());
        let configure = mac
            .host
            .runs
            .borrow()
            .iter()
            .find(|run| matches!(run, VmpalCommand::Configure { .. }))
            .unwrap()
            .args();
        assert!(configure.windows(2).any(|w| w
            == [
                "--vsock-forward",
                &format!("5780:{}:to-mac", socket.display())
            ]));
        // A remote caller with the held session opens the thread at the advertised address and streams both ways.
        assert_eq!(status(at, "/api/threads", Some(HELD)), 200);
        let mut stream = open_stream(at, HELD);
        assert_eq!(echo(&mut stream, b"turn one"), b"turn one");
        assert_eq!(echo(&mut stream, b"turn two"), b"turn two");

        let removed = mac.destroy(7).unwrap();
        for phase in ["teardown", "delete", "mirror", "release"] {
            assert_eq!(removed["phases"][phase]["state"], "done");
        }
        assert!(ended(&mut stream), "teardown ends retained connections");
        assert!(refused(at), "teardown removes the listener");
        assert!(!socket.exists(), "teardown removes the link socket");
        assert_eq!(mac.ports.get(7), None);
        assert!(!mac.host.has_vm("orbit-task-7"));

        // The Instance's endpoint is reused by its next create at once.
        mac.create(&order(listen, port)).unwrap();
        assert_eq!(status(at, "/api/threads", Some(HELD)), 200);
        mac.destroy(7).unwrap();
        assert!(refused(at));
    }

    /// An order that also reserves Remote Control at `rc`.
    fn remote_control_order(instance: u64, listen: Ipv4Addr, port: u16, rc: u16) -> Value {
        let mut params = order_for(instance, listen, port);
        params["remote_control"] = json!({
            "port": rc,
            "hub_public_key": "BwcHBwcHBwcHBwcHBwcHBwcHBwcHBwcHBwcHBwcHBwc",
        });
        params
    }

    #[test]
    fn remote_control_create_opens_a_second_route_and_a_destroy_closes_both() {
        let Some((_, listen)) = stand_in() else {
            return;
        };
        let (_guest, claim) = claimed_guest(listen, "env-1", &[HELD]);
        // A stand-in for the guest's Remote Control behind VMPal's second loopback forward.
        let (_remote, rc_claim) = claimed_guest(listen, "env-rc", &[HELD]);
        let (at, rc_at) = (claim.at, rc_claim.at);
        let mac = Mac::new(listen);
        mac.probe.set(Some(rc_at));
        let created = mac
            .create(&remote_control_order(7, listen, at.port(), rc_at.port()))
            .unwrap();
        assert_eq!(
            *mac.refused_during.borrow(),
            [true],
            "the Remote Control endpoint forwards nothing while the clone is unverified"
        );
        assert_eq!(created["remote_control"], json!({"port": rc_at.port()}));
        let configure = mac
            .host
            .runs
            .borrow()
            .iter()
            .find(|run| matches!(run, VmpalCommand::Configure { .. }))
            .unwrap()
            .args();
        assert!(
            configure
                .windows(2)
                .any(|w| w == ["--forward", &format!("{}:3780", rc_at.port())])
        );
        assert_eq!(
            mac.ports.reservation(7),
            Some(Reservation {
                port: at.port(),
                listen,
                environment: "env-1".into(),
                remote_control: Some(rc_at.port()),
            })
        );
        assert_eq!(mac.routes.at(Key::remote_control(7)), Some(rc_at));
        assert_eq!(mac.routes.instances(), [7]);
        // Both endpoints forward to their own loopback forward.
        assert_eq!(status(at, "/api/threads", Some(HELD)), 200);
        let mut rc_stream = open_stream(rc_at, HELD);
        assert_eq!(echo(&mut rc_stream, b"screen"), b"screen");

        mac.destroy(7).unwrap();
        assert!(
            ended(&mut rc_stream),
            "teardown ends Remote Control connections"
        );
        assert!(refused(at));
        assert!(
            refused(rc_at),
            "teardown removes the Remote Control listener"
        );
        assert_eq!(mac.ports.reservation(7), None);
        assert!(mac.routes.instances().is_empty());
    }

    #[test]
    fn sleep_and_frozen_sleep_keep_identity_and_links_for_wake() {
        let (_, listen) = stand_in().expect("private IPv4 address for the Mac route test");
        let (_guest, conn) = claimed_guest(listen, "env-1", &[HELD]);
        let (_remote, rc) = claimed_guest(listen, "env-rc", &[HELD]);
        let mac = Mac::new(listen);
        mac.create(&remote_control_order(
            7,
            listen,
            conn.at.port(),
            rc.at.port(),
        ))
        .unwrap();
        let reservation = mac.ports.reservation(7).unwrap();
        for frozen in [false, true] {
            mac.host.runs.borrow_mut().clear();
            if frozen {
                mac.host.answer("stop", exit_error("VM is already stopped"));
            }
            lifecycle::sleep(
                &mac.host,
                &mac.routes,
                &json!({"instance_id":7,"freeze_only":frozen,"web":{}}),
            )
            .unwrap();
            assert_eq!(mac.host.runs.borrow()[0].args(), ["stop", "orbit-task-7"]);
            assert!(mac.routes.instances().is_empty());
            assert!(refused(conn.at) && refused(rc.at));
            assert_eq!(mac.ports.reservation(7).unwrap(), reservation);
            std::os::unix::net::UnixStream::connect(mac.links.socket(7)).unwrap();

            mac.host.runs.borrow_mut().clear();
            if frozen {
                mac.host.answer("start", exit_error("VM didn't start"));
                mac.host.answer("exec", exit_error("not ready"));
            }
            mac.host.answer(
                "status",
                lifecycle::fake::ok(
                    r#"{"state":"running","vm":{"internetAddress":"192.168.64.10"}}"#,
                ),
            );
            let output = lifecycle::wake(
                &mac.host,
                &mac.ports,
                &mac.routes,
                &json!({
                    "instance_id":7,"web":true,"dev_env":{},"websocket_env":{},"address":"ignored"
                }),
            )
            .unwrap();
            assert_eq!(output["address"], "192.168.64.10");
            let commands = mac
                .host
                .runs
                .borrow()
                .iter()
                .map(|run| run.args().join(" "))
                .collect::<Vec<_>>()
                .join("\n");
            assert!(!commands.contains("/opt/conn-server/state") && !commands.contains("rm -rf"));
            if frozen {
                assert_eq!(
                    mac.host.words(),
                    ["start", "start", "status", "exec", "exec", "exec"]
                );
                assert!(
                    commands.contains("launchctl kickstart ") && !commands.contains("kickstart -k")
                );
            } else {
                assert_eq!(mac.host.words(), ["start", "status", "exec"]);
            }
            assert_eq!(status(conn.at, "/api/threads", Some(HELD)), 200);
            assert_eq!(status(rc.at, "/api/threads", Some(HELD)), 200);
        }
    }

    /// Submits `receipt` through the guest's installed helper in `checkout`: the stored receipt, or the refusal.
    fn submit(helper: &Path, checkout: &Path, receipt: &Value) -> Result<Value, String> {
        use std::io::Write;
        let mut child = std::process::Command::new(helper)
            .arg("round")
            .current_dir(checkout)
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        let mut input = child.stdin.take().unwrap();
        input.write_all(receipt.to_string().as_bytes()).unwrap();
        drop(input);
        let output = child.wait_with_output().unwrap();
        if !output.status.success() {
            return Err(String::from_utf8(output.stderr).unwrap());
        }
        let stored = std::fs::read(checkout.join(".git/orbit/receipts/round.json")).unwrap();
        Ok(serde_json::from_slice(&stored).unwrap())
    }

    /// A clone from before finding outcomes sleeps with F1 open. Its next task wake replaces the stale tools, whichever
    /// they are, and nothing else. A wake that cannot opens no route, stops the clone and leaves it to the next one.
    #[test]
    fn mac_task_wake_refreshes_review_tools() {
        use std::os::unix::fs::PermissionsExt;
        let current = std::fs::read_to_string(
            Path::new(env!("CARGO_MANIFEST_DIR")).join("../ext-tasks/src/receipt/orbit-receipt"),
        )
        .unwrap();
        // The helper as it was before the verdict had `finding_outcomes`.
        let stale = current.replace(
            r#""blocking_findings", "finding_outcomes""#,
            r#""blocking_findings""#,
        );
        assert_ne!(stale, current);
        let order = json!({"instance_id": 7, "agent_home_files": [
            {"path": ".orbit/receipt/SKILL.md", "content": "Report outcomes.\n", "executable": false},
            {"path": ".orbit/orbit-receipt", "content": current, "executable": true},
        ]});

        let checkout = tempfile::tempdir().unwrap();
        let git = |args: &[&str]| {
            let output = std::process::Command::new("git")
                .args(["-c", "user.name=t", "-c", "user.email=t@example.org"])
                .args(args)
                .current_dir(checkout.path())
                .output()
                .unwrap();
            assert!(output.status.success(), "git {args:?}: {output:?}");
            String::from_utf8(output.stdout).unwrap().trim().to_owned()
        };
        git(&["init", "-q"]);
        git(&["commit", "-q", "--allow-empty", "-m", "candidate"]);
        let candidate = git(&["rev-parse", "HEAD"]);
        let verdict = json!({
            "verdict": "changes_requested",
            "commit": candidate,
            "blocking_findings": [],
            "finding_outcomes": [
                {"id": "F1", "outcome": "still_blocking", "evidence": "The second caller skips the lock."},
            ],
        });

        let (_, listen) = stand_in().expect("private IPv4 address for the Mac route test");
        let (_guest, conn) = claimed_guest(listen, "env-1", &[HELD]);
        for (old_helper, old_conn, failure) in [
            (true, true, None),
            (true, false, None),
            (false, true, None),
            (
                true,
                false,
                Some(("helper", "the receipt helper is out of date")),
            ),
            (
                false,
                true,
                Some(("archive-failure", "cannot archive the host Conn Server")),
            ),
            (
                false,
                true,
                Some(("verify-failure", "signature verification failed")),
            ),
            (
                true,
                true,
                Some(("second-move", "cannot replace Conn Server")),
            ),
            (
                false,
                false,
                Some(("other-process", "running Conn Server does not match")),
            ),
        ] {
            let case = format!("helper {old_helper}, conn {old_conn}, {failure:?}");
            let home = tempfile::tempdir().unwrap();
            let write = |path: &str, content: &str, mode: u32| {
                let path = home.path().join(path);
                std::fs::create_dir_all(path.parent().unwrap()).unwrap();
                std::fs::write(&path, content).unwrap();
                std::fs::set_permissions(&path, std::fs::Permissions::from_mode(mode)).unwrap();
                path
            };
            write(".orbit/receipt/SKILL.md", "Report outcomes.\n", 0o600);
            let model = write(
                ".config/orbit/model.env",
                "ROUTER_TOKEN=placeholder-7\n",
                0o600,
            );
            let server = if old_conn { "template" } else { "released" };
            let server = write(guest::GUEST_CONN_USER_BINARY, server, 0o755);
            let helper = home.path().join(".orbit/orbit-receipt");
            let install_helper = || {
                let content = if old_helper { &stale } else { &current };
                write(".orbit/orbit-receipt", content, 0o700);
            };
            install_helper();
            if old_helper {
                let refused = submit(&helper, checkout.path(), &verdict).unwrap_err();
                assert!(
                    refused.contains("finding_outcomes: unknown field"),
                    "{refused}"
                );
            }

            let mut mac = Mac::new(listen);
            mac.host.guest_home = Some(home.path().into());
            mac.host.conn_home = Some(home.path().into());
            let reservation = Reservation {
                port: conn.at.port(),
                listen,
                environment: "env-1".into(),
                remote_control: None,
            };
            mac.ports.reserve(7, &reservation).unwrap();
            let wake = || {
                mac.host.runs.borrow_mut().clear();
                mac.host.copies.borrow_mut().clear();
                lifecycle::wake_task(&mac.host, &mac.ports, &mac.routes, &order)
            };

            if let Some((failure, reason)) = failure {
                let broken = home.path().join(failure);
                if failure == "helper" {
                    std::fs::remove_file(&helper).unwrap();
                    std::fs::create_dir(&helper).unwrap();
                } else {
                    std::fs::write(&broken, "").unwrap();
                }
                let error = wake().unwrap_err();
                assert_eq!(error.code(), "conn.unready", "{case}");
                assert!(error.message().contains(reason), "{case}: {error:?}");
                assert!(!error.message().contains("secret"), "{case}: {error:?}");
                assert_eq!(mac.host.words().last().unwrap(), "stop", "{case}");
                assert!(mac.routes.instances().is_empty(), "{case}");
                assert_eq!(mac.ports.reservation(7).unwrap(), reservation, "{case}");
                // A failed replacement leaves the old bundle, and no archive or staging folder beside it.
                let apps = std::fs::read_dir(home.path().join("Applications")).unwrap();
                assert_eq!(apps.count(), 1, "{case}");
                assert!(server.is_file(), "{case}");
                assert!(
                    !std::fs::read_dir(home.path()).unwrap().any(|entry| {
                        entry
                            .unwrap()
                            .file_name()
                            .to_string_lossy()
                            .starts_with("orbit-")
                    }),
                    "{case}"
                );
                if failure == "helper" {
                    std::fs::remove_dir(&helper).unwrap();
                    install_helper();
                } else {
                    std::fs::remove_file(&broken).unwrap();
                }
            }

            let output = wake().unwrap_or_else(|error| panic!("{case}: {error:?}"));
            assert_eq!(output["running"], true);
            assert_eq!(std::fs::read_to_string(&helper).unwrap(), current, "{case}");
            assert_eq!(
                std::fs::read_to_string(&server).unwrap(),
                "released",
                "{case}"
            );
            assert_eq!(status(conn.at, "/api/threads", Some(HELD)), 200, "{case}");
            // The guest and Conn identity, the model credential and the checkout are the ones it slept with.
            assert_eq!(mac.ports.reservation(7).unwrap(), reservation);
            assert_eq!(
                std::fs::read_to_string(&model).unwrap(),
                "ROUTER_TOKEN=placeholder-7\n"
            );
            assert_eq!(git(&["rev-parse", "HEAD"]), candidate);
            if failure.is_none() {
                assert_eq!(
                    mac.host.copies.borrow().len(),
                    usize::from(old_helper),
                    "{case}"
                );
                let runs = mac.host.runs.borrow();
                let restarts: Vec<_> = runs
                    .iter()
                    .map(VmpalCommand::args)
                    .filter(|args| args.iter().any(|arg| arg.contains("kickstart")))
                    .collect();
                assert_eq!(restarts.len(), usize::from(old_conn), "{case}");
                assert!(restarts.iter().all(|args| args.last().unwrap() == "keep"));
                assert!(runs.iter().all(|run| !matches!(
                    run,
                    VmpalCommand::Clone { .. } | VmpalCommand::Exec { cwd: Some(_), .. }
                )));
            }
            assert_eq!(
                submit(&helper, checkout.path(), &verdict).unwrap()["finding_outcomes"],
                verdict["finding_outcomes"]
            );
            let mut silent = verdict.clone();
            silent.as_object_mut().unwrap().remove("finding_outcomes");
            submit(&helper, checkout.path(), &silent).unwrap_err();

            // An order that names no file proves nothing about the tools, so it starts nothing.
            mac.host.runs.borrow_mut().clear();
            let empty = json!({"instance_id": 7, "agent_home_files": []});
            let error =
                lifecycle::wake_task(&mac.host, &mac.ports, &mac.routes, &empty).unwrap_err();
            assert_eq!(error.code(), "validation.failed");
            assert!(mac.host.runs.borrow().is_empty());

            // The next wake finds a current pair: it compares the files, the bundle and the running server only.
            lifecycle::sleep(&mac.host, &mac.routes, &json!({"instance_id": 7})).unwrap();
            wake().unwrap();
            assert_eq!(
                mac.host.words(),
                ["start", "status", "exec", "exec", "exec", "exec"],
                "{case}"
            );
            assert!(mac.host.copies.borrow().is_empty());
            mac.routes.close(7);
        }
    }

    #[test]
    fn wake_stops_on_failed_readiness_or_partial_route_publication() {
        let (_, listen) = stand_in().expect("private IPv4 address for the Mac route test");
        let (_guest, conn) = claimed_guest(listen, "env-1", &[HELD]);
        let (_holder, held) = holder(listen).unwrap();
        let mac = Mac::new(listen);
        let reservation = Reservation {
            port: conn.at.port(),
            listen,
            environment: "env-1".into(),
            remote_control: Some(held.port()),
        };
        mac.ports.reserve(7, &reservation).unwrap();
        for (answer, reason) in [
            (Some(Ok("other".into())), "different Conn environment"),
            (Some(Err("timeout".into())), "timeout"),
            (None, "conn.listen_conflict"),
        ] {
            mac.host.runs.borrow_mut().clear();
            mac.host.guest_environment.replace(answer);
            let error = lifecycle::wake(
                &mac.host,
                &mac.ports,
                &mac.routes,
                &json!({"instance_id":7}),
            )
            .unwrap_err();
            assert_eq!(error.code(), "conn.unready");
            assert!(error.message().contains(reason), "{error:?}");
            assert_eq!(
                mac.host.runs.borrow().last().unwrap().args(),
                ["stop", "orbit-task-7"]
            );
            assert!(mac.routes.instances().is_empty());
            assert_eq!(mac.ports.reservation(7).unwrap(), reservation);
        }
        // Only the final attempt consumes the test's bound Conn socket and then closes it on rollback.
        assert!(refused(conn.at));
    }

    #[test]
    fn wake_retries_only_transient_start_failures_and_stops_retrying() {
        let mac = Mac::new(Ipv4Addr::LOCALHOST);
        mac.ports
            .reserve(
                7,
                &Reservation {
                    port: 51001,
                    listen: Ipv4Addr::LOCALHOST,
                    environment: "env-1".into(),
                    remote_control: None,
                },
            )
            .unwrap();
        let wake = || {
            lifecycle::wake(
                &mac.host,
                &mac.ports,
                &mac.routes,
                &json!({"instance_id":7}),
            )
            .unwrap_err()
        };
        mac.host.answer(
            "start",
            exit_error("didn't start: VZErrorVirtualMachineLimitExceeded"),
        );
        assert_eq!(wake().code(), "instance.vm_limit_reached");
        assert_eq!(mac.host.words(), ["start"]);
        mac.host.runs.borrow_mut().clear();
        for _ in 0..4 {
            mac.host.answer("start", exit_error("VM didn't start"));
        }
        assert!(wake().message().contains("didn't start"));
        assert_eq!(mac.host.words(), ["start"; 4]);
    }

    #[test]
    fn remote_control_a_failed_create_rolls_back_both_routes() {
        let Some((_, listen)) = stand_in() else {
            return;
        };
        let conn_claim = claim(SocketAddrV4::new(listen, 0)).unwrap();
        let rc_claim = claim(SocketAddrV4::new(listen, 0)).unwrap();
        let (at, rc_at) = (conn_claim.at, rc_claim.at);
        let mac = Mac::new(listen);
        mac.host
            .answer("start", super::lifecycle::fake::exit_error("boom"));
        let error = mac
            .create(&remote_control_order(7, listen, at.port(), rc_at.port()))
            .unwrap_err();
        assert_eq!(error.phase(), Some("start"));
        assert!(refused(at));
        assert!(refused(rc_at), "the Remote Control endpoint is released");
        assert!(mac.routes.instances().is_empty());
        assert_eq!(mac.ports.reservation(7), None);
        assert!(!mac.host.has_vm("orbit-task-7"));
        drop(bind_released(rc_at).expect("the Remote Control endpoint is free"));
    }

    #[test]
    fn remote_control_an_unusable_port_refuses_before_any_clone_and_releases_the_conn_endpoint() {
        let Some((_, listen)) = stand_in() else {
            return;
        };
        let mac = Mac::new(listen);
        // The create holds the Conn endpoint before it reads the Remote Control port, so each one is claimed for it: a
        // test running beside this one could otherwise take the port first and be refused in its place.
        let conn = || claim(SocketAddrV4::new(listen, 0));
        retry_taken_port(|| {
            for rc in [None, Some(json!(80)), Some(json!("x"))] {
                let claim = conn()?;
                let port = claim.at.port();
                let rc = rc.unwrap_or_else(|| json!(port));
                let mut params = order(listen, port);
                params["remote_control"] = json!({"port": rc, "hub_public_key": "x"});
                let error = mac.create(&params).unwrap_err();
                assert_eq!(error.code(), "validation.failed", "{rc}: {error:?}");
            }
            // Another process holds the Remote Control endpoint.
            let (_holder, held) = holder(listen)?;
            let taken = held.port();
            let claim = conn()?;
            let error = mac
                .create(&remote_control_order(7, listen, claim.at.port(), taken))
                .unwrap_err();
            assert!(
                error.message().contains("conn.listen_conflict")
                    && error.message().contains(&taken.to_string()),
                "{error:?}"
            );
            assert!(!mac.cloned(), "no clone for a refused endpoint");
            assert!(mac.routes.instances().is_empty());
            // The Conn endpoint is free again.
            bind_released(claim.at).map(drop)
        });
    }

    #[test]
    fn remote_control_routes_recover_at_agent_start_and_an_old_clone_gets_only_conn() {
        let Some((_, listen)) = stand_in() else {
            return;
        };
        let (_guest7, claim7) = claimed_guest(listen, "env-7", &[HELD]);
        let (_remote7, rc_claim7) = claimed_guest(listen, "env-rc", &[HELD]);
        let (_guest8, claim8) = claimed_guest(listen, "env-7", &[HELD]);
        let (at7, rc7, at8) = (claim7.at, rc_claim7.at, claim8.at);
        let state = tempfile::tempdir().unwrap();
        let ports = Ports::new(state.path());
        ports
            .reserve(
                7,
                &Reservation {
                    port: at7.port(),
                    listen,
                    environment: "env-7".into(),
                    remote_control: Some(rc7.port()),
                },
            )
            .unwrap();
        // A clone created before Remote Control had its own port: its record has three lines.
        std::fs::create_dir_all(state.path().join("conn-ports")).unwrap();
        std::fs::write(
            state.path().join("conn-ports").join("8"),
            format!("{}\n{listen}\nenv-7\n", at8.port()),
        )
        .unwrap();
        let host = FakeHost::with_template("mac-base");
        *host.guest_environment.borrow_mut() = Some(Ok("env-7".into()));
        for clone in ["orbit-task-7", "orbit-task-8"] {
            host.vms.borrow_mut().insert(clone.into());
        }

        let routes = routes_for(listen);
        assert!(recovering(&host, &ports, &routes).unwrap().is_empty());
        assert_eq!(routes.instances(), [7, 8]);
        assert_eq!(routes.at(Key::remote_control(7)), Some(rc7));
        assert_eq!(routes.at(Key::remote_control(8)), None);
        assert_eq!(status(at7, "/api/threads", Some(HELD)), 200);
        assert_eq!(status(rc7, "/api/threads", Some(HELD)), 200);
        assert_eq!(status(at8, "/api/threads", Some(HELD)), 200);

        // A second pass changes nothing; a Remote Control route lost alone is recovered with its Conn route.
        recovering(&host, &ports, &routes).unwrap();
        assert_eq!(routes.instances(), [7, 8]);
        routes.close(7);
        let _rc_claim7 = claim_released(rc7);
        routes.open(7, at7).unwrap();
        assert_eq!(routes.at(Key::remote_control(7)), None);
        assert!(recovering(&host, &ports, &routes).unwrap().is_empty());
        assert_eq!(routes.at(Key::remote_control(7)), Some(rc7));
        assert_eq!(status(rc7, "/api/threads", Some(HELD)), 200);

        // The clone vanishes: both routes close.
        host.vms.borrow_mut().remove("orbit-task-7");
        recovering(&host, &ports, &routes).unwrap();
        assert!(refused(at7));
        assert!(refused(rc7));
        assert_eq!(routes.instances(), [8]);
        routes.close(8);
    }

    #[test]
    fn an_unsafe_or_missing_private_bind_is_refused_before_any_clone() {
        let Some((_, listen)) = stand_in() else {
            return;
        };
        let port = own_port();
        let mac = Mac::new(listen);
        for listen in [
            json!("0.0.0.0"),
            json!("127.0.0.1"),
            json!("8.8.8.8"),
            json!("10.255.254.253"),
            json!("nick.example"),
            Value::Null,
        ] {
            let mut params = order(Ipv4Addr::LOCALHOST, port);
            params["conn"]["listen"] = listen.clone();
            let error = mac.create(&params).unwrap_err();
            assert_eq!(error.code(), "validation.failed", "{listen}: {error:?}");
        }
        assert!(!mac.cloned(), "no clone for a refused bind");
        assert!(mac.host.runs.borrow().is_empty(), "VMPal was not asked");
        assert_eq!(mac.ports.get(7), None);
        for other in [listen, Ipv4Addr::UNSPECIFIED, Ipv4Addr::LOCALHOST] {
            assert!(
                other.is_loopback() || refused(SocketAddrV4::new(other, port)),
                "{other}"
            );
        }
    }

    #[test]
    fn an_occupied_endpoint_refuses_the_create_and_leaves_its_holder_alone() {
        let Some((_, listen)) = stand_in() else {
            return;
        };
        // Only Instance 8's endpoint is claimed for the route; the endpoint another process holds below stays with it.
        let (_guest, claim) = claimed_guest(listen, "env-1", &[HELD]);
        let at = claim.at;
        let port = at.port();
        let mac = Mac::new(listen);
        mac.create(&order_for(8, listen, port)).unwrap();

        // Another Instance asks for the same port: refused, and Instance 8 keeps its route and reservation.
        let error = mac.create(&order(listen, port)).unwrap_err();
        assert!(
            error.message().contains("conn.listen_conflict"),
            "{error:?}"
        );
        assert_eq!(error.phase(), Some("network"));
        assert!(!mac.host.has_vm("orbit-task-7"));
        assert_eq!(mac.ports.get(7), None);
        assert_eq!(mac.ports.get(8), Some(port));
        assert_eq!(status(at, "/api/threads", Some(HELD)), 200);

        // Another process holds a private endpoint: refused before any clone, and that process keeps it.
        let (holder, held) = holder(listen).unwrap();
        let taken = held.port();
        let clones_before = mac.host.words().iter().filter(|w| *w == "clone").count();
        let error = mac.create(&order(listen, taken)).unwrap_err();
        assert!(
            error.message().contains("conn.listen_conflict"),
            "{error:?}"
        );
        assert_eq!(
            mac.host.words().iter().filter(|w| *w == "clone").count(),
            clones_before
        );
        assert_holder_accepts(&holder, held);
        mac.destroy(8).unwrap();
    }

    #[test]
    fn a_failed_startup_removes_the_clone_the_listener_and_the_reservation() {
        let Some((_, listen)) = stand_in() else {
            return;
        };
        // No forward answers here: the test holds a port of the system's choice on the private address alone.
        let claim = claim(SocketAddrV4::new(listen, 0)).unwrap();
        let at = claim.at;
        let port = at.port();
        let mac = Mac::new(listen);
        // An earlier attempt's reservation does not outlive the failure.
        mac.ports
            .reserve(
                7,
                &Reservation {
                    port,
                    listen,
                    environment: "env-1".into(),
                    remote_control: None,
                },
            )
            .unwrap();
        mac.host
            .answer("start", super::lifecycle::fake::exit_error("boom"));
        let error = mac.create(&order(listen, port)).unwrap_err();
        assert_eq!(error.phase(), Some("start"));
        assert!(refused(at), "the route opened for the create is closed");
        assert!(!mac.links.socket(7).exists(), "no link socket outlives it");
        assert_eq!(mac.ports.get(7), None);
        assert!(!mac.host.has_vm("orbit-task-7"));
    }

    /// A loopback service that accepts and answers garbage, as an unrelated process on the forward's port would.
    fn unrelated_listener() -> (u16, std::thread::JoinHandle<()>) {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let port = listener.local_addr().unwrap().port();
        listener.set_nonblocking(true).unwrap();
        let handle = std::thread::spawn(move || {
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
            while std::time::Instant::now() < deadline {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        use std::io::Write as _;
                        let _ = stream.write_all(b"SSH-2.0-unrelated\r\n");
                    }
                    Err(_) => std::thread::sleep(std::time::Duration::from_millis(10)),
                }
            }
        });
        (port, handle)
    }

    #[test]
    fn an_unrelated_loopback_service_is_never_reachable_through_the_private_endpoint() {
        let Some((_, listen)) = stand_in() else {
            return;
        };
        // Another Conn Server holds the forward's port: it answers, but not with the id the clone names inside.
        let (stranger, claim) = claimed_guest(listen, "env-other", &[HELD]);
        let at = claim.at;
        let port = at.port();
        let mac = Mac::new(listen);
        mac.probe.set(Some(at));
        let error = mac.create(&order(listen, port)).unwrap_err();
        assert!(
            error.message().contains("conn.forward_mismatch"),
            "{error:?}"
        );
        assert_eq!(error.phase(), Some("conn"));
        assert_eq!(*mac.refused_during.borrow(), [true]);
        assert!(refused(at));
        assert_eq!(mac.ports.get(7), None);
        assert!(!mac.host.has_vm("orbit-task-7"));
        // The stranger was never served at the private address, and is still there on loopback.
        assert_eq!(status(stranger.forward, "/api/threads", Some(HELD)), 200);
        drop(stranger);

        // A service that is no Conn Server at all.
        let ((port, unrelated), claim) =
            claimed(listen, unrelated_listener, |(port, _)| *port, |_| true);
        let at = claim.at;
        mac.probe.set(Some(at));
        let error = mac.create(&order(listen, port)).unwrap_err();
        assert!(error.message().contains("conn.unready"), "{error:?}");
        assert_eq!(*mac.refused_during.borrow(), [true, true]);
        assert!(refused(at));
        assert!(!mac.host.has_vm("orbit-task-7"));
        unrelated.join().unwrap();
    }

    #[test]
    fn a_startup_failure_behind_an_unrelated_listener_releases_the_endpoint_unexposed() {
        let Some((_, listen)) = stand_in() else {
            return;
        };
        // The loopback port answers as if it were the clone, but the clone's own server never answers inside.
        let (_impostor, claim) = claimed_guest(listen, "env-1", &[HELD]);
        let at = claim.at;
        let port = at.port();
        let mac = Mac::new(listen);
        *mac.host.guest_environment.borrow_mut() = Some(Err("Conn Server did not answer".into()));
        mac.probe.set(Some(at));
        let error = mac.create(&order(listen, port)).unwrap_err();
        assert_eq!(error.phase(), Some("conn"));
        assert!(error.message().contains("conn.unready"), "{error:?}");
        assert_eq!(*mac.refused_during.borrow(), [true]);
        assert!(refused(at));
        assert!(!mac.host.has_vm("orbit-task-7"));
        assert_eq!(mac.ports.get(7), None);
        // The endpoint is released: another socket can take it now.
        drop(bind_released(at).expect("the endpoint is free"));
    }

    #[test]
    fn two_instances_have_independent_routes_through_edits_and_teardown() {
        let Some((_, listen)) = stand_in() else {
            return;
        };
        let (_first, claim7) = claimed_guest(listen, "env-1", &[HELD]);
        let (_second, claim8) = claimed_guest(listen, "env-1", &[HELD]);
        let (at7, at8) = (claim7.at, claim8.at);
        let mac = Mac::new(listen);
        mac.create(&order_for(7, listen, at7.port())).unwrap();
        mac.create(&order_for(8, listen, at8.port())).unwrap();
        let mut stream7 = open_stream(at7, HELD);
        let mut stream8 = open_stream(at8, HELD);
        assert_eq!(echo(&mut stream7, b"seven"), b"seven");
        assert_eq!(echo(&mut stream8, b"eight"), b"eight");
        mac.destroy(7).unwrap();
        assert!(ended(&mut stream7));
        assert!(refused(at7));
        assert_eq!(echo(&mut stream8, b"still eight"), b"still eight");
        assert_eq!(mac.ports.get(8), Some(at8.port()));
        mac.destroy(8).unwrap();
        assert!(ended(&mut stream8));
        assert!(refused(at8));
    }

    #[test]
    fn a_restart_publishes_only_trusted_clones_and_closes_routes_that_lost_their_clone() {
        let Some((_, listen)) = stand_in() else {
            return;
        };
        let (_guest, claim7) = claimed_guest(listen, "env-7", &[HELD]);
        let at7 = claim7.at;
        let state = tempfile::tempdir().unwrap();
        let ports = Ports::new(state.path());
        let reservation = |port: u16, environment: &str| Reservation {
            port,
            listen,
            environment: environment.into(),
            remote_control: None,
        };
        ports.reserve(7, &reservation(at7.port(), "env-7")).unwrap();
        // A port file with no clone behind it: a stale record, never published and never removed.
        let stale = own_port();
        ports.reserve(9, &reservation(stale, "env-9")).unwrap();
        // A clone whose record names only a port, as an earlier agent wrote it.
        let host = FakeHost::with_template("mac-base");
        *host.guest_environment.borrow_mut() = Some(Ok("env-7".into()));
        for clone in ["orbit-task-7", "orbit-task-8"] {
            host.vms.borrow_mut().insert(clone.into());
        }
        let legacy = own_port();
        std::fs::write(
            state.path().join("conn-ports").join("8"),
            format!("{legacy}\n"),
        )
        .unwrap();

        // A restarted agent has no routes; the first pass opens Instance 7's.
        let routes = routes_for(listen);
        assert_eq!(
            recovering(&host, &ports, &routes).unwrap(),
            Vec::<u64>::new()
        );
        assert_eq!(routes.instances(), [7]);
        assert_eq!(status(at7, "/api/threads", Some(HELD)), 200);
        assert!(refused(SocketAddrV4::new(listen, stale)));
        assert!(refused(SocketAddrV4::new(listen, legacy)));
        assert!(ports.reservation(9).is_some(), "no record is removed");
        assert!(
            !host.words().iter().any(|w| w == "delete"),
            "no clone is removed"
        );

        // A second pass changes nothing.
        recovering(&host, &ports, &routes).unwrap();
        assert_eq!(routes.instances(), [7]);

        // The clone vanished outside an order: its route and open streams close, its reservation stays for the
        // destroy.
        let mut stream = open_stream(at7, HELD);
        host.vms.borrow_mut().remove("orbit-task-7");
        recovering(&host, &ports, &routes).unwrap();
        assert!(routes.instances().is_empty());
        assert!(ended(&mut stream));
        assert!(refused(at7));
        assert!(ports.reservation(7).is_some());
    }

    #[test]
    fn a_restart_waits_for_a_booting_guest_and_never_publishes_another_server() {
        let Some((_, listen)) = stand_in() else {
            return;
        };
        // The port must stay unbound while the guest boots, so another socket may take it meanwhile: then the test
        // starts again on a new port.
        retry_taken_port(|| {
            let port = own_port();
            let at = SocketAddrV4::new(listen, port);
            let state = tempfile::tempdir().unwrap();
            let ports = Ports::new(state.path());
            ports
                .reserve(
                    7,
                    &Reservation {
                        port,
                        listen,
                        environment: "env-7".into(),
                        remote_control: None,
                    },
                )
                .unwrap();
            let host = FakeHost::with_template("orbit-task-7");
            *host.guest_environment.borrow_mut() = Some(Ok("env-7".into()));
            let routes = routes_for(listen);
            assert_eq!(recovering(&host, &ports, &routes).unwrap(), [7]);
            assert!(refused(at));
            let stranger =
                FakeGuest::try_start_on(Ipv4Addr::LOCALHOST, port, "env-other", &[HELD])?;
            assert_eq!(recovering(&host, &ports, &routes).unwrap(), [7]);
            assert!(refused(at));
            drop(stranger);
            let _guest = FakeGuest::try_start_on(Ipv4Addr::LOCALHOST, port, "env-7", &[HELD])?;
            // The forward answers the recorded id, but the clone itself does not confirm it: no route.
            *host.guest_environment.borrow_mut() = Some(Err("Conn Server did not answer".into()));
            assert_eq!(recovering(&host, &ports, &routes).unwrap(), [7]);
            assert!(refused(at));
            *host.guest_environment.borrow_mut() = Some(Ok("env-new".into()));
            assert_eq!(recovering(&host, &ports, &routes).unwrap(), [7]);
            assert!(refused(at));
            *host.guest_environment.borrow_mut() = Some(Ok("env-7".into()));
            let _claim = claim(at)?;
            assert!(recovering(&host, &ports, &routes).unwrap().is_empty());
            assert_eq!(status(at, "/api/threads", Some(HELD)), 200);
            routes.close(7);
            Ok(())
        });
    }

    #[test]
    fn a_revoke_refuses_the_held_sessions_new_requests_and_ends_its_open_streams() {
        let Some((_, listen)) = stand_in() else {
            return;
        };
        // The guest knows the held session and the revoker the CLI issues; a session's id is its token here.
        let revoker = "9354dac7-fe65-445a-ab19-958ffc2c08ce";
        let other = "6690253e-1e55-413e-b26f-600739fd1358";
        let (guest, claim) = claimed_guest(listen, "env-1", &[HELD, revoker, other]);
        let at = claim.at;
        let port = at.port();
        let mac = Mac::new(listen);
        mac.create(&order(listen, port)).unwrap();
        let mut held = open_stream(at, HELD);
        let mut kept = open_stream(at, other);
        assert_eq!(echo(&mut held, b"before"), b"before");

        mac.host.answer(
            "exec",
            ok(&json!([
                {"sessionId": HELD, "subject": "orbit-held-7"},
                {"sessionId": other, "subject": "someone-else"},
            ])
            .to_string()),
        );
        mac.host.answer(
            "exec",
            ok(&json!({"sessionId": revoker, "token": revoker}).to_string()),
        );
        let p: orbit_agent::conn_guest::RevokeParams = serde_json::from_value(
            json!({"instance_id": 7, "subjects": ["orbit-held-7", "orbit-held-gone"]}),
        )
        .unwrap();
        let answer = guest::revoke(&mac.host, &mac.ports, &p).unwrap();
        assert_eq!(
            answer,
            json!({"revoked": ["orbit-held-7"], "absent": ["orbit-held-gone"]})
        );
        assert!(!guest.live(HELD));
        // New requests of the revoked session are refused at the advertised address; its open stream is ended.
        assert_eq!(status(at, "/api/threads", Some(HELD)), 401);
        assert!(ended(&mut held));
        // Another caller's session and stream are untouched.
        assert_eq!(echo(&mut kept, b"still here"), b"still here");
        assert_eq!(status(at, "/api/threads", Some(other)), 200);
        // A missing or invalid session is refused at the same boundary.
        assert_eq!(status(at, "/api/threads", None), 401);
        assert_eq!(status(at, "/api/threads", Some("forged")), 401);

        // A clone that is gone holds no session.
        mac.destroy(7).unwrap();
        assert_eq!(
            guest::revoke(&mac.host, &mac.ports, &p).unwrap(),
            json!({"revoked": [], "absent": ["orbit-held-7", "orbit-held-gone"]})
        );
    }

    #[test]
    fn a_failed_destroy_stays_unpublished_across_reconcile_and_restart_until_its_retry() {
        let Some((_, listen)) = stand_in() else {
            return;
        };
        let (_first, claim7) = claimed_guest(listen, "env-1", &[HELD]);
        let (_second, claim8) = claimed_guest(listen, "env-1", &[HELD]);
        let (at7, at8) = (claim7.at, claim8.at);
        let mac = Mac::new(listen);
        mac.create(&order_for(7, listen, at7.port())).unwrap();
        mac.create(&order_for(8, listen, at8.port())).unwrap();
        let mut stream7 = open_stream(at7, HELD);
        let mut stream8 = open_stream(at8, HELD);

        *mac.host.delete_fails.borrow_mut() = true;
        let error = mac.destroy(7).unwrap_err();
        assert_eq!(error.phase(), Some("cleanup"));
        assert!(mac.host.has_vm("orbit-task-7"), "the clone is still there");
        assert!(ended(&mut stream7));
        assert!(refused(at7));
        // What the retry needs stays: the reservation, and the mark that keeps the clone unpublished.
        assert_eq!(mac.ports.get(7), Some(at7.port()));
        assert!(mac.ports.tearing_down(7));

        // The periodic reconcile does not publish it again; Instance 8 carries on.
        assert!(
            recovering(&mac.host, &mac.ports, &mac.routes)
                .unwrap()
                .is_empty()
        );
        assert!(refused(at7));
        assert_eq!(echo(&mut stream8, b"eight"), b"eight");

        // A restart: the process's listeners are gone, and a new agent reads the same records.
        mac.routes.close(8);
        assert!(ended(&mut stream8));
        assert!(refused(at8));
        let restarted = routes_for(listen);
        let ports = Ports::new(mac._state.path());
        assert!(
            recovering(&mac.host, &ports, &restarted)
                .unwrap()
                .is_empty()
        );
        assert_eq!(restarted.instances(), [8]);
        assert!(restarted.active(8));
        assert!(
            refused(at7),
            "the restarted agent keeps the torn-down clone unpublished"
        );
        assert_eq!(status(at8, "/api/threads", Some(HELD)), 200);

        // The ordinary retry finishes the teardown and clears the records.
        *mac.host.delete_fails.borrow_mut() = false;
        mac.destroy(7).unwrap();
        assert!(!mac.host.has_vm("orbit-task-7"));
        assert_eq!(mac.ports.get(7), None);
        assert!(!mac.ports.tearing_down(7));
        assert!(refused(at7));
        assert!(
            recovering(&mac.host, &ports, &restarted)
                .unwrap()
                .is_empty()
        );
        assert_eq!(restarted.instances(), [8]);
        assert_eq!(status(at8, "/api/threads", Some(HELD)), 200);
        restarted.close(8);
    }

    fn distinct_control_ip(listen: Ipv4Addr) -> Ipv4Addr {
        let octets = listen.octets();
        let last = if octets[3] == 2 { 1 } else { 2 };
        Ipv4Addr::new(octets[0], octets[1], octets[2], last)
    }

    #[test]
    fn independent_wireguard_disconnect_before_activation_cleans_up_clone_and_endpoint() {
        use std::sync::Arc;

        use super::tunnel::tests::{FakeProbe, SERVICE_ACTIVE, nc_list_fixture};
        use super::tunnel::{HostProbe, TunnelAdmitter};

        let Some((_, listen)) = stand_in() else {
            return;
        };
        let control = distinct_control_ip(listen);
        let (_guest, claim) = claimed_guest(listen, "env-1", &[HELD]);
        let at = claim.at;
        let port = at.port();

        let probe = Arc::new(FakeProbe::healthy(listen, "utun4", control));
        let state = tempfile::tempdir().unwrap();
        let ports = Ports::new(state.path());
        let host = FakeHost::with_template("mac-base");
        let routes = Routes::with_admitter(Box::new(TunnelAdmitter::with_probe(
            || None,
            super::tunnel::tests::nats(control),
            Arc::clone(&probe) as Arc<dyn HostProbe>,
        )));

        // Hold succeeds while independent official WireGuard is healthy, then tunnel disconnects
        // mid-create before activation (simulated in `model` after the VM starts).
        let probe_for_model = Arc::clone(&probe);
        let model = |instance, address: Option<&str>| {
            probe_for_model.state.lock().unwrap().nc_list = Ok(
                "Available network connection services in the current set (*=enabled):\n\
                 * (Disconnected)   11111111-2222-3333-4444-555555555555 VPN (com.wireguard.macos) \"Orbit\" [VPN:com.wireguard.macos]\n"
                    .into(),
            );
            model_files(instance, address)
        };
        let environment =
            |p| orbit_agent::conn_guest::environment(SocketAddrV4::new(Ipv4Addr::LOCALHOST, p));
        let origin = FakeOrigin::default();
        let services = super::lifecycle::Services {
            model: &model,
            environment: &environment,
            origin: &origin,
            owner: None,
            state: Path::new("/nonexistent"),
            vm_link: None,
        };

        let err = reserving(
            &host,
            &ports,
            &routes,
            &test_links(),
            &services,
            &order(listen, port),
        )
        .unwrap_err();
        assert!(err.message().contains("conn.listen_unavailable"), "{err:?}");
        assert!(
            !host.has_vm("orbit-task-7"),
            "clone cleaned up on failed activation"
        );
        assert_eq!(ports.reservation(7), None, "no reservation recorded");
        assert!(refused(at), "held endpoint released unexposed");
        assert_eq!(routes.at(7), None);

        // Once WireGuard reconnects, a fresh create succeeds through the independent path.
        probe.state.lock().unwrap().nc_list = Ok(nc_list_fixture(SERVICE_ACTIVE));
        let ok_model = model_files;
        let services = super::lifecycle::Services {
            model: &ok_model,
            environment: &environment,
            origin: &origin,
            owner: None,
            state: Path::new("/nonexistent"),
            vm_link: None,
        };
        reserving(
            &host,
            &ports,
            &routes,
            &test_links(),
            &services,
            &order(listen, port),
        )
        .unwrap();
        assert_eq!(status(at, "/api/threads", Some(HELD)), 200);
        routes.close(7);
    }

    #[test]
    fn live_invalidation_bypasses_vm_operations_and_failed_inventory_then_recovers_with_verified_guest()
     {
        use std::net::IpAddr;
        use std::sync::{Arc, mpsc};

        use super::tunnel::tests::{
            FakeProbe, SERVICE_ACTIVE, nc_status_connected, route_get_fixture,
        };
        use super::tunnel::{HostProbe, TunnelAdmitter};

        let Some((_, listen)) = stand_in() else {
            return;
        };
        let control = distinct_control_ip(listen);
        let (_guest, claim) = claimed_guest(listen, "env-1", &[HELD]);
        let at = claim.at;
        let port = at.port();

        let probe = Arc::new(FakeProbe::healthy(listen, "utun4", control));
        let state = tempfile::tempdir().unwrap();
        let ports = Ports::new(state.path());
        let host = FakeHost::with_template("mac-base");
        let routes = Arc::new(Routes::with_admitter(Box::new(TunnelAdmitter::with_probe(
            || None,
            super::tunnel::tests::nats(control),
            Arc::clone(&probe) as Arc<dyn HostProbe>,
        ))));

        let environment =
            |p| orbit_agent::conn_guest::environment(SocketAddrV4::new(Ipv4Addr::LOCALHOST, p));
        let origin = FakeOrigin::default();
        let services = super::lifecycle::Services {
            model: &model_files,
            environment: &environment,
            origin: &origin,
            owner: None,
            state: Path::new("/nonexistent"),
            vm_link: None,
        };
        reserving(
            &host,
            &ports,
            &routes,
            &test_links(),
            &services,
            &order(listen, port),
        )
        .unwrap();
        // A stale reservation for a nonexistent clone must never create or revive a guest/route.
        let stale_port = own_port();
        ports
            .reserve(
                99,
                &Reservation {
                    port: stale_port,
                    listen,
                    environment: "env-stale".into(),
                    remote_control: None,
                },
            )
            .unwrap();

        let mut stream = open_stream(at, HELD);
        assert_eq!(echo(&mut stream, b"live-before-drop"), b"live-before-drop");

        // 1. Hold VM_OPERATIONS on a background thread; invalidation must complete without blocking.
        let (locked_tx, locked_rx) = mpsc::channel();
        let (unlock_tx, unlock_rx) = mpsc::channel();
        let vm_lock_holder = std::thread::spawn(move || {
            let _guard = exclusive();
            locked_tx.send(()).unwrap();
            let _ = unlock_rx.recv();
        });
        locked_rx
            .recv_timeout(std::time::Duration::from_secs(15))
            .unwrap();

        // Simulate independent WireGuard disconnecting during a live connection.
        probe
            .state
            .lock()
            .unwrap()
            .nc_status
            .insert(SERVICE_ACTIVE.into(), Ok("Disconnected\n".into()));
        let closed = revalidate_routes(&routes);
        assert_eq!(closed, vec![7]);
        assert!(ended(&mut stream), "live stream closed on tunnel loss");
        assert!(refused(at), "listener closed on tunnel loss");
        assert_eq!(routes.at(7), None);

        unlock_tx.send(()).unwrap();
        vm_lock_holder.join().unwrap();

        // 2. While tunnel is down, recovering() waits without calling vmpal exec.
        let execs_before = host
            .runs
            .borrow()
            .iter()
            .filter(|r| matches!(r, super::cli::VmpalCommand::Exec { .. }))
            .count();
        assert_eq!(recovering(&host, &ports, &routes).unwrap(), vec![7]);
        let execs_after = host
            .runs
            .borrow()
            .iter()
            .filter(|r| matches!(r, super::cli::VmpalCommand::Exec { .. }))
            .count();
        assert_eq!(
            execs_before, execs_after,
            "recovering skips guest exec while tunnel is unavailable"
        );
        assert!(refused(at));

        // 3. Reconnect tunnel: recovering() verifies guest identity and reopens Instance 7 only.
        probe.state.lock().unwrap().nc_status.insert(
            SERVICE_ACTIVE.into(),
            Ok(nc_status_connected("utun4", listen)),
        );
        assert!(recovering(&host, &ports, &routes).unwrap().is_empty());
        assert_eq!(routes.instances(), vec![7]);
        assert_eq!(status(at, "/api/threads", Some(HELD)), 200);
        let mut recovered_stream = open_stream(at, HELD);
        assert_eq!(echo(&mut recovered_stream, b"recovered"), b"recovered");
        assert!(refused(SocketAddrV4::new(listen, stale_port)));
        assert!(!host.has_vm("orbit-task-99"));

        // 4. Failed VMPal inventory must still close invalidated live routes (e.g. route mismatch).
        probe.state.lock().unwrap().routes.insert(
            IpAddr::V4(control),
            Ok(route_get_fixture(IpAddr::V4(control), "en0", "UP,GATEWAY")),
        );
        host.answer("list", super::lifecycle::fake::exit_error("vmpal failed"));
        assert!(recovering(&host, &ports, &routes).is_err());
        assert!(
            ended(&mut recovered_stream),
            "invalidated route closed despite failed inventory"
        );
        assert!(refused(at));
        assert!(routes.instances().is_empty());
    }

    #[test]
    fn template_discovery_is_capped_short_and_cancellable() {
        let cancel = Arc::new(AtomicBool::new(false));
        assert_eq!(
            template_host(None, Arc::clone(&cancel)).limit(&VmpalCommand::List),
            TEMPLATE_LIST_LIMIT
        );
        assert!(TEMPLATE_LIST_LIMIT <= Duration::from_secs(5));
        cancel.store(true, std::sync::atomic::Ordering::Release);
        assert_eq!(
            vm_templates(None, Path::new("/nonexistent"), cancel).unwrap_err(),
            "cancelled"
        );
    }

    /// The startup pass gives up at once while its Mac works on a VM, so the VMs of another test's Mac must not count.
    #[test]
    fn a_stand_in_waits_for_its_own_vm_operations_alone() {
        let on = |host: &'static StandIn| {
            let free = move || {
                STAND_IN.set(Some(host));
                try_exclusive().is_ok()
            };
            std::thread::spawn(free).join().unwrap()
        };
        let [one, other] = ["one", "other"].map(|cli| StandIn::new(cli.into()));
        STAND_IN.set(Some(one));
        let guard = exclusive();
        assert!(!on(one), "it does one VM operation at a time");
        assert!(on(other), "another Mac's VMs are its own");
        drop(guard);
        assert!(on(one));
        STAND_IN.set(None);
    }

    #[test]
    fn a_cancelled_sweep_runs_nothing_and_returns_at_once() {
        // A running VM operation must not delay an already cancelled sweep.
        let guard = exclusive();
        let (send, receive) = std::sync::mpsc::channel();
        let worker = std::thread::spawn(move || {
            let result = sweep_converge_orphans(None, Arc::new(AtomicBool::new(true)));
            send.send(result).unwrap();
        });
        let result = receive.recv_timeout(Duration::from_secs(1));
        drop(guard);
        worker.join().unwrap();
        assert_eq!(
            result.expect("sweep waited for the VM lock").unwrap_err(),
            "cancelled"
        );
    }
}
