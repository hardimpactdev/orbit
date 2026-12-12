//! The `runtime` step of the fleet phase: where the inner Gateway's runtime for the Instance's commit comes from.
//!
//! In order, the first that holds:
//!
//! 1. **Version:** the runtime's `VERSION` names the commit. It stays.
//! 2. **Record:** the provenance record ([`super::provenance`], written only after a proof) names the running runtime,
//!    the Gateway's agent and the commit. It stays: a copy of a seed whose runtime was kept for its commit.
//! 3. **Unchanged:** for an eligible checkout ([`eligible`]), the record names the running runtime and agent, and CI's
//!    own release planner (`tools/ci-plan/plan.py <recorded commit>`, the rule main's CI publishes by) finds neither
//!    binary's release inputs changed since the recorded commit. It stays, with its build identity: a docs-only merge
//!    neither builds, publishes, restarts nor converges.
//! 4. **Per binary**, for an eligible checkout: the newest complete `builds-main` pair on the commit's first-parent chain
//!    whose release inputs the planner finds unchanged, downloaded by the agent and verified twice (by the agent, and in
//!    the container: the SHA-256, the Gateway's `--version`, the agent tarball's single `orbit-agent`). A binary without
//!    a usable pair is built locally (`cargo build --locked --release -p <package>`). A pair that is missing, unreadable
//!    or does not verify is never installed: that binary is built, and the answer says why.
//! 5. Anything else builds both binaries locally, as before.
//!
//! The binaries go into the workspace's `target/release`, which the fan-out tooling's `orbit-runtime-refresh` publishes.

use orbit_proto::ActionError;
use orbit_proto::nested_fleet::budget;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::published::{self, ARCH, BRANCH, Binary, Releases};
use super::{Budget, Inside, RUNTIME_REFRESH, tool, unhealthy};

/// The workspace the fleet's runtime is built from, and where `orbit-runtime-refresh` reads the binaries.
const WORKSPACE: &str = "/srv/workspace";
const RELEASE: &str = "/srv/workspace/target/release";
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
    /// Whatever made the runtime whose `VERSION` names `commit`, before any record.
    Version { commit: String },
}

/// The runtime and agent the fleet was last proved with, and where each binary came from.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Record {
    /// The commit the runtime was proved for.
    pub commit: String,
    /// `readlink /opt/orbit-runtime/current` in the Gateway's guest.
    pub runtime_id: String,
    /// The SHA-256 of the Gateway's agent.
    pub agent_sha256: String,
    pub gateway: Built,
    pub agent: Built,
}

/// The step's outcome: how the runtime holds the commit, and each binary's source for the record.
#[derive(Debug)]
pub struct Runtime {
    /// The runtime was published (a switch), or kept (`kept` names why).
    pub published: bool,
    pub kept: Option<&'static str>,
    pub gateway: Built,
    pub agent: Built,
    /// Why a published pair was not used, binary by binary.
    pub notes: Vec<String>,
}

impl Runtime {
    pub fn value(&self) -> Value {
        json!({
            "kept": self.kept,
            "gateway": self.gateway,
            "agent": self.agent,
            "notes": self.notes,
        })
    }
}

/// What the Machine knows about the commit: it is on `main`'s first-parent chain in the node's mirror, and the
/// repository's published builds when it has them.
pub struct Origin<'a> {
    pub main: bool,
    pub releases: Option<&'a mut dyn Releases>,
}

#[cfg(test)]
impl Origin<'_> {
    /// No published builds and no reuse beyond the `VERSION` and the record: a local build.
    pub fn local() -> Self {
        Self {
            main: false,
            releases: None,
        }
    }
}

