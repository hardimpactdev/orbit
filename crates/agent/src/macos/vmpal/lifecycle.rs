//! `instance.create`, `instance.destroy` and orphan reconciliation for macOS VMPal clones.
//!
//! All decisions live here against the [`Host`] trait, so Linux CI runs them with a fake host.

use std::collections::HashSet;
use std::path::Path;

use orbit_proto::ActionError;
use orbit_proto::instance::{INSTANCE_VM_LIMIT_REACHED, VmTemplate};
use serde::Deserialize;
use serde_json::{Value, json};

use super::cli::{VmpalCommand, clone_bundle, template_bundle};
use super::names::{clone_name, validate_template_name};
use super::parse::{is_vm_limit_error, orphans, parse_list, parse_status};

/// What one `vmpal` run answered.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct CmdOutput {
    pub(crate) success: bool,
    pub(crate) stdout: String,
    pub(crate) stderr: String,
}

/// The host side of the lifecycle: the `vmpal` CLI and the clone bundles.
pub(crate) trait Host {
    /// Runs one `vmpal` subcommand. `Err` means it could not run to an exit status (spawn failure, timeout).
    fn run(&self, command: &VmpalCommand) -> Result<CmdOutput, String>;
    /// Whether a bundle exists at `path`.
    fn bundle_exists(&self, path: &Path) -> bool;
    /// Removes the clone bundle at `path`. A bundle already gone is `Ok`.
    fn remove_bundle(&self, path: &Path) -> Result<(), String>;
}

/// The params of a macOS `instance.create` this module reads. Others are ignored.
#[derive(Debug, Deserialize)]
struct CreateParams {
    instance_id: u64,
    #[serde(default)]
    vm_template: Option<VmTemplate>,
    /// The Linux clone source. Its presence beside `vm_template` is refused.
    #[serde(default)]
    source: Option<Value>,
    /// The host port that forwards to the guest's Conn Server.
    host_port: u16,
}

#[derive(Debug, Deserialize)]
struct DestroyParams {
    instance_id: u64,
}

fn invalid(detail: impl std::fmt::Display) -> ActionError {
    ActionError::coded("validation.failed", detail)
}

fn failed(phase: &str, detail: impl std::fmt::Display) -> ActionError {
    ActionError::from_parts(detail.to_string(), None, Some(phase.to_owned()))
}

/// What a failed run says, for an error message.
fn describe(output: &CmdOutput) -> String {
    let text = if output.stderr.trim().is_empty() {
        output.stdout.trim()
    } else {
        output.stderr.trim()
    };
    if text.is_empty() {
        "no output".into()
    } else {
        text.chars().take(500).collect()
    }
}

