//! The `runtime` step of the fleet phase: where the inner Hub's runtime for the Instance's commit comes from, and
//! what proves it.
//!
//! **Identity** ([`Identity`]): what the Hub's guest actually holds and runs: the runtime id `current` names, the
//! SHA-256 of its Hub, `nats-server` and `orbit-bus`, of the executables their units run, and of the Hub's agent.
//! A runtime counts only when its units run `current`'s binaries ([`Identity::consistent`]); an unfinished publish
//! (`current` or `VERSION` moved, the units still on the old binaries, or the agent folder not moved yet) never does.
//!
//! **Message bus:** a runtime whose Hub has `bus-config` runs `orbit-bus` beside `nats-server`. A checkout has it when it
//! holds [`BUS_UNIT`], and then the bus is one more binary of the step, handed over with that unit. A runtime from before
//! that keeps its NATS alone, until its Hub could have a bus ([`Identity::lacks_bus`]): then none of the ways below that
//! keep a runtime holds, and the bus is published beside the binaries it has. Its record has no bus, and still names it.
//!
//! In order, the first that holds:
//!
//! 1. **Record:** the provenance record ([`super::provenance`], written only after a proof) names the identity and the
//!    commit. It stays: a copy of a seed, on any branch, at its seed's commit.
//! 2. **Version:** `VERSION` names the commit and `current` holds exactly the workspace's `target/release` binaries.
//! 3. **Repair:** a pending publish of the commit ([`Pending`], written before `orbit-runtime-refresh` runs and dropped
//!    after the proof) whose binaries are still in `target/release`: the publish runs again, with no build or download.
//! 4. **Unchanged:** for an eligible checkout ([`eligible`]: a clean work tree at the commit, x86_64), the record names
//!    the identity, its commit lies on `main`'s first-parent chain, and CI's release planner *as that main commit holds
//!    it* (its `tools/ci-plan` from its Git objects, [`planner_command`], never the checked-out branch's) finds
//!    neither binary's release inputs changed since. It stays, with its build identity: a docs-only merge neither builds, publishes, restarts nor
//!    converges, and neither does a branch that changes no release input.
//! 5. **Per binary**, for an eligible checkout:
//!    - the recorded binary, still in `target/release`, when the planner finds its inputs unchanged since the record;
//!    - else the newest complete `builds-main` pair on the commit's first-parent chain at a `main` commit whose planner
//!      finds its inputs unchanged, downloaded by the agent and verified twice (by the agent, and in the container: the
//!      SHA-256, an archive's single regular `orbit-hub` or `orbit-agent`, the Hub's `--version`). The Hub's pair is
//!      its archive, or the bare executable published before it. A chosen pair that does not download or verify is
//!      never installed and fails the step, on any branch;
//!    - else, for a commit on `main`'s first-parent chain, nothing: its binaries are CI's, so a pair that is missing
//!      (also one not published yet) or cannot be found (the release, the chain or a planner unreadable) fails the
//!      step, and nothing is built in its place;
//!    - else, for a commit that is not on `main`, the local build (`cargo build --locked --release -p <package>`).
//! 6. A checkout that is not eligible, or of a repository without published builds, builds both binaries locally.
//!
//! With published builds, a read that fails is never an answer: when the node's mirror does not say whether a commit is
//! on `main` ([`OnMain`]), or the checkout cannot be probed ([`eligible`]), the step fails. Only the mirror's
//! own "no" and the probe's own words let a binary be built.
//!
//! The binaries go into the workspace's `target/release`, which the fan-out tooling's `orbit-runtime-refresh` publishes.
//! The fleet phase then reads the identity again: `VERSION` must name the commit, `current` and the Hub's agent must
//! hold the binaries that were published, and both units must run them.
//!
//! A new task copy takes none of these ways: its branch starts at a newer commit than its seed, and its fleet stays the
//! one the seed was proved with. [`seeded`] accepts only the record of the seed's commit and fails on anything else.
//!
//! Before a nested default's seed is taken, [`trim`] deletes everything else under `target`: a main deploy installs
//! published binaries, so nothing would ever refresh or remove what a build left there. The binaries and the bus's unit
//! stay for 2, 3 and 5.
//! [`compact_segments`] rewrites what the stopped guests' Incus databases keep allocated on the inner volume.

use std::collections::BTreeMap;
use std::fs::File;
use std::io::{Read, Write};
use std::os::fd::{AsFd, AsRawFd, BorrowedFd, OwnedFd};
use std::path::Path;

use orbit_proto::ActionError;
use orbit_proto::nested_fleet::{NestedFleet, budget};
use rustix::fs::{AtFlags, FileType, Gid, Mode, OFlags, ResolveFlags, Uid};
use rustix::io::Errno;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::published::{self, ARCH, BRANCH, Binary, BinaryNames, Releases};
use super::{Budget, Inside, RUNTIME_REFRESH, incus, tool, unhealthy};

/// The workspace the fleet's runtime is built from, and where `orbit-runtime-refresh` reads the binaries.
const WORKSPACE: &str = "/srv/workspace";
const RELEASE: &str = "/srv/workspace/target/release";
/// The unit of the message bus in the checkout, there since the Hub has `bus-config`, and its name in [`RELEASE`].
const BUS_UNIT: &str = "crates/agent/assets/systemd/orbit-bus.service";
const STAGED_BUS_UNIT: &str = "orbit-bus.service";
/// Trusted fallback for publishes without a refresh script from a verified main deploy, and the `agents` and `collect`
/// modes of every phase ([`super::builds`]).
pub(super) const RUNTIME_REFRESH_SCRIPT: &str = include_str!(concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/../../dev/fanout/orbit-runtime-refresh"
));
/// How deep the commit's first-parent chain is searched for a published pair.
const DEPTH: u32 = 200;

/// Where one binary of the runtime came from.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "from", rename_all = "snake_case")]
pub enum Built {
    /// The `builds-main` asset of `commit`, with its SHA-256.
    Published { commit: String, sha256: String },
    /// The local release build of `commit`.
    Build { commit: String },
    /// The workspace's release build that the runtime whose `VERSION` names `commit` holds, before any record.
    Version { commit: String },
}

/// The runtime and agent the fleet was last proved with, and where each binary came from.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Record {
    /// The commit the runtime was proved for.
    pub commit: String,
    /// `readlink /opt/orbit-runtime/current` in the Hub's guest.
    pub runtime_id: String,
    /// The SHA-256 of the runtime's Hub.
    #[serde(rename = "gateway_sha256")]
    pub hub_sha256: String,
    /// The SHA-256 of the Hub's agent.
    pub agent_sha256: String,
    #[serde(rename = "gateway")]
    pub hub: Built,
    pub agent: Built,
    /// The runtime's message bus; none in a record from before it, or of a Hub without it.
    #[serde(flatten)]
    pub bus: Option<BusRecord>,
}

/// The message bus of a [`Record`] or a [`Pending`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BusRecord {
    #[serde(flatten)]
    pub files: BusFiles,
    #[serde(rename = "bus")]
    pub built: Built,
}

/// The SHA-256 of a runtime's `orbit-bus` and of the unit it came with.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BusFiles {
    #[serde(rename = "bus_sha256")]
    pub binary: String,
    #[serde(rename = "bus_unit_sha256")]
    pub unit: String,
}

impl Record {
    fn names(&self, id: &Identity) -> bool {
        self.runtime_id == id.runtime_id
            && self.hub_sha256 == id.hub
            && self.agent_sha256 == id.agent
            && self.bus.as_ref().map(|b| &b.files) == id.bus.as_ref()
    }

    fn built(&self, binary: Binary) -> Option<(&Built, &str)> {
        match binary {
            Binary::Hub => Some((&self.hub, &self.hub_sha256)),
            Binary::Agent => Some((&self.agent, &self.agent_sha256)),
            Binary::Bus => self.bus.as_ref().map(|b| (&b.built, &*b.files.binary)),
        }
    }
}

/// A publish of `commit` that has not been proved yet: the binaries handed to `orbit-runtime-refresh`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Pending {
    pub commit: String,
    #[serde(rename = "gateway_sha256")]
    pub hub_sha256: String,
    pub agent_sha256: String,
    #[serde(rename = "gateway")]
    pub hub: Built,
    pub agent: Built,
    #[serde(flatten)]
    pub bus: Option<BusRecord>,
    /// The builds that were proved last when this publish started, as `orbit-runtime-refresh reserve` names them. They
    /// stay until a proof, whatever is published before it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub proved: Option<Value>,
}

impl Pending {
    fn files(&self) -> Files {
        Files {
            hub: self.hub_sha256.clone(),
            agent: self.agent_sha256.clone(),
            bus: self.bus.as_ref().map(|b| b.files.clone()),
        }
    }
}

/// The SHA-256 of the files a runtime is made of, `nats-server` aside.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Files {
    pub hub: String,
    pub agent: String,
    pub bus: Option<BusFiles>,
}

/// What the Hub's guest holds and runs. Empty strings where it holds or runs nothing.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Identity {
    /// The runtime id `current` names.
    pub runtime_id: String,
    /// The SHA-256 of the selected Hub and `nats-server` in `current/bin`.
    pub hub: String,
    pub nats: String,
    /// The message bus in `current`; none in a runtime from before it.
    pub bus: Option<BusFiles>,
    /// The Hub in `current` has `bus-config`, so it can run beside a message bus.
    pub bus_hub: bool,
    /// The SHA-256 of the executable each unit's main process runs.
    pub running_hub: String,
    pub running_nats: String,
    pub running_bus: String,
    /// The SHA-256 of the Hub's agent (`/opt/orbit-agent/current/bin/orbit-agent`).
    pub agent: String,
    /// `systemctl is-system-running` in the guest, and each unit's `ActiveState`: whether it may still be starting.
    pub system: String,
    pub state_hub: String,
    pub state_nats: String,
    pub state_bus: String,
    /// Two installations are ambiguous even when they have identical bytes.
    conflicting_hubs: bool,
}

/// Prints one `<name> <value>` line per [`Identity`] member; a missing file or process prints nothing for it. A unit
/// runs a binary only once its main process's executable is `.../bin/<unit>`: read mid-restart it is still
/// `systemd-executor`, which is no running binary, so the unit counts as starting ([`Identity::starting`]).
pub(super) const IDENTITY: &str = r#"rt=/opt/orbit-runtime/current
echo "system $(systemctl is-system-running 2>/dev/null)"
echo "runtime_id $(readlink "$rt")"
for u in orbit-gateway orbit-hub nats-server orbit-bus; do
  disk=$rt/bin/$u
  state=$(systemctl show --value -p ActiveState "$u.service" 2>/dev/null)
  # A runtime from before the message bus has none.
  [ "$u" != orbit-bus ] || [ -e "$disk" ] || continue
  # systemd also reports inactive for a unit that does not exist.
  if [ "$u" != nats-server ] && [ ! -e "$disk" ]; then
    case "$state" in
      active|activating|reloading|deactivating) ;;
      *) [ "$(systemctl show --value -p LoadState "$u.service" 2>/dev/null)" = loaded ] || continue ;;
    esac
  fi
  # Hash the same open file whose inode we compare, even across a rename.
  key= digest=
  {
    key=$(stat -Lc '%d:%i' /proc/self/fd/3) || key=
    digest=$(sha256sum <&3 | cut -d' ' -f1)
  } 2>/dev/null 3< "$disk"
  echo "current_$u $digest"
  echo "state_$u $state"
  pid=$(systemctl show --value -p MainPID "$u.service" 2>/dev/null)
  [ "${pid:-0}" -gt 0 ] || continue
  exe=/proc/$pid/exe
  # Between fork and exec the main process is still systemd's own executor: the unit runs no binary of its own yet.
  link=$(readlink "$exe" 2>/dev/null) || continue
  case "${link% (deleted)}" in */bin/"$u") ;; *) continue ;; esac
  if [ -n "$key" ] && [ -n "$digest" ] && [ "$link" = "${link% (deleted)}" ] &&
     live=$(stat -Lc '%d:%i' "$exe" 2>/dev/null) && [ "$live" = "$key" ] &&
     current=$(stat -Lc '%d:%i' "$disk" 2>/dev/null) && [ "$current" = "$key" ]; then
    echo "running_$u $digest"
  else
    echo "running_$u $(sha256sum "$exe" 2>/dev/null | cut -d' ' -f1)"
  fi
done
[ ! -e "$rt/bin/orbit-bus" ] || echo "bus_unit $(sha256sum "$rt/units/orbit-bus.service" 2>/dev/null | cut -d' ' -f1)"
! LC_ALL=C grep -aqF bus-config "$rt/bin/orbit-hub" 2>/dev/null || echo "bus_hub yes"
echo "agent $(sha256sum /opt/orbit-agent/current/bin/orbit-agent 2>/dev/null | cut -d' ' -f1)"
true
"#;

impl Identity {
    /// Parses [`IDENTITY`]'s output.
    #[must_use]
    pub fn parse(out: &str) -> Self {
        let mut id = Self::default();
        let mut hub_unit = None;
        let (mut bus, mut bus_unit) = (None, String::new());
        for line in out.lines() {
            let Some((key, value)) = line.split_once(' ') else {
                continue;
            };
            let value = value.trim().to_owned();
            if let Some((field, unit @ ("orbit-gateway" | "orbit-hub"))) = key.split_once('_') {
                if hub_unit.replace(unit).is_some_and(|seen| seen != unit) {
                    return Self {
                        conflicting_hubs: true,
                        ..Self::default()
                    };
                }
                match field {
                    "current" => id.hub = value,
                    "running" => id.running_hub = value,
                    "state" => id.state_hub = value,
                    _ => {}
                }
                continue;
            }
            match key {
                "runtime_id" => id.runtime_id = value,
                "current_nats-server" => id.nats = value,
                "running_nats-server" => id.running_nats = value,
                "agent" => id.agent = value,
                "system" => id.system = value,
                "state_nats-server" => id.state_nats = value,
                "current_orbit-bus" => bus = Some(value),
                "running_orbit-bus" => id.running_bus = value,
                "state_orbit-bus" => id.state_bus = value,
                "bus_unit" => bus_unit = value,
                "bus_hub" => id.bus_hub = value == "yes",
                _ => {}
            }
        }
        id.bus = bus.map(|binary| BusFiles {
            binary,
            unit: bus_unit,
        });
        id
    }

    /// Its Hub can run beside a message bus, and has none: the runtime is from before the fleet had one.
    #[must_use]
    pub fn lacks_bus(&self) -> bool {
        self.bus_hub && self.bus.is_none()
    }

    pub(super) fn files(&self) -> Files {
        Files {
            hub: self.hub.clone(),
            agent: self.agent.clone(),
            bus: self.bus.clone(),
        }
    }

    /// Whether the guest may still be bringing its units up, so a read now would find no running binary that a moment
    /// later runs: a unit runs no process yet while systemd is still booting (or not answering yet), or while a unit is
    /// activating, or active without a main process.
    /// A unit that failed or stays inactive on a booted guest is not starting: the wait ends and the identity is judged.
    #[must_use]
    pub fn starting(&self) -> bool {
        // Units that run are judged as they are, however the rest of the guest's boot goes.
        let bus_runs = self.bus.is_none() || !self.running_bus.is_empty();
        if self.conflicting_hubs
            || (!self.running_hub.is_empty() && !self.running_nats.is_empty() && bus_runs)
        {
            return false;
        }
        let unit = |state: &str| matches!(state, "activating" | "reloading" | "active");
        matches!(self.system.as_str(), "" | "initializing" | "starting")
            || unit(&self.state_hub)
            || unit(&self.state_nats)
            || unit(&self.state_bus)
    }

    /// Every unit runs `current`'s binary, and the Hub has an agent. A runtime without a message bus can be consistent.
    #[must_use]
    pub fn consistent(&self) -> bool {
        let hex = |d: &str| published::is_hex(d, 64);
        !self.conflicting_hubs
            && !self.runtime_id.is_empty()
            && hex(&self.hub)
            && hex(&self.nats)
            && hex(&self.agent)
            && self.running_hub == self.hub
            && self.running_nats == self.nats
            && self.bus.as_ref().is_none_or(|bus| {
                hex(&bus.binary) && hex(&bus.unit) && self.running_bus == bus.binary
            })
    }
}

/// The step's outcome: how the runtime holds the commit, and each binary's source for the record.
#[derive(Debug)]
pub struct Runtime {
    /// The runtime was published (a switch), or kept (`kept` names why).
    pub published: bool,
    pub kept: Option<&'static str>,
    pub hub: Built,
    pub agent: Built,
    pub bus: Option<Built>,
    /// What a publish handed over, which the identity must then show.
    pub expected: Option<Files>,
    /// Why a faster source was not used.
    pub notes: Vec<String>,
}

impl Runtime {
    pub fn value(&self) -> Value {
        json!({
            "kept": self.kept,
            "gateway": self.hub,
            "agent": self.agent,
            "bus": self.bus,
            "notes": self.notes,
        })
    }

    fn kept(
        why: &'static str,
        hub: Built,
        agent: Built,
        bus: Option<Built>,
        notes: Vec<String>,
    ) -> Self {
        Self {
            published: false,
            kept: Some(why),
            hub,
            agent,
            bus,
            expected: None,
            notes,
        }
    }
}

/// Whether a commit is on `main`'s first-parent chain in the node's mirror. Only `Ok(false)` says it is not: an error
/// is the mirror failing to answer, which never stands for "not on `main`" where that would build what `main`
/// published.
pub type OnMain<'a> = dyn FnMut(&str) -> Result<bool, String> + 'a;

/// What the Machine knows: which commits are trusted (on `main`'s first-parent chain in the node's mirror), and the
/// repository's published builds when it has them.
pub struct Origin<'a> {
    pub tools: super::Tools,
    pub on_main: Box<OnMain<'a>>,
    pub releases: Option<&'a mut dyn Releases>,
}

#[cfg(test)]
impl Origin<'_> {
    /// No trusted commit and no published builds: the record, the `VERSION` or a local build.
    pub fn local() -> Self {
        Self {
            tools: Default::default(),
            on_main: Box::new(|_| Ok(false)),
            releases: None,
        }
    }
}

/// What the step reads before it decides.
pub(super) struct Found<'a> {
    pub version: Option<&'a str>,
    pub identity: &'a Identity,
    pub record: Option<Record>,
    pub pending: Option<Pending>,
    /// The fleet's nodes, which can still run a publish that was never proved.
    pub nodes: &'a [String],
}

/// The step for a new task copy ([`super::prove_seed`]): the runtime stays when `record`, the text of the provenance
/// record, names the seed's `commit` and the identity that runs. A record that is missing, does not parse, or names
/// another commit or identity fails the step. `VERSION` and a pending publish prove nothing here, and nothing is
/// repaired, built or published: a seed from before the message bus gives copies without it.
pub(super) fn seeded(commit: &str, id: &Identity, record: &str) -> Result<Runtime, ActionError> {
    let refused = |why: &str| {
        unhealthy(
            "provenance",
            format_args!(
                "{why}, so the inner fleet is not proved for the seed's commit {commit}; a task copy never repairs, builds or publishes its runtime"
            ),
        )
    };
    let record = record.trim();
    if record.is_empty() {
        return Err(refused("the copy has no readable provenance record"));
    }
    let record: Record = serde_json::from_str(record)
        .map_err(|_| refused("the copy's provenance record is corrupt"))?;
    if record.commit != commit {
        return Err(refused("the copy's provenance record names another commit"));
    }
    if !id.consistent() {
        return Err(refused(
            "the Hub's guest does not run its runtime's binaries, or has no agent",
        ));
    }
    if !record.names(id) {
        return Err(refused(
            "the copy's provenance record names another runtime or agent",
        ));
    }
    Ok(Runtime::kept(
        "record",
        record.hub,
        record.agent,
        record.bus.map(|b| b.built),
        Vec::new(),
    ))
}

