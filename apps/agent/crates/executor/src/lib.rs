//! The executor: runs Gateway-signed orders on this Node (ADR 0266, ADR 0267, ADR 0271).
//!
//! It is a mode of the one `orbit-agent` binary (ADR 0271 N7):
//!
//! - `orbit-agent execute serve` is the long-running executor that `orbit-executor.service` starts at boot.
//! - `orbit-agent execute relay` is the one relay command, run as `orbit-executor-relay`.

pub mod bus;

use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use orbit_executor_core::action::{Action, Enabled};
use orbit_executor_core::caller::Policy;
use orbit_executor_core::executor::{Executor, Run};
use orbit_executor_core::journal::Outcome;
use orbit_executor_core::order::{PinnedKeys, PowerCheck, VerifiedOrder};
use orbit_executor_core::server::{self, Settings, SOCKET_PATH};
use orbit_executor_core::{ids::NodeId, relay};
use orbit_executor_host::Reach;

const KEYS_PATH: &str = "/etc/orbit/executor/gateway.pub";
const ENABLED_PATH: &str = "/etc/orbit/executor/enabled";
const NODE_PATH: &str = "/etc/orbit/executor/node";
const JOURNAL_PATH: &str = "/var/lib/orbit/executor/journal";
const RELAY_USER: &str = "orbit-executor-relay";
/// The Node's link policy, beside the allowlist in the executor's configuration folder: the destinations `file.ensure` `link`
/// with `at` admits (docs/reference/executor.md#row-2-options).
const LINK_POLICY: &str = "link-destinations";
/// The restore pool's size, which the role writes (ADR 0266: one pool per Node, sized by the swap device, floor 16).
const POOL_PATH: &str = "/etc/orbit/executor/restore-threads";
/// The wake input's `web.ready_seconds`, within 1..=120 s. An order without it gets the power family's default (30 s).
fn ready_bound(input: &serde_json::Value) -> Option<std::time::Duration> {
    input["web"]["ready_seconds"]
        .as_u64()
        .map(|seconds| std::time::Duration::from_secs(seconds.clamp(1, 120)))
}
/// The wake failures the Gateway can act on; any other error reports `instance.container_start_failed`.
const WAKE_CODES: [&str; 4] = [
    "instance.container_frozen_unmanaged",
    "instance.container_stopped",
    "instance.container_start_failed",
    "instance.web_unready",
];

/// Joins the action families to the core. Every action is matched here, so a new one fails the build until
/// its family runs it.
#[derive(Debug)]
struct Families(orbit_executor_power::Power);

impl Run for Families {
    fn target_exists(&self, action: Action, target: &orbit_executor_core::ids::TargetId) -> bool {
        // A discard after the container's removal must still be possible when Incus no longer has the container.
        if matches!(action, Action::Discard) {
            return target
                .as_str()
                .parse::<u64>()
                .is_ok_and(|n| n > 0 && n.to_string() == target.as_str());
        }
        self.0.target_exists(target.as_str())
    }
    // The docker family and a parity `systemd.unit.restart` journal a restart's record; every other action runs as `run`. `run` alone has no journal, so a
    // restart there refuses `docker.record_failed` before it calls Docker.
    fn run_noted(&self, order: &VerifiedOrder, note: &dyn Fn(&serde_json::Value) -> Result<(), String>) -> Outcome {
        match order.action() {
            Action::DockerContainerEnsure => docker_ensure(order),
            Action::DockerContainerRestart => docker_restart(order, note),
            Action::SystemdUnitRestart => unit_restart(order, note),
            _ => self.run(order),
        }
    }
    fn run(&self, order: &VerifiedOrder) -> Outcome {
        // One line per action in wire-name order, each to its own primitive (docs/reference/executor.md#where-a-new-action-goes).
        match order.action() {
            Action::AccountEnsure => host(order, orbit_executor_host::account_ensure, applied),
            Action::AccountRead => host(order, orbit_executor_host::account_read, json),
            Action::CaTrustEnsure => host(order, orbit_executor_host::trust_ensure, applied),
            Action::ConfigApply => host(order, orbit_executor_host::config_apply, applied),
            Action::ConnPairingIssue => host(order, orbit_executor_host::pairing_issue, json),
            Action::ConnProjectEnsure => host(order, orbit_executor_host::project_ensure, applied),
            Action::ConnSessionIssue => host(order, orbit_executor_host::session_issue, json),
            Action::Discard => self.discard(order),
            Action::DockerContainerEnsure => docker_ensure(order),
            Action::DockerContainerRead => docker_read(order),
            Action::DockerContainerRestart => docker_restart(order, &|_| Err("no journal".to_owned())),
            Action::DotenvEnsure => host(order, orbit_executor_host::dotenv_ensure, applied),
            Action::FileEnsure => host(order, orbit_executor_host::file_ensure, applied),
            Action::FileLineEnsure => host(order, orbit_executor_host::line_ensure, applied),
            Action::FileRead => host(order, orbit_executor_host::file_read, json),
            Action::GitBundleEnsure => outside_own(order, &[("path", Reach::Path)], || git(order, orbit_executor_git::bundle_ensure)),
            Action::GitCheckout => outside_own(order, &[("worktree", Reach::Below)], || git(order, orbit_executor_git::checkout)),
            Action::GitConfigEnsure => git(order, orbit_executor_git::config_ensure),
            Action::GitFetch => git(order, orbit_executor_git::fetch),
            Action::GitHistoryRead => git(order, orbit_executor_git::history_read),
            Action::GitRefEnsure => git(order, orbit_executor_git::ref_ensure),
            Action::GitWorktreeRead => git(order, orbit_executor_git::worktree_read),
            Action::HostnameEnsure => host(order, orbit_executor_host::hostname_ensure, applied),
            Action::HttpProbe => host(order, orbit_executor_host::probe, probed),
            Action::IncusAclEnsure => incus(order, orbit_executor_incus::acl_ensure),
            Action::IncusDeviceEnsure => incus(order, orbit_executor_incus::device_ensure),
            Action::IncusInstanceEnsure => incus(order, orbit_executor_incus::instance_ensure),
            Action::IncusInstanceRead => incus_read(order, orbit_executor_incus::instance_read),
            Action::IncusPoolRead => incus_read(order, orbit_executor_incus::pool_read),
            Action::IncusVolumeEnsure => incus(order, orbit_executor_incus::volume_ensure),
            Action::IncusVolumeList => incus_read(order, orbit_executor_incus::volume_list),
            Action::IncusVolumeRead => incus_read(order, orbit_executor_incus::volume_read),
            Action::InstanceCheckout => instance(order, orbit_executor_instance::checkout, output),
            Action::InstanceClone => instance(order, orbit_executor_instance::clone, output),
            Action::InstanceClubKey => instance(order, orbit_executor_instance::club_key, output),
            Action::InstanceCopyVolume => instance(order, orbit_executor_instance::copy_volume, output),
            Action::InstanceFetchBranch => instance(order, orbit_executor_instance::fetch_branch, output),
            Action::InstanceFleetReady => instance(order, orbit_executor_instance::fleet_ready, output),
            Action::InstanceNames => instance(order, orbit_executor_instance::names, output),
            Action::InstancePrepare => instance(order, orbit_executor_instance::prepare, output),
            Action::InstanceSpareVolume => instance(order, orbit_executor_instance::spare_volume, output),
            Action::InstanceStart => instance(order, orbit_executor_instance::start, applied),
            Action::InstanceStop => instance(order, orbit_executor_instance::stop, applied),
            Action::InstanceT3 => instance(order, orbit_executor_instance::t3, output),
            Action::InstanceWorkRead => work_read(order),
            Action::JsonEnsure => host(order, orbit_executor_host::json_ensure, applied),
            Action::PosixAclEnsure => host(order, orbit_executor_host::acl_ensure, json),
            Action::ProofNoop => Outcome::Done,
            Action::Sleep => self.sleep(order),
            Action::SystemdUnitEnsure => host(order, orbit_executor_host::unit_ensure_answer, ensured),
            Action::SystemdUnitRead => host(order, orbit_executor_host::unit_read, output),
            Action::SystemdUnitRestart => unit_restart(order, &|_| Err("no journal".to_owned())),
            Action::SystemdUnitSignal => host(order, orbit_executor_host::unit_signal, output),
            Action::TlsEnsureCsr => outside_own(order, &[("directory", Reach::Path), ("key", Reach::Path)], || route(order, orbit_executor_route::ensure_csr, output)),
            Action::UfwEnsureRule => ufw(order),
            Action::UfwRuleList => ufw_list(order),
            Action::Wake => self.wake(order),
        }
    }
}