/// `instance.create`: clones the template, pins `shared` NAT with the Conn Server forward, and starts the VM.
///
/// A clone left by an earlier attempt of this Instance is removed first, so a redelivery after an interrupted run
/// starts clean. Every failure removes the clone before it returns; Apple's VM limit returns
/// [`INSTANCE_VM_LIMIT_REACHED`].
///
/// # Errors
/// `validation.failed` for params the chart refuses, [`INSTANCE_VM_LIMIT_REACHED`] at the host's VM limit, and an
/// uncoded failure with the phase (`clone`, `network`, `start`, `cleanup`) for anything else.
pub(crate) fn create(host: &dyn Host, params: &Value) -> Result<Value, ActionError> {
    let params: CreateParams = serde_json::from_value(params.clone())
        .map_err(|e| invalid(format!("invalid instance.create params: {e}")))?;
    let template = match (&params.vm_template, &params.source) {
        (Some(_), Some(_)) => {
            return Err(invalid(
                "instance.create takes either source or vm_template, not both",
            ));
        }
        (None, _) => return Err(invalid("vm_template is required on a macOS node")),
        (Some(template), None) => template,
    };
    validate_template_name(&template.name)?;
    if params.host_port == 0 {
        return Err(invalid("host_port must be a non-zero port"));
    }
    let name = clone_name(params.instance_id);
    let template_path = template_bundle(&template.name);
    let clone_path = clone_bundle(&name);
    if !host.bundle_exists(&template_path) {
        return Err(invalid(format!(
            "vm template {} does not exist on this node",
            template.name
        )));
    }

    remove_clone(host, &name)
        .map_err(|e| failed("cleanup", format!("cannot clear an earlier clone: {e}")))?;

    let fail = |phase: &str, detail: String| -> ActionError {
        let error = failed(phase, detail);
        match remove_clone(host, &name) {
            Ok(()) => error,
            Err(cleanup) => failed(
                "cleanup",
                format!("{}; the clone is still there: {cleanup}", error.message()),
            ),
        }
    };

    let clone = VmpalCommand::Clone {
        template: template_path,
        clone: clone_path,
    };
    if let Err(e) = checked(host, &clone) {
        return Err(fail("clone", e));
    }
    let configure = VmpalCommand::Configure {
        name: name.clone(),
        host_port: params.host_port,
    };
    if let Err(e) = checked(host, &configure) {
        return Err(fail("network", e));
    }
    let start = VmpalCommand::Start { name: name.clone() };
    match host.run(&start) {
        Ok(output) if output.success => {}
        Ok(output) if is_vm_limit_error(&output.stdout, &output.stderr) => {
            return Err(match remove_clone(host, &name) {
                Ok(()) => ActionError::from_parts(
                    format!(
                        "{INSTANCE_VM_LIMIT_REACHED}: the host is at its virtual machine limit"
                    ),
                    Some(INSTANCE_VM_LIMIT_REACHED.into()),
                    Some("start".into()),
                ),
                Err(cleanup) => failed(
                    "cleanup",
                    format!("the host is at its VM limit and the clone is still there: {cleanup}"),
                ),
            });
        }
        Ok(output) => {
            return Err(fail(
                "start",
                format!("vmpal start failed: {}", describe(&output)),
            ));
        }
        Err(e) => return Err(fail("start", format!("vmpal start did not run: {e}"))),
    }

    let status = match checked(host, &VmpalCommand::Status { name: name.clone() }) {
        Ok(output) => parse_status(&output.stdout),
        Err(e) => return Err(fail("start", e)),
    };
    let address = match status {
        Ok(status) if status.running == Some(false) => {
            return Err(fail(
                "start",
                "the VM is not running after vmpal start".into(),
            ));
        }
        Ok(status) => status.address,
        Err(e) => {
            tracing::warn!(error = %e, vm = %name, "VM status unreadable");
            None
        }
    };
    Ok(json!({
        "platform": "macos",
        "clone": name,
        "template": template.name,
        "network": "shared",
        "address": address,
        "host_port": params.host_port,
    }))
}

/// `instance.destroy`: stops the VM, then deletes its clone bundle. A VM already stopped, or a bundle already gone,
/// is progress.
///
/// # Errors
/// `validation.failed` for bad params, and an uncoded failure with phase `cleanup` while the VM or its bundle remains.
pub(crate) fn destroy(host: &dyn Host, params: &Value) -> Result<Value, ActionError> {
    let params: DestroyParams = serde_json::from_value(params.clone())
        .map_err(|e| invalid(format!("invalid instance.destroy params: {e}")))?;
    let name = clone_name(params.instance_id);
    remove_clone(host, &name).map_err(|e| failed("cleanup", e))?;
    Ok(json!({"platform": "macos", "clone": name, "removed": true}))
}

/// Stops and deletes the Orbit clones missing from `inventory` (the Instance IDs the Gateway knows).
///
/// Returns the clones removed. One clone that cannot be removed does not stop the rest; the first failure is returned
/// after the sweep.
///
/// # Errors
/// The list could not be read, or a clone could not be removed.
pub(crate) fn reconcile_orphans(
    host: &dyn Host,
    inventory: &HashSet<u64>,
) -> Result<Vec<String>, String> {
    let output = checked(host, &VmpalCommand::List)?;
    let listed = parse_list(&output.stdout)?;
    let mut removed = Vec::new();
    let mut first_error = None;
    for name in orphans(&listed, inventory) {
        match remove_clone(host, &name) {
            Ok(()) => removed.push(name),
            Err(e) => {
                first_error.get_or_insert(format!("{name}: {e}"));
            }
        }
    }
    first_error.map_or(Ok(removed), Err)
}