/// The step; see the module. `live` is the running runtime's id and the Gateway's agent SHA-256, `version` the commit
/// its `VERSION` names, `record` the provenance record as read.
#[allow(clippy::too_many_arguments)]
pub(super) fn ensure(
    sh: &mut impl Inside,
    budget: &Budget,
    commit: &str,
    version: Option<&str>,
    live: (&str, &str),
    record: Option<Record>,
    origin: Origin<'_>,
    staging: &str,
) -> Result<Runtime, ActionError> {
    let record = record.filter(|r| r.runtime_id == live.0 && r.agent_sha256 == live.1);
    let kept = |why, record: Option<&Record>| {
        let (gateway, agent) = record.map_or_else(
            || {
                let v = Built::Version {
                    commit: commit.to_owned(),
                };
                (v.clone(), v)
            },
            |r| (r.gateway.clone(), r.agent.clone()),
        );
        Runtime {
            published: false,
            kept: Some(why),
            gateway,
            agent,
            notes: Vec::new(),
        }
    };
    if version == Some(commit) {
        return Ok(kept("version", record.as_ref()));
    }
    if let Some(r) = record.as_ref().filter(|r| r.commit == commit) {
        return Ok(kept("record", Some(r)));
    }
    let mut notes = Vec::new();
    let eligible = if !origin.main {
        notes.push(format!(
            "the commit is not on {BRANCH}'s first-parent chain"
        ));
        false
    } else if let Err(why) = eligible(sh, commit) {
        notes.push(why);
        false
    } else {
        true
    };
    if eligible && let Some(r) = &record {
        match plan(sh, &r.commit) {
            Ok(changed) if changed.is_empty() => return Ok(kept("unchanged", Some(r))),
            Ok(changed) => notes.push(format!("{} changed since {}", changed.join(", "), r.commit)),
            Err(e) => notes.push(format!("no release plan since {}: {e}", r.commit)),
        }
    }
    let build = |c: &str| Built::Build {
        commit: c.to_owned(),
    };
    let mut sources = [build(commit), build(commit)];
    let mut fetched: Vec<(Binary, String)> = Vec::new();
    if eligible && origin.releases.is_none() {
        notes.push(format!("the repository has no {}", published::TAG));
    }
    if eligible && let Some(releases) = origin.releases {
        budget.secs(sh, 0, "runtime")?;
        let chain = first_parents(sh, commit);
        for (i, binary) in Binary::ALL.into_iter().enumerate() {
            match candidate(sh, releases, binary, commit, chain.as_deref()) {
                Ok(from) => match install_check(sh, releases, binary, &from, staging) {
                    Ok(f) => {
                        sources[i] = Built::Published {
                            commit: from.clone(),
                            sha256: f.sha256.clone(),
                        };
                        fetched.push((binary, from));
                    }
                    Err(e) => notes.push(format!("{}: {e}", binary.package())),
                },
                Err(e) => notes.push(format!("{}: {e}", binary.package())),
            }
        }
    }
    // The local build of whatever has no usable published pair, before the published binaries go in beside it.
    let packages: Vec<&str> = Binary::ALL
        .iter()
        .zip(&sources)
        .filter(|(_, s)| matches!(s, Built::Build { .. }))
        .map(|(b, _)| b.package())
        .collect();
    tool(sh, RUNTIME_REFRESH, "runtime")?;
    if !packages.is_empty() {
        let secs = budget.secs(sh, budget::BUILD, "build")?;
        let args: String = packages.iter().map(|p| format!(" -p {p}")).collect();
        let command = format!("cd {WORKSPACE} && nice -n 10 cargo build --locked --release{args}");
        sh.outer(secs, &["su", "-", "agent", "-c", &command])
            .map_err(|e| unhealthy("build", e))?;
    }
    for (binary, _) in &fetched {
        install(sh, *binary).map_err(|e| unhealthy("runtime", e))?;
    }
    let _ = sh.outer(30, &["rm", "-rf", "--", staging]);
    let secs = budget.secs(sh, budget::REFRESH, "runtime")?;
    sh.outer(secs, &[RUNTIME_REFRESH])
        .map_err(|e| unhealthy("runtime", e))?;
    let [gateway, agent] = sources;
    Ok(Runtime {
        published: true,
        kept: None,
        gateway,
        agent,
        notes,
    })
}

/// A clean work tree at `commit` in an x86_64 container: the planner reads the tree, and the published builds are
/// x86_64 only.
fn eligible(sh: &mut impl Inside, commit: &str) -> Result<(), String> {
    let arch = sh.outer(30, &["uname", "-m"]).unwrap_or_default();
    if arch.trim() != ARCH {
        return Err(format!("the container is {}, not {ARCH}", arch.trim()));
    }
    as_agent(
        sh,
        60,
        &format!(
            "test \"$(git rev-parse HEAD)\" = {} && git diff --quiet HEAD --",
            commit_id(commit)?
        ),
    )
    .map(drop)
    .map_err(|_| format!("the workspace is not a clean checkout of {commit}"))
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

/// The binaries whose release inputs changed from `base` to the checked-out commit, as main's CI decides what it
/// publishes (`plan.py`'s `releases`).
pub(super) fn plan(sh: &mut impl Inside, base: &str) -> Result<Vec<String>, String> {
    let out = as_agent(
        sh,
        180,
        &format!("python3 tools/ci-plan/plan.py {}", commit_id(base)?),
    )?;
    let line = out
        .lines()
        .find_map(|l| l.strip_prefix("releases="))
        .ok_or("the planner named no releases")?;
    let releases: Vec<String> =
        serde_json::from_str(line).map_err(|_| "the planner's releases are not a list")?;
    if releases
        .iter()
        .any(|r| !Binary::ALL.iter().any(|b| b.package() == r))
    {
        return Err(format!("the planner names an unknown binary: {line}"));
    }
    Ok(releases)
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
    binary: Binary,
    commit: &str,
    chain: Option<&[String]>,
) -> Result<String, String> {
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
            "{} has no build in the last {DEPTH} commits on {BRANCH}",
            published::TAG
        )
    })?;
    if from != commit {
        let changed = plan(sh, &from)?;
        if changed.iter().any(|p| p == binary.package()) {
            return Err(format!("its release inputs changed since {from}"));
        }
    }
    Ok(from)
}