/// The step; see the module.
pub(super) fn ensure(
    sh: &mut impl Inside,
    budget: &Budget,
    commit: &str,
    found: Found<'_>,
    mut origin: Origin<'_>,
    staging: &str,
    pending_path: &str,
) -> Result<Runtime, ActionError> {
    let id = found.identity;
    if id.conflicting_hubs {
        return Err(unhealthy(
            "runtime",
            "the guest has both orbit-gateway and orbit-hub",
        ));
    }
    let mut notes = Vec::new();
    let consistent = id.consistent();
    if !consistent {
        notes.push(
            "the Hub's guest does not run its runtime's binaries, or has no agent: an unfinished publish".into(),
        );
    }
    // What holds and runs without the message bus its Hub can have is whole, and still not what the commit runs.
    let whole = consistent && !id.lacks_bus();
    if consistent && !whole {
        notes.push(
            "the runtime is from before the message bus, which its Hub can run beside".into(),
        );
    }
    // A record counts only for the identity it was proved with, and only while that identity runs.
    let record = found.record.filter(|r| consistent && r.names(id));
    if let Some(r) = record.as_ref().filter(|r| whole && r.commit == commit) {
        return Ok(Runtime::kept(
            "record",
            r.hub.clone(),
            r.agent.clone(),
            r.bus.as_ref().map(|b| b.built.clone()),
            notes,
        ));
    }
    // VERSION and interrupted publishes take precedence over the planner.
    let digests = std::cell::OnceCell::new();
    if found.pending.is_some() || (whole && found.version == Some(commit)) {
        let bus = id.bus.is_some() || found.pending.as_ref().is_some_and(|p| p.bus.is_some());
        digests.get_or_init(|| release_digests(sh, bus));
    }
    let target = digests.get().and_then(Option::as_ref);
    // A publish of this commit that completed but was never proved (a later check failed): the guest holds and runs
    // exactly the pending binaries, so it stays, under the sources the publish used.
    if whole
        && found.version == Some(commit)
        && let Some(p) = found
            .pending
            .as_ref()
            .filter(|p| p.commit == commit && p.files() == id.files())
    {
        return Ok(Runtime::kept(
            "pending",
            p.hub.clone(),
            p.agent.clone(),
            p.bus.as_ref().map(|b| b.built.clone()),
            notes,
        ));
    }
    if whole && found.version == Some(commit) {
        if target == Some(&id.files()) {
            let v = Built::Version {
                commit: commit.to_owned(),
            };
            let bus = id.bus.is_some().then(|| v.clone());
            return Ok(Runtime::kept("version", v.clone(), v, bus, notes));
        }
        notes.push(
            "VERSION names the commit, but the runtime does not hold the workspace's release build"
                .into(),
        );
    }
    // An unfinished publish of this commit whose binaries are still in place: publish them again.
    // One recorded without the message bus that the checkout has is from an agent that did not know it.
    if let Some(p) = found.pending.filter(|p| p.commit == commit)
        && target == Some(&p.files())
        && (p.bus.is_some() || !has_bus(sh)?)
    {
        notes.push("an unfinished publish of the commit runs again".into());
        return publish(
            sh,
            budget,
            found.nodes,
            pending_path,
            p,
            notes,
            &origin.tools,
        );
    }

    // With published builds, a read that fails is no answer: taking it for "not a clean checkout" or "not on main"
    // would build here what main published. A repository without them builds either way, and only notes it.
    let published = origin.releases.is_some();
    let eligible = match eligible(sh, commit) {
        Ok(None) => true,
        Ok(Some(why)) => {
            notes.push(why);
            false
        }
        Err(e) if published => return Err(unread("the checkout", &e)),
        Err(e) => {
            notes.push(e);
            false
        }
    };
    // What changed since the record's commit, by the planner of that trusted commit.
    let mut since_record: Option<(&Record, Vec<String>)> = None;
    if eligible && let Some(r) = &record {
        let trusted = match (origin.on_main)(&r.commit) {
            Ok(trusted) => trusted,
            Err(e) if published => return Err(unread(&on_main_of(&r.commit), &e)),
            Err(e) => {
                notes.push(format!("{}: {e}", on_main_of(&r.commit)));
                false
            }
        };
        if !trusted {
            notes.push(format!(
                "the recorded {} is not on {BRANCH}'s first-parent chain",
                r.commit
            ));
        } else {
            match plan(sh, &r.commit) {
                Ok(changed) if changed.is_empty() && whole => {
                    return Ok(Runtime::kept(
                        "unchanged",
                        r.hub.clone(),
                        r.agent.clone(),
                        r.bus.as_ref().map(|b| b.built.clone()),
                        notes,
                    ));
                }
                Ok(changed) => {
                    if !changed.is_empty() {
                        notes.push(format!("{} changed since {}", changed.join(", "), r.commit));
                    }
                    since_record = Some((r, changed));
                }
                Err(e) => notes.push(format!("no release plan since {}: {e}", r.commit)),
            }
        }
    }

    let with_bus = has_bus(sh)?;
    let binaries = if with_bus {
        &Binary::ALL[..]
    } else {
        &[Binary::Hub, Binary::Agent]
    };
    let target = digests.get_or_init(|| release_digests(sh, false));
    // Read apart from the others: a missing bus takes no other binary's source away.
    let target_bus = with_bus.then(|| release_digest(sh, Binary::Bus)).flatten();
    let build = Built::Build {
        commit: commit.to_owned(),
    };
    let mut sources = vec![build; binaries.len()];
    // Which binaries still need the local build: a reused or published one does not, whatever its recorded source.
    let mut needs_build = vec![true; binaries.len()];
    let mut fetched: Vec<Binary> = Vec::new();
    let mut candidates = Vec::new();
    let mut chain = None;
    if eligible && origin.releases.is_none() {
        notes.push(format!("the repository has no {}", published::TAG));
    }
    // A commit on main runs what CI published for it: a binary the record does not hold is never built here.
    let published_only = eligible
        && published
        && (origin.on_main)(commit).map_err(|e| unread(&on_main_of(commit), &e))?;
    let mut unpublished = Vec::new();
    for (i, &binary) in binaries.iter().enumerate() {
        if !eligible {
            break;
        }
        // The recorded binary, unchanged since its proof and still in target/release.
        if let Some((r, changed)) = &since_record
            && !binary.names().changed_in(changed)
            && let Some((built, digest)) = r.built(binary)
        {
            let held = match binary {
                Binary::Hub => target.as_ref().map(|t| &t.hub),
                Binary::Agent => target.as_ref().map(|t| &t.agent),
                Binary::Bus => target_bus.as_ref(),
            };
            if held.map(String::as_str) == Some(digest) {
                sources[i] = built.clone();
                needs_build[i] = false;
                continue;
            }
        }
        let Some(releases) = origin.releases.as_deref_mut() else {
            continue;
        };
        budget.secs(sh, 0, "runtime")?;
        let chain = chain.get_or_insert_with(|| first_parents(sh, commit));
        match candidate(
            sh,
            releases,
            &mut origin.on_main,
            binary,
            commit,
            chain.as_deref(),
        ) {
            Ok(from) => candidates.push((i, binary, from)),
            Err(Unserved::Unread(at, e)) => return Err(unread(&on_main_of(&at), &e)),
            Err(Unserved::No(e)) if published_only => {
                unpublished.push(format!("{}: {e}", binary.names().executable));
            }
            Err(Unserved::No(e)) => notes.push(format!("{}: {e}", binary.names().executable)),
        }
    }
    if !unpublished.is_empty() {
        return Err(unhealthy(
            "published",
            format_args!(
                "{} has no build for {commit} ({}); the commit is on {BRANCH}, so nothing is built here, and a retry reads the release again",
                published::TAG,
                unpublished.join("; ")
            ),
        ));
    }
    if !candidates.is_empty()
        && let Some(releases) = origin.releases
    {
        let requests: Vec<_> = candidates
            .iter()
            .map(|(_, binary, from)| (*binary, from.as_str()))
            .collect();
        let results = releases.fetch_many(&requests);
        // A pair that was chosen is the binary's source: one that does not arrive whole is no reason to build.
        let mut broken = Vec::new();
        for ((i, binary, from), result) in candidates.into_iter().zip(results) {
            match result.and_then(|f| install_check(sh, f, binary.names(), &from, staging)) {
                Ok(f) => {
                    sources[i] = Built::Published {
                        commit: from,
                        sha256: f.sha256,
                    };
                    needs_build[i] = false;
                    fetched.push(binary);
                }
                Err(e) => broken.push(format!("{} of {from}: {e}", binary.names().executable)),
            }
        }
        if !broken.is_empty() {
            // Nothing of the batch stays: neither the downloads nor a checked binary that waits to be installed.
            let waiting: Vec<_> = Binary::ALL
                .iter()
                .map(|b| format!("{RELEASE}/.{}.published", b.names().executable))
                .collect();
            let mut remove = vec!["rm", "-rf", "--", staging];
            remove.extend(waiting.iter().map(String::as_str));
            let _ = sh.outer(30, &remove);
            return Err(unhealthy(
                "published",
                format_args!(
                    "{} did not give a verified build ({}); nothing is built in its place",
                    published::TAG,
                    broken.join("; ")
                ),
            ));
        }
    }
    // The local build of whatever has no other source, before the published binaries go in beside it.
    let mut builds: Vec<_> = binaries
        .iter()
        .zip(needs_build)
        .filter(|(_, needed)| *needed)
        .map(|(b, _)| b.names())
        .collect();
    tool(sh, RUNTIME_REFRESH, "runtime")?;
    // The name the Hub's binary goes into target/release under; none when it is already there.
    let mut hub_name = fetched
        .contains(&Binary::Hub)
        .then(|| Binary::Hub.names().executable);
    if let Some(hub) = builds.iter_mut().find(|b| b.role == Binary::Hub) {
        let (package, executable) = hub_target(sh, budget)?;
        hub.cargo_package = package;
        hub_name = Some(executable);
    }
    if !builds.is_empty() {
        let secs = budget.secs(sh, budget::BUILD, "build")?;
        let command = build_command(&builds);
        sh.outer(secs, &["su", "-", "agent", "-c", &command])
            .map_err(|e| unhealthy("build", e))?;
    }
    for binary in &fetched {
        install(sh, binary.names()).map_err(|e| unhealthy("runtime", e))?;
    }
    if let Some(name) = hub_name {
        share_name(sh, Binary::Hub.names(), name).map_err(|e| unhealthy("runtime", e))?;
    }
    if with_bus {
        as_agent(
            sh,
            30,
            &format!("install -m 0644 {BUS_UNIT} {RELEASE}/{STAGED_BUS_UNIT}"),
        )
        .map_err(|e| unhealthy("runtime", format_args!("the message bus's unit: {e}")))?;
    }
    let _ = sh.outer(30, &["rm", "-rf", "--", staging]);
    let files = release_digests(sh, with_bus)
        .filter(|files| files.bus.is_some() == with_bus)
        .ok_or_else(|| {
            unhealthy(
                "runtime",
                format_args!("{RELEASE} does not hold every binary"),
            )
        })?;
    let mut sources = sources.into_iter();
    let (Some(hub), Some(agent)) = (sources.next(), sources.next()) else {
        unreachable!("the Hub and the agent are in every runtime")
    };
    let pending = Pending {
        commit: commit.to_owned(),
        hub_sha256: files.hub,
        agent_sha256: files.agent,
        hub,
        agent,
        bus: files
            .bus
            .zip(sources.next())
            .map(|(files, built)| BusRecord { files, built }),
        proved: None,
    };
    publish(
        sh,
        budget,
        found.nodes,
        pending_path,
        pending,
        notes,
        &origin.tools,
    )
}

/// Whether the checkout has the message bus ([`BUS_UNIT`]).
///
/// # Errors
///
/// When the checkout could not be read: that is no answer, and a runtime without the bus is not its stand-in.
fn has_bus(sh: &mut impl Inside) -> Result<bool, ActionError> {
    let probe = format!("if test -f {BUS_UNIT}; then echo bus; else echo none; fi");
    match as_agent(sh, 30, &probe).as_deref().map(str::trim) {
        Ok("bus") => Ok(true),
        Ok("none") => Ok(false),
        Ok(_) => Err(unhealthy(
            "runtime",
            "the probe for the message bus gave no answer",
        )),
        Err(e) => Err(unhealthy(
            "runtime",
            format_args!("whether the checkout has the message bus could not be read: {e}"),
        )),
    }
}

/// The checkout's Cargo package and executable of the Hub. The checkout can be on either side of the crate move and
/// of the binary's rename, independently of the running Agent.
fn hub_target(
    sh: &mut impl Inside,
    budget: &Budget,
) -> Result<(&'static str, &'static str), ActionError> {
    let secs = budget.secs(sh, 30, "build")?;
    let manifests = as_agent(
        sh,
        secs,
        r#"for crate in gateway hub; do if test -f "crates/$crate/Cargo.toml"; then echo "$crate"; fi; done; if grep -qsx 'name = "orbit-gateway"' crates/hub/Cargo.toml; then echo former; fi"#,
    )
    .map_err(|_| unhealthy("build", "could not check the former and current Hub manifests"))?;
    let names = Binary::Hub.names();
    match manifests.trim() {
        "gateway" => Ok(("orbit-gateway", "orbit-gateway")),
        "hub" => Ok((names.cargo_package, names.executable)),
        "hub\nformer" => Ok((names.cargo_package, "orbit-gateway")),
        "gateway\nhub" | "gateway\nhub\nformer" => Err(unhealthy(
            "build",
            "both crates/gateway/Cargo.toml and crates/hub/Cargo.toml exist",
        )),
        "" => Err(unhealthy(
            "build",
            "neither crates/gateway/Cargo.toml nor crates/hub/Cargo.toml exists",
        )),
        _ => Err(unhealthy(
            "build",
            "unexpected former and current Hub manifest probe output",
        )),
    }
}

fn build_command(builds: &[BinaryNames]) -> String {
    let args: String = builds
        .iter()
        .map(|b| format!(" -p {}", b.cargo_package))
        .collect();
    format!("cd {WORKSPACE} && nice -n 10 cargo build --locked --release{args}")
}

/// Makes room for `target/release` beside the last proved build, records `pending`, updates `orbit-runtime-refresh` in
/// the container, then hands `target/release` to it. The room comes first: while the record of an earlier publish that
/// was never proved is there, the script knows which build it must keep.
fn publish(
    sh: &mut impl Inside,
    budget: &Budget,
    nodes: &[String],
    pending_path: &str,
    mut pending: Pending,
    notes: Vec<String>,
    tools: &super::Tools,
) -> Result<Runtime, ActionError> {
    tool(sh, RUNTIME_REFRESH, "runtime")?;
    let secs = budget.secs(sh, budget::REFRESH, "runtime")?;
    let proved = super::builds(sh, nodes, secs, "reserve").map_err(|e| unhealthy("runtime", e))?;
    pending.proved = Some(
        serde_json::from_str(proved.trim())
            .map_err(|_| unhealthy("runtime", "the script named no proved builds"))?,
    );
    let text = serde_json::to_string(&pending).map_err(|e| unhealthy("runtime", e))?;
    sh.outer(30, &["sh", "-c", super::PERSIST, "sh", pending_path, &text])
        .map_err(|e| unhealthy("runtime", e))?;
    // A verified deploy has already synchronized its own script, even when the runtime is kept.
    if tools.refresh.is_none() {
        super::sync_tool(sh, RUNTIME_REFRESH, RUNTIME_REFRESH_SCRIPT.as_bytes(), None)?;
    }
    let secs = budget.secs(sh, budget::REFRESH, "runtime")?;
    sh.outer(secs, &[RUNTIME_REFRESH])
        .map_err(|e| unhealthy("runtime", e))?;
    Ok(Runtime {
        published: true,
        kept: None,
        expected: Some(pending.files()),
        hub: pending.hub,
        agent: pending.agent,
        bus: pending.bus.map(|b| b.built),
        notes,
    })
}

/// The SHA-256 of the files `names` in `target/release`; none unless all are there.
fn digests_of<const N: usize>(sh: &mut impl Inside, names: [&str; N]) -> Option<[String; N]> {
    let paths = names.map(|name| format!("{RELEASE}/{name}"));
    let mut argv = vec!["sha256sum", "--"];
    argv.extend(paths.iter().map(String::as_str));
    let out = sh.outer(120, &argv).ok()?;
    let digests: Vec<_> = out
        .lines()
        .filter_map(|l| l.split_whitespace().next())
        .filter(|d| published::is_hex(d, 64))
        .map(str::to_owned)
        .collect();
    digests.try_into().ok()
}

/// The SHA-256 of `binary` in `target/release`, when it is there.
fn release_digest(sh: &mut impl Inside, binary: Binary) -> Option<String> {
    digests_of(sh, [binary.names().executable]).map(|[digest]| digest)
}

/// The SHA-256 of `target/release/orbit-hub` and `orbit-agent`; none unless both are there. An Agent from before the
/// rename left the Hub's binary only under its former name. With `bus` also of the message bus and its unit, when both
/// are there.
fn release_digests(sh: &mut impl Inside, bus: bool) -> Option<Files> {
    let hub = Binary::Hub.names();
    let agent = Binary::Agent.names().executable;
    let [hub, agent] = [hub.executable]
        .into_iter()
        .chain(hub.former)
        .find_map(|name| digests_of(sh, [name, agent]))?;
    let bus = bus
        .then(|| digests_of(sh, [Binary::Bus.names().executable, STAGED_BUS_UNIT]))
        .flatten()
        .map(|[binary, unit]| BusFiles { binary, unit });
    Some(Files { hub, agent, bus })
}

/// Whether the checkout is a clean work tree at `commit` in an x86_64 container: the planner reads the tree, and the
/// published builds are x86_64 only.
///
/// None when it is; why not when the container or the checkout says so (another platform, another `HEAD`, a dirty
/// tree).
///
/// # Errors
///
/// When neither could be read: a probe that did not run, or Git failing, is no answer about the checkout.
fn eligible(sh: &mut impl Inside, commit: &str) -> Result<Option<String>, String> {
    let arch = sh
        .outer(30, &["uname", "-m"])
        .map_err(|e| format!("the container's platform: {e}"))?;
    if arch.trim() != ARCH {
        return Ok(Some(format!(
            "the container is {}, not {ARCH}",
            arch.trim()
        )));
    }
    // The probe answers in words and exits 0, so a failure is the probe's and never the checkout's state.
    let state = as_agent(
        sh,
        60,
        &format!(
            "head=$(git rev-parse HEAD) || exit 3; test \"$head\" = {} || {{ echo other; exit 0; }}; \
             git diff --quiet HEAD --; case $? in 0) echo clean ;; 1) echo dirty ;; *) exit 3 ;; esac",
            commit_id(commit)?
        ),
    )
    .map_err(|e| format!("the workspace's state: {e}"))?;
    match state.trim() {
        "clean" => Ok(None),
        "dirty" | "other" => Ok(Some(format!(
            "the workspace is not a clean checkout of {commit}"
        ))),
        said => Err(format!("the workspace's state: the probe said {said:?}")),
    }
}

