//! `firewall.audit`: who reached what over `WireGuard`, and what else lets machines in, read live and changing nothing.
//!
//! Every section is read on a thread of its own, all at once and up to [`SECTION_LIMIT`]. One that fails or stalls
//! becomes an error of that section alone. Nothing here takes the firewall's turn: a change can wait for the Hub, and the
//! kernel replaces a table in one step.
//!
//! Text that people or programs chose (rule comments, container and process names, `ufw` lines) is redacted, stripped of
//! control characters and capped. [`Audit::fit`] cuts the lists to keep the reply small.
//!
//! Docker is asked only while a daemon serves its socket. systemd listens on that socket for a stopped daemon, and any
//! connection would start it together with its containers.

use std::collections::BTreeMap;
use std::io;
use std::path::Path;
use std::sync::mpsc::{self, Receiver, RecvTimeoutError};
use std::time::{Duration, Instant};

use chrono::{DateTime, SubsecRound as _, TimeDelta, Utc};
use orbit_firewall::kernel::NodeNetfilter;
use orbit_firewall::policy::observe::{self, Observer};
use orbit_firewall::policy::{PolicyMode, grants};
use orbit_firewall::store::Netfilter;
use orbit_firewall::{Failure, ufw_shim};
use orbit_proto::firewall::audit::{
    Audit, Flow, Flows, Grant, Listener, PublishedPort, RuleCounter, Section, Status,
    WireguardPorts,
};

use super::{HostFirewall, listeners};
use crate::executor::processes::docker;
use crate::executor::roles;

/// How long the audit waits for a section. All of them are read at once, so the whole audit takes no longer, well
/// within the 30 seconds the Hub waits for a call.
const SECTION_LIMIT: Duration = Duration::from_secs(10);
/// How long a reader works before it gives up by itself, so that a stalled one leaves no thread behind.
const READER_LIMIT: Duration = Duration::from_secs(8);

/// The most bytes of one text.
const MAX_TEXT: usize = 256;

/// Docker's socket as its daemon binds it and as systemd does: `/var/run` is a link to `/run`.
const DOCKER_SOCKETS: [&str; 2] = [orbit_docker::SOCKET, "/run/docker.sock"];

const TIMED_OUT: &str = "firewall_audit.timed_out";
const READ_FAILED: &str = "firewall_audit.read_failed";

type Reader<T> = Box<dyn FnOnce() -> T + Send>;

/// What the policy table and its configuration say.
struct Rules {
    mode: Option<PolicyMode>,
    counters: Section<RuleCounter>,
    grants: Section<Grant>,
    wireguard_ports: WireguardPorts,
}

impl Rules {
    fn unread(mode: Option<PolicyMode>, code: impl Into<String>) -> Self {
        let code = code.into();
        Self {
            mode,
            counters: Section::error(code.clone()),
            grants: Section::error(code),
            wireguard_ports: WireguardPorts::Unread,
        }
    }
}

/// Where each section comes from: the node in production, doubles in the tests.
struct Readers {
    rules: Reader<Rules>,
    flows: Reader<Flows>,
    listeners: Reader<Section<Listener>>,
    docker_ports: Reader<Section<PublishedPort>>,
    ufw_rules: Reader<Section<String>>,
}

/// Reads the whole audit of this node.
pub(super) fn read(settings: &roles::Settings) -> Audit {
    let (rules_of, flows_of) = (settings.clone(), settings.clone());
    collect(
        Readers {
            rules: Box::new(move || rules(&HostFirewall::system(&rules_of), Utc::now())),
            flows: Box::new(move || {
                let settings = flows_of.effective();
                let interface = settings.wireguard_interface();
                let table = observe::table(&super::table(&settings.prefix));
                flows(&NodeNetfilter, &table, interface, Utc::now())
            }),
            listeners: Box::new(|| listening(Path::new("/proc"), Instant::now() + READER_LIMIT)),
            docker_ports: Box::new(|| {
                published(
                    docker::present(),
                    || docker_serves(Path::new("/proc"), Instant::now() + READER_LIMIT),
                    || {
                        orbit_docker::reconcile::within(READER_LIMIT, async |client| {
                            client.published().await
                        })
                    },
                )
            }),
            ufw_rules: Box::new(|| numbered(ufw_shim::numbered(READER_LIMIT))),
        },
        SECTION_LIMIT,
    )
}

/// A section being read.
struct Pending<T>(Receiver<T>);

impl<T: Send + 'static> Pending<T> {
    fn start(name: &str, read: Reader<T>) -> Self {
        let (send, receive) = mpsc::sync_channel(1);
        // Without a thread the sender is dropped, which reads as a failed section.
        let started = std::thread::Builder::new()
            .name(format!("audit-{name}"))
            .spawn(move || send.send(read()));
        if let Err(error) = started {
            tracing::warn!(%error, section = name, "cannot read a firewall audit section");
        }
        Self(receive)
    }

    /// The section, or the error code of one that is not there at `until`.
    fn wait(self, until: Instant) -> Result<T, &'static str> {
        self.0
            .recv_timeout(until.saturating_duration_since(Instant::now()))
            .map_err(|error| match error {
                RecvTimeoutError::Timeout => TIMED_OUT,
                RecvTimeoutError::Disconnected => READ_FAILED,
            })
    }
}