/// The staged file of `binary` from `from`, and its checked copy beside `target/release`.
fn staged(staging: &str, binary: Binary, from: &str) -> String {
    format!("{staging}/{}", binary.asset(from))
}

/// Downloads `binary` of `from`, pushes it into the container's staging folder and checks it there, before any build
/// runs: a pair that fails here is built instead.
fn install_check(
    sh: &mut impl Inside,
    releases: &mut dyn Releases,
    binary: Binary,
    from: &str,
    staging: &str,
) -> Result<published::Fetched, String> {
    let fetched = releases.fetch(binary, from)?;
    sh.outer(30, &["install", "-d", "-m", "0700", "--", staging])?;
    let path = staged(staging, binary, from);
    sh.push(&fetched.path, &path)?;
    check_staged(sh, binary, &path, &fetched.sha256, from)?;
    Ok(fetched)
}

/// In the container: the staged file's SHA-256 is the verified one, the Gateway names `from` as its build, and the
/// agent tarball holds one regular file `orbit-agent`. The checked binary waits as `target/release/.<package>.published`.
fn check_staged(
    sh: &mut impl Inside,
    binary: Binary,
    path: &str,
    sha256: &str,
    from: &str,
) -> Result<(), String> {
    let script = match binary {
        Binary::Gateway => CHECK_GATEWAY,
        Binary::Agent => CHECK_AGENT,
    };
    sh.outer(
        120,
        &["sh", "-c", script, "sh", path, sha256, from, RELEASE],
    )
    .map(drop)
    .map_err(|e| format!("the staged build does not verify: {e}"))
}

/// `$1` staged file, `$2` SHA-256, `$3` commit, `$4` `target/release`.
pub(super) const CHECK_GATEWAY: &str = r#"set -eu
[ "$(sha256sum "$1" | cut -d' ' -f1)" = "$2" ] || { echo "SHA-256 changed in the container" >&2; exit 1; }
runuser -u agent -- mkdir -p "$4"
new="$4/.orbit-gateway.published"
install -o agent -g "$(id -g agent)" -m 0755 "$1" "$new"
version=$(runuser -u agent -- "$new" --version)
[ "$version" = "orbit-gateway $3" ] || { echo "it names itself '$version'" >&2; rm -f "$new"; exit 1; }
"#;

pub(super) const CHECK_AGENT: &str = r#"set -eu
[ "$(sha256sum "$1" | cut -d' ' -f1)" = "$2" ] || { echo "SHA-256 changed in the container" >&2; exit 1; }
[ "$(tar -tzf "$1")" = orbit-agent ] || { echo "the tarball holds more or other than orbit-agent" >&2; exit 1; }
tar -tvzf "$1" | grep -q '^-' || { echo "orbit-agent in the tarball is not a regular file" >&2; exit 1; }
out=$(mktemp -d)
trap 'rm -rf "$out"' EXIT
tar -xzf "$1" -C "$out" --no-same-owner --no-same-permissions orbit-agent
[ -f "$out/orbit-agent" ] && [ ! -L "$out/orbit-agent" ]
runuser -u agent -- mkdir -p "$4"
install -o agent -g "$(id -g agent)" -m 0755 "$out/orbit-agent" "$4/.orbit-agent.published"
"#;

/// Moves the checked binary over `target/release/<package>` in one rename, so a hard link Cargo keeps to its own
/// output is never written through.
fn install(sh: &mut impl Inside, binary: Binary) -> Result<(), String> {
    let name = binary.package();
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