/// A run that exited 0.
fn checked(host: &dyn Host, command: &VmpalCommand) -> Result<CmdOutput, String> {
    let output = host.run(command)?;
    if output.success {
        Ok(output)
    } else {
        Err(format!("vmpal exited non-zero: {}", describe(&output)))
    }
}

/// Stops the VM `name`, then removes its bundle. Both already done is `Ok`.
fn remove_clone(host: &dyn Host, name: &str) -> Result<(), String> {
    stop_vm(host, name)?;
    host.remove_bundle(&clone_bundle(name))
        .map_err(|e| format!("cannot delete the clone bundle: {e}"))
}

/// `stop --force`; when it fails, the VM counts as stopped if the list shows it absent or not running.
fn stop_vm(host: &dyn Host, name: &str) -> Result<(), String> {
    let stop = VmpalCommand::Stop {
        name: name.to_owned(),
    };
    let reason = match host.run(&stop) {
        Ok(output) if output.success => return Ok(()),
        Ok(output) => describe(&output),
        Err(e) => e,
    };
    let listed = checked(host, &VmpalCommand::List)
        .and_then(|output| parse_list(&output.stdout))
        .map_err(|e| format!("cannot stop the VM ({reason}) or confirm it stopped ({e})"))?;
    match listed.iter().find(|vm| vm.name == name) {
        Some(vm) if vm.running != Some(false) => Err(format!("cannot stop the VM: {reason}")),
        _ => Ok(()),
    }
}

#[cfg(test)]
pub(crate) mod fake {
    use std::cell::RefCell;
    use std::collections::{BTreeSet, VecDeque};
    use std::path::PathBuf;

    use super::*;

    type Queue = VecDeque<Result<CmdOutput, String>>;

    /// A scripted host: `vmpal` runs answer from per-subcommand queues, bundles live in a set.
    #[derive(Default)]
    pub(crate) struct FakeHost {
        pub(crate) runs: RefCell<Vec<VmpalCommand>>,
        pub(crate) bundles: RefCell<BTreeSet<PathBuf>>,
        /// Answers by subcommand word; an empty queue answers success with empty output.
        pub(crate) answers: RefCell<Vec<(&'static str, Queue)>>,
        pub(crate) remove_fails: RefCell<bool>,
        /// Bundle removal fails once a `clone` ran, so the clean-slate removal before it still works.
        pub(crate) remove_fails_after_clone: RefCell<bool>,
    }

    pub(crate) fn ok(stdout: &str) -> Result<CmdOutput, String> {
        Ok(CmdOutput {
            success: true,
            stdout: stdout.into(),
            stderr: String::new(),
        })
    }

    pub(crate) fn exit_error(stderr: &str) -> Result<CmdOutput, String> {
        Ok(CmdOutput {
            success: false,
            stdout: String::new(),
            stderr: stderr.into(),
        })
    }

    impl FakeHost {
        pub(crate) fn with_template(name: &str) -> Self {
            let host = Self::default();
            host.bundles.borrow_mut().insert(template_bundle(name));
            host
        }

        pub(crate) fn answer(&self, word: &'static str, result: Result<CmdOutput, String>) {
            let mut answers = self.answers.borrow_mut();
            if let Some((_, queue)) = answers.iter_mut().find(|(w, _)| *w == word) {
                queue.push_back(result);
            } else {
                answers.push((word, VecDeque::from([result])));
            }
        }

        pub(crate) fn words(&self) -> Vec<String> {
            self.runs
                .borrow()
                .iter()
                .map(|c| c.args()[0].clone())
                .collect()
        }
    }

    impl Host for FakeHost {
        fn run(&self, command: &VmpalCommand) -> Result<CmdOutput, String> {
            self.runs.borrow_mut().push(command.clone());
            let word = command.args()[0].clone();
            if let VmpalCommand::Clone { clone, .. } = command {
                self.bundles.borrow_mut().insert(clone.clone());
            }
            let mut answers = self.answers.borrow_mut();
            answers
                .iter_mut()
                .find(|(w, _)| *w == word)
                .and_then(|(_, queue)| queue.pop_front())
                .unwrap_or_else(|| ok(""))
        }