impl Families {
    /// Hibernates the whole container, after the route check an order asks for.
    fn sleep(&self, order: &VerifiedOrder) -> Outcome {
        let started = std::time::Instant::now();
        let target = order.target().as_str();
        let checked = if order.power_check() == PowerCheck::Route {
            self.0.require_sleep_route(target)
        } else {
            Ok(())
        };
        match checked.and_then(|()| self.0.sleep(target, order.operation().as_str())) {
            Ok(receipt) => {
                // This includes receipt and marker fsync, which cannot time their own publication.
                log(&format!(
                    "power sleep {} completed: total_us={} reclaim_us={}",
                    order.operation(),
                    started.elapsed().as_micros(),
                    receipt.reclaim_us
                ));
                Outcome::Slept {
                    receipt: serde_json::json!(receipt),
                }
            }
            Err(error) => {
                log(&format!("power sleep failed: {error}"));
                Outcome::failed(match error.to_string().as_str() {
                    code @ ("instance.container_frozen_unmanaged"
                        | orbit_executor_power::SLEEP_INCOMPLETE
                        | orbit_executor_power::ROUTE_UNREADY
                        | orbit_executor_power::READERS_BUSY) => code,
                    _ => "instance.container_freeze_failed",
                })
            }
        }
    }

    /// Restores and resumes a sleeping container, with the web probe the order asks for.
    fn wake(&self, order: &VerifiedOrder) -> Outcome {
        let started = std::time::Instant::now();
        let probe = match order.power_check() {
            PowerCheck::NoWeb => orbit_executor_power::WebProbe::NotConfigured,
            PowerCheck::Resume => orbit_executor_power::WebProbe::Lifecycle,
            _ => orbit_executor_power::WebProbe::Required,
        };
        match self
            .0
            .wake(order.target().as_str(), probe, ready_bound(order.input()))
        {
            Ok(receipt) => {
                log(&format!(
                    "power wake {} {}: total_us={} restore_us={} pages_read={} pages_failed={}",
                    order.operation(),
                    receipt.restore,
                    started.elapsed().as_micros(),
                    receipt.restore_us,
                    receipt.pages_read,
                    receipt.pages_failed
                ));
                match receipt.reason {
                    // The container runs again either way; `partial` says its memory did not all come back first.
                    Some(reason) => Outcome::Partial {
                        code: format!("instance.restore_{reason}"),
                    },
                    None => Outcome::Done,
                }
            }
            Err(error) => {
                log(&format!("power wake failed: {error}"));
                let code = error.to_string();
                Outcome::failed(if WAKE_CODES.contains(&code.as_str()) {
                    code
                } else {
                    "instance.container_start_failed".to_owned()
                })
            }
        }
    }

    /// Drops a stopped or replaced container's prepared state. With `legacy: true` (feature `discard.legacy`) it runs the
    /// legacy power helper's discard first; an order without it, as every order before the feature, does not.
    fn discard(&self, order: &VerifiedOrder) -> Outcome {
        let Some(legacy) = discard_legacy(order.input()) else {
            return Outcome::failed(orbit_executor_power::DISCARD_FAILED);
        };
        let discarded = if legacy { self.0.discard_stopped_legacy(order.target().as_str()) } else { self.0.discard_stopped(order.target().as_str()) };
        match discarded {
            Ok(()) => Outcome::Done,
            Err(error) if error.to_string() == orbit_executor_power::READERS_BUSY => Outcome::failed(orbit_executor_power::READERS_BUSY),
            Err(error) => {
                if legacy {
                    log(&format!(
                        "{} {} failed: {}",
                        order.action(),
                        order.operation(),
                        orbit_agent_contract::redact::redact_text(&error.to_string())
                    ));
                }
                Outcome::failed(orbit_executor_power::DISCARD_FAILED)
            }
        }
    }
}