fn collect(readers: Readers, limit: Duration) -> Audit {
    let until = Instant::now() + limit;
    let rules = Pending::start("rules", readers.rules);
    let flows = Pending::start("flows", readers.flows);
    let listeners = Pending::start("listeners", readers.listeners);
    let docker_ports = Pending::start("docker", readers.docker_ports);
    let ufw_rules = Pending::start("ufw", readers.ufw_rules);
    let rules = rules
        .wait(until)
        .unwrap_or_else(|code| Rules::unread(None, code));
    let mut audit = Audit {
        mode: rules.mode,
        rules: rules.counters,
        grants: Some(rules.grants),
        wireguard_ports: rules.wireguard_ports,
        flows: flows.wait(until).unwrap_or_else(unread_flows),
        listeners: listeners.wait(until).unwrap_or_else(Section::error),
        docker_ports: docker_ports.wait(until).unwrap_or_else(Section::error),
        ufw_rules: ufw_rules.wait(until).unwrap_or_else(Section::error),
    };
    audit.fit();
    audit
}

/// Text from outside Orbit as the audit shows it: redacted, without control characters, at most [`MAX_TEXT`] bytes.
fn text(raw: &str) -> String {
    let mut plain = plain(raw);
    plain.truncate(plain.floor_char_boundary(MAX_TEXT));
    plain
}

/// Text from outside Orbit, redacted and without control characters, however long it is.
pub(super) fn plain(raw: &str) -> String {
    let mut plain = orbit_redact::redact_credentials(raw);
    if plain.contains(char::is_control) {
        plain.retain(|c| !c.is_control());
        // A control character can have split what the first pass looked for.
        plain = orbit_redact::redact_credentials(&plain);
    }
    plain
}

/// The audit's code for a firewall failure. Its detail stays in the agent's log.
fn failed(section: &str, failure: &Failure) -> String {
    tracing::warn!(error = %failure, section, "cannot read a firewall audit section");
    let name = failure.code.rsplit('.').next().unwrap_or(failure.code);
    format!("firewall_audit.{name}")
}

/// The mode, the counters and grants of the live policy table, and the `WireGuard` ports the policy admits.
fn rules<N: Netfilter + Copy>(host: &HostFirewall<'_, N>, now: DateTime<Utc>) -> Rules {
    let (mode, stored) = match host.held() {
        Ok(stored) => match stored.mode {
            Some(mode) => (mode, stored),
            None => return Rules::unread(None, "firewall_audit.not_restored"),
        },
        Err(error) => {
            tracing::warn!(%error, "cannot read the firewall configuration");
            return Rules::unread(None, "firewall_audit.store_failed");
        }
    };
    let confirmed = host.confirmed_firewall(&stored);
    let wireguard_ports = WireguardPorts::Admitted(confirmed.policy.wireguard_ports.clone());
    let unread = |code: String| (Section::error(code.clone()), Section::error(code));
    let absent = || {
        (
            Section::without(Status::Absent),
            Section::without(Status::Absent),
        )
    };
    let (counters, grants) = match host.netfilter.read(&super::table(&host.roles.prefix)) {
        Ok(live) if live.present => (counters(&live), granted(&live, now)),
        // A shared host has no table until something needs one.
        Ok(_) => match confirmed.plan() {
            Ok((None, _)) => absent(),
            Ok((Some(_), _)) => unread("firewall_audit.table_missing".into()),
            Err(failure) => unread(failed("rules", &failure)),
        },
        Err(failure) => unread(failed("rules", &failure)),
    };
    Rules {
        mode: Some(mode),
        counters,
        grants,
        wireguard_ports,
    }
}

/// The grants the kernel holds open, by address.
fn granted(live: &orbit_firewall::store::Live, now: DateTime<Utc>) -> Section<Grant> {
    let read = || {
        let open = grants::open(&live.elements)?.into_iter();
        let mut out = open
            .map(|grant| {
                let until = match grant.left_ms {
                    Some(left) => {
                        let left = TimeDelta::try_milliseconds(i64::try_from(left).ok()?)?;
                        Some(now.checked_add_signed(left)?.trunc_subsecs(0))
                    }
                    None => None,
                };
                Some(Grant {
                    interface: grant.interface,
                    source: grant.source,
                    destination: grant.destination,
                    port: grant.port,
                    until,
                })
            })
            .collect::<Option<Vec<_>>>()?;
        out.sort_unstable();
        Some(out)
    };
    read().map_or_else(
        || Section::error(READ_FAILED),
        |out| Section::ok(out, false),
    )
}

