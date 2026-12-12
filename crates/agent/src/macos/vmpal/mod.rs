//! macOS VMPal clone lifecycle: `instance.create`, `instance.destroy` and orphan reconciliation.
//!
//! A task Instance on a Mac is a VMPal clone of a validated `vm_template`, named `orbit-task-<instance_id>`, in
//! VMPal's `shared` (NAT) network mode with the guest's Conn Server forwarded to the Gateway's `conn.port`. VMPal
//! addresses every VM by name: `clone <template> --name <clone>` and `delete <clone> --force --permanently`. The guest
//! holds no WireGuard, enrollment or GitHub credentials.
//!
//! Command building, JSON parsing, validation, VM-limit detection and the orphan diff are plain code over the
//! [`lifecycle::Host`] trait, so they build and test on Linux too; only [`system`] touches the machine.

// On Linux this module builds only for its tests, which leaves the macOS-only entry points unused.
#![cfg_attr(not(target_os = "macos"), allow(dead_code))]

mod cli;
mod lifecycle;
mod names;
mod parse;
#[cfg(all(test, target_os = "macos"))]
mod smoke;
mod system;

use std::collections::HashSet;
use std::sync::{Mutex, MutexGuard};

use orbit_proto::ActionError;
use serde_json::Value;

use system::SystemHost;

/// One VM operation at a time: the host runs at most 2 VMs, and the startup sweep must not race a create.
static VM_OPERATIONS: Mutex<()> = Mutex::new(());

fn exclusive() -> MutexGuard<'static, ()> {
    VM_OPERATIONS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// Runs a macOS `instance.create` order. `run_as` is the `primary_user`'s uid under the root daemon.
pub(crate) fn create(run_as: Option<u32>, params: &Value) -> Result<Value, ActionError> {
    let _exclusive = exclusive();
    lifecycle::create(&SystemHost::new(run_as), params)
}

/// Runs a macOS `instance.destroy` order.
pub(crate) fn destroy(run_as: Option<u32>, params: &Value) -> Result<Value, ActionError> {
    let _exclusive = exclusive();
    lifecycle::destroy(&SystemHost::new(run_as), params)
}

/// Stops and deletes the `orbit-task-*` clones whose Instance is not in `inventory`, the Gateway's Instance IDs for
/// this node. Returns the clones removed. No other VM is touched.
pub(crate) fn reconcile_orphans(
    run_as: Option<u32>,
    inventory: &HashSet<u64>,
) -> Result<Vec<String>, String> {
    let _exclusive = exclusive();
    lifecycle::reconcile_orphans(&SystemHost::new(run_as), inventory)
}