/// The discard input's `legacy`: absent is `false`, as in every order before the feature; a value other than a boolean is none.
fn discard_legacy(input: &serde_json::Value) -> Option<bool> {
    match input.get("legacy") {
        None => Some(false),
        Some(serde_json::Value::Bool(legacy)) => Some(*legacy),
        Some(_) => None,
    }
}

/// A fenced step's failure: its code, and a redacted, bounded diagnostic kept with its journaled result.
fn fenced_failure(code: &str, detail: &str) -> Outcome {
    const MAX_DETAIL_BYTES: usize = 4096;
    let detail = orbit_agent_contract::redact::redact_text(detail);
    let start = detail.len().saturating_sub(MAX_DETAIL_BYTES);
    let bytes = detail.as_bytes();
    let start = if start > 0 && bytes[start - 1] != b'\n' {
        bytes[start..]
            .iter()
            .position(|byte| *byte == b'\n')
            .map_or(detail.len(), |newline| start + newline + 1)
    } else {
        start
    };
    let tail = detail[start..].trim();
    let diagnostic = if !tail.is_empty() {
        Some(tail.to_owned())
    } else if start > 0 {
        Some("The incomplete native diagnostic line was omitted.".to_owned())
    } else {
        None
    };
    Outcome::Failed {
        code: code.to_owned(),
        detail: diagnostic,
    }
}

#[expect(
    clippy::print_stderr,
    reason = "systemd sends the executor's standard error to its journal"
)]
fn log(line: &str) {
    eprintln!("{line}");
}

/// Runs the executor mode with its arguments (`serve` or `relay`) and returns the process's exit code, as the agent's
/// other modes do.
pub fn main(args: &[String]) -> i32 {
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    let result = match args.as_slice() {
        ["serve"] => serve(),
        ["relay"] => relay::relay(
            Path::new(SOCKET_PATH),
            io::stdin().lock(),
            io::stdout().lock(),
        )
        .map_err(|error| error.to_string()),
        _ => Err("usage: orbit-agent execute serve | orbit-agent execute relay".to_owned()),
    };
    match result {
        Ok(()) => 0,
        Err(message) => {
            log(&format!("orbit-agent execute: {message}"));
            1
        }
    }
}

fn read(path: &str) -> Result<String, String> {
    fs::read_to_string(path).map_err(|error| format!("read {path}: {error}"))
}

/// The uid and gid of `user` from `/etc/passwd`, when it exists.
fn system_user(passwd: &str, user: &str) -> Option<(u32, u32)> {
    passwd.lines().find_map(|line| {
        let mut fields = line.split(':');
        (fields.next() == Some(user)).then_some(())?;
        let uid = fields.nth(1)?.parse().ok()?;
        let gid = fields.next()?.parse().ok()?;
        Some((uid, gid))
    })
}

fn serve() -> Result<(), String> {
    // Lock poisoning is fatal (ADR 0267 P9): any panic ends the process, so systemd restarts it and start-up
    // recovery finishes open orders, instead of one dead thread leaking a connection slot and a poisoned lock.
    let report = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        report(info);
        std::process::abort();
    }));
    let keys =
        PinnedKeys::parse(&read(KEYS_PATH)?).map_err(|error| format!("{KEYS_PATH}: {error}"))?;
    let enabled =
        Enabled::parse(&read(ENABLED_PATH)?).map_err(|error| format!("{ENABLED_PATH}: {error}"))?;
    let node: NodeId = read(NODE_PATH)?
        .trim()
        .parse()
        .map_err(|error| format!("{NODE_PATH}: {error}"))?;
    let relay_user = system_user(&read("/etc/passwd")?, RELAY_USER);
    let binary: PathBuf =
        std::env::current_exe().map_err(|error| format!("own executable: {error}"))?;
    let settings = Arc::new(Settings {
        policy: Policy::production(relay_user.map(|(uid, _)| uid), binary),
        keys,
        enabled,
        node,
    });

    let threads: usize = read(POOL_PATH)?
        .trim()
        .parse()
        .map_err(|error| format!("{POOL_PATH}: {error}"))?;
    let power = orbit_executor_power::Power::new(threads)
        .map_err(|error| format!("{POOL_PATH}: {error}"))?;
    let journal = Path::new(JOURNAL_PATH);
    let (executor, pending) = Executor::open(journal, Families(power), server::now_ms, log)
        .map_err(|error| error.to_string())?;
    let executor = Arc::new(executor);
    // Open orders repeat in the background, under their targets' locks. A converge restarts this service while wakes and
    // sleeps go on, and the observer offers each order once: a new order must find the socket at once, not after the repeats.
    let (held, locked) = std::sync::mpsc::channel();
    let repeating = Arc::clone(&executor);
    std::thread::spawn(move || {
        match repeating.recover(pending, || {
            let _ = held.send(());
        }) {
            Ok(recovered) => {
                for done in &recovered {
                    log(&format!(
                        "recovered {} {} {}: {:?}",
                        done.key.operation, done.key.action, done.key.target, done.outcome
                    ));
                }
            }
            Err(error) => {
                // A journal that cannot record a result ends the process.
                log(&format!("recovery failed: {error}"));
                std::process::abort();
            }
        }
    });
    locked
        .recv()
        .map_err(|_| "recovery ended before it held its targets".to_owned())?;
    let listener = server::bind(Path::new(SOCKET_PATH), relay_user.map(|(_, gid)| gid))
        .map_err(|error| format!("bind {SOCKET_PATH}: {error}"))?;
    log(&format!("serving {SOCKET_PATH}"));
    // Orders also arrive over NATS when the converge wrote the bus's settings (ADR 0271).
    bus::start(Arc::clone(&settings), Arc::clone(&executor), log);
    server::serve(&listener, &settings, &executor, log);
    Ok(())
}