/// One entry for each chain and rule name, in table order after the host floor.
fn counters(live: &orbit_firewall::store::Live) -> Section<RuleCounter> {
    let mut out: Vec<RuleCounter> = Vec::new();
    let mut at: BTreeMap<(&str, &str), usize> = BTreeMap::new();
    for (rule, packets) in live.rules.iter().zip(&live.packets) {
        let index = *at.entry((&rule.chain, &rule.comment)).or_insert_with(|| {
            out.push(RuleCounter {
                chain: text(&rule.chain),
                comment: text(&rule.comment),
                packets: None,
            });
            out.len() - 1
        });
        if let Some(packets) = packets {
            let sum = &mut out[index].packets;
            *sum = Some(sum.unwrap_or(0).saturating_add(*packets));
        }
    }
    out.sort_by_key(|rule| !rule.comment.starts_with("floor:"));
    Section::ok(out, false)
}

fn unread_flows(code: impl Into<String>) -> Flows {
    Flows {
        section: Section::error(code),
        observed_since: None,
        full: false,
    }
}

/// The flows recorded on `interface`, the latest first.
fn flows<N: Observer>(netfilter: &N, table: &str, interface: &str, now: DateTime<Utc>) -> Flows {
    let observed = match observe::read(netfilter, table, interface) {
        Ok(observed) => observed,
        Err(failure) => return unread_flows(failed("flows", &failure)),
    };
    let since = i64::try_from(observed.since)
        .ok()
        .and_then(|seconds| DateTime::from_timestamp(seconds, 0));
    let mut flows = Vec::with_capacity(observed.flows.len());
    for flow in observed.flows {
        let last_seen = i64::try_from(flow.idle_ms)
            .ok()
            .and_then(TimeDelta::try_milliseconds)
            .and_then(|idle| now.checked_sub_signed(idle))
            .map(|at| at.trunc_subsecs(0));
        let Some(last_seen) = last_seen else {
            return unread_flows(READ_FAILED);
        };
        flows.push(Flow {
            source: flow.source,
            destination: flow.destination,
            port: flow.port,
            protocol: flow.protocol,
            interface: interface.to_owned(),
            path: flow.path,
            new_state_packets: flow.new_state_packets,
            last_seen,
        });
    }
    flows.sort_by_key(|flow| {
        let peer = (flow.source, flow.destination, flow.port, flow.protocol);
        (std::cmp::Reverse(flow.last_seen), peer, flow.path)
    });
    Flows {
        section: Section::ok(flows, false),
        observed_since: since,
        full: observed.full,
    }
}

fn unread<T>(section: &str, error: &io::Error, code: &str) -> Section<T> {
    tracing::warn!(%error, section, "cannot read a firewall audit section");
    Section::error(if error.kind() == io::ErrorKind::TimedOut {
        TIMED_OUT
    } else {
        code
    })
}

fn listening(proc: &Path, until: Instant) -> Section<Listener> {
    match listeners::read(proc, until) {
        Ok(mut found) => {
            for listener in &mut found {
                listener.process = listener.process.as_deref().map(text);
            }
            Section::ok(found, false)
        }
        Err(error) => unread("listeners", &error, READ_FAILED),
    }
}

/// Whether a daemon serves Docker's socket, as `proc` has it. Nobody may connect otherwise: systemd would start the daemon, and
/// that its containers.
///
/// # Errors
///
/// Those of [`listeners::served`].
pub(crate) fn docker_serves(proc: &Path, until: Instant) -> io::Result<bool> {
    listeners::served(proc, &DOCKER_SOCKETS, until)
}

/// The published ports of a running daemon. `list` connects to the daemon, so it runs only while `served` says that a
/// process other than systemd takes the connection.
fn published(
    present: bool,
    served: impl FnOnce() -> io::Result<bool>,
    list: impl FnOnce() -> Result<Vec<PublishedPort>, orbit_docker::Failure>,
) -> Section<PublishedPort> {
    if !present {
        return Section::without(Status::Absent);
    }
    match served() {
        Ok(true) => {}
        Ok(false) => return Section::error("firewall_audit.docker_inactive"),
        Err(error) => return unread("docker", &error, READ_FAILED),
    }
    match list() {
        Ok(mut ports) => {
            for port in &mut ports {
                port.name = text(&port.name);
                // An image can be named by its digest, which redaction would take for a credential.
                port.image.retain(|c| !c.is_control());
                port.image
                    .truncate(port.image.floor_char_boundary(MAX_TEXT));
            }
            ports.sort();
            Section::ok(ports, false)
        }
        Err(failure) => {
            tracing::warn!(%failure, "cannot list published Docker ports");
            Section::error(if failure.code == "docker.timeout" {
                TIMED_OUT
            } else {
                "firewall_audit.docker_unavailable"
            })
        }
    }
}

fn numbered(read: io::Result<Section<String>>) -> Section<String> {
    match read {
        Ok(mut section) => {
            for line in section.items.iter_mut().flatten() {
                *line = text(line);
            }
            section
        }
        Err(error) => unread("ufw", &error, "firewall_audit.ufw_failed"),
    }
}

#[cfg(test)]
#[path = "audit_tests.rs"]
mod tests;