/// What could not be read about whether main's published builds serve the commit.
fn unread(what: &str, error: &str) -> ActionError {
    unhealthy(
        "published",
        format_args!(
            "{what} could not be read ({error}); nothing is built on a failed read, and a retry reads it again"
        ),
    )
}

fn on_main_of(commit: &str) -> String {
    format!("whether {commit} is on {BRANCH}'s first-parent chain")
}

/// Why no published pair serves the commit.
enum Unserved {
    /// None does, by what was read.
    No(String),
    /// The node's mirror did not say whether this commit is on `main`: the error.
    Unread(String, String),
}

impl From<String> for Unserved {
    fn from(why: String) -> Self {
        Self::No(why)
    }
}

impl From<&str> for Unserved {
    fn from(why: &str) -> Self {
        Self::No(why.to_owned())
    }
}

/// Runs `command` in the workspace as `agent`. Only fixed text and checked commit ids go into it.
fn as_agent(sh: &mut impl Inside, secs: u64, command: &str) -> Result<String, String> {
    sh.outer(
        secs,
        &[
            "su",
            "-",
            "agent",
            "-c",
            &format!("cd {WORKSPACE} && {command}"),
        ],
    )
}

fn commit_id(c: &str) -> Result<&str, String> {
    if published::is_hex(c, 40) || published::is_hex(c, 64) {
        Ok(c)
    } else {
        Err(format!("{c:?} is not a commit id"))
    }
}

/// The modules of `tools/ci-plan` the release planner may import besides `plan.py`, as main's CI runs it. A base that
/// lacks one (an older planner) runs without it; a planner that imports anything else fails, so nothing is reused.
pub(super) const PLANNER_MODULES: [&str; 3] = ["surfaces.py", "publishing.py", "publishing.json"];

/// The shell command that runs `base`'s own release planner against the checked-out tree. `plan.py` and the
/// [`PLANNER_MODULES`] are copied from `base`'s Git objects (`git show <commit>:<path>`, raw blobs) into a private
/// `mktemp -d` folder. Python runs isolated (`-I`: no environment, user site, working directory or script folder on the
/// path; `-B`: no bytecode) with only that folder added, so nothing of the checked-out branch is imported. `base` is a
/// checked commit id. The embedded check reads HEAD only as data and rejects incompatible package layouts
/// before the historical planner can authorize reuse. Only planners declaring the flag in that private copy receive it.
pub(super) fn planner_command(base: &str) -> String {
    let modules = PLANNER_MODULES.join(" ");
    let layout_check =
        include_str!("../../../../../../tools/planner_layout.py").replace('\'', "'\\''");
    format!(
        "d=$(mktemp -d) && git show {base}:tools/ci-plan/plan.py > \"$d/plan.py\" && ok=1 \
         && git show HEAD:tools/ci-plan/plan.py > \"$d/target\" \
         && for f in {modules}; do if git cat-file -e {base}:tools/ci-plan/$f 2>/dev/null; then \
         git show {base}:tools/ci-plan/$f > \"$d/$f\" || ok=0; fi; done \
         && test \"$ok\" = 1 && python3 -I -B -c '{layout_check}\n\
         import sys, pathlib\n\
         folder = pathlib.Path(sys.argv[1])\n\
         if not layouts_match((folder / \"plan.py\").read_bytes(), (folder / \"target\").read_bytes()): \
         sys.exit(\"incompatible or unreadable planner layout\")\n\
         import runpy, sys; p = sys.argv[1]; sys.path.insert(0, p); \
         sys.argv = [p + \"/plan.py\"] + sys.argv[2:]; \
         import json, pathlib; flag = \"--releases-only\"; \
         declaration = (\"RELEASES_ONLY_FLAG = \" + json.dumps(flag)).encode(); \
         supported = declaration in pathlib.Path(sys.argv[0]).read_bytes().splitlines(); \
         sys.argv += [flag] if supported else []; \
         runpy.run_path(sys.argv[0], run_name=\"__main__\")' \"$d\" {base}; \
         rc=$?; rm -rf \"$d\"; exit $rc"
    )
}

/// The runtime binaries whose release inputs changed from the trusted `base` to the checked-out tree, as main's CI
/// decides what it publishes (`plan.py`'s `releases`). The planner is `base`'s own copy ([`planner_command`]), run
/// isolated from a private folder, so a branch that changes the planner cannot change the answer. Other releases (such
/// as `orbit-dns`) are not part of the runtime and do not count, as `tools/main_deploy_ready.py` reads them.
pub(super) fn plan(sh: &mut impl Inside, base: &str) -> Result<Vec<String>, String> {
    let base = commit_id(base)?;
    let out = as_agent(sh, 180, &planner_command(base))?;
    runtime_releases(&out, &Binary::ALL.map(Binary::names))
}

fn runtime_releases(out: &str, binaries: &[BinaryNames]) -> Result<Vec<String>, String> {
    let line = out
        .lines()
        .find_map(|l| l.strip_prefix("releases="))
        .ok_or("the planner named no releases")?;
    let releases: Vec<String> =
        serde_json::from_str(line).map_err(|_| "the planner's releases are not a list")?;
    Ok(releases
        .into_iter()
        .filter(|r| binaries.iter().any(|b| b.released_as(r)))
        .collect())
}

/// The commit and its first-parent ancestors, newest first; none when the workspace cannot list them.
fn first_parents(sh: &mut impl Inside, commit: &str) -> Option<Vec<String>> {
    let out = as_agent(
        sh,
        60,
        &format!(
            "git rev-list --first-parent --max-count={DEPTH} {}",
            commit_id(commit).ok()?
        ),
    )
    .ok()?;
    let chain: Vec<String> = out.lines().map(str::trim).map(str::to_owned).collect();
    (chain.first().map(String::as_str) == Some(commit)
        && chain
            .iter()
            .all(|c| published::is_hex(c, 40) || published::is_hex(c, 64)))
    .then_some(chain)
}

/// The commit whose published `binary` serves `commit`: the newest on its first-parent chain with a complete pair, when
/// the planner finds the binary's release inputs unchanged from it.
fn candidate(
    sh: &mut impl Inside,
    releases: &mut dyn Releases,
    on_main: &mut OnMain<'_>,
    binary: Binary,
    commit: &str,
    chain: Option<&[String]>,
) -> Result<String, Unserved> {
    let chain = chain.ok_or("the commit's first-parent chain is unreadable")?;
    let mut found = None;
    for c in chain {
        if releases.has(binary, c)? {
            found = Some(c.clone());
            break;
        }
    }
    let from = found.ok_or_else(|| {
        format!(
            "{} has no build in the last {DEPTH} commits of the chain",
            published::TAG
        )
    })?;
    // A published build counts only at a trusted main commit, whose own planner then judges the checked-out tree.
    if !on_main(&from).map_err(|e| Unserved::Unread(from.clone(), e))? {
        return Err(format!("{from} is not on {BRANCH}'s first-parent chain").into());
    }
    if from != commit {
        let changed = plan(sh, &from)?;
        if binary.names().changed_in(&changed) {
            return Err(format!("its release inputs changed since {from}").into());
        }
    }
    Ok(from)
}

/// Where the download `asset` is staged, under its published name: the check reads from it whether it is an archive.
fn staged(staging: &str, asset: &str) -> String {
    format!("{staging}/{asset}")
}

/// Stage and check a verified download before any local build runs.
fn install_check(
    sh: &mut impl Inside,
    fetched: published::Fetched,
    binary: BinaryNames,
    from: &str,
    staging: &str,
) -> Result<published::Fetched, String> {
    sh.outer(30, &["install", "-d", "-m", "0700", "--", staging])?;
    let path = staged(staging, &fetched.name);
    sh.push(&fetched.path, &path)?;
    check_staged(sh, binary, &path, &fetched.sha256, from)?;
    Ok(fetched)
}

/// In the container: the staged file's SHA-256 is the verified one, an archive holds exactly one regular file named
/// as the executable, and the Hub names `from` as its build. The checked binary waits as
/// `target/release/.<executable>.published`.
fn check_staged(
    sh: &mut impl Inside,
    binary: BinaryNames,
    path: &str,
    sha256: &str,
    from: &str,
) -> Result<(), String> {
    let script = match binary.role {
        Binary::Hub => CHECK_HUB,
        Binary::Agent => CHECK_AGENT,
        Binary::Bus => CHECK_BUS,
    };
    sh.outer(
        120,
        &[
            "sh",
            "-c",
            script,
            "sh",
            path,
            sha256,
            from,
            RELEASE,
            binary.executable,
        ],
    )
    .map(drop)
    .map_err(|e| format!("the staged build does not verify: {e}"))
}

/// `$1` staged file, `$2` SHA-256, `$3` commit, `$4` `target/release`, `$5` executable name. A staged `.tar.gz` is the
/// archive of that one executable, unpacked as [`CHECK_AGENT`] unpacks the agent's; any other staged file is the bare
/// executable published before the archive. The Hub may name itself `orbit-hub` or `orbit-gateway`, whatever name it
/// was published or is installed under.
pub(super) const CHECK_HUB: &str = r#"set -eu
[ "$(sha256sum "$1" | cut -d' ' -f1)" = "$2" ] || { echo "SHA-256 changed in the container" >&2; exit 1; }
bin=$1
case "$1" in
  *.tar.gz)
    [ "$(tar -tzf "$1")" = "$5" ] || { echo "the tarball holds more or other than $5" >&2; exit 1; }
    tar -tvzf "$1" | grep -q '^-' || { echo "$5 in the tarball is not a regular file" >&2; exit 1; }
    out=$(mktemp -d)
    trap 'rm -rf "$out"' EXIT
    tar -xzf "$1" -C "$out" --no-same-owner --no-same-permissions "$5"
    bin=$out/$5
    if [ ! -f "$bin" ] || [ -L "$bin" ]; then echo "$5 was not unpacked as a regular file" >&2; exit 1; fi
    ;;
esac
runuser -u agent -- mkdir -p "$4"
new="$4/.$5.published"
install -o agent -g "$(id -g agent)" -m 0755 "$bin" "$new"
version=$(runuser -u agent -- "$new" --version) || { echo "it does not answer --version" >&2; rm -f "$new"; exit 1; }
case "$version" in
  "orbit-hub $3" | "orbit-gateway $3") ;;
  *) echo "it names itself '$version'" >&2; rm -f "$new"; exit 1 ;;
esac
"#;

pub(super) const CHECK_AGENT: &str = r#"set -eu
[ "$(sha256sum "$1" | cut -d' ' -f1)" = "$2" ] || { echo "SHA-256 changed in the container" >&2; exit 1; }
[ "$(tar -tzf "$1")" = "$5" ] || { echo "the tarball holds more or other than $5" >&2; exit 1; }
tar -tvzf "$1" | grep -q '^-' || { echo "$5 in the tarball is not a regular file" >&2; exit 1; }
out=$(mktemp -d)
trap 'rm -rf "$out"' EXIT
tar -xzf "$1" -C "$out" --no-same-owner --no-same-permissions "$5"
[ -f "$out/$5" ] && [ ! -L "$out/$5" ]
runuser -u agent -- mkdir -p "$4"
install -o agent -g "$(id -g agent)" -m 0755 "$out/$5" "$4/.$5.published"
"#;

/// As [`CHECK_HUB`] for the message bus, which is published bare and names itself by its executable.
pub(super) const CHECK_BUS: &str = r#"set -eu
[ "$(sha256sum "$1" | cut -d' ' -f1)" = "$2" ] || { echo "SHA-256 changed in the container" >&2; exit 1; }
runuser -u agent -- mkdir -p "$4"
new="$4/.$5.published"
install -o agent -g "$(id -g agent)" -m 0755 "$1" "$new"
version=$(runuser -u agent -- "$new" --version) || { echo "it does not answer --version" >&2; rm -f "$new"; exit 1; }
[ "$version" = "$5 $3" ] || { echo "it names itself '$version'" >&2; rm -f "$new"; exit 1; }
"#;

/// Moves the checked binary over `target/release/<executable>` in one rename, so a hard link Cargo keeps to its own
/// output is never written through.
fn install(sh: &mut impl Inside, binary: BinaryNames) -> Result<(), String> {
    let name = binary.executable;
    sh.outer(
        30,
        &[
            "mv",
            "-f",
            "-T",
            "--",
            &format!("{RELEASE}/.{name}.published"),
            &format!("{RELEASE}/{name}"),
        ],
    )
    .map(drop)
}

/// Puts the binary that is in `target/release` as `name` there under its other name too. The rest of the step reads the
/// current one, and `orbit-runtime-refresh` of a main deploy from before the rename reads only the former.
fn share_name(sh: &mut impl Inside, binary: BinaryNames, name: &str) -> Result<(), String> {
    let Some(former) = binary.former else {
        return Ok(());
    };
    let other = if name == former {
        binary.executable
    } else {
        former
    };
    sh.outer(
        30,
        &[
            "ln",
            "-f",
            "-T",
            "--",
            &format!("{RELEASE}/{name}"),
            &format!("{RELEASE}/{other}"),
        ],
    )
    .map(drop)
}

/// Where `dev/cargo.sh` keeps its per-checkout lock unless `MIG_SLOT_DIR` names another folder
/// (`dev/fanout/fanout-slots.sh`). Holding the lock here also keeps a build that starts later waiting for the trim.
const CARGO_SLOTS: [&str; 2] = [
    "/var/lib/orbit-migration/cargo-slots",
    "/home/agent/.cache/mig-cargo-slots",
];

/// How long a trim may take, in seconds.
const TRIM_SECONDS: u64 = 300;

/// `target/release`, the binaries to keep there, `--`, then [`CARGO_SLOTS`].
///
/// Cargo takes `flock` locks in each profile's folder: `.cargo-lock`, and since it split them also the build and artifact
/// locks. The script takes every one it finds, at any depth, before it deletes anything, and holds them to its end. A
/// lock file is never unlinked, held or not: a build that waits for it would otherwise go on with a lock nobody shares.
///
/// A build through `dev/cargo.sh` also holds the checkout's lock, which alone shows a build into another target folder.
/// Its folder is the build's own setting, so the script looks at what the container's processes have open, all of which
/// root can read, and takes every open lock of this checkout, wherever it lies.
///
/// It works on folder descriptors opened without following links, so no link in the agent's workspace leads it out.
/// Errors name no path from the tree.
pub(super) const TRIM: &str = r#"
import fcntl, hashlib, json, os, stat, sys

LOCKS = {".cargo-lock", ".cargo-build-lock", ".cargo-artifact-lock"}
FOLDER = os.O_RDONLY | os.O_DIRECTORY | os.O_NOFOLLOW
FILE = os.O_RDONLY | os.O_NONBLOCK

split = sys.argv.index("--")
target, release = os.path.split(sys.argv[1])
keep, slots = set(sys.argv[2:split]), sys.argv[split + 1:]
# As dev/cargo.sh names it.
checkout = f"workspace-{hashlib.sha256(os.fsencode(os.path.dirname(target))).hexdigest()}.lock"
held = []


def answer(**out):
    print(json.dumps(out))
    sys.exit()


def lock(name, label, flags=FILE, **at):
    held.append(os.open(name, flags, **at))
    try:
        fcntl.flock(held[-1], fcntl.LOCK_EX | fcntl.LOCK_NB)
    except BlockingIOError:
        answer(state="skipped", held=label)


def wrapper_locks():
    for path in slots:
        yield os.path.join(path, checkout)
    for pid in filter(str.isdigit, os.listdir("/proc")):
        try:
            for fd in os.listdir(f"/proc/{pid}/fd"):
                path = f"/proc/{pid}/fd/{fd}"
                if os.path.basename(os.readlink(path)).removesuffix(" (deleted)") == checkout:
                    yield path
        except (FileNotFoundError, ProcessLookupError, PermissionError):
            # The process ended, or it is another user's and this is not root.
            pass


def is_held(path):
    return any(os.path.samestat(os.stat(path), os.fstat(fd)) for fd in held)


def folder(name, label, **at):
    try:
        mode = os.stat(name, follow_symlinks=False, **at).st_mode
    except FileNotFoundError:
        return None
    if not stat.S_ISDIR(mode):
        sys.exit(f"{label} is {'a symlink' if stat.S_ISLNK(mode) else 'not a folder'}")
    return os.open(name, FOLDER, **at)


def unreadable(error):
    # A running build moves files while its folders are read; its lock is still found.
    if not isinstance(error, FileNotFoundError):
        raise error


def clear(fd, path):
    # Deletes what is in the folder; answers the bytes freed and whether anything stays.
    freed, stays = 0, False
    for name in os.listdir(fd):
        info = os.stat(name, dir_fd=fd, follow_symlinks=False)
        if stat.S_ISDIR(info.st_mode):
            inner = os.open(name, FOLDER, dir_fd=fd)
            try:
                below, kept = clear(inner, path + (name,))
            finally:
                os.close(inner)
            freed += below
            if kept:
                stays = True
            else:
                os.rmdir(name, dir_fd=fd)
        elif name in LOCKS or (path == (release,) and name in keep):
            stays = True
        else:
            os.unlink(name, dir_fd=fd)
            if info.st_nlink == 1:
                freed += info.st_blocks * 512
    return freed, stays


try:
    root = folder(target, "target")
    if root is None:
        answer(state="trimmed", freed_bytes=0)
    folder(release, "target/release", dir_fd=root)
    for path, _, files, fd in os.fwalk(".", onerror=unreadable, dir_fd=root):
        for name in LOCKS.intersection(files):
            label = os.path.normpath(os.path.join(path, name))
            lock(name, label, FILE | os.O_NOFOLLOW, dir_fd=fd)
    for path in wrapper_locks():
        try:
            # This process's own, or one a build waits for since this process took it.
            if not is_held(path):
                lock(path, "dev/cargo.sh")
        except FileNotFoundError:
            pass
    answer(state="trimmed", freed_bytes=clear(root, ())[0])
except OSError as error:
    sys.exit(f"{type(error).__name__}: {error.strerror}")
"#;

/// What [`TRIM`] did.
#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
enum Trimmed {
    Trimmed {
        freed_bytes: u64,
    },
    /// A build holds this lock, so nothing was deleted.
    Skipped {
        held: String,
    },
}

/// Deletes the workspace's compilation intermediates, all of `target` but the runtime binaries in `target/release` and
/// Cargo's lock files. Only for a nested default about to take its seed, with its units stopped. While a build holds a
/// lock nothing is deleted and the answer says so.
///
/// # Errors
///
/// When `target` or `target/release` is a symlink or no folder, or a file cannot be locked or deleted.
pub fn trim(sh: &mut impl Inside) -> Result<Value, ActionError> {
    let mut argv = vec!["python3", "-I", "-c", TRIM, RELEASE];
    for binary in Binary::ALL.map(Binary::names) {
        argv.push(binary.executable);
        argv.extend(binary.former);
    }
    argv.push(STAGED_BUS_UNIT);
    argv.push("--");
    argv.extend(CARGO_SLOTS);
    let failed = |e: String| ActionError::from(format!("trimming the workspace's target: {e}"));
    let out = sh.outer(TRIM_SECONDS, &argv).map_err(failed)?;
    let mut trimmed: Trimmed = serde_json::from_str(&out)
        .map_err(|_| failed("the trim gave no readable answer".into()))?;
    if let Trimmed::Skipped { held } = &mut trimmed {
        // The folder names on the way to the lock are the workspace's own.
        *held = incus::tail(held, 1);
        tracing::warn!(%held, "a build is running; the seed keeps the workspace's compilation intermediates");
    }
    Ok(json!(trimmed))
}

