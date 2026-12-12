//! `instance.create`, `instance.destroy` and orphan reconciliation for macOS VMPal clones. Reconciliation is tested but
//! not yet run at startup; see the module note in `mod.rs`.
//!
//! All decisions live here against the [`Host`] trait, so Linux CI runs them with a fake host. VMPal addresses VMs by
//! name, so the template and the clone are names here, never bundle paths.

use std::collections::HashSet;

use orbit_proto::ActionError;
use orbit_proto::instance::{INSTANCE_VM_LIMIT_REACHED, VmTemplate};
use serde::Deserialize;
use serde_json::{Value, json};

use super::cli::VmpalCommand;
use super::names::{clone_name, orbit_clone_instance, validate_template_name};
use super::parse::{VmEntry, is_vm_limit_error, orphans, parse_list, parse_status};
use super::ports::MIN_PORT;

/// What one `vmpal` run answered.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct CmdOutput {
    pub(crate) success: bool,
    pub(crate) stdout: String,
    pub(crate) stderr: String,
}

/// The host side of the lifecycle: the `vmpal` CLI.
pub(crate) trait Host {
    /// Runs one `vmpal` subcommand. `Err` means it could not run to an exit status (spawn failure, timeout).
    fn run(&self, command: &VmpalCommand) -> Result<CmdOutput, String>;

    /// Copies `contents` to `guest_path` (relative to the guest account's home) in the running clone `name`, with
    /// `vmpal cp`. The host stages the bytes in a private file that exists only for the copy.
    fn copy_in(&self, name: &str, guest_path: &str, contents: &[u8]) -> Result<CmdOutput, String>;
}

/// The guest directory that holds the model environment, relative to the guest account's home.
const GUEST_MODEL_DIR: &str = ".config/orbit";
/// The guest file Conn Server and the model clients read, relative to the guest account's home.
const GUEST_MODEL_ENV: &str = ".config/orbit/model.env";

/// The params of a macOS `instance.create` this module reads. Others are ignored.
#[derive(Debug, Deserialize)]
struct CreateParams {
    instance_id: u64,
    #[serde(default)]
    vm_template: Option<VmTemplate>,
    /// The Linux clone source. Its presence beside `vm_template` is refused.
    #[serde(default)]
    source: Option<Value>,
    /// The Instance's Conn Server, as the Gateway sends it for every node: its node port is the host port that
    /// forwards to the guest's Conn Server.
    conn: ConnParams,
}

#[derive(Debug, Deserialize)]
struct ConnParams {
    port: u16,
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
    let host_port = params.conn.port;
    if host_port < MIN_PORT {
        return Err(invalid(format!(
            "conn.port must be {MIN_PORT} or higher: the host binds it without privilege"
        )));
    }
    let name = clone_name(params.instance_id);

    let listed = list(host).map_err(|e| failed("clone", e))?;
    if !listed.iter().any(|vm| vm.name == template.name) {
        return Err(invalid(format!(
            "vm template {} does not exist on this node",
            template.name
        )));
    }
    if listed.iter().any(|vm| vm.name == name) {
        remove_clone(host, &name)
            .map_err(|e| failed("cleanup", format!("cannot clear an earlier clone: {e}")))?;
    }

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
        template: template.name.clone(),
        clone: name.clone(),
    };
    if let Err(e) = checked(host, &clone) {
        return Err(fail("clone", e));
    }
    let configure = VmpalCommand::Configure {
        name: name.clone(),
        host_port,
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
        Ok(status) if !status.running => {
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
        "host_port": host_port,
    }))
}

/// `instance.destroy`: turns the VM off and deletes it. A VM already gone is progress.
///
/// # Errors
/// `validation.failed` for bad params, and an uncoded failure with phase `cleanup` while the VM remains.
pub(crate) fn destroy(host: &dyn Host, params: &Value) -> Result<Value, ActionError> {
    let params: DestroyParams = serde_json::from_value(params.clone())
        .map_err(|e| invalid(format!("invalid instance.destroy params: {e}")))?;
    let name = clone_name(params.instance_id);
    remove_clone(host, &name).map_err(|e| failed("cleanup", e))?;
    Ok(json!({"platform": "macos", "clone": name, "removed": true}))
}

