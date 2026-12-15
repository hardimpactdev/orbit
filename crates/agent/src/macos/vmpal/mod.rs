//! macOS VMPal clone lifecycle: `instance.create` and `instance.destroy`, plus the pure orphan diff. The task orders
//! (`instance.task_merge_base`, `instance.check`, `instance.task_verify`, `instance.task_export`) run in the clone through
//! `vmpal exec` and `vmpal cp`.
//!
//! A task Instance on a Mac is a VMPal clone of a validated `vm_template`, named `orbit-task-<instance_id>`, in
//! VMPal's `shared` (NAT) network mode with the guest's Conn Server forwarded to the Gateway's `conn.port` on loopback,
//! and published on `conn.listen` at that port by the agent's private route ([`route`]). VMPal
//! addresses every VM by name: `clone <template> --name <clone>` and `delete <clone> --force --permanently`. The guest
//! holds no WireGuard, enrollment or GitHub credentials.
//!
//! Command building, JSON parsing, validation, VM-limit detection, the orphan diff and every task order are plain code over
//! the [`lifecycle::Host`] trait, so they build and test on Linux too; only [`system`] touches the machine.
//!
//! Orphan reconciliation ([`lifecycle::reconcile_orphans`]) is not wired to agent startup. Its inventory must be every
//! non-destroyed Instance of this node, including provisioning, starting and asleep ones. The Gateway's `conn_inventory`
//! lists only active, awake Instances that enabled extensions request, so deleting against it would destroy live
//! work. Startup wiring waits for a Gateway node-scoped inventory subject of non-destroyed Instances.

// On Linux this module builds only for its tests, which leaves the macOS-only entry points unused.
#![cfg_attr(not(target_os = "macos"), allow(dead_code))]

mod check;
mod cli;
mod export;
mod git;
mod guest;
mod lifecycle;
mod names;
mod parse;
mod ports;
mod route;
mod scratch;
#[cfg(all(test, target_os = "macos"))]
mod smoke;
#[cfg(test)]
mod smoke_git;
mod system;

use std::net::{Ipv4Addr, SocketAddrV4};
use std::path::Path;
use std::sync::{Mutex, MutexGuard};

use orbit_proto::ActionError;
use serde_json::Value;

// The Linux build of this module has no order consumer to hold a sink.
#[cfg_attr(not(target_os = "macos"), allow(unused_imports))]
pub(crate) use export::{BundleSink, JetStreamSink};
use git::Origin;
use guest::{HostSource, VmGuest};
pub(crate) use lifecycle::ModelFiles;
use lifecycle::{Host, Services};
use ports::{MIN_PORT, Ports, Reservation};
pub(crate) use route::{Routes, tunnel_admit};
use system::SystemHost;

/// What the Conn relay needs of this Mac's guests, and the workspace it finds in them.
#[cfg_attr(not(target_os = "macos"), allow(unused_imports))]
pub(crate) use guest::{GUEST_CONN_WORKSPACE_ROOT, GUEST_WORKSPACE};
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

fn exclusive() -> MutexGuard<'static, ()> {
    VM_OPERATIONS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// Runs a macOS `instance.create` order. `run_as` is the `primary_user`'s uid under the root daemon. `model` admits the
/// clone's AI forwarder identity and answers its model files; the caller revokes that identity when the create fails.
///
/// The Instance's private route listens on `conn.listen:conn.port` before the clone is made, so an unsafe or occupied
/// endpoint refuses the order before anything else runs. The create answers only once its Conn Server answers through
/// that endpoint. The clone's forward port, the endpoint and the server's environment id are then reserved, so the relay
/// can reach the server and a restart can publish it again. A failed create leaves no VM, no route and no reservation.
pub(crate) fn create(
    run_as: Option<u32>,
    state_dir: &Path,
    routes: &Routes,
    model: &dyn Fn(u64) -> Result<ModelFiles, String>,
    params: &Value,
) -> Result<Value, ActionError> {
    let _exclusive = exclusive();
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
    };
    reserving(
        &SystemHost::new(run_as),
        &Ports::new(state_dir),
        routes,
        &services,
        params,
    )
}

/// The Instance IDs of the Orbit clones VMPal holds. A read-only list, so it does not wait for a running create.
pub(crate) fn clone_instances(run_as: Option<u32>) -> Result<Vec<u64>, String> {
    lifecycle::clone_instances(&SystemHost::new(run_as))
}