/// A guest's root folder on the inner volume lies here under the guest's name: the inner Incus keeps its pool in the
/// volume's `pool` folder (`dev/fanout/inner-setup.sh`).
const INNER_CONTAINERS: &str = "pool/containers";
/// A guest's own Incus, and the folder in it where cowsql keeps the global database's Raft log.
const GUEST_INCUS: &str = "var/lib/incus";
const GUEST_RAFT: &str = "database/global";

/// The most a copied segment is read at once: a multiple of every block size, so no block is written twice.
const COPY_BYTES: usize = 1 << 20;

/// What [`compact_segments`] did.
#[derive(Debug, Default, PartialEq, Eq, Serialize)]
struct Compacted {
    rewritten: u64,
    /// What the old segments held on disk beyond their copies. A snapshot that still holds one keeps its share.
    freed_bytes: u64,
}

/// Answers how many bytes of extents the open file with this inode number keeps allocated.
type Backing<'a> = &'a dyn Fn(BorrowedFd<'_>, u64) -> std::io::Result<u64>;

/// Rewrites the closed Raft segments of each inner node's Incus that keep more disk allocated than they hold data.
/// Only for a nested default about to take its seed: every node must be `Stopped`, which [`super::stop`] alone does not
/// show, as it stops only the running ones.
///
/// cowsql preallocates a segment at 8 MiB and truncates it when it closes it, on every stop of the guest. Btrfs keeps
/// the whole extent while any part of it is in use, so 150 KiB of log hold 8 MiB. A copy gets an extent of its size.
///
/// Unlike [`TRIM`] this runs on the node, on the inner volume mounted at `volume`: only the kernel's extent records
/// show the allocation, and it gives them to no root but the initial user namespace's, so to nobody in the container.
/// The guests own what lies there: no link in it is followed, and errors name only the guest and the segment.
///
/// # Errors
///
/// When a node is not stopped, a link stands for a folder or a segment, or a segment cannot be read or replaced. A
/// segment is either its old file or its whole copy then, and no temporary file stays.
pub fn compact_segments(
    sh: &mut impl Inside,
    fleet: &NestedFleet,
    volume: &Path,
) -> Result<Value, ActionError> {
    compact_with(sh, fleet, volume, &backing_bytes)
}

fn compact_with(
    sh: &mut impl Inside,
    fleet: &NestedFleet,
    volume: &Path,
    backing: Backing<'_>,
) -> Result<Value, ActionError> {
    let failed = |e: String| ActionError::from(format!("compacting the Raft segments: {e}"));
    let busy: Vec<String> = super::states(sh, fleet)?
        .into_iter()
        .filter(|(guest, state)| *guest != fleet.hub && state != "Stopped")
        .map(|(guest, state)| format!("{guest} is {state}, not Stopped"))
        .collect();
    if !busy.is_empty() {
        return Err(failed(busy.join("; ")));
    }
    let volume = rustix::fs::open(volume, FOLDER, Mode::empty())
        .map_err(|e| failed(format!("the inner volume: {e}")))?;
    let mut done = Compacted::default();
    for guest in &fleet.nodes {
        raft_folder(&volume, guest)
            .and_then(|folder| match folder {
                Some(folder) => compact_folder(&folder, backing, &mut done),
                None => Ok(()),
            })
            .map_err(|e| failed(format!("{guest}: {e}")))?;
    }
    tracing::info!(
        rewritten = done.rewritten,
        freed_bytes = done.freed_bytes,
        "inner Raft segments compacted"
    );
    Ok(json!(done))
}

const FOLDER: OFlags = OFlags::RDONLY
    .union(OFlags::DIRECTORY)
    .union(OFlags::NOFOLLOW)
    .union(OFlags::CLOEXEC);

/// The Raft folder of a stopped guest; none for a guest without an Incus of its own.
fn raft_folder(volume: &OwnedFd, guest: &str) -> Result<Option<OwnedFd>, String> {
    let open = |at: &OwnedFd, path: &str| {
        rustix::fs::openat2(
            at,
            path,
            FOLDER,
            Mode::empty(),
            ResolveFlags::BENEATH | ResolveFlags::NO_SYMLINKS | ResolveFlags::NO_XDEV,
        )
    };
    let named = |what: &'static str| {
        move |e: Errno| match e {
            Errno::LOOP | Errno::NOTDIR => format!("{what} is behind a symlink or not a folder"),
            e => format!("{what}: {e}"),
        }
    };
    let root = open(volume, &format!("{INNER_CONTAINERS}/{guest}/rootfs"))
        .map_err(named("its root folder"))?;
    let incus = match open(&root, GUEST_INCUS) {
        Err(Errno::NOENT) => return Ok(None),
        opened => opened.map_err(named("its Incus folder"))?,
    };
    open(&incus, GUEST_RAFT)
        .map(Some)
        .map_err(named("its Raft folder"))
}

/// Whether cowsql names a closed segment so: its first and last log index, 16 digits each. An open one is `open-<n>`.
fn is_segment(name: &str) -> bool {
    name.split_once('-').is_some_and(|(first, last)| {
        [first, last]
            .iter()
            .all(|index| index.len() == 16 && index.bytes().all(|b| b.is_ascii_digit()))
    })
}

/// What a segment's copy is called until it is whole. cowsql ignores the name.
fn copy_name(segment: &str) -> String {
    format!(".{segment}.compact")
}

fn is_copy(name: &str) -> bool {
    name.strip_prefix('.')
        .and_then(|name| name.strip_suffix(".compact"))
        .is_some_and(is_segment)
}

fn compact_folder(
    folder: &OwnedFd,
    backing: Backing<'_>,
    done: &mut Compacted,
) -> Result<(), String> {
    let listed = |e: Errno| format!("its Raft folder: {e}");
    let mut segments = Vec::new();
    for entry in rustix::fs::Dir::read_from(folder).map_err(listed)? {
        let entry = entry.map_err(listed)?;
        let Ok(name) = entry.file_name().to_str() else {
            continue;
        };
        if is_segment(name) {
            segments.push(name.to_owned());
        } else if is_copy(name) {
            // An agent that died while it copied left this.
            rustix::fs::unlinkat(folder, name, AtFlags::empty()).map_err(listed)?;
        }
    }
    segments.sort();
    // Data gets its extents when it is written back, so what the guest wrote last shows none before this.
    rustix::fs::syncfs(folder).map_err(listed)?;
    let block = rustix::fs::fstatvfs(folder).map_err(listed)?.f_bsize.max(1);
    let before = done.rewritten;
    for name in &segments {
        if let Some(freed) = compact_segment(folder, name, block, backing)
            .map_err(|e| format!("segment {name}: {e}"))?
        {
            done.rewritten += 1;
            done.freed_bytes += freed;
        }
    }
    if done.rewritten > before {
        rustix::fs::fsync(folder).map_err(listed)?;
    }
    Ok(())
}

/// Replaces the segment `name` by a copy when its extents are larger than its blocks; answers the difference.
fn compact_segment(
    folder: &OwnedFd,
    name: &str,
    block: u64,
    backing: Backing<'_>,
) -> std::io::Result<Option<u64>> {
    let kind = |stat: &rustix::fs::Stat| FileType::from_raw_mode(stat.st_mode);
    match kind(&rustix::fs::statat(
        folder,
        name,
        AtFlags::SYMLINK_NOFOLLOW,
    )?) {
        FileType::RegularFile => {}
        FileType::Symlink => return Err(std::io::Error::other("it is a symlink")),
        _ => return Ok(None),
    }
    let flags = OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC;
    let mut segment = File::from(rustix::fs::openat(folder, name, flags, Mode::empty())?);
    let stat = rustix::fs::fstat(&segment)?;
    if kind(&stat) != FileType::RegularFile {
        return Err(std::io::Error::other("it changed while it was read"));
    }
    let size = u64::try_from(stat.st_size).map_err(std::io::Error::other)?;
    let compact = size.div_ceil(block) * block;
    let allocated = backing(segment.as_fd(), stat.st_ino)?;
    if allocated <= compact {
        return Ok(None);
    }
    let temporary = copy_name(name);
    let mut copy = File::from(rustix::fs::openat(
        folder,
        &temporary,
        OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::RUSR | Mode::WUSR,
    )?);
    let replaced = (|| {
        if copy_bytes(&mut segment, &mut copy)? != size {
            return Err(std::io::Error::other(
                "its size changed while it was copied",
            ));
        }
        // The owner first: changing it clears set-ID bits.
        rustix::fs::fchown(
            &copy,
            Some(Uid::from_raw(stat.st_uid)),
            Some(Gid::from_raw(stat.st_gid)),
        )?;
        rustix::fs::fchmod(&copy, Mode::from_raw_mode(stat.st_mode))?;
        copy.sync_all()?;
        // One that is no smaller would be rewritten by every take.
        let copied = backing(copy.as_fd(), rustix::fs::fstat(&copy)?.st_ino)?;
        if copied > compact {
            return Err(std::io::Error::other("its copy is not compact"));
        }
        rustix::fs::renameat(folder, &temporary, folder, name)?;
        Ok(allocated - copied)
    })();
    replaced.map(Some).map_err(|e| {
        match rustix::fs::unlinkat(folder, &temporary, AtFlags::empty()) {
            Ok(()) => e,
            Err(left) => {
                std::io::Error::other(format!("{e}. Removing its copy failed too: {left}"))
            }
        }
    })
}

/// Copies through memory. [`std::io::copy`] would have Btrfs share the source's extents, the very ones to get rid of.
fn copy_bytes(from: &mut File, to: &mut File) -> std::io::Result<u64> {
    let mut buffer = vec![0; COPY_BYTES];
    let mut copied = 0;
    loop {
        let mut filled = 0;
        while filled < buffer.len() {
            match from.read(&mut buffer[filled..])? {
                0 => break,
                read => filled += read,
            }
        }
        if filled == 0 {
            return Ok(copied);
        }
        to.write_all(&buffer[..filled])?;
        copied += filled as u64;
    }
}

/// `struct btrfs_ioctl_search_args` of `linux/btrfs.h`.
#[repr(C)]
struct TreeSearch {
    /// 0: the tree the open file is in.
    tree: u64,
    objectid: [u64; 2],
    offset: [u64; 2],
    transid: [u64; 2],
    kind: [u32; 2],
    /// The most items wanted, then how many were found.
    items: u32,
    unused: u32,
    reserved: [u64; 4],
    found: [u8; 3992],
}

/// `_IOWR(BTRFS_IOCTL_MAGIC, 17, struct btrfs_ioctl_search_args)`.
const TREE_SEARCH: u32 = 0xd000_9411;
const _: () = assert!(size_of::<TreeSearch>() == 4096);
/// `BTRFS_EXTENT_DATA_KEY`.
const EXTENT_DATA: u32 = 108;

/// The bytes of every extent on disk the Btrfs file uses any part of, each extent once. The file's length, its block
/// count and `FIEMAP` all count only the part in use.
fn backing_bytes(file: BorrowedFd<'_>, inode: u64) -> std::io::Result<u64> {
    let mut extents = BTreeMap::new();
    let mut from = Some(0);
    while let Some(start) = from {
        let mut search = TreeSearch {
            tree: 0,
            objectid: [inode; 2],
            offset: [start, u64::MAX],
            transid: [0, u64::MAX],
            kind: [EXTENT_DATA; 2],
            items: u32::MAX,
            unused: 0,
            reserved: [0; 4],
            found: [0; 3992],
        };
        // SAFETY: the descriptor is open, and the kernel writes at most this whole structure.
        if unsafe { libc::ioctl(file.as_raw_fd(), TREE_SEARCH as _, &raw mut search) } < 0 {
            return Err(std::io::Error::last_os_error());
        }
        if search.items == 0 {
            break;
        }
        let last = file_extents(&search.found, search.items, &mut extents)
            .ok_or_else(|| std::io::Error::other("unreadable Btrfs extent records"))?;
        from = last.checked_add(1);
    }
    Ok(extents.values().sum())
}

/// Reads the `items` found: adds each extent's `disk_num_bytes` under its `disk_bytenr` and answers the last file offset.
/// `None` for records that are not whole.
fn file_extents(found: &[u8], items: u32, extents: &mut BTreeMap<u64, u64>) -> Option<u64> {
    const HEADER: usize = 32;
    /// `BTRFS_FILE_EXTENT_INLINE`: the data lies in the record and there is no extent.
    const INLINE: u8 = 0;
    let mut rest = found;
    let mut last = None;
    for _ in 0..items {
        let (header, after) = rest.split_at_checked(HEADER)?;
        // `struct btrfs_ioctl_search_header`: transid, objectid, offset, type, len, as this machine orders bytes.
        last = Some(u64::from_ne_bytes(header[16..24].try_into().ok()?));
        let length = u32::from_ne_bytes(header[28..].try_into().ok()?) as usize;
        let (item, next) = after.split_at_checked(length)?;
        rest = next;
        // `struct btrfs_file_extent_item`: as it is on disk, little-endian and packed.
        let number = |at: usize| Some(u64::from_le_bytes(item.get(at..at + 8)?.try_into().ok()?));
        if *item.get(20)? != INLINE {
            let (address, bytes) = (number(21)?, number(29)?);
            // Address 0 is a hole.
            if address != 0 {
                extents.insert(address, bytes);
            }
        }
    }
    last
}

/// Runs [`trim`]'s command on this machine with `root` in place of the container's `/`.
#[cfg(test)]
pub(super) fn run_trim(root: &std::path::Path, argv: &[&str]) -> Result<String, String> {
    let argv: Vec<String> = argv
        .iter()
        .map(|a| match a.strip_prefix('/') {
            Some(path) => root.join(path).display().to_string(),
            None => (*a).to_owned(),
        })
        .collect();
    let done = std::process::Command::new(&argv[0])
        .args(&argv[1..])
        .output()
        .unwrap();
    if done.status.success() {
        Ok(String::from_utf8(done.stdout).unwrap())
    } else {
        Err(incus::tail(&String::from_utf8_lossy(&done.stderr), 5))
    }
}