/// `ufw.ensure_rule`: one ufw rule converged. A failure's code goes to the Gateway, its detail only to the log.
fn ufw(order: &VerifiedOrder) -> Outcome {
        match orbit_executor_firewall::ensure_rule(&orbit_executor_firewall::NodeUfw, order.input()) {
            Ok(changes) => Outcome::Applied { changes },
            Err(failure) => {
                log(&format!("ufw.ensure_rule {} failed: {} {}", order.operation(), failure.code, failure.detail));
                Outcome::failed(failure.code)
            }
        }
}

/// `ufw.rule.list`: the added rules under one comment prefix as JSON in the receipt's output. It changes nothing.
fn ufw_list(order: &VerifiedOrder) -> Outcome {
    orbit_executor_firewall::rule_list(&orbit_executor_firewall::NodeUfw, order.input()).map_or_else(
        |failure| {
            log(&format!("{} {} failed: {} {}", order.action(), order.operation(), failure.code, failure.detail));
            Outcome::failed(failure.code)
        },
        |listed| {
            bounded_output(serde_json::json!(listed).to_string()).unwrap_or_else(|bytes| {
                log(&format!("{} {} failed: firewall.output_too_large {bytes} bytes", order.action(), order.operation()));
                Outcome::failed("firewall.output_too_large")
            })
        },
    )
}

/// A primitive's count of changes as its answer.
fn applied(changes: u32) -> Outcome {
    Outcome::Applied { changes }
}

/// `systemd.unit.ensure`'s answer: its changes, or with `report` its read-back as JSON in the receipt's output.
fn ensured(ensured: orbit_executor_host::Ensured) -> Outcome {
    ensured.report.map_or(Outcome::Applied { changes: ensured.changes }, |stdout| Outcome::Output { stdout })
}

/// `http.probe`'s answer: no change, or with `answer: "body"` its `{"body"}` in the receipt's output, which the primitive has
/// fitted to one reply with the rule [`bounded_output`] applies.
fn probed(probed: orbit_executor_host::Probed) -> Outcome {
    probed.output.map_or(Outcome::Applied { changes: 0 }, |stdout| bounded_output(stdout).unwrap_or_else(|_| Outcome::failed("http.probe_too_large")))
}

/// A primitive's text as its answer.
fn output(stdout: String) -> Outcome {
    Outcome::Output { stdout }
}

/// A primitive's typed answer as JSON in the receipt's output.
fn json<T: serde::Serialize>(answer: T) -> Outcome {
    Outcome::Output { stdout: serde_json::json!(answer).to_string() }
}

/// The route family (ADR 0271): a leaf's certificate request, one Node's part of a Route, or its withdrawal. A failure's code goes to the
/// Gateway, its detail only to the log.
fn route<T>(
    order: &VerifiedOrder,
    primitive: fn(&orbit_executor_route::NodeSystem, &serde_json::Value) -> Result<T, orbit_executor_route::Failure>,
    answer: fn(T) -> Outcome,
) -> Outcome {
    let system = orbit_executor_route::NodeSystem::new(bus::BLOBS_PATH);
    primitive(&system, order.input()).map_or_else(
        |failure| {
            log(&format!("{} {} failed: {} {}", order.action(), order.operation(), failure.code, failure.detail));
            Outcome::failed(failure.code)
        },
        answer,
    )
}

/// The host family (ADR 0271 N3): one host resource per order, every path, name, lock and digest from the input. A failure's
/// code goes to the Gateway, its detail only to the log. A Conn Server issue's token or code is sealed to the Gateway, and its
/// failure's detail never holds a server answer's body.
fn host<T>(
    order: &VerifiedOrder,
    primitive: fn(&orbit_executor_host::NodeSystem, &serde_json::Value) -> Result<T, orbit_executor_host::Failure>,
    answer: fn(T) -> Outcome,
) -> Outcome {
    let own = own_config();
    let system = orbit_executor_host::NodeSystem::new(bus::BLOBS_PATH).with_link_policy(own.join(LINK_POLICY)).with_own_config(own);
    primitive(&system, order.input()).map_or_else(
        |failure| {
            log(&format!("{} {} failed: {} {}", order.action(), order.operation(), failure.code, failure.detail));
            Outcome::failed(failure.code)
        },
        answer,
    )
}

/// The executor's own configuration folder, where the allowlist and the link policy live: no Node file order acts on it.
fn own_config() -> &'static Path {
    Path::new(ENABLED_PATH).parent().unwrap_or(Path::new(ENABLED_PATH))
}

/// An order of a family outside the host family that writes a Node path: each input field in `fields`, with what the order
/// reaches at it, passes the host family's own-configuration rule ([`orbit_executor_host::own_config_outside`]) before `run`.
fn outside_own(order: &VerifiedOrder, fields: &[(&str, Reach)], run: impl FnOnce() -> Outcome) -> Outcome {
    match own_refusal(own_config(), order.input(), fields) {
        Some(failure) => {
            log(&format!("{} {} failed: {} {}", order.action(), order.operation(), failure.code, failure.detail));
            Outcome::failed(failure.code)
        }
        None => run(),
    }
}

/// The refusal of the first field in `fields` whose path is, resolves into, or (reaching below it) holds `own`.
fn own_refusal(own: &Path, input: &serde_json::Value, fields: &[(&str, Reach)]) -> Option<orbit_executor_host::Failure> {
    fields.iter().find_map(|(field, reach)| {
        input.get(field).and_then(serde_json::Value::as_str).and_then(|path| orbit_executor_host::own_config_outside(own, path, *reach).err())
    })
}

