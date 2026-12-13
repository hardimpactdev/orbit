//! macOS VMPal clone lifecycle: `instance.create` and `instance.destroy`, plus the pure orphan diff. The task orders
//! (`instance.task_merge_base`, `instance.check`, `instance.task_verify`, `instance.task_export`) run in the clone through
//! `vmpal exec` and `vmpal cp`.
//!
//! A task Instance on a Mac is a VMPal clone of a validated `vm_template`, named `orbit-task-<instance_id>`, in
//! VMPal's `shared` (NAT) network mode with the guest's Conn Server forwarded to the Gateway's `conn.port`. VMPal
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
mod scratch;
#[cfg(all(test, target_os = "macos"))]
mod smoke;
#[cfg(test)]
mod smoke_git;
mod system;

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
use ports::Ports;
use system::SystemHost;

/// What the Conn relay needs of this Mac's guests, and the workspace it finds in them.
#[cfg_attr(not(target_os = "macos"), allow(unused_imports))]
pub(crate) use guest::GUEST_CONN_WORKSPACE_ROOT;
pub(crate) use guest::GUEST_WORKSPACE;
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
/// The clone's forward port is reserved once the VM runs, so the relay can reach its Conn Server. A failed create
/// leaves no VM and no reservation.
pub(crate) fn create(
    run_as: Option<u32>,
    state_dir: &Path,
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
        &services,
        params,
    )
}

/// The Instance IDs of the Orbit clones VMPal holds. A read-only list, so it does not wait for a running create.
pub(crate) fn clone_instances(run_as: Option<u32>) -> Result<Vec<u64>, String> {
    lifecycle::clone_instances(&SystemHost::new(run_as))
}

/// Runs a macOS `instance.destroy` order and drops the clone's port reservation with it.
pub(crate) fn destroy(
    run_as: Option<u32>,
    state_dir: &Path,
    params: &Value,
) -> Result<Value, ActionError> {
    let _exclusive = exclusive();
    releasing(
        &SystemHost::new(run_as),
        &Ports::new(state_dir),
        &git::MirrorOrigin::new(state_dir),
        params,
    )
}

fn reserving(
    host: &dyn Host,
    ports: &Ports,
    services: &Services<'_>,
    params: &Value,
) -> Result<Value, ActionError> {
    let instance = params["instance_id"].as_u64();
    let created = lifecycle::create(host, services, params);
    let (Some(instance), Some(port)) = (instance, created.as_ref().ok().and_then(host_port)) else {
        // No VM stands, so no earlier attempt's reservation may outlive it.
        if let Some(instance) = instance {
            release(ports, instance)?;
        }
        return created;
    };
    if let Err(error) = ports.reserve(instance, port) {
        return Err(cleanup_after(
            host,
            services.origin,
            instance,
            format!("cannot record the Conn forward port: {error}"),
        ));
    }
    created
}

fn releasing(
    host: &dyn Host,
    ports: &Ports,
    origin: &dyn Origin,
    params: &Value,
) -> Result<Value, ActionError> {
    let removed = lifecycle::destroy(host, origin, params)?;
    if let Some(instance) = params["instance_id"].as_u64() {
        release(ports, instance)?;
    }
    Ok(removed)
}

fn host_port(created: &Value) -> Option<u16> {
    u16::try_from(created["host_port"].as_u64()?).ok()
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
    use super::lifecycle::fake::{FakeHost, FakeOrigin, services};
    use super::*;
    use serde_json::json;

    fn order() -> Value {
        json!({
            "instance_id": 7,
            "vm_template": {"name": "mac-base"},
            "conn": {"listen": "10.44.0.5", "port": 41000, "label": "x.shop", "title": "Shop"},
        })
    }

    #[test]
    fn a_created_clone_holds_its_forward_port_until_it_is_destroyed() {
        let dir = tempfile::tempdir().unwrap();
        let ports = Ports::new(dir.path());
        let host = FakeHost::with_template("mac-base");
        reserving(&host, &ports, &services(&FakeOrigin::default()), &order()).unwrap();
        assert_eq!(ports.get(7), Some(41000));
        releasing(
            &host,
            &ports,
            &FakeOrigin::default(),
            &json!({"instance_id": 7}),
        )
        .unwrap();
        assert_eq!(ports.get(7), None);
        assert!(!host.has_vm("orbit-task-7"));
    }

    #[test]
    fn a_failed_create_leaves_no_reservation_even_from_an_earlier_attempt() {
        let dir = tempfile::tempdir().unwrap();
        let ports = Ports::new(dir.path());
        ports.reserve(7, 40000).unwrap();
        let host = FakeHost::with_template("mac-base");
        host.answer("start", lifecycle::fake::exit_error("boom"));
        assert!(reserving(&host, &ports, &services(&FakeOrigin::default()), &order()).is_err());
        assert_eq!(ports.get(7), None);
        assert!(!host.has_vm("orbit-task-7"));
    }

    #[test]
    fn a_destroy_that_leaves_the_vm_keeps_the_reservation() {
        let dir = tempfile::tempdir().unwrap();
        let ports = Ports::new(dir.path());
        let host = FakeHost::with_template("mac-base");
        reserving(&host, &ports, &services(&FakeOrigin::default()), &order()).unwrap();
        *host.delete_fails.borrow_mut() = true;
        assert!(
            releasing(
                &host,
                &ports,
                &FakeOrigin::default(),
                &json!({"instance_id": 7})
            )
            .is_err()
        );
        assert_eq!(ports.get(7), Some(41000));
    }
}
