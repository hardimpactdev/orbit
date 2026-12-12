//! The Conn relay's macOS guest: a task clone's Conn Server, reached through the host's forward and the VM's own
//! command channel.
//!
//! The Gateway never connects to a guest. The agent reaches the server at `127.0.0.1:<host_port>`, the port VMPal
//! forwards to the guest's 3773, and runs the server's CLI and reads turn receipts inside the guest with `vmpal exec`.
//! The guest contract below (where the server, its state and the workspace live) is what the `mac-base` bake
//! must provide; it is pinned here so the host and the template agree in one place.
//!
//! The decisions are plain code over the [`Host`] trait and run in Linux tests with a fake host.

use orbit_agent::conn_guest::Guest;
use orbit_agent::conn_relay::{MAX_RECEIPT_BYTES, file_id};
use orbit_proto::conn::ReceiptFile;
use zeroize::Zeroizing;

use super::cli::VmpalCommand;
use super::lifecycle::{CmdOutput, Host};
use super::names::clone_name;
use super::ports::Ports;

/// The server the template carries, run as the guest user.
pub(crate) const GUEST_CONN_BINARY: &str = "/opt/conn-server/current/conn-server";
/// The server's state folder in the guest. A clone is one Instance, so it holds one server.
pub(crate) const GUEST_CONN_STATE: &str = "/opt/conn-server/state";
/// The task checkout in the guest. It is the Instance workspace path; the golden template provides `/srv` through
/// `/etc/synthetic.conf`.
pub(crate) const GUEST_WORKSPACE: &str = orbit_proto::INSTANCE_WORKSPACE;

/// Where a [`Host`] for the next `vmpal` run comes from. It is asked for every run: the account that owns the VMs can
/// change while the agent runs.
pub(crate) trait HostSource: Send + Sync + 'static {
    /// # Errors
    /// The account that owns the VMs cannot be resolved.
    fn host(&self) -> Result<Box<dyn Host>, String>;
}

/// The guests of this Mac.
pub(crate) struct VmGuest<S> {
    source: S,
    ports: Ports,
}

impl<S> VmGuest<S> {
    pub(crate) fn new(source: S, ports: Ports) -> Self {
        Self { source, ports }
    }
}

/// Runs the server's CLI in the clone of `instance`, on the clone's own state. Only the CLI's output is read: a failure
/// names its exit, never its output, which can hold a token.
fn conn_cli(host: &dyn Host, instance: u64, args: &[&str]) -> Result<Zeroizing<String>, String> {
    let argv = [GUEST_CONN_BINARY]
        .into_iter()
        .chain(args.iter().copied())
        .chain(["--base-dir", GUEST_CONN_STATE])
        .map(str::to_owned)
        .collect();
    let command = VmpalCommand::Exec {
        name: clone_name(instance),
        argv,
    };
    let CmdOutput {
        success,
        stdout,
        stderr,
    } = host
        .run(&command)
        .map_err(|e| format!("conn-server exec: {e}"))?;
    let stdout = Zeroizing::new(stdout);
    let _stderr = Zeroizing::new(stderr);
    if success {
        Ok(stdout)
    } else {
        Err("conn-server exited with a failure".into())
    }
}

/// Reads one turn receipt from the clone's checkout.
fn read_receipt(host: &dyn Host, instance: u64, run_id: &str) -> ReceiptFile {
    if !file_id(run_id) {
        return ReceiptFile::Invalid;
    }
    let command = VmpalCommand::Exec {
        name: clone_name(instance),
        argv: vec![
            "/bin/cat".into(),
            format!("{GUEST_WORKSPACE}/.git/orbit/receipts/{run_id}.json"),
        ],
    };
    let Ok(output) = host.run(&command) else {
        return ReceiptFile::Unreadable;
    };
    if !output.success {
        return if output.stderr.contains("No such file") {
            ReceiptFile::Missing
        } else {
            ReceiptFile::Unreadable
        };
    }
    if output.stdout.len() > MAX_RECEIPT_BYTES || output.stdout.contains('\u{FFFD}') {
        ReceiptFile::Invalid
    } else {
        ReceiptFile::Present(output.stdout)
    }
}

impl<S: HostSource> Guest for VmGuest<S> {
    fn origin(&self, instance: u64) -> Result<String, String> {
        let port = self.ports.get(instance).ok_or_else(|| {
            format!("conn.environment_missing: instance {instance} has no Conn Server forward")
        })?;
        Ok(format!("http://127.0.0.1:{port}"))
    }

    fn cli(&self, instance: u64, args: &[&str]) -> Result<Zeroizing<String>, String> {
        conn_cli(self.source.host()?.as_ref(), instance, args)
    }