/// The incus family (ADR 0271 N3): one Incus resource per order through the Incus API, every name from the input. A
/// failure's code goes to the Gateway, its detail only to the log.
fn incus(order: &VerifiedOrder, primitive: fn(&serde_json::Value) -> Result<u32, orbit_executor_incus::Failure>) -> Outcome {
    primitive(order.input()).map_or_else(
        |failure| {
            log(&format!("{} {} failed: {} {}", order.action(), order.operation(), failure.code, failure.detail));
            Outcome::failed(failure.code)
        },
        applied,
    )
}

/// `docker.container.ensure` of the docker family (ADR 0271 N3): one Docker container per order through the Docker Engine API,
/// its name from the input. A failure's code goes to the Gateway, its detail only to the log.
fn docker_ensure(order: &VerifiedOrder) -> Outcome {
    orbit_executor_docker::container_ensure(order.input()).map_or_else(|failure| docker_failed(order, &failure), applied)
}

/// `docker.container.read` of the docker family (ADR 0271 N3): one container's run, status and image as JSON in the receipt's
/// output. It changes nothing.
fn docker_read(order: &VerifiedOrder) -> Outcome {
    orbit_executor_docker::container_read(order.input()).map_or_else(|failure| docker_failed(order, &failure), json)
}

/// `docker.container.restart` of the docker family (ADR 0271 N3): a restart journals its record through `note`, and a repeat
/// of the order reads it back from the journal.
fn docker_restart(order: &VerifiedOrder, note: &dyn Fn(&serde_json::Value) -> Result<(), String>) -> Outcome {
    let attempt = if order.is_recovered() {
        orbit_executor_docker::Attempt::Recovered(order.note())
    } else {
        orbit_executor_docker::Attempt::Fresh
    };
    orbit_executor_docker::container_restart(order.input(), attempt, note).map_or_else(|failure| docker_failed(order, &failure), json)
}

/// `systemd.unit.restart` of the host family: with `parity` it journals its note through `note` before it restarts, and a
/// repeat of the order reads it back from the journal; without it, it uses neither.
fn unit_restart(order: &VerifiedOrder, note: &dyn Fn(&serde_json::Value) -> Result<(), String>) -> Outcome {
    let attempt = if order.is_recovered() {
        orbit_executor_host::Attempt::Recovered(order.note())
    } else {
        orbit_executor_host::Attempt::Fresh
    };
    let system = orbit_executor_host::NodeSystem::new(bus::BLOBS_PATH);
    orbit_executor_host::unit_restart(&system, order.input(), attempt, note).map_or_else(
        |failure| {
            log(&format!("{} {} failed: {} {}", order.action(), order.operation(), failure.code, failure.detail));
            Outcome::failed(failure.code)
        },
        output,
    )
}

/// A docker primitive's failure: its code goes to the Gateway, its detail only to the log.
fn docker_failed(order: &VerifiedOrder, failure: &orbit_executor_docker::Failure) -> Outcome {
    log(&format!("{} {} failed: {} {}", order.action(), order.operation(), failure.code, failure.detail));
    Outcome::failed(failure.code)
}

/// A read of the incus family, `incus.instance.read`, `incus.pool.read`, `incus.volume.list` or `incus.volume.read`: what it read as JSON in the receipt's output,
/// only when it fits one reply. It changes nothing.
fn incus_read<T: serde::Serialize>(order: &VerifiedOrder, read: fn(&serde_json::Value) -> Result<T, orbit_executor_incus::Failure>) -> Outcome {
    read(order.input()).map_or_else(
        |failure| {
            log(&format!("{} {} failed: {} {}", order.action(), order.operation(), failure.code, failure.detail));
            Outcome::failed(failure.code)
        },
        |read| {
            bounded_output(serde_json::json!(read).to_string()).unwrap_or_else(|bytes| {
                log(&format!("{} {} failed: {INCUS_OUTPUT_TOO_LARGE} {bytes} bytes", order.action(), order.operation()));
                Outcome::failed(INCUS_OUTPUT_TOO_LARGE)
            })
        },
    )
}

/// The code for an Incus read whose answer does not fit one reply.
const INCUS_OUTPUT_TOO_LARGE: &str = "incus.output_too_large";

/// The output as an outcome when it fits one reply under the relay's bound, or its length: it is never cut, since a cut
/// answer is not JSON.
fn bounded_output(stdout: String) -> Result<Outcome, usize> {
    if orbit_executor_core::relay::output_fits(&stdout) {
        Ok(Outcome::Output { stdout })
    } else {
        Err(stdout.len())
    }
}

/// The git family (ADR 0271 N3): one repository, work tree or ref per order, every path, ref and URL from the input. Each
/// answers its JSON in the receipt's output; a failure's code goes to the Gateway, its detail only to the log.
fn git<T: serde::Serialize>(
    order: &VerifiedOrder,
    primitive: fn(&orbit_executor_git::NodeSystem, &serde_json::Value) -> Result<T, orbit_executor_git::Failure>,
) -> Outcome {
    let system = orbit_executor_git::NodeSystem::new(bus::BLOBS_PATH);
    primitive(&system, order.input()).map_or_else(
        |failure| {
            log(&format!("{} {} failed: {} {}", order.action(), order.operation(), failure.code, failure.detail));
            Outcome::failed(failure.code)
        },
        json,
    )
}

/// `instance.work_read`: a copy's workspace read, answered as the reader's JSON. A refused input goes to the Gateway as its
/// code, which the Gateway reads as `unknown` `unreachable`.
fn work_read(order: &VerifiedOrder) -> Outcome {
    let system = orbit_executor_instance::NodeSystem::new(bus::BLOBS_PATH);
    orbit_executor_instance::work_read(&system, order.target().as_str(), order.input(), order.expires_ms()).map_or_else(
        |failure| {
            log(&format!("{} {} failed: {} {}", order.action(), order.operation(), failure.code, failure.detail));
            Outcome::failed(failure.code)
        },
        |stdout| Outcome::Output { stdout },
    )
}