        fn bundle_exists(&self, path: &Path) -> bool {
            self.bundles.borrow().contains(path)
        }

        fn remove_bundle(&self, path: &Path) -> Result<(), String> {
            let cloned = self
                .runs
                .borrow()
                .iter()
                .any(|c| matches!(c, VmpalCommand::Clone { .. }));
            if *self.remove_fails.borrow() || (cloned && *self.remove_fails_after_clone.borrow()) {
                return Err("permission denied".into());
            }
            self.bundles.borrow_mut().remove(path);
            Ok(())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::fake::{FakeHost, exit_error, ok};
    use super::*;

    fn order(extra: Value) -> Value {
        let mut base =
            json!({"instance_id": 7, "vm_template": {"name": "mac-base"}, "host_port": 41000});
        base.as_object_mut()
            .expect("object")
            .extend(extra.as_object().expect("object").clone());
        base
    }

    #[test]
    fn create_clones_pins_shared_nat_and_starts() {
        let host = FakeHost::with_template("mac-base");
        host.answer(
            "status",
            ok(r#"{"state":"running","ip_address":"192.168.64.9"}"#),
        );
        let out = create(&host, &order(json!({}))).unwrap();
        assert_eq!(out["clone"], "orbit-task-7");
        assert_eq!(out["address"], "192.168.64.9");
        assert_eq!(out["network"], "shared");
        assert_eq!(out["host_port"], 41000);
        // The first `stop` is the clean-slate removal of an earlier attempt's clone.
        assert_eq!(host.words(), ["stop", "clone", "set", "start", "status"]);
        assert!(host.bundle_exists(&clone_bundle("orbit-task-7")));
        assert!(host.bundle_exists(&template_bundle("mac-base")));
    }

    #[test]
    fn the_template_name_comes_from_the_order() {
        let host = FakeHost::with_template("nick-vm");
        let params = order(json!({"vm_template": {"name": "nick-vm"}}));
        create(&host, &params).unwrap();
        let clone = host
            .runs
            .borrow()
            .iter()
            .find_map(|c| match c {
                VmpalCommand::Clone { template, .. } => Some(template.clone()),
                _ => None,
            })
            .unwrap();
        assert_eq!(clone, template_bundle("nick-vm"));
    }

    #[test]
    fn create_refuses_bad_orders_before_running_anything() {
        let host = FakeHost::with_template("mac-base");
        let cases = [
            order(json!({"source": {"instance_id": 1, "snapshot": "s"}})),
            json!({"instance_id": 7, "host_port": 41000}),
            order(json!({"vm_template": {"name": "../etc"}})),
            order(json!({"vm_template": {"name": ".."}})),
            order(json!({"host_port": 0})),
            order(json!({"vm_template": {"name": "absent"}})),
            json!({}),
        ];
        for case in cases {
            let error = create(&host, &case).unwrap_err();
            assert_eq!(error.code(), "validation.failed", "{case}");
        }
        assert!(host.runs.borrow().is_empty());
    }

    #[test]
    fn a_failed_clone_leaves_no_bundle() {
        let host = FakeHost::with_template("mac-base");
        host.answer("clone", exit_error("copy failed"));
        let error = create(&host, &order(json!({}))).unwrap_err();
        assert_eq!(error.phase(), Some("clone"));
        assert!(error.message().contains("copy failed"));
        assert!(!host.bundle_exists(&clone_bundle("orbit-task-7")));
        assert_eq!(host.words().last().map(String::as_str), Some("stop"));
    }

    #[test]
    fn a_failed_network_or_start_removes_the_partial_clone() {
        for word in ["set", "start", "status"] {
            let host = FakeHost::with_template("mac-base");
            host.answer(word, exit_error("boom"));
            let error = create(&host, &order(json!({}))).unwrap_err();
            assert_ne!(error.code(), INSTANCE_VM_LIMIT_REACHED, "{word}");
            assert!(!host.bundle_exists(&clone_bundle("orbit-task-7")), "{word}");
            assert!(host.bundle_exists(&template_bundle("mac-base")));
        }
    }

    #[test]
    fn a_vm_that_is_not_running_after_start_is_removed() {
        let host = FakeHost::with_template("mac-base");
        host.answer("status", ok(r#"{"state":"stopped"}"#));
        let error = create(&host, &order(json!({}))).unwrap_err();
        assert_eq!(error.phase(), Some("start"));
        assert!(!host.bundle_exists(&clone_bundle("orbit-task-7")));
    }

    #[test]
    fn the_vm_limit_is_a_typed_error_and_removes_the_clone() {
        let host = FakeHost::with_template("mac-base");
        host.answer(
            "start",
            exit_error("VZErrorDomain: VZErrorVirtualMachineLimitExceeded"),
        );
        let error = create(&host, &order(json!({}))).unwrap_err();
        assert_eq!(error.code(), INSTANCE_VM_LIMIT_REACHED);
        assert!(!host.bundle_exists(&clone_bundle("orbit-task-7")));
        assert!(host.bundle_exists(&template_bundle("mac-base")));
    }

    #[test]
    fn a_vm_limit_whose_clone_cannot_be_removed_is_not_reported_as_retryable() {
        let host = FakeHost::with_template("mac-base");
        host.answer("start", exit_error("Maximum number of virtual machines"));
        *host.remove_fails_after_clone.borrow_mut() = true;
        let error = create(&host, &order(json!({}))).unwrap_err();
        assert_ne!(error.code(), INSTANCE_VM_LIMIT_REACHED);
        assert_eq!(error.phase(), Some("cleanup"));
        assert!(error.message().contains("still there"));
    }

    #[test]
    fn destroy_stops_then_deletes_and_is_repeatable() {
        let host = FakeHost::default();
        host.bundles
            .borrow_mut()
            .insert(clone_bundle("orbit-task-7"));
        let out = destroy(&host, &json!({"instance_id": 7, "nested": false})).unwrap();
        assert_eq!(out["removed"], true);
        assert!(!host.bundle_exists(&clone_bundle("orbit-task-7")));
        // Again, with the VM stopped and the bundle gone.
        host.answer("stop", exit_error("no such VM"));
        host.answer("list", ok("[]"));
        destroy(&host, &json!({"instance_id": 7})).unwrap();
    }

    #[test]
    fn destroy_fails_while_the_vm_runs_or_the_delete_fails() {
        let host = FakeHost::default();
        host.answer("stop", exit_error("busy"));
        host.answer("list", ok(r#"[{"name":"orbit-task-7","running":true}]"#));
        let error = destroy(&host, &json!({"instance_id": 7})).unwrap_err();
        assert_eq!(error.phase(), Some("cleanup"));

        let host = FakeHost::default();
        *host.remove_fails.borrow_mut() = true;
        let error = destroy(&host, &json!({"instance_id": 7})).unwrap_err();
        assert!(error.message().contains("clone bundle"));
        assert!(destroy(&host, &json!({})).is_err());
    }

    #[test]
    fn reconciliation_removes_only_orbit_clones_the_gateway_does_not_know() {
        let host = FakeHost::default();
        for name in ["orbit-task-1", "orbit-task-2", "mac-base", "mac-vm"] {
            host.bundles.borrow_mut().insert(clone_bundle(name));
        }
        host.answer(
            "list",
            ok(r#"[{"name":"mac-base"},{"name":"mac-vm"},{"name":"orbit-task-1"},{"name":"orbit-task-2"}]"#),
        );
        let removed = reconcile_orphans(&host, &HashSet::from([1])).unwrap();
        assert_eq!(removed, ["orbit-task-2"]);
        let stopped: Vec<String> = host
            .runs
            .borrow()
            .iter()
            .filter_map(|c| match c {
                VmpalCommand::Stop { name } => Some(name.clone()),
                _ => None,
            })
            .collect();
        assert_eq!(stopped, ["orbit-task-2"]);
        for kept in ["orbit-task-1", "mac-base", "mac-vm"] {
            assert!(host.bundle_exists(&clone_bundle(kept)), "{kept}");
        }
    }

    #[test]
    fn reconciliation_reads_nothing_it_cannot_parse() {
        let host = FakeHost::default();
        host.answer("list", ok("garbage"));
        assert!(reconcile_orphans(&host, &HashSet::new()).is_err());
        assert_eq!(host.words(), ["list"]);
    }
}