/// Run the isolated launcher with two synthetic Git blobs and no sibling modules.
#[cfg(test)]
pub(super) fn run_planner(base: &str, source: &str, target: &str) -> Result<String, String> {
    let script = format!(
        r#"git() {{
            test "$1" = show || return 1
            case "$2" in
                HEAD:*) printf '%s' "$TARGET_PLAN" ;;
                *) printf '%s' "$BASE_PLAN" ;;
            esac
        }}
        {}"#,
        planner_command(base)
    );
    let output = std::process::Command::new("bash")
        .args(["-c", &script])
        .env("BASE_PLAN", source)
        .env("TARGET_PLAN", target)
        .output()
        .unwrap();
    if output.status.success() {
        Ok(String::from_utf8(output.stdout).unwrap())
    } else {
        Err(String::from_utf8(output.stderr).unwrap())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use published::Fetched;
    use std::collections::HashMap;
    use std::path::PathBuf;
    use std::time::{Duration, Instant};

    const COMMIT: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";

    /// A container's files under a scratch folder; its commands run there for real.
    #[cfg(target_os = "linux")]
    struct Disk(tempfile::TempDir);

    #[cfg(target_os = "linux")]
    impl Inside for Disk {
        fn guests(&mut self, _: &[&str]) -> Result<Vec<Option<String>>, String> {
            unreachable!()
        }
        fn set_running(&mut self, _: &str, _: bool) -> Result<(), String> {
            unreachable!()
        }
        fn in_guest(&mut self, _: &str, _: u64, _: &[&str]) -> Result<String, String> {
            unreachable!()
        }
        fn push(&mut self, _: &std::path::Path, _: &str) -> Result<(), String> {
            unreachable!()
        }
        fn push_tool(&mut self, _: &str, _: &[u8]) -> Result<(), String> {
            unreachable!()
        }
        fn pause(&mut self, _: Duration) {
            unreachable!()
        }
        fn outer(&mut self, _: u64, argv: &[&str]) -> Result<String, String> {
            run_trim(self.0.path(), argv)
        }
    }

    #[cfg(target_os = "linux")]
    impl Disk {
        /// A workspace whose target holds `files`, each with its own path as content.
        fn with(files: &[&str]) -> Self {
            let disk = Self(tempfile::tempdir().unwrap());
            std::fs::create_dir_all(disk.at("")).unwrap();
            for file in files {
                disk.write(&disk.at(file), file);
            }
            disk
        }

        fn at(&self, path: &str) -> std::path::PathBuf {
            self.0.path().join("srv/workspace/target").join(path)
        }

        fn write(&self, path: &std::path::Path, content: &str) {
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, content).unwrap();
        }

        /// Every path under the target with its inode, links not followed.
        fn tree(&self) -> std::collections::BTreeMap<String, u64> {
            fn walk(
                root: &std::path::Path,
                at: &std::path::Path,
                out: &mut std::collections::BTreeMap<String, u64>,
            ) {
                use std::os::unix::fs::DirEntryExt;
                for entry in std::fs::read_dir(at).unwrap() {
                    let entry = entry.unwrap();
                    let path = entry.path();
                    let name = path.strip_prefix(root).unwrap().display().to_string();
                    out.insert(name, entry.ino());
                    if entry.file_type().unwrap().is_dir() {
                        walk(root, &path, out);
                    }
                }
            }
            let mut out = Default::default();
            walk(&self.at(""), &self.at(""), &mut out);
            out
        }
    }

    /// An inner volume under a scratch folder with the Raft folders of its stopped nodes.
    struct Volume {
        dir: tempfile::TempDir,
        states: Vec<(&'static str, &'static str)>,
        /// The segments an 8 MiB extent backs. Open, so that no new file gets one's inode number.
        pinned: Vec<File>,
    }

    impl Inside for Volume {
        fn guests(&mut self, names: &[&str]) -> Result<Vec<Option<String>>, String> {
            Ok(names
                .iter()
                .map(|n| self.states.iter().find(|(g, _)| g == n))
                .map(|state| state.map(|(_, s)| (*s).to_owned()))
                .collect())
        }
        fn set_running(&mut self, _: &str, _: bool) -> Result<(), String> {
            unreachable!()
        }
        fn in_guest(&mut self, _: &str, _: u64, _: &[&str]) -> Result<String, String> {
            unreachable!()
        }
        fn outer(&mut self, _: u64, _: &[&str]) -> Result<String, String> {
            unreachable!()
        }
        fn push(&mut self, _: &Path, _: &str) -> Result<(), String> {
            unreachable!()
        }
        fn push_tool(&mut self, _: &str, _: &[u8]) -> Result<(), String> {
            unreachable!()
        }
        fn pause(&mut self, _: Duration) {
            unreachable!()
        }
    }

    const EXTENT: u64 = 8 << 20;
    const SEGMENT: &str = "0000000000002049-0000000000002064";
    const NEXT: &str = "0000000000002065-0000000000002080";

    impl Volume {
        fn new() -> Self {
            Self::under(&std::env::temp_dir())
        }

        fn under(parent: &Path) -> Self {
            let volume = Self {
                dir: tempfile::tempdir_in(parent).unwrap(),
                states: vec![
                    ("hub", "Stopped"),
                    ("app-dev", "Stopped"),
                    ("app-prod", "Stopped"),
                ],
                pinned: Vec::new(),
            };
            for guest in ["app-dev", "app-prod"] {
                std::fs::create_dir_all(volume.raft(guest)).unwrap();
            }
            volume
        }

        fn raft(&self, guest: &str) -> PathBuf {
            self.dir.path().join(format!(
                "pool/containers/{guest}/rootfs/var/lib/incus/database/global"
            ))
        }

        fn write(&self, guest: &str, name: &str) -> PathBuf {
            let path = self.raft(guest).join(name);
            let content: Vec<u8> = (0..153_008_u32).map(|i| (i % 251) as u8).collect();
            std::fs::write(&path, content).unwrap();
            path
        }

        fn pin(&mut self, guest: &str, name: &str) -> PathBuf {
            let path = self.write(guest, name);
            self.pinned.push(File::open(&path).unwrap());
            path
        }

        fn backing(&self) -> impl Fn(BorrowedFd<'_>, u64) -> std::io::Result<u64> + use<> {
            use std::os::unix::fs::MetadataExt;
            let pinned: Vec<u64> = self
                .pinned
                .iter()
                .map(|f| f.metadata().unwrap().ino())
                .collect();
            move |file, inode| {
                let size = rustix::fs::fstat(file)?.st_size as u64;
                Ok(if pinned.contains(&inode) {
                    EXTENT
                } else {
                    size.next_multiple_of(4096)
                })
            }
        }

        fn compact(&mut self) -> Result<Value, ActionError> {
            let backing = self.backing();
            self.compact_with(&backing)
        }

        fn compact_with(&mut self, backing: Backing<'_>) -> Result<Value, ActionError> {
            let volume = self.dir.path().to_owned();
            compact_with(self, &orbit_fleet(), &volume, backing)
        }

        /// Every name in a guest's Raft folder with its inode number.
        fn listing(&self, guest: &str) -> BTreeMap<String, u64> {
            use std::os::unix::fs::DirEntryExt;
            std::fs::read_dir(self.raft(guest))
                .unwrap()
                .map(|e| e.unwrap())
                .map(|e| (e.file_name().into_string().unwrap(), e.ino()))
                .collect()
        }
    }

    fn orbit_fleet() -> NestedFleet {
        serde_json::from_value(json!({
            "api": "http://10.232.2.11:8080",
            "hub": "hub",
            "nodes": ["app-dev", "app-prod"],
        }))
        .unwrap()
    }

    #[test]
    fn a_compaction_rewrites_only_pinned_closed_segments_and_a_second_one_nothing() {
        use std::os::unix::fs::{MetadataExt, PermissionsExt, chown};
        let mut volume = Volume::new();
        let segment = volume.pin("app-dev", SEGMENT);
        volume.pin("app-prod", NEXT);
        // A group of this user's other than its own, where it has one, shows that the group is carried over.
        let own = rustix::process::getegid();
        if let Some(other) = rustix::process::getgroups()
            .unwrap()
            .into_iter()
            .find(|g| *g != own)
        {
            // A group the user namespace does not map cannot be given.
            let _ = chown(&segment, None, Some(other.as_raw()));
        }
        std::fs::set_permissions(&segment, std::fs::Permissions::from_mode(0o640)).unwrap();
        let before = segment.metadata().unwrap();
        let content = std::fs::read(&segment).unwrap();
        // Never touched, whatever backs them: a compact segment and every name that is not exactly a closed segment's.
        volume.write("app-dev", NEXT);
        for name in [
            "open-1",
            "metadata1",
            "snapshot-1-2048-1234",
            "snapshot-1-2048-1234.meta",
            "000000000002049-0000000000002064",
            "0000000000002049-0000000000002064x",
            "0000000000002049-000000000000206a",
            "0000000000002049_0000000000002064",
        ] {
            volume.pin("app-dev", name);
        }
        let folder = "0000000000002081-0000000000002096";
        std::fs::create_dir(volume.raft("app-dev").join(folder)).unwrap();
        // What an agent that died while it copied left goes.
        volume.write("app-prod", &copy_name(SEGMENT));
        let listed = volume.listing("app-dev");

        let out = volume.compact().unwrap();
        let freed = 2 * (EXTENT - 155_648);
        assert_eq!(out, json!({"rewritten": 2, "freed_bytes": freed}));
        let after = segment.metadata().unwrap();
        assert_ne!(after.ino(), before.ino());
        assert_eq!(std::fs::read(&segment).unwrap(), content);
        assert_eq!(
            (after.uid(), after.gid(), after.mode()),
            (before.uid(), before.gid(), before.mode())
        );
        let mut relisted = volume.listing("app-dev");
        assert_eq!(
            relisted.insert(SEGMENT.into(), before.ino()),
            Some(after.ino())
        );
        assert_eq!(relisted, listed);
        assert_eq!(
            volume.listing("app-prod").into_keys().collect::<Vec<_>>(),
            [NEXT]
        );

        let settled = volume.listing("app-dev");
        let out = volume.compact().unwrap();
        assert_eq!(out, json!({"rewritten": 0, "freed_bytes": 0}));
        assert_eq!(volume.listing("app-dev"), settled);
    }

    /// `stop` passes over a guest in any state but `Running`, so the compaction itself refuses one that is not stopped,
    /// before it touches the other.
    #[test]
    fn a_compaction_touches_nothing_unless_both_nodes_are_stopped() {
        for (guest, state) in [
            ("app-dev", "Running"),
            ("app-dev", "Frozen"),
            ("app-prod", "Error"),
            ("app-prod", "Stopping"),
        ] {
            let mut volume = Volume::new();
            volume.pin("app-dev", SEGMENT);
            volume.pin("app-prod", SEGMENT);
            for entry in &mut volume.states {
                if entry.0 == guest {
                    entry.1 = state;
                }
            }
            let listed = [volume.listing("app-dev"), volume.listing("app-prod")];
            if state != "Running" {
                assert!(super::super::stop(&mut volume, &orbit_fleet()).is_ok());
            }
            let err = volume.compact().unwrap_err();
            assert!(
                err.message()
                    .contains(&format!("{guest} is {state}, not Stopped")),
                "{err}"
            );
            assert_eq!(
                [volume.listing("app-dev"), volume.listing("app-prod")],
                listed
            );
        }
        let mut volume = Volume::new();
        volume.states.pop();
        assert!(volume.compact().is_err(), "a missing guest is not stopped");
    }

    #[test]
    fn a_compaction_refuses_links_without_following_them() {
        use std::os::unix::fs::symlink;
        // Each folder from the volume's root to the Raft folder in turn, moved away with a link in its place.
        let deepest = "pool/containers/app-dev/rootfs/var/lib/incus/database/global";
        let folders: Vec<&str> = deepest
            .match_indices('/')
            .map(|(at, _)| &deepest[..at])
            .chain([deepest])
            .collect();
        assert_eq!(folders.len(), 9);
        for folder in folders {
            let mut volume = Volume::new();
            volume.pin("app-dev", SEGMENT);
            let at = volume.dir.path().join(folder);
            let away = volume.dir.path().join("away");
            std::fs::rename(&at, &away).unwrap();
            symlink(&away, &at).unwrap();
            let listed = volume.listing("app-dev");
            let err = volume.compact().unwrap_err();
            assert!(
                err.message().contains("behind a symlink"),
                "{folder}: {err}"
            );
            assert!(!err.message().contains("away"), "{err}");
            assert_eq!(volume.listing("app-dev"), listed, "{folder}");
        }

        let mut volume = Volume::new();
        let target = volume.pin("app-dev", "outside");
        let link = volume.raft("app-dev").join(SEGMENT);
        symlink(&target, &link).unwrap();
        let listed = volume.listing("app-dev");
        let err = volume.compact().unwrap_err();
        assert!(err.message().contains("it is a symlink"), "{err}");
        assert!(!err.message().contains("outside"), "{err}");
        assert_eq!(volume.listing("app-dev"), listed);
    }

    /// A node without an Incus has nothing to compact; one whose Incus keeps its database elsewhere fails the take.
    #[test]
    fn a_compaction_skips_a_node_without_incus_but_not_one_without_its_database() {
        let mut volume = Volume::new();
        volume.pin("app-prod", SEGMENT);
        let incus = volume
            .dir
            .path()
            .join(format!("{INNER_CONTAINERS}/app-dev/rootfs/{GUEST_INCUS}"));
        std::fs::remove_dir_all(incus.join("database")).unwrap();
        let err = volume.compact().unwrap_err();
        assert!(err.message().contains("app-dev: its Raft folder"), "{err}");
        std::fs::remove_dir(&incus).unwrap();
        assert_eq!(volume.compact().unwrap()["rewritten"], 1);
    }

    #[test]
    fn a_failed_copy_keeps_the_segment_and_leaves_no_temporary_file() {
        use std::os::unix::fs::MetadataExt;
        let mut volume = Volume::new();
        let segment = volume.pin("app-dev", SEGMENT);
        let inode = segment.metadata().unwrap().ino();
        let content = std::fs::read(&segment).unwrap();
        let listed = volume.listing("app-dev");
        let real = volume.backing();

        // The extents of the copy cannot be read, or are no smaller.
        for (copy, why) in [
            (Err(Errno::IO), "Input/output error"),
            (Ok(EXTENT), "not compact"),
        ] {
            let backing = |file: BorrowedFd<'_>, at: u64| {
                if at == inode {
                    real(file, at)
                } else {
                    copy.map_err(Into::into)
                }
            };
            let err = volume.compact_with(&backing).unwrap_err();
            assert!(err.message().contains(why), "{err}");
            assert!(
                err.message()
                    .contains(&format!("app-dev: segment {SEGMENT}"))
            );
            assert_eq!(volume.listing("app-dev"), listed);
            assert_eq!(std::fs::read(&segment).unwrap(), content);
        }

        // Only a part can be copied: the segment loses its end after its size was read.
        let cut = |file: BorrowedFd<'_>, at: u64| {
            let bytes = real(file, at);
            File::options()
                .write(true)
                .open(&segment)
                .and_then(|f| f.set_len(4096))
                .unwrap();
            bytes
        };
        let err = volume.compact_with(&cut).unwrap_err();
        assert!(err.message().contains("its size changed"), "{err}");
        assert_eq!(volume.listing("app-dev"), listed);
    }

    /// Two records of one truncated 8 MiB extent, a rewritten block, a hole and inline data, as the kernel answers them.
    #[test]
    fn extent_records_count_each_whole_extent_once() {
        let mut found = Vec::new();
        for (offset, kind, address, bytes) in [
            (0_u64, 1_u8, 1 << 30, EXTENT),
            (4096, 1, 1 << 31, 4096),
            (8192, 2, 1 << 30, EXTENT),
            (16384, 1, 0, 0),
        ] {
            for number in [7_u64, 257, offset] {
                found.extend(number.to_ne_bytes());
            }
            found.extend(EXTENT_DATA.to_ne_bytes());
            found.extend(53_u32.to_ne_bytes());
            let mut item = vec![0; 53];
            item[20] = kind;
            item[21..29].copy_from_slice(&u64::to_le_bytes(address));
            item[29..37].copy_from_slice(&bytes.to_le_bytes());
            found.extend(item);
        }
        let mut extents = BTreeMap::new();
        assert_eq!(file_extents(&found, 4, &mut extents), Some(16384));
        assert_eq!(extents.values().sum::<u64>(), EXTENT + 4096);
        assert_eq!(file_extents(&found[..100], 2, &mut extents), None);

        // Inline data is shorter than an extent's record.
        found.truncate(32 + 21 + 5);
        found[28..32].copy_from_slice(&26_u32.to_ne_bytes());
        found[32 + 20] = 0;
        let mut none = BTreeMap::new();
        assert_eq!(file_extents(&found, 1, &mut none), Some(0));
        assert!(none.is_empty());
    }

    /// The real extents: a segment preallocated and truncated as cowsql does holds 8 MiB until it is rewritten.
    #[test]
    #[ignore = "requires ORBIT_TEST_BTRFS_DIR, a folder on Btrfs, and root outside any user namespace"]
    fn a_compaction_shrinks_real_btrfs_extents_once() {
        use std::os::unix::fs::{FileExt, MetadataExt, PermissionsExt, chown};
        let parent = std::env::var_os("ORBIT_TEST_BTRFS_DIR").expect("set ORBIT_TEST_BTRFS_DIR");
        let mut volume = Volume::under(Path::new(&parent));
        let allocated = |path: &Path| {
            let file = File::open(path).unwrap();
            backing_bytes(file.as_fd(), file.metadata().unwrap().ino()).unwrap()
        };
        let content = vec![7; 153_008];
        let mut paths = Vec::new();
        for (guest, name) in [
            ("app-dev", SEGMENT),
            ("app-dev", "open-1"),
            ("app-prod", NEXT),
        ] {
            let path = volume.raft(guest).join(name);
            let file = File::create(&path).unwrap();
            rustix::fs::fallocate(&file, rustix::fs::FallocateFlags::empty(), 0, EXTENT).unwrap();
            for (i, part) in content.chunks(4096).enumerate() {
                file.write_all_at(part, i as u64 * 4096).unwrap();
                file.sync_data().unwrap();
            }
            file.set_len(content.len() as u64).unwrap();
            chown(&path, Some(1_000_000), Some(1_000_001)).unwrap();
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
            file.sync_all().unwrap();
            assert_eq!(allocated(&path), EXTENT);
            assert_eq!(path.metadata().unwrap().blocks() * 512, 155_648);
            paths.push(path);
        }
        let root = volume.dir.path().to_owned();
        let mut compact = || compact_segments(&mut volume, &orbit_fleet(), &root).unwrap();
        let freed = 2 * (EXTENT - 155_648);
        assert_eq!(compact(), json!({"rewritten": 2, "freed_bytes": freed}));
        assert_eq!(compact(), json!({"rewritten": 0, "freed_bytes": 0}));
        for (path, bytes) in paths.iter().zip([155_648, EXTENT, 155_648]) {
            assert_eq!(allocated(path), bytes);
            assert_eq!(std::fs::read(path).unwrap(), content);
            let meta = path.metadata().unwrap();
            assert_eq!(
                (meta.uid(), meta.gid(), meta.mode() & 0o7777),
                (1_000_000, 1_000_001, 0o600)
            );
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_trim_keeps_only_the_runtime_binaries_and_cargos_locks() {
        use std::os::unix::fs::{MetadataExt, symlink};

        let hub = Binary::Hub.names();
        let former = format!("release/{}", hub.former.unwrap());
        let mut disk = Disk::with(&[
            "CACHEDIR.TAG",
            ".rustc_info.json",
            "release/.cargo-lock",
            "release/.cargo-build-lock",
            "release/.cargo-artifact-lock",
            "release/orbit-hub",
            "release/orbit-hub.d",
            "release/orbit-bus",
            "release/orbit-bus.d",
            "release/orbit-bus.service",
            "release/.orbit-hub.published",
            "release/liborbit_agent.rlib",
            "release/build/serde/0a/out/libserde.rlib",
            "release/build/orbit-agent/0b/out/orbit-agent",
            "release/examples/orbit-hub",
            "debug/.cargo-lock",
            "debug/deps/orbit-agent",
            "tests/trybuild/debug/.cargo-lock",
            "tests/trybuild/debug/deps/case",
            "doc/index.html",
        ]);
        std::fs::hard_link(disk.at("release/orbit-hub"), disk.at(&former)).unwrap();
        // Cargo's own output is a hard link of the binary it puts in the profile's folder.
        std::fs::hard_link(
            disk.at("release/build/orbit-agent/0b/out/orbit-agent"),
            disk.at("release/orbit-agent"),
        )
        .unwrap();
        let outside = [
            "srv/orbit-runtime/id/bin/orbit-hub",
            "srv/orbit-agent/id/bin/orbit-agent",
            "home/agent/.cargo/registry/crate",
            "home/agent/.rustup/toolchains/rustc",
        ]
        .map(|path| disk.0.path().join(path));
        for path in &outside {
            disk.write(path, "stays");
        }
        symlink(
            disk.0.path().join("srv/orbit-runtime"),
            disk.at("release/build/link"),
        )
        .unwrap();
        let before = disk.tree();
        let digests = release_digests(&mut disk, true).unwrap();

        let out = trim(&mut disk).unwrap();
        assert_eq!(out["state"], "trimmed");
        assert!(out["freed_bytes"].is_u64(), "{out}");
        let after = disk.tree();
        assert_eq!(after.keys().map(String::as_str).collect::<Vec<_>>(), {
            let mut kept = vec![
                "debug",
                "debug/.cargo-lock",
                "release",
                "release/.cargo-artifact-lock",
                "release/.cargo-build-lock",
                "release/.cargo-lock",
                "release/orbit-agent",
                "release/orbit-bus",
                "release/orbit-bus.service",
                &former,
                "release/orbit-hub",
                "tests",
                "tests/trybuild",
                "tests/trybuild/debug",
                "tests/trybuild/debug/.cargo-lock",
            ];
            kept.sort_unstable();
            kept
        });
        assert!(after.iter().all(|(path, inode)| before[path] == *inode));
        assert_eq!(after["release/orbit-hub"], after[&former]);
        let links = std::fs::metadata(disk.at("release/orbit-hub")).unwrap();
        assert_eq!(links.nlink(), 2);
        assert_eq!(release_digests(&mut disk, true), Some(digests));
        for path in &outside {
            assert_eq!(std::fs::read_to_string(path).unwrap(), "stays");
        }

        let again = json!({"state": "trimmed", "freed_bytes": 0});
        assert_eq!(trim(&mut disk).unwrap(), again);
        assert_eq!(disk.tree(), after);
        let mut unbuilt = Disk(tempfile::tempdir().unwrap());
        assert_eq!(trim(&mut unbuilt).unwrap(), again);
    }

    /// The trim runs in its own process while this one holds a lock, as a build does.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_trim_deletes_nothing_while_a_build_holds_any_lock() {
        // A synthetic credential as a folder's name reaches no answer.
        let secret = format!("ghp_{}", "A1b2C3d4".repeat(5));
        let named = format!("{secret}/.cargo-lock");
        let files = [
            "release/.cargo-lock",
            "release/orbit-hub",
            "release/build/serde/libserde.rlib",
            "debug/.cargo-lock",
            "debug/.cargo-build-lock",
            "debug/.cargo-artifact-lock",
            "fast-profile/.cargo-lock",
            "x86_64-unknown-linux-gnu/release/.cargo-lock",
            &named,
        ];
        let locks: Vec<&str> = files
            .iter()
            .copied()
            .filter(|f| f.ends_with("-lock"))
            .collect();
        let mut disk = Disk::with(&files);
        let before = disk.tree();
        for path in locks {
            let lock = std::fs::File::open(disk.at(path)).unwrap();
            lock.lock().unwrap();
            let out = trim(&mut disk).unwrap();
            assert_eq!(out["state"], "skipped", "{path}: {out}");
            assert!(!out.to_string().contains(&secret), "{out}");
            if path != named {
                assert_eq!(out["held"], path);
            }
            assert_eq!(disk.tree(), before, "{path}");
            lock.unlock().unwrap();
        }
        assert_eq!(trim(&mut disk).unwrap()["state"], "trimmed");
        let after = disk.tree();
        assert!(!after.contains_key("release/build"));
        for (path, inode) in before.iter().filter(|(path, _)| path.ends_with("-lock")) {
            assert_eq!(after.get(path), Some(inode), "{path}");
        }
    }

    /// The real `dev/cargo.sh` runs a build that takes no lock in the target, with its slots in each default folder and
    /// in one only its own environment names.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_trim_deletes_nothing_while_the_wrapper_holds_the_checkout_lock_anywhere() {
        use std::io::{BufRead, BufReader};
        use std::os::unix::fs::{MetadataExt, PermissionsExt};
        use std::process::{Command, Stdio};

        for slots in CARGO_SLOTS.into_iter().chain(["/opt/configured/slots"]) {
            let mut disk = Disk::with(&[
                "release/.cargo-lock",
                "release/orbit-hub",
                "release/build/serde/libserde.rlib",
                "debug/.cargo-build-lock",
            ]);
            let root = disk.0.path().to_owned();
            // The stand-in cargo builds until its input closes. Without getent the caller's own cargo stays off PATH.
            for (name, script) in [
                ("getent", "exit 2"),
                ("cargo", "echo building; read -r _ || true"),
            ] {
                let path = root.join("bin").join(name);
                disk.write(&path, &format!("#!/bin/sh\n{script}\n"));
                std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
            }
            let slots = root.join(&slots[1..]);
            let path = std::env::var("PATH").unwrap();
            let mut build = Command::new("bash")
                .arg(concat!(env!("CARGO_MANIFEST_DIR"), "/../../dev/cargo.sh"))
                .arg("build")
                .current_dir(root.join("srv/workspace"))
                .env("PATH", format!("{}:{path}", root.join("bin").display()))
                .env("HOME", root.join("home/agent"))
                .env("MIG_REAL_HOME", root.join("home/agent"))
                .env("MIG_SLOT_DIR", &slots)
                .env("MIG_CARGO_WORKSPACE_ROOT", root.join("srv/workspace"))
                .env("MIG_CARGO_MIN_DISK_GB", "0")
                .env("RUSTC_WRAPPER", "none")
                .env_remove("CARGO_TARGET_DIR")
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .spawn()
                .unwrap();
            let mut line = String::new();
            BufReader::new(build.stdout.take().unwrap())
                .read_line(&mut line)
                .unwrap();
            assert_eq!(line, "building\n");
            let locks = || -> Vec<(std::path::PathBuf, u64)> {
                std::fs::read_dir(&slots)
                    .unwrap()
                    .map(|entry| entry.unwrap().path())
                    .filter(|path| path.extension().is_some_and(|e| e == "lock"))
                    .map(|path| (path.clone(), std::fs::metadata(&path).unwrap().ino()))
                    .collect()
            };
            let (before, lock) = (disk.tree(), locks());
            assert_eq!(lock.len(), 1, "{lock:?}");

            let skipped = json!({"state": "skipped", "held": "dev/cargo.sh"});
            assert_eq!(trim(&mut disk).unwrap(), skipped, "{}", slots.display());
            assert_eq!(disk.tree(), before);
            assert_eq!(locks(), lock);

            drop(build.stdin.take());
            assert!(build.wait().unwrap().success());
            assert_eq!(trim(&mut disk).unwrap()["state"], "trimmed");
            let after = disk.tree();
            assert!(!after.contains_key("release/build"));
            for path in ["release/.cargo-lock", "debug/.cargo-build-lock"] {
                assert_eq!(after.get(path), before.get(path), "{path}");
            }
            assert_eq!(locks(), lock);
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_trim_refuses_links_without_following_them_and_names_no_path() {
        use std::os::unix::fs::symlink;

        for (link, label) in [("", "target"), ("release", "target/release")] {
            let mut disk = Disk::with(&["debug/deps/a"]);
            let elsewhere = disk.0.path().join("elsewhere");
            disk.write(&elsewhere.join("build/a"), "stays");
            let path = disk.0.path().join("srv/workspace/target");
            let path = if link.is_empty() {
                std::fs::remove_dir_all(&path).unwrap();
                path
            } else {
                path.join(link)
            };
            symlink(&elsewhere, &path).unwrap();
            let err = trim(&mut disk).unwrap_err();
            assert!(
                err.message().ends_with(&format!(": {label} is a symlink")),
                "{err}"
            );
            assert!(elsewhere.join("build/a").exists());
            assert!(path.is_symlink());
            assert_eq!(disk.at("debug/deps/a").exists(), !link.is_empty());
        }

        let secret = format!("ghp_{}", "A1b2C3d4".repeat(5));
        let mut disk = Disk::with(&["release/build/a", &format!("{secret}/a")]);
        symlink("a", disk.at(&format!("{secret}/.cargo-lock"))).unwrap();
        let before = disk.tree();
        let err = trim(&mut disk).unwrap_err();
        assert!(err.message().contains("symbolic links"), "{err}");
        assert!(!err.message().contains(&secret), "{err}");
        assert_eq!(disk.tree(), before);
    }

    #[test]
    fn guest_identity_accepts_one_layout_and_never_combines_probes() {
        let digest = "a".repeat(64);
        let common = format!(
            "runtime_id current\ncurrent_nats-server {digest}\nrunning_nats-server {digest}\nagent {digest}\n"
        );
        let probe = |unit: &str| {
            format!("current_{unit} {digest}\nrunning_{unit} {digest}\nstate_{unit} active\n")
        };
        let former = probe("orbit-gateway");
        let hub = probe("orbit-hub");
        for unit in [&former, &hub] {
            let id = Identity::parse(&format!("{common}{unit}"));
            assert!(id.consistent());
            assert_eq!(id.state_hub, "active");
        }
        let conflict = Identity::parse(&format!("{common}{former}{hub}"));
        assert!(!conflict.consistent());
        assert!(!conflict.starting());
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn guest_probe_refuses_two_installed_or_active_hubs_before_publish() {
        use std::{fs, os::unix::fs::symlink, process::Command};

        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        fs::create_dir(root.join("bin")).unwrap();
        symlink(".", root.join("current")).unwrap();
        fs::write(root.join("bin/nats-server"), "nats").unwrap();
        fs::write(root.join("agent"), "agent").unwrap();
        // As `/proc/<pid>/exe`, a unit's executable is a link to the binary it runs: the read of its main PID makes it.
        fs::create_dir(root.join("exe")).unwrap();
        let script = format!(
            r#"
systemctl() {{
  case "$1:$4:$5" in
    is-system-running:*) echo running ;;
    *:MainPID:*) ln -sfn "../bin/${{5%.service}}" "exe/${{5%.service}}"; echo 42 ;;
    *:ActiveState:*) case "$5" in nats-server.service|"$active.service") echo active ;; *) echo inactive ;; esac ;;
    *:LoadState:*) echo not-found ;;
  esac
}}
{}
"#,
            IDENTITY
                .replace("/opt/orbit-runtime/current", "current")
                .replace("/opt/orbit-agent/current/bin/orbit-agent", "agent")
                .replace("/proc/$pid/exe", "exe/$u")
        );
        let probe = |active| {
            let out = Command::new("sh")
                .current_dir(root)
                .env("active", active)
                .args(["-c", &script])
                .output()
                .unwrap();
            assert!(out.status.success());
            Identity::parse(&String::from_utf8(out.stdout).unwrap())
        };
        for unit in ["orbit-gateway", "orbit-hub"] {
            let file = root.join("bin").join(unit);
            fs::write(&file, "gateway").unwrap();
            assert!(probe(unit).consistent());
            fs::remove_file(file).unwrap();
        }
        fs::write(root.join("bin/orbit-hub"), "hub").unwrap();
        assert!(probe("orbit-gateway").conflicting_hubs);
        fs::write(root.join("bin/orbit-gateway"), "gateway").unwrap();
        let id = probe("orbit-hub");
        assert!(id.conflicting_hubs);
        let mut sh = Container::default();
        assert!(
            ensure(
                &mut sh,
                &Budget(Instant::now() + Duration::from_secs(60)),
                COMMIT,
                Found {
                    version: None,
                    identity: &id,
                    record: None,
                    pending: None,
                    nodes: &[],
                },
                Origin::local(),
                "/stage",
                "/pending",
            )
            .is_err()
        );
        assert!(sh.builds.is_empty() && sh.pushed_tools.is_empty());
    }

    #[test]
    fn only_a_planner_declaring_release_only_support_receives_the_flag() {
        for (declaration, expected) in [
            ("", format!("{COMMIT}\n")),
            (
                r#"RELEASES_ONLY_FLAG = "--releases-only""#,
                format!("{COMMIT} --releases-only\n"),
            ),
        ] {
            let source = format!("{declaration}\nimport sys\nprint(*sys.argv[1:])");
            assert_eq!(run_planner(COMMIT, &source, "pass").unwrap(), expected);
        }
    }

    #[test]
    fn only_matching_readable_layouts_allow_a_historical_empty_plan() {
        let legacy = "print('releases=[]')";
        let bumped = "PLANNER_LAYOUT_VERSION = 1\nprint('releases=[]')";
        for (base, target) in [(legacy, "PLANNER_LAYOUT_VERSION = 0"), (bumped, bumped)] {
            assert_eq!(run_planner(COMMIT, base, target).unwrap(), "releases=[]\n");
        }
        for (base, target) in [
            (legacy, bumped),
            (bumped, legacy),
            (legacy, ""),
            (legacy, "PLANNER_LAYOUT_VERSION = True"),
            (legacy, "from surfaces import PLANNER_LAYOUT_VERSION"),
            (legacy, "from os import X_OK as PLANNER_LAYOUT_VERSION"),
            (
                legacy,
                "PLANNER_LAYOUT_VERSION = 0\nfrom os import X_OK as PLANNER_LAYOUT_VERSION",
            ),
            (
                "from os import X_OK as PLANNER_LAYOUT_VERSION\nprint('releases=[]')",
                legacy,
            ),
            ("PLANNER_LAYOUT_VERSION = '0'\nprint('releases=[]')", legacy),
        ] {
            let error = run_planner(COMMIT, base, target).unwrap_err();
            assert!(error.contains("incompatible or unreadable"), "{error}");
        }
    }

    struct Builds {
        fail_hub: bool,
        batches: usize,
    }

    impl Releases for Builds {
        fn has(&mut self, _: Binary, _: &str) -> Result<bool, String> {
            Ok(true)
        }

        fn fetch(&mut self, _: Binary, _: &str) -> Result<Fetched, String> {
            panic!("expected a batch")
        }

        fn fetch_many(&mut self, requests: &[(Binary, &str)]) -> Vec<Result<Fetched, String>> {
            self.batches += 1;
            assert_eq!(requests, Binary::ALL.map(|b| (b, COMMIT)));
            requests
                .iter()
                .map(|&(binary, from)| {
                    if self.fail_hub && binary == Binary::Hub {
                        return Err("bad checksum".into());
                    }
                    Ok(Fetched {
                        name: binary.asset(from),
                        path: binary.asset(from).into(),
                        sha256: "b".repeat(64),
                    })
                })
                .collect()
        }
    }

    #[derive(Default)]
    struct Container {
        /// The checkout's crate folders and their manifests. No probe is expected unless the test supplies them.
        manifests: Option<&'static [(&'static str, &'static str)]>,
        /// The checkout has the message bus.
        bus: bool,
        /// `(from, to)` of every second name given in `target/release`.
        shared: Vec<(String, String)>,
        pushed: Vec<String>,
        pushed_tools: Vec<String>,
        checked: Vec<(String, String)>,
        installed: Vec<String>,
        removed: Vec<String>,
        builds: Vec<String>,
        /// The commands that put the message bus's unit beside its binary.
        units: Vec<String>,
        /// The first-parent chain `git rev-list` lists; just [`COMMIT`] when empty.
        chain: Vec<&'static str>,
        planner_error: &'static str,
        planned: Vec<String>,
        /// A probe (part of one of its arguments) that Incus does not run to its end.
        unrun: Option<&'static str>,
    }

    impl Inside for Container {
        fn guests(&mut self, _: &[&str]) -> Result<Vec<Option<String>>, String> {
            unreachable!()
        }
        fn set_running(&mut self, _: &str, _: bool) -> Result<(), String> {
            unreachable!()
        }
        fn in_guest(&mut self, _: &str, _: u64, _: &[&str]) -> Result<String, String> {
            unreachable!()
        }
        fn pause(&mut self, _: Duration) {
            unreachable!()
        }

        fn push(&mut self, _: &std::path::Path, path: &str) -> Result<(), String> {
            self.pushed.push(path.into());
            Ok(())
        }

        fn push_tool(&mut self, path: &str, _: &[u8]) -> Result<(), String> {
            self.pushed_tools.push(path.into());
            Ok(())
        }

        fn outer(&mut self, _: u64, args: &[&str]) -> Result<String, String> {
            if let Some(probe) = self.unrun
                && args.iter().any(|arg| arg.contains(probe))
            {
                return Err(format!("{} timed out after 30 s", args[0]));
            }
            match args {
                ["bash", .., "reserve"] => {
                    return Ok(r#"{"runtime_id": null, "agent_id": null}"#.into());
                }
                ["uname", "-m"] => return Ok(ARCH.into()),
                ["su", .., cmd] if cmd.contains(&format!("test -f {BUS_UNIT}")) => {
                    return Ok(if self.bus { "bus\n" } else { "none\n" }.into());
                }
                ["su", .., cmd] if cmd.contains("git rev-parse HEAD") => {
                    return Ok("clean\n".into());
                }
                ["sha256sum", "--", paths @ ..] => {
                    return Ok(paths
                        .iter()
                        .map(|path| format!("{}  {path}\n", "b".repeat(64)))
                        .collect());
                }
                ["su", .., cmd] if cmd.contains("git rev-list") => {
                    return Ok(if self.chain.is_empty() {
                        COMMIT.into()
                    } else {
                        self.chain.join("\n")
                    });
                }
                ["su", .., cmd] if cmd.contains("runpy") => {
                    let base = self
                        .chain
                        .iter()
                        .find(|c| cmd.ends_with(&planner_command(c)))
                        .expect("the planner is a chain commit's own");
                    self.planned.push((*base).to_owned());
                    return Err(self.planner_error.into());
                }
                ["su", .., cmd] if cmd.contains("cargo build") => self.builds.push(cmd.to_string()),
                ["su", .., cmd] if cmd.contains("install -m 0644") => {
                    self.units.push(cmd.to_string());
                }
                ["su", "-", "agent", "-c", cmd] if cmd.contains("Cargo.toml") => {
                    let workspace = tempfile::tempdir().unwrap();
                    for (name, manifest) in self.manifests.expect("unexpected manifest probe") {
                        let dir = workspace.path().join("crates").join(name);
                        std::fs::create_dir_all(&dir).unwrap();
                        std::fs::write(dir.join("Cargo.toml"), manifest).unwrap();
                    }
                    let probe = cmd.strip_prefix("cd /srv/workspace && ").unwrap();
                    let output = std::process::Command::new("sh")
                        .current_dir(workspace.path())
                        .args(["-c", probe])
                        .output()
                        .unwrap();
                    assert!(output.status.success());
                    return Ok(String::from_utf8(output.stdout).unwrap());
                }
                [
                    "sh",
                    "-c",
                    CHECK_HUB | CHECK_AGENT | CHECK_BUS,
                    "sh",
                    path,
                    _,
                    _,
                    RELEASE,
                    name,
                ] => {
                    self.checked.push((path.to_string(), name.to_string()));
                }
                ["rm", "-rf", "--", paths @ ..] => {
                    self.removed.extend(paths.iter().map(|p| p.to_string()));
                }
                ["mv", .., source, dest] => {
                    let name = dest.strip_prefix(&format!("{RELEASE}/")).unwrap();
                    assert_eq!(*source, format!("{RELEASE}/.{name}.published"));
                    self.installed.push(dest.to_string());
                }
                ["ln", "-f", "-T", "--", from, to] => {
                    let name = |path: &str| {
                        path.strip_prefix(&format!("{RELEASE}/"))
                            .unwrap()
                            .to_owned()
                    };
                    self.shared.push((name(from), name(to)));
                }
                _ => {}
            }
            Ok(String::new())
        }
    }

    #[test]
    fn local_build_requires_exactly_one_hub_or_hub_manifest() {
        const HUB: &str = "[package]\nname = \"orbit-hub\"\n\n[[bin]]\nname = \"orbit-hub\"\n";
        const FORMER: &str =
            "[package]\nname = \"orbit-hub\"\n\n[[bin]]\nname = \"orbit-gateway\"\n";
        for (manifests, expected) in [
            (
                &[("gateway", "")] as &[_],
                Ok(("orbit-gateway", "orbit-gateway", "orbit-hub")),
            ),
            (
                &[("hub", HUB)],
                Ok(("orbit-hub", "orbit-hub", "orbit-gateway")),
            ),
            // A commit between the crate move and the binary's rename.
            (
                &[("hub", FORMER)],
                Ok(("orbit-hub", "orbit-gateway", "orbit-hub")),
            ),
            (
                &[("gateway", ""), ("hub", FORMER)],
                Err("both crates/gateway/Cargo.toml and crates/hub/Cargo.toml exist"),
            ),
            (
                &[],
                Err("neither crates/gateway/Cargo.toml nor crates/hub/Cargo.toml exists"),
            ),
        ] {
            let mut sh = Container {
                manifests: Some(manifests),
                ..Container::default()
            };
            let result = ensure(
                &mut sh,
                &Budget(Instant::now() + Duration::from_secs(600)),
                COMMIT,
                Found {
                    version: None,
                    identity: &Identity::default(),
                    record: None,
                    pending: None,
                    nodes: &[],
                },
                Origin::local(),
                "/stage",
                "/pending",
            );
            match expected {
                Ok((package, built, shared)) => {
                    result.unwrap();
                    assert_eq!(sh.shared, [(built.to_owned(), shared.to_owned())]);
                    assert_eq!(
                        sh.builds,
                        [format!(
                            "cd {WORKSPACE} && nice -n 10 cargo build --locked --release -p {package} -p orbit-agent"
                        )]
                    );
                }
                Err(reason) => {
                    let err = result.unwrap_err();
                    assert_eq!(err.code(), super::super::UNHEALTHY);
                    assert_eq!(
                        err.message(),
                        format!("instance.nested_fleet_unhealthy: build: {reason}")
                    );
                    assert!(sh.builds.is_empty(), "{manifests:?}");
                }
            }
        }
    }

    #[test]
    fn fleet_names_can_diverge_from_cargo_through_installation() {
        let names = published::DIVERGENT;
        assert_eq!(
            build_command(&[names]),
            format!("cd {WORKSPACE} && nice -n 10 cargo build --locked --release -p build-package")
        );
        let former = runtime_releases(r#"releases=["former-file"]"#, &[names]).unwrap();
        assert!(names.changed_in(&former));
        let plan = r#"releases=["build-package","planner-token","installed-bin","published-file"]"#;
        let changed = runtime_releases(plan, &[names]).unwrap();
        assert_eq!(changed, ["planner-token"]);
        assert!(names.changed_in(&changed));

        let asset = format!("published-file-{COMMIT}-linux-x86_64");
        let fetched = Fetched {
            name: asset.clone(),
            path: asset.clone().into(),
            sha256: "b".repeat(64),
        };
        let mut sh = Container::default();
        install_check(&mut sh, fetched, names, COMMIT, "/stage").unwrap();
        install(&mut sh, names).unwrap();
        assert_eq!(sh.pushed, [format!("/stage/{asset}")]);
        assert_eq!(
            sh.checked,
            [(format!("/stage/{asset}"), "installed-bin".into())]
        );
        assert_eq!(sh.installed, [format!("{RELEASE}/installed-bin")]);
    }

    /// [`CHECK_HUB`] for real over `staged`, with only the calls that need root or an `agent` user replaced: whether it
    /// passed, what it said, and whether the checked binary waits in `release`.
    fn check_hub(dir: &std::path::Path, staged: &std::path::Path) -> (bool, String, bool) {
        check_staged_file(dir, staged, CHECK_HUB, "orbit-hub")
    }

    fn check_staged_file(
        dir: &std::path::Path,
        staged: &std::path::Path,
        script: &str,
        executable: &str,
    ) -> (bool, String, bool) {
        use std::os::unix::fs::PermissionsExt as _;
        let stubs = dir.join("stubs");
        if !stubs.exists() {
            std::fs::create_dir(&stubs).unwrap();
            for (name, body) in [
                ("runuser", r#"shift 3; exec "$@""#),
                ("id", "echo agent"),
                ("install", r#"shift 6; cp -p "$1" "$2""#),
            ] {
                let path = stubs.join(name);
                std::fs::write(&path, format!("#!/bin/sh\n{body}\n")).unwrap();
                std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
            }
        }
        let release = dir.join("release");
        let published = release.join(format!(".{executable}.published"));
        let _ = std::fs::remove_file(&published);
        let digest = format!("{:x}", {
            use sha2::Digest as _;
            sha2::Sha256::digest(std::fs::read(staged).unwrap())
        });
        let out = std::process::Command::new("sh")
            .env(
                "PATH",
                format!("{}:{}", stubs.display(), std::env::var("PATH").unwrap()),
            )
            .args(["-c", script, "sh"])
            .arg(staged)
            .args([&digest, COMMIT])
            .arg(&release)
            .arg(executable)
            .output()
            .unwrap();
        (
            out.status.success(),
            String::from_utf8_lossy(&out.stderr).into_owned(),
            published.exists(),
        )
    }

    /// An executable that answers `--version` with `version`.
    fn hub_binary(path: &std::path::Path, version: &str) {
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::write(path, format!("#!/bin/sh\necho {version}\n")).unwrap();
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
    }

    /// The bare executable published before the archive.
    #[test]
    fn a_staged_hub_may_name_itself_hub_or_hub_at_its_commit() {
        let dir = tempfile::tempdir().unwrap();
        let staged = dir.path().join(format!("orbit-hub-{COMMIT}-linux-x86_64"));
        for (version, accepted) in [
            (format!("orbit-hub {COMMIT}"), true),
            (format!("orbit-gateway {COMMIT}"), true),
            (format!("orbit-agent {COMMIT}"), false),
            (format!("orbit-hub {OLD}"), false),
            (format!("orbit-hub {COMMIT} dirty"), false),
        ] {
            hub_binary(&staged, &version);
            let (passed, said, waits) = check_hub(dir.path(), &staged);
            assert_eq!(passed, accepted, "{version}: {said}");
            assert_eq!(waits, accepted, "{version}");
        }
    }

    /// The message bus's bare executable names itself by its commit, and is not one of the others.
    #[test]
    fn a_staged_bus_names_itself_at_its_commit() {
        let dir = tempfile::tempdir().unwrap();
        let staged = dir.path().join(format!("orbit-bus-{COMMIT}-linux-x86_64"));
        for (version, accepted) in [
            (format!("orbit-bus {COMMIT}"), true),
            (format!("orbit-bus {OLD}"), false),
            (format!("orbit-hub {COMMIT}"), false),
            (format!("orbit-bus {COMMIT} dirty"), false),
        ] {
            hub_binary(&staged, &version);
            let (passed, said, waits) =
                check_staged_file(dir.path(), &staged, CHECK_BUS, "orbit-bus");
            assert_eq!((passed, waits), (accepted, accepted), "{version}: {said}");
        }
    }

    /// The Hub's archive: exactly one regular file `orbit-hub`, which then passes the same check as the bare executable.
    #[test]
    fn a_staged_hub_archive_is_unpacked_only_as_one_regular_orbit_hub() {
        use std::os::unix::fs::symlink;
        let dir = tempfile::tempdir().unwrap();
        let staged = dir
            .path()
            .join(format!("orbit-hub-{COMMIT}-linux-x86_64.tar.gz"));
        let good = format!("orbit-hub {COMMIT}");
        type Fill = fn(&std::path::Path, &str);
        // What is packed, how, under which member names, the `--version` it answers, and why the check refuses it.
        type Case<'a> = (&'a str, Fill, &'a [&'a str], &'a str, Option<&'a str>);
        let cases: [Case<'_>; 6] = [
            (
                "the archive",
                |d, v| hub_binary(&d.join("orbit-hub"), v),
                &["orbit-hub"],
                &good,
                None,
            ),
            (
                "an extra member",
                |d, v| {
                    hub_binary(&d.join("orbit-hub"), v);
                    std::fs::write(d.join("extra"), "x").unwrap();
                },
                &["orbit-hub", "extra"],
                &good,
                Some("holds more or other than orbit-hub"),
            ),
            (
                "another name",
                |d, v| hub_binary(&d.join("orbit-agent"), v),
                &["orbit-agent"],
                &good,
                Some("holds more or other than orbit-hub"),
            ),
            (
                "a path to it",
                |d, v| hub_binary(&d.join("orbit-hub"), v),
                &["./orbit-hub"],
                &good,
                Some("holds more or other than orbit-hub"),
            ),
            (
                "a symlink",
                |d, _| symlink("/bin/sh", d.join("orbit-hub")).unwrap(),
                &["orbit-hub"],
                &good,
                Some("is not a regular file"),
            ),
            (
                "another commit's Hub",
                |d, v| hub_binary(&d.join("orbit-hub"), v),
                &["orbit-hub"],
                "orbit-hub cccccccccccccccccccccccccccccccccccccccc",
                Some("it names itself"),
            ),
        ];
        for (what, fill, members, version, refused) in cases {
            let content = tempfile::tempdir().unwrap();
            fill(content.path(), version);
            let packed = std::process::Command::new("tar")
                .arg("-czf")
                .arg(&staged)
                .arg("-C")
                .arg(content.path())
                .args(members)
                .status()
                .unwrap();
            assert!(packed.success(), "{what}");
            let (passed, said, waits) = check_hub(dir.path(), &staged);
            assert_eq!(passed, refused.is_none(), "{what}: {said}");
            assert_eq!(waits, refused.is_none(), "{what}");
            if let Some(why) = refused {
                assert!(said.contains(why), "{what}: {said}");
            }
        }
        // The same bytes under a name that is no archive are a bare executable, which a tarball is not.
        let bare = dir.path().join(format!("orbit-hub-{COMMIT}-linux-x86_64"));
        std::fs::copy(&staged, &bare).unwrap();
        let (passed, said, waits) = check_hub(dir.path(), &bare);
        assert!(!passed && !waits, "{said}");
    }

    /// Both candidates go out in one batch. A chosen pair that does not arrive whole fails the step on any branch: the
    /// other binary is not installed, nothing is built and no publish starts.
    #[test]
    fn batches_both_candidates_and_a_failed_download_fails_without_a_build() {
        for fail_hub in [false, true] {
            let mut releases = Builds {
                fail_hub,
                batches: 0,
            };
            let mut sh = Container {
                bus: true,
                ..Container::default()
            };
            let result = ensure(
                &mut sh,
                &Budget(Instant::now() + Duration::from_secs(600)),
                COMMIT,
                Found {
                    version: None,
                    identity: &Identity::default(),
                    record: None,
                    pending: None,
                    nodes: &[],
                },
                Origin {
                    tools: Default::default(),
                    on_main: Box::new(|_| Ok(true)),
                    releases: Some(&mut releases),
                },
                "/stage",
                "/pending",
            );
            assert_eq!(releases.batches, 1);
            assert!(sh.builds.is_empty());
            let successful = &Binary::ALL[usize::from(fail_hub)..];
            assert_eq!(
                sh.pushed,
                successful
                    .iter()
                    .map(|&b| staged("/stage", &b.asset(COMMIT)))
                    .collect::<Vec<_>>()
            );
            if fail_hub {
                let err = result.unwrap_err();
                assert_eq!(err.code(), super::super::UNHEALTHY);
                assert_eq!(
                    err.message(),
                    format!(
                        "instance.nested_fleet_unhealthy: published: builds-main did not give a verified build (orbit-hub of {COMMIT}: bad checksum); nothing is built in its place"
                    )
                );
                assert!(sh.installed.is_empty() && sh.pushed_tools.is_empty());
                assert_eq!(
                    sh.removed,
                    [
                        "/stage".to_owned(),
                        format!("{RELEASE}/.orbit-hub.published"),
                        format!("{RELEASE}/.orbit-agent.published"),
                        format!("{RELEASE}/.orbit-bus.published"),
                    ],
                    "neither the downloads nor the checked binaries stay"
                );
                continue;
            }
            let runtime = result.unwrap();
            assert_eq!(sh.pushed_tools, [RUNTIME_REFRESH]);
            assert_eq!(
                sh.installed,
                successful
                    .iter()
                    .map(|b| format!("{RELEASE}/{}", b.names().executable))
                    .collect::<Vec<_>>()
            );
            assert_eq!(
                sh.shared,
                [("orbit-hub".to_owned(), "orbit-gateway".to_owned())]
            );
            assert!(matches!(runtime.hub, Built::Published { .. }));
            assert!(matches!(runtime.agent, Built::Published { .. }));
            assert!(matches!(runtime.bus, Some(Built::Published { .. })));
            let staged = format!("install -m 0644 {BUS_UNIT} {RELEASE}/{STAGED_BUS_UNIT}");
            assert!(sh.units.iter().any(|cmd| cmd.ends_with(&staged)));
        }
    }

    /// CI's readiness check (`tools/main_deploy_ready.py`) reads the same cases, and never calls a commit ready that
    /// [`candidate`] refuses here. A pair on a commit whose check is red, half of one and one that was reverted since all
    /// stop the search like any other.
    #[test]
    fn a_deployment_takes_the_newest_whole_pair_or_none_as_readiness_expects() {
        #[derive(serde::Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Case {
            name: String,
            binary: String,
            chain: Vec<String>,
            #[serde(rename = "verified")]
            _verified: Vec<String>,
            changed_since: Vec<String>,
            assets: HashMap<String, HashMap<String, u64>>,
            served: Option<String>,
            covered: bool,
        }

        struct Listed(HashMap<String, published::Asset>);
        impl Releases for Listed {
            fn has(&mut self, binary: Binary, commit: &str) -> Result<bool, String> {
                Ok(published::published_pair(&self.0, binary, commit).is_some())
            }
            fn fetch(&mut self, _: Binary, _: &str) -> Result<Fetched, String> {
                unreachable!()
            }
            fn fetch_many(&mut self, _: &[(Binary, &str)]) -> Vec<Result<Fetched, String>> {
                unreachable!()
            }
        }

        /// Answers only the planner, of each commit in turn.
        struct Planner {
            changed: Vec<String>,
            token: &'static str,
        }
        impl Inside for Planner {
            fn guests(&mut self, _: &[&str]) -> Result<Vec<Option<String>>, String> {
                unreachable!()
            }
            fn set_running(&mut self, _: &str, _: bool) -> Result<(), String> {
                unreachable!()
            }
            fn in_guest(&mut self, _: &str, _: u64, _: &[&str]) -> Result<String, String> {
                unreachable!()
            }
            fn push(&mut self, _: &Path, _: &str) -> Result<(), String> {
                unreachable!()
            }
            fn push_tool(&mut self, _: &str, _: &[u8]) -> Result<(), String> {
                unreachable!()
            }
            fn pause(&mut self, _: Duration) {
                unreachable!()
            }
            fn outer(&mut self, _: u64, args: &[&str]) -> Result<String, String> {
                let command = args.last().unwrap();
                let changed = self.changed.iter().any(|commit| {
                    command.contains(&format!("git show {commit}:tools/ci-plan/plan.py"))
                });
                Ok(if changed {
                    format!("releases=[\"{}\"]\n", self.token)
                } else {
                    "releases=[]\n".into()
                })
            }
        }

        let cases: Vec<Case> =
            serde_json::from_str(include_str!("published_selection.json")).unwrap();
        assert!(cases.len() > 10);
        let sha = |letter: &String| letter.repeat(40);
        for case in cases {
            // `g` for good is no hexadecimal digit.
            let sha = |letter: &String| sha(&letter.replace('g', "9"));
            let binary = Binary::ALL
                .into_iter()
                .find(|b| b.names().asset_stem == case.binary)
                .unwrap();
            let mut assets = HashMap::new();
            for (commit, files) in &case.assets {
                for (suffix, size) in files {
                    let name = format!("{}-{}-{suffix}", case.binary, sha(commit));
                    let asset = json!({"id": 1, "name": name, "state": "uploaded", "size": size});
                    assets.insert(name, serde_json::from_value(asset).unwrap());
                }
            }
            let chain: Vec<String> = case.chain.iter().map(sha).collect();
            let mut planner = Planner {
                changed: case.changed_since.iter().map(sha).collect(),
                token: binary.names().release_token,
            };
            let mut on_main: Box<OnMain<'_>> = Box::new(|_: &str| Ok(true));
            let found = candidate(
                &mut planner,
                &mut Listed(assets),
                &mut *on_main,
                binary,
                &chain[0],
                Some(&chain),
            )
            .ok();
            assert_eq!(found, case.served.as_ref().map(sha), "{}", case.name);
            assert!(!case.covered || found.is_some(), "{}", case.name);
        }
    }

    const OLD: &str = "cccccccccccccccccccccccccccccccccccccccc";

    /// The newest `orbit-hub` pair is the commit's own; the newest `orbit-agent` pair is at [`OLD`].
    struct StaleAgent {
        fetched: Vec<(Binary, String)>,
    }

    impl Releases for StaleAgent {
        fn has(&mut self, binary: Binary, commit: &str) -> Result<bool, String> {
            Ok(match binary {
                Binary::Hub => commit == COMMIT,
                Binary::Agent | Binary::Bus => commit == OLD,
            })
        }

        fn fetch(&mut self, _: Binary, _: &str) -> Result<Fetched, String> {
            panic!("expected a batch")
        }

        fn fetch_many(&mut self, requests: &[(Binary, &str)]) -> Vec<Result<Fetched, String>> {
            requests
                .iter()
                .map(|&(binary, from)| {
                    self.fetched.push((binary, from.to_owned()));
                    Ok(Fetched {
                        name: binary.asset(from),
                        path: binary.asset(from).into(),
                        sha256: "b".repeat(64),
                    })
                })
                .collect()
        }
    }

    const HUB_MANIFEST: &str = "[package]\nname = \"orbit-hub\"\n\n[[bin]]\nname = \"orbit-hub\"\n";

    /// A container that runs the real script over a folder: its two build folders, an Incus that holds only the Hub's
    /// guest, and a synthetic NATS release that `curl` serves. Every other command is only recorded.
    #[cfg(target_os = "linux")]
    struct Script {
        dir: tempfile::TempDir,
        ran: Vec<String>,
        /// The release build has the message bus.
        bus: bool,
    }

    #[cfg(target_os = "linux")]
    impl Script {
        fn with_bus() -> Self {
            let mut script = Self::new();
            script.bus = true;
            let release = script.dir.path().join("release");
            for (file, text) in [
                ("orbit-hub", "bus-config\n"),
                ("orbit-bus", "bus\n"),
                ("orbit-bus.service", "[Service]\n"),
            ] {
                std::fs::write(release.join(file), text).unwrap();
            }
            script
        }

        fn sha256(&self, file: &str) -> String {
            use sha2::{Digest as _, Sha256};
            let bytes = std::fs::read(self.dir.path().join("release").join(file)).unwrap();
            format!("{:x}", Sha256::digest(bytes))
        }

        fn staged_bus(&self) -> BusFiles {
            BusFiles {
                binary: self.sha256("orbit-bus"),
                unit: self.sha256(STAGED_BUS_UNIT),
            }
        }

        fn new() -> Self {
            let dir = tempfile::tempdir().unwrap();
            // A child writes the stubs: no process another test forks can hold one open for writing.
            let setup = r##"set -e
mkdir -p bin rt/cache/ rt/0123456789ab/bin ag/0123456789ab/bin release served/$1
echo 1.0.0 >rt/cache/nats-server-v1.0.0
echo hub >rt/0123456789ab/bin/orbit-hub; echo agent >ag/0123456789ab/bin/orbit-agent
ln -s 0123456789ab rt/current; ln -s 0123456789ab ag/current
echo next >release/orbit-hub; echo next >release/orbit-agent
echo nats >served/$1/nats-server
(cd served && tar -czf $1.tar.gz $1 && sha256sum $1.tar.gz >SHA256SUMS)
printf '#!/bin/sh\ncp "%s/served/${2##*/}" .\n' "$PWD" >bin/curl
printf '#!/bin/sh\n[ "$1" != query ] || echo '\''[{"name": "gateway", "expanded_devices": {}}]'\''\n' >bin/incus
chmod 0755 bin/curl bin/incus"##;
            let archive = format!(
                "nats-server-v{}-linux-amd64",
                orbit_proto::nats::NATS_SERVER_VERSION
            );
            let out = std::process::Command::new("sh")
                .current_dir(dir.path())
                .args(["-c", setup, "sh", &archive])
                .output()
                .unwrap();
            assert!(
                out.status.success(),
                "{}",
                String::from_utf8_lossy(&out.stderr)
            );
            Self {
                dir,
                ran: Vec::new(),
                bus: false,
            }
        }

        fn publish(&mut self) -> Result<Runtime, ActionError> {
            let build = Built::Build {
                commit: COMMIT.into(),
            };
            let budget = Budget(Instant::now() + Duration::from_secs(600));
            let path = self.dir.path().join("pending");
            let pending = Pending {
                commit: COMMIT.into(),
                hub_sha256: self.sha256("orbit-hub"),
                agent_sha256: self.sha256("orbit-agent"),
                hub: build.clone(),
                agent: build.clone(),
                bus: self.bus.then(|| BusRecord {
                    files: self.staged_bus(),
                    built: build,
                }),
                proved: None,
            };
            let tools = Default::default();
            publish(
                self,
                &budget,
                &[],
                path.to_str().unwrap(),
                pending,
                Vec::new(),
                &tools,
            )
        }

        fn pending(&self) -> Option<Pending> {
            let text = std::fs::read_to_string(self.dir.path().join("pending")).ok()?;
            Some(serde_json::from_str(&text).unwrap())
        }
    }

    #[cfg(target_os = "linux")]
    impl Inside for Script {
        fn guests(&mut self, _: &[&str]) -> Result<Vec<Option<String>>, String> {
            unreachable!()
        }
        fn set_running(&mut self, _: &str, _: bool) -> Result<(), String> {
            unreachable!()
        }
        fn in_guest(&mut self, _: &str, _: u64, _: &[&str]) -> Result<String, String> {
            unreachable!()
        }
        fn push(&mut self, _: &Path, _: &str) -> Result<(), String> {
            unreachable!()
        }
        fn push_tool(&mut self, _: &str, _: &[u8]) -> Result<(), String> {
            Ok(())
        }
        fn pause(&mut self, _: Duration) {
            unreachable!()
        }
        fn outer(&mut self, _: u64, args: &[&str]) -> Result<String, String> {
            let root = self.dir.path().to_str().unwrap();
            let mut args: Vec<String> = args.iter().map(|a| (*a).to_owned()).collect();
            match (args[0].as_str(), args.last().unwrap().as_str()) {
                ("bash", mode) => {
                    self.ran.push(mode.to_owned());
                    for (name, folder) in [
                        ("RT", "rt"),
                        ("AG", "ag"),
                        ("SRC", "release"),
                        ("RECORD", "record"),
                        ("PENDING", "pending"),
                        ("CANDIDATE", "candidate"),
                        ("BUS_UNIT", "orbit-bus.service"),
                        ("LOCK", "lock"),
                    ] {
                        let line = args[2]
                            .lines()
                            .find(|l| l.starts_with(&format!("{name}=")))
                            .unwrap()
                            .to_owned();
                        args[2] = args[2].replacen(&line, &format!("{name}={root}/{folder}"), 1);
                    }
                    let head = "$(git -C /srv/workspace -c safe.directory='*' rev-parse HEAD 2>/dev/null || echo unknown)";
                    assert!(args[2].contains(head));
                    args[2] = args[2].replacen(head, COMMIT, 1);
                }
                ("sh", _) if args[2] == super::super::PERSIST => {}
                _ => {
                    self.ran.push(args.join(" "));
                    return Ok(String::new());
                }
            }
            let path = std::env::var("PATH").unwrap();
            let out = std::process::Command::new(&args[0])
                .args(&args[1..])
                .env("PATH", format!("{root}/bin:{path}"))
                .output()
                .unwrap();
            if out.status.success() {
                Ok(String::from_utf8(out.stdout).unwrap())
            } else {
                Err(String::from_utf8_lossy(&out.stderr).into_owned())
            }
        }
    }

    /// The first publish on a node whose cache lacks the pinned `nats-server`: the download and its checksum print
    /// nothing into the answer the agent parses, so the pending record names the proved builds and the publish follows. An
    /// archive that does not verify stops it before either.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_publish_that_fetches_nats_records_the_proved_builds_at_the_first_attempt() {
        let proved = json!({"runtime_id": "0123456789ab", "agent_id": "0123456789ab"});
        let mut sh = Script::new();
        for cache in ["cold", "warm"] {
            sh.ran.clear();
            let runtime = sh.publish().unwrap_or_else(|e| panic!("{cache}: {e}"));
            assert!(runtime.published);
            assert_eq!(
                sh.pending().unwrap().proved,
                Some(proved.clone()),
                "{cache}"
            );
            assert!(sh.ran.iter().any(|r| r == "reserve"));
            assert_eq!(sh.ran.last().unwrap(), RUNTIME_REFRESH, "{cache}");
        }

        let mut sh = Script::new();
        std::fs::write(
            sh.dir.path().join("served/SHA256SUMS"),
            format!(
                "{}  nats-server-v{}-linux-amd64.tar.gz\n",
                "0".repeat(64),
                orbit_proto::nats::NATS_SERVER_VERSION
            ),
        )
        .unwrap();
        assert!(sh.publish().is_err());
        assert!(sh.pending().is_none());
        assert!(!sh.ran.iter().any(|r| r == RUNTIME_REFRESH));
    }

    /// The agent and the script read each other's pending record, with a message bus in it and from before it.
    #[cfg(target_os = "linux")]
    #[test]
    fn the_agent_and_the_script_share_the_record_of_the_message_bus() {
        let resume = [
            "bash",
            "-c",
            RUNTIME_REFRESH_SCRIPT,
            RUNTIME_REFRESH,
            "resume",
        ];
        let mut sh = Script::with_bus();
        sh.publish().unwrap();
        let pending = sh.pending().unwrap();
        assert_eq!(pending.files().bus, Some(sh.staged_bus()));
        // The script finds the same files that the agent handed over, and no longer once one of them is another.
        sh.outer(30, &resume).unwrap();
        for file in ["orbit-bus", STAGED_BUS_UNIT] {
            let path = sh.dir.path().join("release").join(file);
            let text = std::fs::read(&path).unwrap();
            std::fs::write(&path, "another").unwrap();
            sh.outer(30, &resume).unwrap_err();
            std::fs::write(&path, text).unwrap();
        }
        sh.outer(30, &resume).unwrap();

        // The members as the script writes them, in a pending publish and in a record.
        let build = json!({"from": "build", "commit": COMMIT});
        let mut written = json!(pending);
        assert_eq!(written["bus_sha256"], sh.staged_bus().binary);
        assert_eq!(written["bus_unit_sha256"], sh.staged_bus().unit);
        assert_eq!(written["bus"], build);
        written["runtime_id"] = "0123456789ab".into();
        let record: Record = serde_json::from_value(written.clone()).unwrap();
        assert_eq!(record.bus, pending.bus);

        // Either one from before the bus reads as it did, and is written as it was.
        let members = written.as_object_mut().unwrap();
        members.retain(|name, _| !name.starts_with("bus"));
        let mut former: Record = serde_json::from_value(written.clone()).unwrap();
        assert_eq!(former.bus, None);
        written.as_object_mut().unwrap().remove("proved");
        assert_eq!(json!(former), written);
        let identity = Identity {
            runtime_id: "0123456789ab".into(),
            hub: former.hub_sha256.clone(),
            agent: former.agent_sha256.clone(),
            ..Identity::default()
        };
        assert!(former.names(&identity));
        former.bus = pending.bus;
        assert!(!former.names(&identity));
    }

    /// The guest's message bus counts only as its unit runs it, and a runtime without one is whole for a Hub that has none.
    #[test]
    fn an_identity_with_a_message_bus_counts_only_while_that_runs() {
        let [hub, nats, bus, unit, agent] = ["a", "b", "c", "d", "e"].map(|d| d.repeat(64));
        let nats_only = format!(
            "system running\nruntime_id 0123456789ab\ncurrent_orbit-hub {hub}\nrunning_orbit-hub {hub}\n\
             current_nats-server {nats}\nrunning_nats-server {nats}\nagent {agent}\n"
        );
        let id = Identity::parse(&nats_only);
        assert!(id.consistent() && !id.starting() && !id.lacks_bus());
        // The Hub could have one: a copy of such a fleet is still whole.
        let id = Identity::parse(&format!("{nats_only}bus_hub yes\n"));
        assert!(id.consistent() && !id.starting() && id.lacks_bus());

        let staged = format!("{nats_only}bus_hub yes\ncurrent_orbit-bus {bus}\nbus_unit {unit}\n");
        let id = Identity::parse(&format!(
            "{staged}state_orbit-bus active\nrunning_orbit-bus {bus}\n"
        ));
        assert!(id.consistent() && !id.starting() && !id.lacks_bus());
        assert_eq!(id.bus, Some(BusFiles { binary: bus, unit }));
        // One that restarts is waited for. One that failed or runs another file is no message bus.
        let id = Identity::parse(&format!("{staged}state_orbit-bus activating\n"));
        assert!(!id.consistent() && id.starting());
        for broken in [
            "state_orbit-bus failed\n",
            &format!("running_orbit-bus {hub}\n"),
        ] {
            let id = Identity::parse(&format!("{staged}{broken}"));
            assert!(!id.consistent() && !id.starting(), "{broken}");
        }
    }

    fn found(identity: &Identity) -> Found<'_> {
        Found {
            version: None,
            identity,
            record: None,
            pending: None,
            nodes: &[],
        }
    }

    /// A candidate whose own planner crashes cannot be shown unchanged, so its old `orbit-agent` is never fetched. On
    /// `main` that leaves the commit without a published agent: the step fails before any download or build.
    #[test]
    fn a_crashed_historical_planner_fails_a_main_commit_without_a_build() {
        for error in [
            "exited with 1: FileNotFoundError: bundled-panels.txt",
            "timed out",
        ] {
            let mut releases = StaleAgent {
                fetched: Vec::new(),
            };
            let mut sh = Container {
                chain: vec![COMMIT, OLD],
                planner_error: error,
                ..Container::default()
            };
            let err = ensure(
                &mut sh,
                &Budget(Instant::now() + Duration::from_secs(600)),
                COMMIT,
                found(&Identity::default()),
                Origin {
                    tools: Default::default(),
                    on_main: Box::new(|_| Ok(true)),
                    releases: Some(&mut releases),
                },
                "/stage",
                "/pending",
            )
            .unwrap_err();
            assert_eq!(err.code(), super::super::UNHEALTHY);
            assert!(
                err.message().starts_with(&format!(
                    "instance.nested_fleet_unhealthy: published: builds-main has no build for {COMMIT} (orbit-agent: {error}"
                )),
                "{err}"
            );
            assert!(
                err.message()
                    .contains("the commit is on main, so nothing is built here"),
                "{err}"
            );
            assert_eq!(sh.planned, [OLD]);
            assert!(releases.fetched.is_empty() && sh.pushed.is_empty());
            assert!(sh.builds.is_empty() && sh.installed.is_empty() && sh.pushed_tools.is_empty());
        }
    }

    /// The same checkout on a branch: the commit is not on `main`, so neither published pair serves it, and both
    /// binaries are built locally, with the reasons in the notes.
    #[test]
    fn a_commit_that_is_not_on_main_builds_what_no_published_pair_serves() {
        let mut releases = StaleAgent {
            fetched: Vec::new(),
        };
        let mut sh = Container {
            chain: vec![COMMIT, OLD],
            planner_error: "timed out",
            manifests: Some(&[("hub", HUB_MANIFEST)]),
            ..Container::default()
        };
        let runtime = ensure(
            &mut sh,
            &Budget(Instant::now() + Duration::from_secs(600)),
            COMMIT,
            found(&Identity::default()),
            Origin {
                tools: Default::default(),
                on_main: Box::new(|c| Ok(c == OLD)),
                releases: Some(&mut releases),
            },
            "/stage",
            "/pending",
        )
        .unwrap();
        assert!(releases.fetched.is_empty());
        assert!(matches!(&runtime.hub, Built::Build { commit } if commit == COMMIT));
        assert!(matches!(&runtime.agent, Built::Build { commit } if commit == COMMIT));
        assert_eq!(
            sh.builds,
            [format!(
                "cd {WORKSPACE} && nice -n 10 cargo build --locked --release -p orbit-hub -p orbit-agent"
            )]
        );
        assert!(
            runtime
                .notes
                .iter()
                .any(|n| n == &format!("orbit-hub: {COMMIT} is not on main's first-parent chain"))
        );
        assert!(
            runtime
                .notes
                .iter()
                .any(|n| n.starts_with("orbit-agent: timed out"))
        );
    }

    /// The release cannot be read at all.
    struct Unreadable;

    impl Releases for Unreadable {
        fn has(&mut self, _: Binary, _: &str) -> Result<bool, String> {
            Err("GitHub answered 503 Service Unavailable".into())
        }

        fn fetch(&mut self, _: Binary, _: &str) -> Result<Fetched, String> {
            panic!("nothing to fetch")
        }
    }

    /// An unreadable release is no reason to build a `main` commit: the step fails and names both binaries. A commit
    /// that is not on `main` builds, as it would when the release held nothing for it.
    #[test]
    fn an_unreadable_release_fails_a_main_commit_and_only_a_branch_builds() {
        for on_main in [true, false] {
            let mut sh = Container {
                manifests: (!on_main).then_some(&[("hub", HUB_MANIFEST)]),
                ..Container::default()
            };
            let result = ensure(
                &mut sh,
                &Budget(Instant::now() + Duration::from_secs(600)),
                COMMIT,
                found(&Identity::default()),
                Origin {
                    tools: Default::default(),
                    on_main: Box::new(move |_| Ok(on_main)),
                    releases: Some(&mut Unreadable),
                },
                "/stage",
                "/pending",
            );
            if on_main {
                let err = result.unwrap_err();
                assert_eq!(
                    err.message(),
                    format!(
                        "instance.nested_fleet_unhealthy: published: builds-main has no build for {COMMIT} (orbit-hub: GitHub answered 503 Service Unavailable; orbit-agent: GitHub answered 503 Service Unavailable); the commit is on main, so nothing is built here, and a retry reads the release again"
                    )
                );
                assert!(sh.builds.is_empty() && sh.pushed_tools.is_empty());
            } else {
                let runtime = result.unwrap();
                assert_eq!(sh.builds.len(), 1);
                let unread = runtime.notes.iter().filter(|n| n.contains("503"));
                assert_eq!(unread.count(), 2, "{:?}", runtime.notes);
            }
        }
    }

    /// What the mirror answers when it cannot be read.
    const MIRROR_DOWN: &str = "git.read_timeout: git did not answer in 30 s";

    fn assert_unread(err: &ActionError, what: &str, error: &str) {
        assert_eq!(err.code(), super::super::UNHEALTHY);
        assert_eq!(
            err.message(),
            format!(
                "instance.nested_fleet_unhealthy: published: {what} could not be read ({error}); nothing is built on a failed read, and a retry reads it again"
            )
        );
    }

    /// A mirror that does not answer is not a commit that is off `main`. Asked about the commit itself, about the
    /// commit of a published pair, or about the recorded commit, the error fails the step: nothing is fetched and
    /// nothing is built.
    #[test]
    fn a_mirror_that_cannot_say_what_is_on_main_fails_and_never_builds() {
        let hub = "d".repeat(64);
        let running = Identity {
            runtime_id: "0123456789ab".into(),
            hub: hub.clone(),
            nats: "e".repeat(64),
            running_hub: hub.clone(),
            running_nats: "e".repeat(64),
            agent: "f".repeat(64),
            ..Identity::default()
        };
        let recorded = Record {
            commit: OLD.into(),
            runtime_id: running.runtime_id.clone(),
            hub_sha256: hub,
            agent_sha256: running.agent.clone(),
            hub: Built::Build { commit: OLD.into() },
            agent: Built::Build { commit: OLD.into() },
            bus: None,
        };
        // Which commit the mirror fails on, and whether the Hub's guest has a record of OLD.
        for (unread_at, with_record) in [(COMMIT, false), (OLD, false), (OLD, true)] {
            let mut releases = StaleAgent {
                fetched: Vec::new(),
            };
            let mut sh = Container {
                chain: vec![COMMIT, OLD],
                ..Container::default()
            };
            let identity = if with_record {
                running.clone()
            } else {
                Identity::default()
            };
            let err = ensure(
                &mut sh,
                &Budget(Instant::now() + Duration::from_secs(600)),
                COMMIT,
                Found {
                    record: with_record.then(|| recorded.clone()),
                    ..found(&identity)
                },
                Origin {
                    tools: Default::default(),
                    on_main: Box::new(move |c| {
                        if c == unread_at {
                            Err(MIRROR_DOWN.into())
                        } else {
                            Ok(false)
                        }
                    }),
                    releases: Some(&mut releases),
                },
                "/stage",
                "/pending",
            )
            .unwrap_err();
            assert_unread(
                &err,
                &format!("whether {unread_at} is on main's first-parent chain"),
                MIRROR_DOWN,
            );
            assert!(releases.fetched.is_empty() && sh.pushed.is_empty());
            assert!(sh.builds.is_empty() && sh.installed.is_empty() && sh.pushed_tools.is_empty());
            assert!(sh.planned.is_empty(), "no planner runs on an unread chain");
        }
    }

    /// A probe of the checkout that does not run is not a dirty or foreign checkout: with published builds it fails
    /// the step. Without them the repository builds either way, and the note says what was not read.
    #[test]
    fn a_checkout_probe_that_does_not_run_fails_and_never_builds() {
        for (probe, what) in [
            (
                "uname",
                "the container's platform: uname timed out after 30 s",
            ),
            (
                "git rev-parse HEAD",
                "the workspace's state: su timed out after 30 s",
            ),
        ] {
            let mut releases = Builds {
                fail_hub: false,
                batches: 0,
            };
            let mut sh = Container {
                unrun: Some(probe),
                ..Container::default()
            };
            let err = ensure(
                &mut sh,
                &Budget(Instant::now() + Duration::from_secs(600)),
                COMMIT,
                found(&Identity::default()),
                Origin {
                    tools: Default::default(),
                    on_main: Box::new(|_| Ok(true)),
                    releases: Some(&mut releases),
                },
                "/stage",
                "/pending",
            )
            .unwrap_err();
            assert_unread(&err, "the checkout", what);
            assert_eq!(releases.batches, 0);
            assert!(sh.builds.is_empty() && sh.pushed.is_empty() && sh.pushed_tools.is_empty());

            let mut sh = Container {
                unrun: Some(probe),
                manifests: Some(&[("hub", HUB_MANIFEST)]),
                ..Container::default()
            };
            let runtime = ensure(
                &mut sh,
                &Budget(Instant::now() + Duration::from_secs(600)),
                COMMIT,
                found(&Identity::default()),
                Origin::local(),
                "/stage",
                "/pending",
            )
            .unwrap();
            assert_eq!(sh.builds.len(), 1, "no published builds: the local build");
            assert!(
                runtime.notes.iter().any(|n| n == what),
                "{:?}",
                runtime.notes
            );
        }
    }

    /// The real probe of the checkout: its three answers, and a failure for anything Git cannot read.
    #[test]
    fn the_checkout_probe_tells_another_head_and_a_dirty_tree_from_a_git_failure() {
        struct Workspace(std::path::PathBuf);
        impl Inside for Workspace {
            fn guests(&mut self, _: &[&str]) -> Result<Vec<Option<String>>, String> {
                unreachable!()
            }
            fn set_running(&mut self, _: &str, _: bool) -> Result<(), String> {
                unreachable!()
            }
            fn in_guest(&mut self, _: &str, _: u64, _: &[&str]) -> Result<String, String> {
                unreachable!()
            }
            fn push(&mut self, _: &std::path::Path, _: &str) -> Result<(), String> {
                unreachable!()
            }
            fn push_tool(&mut self, _: &str, _: &[u8]) -> Result<(), String> {
                unreachable!()
            }
            fn pause(&mut self, _: Duration) {
                unreachable!()
            }
            fn outer(&mut self, _: u64, args: &[&str]) -> Result<String, String> {
                let command = match args {
                    ["uname", "-m"] => return Ok(ARCH.into()),
                    ["su", "-", "agent", "-c", command] => command
                        .strip_prefix(&format!("cd {WORKSPACE} && "))
                        .expect("in the workspace"),
                    other => panic!("unexpected {other:?}"),
                };
                let out = std::process::Command::new("sh")
                    .current_dir(&self.0)
                    .env("GIT_CONFIG_GLOBAL", "/dev/null")
                    .env("GIT_CONFIG_NOSYSTEM", "1")
                    .args(["-c", command])
                    .output()
                    .unwrap();
                if out.status.success() {
                    Ok(String::from_utf8(out.stdout).unwrap())
                } else {
                    Err(format!("su exited with {:?}", out.status.code()))
                }
            }
        }
        let dir = tempfile::tempdir().unwrap();
        let git = |args: &[&str]| {
            let out = std::process::Command::new("git")
                .current_dir(dir.path())
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .args(["-c", "user.name=Test", "-c", "user.email=test@example.com"])
                .args(args)
                .output()
                .unwrap();
            assert!(out.status.success(), "git {args:?}: {out:?}");
            String::from_utf8(out.stdout).unwrap().trim().to_owned()
        };
        let mut sh = Workspace(dir.path().to_owned());
        // No repository yet: Git fails, which is no answer about the checkout.
        let unread = eligible(&mut sh, COMMIT).unwrap_err();
        assert!(
            unread.starts_with("the workspace's state: su exited with"),
            "{unread}"
        );

        git(&["init", "--quiet", "-b", "main"]);
        std::fs::write(dir.path().join("file"), "one\n").unwrap();
        git(&["add", "file"]);
        git(&["commit", "--quiet", "-m", "one"]);
        let head = git(&["rev-parse", "HEAD"]);
        assert_eq!(eligible(&mut sh, &head), Ok(None));
        let foreign = eligible(&mut sh, COMMIT).unwrap().unwrap();
        assert_eq!(
            foreign,
            format!("the workspace is not a clean checkout of {COMMIT}")
        );
        std::fs::write(dir.path().join("file"), "two\n").unwrap();
        let dirty = eligible(&mut sh, &head).unwrap().unwrap();
        assert_eq!(
            dirty,
            format!("the workspace is not a clean checkout of {head}")
        );
    }
}