/// Runs a macOS `instance.destroy` order: the private route and its connections close first, then the clone and its
/// reservation go.
pub(crate) fn destroy(
    run_as: Option<u32>,
    state_dir: &Path,
    routes: &Routes,
    params: &Value,
) -> Result<Value, ActionError> {
    let _exclusive = exclusive();
    releasing(
        &SystemHost::new(run_as),
        &Ports::new(state_dir),
        routes,
        &git::MirrorOrigin::new(state_dir),
        params,
    )
}

/// Brings the private routes in line with this Mac's trusted records: every clone VMPal lists that holds a full
/// reservation gets its route once its forward answers the recorded environment, and a route whose clone or
/// reservation is gone closes. It never removes a clone or a reservation. Answers the Instances whose routes still wait.
///
/// # Errors
/// VMPal's list cannot be read; no route changes then.
pub(crate) fn recover_routes(
    run_as: Option<u32>,
    state_dir: &Path,
    routes: &Routes,
) -> Result<Vec<u64>, String> {
    let _exclusive = exclusive();
    recovering(&SystemHost::new(run_as), &Ports::new(state_dir), routes)
}

/// The Conn relay's `conn.session_revoke` for the clone of the order's Instance, through its forward.
pub(crate) fn session_revoke(guest: &SystemGuest, params: &Value) -> Result<Value, String> {
    let p: orbit_agent::conn_guest::RevokeParams =
        serde_json::from_value(params.clone()).map_err(|e| format!("invalid params: {e}"))?;
    p.check()?;
    guest.session_revoke(&p)
}