    fn receipt(&self, instance: u64, run_id: &str) -> ReceiptFile {
        match self.source.host() {
            Ok(host) => read_receipt(host.as_ref(), instance, run_id),
            Err(_) => ReceiptFile::Unreadable,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::lifecycle::fake::{FakeHost, exit_error, ok};
    use super::*;

    /// A Mac whose VM-owning account cannot be resolved.
    struct NoAccount;

    impl HostSource for NoAccount {
        fn host(&self) -> Result<Box<dyn Host>, String> {
            Err("no primary account".into())
        }
    }

    #[test]
    fn the_cli_runs_in_the_clone_on_its_own_state_with_no_token_in_the_arguments() {
        let host = FakeHost::default();
        host.answer("exec", ok(r#"{"sessionId":"s","token":"t"}"#));
        let out = conn_cli(&host, 7, &["auth", "session", "list", "--json"]).unwrap();
        assert_eq!(out.as_str(), r#"{"sessionId":"s","token":"t"}"#);
        let runs = host.runs.borrow();
        assert_eq!(
            runs[0].args(),
            [
                "exec",
                "orbit-task-7",
                "--",
                GUEST_CONN_BINARY,
                "auth",
                "session",
                "list",
                "--json",
                "--base-dir",
                GUEST_CONN_STATE
            ]
        );
    }

    #[test]
    fn a_failed_cli_names_its_exit_and_never_its_output() {
        let host = FakeHost::default();
        host.answer("exec", exit_error("token=hunter2 denied"));
        let error = conn_cli(&host, 7, &["auth"]).unwrap_err();
        assert!(!error.contains("hunter2"), "{error}");
        let host = FakeHost::default();
        host.answer("exec", Err("timed out".into()));
        assert!(
            conn_cli(&host, 7, &["auth"])
                .unwrap_err()
                .contains("timed out")
        );
    }

    #[test]
    fn a_receipt_is_read_from_the_checkout_and_judged_like_the_linux_one() {
        let host = FakeHost::default();
        host.answer("exec", ok(r#"{"candidate_commit":"c"}"#));
        assert_eq!(
            read_receipt(&host, 7, "run:thread:3"),
            ReceiptFile::Present(r#"{"candidate_commit":"c"}"#.into())
        );
        assert_eq!(
            host.runs.borrow()[0].args(),
            [
                "exec",
                "orbit-task-7",
                "--",
                "/bin/cat",
                "/srv/workspace/.git/orbit/receipts/run:thread:3.json"
            ]
        );
        host.answer("exec", exit_error("cat: x: No such file or directory"));
        assert_eq!(read_receipt(&host, 7, "run:thread:3"), ReceiptFile::Missing);
        host.answer("exec", exit_error("Operation not permitted"));
        assert_eq!(
            read_receipt(&host, 7, "run:thread:3"),
            ReceiptFile::Unreadable
        );
        host.answer("exec", ok(&"x".repeat(MAX_RECEIPT_BYTES + 1)));
        assert_eq!(read_receipt(&host, 7, "run:thread:3"), ReceiptFile::Invalid);
        host.answer("exec", ok("bad \u{FFFD} bytes"));
        assert_eq!(read_receipt(&host, 7, "run:thread:3"), ReceiptFile::Invalid);
    }

    #[test]
    fn a_run_id_that_is_not_one_filename_component_runs_nothing() {
        let host = FakeHost::default();
        assert_eq!(
            read_receipt(&host, 7, "../etc/passwd"),
            ReceiptFile::Invalid
        );
        assert!(host.runs.borrow().is_empty());
    }

    #[test]
    fn the_guest_is_reached_at_its_reserved_loopback_port_and_nowhere_else() {
        let dir = tempfile::tempdir().unwrap();
        let ports = Ports::new(dir.path());
        let guest = VmGuest::new(NoAccount, ports.clone());
        assert!(
            guest
                .origin(7)
                .unwrap_err()
                .starts_with("conn.environment_missing")
        );
        ports.reserve(7, 41000).unwrap();
        assert_eq!(guest.origin(7).unwrap(), "http://127.0.0.1:41000");
        ports.release(7).unwrap();
        assert!(guest.origin(7).is_err());
    }

    #[test]
    fn an_unresolvable_account_fails_the_call_without_running_vmpal() {
        let dir = tempfile::tempdir().unwrap();
        let guest = VmGuest::new(NoAccount, Ports::new(dir.path()));
        assert!(guest.cli(7, &["auth"]).is_err());
        assert_eq!(guest.receipt(7, "run:t:1"), ReceiptFile::Unreadable);
    }
}