/// The instance family (ADR 0271): an Instance container made from its default's seed, and its files before its first
/// start. A failure's code goes to the Gateway, its detail only to the log.
fn instance<T>(
    order: &VerifiedOrder,
    primitive: fn(&orbit_executor_instance::NodeSystem, &serde_json::Value) -> Result<T, orbit_executor_instance::Failure>,
    answer: fn(T) -> Outcome,
) -> Outcome {
    let system = orbit_executor_instance::NodeSystem::new(bus::BLOBS_PATH);
    primitive(&system, order.input()).map_or_else(
        |failure| {
            log(&format!("{} {} failed: {} {}", order.action(), order.operation(), failure.code, failure.detail));
            // A fenced step's failure keeps a redacted, bounded diagnostic with its journaled result, as a signed removal does.
            if order.action().receipt_fenced() { fenced_failure(failure.code, &failure.detail) } else { Outcome::failed(failure.code) }
        },
        answer,
    )
}

#[cfg(test)]
mod tests {

    #[test]
    fn a_git_bundle_checkout_or_csr_order_on_the_executor_configuration_is_refused() {
        let scratch = std::env::temp_dir().join(format!("own-refusal-{}", std::process::id()));
        let own = scratch.join("etc/exec");
        std::fs::create_dir_all(&own).expect("own");
        std::os::unix::fs::symlink(&own, scratch.join("alias")).expect("alias");
        let at = |path: &str| scratch.join(path).to_string_lossy().into_owned();
        let refused = |input: serde_json::Value, fields: &[(&str, super::Reach)]| super::own_refusal(&own, &input, fields).map(|failure| failure.code);
        let bundle = [("path", super::Reach::Path)];
        let checkout = [("worktree", super::Reach::Below)];
        let csr = [("directory", super::Reach::Path), ("key", super::Reach::Path)];
        assert_eq!(refused(serde_json::json!({"path": at("etc/exec/gateway.pub")}), &bundle), Some("host.own_config"));
        assert_eq!(refused(serde_json::json!({"path": at("alias/enabled")}), &bundle), Some("host.own_config"));
        assert_eq!(refused(serde_json::json!({"worktree": at("etc")}), &checkout), Some("host.own_config"));
        assert_eq!(refused(serde_json::json!({"directory": at("etc/exec"), "key": at("srv/key")}), &csr), Some("host.own_config"));
        assert_eq!(refused(serde_json::json!({"directory": at("srv/v1"), "key": at("alias/key")}), &csr), Some("host.own_config"));
        assert_eq!(refused(serde_json::json!({"path": at("srv/x.bundle")}), &bundle), None);
        assert_eq!(refused(serde_json::json!({"worktree": at("srv/work")}), &checkout), None);
        assert_eq!(refused(serde_json::json!({"directory": at("srv/v1"), "key": at("srv/v1/key")}), &csr), None);
        std::fs::remove_dir_all(&scratch).expect("cleanup");
    }

    #[test]
    fn a_discard_runs_the_legacy_helper_only_for_legacy_true_and_refuses_another_value() {
        // Every order before the feature: no input slot, an empty map or the empty list the Gateway's PHP encodes.
        for input in [serde_json::json!({}), serde_json::json!([]), serde_json::Value::Null, serde_json::json!({"legacy": false})] {
            assert_eq!(discard_legacy(&input), Some(false), "{input}");
        }
        assert_eq!(discard_legacy(&serde_json::json!({"legacy": true})), Some(true));
        for input in [serde_json::json!({"legacy": "true"}), serde_json::json!({"legacy": 1}), serde_json::json!({"legacy": null})] {
            assert_eq!(discard_legacy(&input), None, "{input}");
        }
    }

    #[test]
    fn a_probe_answers_no_change_or_its_body_up_to_what_dispatch_admits() {
        use orbit_executor_core::relay::MAX_OUTPUT_BYTES;
        assert_eq!(super::probed(orbit_executor_host::Probed { output: None }), super::Outcome::Applied { changes: 0 });
        // `{"body":"…"}` encoded once more as the reply's string: the body's quotes and its wrapper count, 4 + 16 bytes.
        let wrapper = serde_json::to_string(&serde_json::json!({"body": ""}).to_string()).expect("JSON").len();
        let fits = "a".repeat(MAX_OUTPUT_BYTES - wrapper);
        let output = orbit_executor_host::body_output(fits.clone().into_bytes()).expect("fits");
        let Outcome::Output { stdout } = super::probed(orbit_executor_host::Probed { output: Some(output) }) else { panic!("an output") };
        assert_eq!(serde_json::from_str::<serde_json::Value>(&stdout).expect("JSON"), serde_json::json!({"body": fits}));
        let over = "a".repeat(MAX_OUTPUT_BYTES - wrapper + 1);
        assert_eq!(orbit_executor_host::body_output(over.into_bytes()).expect_err("too large").code, "http.probe_too_large");
        // Escapes count: one quote takes four bytes once the output is encoded as the reply's string.
        let quotes = "\"".repeat((MAX_OUTPUT_BYTES - wrapper) / 4 + 1);
        assert_eq!(orbit_executor_host::body_output(quotes.into_bytes()).expect_err("escaped").code, "http.probe_too_large");
        assert_eq!(orbit_executor_host::body_output(vec![0xff, 0xfe]).expect_err("not UTF-8").code, "http.probe_body_invalid");
    }