/// Deletes the Orbit clones missing from `inventory` (the Instance IDs the Gateway knows).
///
/// Returns the clones removed. One clone that cannot be removed does not stop the rest; the first failure is returned
/// after the sweep.
///
/// # Errors
/// The list could not be read, or a clone could not be removed.
// Unwired until the Gateway serves a node-scoped inventory of non-destroyed Instances; tests exercise it.
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) fn reconcile_orphans(
    host: &dyn Host,
    inventory: &HashSet<u64>,
) -> Result<Vec<String>, String> {
    let listed = list(host)?;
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

/// The Instance IDs of the Orbit clones VMPal holds.
///
/// # Errors
/// The list could not be read.
pub(crate) fn clone_instances(host: &dyn Host) -> Result<Vec<u64>, String> {
    Ok(list(host)?
        .iter()
        .filter_map(|vm| orbit_clone_instance(&vm.name))
        .collect())
}

/// Puts `contents` (the guest's model environment, which holds the clone's placeholder token) in the running clone of
/// `instance_id` at `~/.config/orbit/model.env`, readable by the guest account only.
///
/// The directory is closed (`0700`) before the file lands, and the file is `0600` once it has. The token travels in a
/// private host file and `vmpal cp`, never in an argument, an Operation output or a log.
///
/// # Errors
/// A guest command or the copy failed. The message never holds `contents`.
pub(crate) fn deliver_model_env(
    host: &dyn Host,
    instance_id: u64,
    contents: &str,
) -> Result<(), String> {
    let name = clone_name(instance_id);
    let guest = |command: &[&str]| VmpalCommand::Exec {
        name: name.clone(),
        argv: command.iter().map(|part| (*part).to_owned()).collect(),
    };
    checked(host, &guest(&["/bin/mkdir", "-p", GUEST_MODEL_DIR]))?;
    checked(host, &guest(&["/bin/chmod", "0700", GUEST_MODEL_DIR]))?;
    let copied = host.copy_in(&name, GUEST_MODEL_ENV, contents.as_bytes())?;
    if !copied.success {
        return Err(format!("vmpal cp failed: {}", describe(&copied)));
    }
    checked(host, &guest(&["/bin/chmod", "0600", GUEST_MODEL_ENV]))?;
    Ok(())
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

/// The VMs VMPal lists.
fn list(host: &dyn Host) -> Result<Vec<VmEntry>, String> {
    let output = checked(host, &VmpalCommand::List)?;
    parse_list(&output.stdout)
}

/// `delete --force --permanently`; when it fails, the VM counts as gone if the list no longer shows it.
fn remove_clone(host: &dyn Host, name: &str) -> Result<(), String> {
    let delete = VmpalCommand::Delete {
        name: name.to_owned(),
    };
    let reason = match host.run(&delete) {
        Ok(output) if output.success => return Ok(()),
        Ok(output) => describe(&output),
        Err(e) => e,
    };
    let listed = list(host)
        .map_err(|e| format!("cannot delete the VM ({reason}) or confirm it is gone ({e})"))?;
    if listed.iter().any(|vm| vm.name == name) {
        Err(format!("cannot delete the VM: {reason}"))
    } else {
        Ok(())
    }
}

#[cfg(test)]
pub(crate) mod fake {
    use std::cell::RefCell;
    use std::collections::{BTreeSet, VecDeque};

    use super::*;

    type Queue = VecDeque<Result<CmdOutput, String>>;

    /// A scripted host: `vmpal` runs answer from per-subcommand queues, else from the set of VMs it holds.
    #[derive(Default)]
    pub(crate) struct FakeHost {
        pub(crate) runs: RefCell<Vec<VmpalCommand>>,
        /// The VMs VMPal holds: templates and clones.
        pub(crate) vms: RefCell<BTreeSet<String>>,
        /// Answers by subcommand word; an empty queue falls back to the VM set.
        pub(crate) answers: RefCell<Vec<(&'static str, Queue)>>,
        pub(crate) delete_fails: RefCell<bool>,
        /// `delete` fails once a `clone` ran, so the clean-slate delete before it still works.
        pub(crate) delete_fails_after_clone: RefCell<bool>,
        /// What `copy_in` was asked to copy: clone, guest path and bytes.
        pub(crate) copies: RefCell<Vec<(String, String, Vec<u8>)>>,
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

    /// `list --json` as the real CLI prints it.
    pub(crate) fn list_of(names: &[&str]) -> String {
        let vms: Vec<Value> = names
            .iter()
            .map(|name| json!({"name": name, "state": "stopped"}))
            .collect();
        json!({ "vms": vms }).to_string()
    }

    impl FakeHost {
        pub(crate) fn with_template(name: &str) -> Self {
            let host = Self::default();
            host.vms.borrow_mut().insert(name.to_owned());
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

        pub(crate) fn has_vm(&self, name: &str) -> bool {
            self.vms.borrow().contains(name)
        }

        fn cloned(&self) -> bool {
            self.runs
                .borrow()
                .iter()
                .any(|c| matches!(c, VmpalCommand::Clone { .. }))
        }
    }

    impl Host for FakeHost {
        fn run(&self, command: &VmpalCommand) -> Result<CmdOutput, String> {
            let cloned_before = self.cloned();
            self.runs.borrow_mut().push(command.clone());
            let word = command.args()[0].clone();
            let queued = self
                .answers
                .borrow_mut()
                .iter_mut()
                .find(|(w, _)| *w == word)
                .and_then(|(_, queue)| queue.pop_front());
            if let Some(answer) = queued {
                if let (Ok(output), VmpalCommand::Clone { clone, .. }) = (&answer, command)
                    && output.success
                {
                    self.vms.borrow_mut().insert(clone.clone());
                }
                return answer;
            }
            match command {
                VmpalCommand::Clone { clone, .. } => {
                    self.vms.borrow_mut().insert(clone.clone());
                    ok("")
                }
                VmpalCommand::Delete { name } => {
                    if *self.delete_fails.borrow()
                        || (cloned_before && *self.delete_fails_after_clone.borrow())
                    {
                        return exit_error("permission denied");
                    }
                    if self.vms.borrow_mut().remove(name) {
                        ok("")
                    } else {
                        exit_error(&format!("vmpal: VMPal has no VM “{name}”."))
                    }
                }
                VmpalCommand::List => {
                    let names: Vec<String> = self.vms.borrow().iter().cloned().collect();
                    let names: Vec<&str> = names.iter().map(String::as_str).collect();
                    ok(&list_of(&names))
                }
                VmpalCommand::Status { .. } => ok(r#"{"state":"running"}"#),
                VmpalCommand::Configure { .. }
                | VmpalCommand::Start { .. }
                | VmpalCommand::Exec { .. }
                | VmpalCommand::CopyIn { .. } => ok(""),
            }
        }

        fn copy_in(
            &self,
            name: &str,
            guest_path: &str,
            contents: &[u8],
        ) -> Result<CmdOutput, String> {
            self.copies.borrow_mut().push((
                name.to_owned(),
                guest_path.to_owned(),
                contents.to_vec(),
            ));
            self.run(&VmpalCommand::CopyIn {
                name: name.to_owned(),
                host_path: "<staged>".into(),
                guest_path: guest_path.to_owned(),
            })
        }
    }
}

#[cfg(test)]
mod tests {
    use super::fake::{FakeHost, exit_error, list_of, ok};
    use super::*;

    fn order(extra: Value) -> Value {
        let mut base = json!({
            "instance_id": 7,
            "vm_template": {"name": "mac-base"},
            "conn": {"listen": "10.44.0.5", "port": 41000, "label": "x.shop", "title": "Shop"},
        });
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
            ok(r#"{"state":"running","vm":{"internetAddress":"192.168.64.9"}}"#),
        );
        let out = create(&host, &order(json!({}))).unwrap();
        assert_eq!(out["clone"], "orbit-task-7");
        assert_eq!(out["address"], "192.168.64.9");
        assert_eq!(out["network"], "shared");
        assert_eq!(out["host_port"], 41000);
        // One list finds the template and no earlier clone, so nothing is deleted first.
        assert_eq!(host.words(), ["list", "clone", "set", "start", "status"]);
        assert!(host.has_vm("orbit-task-7"));
        assert!(host.has_vm("mac-base"));
        let forward = host.runs.borrow()[2].args();
        assert_eq!(forward.last().map(String::as_str), Some("41000:3773"));
    }

    #[test]
    fn an_earlier_clone_of_the_instance_is_deleted_first() {
        let host = FakeHost::with_template("mac-base");
        host.vms.borrow_mut().insert("orbit-task-7".into());
        create(&host, &order(json!({}))).unwrap();
        assert_eq!(
            host.words(),
            ["list", "delete", "clone", "set", "start", "status"]
        );
        assert!(host.has_vm("orbit-task-7"));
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
        assert_eq!(clone, "nick-vm");
    }

    #[test]
    fn create_refuses_bad_orders_before_running_anything() {
        let host = FakeHost::with_template("mac-base");
        let cases = [
            order(json!({"source": {"instance_id": 1, "snapshot": "s"}})),
            json!({"instance_id": 7, "conn": {"port": 41000}}),
            order(json!({"vm_template": {"name": "../etc"}})),
            order(json!({"vm_template": {"name": ".."}})),
            order(json!({"conn": {"port": 0}})),
            order(json!({"conn": {"port": 1023}})),
            order(json!({"conn": {"listen": "10.44.0.5"}})),
            json!({"instance_id": 7, "vm_template": {"name": "mac-base"}, "host_port": 41000}),
            json!({}),
        ];
        for case in cases {
            let error = create(&host, &case).unwrap_err();
            assert_eq!(error.code(), "validation.failed", "{case}");
        }
        assert!(host.runs.borrow().is_empty());
    }

    #[test]
    fn a_missing_template_is_refused_after_one_list() {
        let host = FakeHost::with_template("mac-base");
        let params = order(json!({"vm_template": {"name": "absent"}}));
        let error = create(&host, &params).unwrap_err();
        assert_eq!(error.code(), "validation.failed");
        assert_eq!(host.words(), ["list"]);
    }

    #[test]
    fn a_failed_clone_leaves_no_vm() {
        let host = FakeHost::with_template("mac-base");
        host.answer("clone", exit_error("copy failed"));
        let error = create(&host, &order(json!({}))).unwrap_err();
        assert_eq!(error.phase(), Some("clone"));
        assert!(error.message().contains("copy failed"));
        assert!(!host.has_vm("orbit-task-7"));
        assert!(host.has_vm("mac-base"));
        assert_eq!(host.words(), ["list", "clone", "delete", "list"]);
    }

    #[test]
    fn a_failed_network_or_start_removes_the_partial_clone() {
        for word in ["set", "start", "status"] {
            let host = FakeHost::with_template("mac-base");
            host.answer(word, exit_error("boom"));
            let error = create(&host, &order(json!({}))).unwrap_err();
            assert_ne!(error.code(), INSTANCE_VM_LIMIT_REACHED, "{word}");
            assert!(!host.has_vm("orbit-task-7"), "{word}");
            assert!(host.has_vm("mac-base"));
        }
    }

    #[test]
    fn a_vm_that_is_not_running_after_start_is_removed() {
        let host = FakeHost::with_template("mac-base");
        host.answer("status", ok(r#"{"state":"stopped"}"#));
        let error = create(&host, &order(json!({}))).unwrap_err();
        assert_eq!(error.phase(), Some("start"));
        assert!(!host.has_vm("orbit-task-7"));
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
        assert!(!host.has_vm("orbit-task-7"));
        assert!(host.has_vm("mac-base"));
    }

    #[test]
    fn a_vm_limit_whose_clone_cannot_be_removed_is_not_reported_as_retryable() {
        let host = FakeHost::with_template("mac-base");
        host.answer("start", exit_error("Maximum number of virtual machines"));
        *host.delete_fails_after_clone.borrow_mut() = true;
        let error = create(&host, &order(json!({}))).unwrap_err();
        assert_ne!(error.code(), INSTANCE_VM_LIMIT_REACHED);
        assert_eq!(error.phase(), Some("cleanup"));
        assert!(error.message().contains("still there"));
    }

    #[test]
    fn destroy_deletes_and_is_repeatable() {
        let host = FakeHost::default();
        host.vms.borrow_mut().insert("orbit-task-7".into());
        let out = destroy(&host, &json!({"instance_id": 7, "nested": false})).unwrap();
        assert_eq!(out["removed"], true);
        assert!(!host.has_vm("orbit-task-7"));
        // Again, with the VM gone: the delete fails, the list shows it absent, and that is progress.
        destroy(&host, &json!({"instance_id": 7})).unwrap();
        assert_eq!(host.words(), ["delete", "delete", "list"]);
    }

    #[test]
    fn destroy_fails_while_the_vm_remains_or_the_list_is_unreadable() {
        let host = FakeHost::default();
        host.vms.borrow_mut().insert("orbit-task-7".into());
        *host.delete_fails.borrow_mut() = true;
        let error = destroy(&host, &json!({"instance_id": 7})).unwrap_err();
        assert_eq!(error.phase(), Some("cleanup"));
        assert!(error.message().contains("cannot delete the VM"));
        assert!(host.has_vm("orbit-task-7"));

        let host = FakeHost::default();
        host.answer("delete", exit_error("busy"));
        host.answer("list", ok("garbage"));
        let error = destroy(&host, &json!({"instance_id": 7})).unwrap_err();
        assert!(error.message().contains("confirm it is gone"));
        assert!(destroy(&host, &json!({})).is_err());
    }

    #[test]
    fn reconciliation_removes_only_orbit_clones_the_gateway_does_not_know() {
        let host = FakeHost::default();
        host.answer(
            "list",
            ok(&list_of(&[
                "mac-base",
                "mac-vm",
                "orbit-task-1",
                "orbit-task-2",
            ])),
        );
        for name in ["orbit-task-1", "orbit-task-2", "mac-base", "mac-vm"] {
            host.vms.borrow_mut().insert(name.into());
        }
        let removed = reconcile_orphans(&host, &HashSet::from([1])).unwrap();
        assert_eq!(removed, ["orbit-task-2"]);
        let deleted: Vec<String> = host
            .runs
            .borrow()
            .iter()
            .filter_map(|c| match c {
                VmpalCommand::Delete { name } => Some(name.clone()),
                _ => None,
            })
            .collect();
        assert_eq!(deleted, ["orbit-task-2"]);
        for kept in ["orbit-task-1", "mac-base", "mac-vm"] {
            assert!(host.has_vm(kept), "{kept}");
        }
    }

    #[test]
    fn the_model_env_lands_in_a_closed_guest_directory_as_a_private_file() {
        let host = FakeHost::default();
        deliver_model_env(&host, 7, "ANTHROPIC_AUTH_TOKEN=t\n").unwrap();
        assert_eq!(host.words(), ["exec", "exec", "cp", "exec"]);
        let runs = host.runs.borrow();
        let exec = |command: &[&str]| VmpalCommand::Exec {
            name: "orbit-task-7".into(),
            argv: command.iter().map(|part| (*part).to_owned()).collect(),
        };
        assert_eq!(runs[0], exec(&["/bin/mkdir", "-p", ".config/orbit"]));
        assert_eq!(runs[1], exec(&["/bin/chmod", "0700", ".config/orbit"]));
        assert_eq!(
            runs[3],
            exec(&["/bin/chmod", "0600", ".config/orbit/model.env"])
        );
        assert_eq!(
            host.copies.borrow().as_slice(),
            [(
                "orbit-task-7".to_owned(),
                ".config/orbit/model.env".to_owned(),
                b"ANTHROPIC_AUTH_TOKEN=t\n".to_vec()
            )]
        );
    }

    #[test]
    fn a_failed_delivery_stops_at_the_failing_step_and_never_echoes_the_contents() {
        let host = FakeHost::default();
        host.answer("cp", exit_error("no such guest directory"));
        let error = deliver_model_env(&host, 7, "ANTHROPIC_AUTH_TOKEN=secret\n").unwrap_err();
        assert!(error.contains("no such guest directory"));
        assert!(!error.contains("secret"));
        assert_eq!(host.words(), ["exec", "exec", "cp"]);

        let host = FakeHost::default();
        host.answer("exec", exit_error("not running"));
        assert!(deliver_model_env(&host, 7, "x").is_err());
        assert!(host.copies.borrow().is_empty());
    }

    #[test]
    fn clone_instances_lists_only_orbit_clones() {
        let host = FakeHost::default();
        host.answer(
            "list",
            ok(&list_of(&[
                "mac-base",
                "orbit-task-2",
                "orbit-task-007",
                "orbit-task-9",
            ])),
        );
        assert_eq!(clone_instances(&host).unwrap(), [2, 9]);
        host.answer("list", ok("garbage"));
        assert!(clone_instances(&host).is_err());
    }

    #[test]
    fn reconciliation_reads_nothing_it_cannot_parse() {
        let host = FakeHost::default();
        host.answer("list", ok("garbage"));
        assert!(reconcile_orphans(&host, &HashSet::new()).is_err());
        assert_eq!(host.words(), ["list"]);
    }
}