fn reserving(
    host: &dyn Host,
    ports: &Ports,
    routes: &Routes,
    services: &Services<'_>,
    params: &Value,
) -> Result<Value, ActionError> {
    let Some(instance) = params["instance_id"].as_u64() else {
        return lifecycle::create(host, services, params);
    };
    // Nothing of an earlier attempt outlives a failed create: no route, no reservation.
    let abandon = |error: ActionError| -> ActionError {
        routes.close(instance);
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
    let at = match endpoint(params).and_then(|at| open_route(routes, instance, at).map(|()| at)) {
        Ok(at) => at,
        Err(error) => return Err(abandon(error)),
    };
    let created = lifecycle::create(host, services, params).map_err(abandon)?;
    let environment = created["conn"]["environment_id"]
        .as_str()
        .unwrap_or_default()
        .to_owned();
    let ready = route::same_environment(at, &environment)
        .map_err(|e| format!("the advertised Conn endpoint {at} is not usable: {e}"))
        .and_then(|()| {
            let reservation = Reservation {
                port: at.port(),
                listen: *at.ip(),
                environment,
            };
            ports
                .reserve(instance, &reservation)
                .map_err(|e| format!("cannot record the Conn forward port: {e}"))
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

/// Opens the Instance's route. An unsafe address is the order's fault; anything else is the host's.
fn open_route(routes: &Routes, instance: u64, at: SocketAddrV4) -> Result<(), ActionError> {
    routes.open(instance, at).map_err(|error| {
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
    origin: &dyn Origin,
    params: &Value,
) -> Result<Value, ActionError> {
    let instance = params["instance_id"].as_u64();
    if let Some(instance) = instance {
        routes.close(instance);
    }
    let removed = lifecycle::destroy(host, origin, params)?;
    if let Some(instance) = instance {
        release(ports, instance)?;
    }
    Ok(removed)
}

fn recovering(host: &dyn Host, ports: &Ports, routes: &Routes) -> Result<Vec<u64>, String> {
    let clones = lifecycle::clone_instances(host)?;
    for instance in routes.instances() {
        if !clones.contains(&instance) || ports.reservation(instance).is_none() {
            routes.close(instance);
        }
    }
    let open = routes.instances();
    let mut waiting = Vec::new();
    for instance in clones.into_iter().filter(|id| !open.contains(id)) {
        let Some(reservation) = ports.reservation(instance) else {
            tracing::warn!(
                instance,
                "the clone records no private Conn endpoint; it is reachable only through Orbit's relay"
            );
            continue;
        };
        if let Err(error) =
            routes.recover(instance, reservation.private(), &reservation.environment)
        {
            tracing::warn!(instance, %error, "the Conn private route waits");
            waiting.push(instance);
        }
    }
    Ok(waiting)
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

    use super::lifecycle::fake::{FakeHost, FakeOrigin, ok, services};
    use super::route::fake::{
        FakeGuest, echo, ended, open_stream, refused, routes_for, stand_in, status,
    };
    use super::*;
    use serde_json::json;

    const HELD: &str = "34b47148-e42d-4eb9-ba80-136a207be51f";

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

    /// A Mac with the template, a fake guest behind VMPal's forward that answers `env-1` (the create's own check
    /// through the forward answers the same), and routes that admit the stand-in private address.
    struct Mac {
        host: FakeHost,
        ports: Ports,
        routes: Routes,
        _state: tempfile::TempDir,
    }

    impl Mac {
        fn new(listen: Ipv4Addr) -> Self {
            let state = tempfile::tempdir().unwrap();
            Self {
                host: FakeHost::with_template("mac-base"),
                ports: Ports::new(state.path()),
                routes: routes_for(listen),
                _state: state,
            }
        }

        fn create(&self, params: &Value) -> Result<Value, ActionError> {
            reserving(
                &self.host,
                &self.ports,
                &self.routes,
                &services(&FakeOrigin::default()),
                params,
            )
        }

        fn destroy(&self, instance: u64) -> Result<Value, ActionError> {
            releasing(
                &self.host,
                &self.ports,
                &self.routes,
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

    /// A loopback port nothing holds now.
    fn free_port() -> u16 {
        TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
            .unwrap()
            .local_addr()
            .unwrap()
            .port()
    }

    #[test]
    fn a_create_publishes_the_thread_on_the_advertised_address_and_a_destroy_removes_it() {
        let Some((_, listen)) = stand_in() else {
            return;
        };
        let guest = FakeGuest::start("env-1", &[HELD]);
        let port = guest.forward.port();
        let at = SocketAddrV4::new(listen, port);
        let mac = Mac::new(listen);
        assert!(refused(at));
        let created = mac.create(&order(listen, port)).unwrap();
        assert_eq!(created["conn"]["environment_id"], "env-1");
        assert_eq!(
            mac.ports.reservation(7),
            Some(Reservation {
                port,
                listen,
                environment: "env-1".into()
            })
        );
        // The relay's own path is unchanged: VMPal's loopback forward.
        assert_eq!(mac.ports.get(7), Some(port));
        // A remote caller with the held session opens the thread at the advertised address and streams both ways.
        assert_eq!(status(at, "/api/threads", Some(HELD)), 200);
        let mut stream = open_stream(at, HELD);
        assert_eq!(echo(&mut stream, b"turn one"), b"turn one");
        assert_eq!(echo(&mut stream, b"turn two"), b"turn two");

        mac.destroy(7).unwrap();
        assert!(ended(&mut stream), "teardown ends retained connections");
        assert!(refused(at), "teardown removes the listener");
        assert_eq!(mac.ports.get(7), None);
        assert!(!mac.host.has_vm("orbit-task-7"));

        // The Instance's endpoint is reused by its next create at once.
        mac.create(&order(listen, port)).unwrap();
        assert_eq!(status(at, "/api/threads", Some(HELD)), 200);
        mac.destroy(7).unwrap();
        assert!(refused(at));
    }

    #[test]
    fn an_unsafe_or_missing_private_bind_is_refused_before_any_clone() {
        let Some((_, listen)) = stand_in() else {
            return;
        };
        let port = free_port();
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
        let guest = FakeGuest::start("env-1", &[HELD]);
        let port = guest.forward.port();
        let at = SocketAddrV4::new(listen, port);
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
        let holder = TcpListener::bind((listen, 0)).unwrap();
        let taken = holder.local_addr().unwrap().port();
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
        holder.set_nonblocking(true).unwrap();
        let _client = std::net::TcpStream::connect((listen, taken)).unwrap();
        std::thread::sleep(std::time::Duration::from_millis(100));
        assert!(holder.accept().is_ok(), "the holder still accepts");
        mac.destroy(8).unwrap();
    }

    #[test]
    fn a_failed_startup_removes_the_clone_the_listener_and_the_reservation() {
        let Some((_, listen)) = stand_in() else {
            return;
        };
        let port = free_port();
        let at = SocketAddrV4::new(listen, port);
        let mac = Mac::new(listen);
        // An earlier attempt's reservation does not outlive the failure.
        mac.ports
            .reserve(
                7,
                &Reservation {
                    port,
                    listen,
                    environment: "env-1".into(),
                },
            )
            .unwrap();
        mac.host
            .answer("start", super::lifecycle::fake::exit_error("boom"));
        let error = mac.create(&order(listen, port)).unwrap_err();
        assert_eq!(error.phase(), Some("start"));
        assert!(refused(at), "the route opened for the create is closed");
        assert_eq!(mac.ports.get(7), None);
        assert!(!mac.host.has_vm("orbit-task-7"));
    }

    #[test]
    fn a_create_is_not_ready_until_the_advertised_endpoint_reaches_its_own_server() {
        let Some((_, listen)) = stand_in() else {
            return;
        };
        // The forward answers another server than the one the create checked: the advertised path is not usable.
        let stranger = FakeGuest::start("env-other", &[HELD]);
        let port = stranger.forward.port();
        let at = SocketAddrV4::new(listen, port);
        let mac = Mac::new(listen);
        let error = mac.create(&order(listen, port)).unwrap_err();
        assert!(error.message().contains("not usable"), "{error:?}");
        assert_eq!(error.phase(), Some("network"));
        assert!(refused(at));
        assert_eq!(mac.ports.get(7), None);
        assert!(!mac.host.has_vm("orbit-task-7"));

        // Nothing answers at all.
        drop(stranger);
        let error = mac.create(&order(listen, port)).unwrap_err();
        assert!(error.message().contains("conn.unready"), "{error:?}");
        assert!(refused(at));
        assert!(!mac.host.has_vm("orbit-task-7"));
    }

    #[test]
    fn two_instances_have_independent_routes_through_edits_and_teardown() {
        let Some((_, listen)) = stand_in() else {
            return;
        };
        let first = FakeGuest::start("env-1", &[HELD]);
        let second = FakeGuest::start("env-1", &[HELD]);
        let (at7, at8) = (
            SocketAddrV4::new(listen, first.forward.port()),
            SocketAddrV4::new(listen, second.forward.port()),
        );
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
        let guest = FakeGuest::start("env-7", &[HELD]);
        let at7 = SocketAddrV4::new(listen, guest.forward.port());
        let state = tempfile::tempdir().unwrap();
        let ports = Ports::new(state.path());
        let reservation = |port: u16, environment: &str| Reservation {
            port,
            listen,
            environment: environment.into(),
        };
        ports.reserve(7, &reservation(at7.port(), "env-7")).unwrap();
        // A port file with no clone behind it: a stale record, never published and never removed.
        let stale = free_port();
        ports.reserve(9, &reservation(stale, "env-9")).unwrap();
        // A clone whose record names only a port, as an earlier agent wrote it.
        let host = FakeHost::with_template("mac-base");
        for clone in ["orbit-task-7", "orbit-task-8"] {
            host.vms.borrow_mut().insert(clone.into());
        }
        std::fs::write(state.path().join("conn-ports").join("8"), "41000\n").unwrap();

        // A restarted agent has no routes; the first pass opens Instance 7's.
        let routes = routes_for(listen);
        assert_eq!(
            recovering(&host, &ports, &routes).unwrap(),
            Vec::<u64>::new()
        );
        assert_eq!(routes.instances(), [7]);
        assert_eq!(status(at7, "/api/threads", Some(HELD)), 200);
        assert!(refused(SocketAddrV4::new(listen, stale)));
        assert!(refused(SocketAddrV4::new(listen, 41000)));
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
        let port = free_port();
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
                },
            )
            .unwrap();
        let host = FakeHost::with_template("orbit-task-7");
        let routes = routes_for(listen);
        assert_eq!(recovering(&host, &ports, &routes).unwrap(), [7]);
        assert!(refused(at));
        let stranger = FakeGuest::start_on(Ipv4Addr::LOCALHOST, port, "env-other", &[HELD]);
        assert_eq!(recovering(&host, &ports, &routes).unwrap(), [7]);
        assert!(refused(at));
        drop(stranger);
        let _guest = FakeGuest::start_on(Ipv4Addr::LOCALHOST, port, "env-7", &[HELD]);
        assert!(recovering(&host, &ports, &routes).unwrap().is_empty());
        assert_eq!(status(at, "/api/threads", Some(HELD)), 200);
        routes.close(7);
    }

    #[test]
    fn a_revoke_refuses_the_held_sessions_new_requests_and_ends_its_open_streams() {
        let Some((_, listen)) = stand_in() else {
            return;
        };
        // The guest knows the held session and the revoker the CLI issues; a session's id is its token here.
        let revoker = "9354dac7-fe65-445a-ab19-958ffc2c08ce";
        let other = "6690253e-1e55-413e-b26f-600739fd1358";
        let guest = FakeGuest::start("env-1", &[HELD, revoker, other]);
        let port = guest.forward.port();
        let at = SocketAddrV4::new(listen, port);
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
    fn a_destroy_that_leaves_the_vm_keeps_the_reservation_but_not_the_route() {
        let Some((_, listen)) = stand_in() else {
            return;
        };
        let guest = FakeGuest::start("env-1", &[HELD]);
        let port = guest.forward.port();
        let mac = Mac::new(listen);
        mac.create(&order(listen, port)).unwrap();
        *mac.host.delete_fails.borrow_mut() = true;
        assert!(mac.destroy(7).is_err());
        assert_eq!(mac.ports.get(7), Some(port));
        assert!(refused(SocketAddrV4::new(listen, port)));
    }
}