    #[test]
    fn an_order_with_a_1_kib_probe_body_fits_the_signed_order_wire_limit() {
        use base64::Engine as _;
        // ExecutorOrderSigner's rule: `base64(payload) . base64(signature)` is at most 4096 bytes (MaxWireBytes, the
        // executor's MAX_ORDER_BYTES), the payload `json_encode` of the order, ids of up to 128 characters.
        let id = "9".repeat(128);
        let input = serde_json::json!({
            "url": "https://255.255.255.255/api/v1/doctor",
            "budget_ms": 60_000,
            "at": {"instance": {"project": "p".repeat(64), "name": "n".repeat(63)}},
            "method": "POST",
            "body": "a".repeat(orbit_executor_host::PROBE_MAX_BODY),
            "insecure": true,
            "headers": [
                {"name": "Host", "value": "h".repeat(253)},
                {"name": "Accept", "value": "application/json"},
                {"name": "Content-Type", "value": "application/json"},
            ],
            "prefix": "{\"data\":{\"healthy\":true",
            "answer": "body",
        });
        let payload = serde_json::json!({
            "action": "http.probe", "node": id, "target": id, "operation": id, "nonce": "f".repeat(32),
            "expires_ms": 9_999_999_999_999_u64, "input": input,
        })
        .to_string();
        let engine = base64::engine::general_purpose::STANDARD;
        let wire = format!("{}.{}", engine.encode(payload.as_bytes()), engine.encode([0_u8; 64]));
        assert!(wire.len() <= orbit_executor_core::order::MAX_ORDER_BYTES, "{} bytes", wire.len());
    }

    #[test]
    fn an_output_over_the_reply_bound_is_refused_whole_never_cut() {
        use orbit_executor_core::relay::MAX_OUTPUT_BYTES;
        let fits = "a".repeat(MAX_OUTPUT_BYTES - 2);
        assert_eq!(super::bounded_output(fits.clone()), Ok(super::Outcome::Output { stdout: fits }));
        // Escapes count: this output is half the bound long but encodes to more than the bound.
        let escaped = "\"".repeat(MAX_OUTPUT_BYTES / 2);
        assert_eq!(super::bounded_output(escaped), Err(MAX_OUTPUT_BYTES / 2));
    }

    use super::*;

    #[test]
    fn destroy_failure_redacts_before_keeping_a_bounded_tail() {
        let stderr = format!("{}Error: opening https://fixture:disposable-url-sentinel@example.test/owned\nPASSWORD=disposable-password-sentinel",
            "ressource occupée\n".repeat(500));
        let line = serde_json::to_value(fenced_failure("instance.removal_stop_failed", &stderr))
            .expect("receipt");
        let detail = line["detail"].as_str().expect("diagnostic");
        assert_eq!(line["status"], "failed");
        assert_eq!(line["code"], "instance.removal_stop_failed");
        assert!(
            detail.len() <= 4096,
            "keep the public diagnostic within its byte bound"
        );
        assert!(
            detail.contains("https://[REDACTED]@example.test/owned\nPASSWORD=[REDACTED]"),
            "keep the redacted tail"
        );
        assert!(
            !detail.contains("disposable-"),
            "do not journal the original values"
        );
    }

    #[test]
    fn destroy_failure_marks_an_oversized_final_line_as_recorded_without_returning_it() {
        let oversized = format!("earlier line\n{}", "resource fixture é ".repeat(300));
        for detail in [&oversized, &format!("{oversized}\n")] {
            let receipt = serde_json::to_value(fenced_failure("instance.removal_incomplete", detail))
                .expect("receipt");
            assert_eq!(
                receipt,
                serde_json::json!({
                    "status": "failed",
                    "code": "instance.removal_incomplete",
                    "detail": "The incomplete native diagnostic line was omitted."
                })
            );
        }
        let empty = serde_json::to_value(fenced_failure("instance.removal_incomplete", ""))
            .expect("receipt without diagnostic");
        assert!(empty.get("detail").is_none());
    }

    #[test]
    fn a_wake_takes_its_readiness_bound_from_the_signed_input() {
        use std::time::Duration;
        let input = |ready: serde_json::Value| serde_json::json!({"web": {"ready_seconds": ready}});
        assert_eq!(ready_bound(&input(30.into())), Some(Duration::from_secs(30)));
        assert_eq!(ready_bound(&input(0.into())), Some(Duration::from_secs(1)));
        assert_eq!(ready_bound(&input(900.into())), Some(Duration::from_secs(120)));
        // An order from a Gateway before the field gets the power family's default.
        assert_eq!(ready_bound(&serde_json::Value::Null), None);
        assert_eq!(ready_bound(&input("30".into())), None);
    }

    /// A signed `file.read` order for `input`, as the Gateway's `signRead` makes it.
    fn read_order(key: &ed25519_dalek::SigningKey, nonce: u32, input: &serde_json::Value) -> Vec<u8> {
        use base64::Engine as _;
        use ed25519_dalek::Signer as _;
        let payload = serde_json::json!({"action": "file.read", "node": "7", "target": "7", "operation": "read:7",
            "nonce": format!("{nonce:032x}"), "expires_ms": server::now_ms() + 4_000, "input": input});
        let bytes = serde_json::to_vec(&payload).expect("json");
        let engine = base64::engine::general_purpose::STANDARD;
        format!("{}.{}", engine.encode(&bytes), engine.encode(key.sign(&bytes).to_bytes())).into_bytes()
    }

    #[test]
    fn a_signed_sealed_file_read_answers_no_clear_byte_in_its_reply_or_journal() {
        use base64::Engine as _;
        use orbit_executor_core::server::Settings;
        let dir = tempfile::tempdir().expect("tempdir");
        let secret = b"DB_PASSWORD=marker-91c2\nREDIS_PASSWORD=marker-91c3\n";
        std::fs::write(dir.path().join(".env"), secret).expect("write");
        std::fs::create_dir(dir.path().join("folder")).expect("folder");
        let path = |name: &str| dir.path().join(name).to_str().expect("utf-8").to_owned();
        let key = ed25519_dalek::SigningKey::from_bytes(&[3; 32]);
        let gateway = crypto_box::SecretKey::from([4; 32]);
        let seal_to = base64::engine::general_purpose::STANDARD.encode(gateway.public_key().as_bytes());
        let settings = Settings {
            policy: orbit_executor_core::caller::Policy::production(None, std::path::PathBuf::from("/usr/local/bin/orbit-agent")),
            keys: orbit_executor_core::order::PinnedKeys::parse(&base64::engine::general_purpose::STANDARD.encode(key.verifying_key().as_bytes()))
                .expect("key"),
            enabled: orbit_executor_core::action::Enabled::parse("host").expect("families"),
            node: "7".parse().expect("node"),
        };
        let families = Families(orbit_executor_power::Power::new(orbit_executor_power::MIN_THREADS).expect("power"));
        let journal = dir.path().join("journal");
        let (executor, _) = Executor::start(&journal, families, server::now_ms, |_| {}).expect("start");
        let line = |nonce: u32, input: serde_json::Value| {
            let wire = read_order(&key, nonce, &input);
            let verified = server::verify(&wire, &settings, &executor, server::now_ms(), |_| {}, "test").expect("verified");
            assert!(verified.action().outside_journal(verified.input()), "the read path answers it");
            server::run_line(&executor, &verified, server::now_ms(), |_| {}, "test").to_string()
        };
        let range = serde_json::json!({"offset": 0, "length": 32_768});
        let answered = line(1, serde_json::json!({"path": path(".env"), "content": range, "seal_to": seal_to}));
        assert!(!answered.contains("marker-91c"), "{answered}");
        assert!(!answered.contains(&base64::engine::general_purpose::STANDARD.encode(secret)), "{answered}");
        let reply: serde_json::Value = serde_json::from_str(&answered).expect("line");
        let answer: serde_json::Value = serde_json::from_str(reply["stdout"].as_str().expect("stdout")).expect("answer");
        let sealed = base64::engine::general_purpose::STANDARD.decode(answer["content"]["sealed"].as_str().expect("sealed")).expect("base64");
        assert_eq!(gateway.unseal(&sealed).expect("opens"), secret);
        // A failed sealed read answers its code alone.
        let failed: serde_json::Value = serde_json::from_str(&line(2, serde_json::json!({"path": path("folder"), "content": range, "seal_to": seal_to}))).expect("line");
        assert_eq!((failed["status"].as_str(), failed["code"].as_str()), (Some("failed"), Some("file.read_failed")));
        // Nothing of the file reached the journal.
        for entry in std::fs::read_dir(&journal).into_iter().flatten().flatten() {
            let bytes = std::fs::read(entry.path()).unwrap_or_default();
            assert!(!String::from_utf8_lossy(&bytes).contains("marker-91c"), "{}", entry.path().display());
        }
    }

    #[test]
    fn a_signed_file_read_answers_its_content_ranges_through_the_read_dispatch_within_the_reply_bound() {
        use base64::Engine as _;
        use orbit_executor_core::server::Settings;
        // The steps of the NATS read handler (`bus::Job::read`) with the executor's own families: the order is checked as
        // every order is, must stay outside the journal, and its result line is the reply. A range names no blob to fetch.
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("Caddyfile");
        let file: Vec<u8> = (0..164_319_u32).map(|at| u8::try_from(at % 251).expect("a byte")).collect();
        std::fs::write(&path, &file).expect("write");
        let path = path.to_str().expect("utf-8").to_owned();
        let key = ed25519_dalek::SigningKey::from_bytes(&[3; 32]);
        let settings = Settings {
            policy: orbit_executor_core::caller::Policy::production(None, std::path::PathBuf::from("/usr/local/bin/orbit-agent")),
            keys: orbit_executor_core::order::PinnedKeys::parse(&base64::engine::general_purpose::STANDARD.encode(key.verifying_key().as_bytes()))
                .expect("key"),
            enabled: orbit_executor_core::action::Enabled::parse("host").expect("families"),
            node: "7".parse().expect("node"),
        };
        let families = Families(orbit_executor_power::Power::new(orbit_executor_power::MIN_THREADS).expect("power"));
        let (executor, _) = Executor::start(&dir.path().join("journal"), families, server::now_ms, |_| {}).expect("start");
        let read = |nonce: u32, input: serde_json::Value| {
            let wire = read_order(&key, nonce, &input);
            let verified = server::verify(&wire, &settings, &executor, server::now_ms(), |_| {}, "test").expect("verified");
            assert!(verified.action().outside_journal(verified.input()), "the read path answers it");
            let line = server::run_line(&executor, &verified, server::now_ms(), |_| {}, "test").to_string();
            assert!(line.len() < 48 * 1024, "the reply is {} bytes", line.len());
            let line: serde_json::Value = serde_json::from_str(&line).expect("line");
            assert_eq!(line["status"], "output", "{line}");
            serde_json::from_str::<serde_json::Value>(line["stdout"].as_str().expect("stdout")).expect("answer")
        };
        let mut joined = Vec::new();
        for at in 0..6_u32 {
            let answer = read(at + 1, serde_json::json!({"path": path, "content": {"offset": at * 32_768, "length": 32_768}}));
            assert_eq!(answer["sha256"], super::bus::hex_digest(&file));
            assert_eq!(answer["size"], 164_319);
            joined.extend(base64::engine::general_purpose::STANDARD.decode(answer["content"]["base64"].as_str().expect("base64")).expect("bytes"));
        }
        assert_eq!(joined, file);
        // Without content the answer holds no range, and a bad range is refused with the host family's code.
        let plain = read(7, serde_json::json!({"path": path}));
        assert!(plain.get("content").is_none() && plain.get("size").is_none(), "{plain}");
        let wire = read_order(&key, 8, &serde_json::json!({"path": path, "content": {"offset": 0, "length": 32_769}}));
        let verified = server::verify(&wire, &settings, &executor, server::now_ms(), |_| {}, "test").expect("verified");
        let line = server::run_line(&executor, &verified, server::now_ms(), |_| {}, "test");
        assert_eq!((line["status"].as_str(), line["code"].as_str()), (Some("failed"), Some("host.input_invalid")));
    }

    #[test]
    fn the_relay_user_is_read_from_passwd() {
        let passwd = "root:x:0:0::/root:/bin/bash\norbit-executor-relay:x:990:985::/nonexistent:/usr/sbin/nologin\n";
        assert_eq!(system_user(passwd, RELAY_USER), Some((990, 985)));
        assert_eq!(system_user(passwd, "orbit"), None);
    }
}
