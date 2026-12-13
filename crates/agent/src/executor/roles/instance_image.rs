//! Builds one project's Instance image through the node's own Incus, as Orbit's `instance-image.yml` does: a build
//! container from the stock image reads the package index through its egress proxy, runs the prepare script, stops, has
//! its `/etc/machine-id` emptied, and is published as `<stable>-<12 hex>`, a digest of the whole definition, so a changed
//! definition is a new image. The stable alias, which Instance creates use, then points at it in one request.
//!
//! The stable alias keeps naming the last good image until a new one is published and read back: a failed or interrupted
//! build never moves it. A publish whose answer is lost is decided by reading its alias back.
//!
//! The build runs in the Instance project the role made for its containers ([`super::instances::project`]), in a
//! container whose name is reserved for it ([`builder_names`]) and which carries [`BUILDER_KEY`] naming its image. Only a
//! container with that mark is ever removed. A container in a reserved name without the mark, such as one an
//! interrupted build of the earlier shell script left, or with another image's mark, cannot be proven the role's own: it
//! is left alone and the build takes the next reserved name, so it never blocks the build.

use std::collections::BTreeMap;
use std::time::{Duration, Instant};

use orbit_incus::{Failure, FileOwner, FilePath, Local, LocalCommand, Power, RemoteImage};
use sha2::{Digest as _, Sha256};

/// The configuration key that marks a build container as this role's own; its value is the image alias it builds.
pub(super) const BUILDER_KEY: &str = "user.orbit.image-build";

/// The suffixes of the names reserved for the build container of one image alias, in the order a build takes them: the
/// script's own `-build` first, then alternatives for a name an unknown container holds.
const BUILDER_SUFFIXES: [&str; 4] = ["-build", "-build-1", "-build-2", "-build-3"];

/// The names reserved for the build container of `alias` (`<stable>-<12 hex>`), in the order a build takes them.
pub(super) fn builder_names(alias: &str) -> Vec<String> {
    BUILDER_SUFFIXES
        .iter()
        .map(|suffix| format!("{alias}{suffix}"))
        .collect()
}

/// The image alias whose reserved build container name `name` is, when `name` is exactly
/// `<stable>-<12 lowercase hex><suffix>` with one of [`BUILDER_SUFFIXES`].
fn reserved_alias<'n>(name: &'n str, stable: &str) -> Option<&'n str> {
    BUILDER_SUFFIXES.iter().find_map(|suffix| {
        let alias = name.strip_suffix(suffix)?;
        alias
            .strip_prefix(stable)?
            .strip_prefix('-')
            .is_some_and(super::is_lower_hex_12)
            .then_some(alias)
    })
}

/// The most bytes one output of a build command may hold. The prepare script's standard output is discarded in the
/// container; its standard error and the package index read stay well under this.
const OUTPUT_LIMIT: usize = 1024 * 1024;

/// How long cleanup of a failed build may take after the build's own deadline.
const CLEANUP_LIMIT: Duration = Duration::from_secs(120);

/// `/etc/machine-id` as every image must hold it: empty, `root:root`, `0444`.
const MACHINE_ID: &str = "/etc/machine-id";
const MACHINE_ID_OWNER: FileOwner = FileOwner {
    uid: 0,
    gid: 0,
    mode: 0o444,
};

/// What makes one Instance image: the project, the stable alias, the stock image, the rendered prepare script and the
/// SHA-256 of the Fleet Root CA it trusts (empty without one).
#[derive(Debug, Clone, Copy)]
pub(super) struct Definition<'a> {
    pub project: &'a str,
    pub stable: &'a str,
    pub stock: &'a str,
    pub prepare: &'a str,
    pub fleet_root_sha256: &'a str,
}

impl Definition<'_> {
    /// `<stable>-<12 hex>`: the first twelve hex digits of the SHA-256 of the stock image, the prepare script and the Fleet
    /// Root CA digest, one per line without a final newline.
    pub(super) fn versioned_alias(&self) -> String {
        let digest = Sha256::digest(
            format!(
                "{}\n{}\n{}",
                self.stock, self.prepare, self.fleet_root_sha256
            )
            .as_bytes(),
        );
        let hex: String = digest.iter().map(|byte| format!("{byte:02x}")).collect();
        format!("{}-{}", self.stable, &hex[..12])
    }
}

/// The bounds of one build: its deadline, and how often and how far apart the package index is read while the stock
/// image brings its network up.
#[derive(Debug, Clone, Copy)]
pub(super) struct Pace {
    pub deadline: Instant,
    pub index_attempts: u32,
    pub index_pause: Duration,
    pub index_limit: Duration,
}

impl Pace {
    /// A node's build: thirty minutes in all, the package index read up to 30 times 2 s apart, each read within 5 minutes.
    pub(super) fn node() -> Self {
        Self {
            deadline: Instant::now() + Duration::from_secs(30 * 60),
            index_attempts: 30,
            index_pause: Duration::from_secs(2),
            index_limit: Duration::from_secs(5 * 60),
        }
    }
}

/// A container in a reserved build container name, by who owns it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Leftover {
    None,
    Removed,
    Foreign,
}

/// Removes this alias's own leftover build containers in every reserved name and answers the first name free for a new
/// one. A name a container without this alias's mark holds is skipped and logged.
fn claim(local: &Local, project: &str, alias: &str, deadline: Instant) -> Result<String, String> {
    let mut free = None;
    let mut foreign = Vec::new();
    for name in builder_names(alias) {
        match remove_owned(local, project, &name, alias, deadline)? {
            Leftover::Foreign => foreign.push(name),
            Leftover::None | Leftover::Removed => {
                free.get_or_insert(name);
            }
        }
    }
    if !foreign.is_empty() {
        tracing::warn!(%project, ?foreign, "containers without this build's mark hold reserved image build names; they are left alone");
    }
    free.ok_or_else(|| {
        format!(
            "image.builder_foreign: {project}: every reserved build container name of {alias} is held by a container \
             without this build's mark ({}); they are left alone",
            foreign.join(", ")
        )
    })
}

fn failed(failure: &Failure) -> String {
    failure.to_string()
}

/// Builds the image unless its versioned alias exists, then points the stable alias at it. Answers whether anything
/// changed.
pub(super) fn converge(local: &Local, def: &Definition<'_>, pace: &Pace) -> Result<bool, String> {
    let alias = def.versioned_alias();
    let deadline = pace.deadline;
    sweep(local, def, &alias, deadline);
    let built = match local
        .image_alias(def.project, &alias, deadline)
        .map_err(|f| failed(&f))?
    {
        Some(_) => {
            // A build whose publish answer was lost leaves its container behind once the image exists.
            for builder in builder_names(&alias) {
                if let Err(error) = remove_owned(local, def.project, &builder, &alias, deadline) {
                    tracing::warn!(project = def.project, %builder, %error, "cannot remove the image build container");
                }
            }
            false
        }
        None => {
            let builder = claim(local, def.project, &alias, deadline)?;
            build(local, def, &alias, &builder, pace)?;
            true
        }
    };
    let image = local
        .image_alias(def.project, &alias, deadline)
        .map_err(|f| failed(&f))?
        .ok_or_else(|| format!("image.missing: {alias} names no image after its build"))?;
    if !local
        .image_exists(def.project, &image.fingerprint, deadline)
        .map_err(|f| failed(&f))?
    {
        return Err(format!(
            "image.missing: {alias} names {}, which does not exist",
            image.fingerprint
        ));
    }
    let moved = local
        .point_image_alias(def.project, def.stable, &image.fingerprint, deadline)
        .map_err(|f| failed(&f))?;
    Ok(built || moved)
}

/// Removes the build containers an earlier definition of this image left behind, such as one whose cleanup failed.
/// Only a container in a reserved name of another alias ([`reserved_alias`]) that carries the mark of that alias is
/// removed; the current alias's names are [`claim`]'s.
fn sweep(local: &Local, def: &Definition<'_>, current: &str, deadline: Instant) {
    let names = match local.instance_names(def.project, deadline) {
        Ok(names) => names,
        Err(failure) => {
            tracing::warn!(project = def.project, code = failure.code, detail = %failure.detail, "cannot list containers for old image build containers");
            return;
        }
    };
    for name in &names {
        let Some(alias) = reserved_alias(name, def.stable).filter(|alias| *alias != current) else {
            continue;
        };
        match remove_owned(local, def.project, name, alias, deadline) {
            Ok(Leftover::Removed) => {
                tracing::info!(project = def.project, %name, "removed an old image build container");
            }
            Ok(_) => {}
            Err(error) => {
                tracing::warn!(project = def.project, %name, %error, "cannot remove an old image build container");
            }
        }
    }
}

/// Removes the container `name` when it is this build's own, killing it first.
fn remove_owned(
    local: &Local,
    project: &str,
    name: &str,
    alias: &str,
    deadline: Instant,
) -> Result<Leftover, String> {
    let Some(held) = local
        .builder(project, name, deadline)
        .map_err(|f| failed(&f))?
    else {
        return Ok(Leftover::None);
    };
    if held.config.get(BUILDER_KEY).map(String::as_str) != Some(alias) {
        return Ok(Leftover::Foreign);
    }
    if !held.is_stopped() {
        local
            .power(project, name, Power::Kill, deadline)
            .map_err(|f| failed(&f))?;
    }
    local
        .delete_instance(project, name, deadline)
        .map_err(|f| failed(&f))?;
    Ok(Leftover::Removed)
}

/// Builds and publishes the image in the free reserved container `builder`, which goes whatever happens.
fn build(
    local: &Local,
    def: &Definition<'_>,
    alias: &str,
    builder: &str,
    pace: &Pace,
) -> Result<(), String> {
    let source = RemoteImage::parse(def.stock).map_err(|f| failed(&f))?;
    let config = BTreeMap::from([
        ("security.idmap.isolated".to_owned(), "true".to_owned()),
        (BUILDER_KEY.to_owned(), alias.to_owned()),
    ]);
    let result = local
        .launch(def.project, builder, &source, &config, pace.deadline)
        .map_err(|f| failed(&f))
        .and_then(|()| prepare(local, def, builder, pace))
        .and_then(|()| publish(local, def.project, builder, alias, pace.deadline));
    // The container goes whatever happened; a failure to remove it after a good publish fails the step, and the next
    // run removes it.
    let cleanup = Instant::now().max(pace.deadline) + CLEANUP_LIMIT;
    let removed = remove_owned(local, def.project, builder, alias, cleanup);
    if let (Err(_), Err(error)) = (&result, &removed) {
        tracing::warn!(project = def.project, %builder, %error, "cannot remove the failed image build container; the next build removes it");
    }
    result?;
    removed.map(drop)
}

/// Runs `argv` as root in the build container.
fn run(
    local: &Local,
    project: &str,
    builder: &str,
    argv: &[String],
    deadline: Instant,
) -> Result<orbit_incus::Executed, String> {
    local
        .exec(
            project,
            builder,
            &LocalCommand {
                argv,
                uid: 0,
                gid: 0,
                cwd: "/root",
                stdin: None,
                max_output: OUTPUT_LIMIT,
            },
            deadline,
        )
        .map_err(|f| failed(&f))
}

fn argv(parts: &[&str]) -> Vec<String> {
    parts.iter().map(|part| (*part).to_owned()).collect()
}

/// The package index read the build container retries until its proxy answers, with apt non-interactive. The proxy comes
/// from the project's default profile, which gives every exec session its egress environment.
pub(super) fn index_argv() -> Vec<String> {
    argv(&[
        "env",
        "DEBIAN_FRONTEND=noninteractive",
        "apt-get",
        "update",
        "-q",
    ])
}

/// The prepare script run by `sh -c` with its standard output discarded in the container.
pub(super) fn prepare_argv(prepare: &str) -> Vec<String> {
    argv(&[
        "env",
        "DEBIAN_FRONTEND=noninteractive",
        "sh",
        "-c",
        "sh -c \"$1\" >/dev/null",
        "sh",
        prepare,
    ])
}

/// Reads the package index, runs the prepare script, stops the container and empties its machine-id.
fn prepare(local: &Local, def: &Definition<'_>, builder: &str, pace: &Pace) -> Result<(), String> {
    let project = def.project;
    // The stock image starts its network a moment after the container: read the package index until the proxy answers.
    let mut attempt = 0;
    loop {
        attempt += 1;
        let limit = pace.deadline.min(Instant::now() + pace.index_limit);
        let out = run(local, project, builder, &index_argv(), limit)?;
        if out.code == 0 {
            break;
        }
        if attempt >= pace.index_attempts {
            let mut text = String::from_utf8_lossy(&out.stdout).into_owned();
            text.push_str(&String::from_utf8_lossy(&out.stderr));
            return Err(format!(
                "the image build container cannot read the package index through its proxy: {}",
                orbit_redact::redact_tail(&text, 3)
            ));
        }
        std::thread::sleep(pace.index_pause);
    }
    let out = run(
        local,
        project,
        builder,
        &prepare_argv(def.prepare),
        pace.deadline,
    )?;
    if out.code != 0 {
        return Err(format!(
            "the image prepare script failed with exit {}: {}",
            out.code,
            orbit_redact::redact_tail(&String::from_utf8_lossy(&out.stderr), 5)
        ));
    }
    local
        .power(project, builder, Power::Stop, pace.deadline)
        .map_err(|f| failed(&f))?;
    stopped(local, project, builder, pace.deadline)?;
    // The build container has booted, so it holds a machine-id, and every container of the image would share it. systemd
    // mounts that id read-only over /etc/machine-id until systemd-machine-id-commit.service writes it to disk, and on a busy
    // node the commit can time out, so the file is emptied on the stopped container's disk, never from inside. An empty
    // file makes each container write its own at its first start; a missing file would make that start a systemd first
    // boot, which resets the units to their presets.
    let path = FilePath::new(project, builder, MACHINE_ID).map_err(|f| failed(&f))?;
    let emptied = local
        .publish_file(path, MACHINE_ID_OWNER, b"", pace.deadline)
        .map_err(|f| failed(&f));
    if let Err(error) = emptied {
        return Err(format!(
            "the image build container's machine-id could not be emptied: {error}"
        ));
    }
    let mut content = Vec::new();
    let held = local
        .get_file(path, &mut content, pace.deadline)
        .map_err(|f| failed(&f))?;
    if held != Some(MACHINE_ID_OWNER) || !content.is_empty() {
        return Err(format!(
            "the image build container's machine-id reads back as {held:?} with {} bytes",
            content.len()
        ));
    }
    stopped(local, project, builder, pace.deadline)
}

fn stopped(local: &Local, project: &str, builder: &str, deadline: Instant) -> Result<(), String> {
    match local
        .builder(project, builder, deadline)
        .map_err(|f| failed(&f))?
    {
        Some(held) if held.is_stopped() => Ok(()),
        held => Err(format!(
            "image.builder_running: {project}/{builder} is {:?}, not stopped",
            held.map(|held| held.status)
        )),
    }
}

/// Publishes the stopped container under `alias`. A publish whose answer failed may still have made the image: the alias
/// read back decides.
fn publish(
    local: &Local,
    project: &str,
    builder: &str,
    alias: &str,
    deadline: Instant,
) -> Result<(), String> {
    let published = local.publish_image(project, builder, alias, deadline);
    let held = local
        .image_alias(project, alias, deadline)
        .map_err(|f| failed(&f))?;
    match (published, held) {
        (Ok(fingerprint), Some(held)) if held.fingerprint == fingerprint => Ok(()),
        (Ok(fingerprint), held) => Err(format!(
            "image.not_converged: {alias} names {:?}, not the published {fingerprint}",
            held.map(|held| held.fingerprint)
        )),
        (Err(failure), Some(_)) => {
            tracing::warn!(%project, %alias, code = failure.code, detail = %failure.detail, "the image publish answer failed, but its image exists");
            Ok(())
        }
        (Err(failure), None) => Err(failed(&failure)),
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use orbit_incus::fake::{Call, ExecReply, Fake};
    use serde_json::{Value, json};

    use super::*;

    const PROJECT: &str = "orbit-instances";
    const STABLE: &str = "orbit-instance";
    const STOCK: &str = "images:ubuntu/26.04";
    const PREPARE: &str = "echo prepared";
    const OLD: &str = "0000000000000000000000000000000000000000000000000000000000000001";

    fn def() -> Definition<'static> {
        Definition {
            project: PROJECT,
            stable: STABLE,
            stock: STOCK,
            prepare: PREPARE,
            fleet_root_sha256: "",
        }
    }

    fn pace() -> Pace {
        Pace {
            deadline: Instant::now() + Duration::from_secs(60),
            index_attempts: 30,
            index_pause: Duration::ZERO,
            index_limit: Duration::from_secs(30),
        }
    }

    fn builder() -> String {
        format!("{}-build", def().versioned_alias())
    }

    fn machine_id_url() -> String {
        machine_id_of(&builder())
    }

    fn machine_id_of(name: &str) -> String {
        format!("/1.0/instances/{name}/files?project={PROJECT}&path=%2Fetc%2Fmachine-id")
    }

    fn instance_doc(name: &str) -> String {
        format!("/1.0/instances/{name}?project={PROJECT}")
    }

    /// The project's container list naming `names`.
    fn list(fake: &Fake, names: &[&str]) {
        let entries: Vec<String> = names
            .iter()
            .map(|name| format!("/1.0/instances/{name}?project={PROJECT}"))
            .collect();
        fake.insert(&format!("/1.0/instances?project={PROJECT}"), json!(entries));
    }

    fn alias_doc(name: &str) -> String {
        format!("/1.0/images/aliases/{name}?project={PROJECT}")
    }

    /// The commands each build container ran, by container.
    type Ran = Arc<Mutex<Vec<(String, Vec<String>)>>>;

    /// A node's Incus whose build container fails its package index read `index_failures` times and its prepare script
    /// with `prepare_code`. The booted container holds a machine-id.
    fn node(index_failures: u32, prepare_code: i64) -> (Fake, Ran) {
        let fake = Fake::new();
        let ran: Ran = Arc::default();
        let seen = Arc::clone(&ran);
        let reads = Arc::new(Mutex::new(0_u32));
        fake.on_exec(move |name, argv| {
            seen.lock()
                .expect("ran")
                .push((name.to_owned(), argv.to_vec()));
            if argv == index_argv().as_slice() {
                let mut reads = reads.lock().expect("reads");
                *reads += 1;
                if *reads <= index_failures {
                    return ExecReply {
                        code: 100,
                        stdout: b"Err:1 http://archive.ubuntu.com resolute InRelease\n".to_vec(),
                        stderr: b"W: Temporary failure resolving 'archive.ubuntu.com'\n".to_vec(),
                    };
                }
                return ExecReply::default();
            }
            ExecReply {
                code: prepare_code,
                stdout: Vec::new(),
                stderr: if prepare_code == 0 {
                    Vec::new()
                } else {
                    b"E: Unable to locate package gcc\n".to_vec()
                },
            }
        });
        for name in builder_names(&def().versioned_alias()) {
            fake.put_guest_file(
                &machine_id_of(&name),
                (0, 0, 0o444),
                b"0123456789abcdef0123456789abcdef\n",
            );
        }
        (fake, ran)
    }

    fn writes(fake: &Fake) -> Vec<Call> {
        fake.calls()
            .into_iter()
            .filter(|call| call.method != "GET" && call.method != "HEAD")
            .collect()
    }

    fn stable_target(fake: &Fake) -> Option<Value> {
        fake.doc(&alias_doc(STABLE))
            .map(|doc| doc["target"].clone())
    }

    /// The identity of an image is the shell's: `printf '%s\n%s\n%s' stock prepare fleet_root | sha256sum | cut -c1-12`.
    #[test]
    fn the_versioned_alias_keeps_the_scripts_twelve_hex_identity() {
        let root = "a".repeat(64);
        let with_root = Definition {
            prepare: "true",
            fleet_root_sha256: &root,
            ..def()
        };
        assert_eq!(with_root.versioned_alias(), "orbit-instance-fac60b74b125");
        let multiline = Definition {
            prepare: "echo hi\ntwo lines",
            ..def()
        };
        assert_eq!(multiline.versioned_alias(), "orbit-instance-e2e8a856d2fb");
    }

    /// A first build launches an owned, isolated container from the stock remote with the project's default profile (which
    /// carries the egress proxy into every exec, the first package index read included), retries the index read, runs the
    /// prepare script, stops the container, empties its machine-id, publishes it under the versioned alias, removes it,
    /// and creates the missing stable alias.
    #[test]
    fn a_first_build_publishes_the_image_and_creates_the_stable_alias() {
        let (fake, ran) = node(3, 0);
        let local = Local::at(&fake.socket());
        assert_eq!(converge(&local, &def(), &pace()), Ok(true));

        let alias = def().versioned_alias();
        let calls = writes(&fake);
        let create = &calls[0];
        assert_eq!(create.target, format!("/1.0/instances?project={PROJECT}"));
        assert_eq!(create.body["name"], builder());
        assert_eq!(create.body["profiles"], json!(["default"]));
        assert_eq!(
            create.body["source"],
            json!({"type": "image", "mode": "pull", "server": "https://images.linuxcontainers.org",
                   "protocol": "simplestreams", "alias": "ubuntu/26.04"})
        );
        assert_eq!(create.body["config"]["security.idmap.isolated"], "true");
        assert_eq!(create.body["config"][BUILDER_KEY], alias.as_str());
        assert_eq!(calls[1].body["action"], "start");

        let ran = ran.lock().expect("ran").clone();
        assert_eq!(ran.len(), 5, "{ran:?}");
        assert!(ran.iter().all(|(name, _)| *name == builder()));
        assert!(ran[..4].iter().all(|(_, argv)| *argv == index_argv()));
        assert_eq!(ran[4].1, prepare_argv(PREPARE));
        // Every exec runs with an empty request environment as root, so the profile's proxy variables apply.
        let execs: Vec<&Call> = calls
            .iter()
            .filter(|c| c.target.contains("/exec?"))
            .collect();
        assert!(execs.iter().all(|c| c.body["environment"] == json!({})
            && c.body["user"] == 0
            && c.body["record-output"] == false));

        let order: Vec<String> = calls
            .iter()
            .map(|c| {
                format!(
                    "{} {}",
                    c.method,
                    c.target.split('?').next().unwrap_or_default()
                )
            })
            .collect();
        let at = |needle: &str| {
            order
                .iter()
                .position(|line| line.starts_with(needle))
                .unwrap_or_else(|| panic!("{needle} in {order:?}"))
        };
        let stop = calls
            .iter()
            .position(|c| c.target.contains("/state?") && c.body["action"] == "stop")
            .expect("a stop");
        assert_eq!(calls[stop].body["force"], false);
        let emptied = at(&format!("POST /1.0/instances/{}/files", builder()));
        let publish = at("POST /1.0/images");
        assert!(stop < emptied && emptied < publish, "{order:?}");
        assert_eq!(
            calls[publish].body,
            json!({"source": {"type": "instance", "name": builder()},
                   "aliases": [{"name": alias, "description": ""}]})
        );
        let removed = format!("DELETE /1.0/instances/{}", builder());
        let removed = order.iter().position(|line| *line == removed);
        assert!(
            removed.is_some_and(|removed| removed > publish),
            "{order:?}"
        );
        assert_eq!(
            fake.guest_file(&machine_id_url()),
            Some(((0, 0, 0o444), Vec::new()))
        );

        let image = fake.doc(&alias_doc(&alias)).expect("the versioned alias");
        assert_eq!(stable_target(&fake), Some(image["target"].clone()));
        assert_eq!(
            fake.doc(&alias_doc(STABLE)).expect("stable")["description"],
            ""
        );
        assert!(
            fake.doc(&format!("/1.0/instances/{}?project={PROJECT}", builder()))
                .is_none()
        );
    }

    /// A repeat finds its image and the stable alias at it, and changes nothing.
    #[test]
    fn a_repeat_changes_nothing() {
        let (fake, ran) = node(0, 0);
        let local = Local::at(&fake.socket());
        assert_eq!(converge(&local, &def(), &pace()), Ok(true));
        let before = fake.calls().len();
        let execs = ran.lock().expect("ran").len();
        assert_eq!(converge(&local, &def(), &pace()), Ok(false));
        let after: Vec<Call> = fake.calls()[before..].to_vec();
        assert!(after.iter().all(|c| c.method == "GET"), "{after:?}");
        assert_eq!(ran.lock().expect("ran").len(), execs);
    }

    /// A stable alias at an older image moves in one `PUT` under the `ETag` of its read, never a delete then a create.
    #[test]
    fn the_stable_alias_moves_in_one_conditional_put() {
        let (fake, _) = node(0, 0);
        fake.insert(
            &alias_doc(STABLE),
            json!({"name": STABLE, "target": OLD, "description": ""}),
        );
        let local = Local::at(&fake.socket());
        assert_eq!(converge(&local, &def(), &pace()), Ok(true));
        let alias_writes: Vec<Call> = writes(&fake)
            .into_iter()
            .filter(|c| c.target.starts_with("/1.0/images/aliases"))
            .collect();
        assert_eq!(alias_writes.len(), 1, "{alias_writes:?}");
        assert_eq!(alias_writes[0].method, "PUT");
        assert_eq!(alias_writes[0].if_match.as_deref(), Some("\"t1\""));
        let current = fake
            .doc(&alias_doc(&def().versioned_alias()))
            .expect("versioned")["target"]
            .clone();
        assert_eq!(
            alias_writes[0].body,
            json!({"target": current, "description": ""})
        );
        assert_eq!(stable_target(&fake), Some(current));
    }

    /// A build container that never reads the package index fails the build with the redacted tail of its output, is
    /// removed, and the stable alias keeps the last good image.
    #[test]
    fn a_build_without_a_package_index_fails_and_keeps_the_last_good_image() {
        let (fake, ran) = node(u32::MAX, 0);
        fake.insert(
            &alias_doc(STABLE),
            json!({"name": STABLE, "target": OLD, "description": ""}),
        );
        let local = Local::at(&fake.socket());
        let error = converge(&local, &def(), &pace()).unwrap_err();
        assert!(
            error.contains("cannot read the package index through its proxy"),
            "{error}"
        );
        assert!(error.contains("Temporary failure resolving"), "{error}");
        assert_eq!(ran.lock().expect("ran").len(), 30);
        assert_failed_cleanly(&fake);
    }

    /// A failed prepare script fails the build with its error tail; nothing is published.
    #[test]
    fn a_failed_prepare_script_fails_and_keeps_the_last_good_image() {
        let (fake, _) = node(0, 2);
        fake.insert(
            &alias_doc(STABLE),
            json!({"name": STABLE, "target": OLD, "description": ""}),
        );
        let local = Local::at(&fake.socket());
        let error = converge(&local, &def(), &pace()).unwrap_err();
        assert!(
            error.contains("the image prepare script failed with exit 2"),
            "{error}"
        );
        assert!(error.contains("Unable to locate package gcc"), "{error}");
        assert_failed_cleanly(&fake);
    }

    fn assert_failed_cleanly(fake: &Fake) {
        assert_eq!(stable_target(fake), Some(json!(OLD)));
        assert!(fake.doc(&alias_doc(&def().versioned_alias())).is_none());
        assert!(
            !fake
                .calls()
                .iter()
                .any(|c| c.method == "POST" && c.target.starts_with("/1.0/images"))
        );
        assert!(
            fake.doc(&format!("/1.0/instances/{}?project={PROJECT}", builder()))
                .is_none()
        );
    }

    /// An interrupted build leaves its running container: the next build kills and removes it, then builds afresh.
    #[test]
    fn an_interrupted_builds_container_is_removed_before_the_next_build() {
        let (fake, _) = node(0, 0);
        fake.insert(
            &format!("/1.0/instances/{}?project={PROJECT}", builder()),
            json!({"name": builder(), "status": "Running", "config": {BUILDER_KEY: def().versioned_alias()}}),
        );
        let local = Local::at(&fake.socket());
        assert_eq!(converge(&local, &def(), &pace()), Ok(true));
        let calls = writes(&fake);
        assert_eq!(
            calls[0].body,
            json!({"action": "stop", "timeout": -1, "force": true})
        );
        assert_eq!(calls[1].method, "DELETE");
        assert_eq!(calls[2].target, format!("/1.0/instances?project={PROJECT}"));
        assert!(stable_target(&fake).is_some());
    }

    /// The names a build container may take are exact: `<stable>-<12 lowercase hex>` and one reserved suffix.
    #[test]
    fn only_exact_reserved_names_belong_to_an_image_alias() {
        let alias = def().versioned_alias();
        assert_eq!(
            builder_names(&alias),
            ["-build", "-build-1", "-build-2", "-build-3"].map(|suffix| format!("{alias}{suffix}"))
        );
        for name in builder_names(&alias) {
            assert_eq!(
                reserved_alias(&name, STABLE),
                Some(alias.as_str()),
                "{name}"
            );
        }
        for name in [
            "orbit-instance-0123456789ab-build-4",
            "orbit-instance-0123456789ab-build-x",
            "orbit-instance-0123456789ab-builder",
            "orbit-instance-0123456789AB-build",
            "orbit-instance-0123456789a-build",
            "orbit-instance-0123456789abc-build",
            "orbit-instance-build",
            "orbit-instancex-0123456789ab-build",
            "other-0123456789ab-build",
            "app-build",
        ] {
            assert_eq!(reserved_alias(name, STABLE), None, "{name}");
        }
    }

    /// An interrupted build of the earlier shell script left an unmarked container in the reserved `-build` name. Its
    /// ownership cannot be proven, so it stays as it is: the build takes the next reserved name, publishes, and a repeat
    /// changes nothing and still leaves it.
    #[test]
    fn an_old_scripts_interrupted_build_never_blocks_and_is_never_removed() {
        let (fake, ran) = node(0, 0);
        let legacy = json!({"name": builder(), "status": "Stopped",
                            "config": {"security.idmap.isolated": "true"}});
        fake.insert(&instance_doc(&builder()), legacy.clone());
        fake.insert(
            &alias_doc(STABLE),
            json!({"name": STABLE, "target": OLD, "description": ""}),
        );
        list(&fake, &[&builder()]);
        let local = Local::at(&fake.socket());
        assert_eq!(converge(&local, &def(), &pace()), Ok(true));

        let alternative = builder_names(&def().versioned_alias())[1].clone();
        let create = writes(&fake)
            .into_iter()
            .find(|c| c.target == format!("/1.0/instances?project={PROJECT}"))
            .expect("a create");
        assert_eq!(create.body["name"], alternative.as_str());
        assert!(
            ran.lock()
                .expect("ran")
                .iter()
                .all(|(name, _)| *name == alternative)
        );
        assert!(fake.doc(&instance_doc(&alternative)).is_none());
        assert_eq!(fake.doc(&instance_doc(&builder())), Some(legacy.clone()));
        let current = fake
            .doc(&alias_doc(&def().versioned_alias()))
            .expect("versioned")["target"]
            .clone();
        assert_eq!(stable_target(&fake), Some(current));
        assert!(!writes(&fake).iter().any(|c| {
            c.target
                .starts_with(&format!("/1.0/instances/{}?", builder()))
                || c.target
                    .starts_with(&format!("/1.0/instances/{}/", builder()))
        }));

        let before = fake.calls().len();
        assert_eq!(converge(&local, &def(), &pace()), Ok(false));
        assert!(fake.calls()[before..].iter().all(|c| c.method == "GET"));
        assert_eq!(fake.doc(&instance_doc(&builder())), Some(legacy));
    }

    /// A container in a reserved name marked for another image is not this build's: it is left alone and skipped, while
    /// this build's own leftover in a later reserved name is removed and its name reused.
    #[test]
    fn a_conflicting_mark_is_left_and_an_own_leftover_is_reused() {
        let (fake, ran) = node(0, 0);
        let names = builder_names(&def().versioned_alias());
        let conflicting = json!({"name": names[0], "status": "Running",
                                 "config": {BUILDER_KEY: "orbit-instance-0123456789ab"}});
        fake.insert(&instance_doc(&names[0]), conflicting.clone());
        fake.insert(
            &instance_doc(&names[1]),
            json!({"name": names[1], "status": "Running", "config": {BUILDER_KEY: def().versioned_alias()}}),
        );
        let local = Local::at(&fake.socket());
        assert_eq!(converge(&local, &def(), &pace()), Ok(true));
        assert_eq!(fake.doc(&instance_doc(&names[0])), Some(conflicting));
        let calls = writes(&fake);
        assert_eq!(
            calls[0].target,
            format!("/1.0/instances/{}/state?project={PROJECT}", names[1])
        );
        assert_eq!(calls[0].body["force"], true);
        assert_eq!(calls[1].method, "DELETE");
        assert_eq!(calls[2].body["name"], names[1].as_str());
        assert!(
            ran.lock()
                .expect("ran")
                .iter()
                .all(|(name, _)| *name == names[1])
        );
        assert!(stable_target(&fake).is_some());
    }

    /// When unknown containers hold every reserved name, the build fails without touching any of them or the stable
    /// alias.
    #[test]
    fn unknown_containers_in_every_reserved_name_are_left_alone() {
        let (fake, ran) = node(0, 0);
        fake.insert(
            &alias_doc(STABLE),
            json!({"name": STABLE, "target": OLD, "description": ""}),
        );
        let held: Vec<(String, Value)> = builder_names(&def().versioned_alias())
            .into_iter()
            .map(|name| {
                let doc = json!({"name": name, "status": "Running", "config": {}});
                fake.insert(&instance_doc(&name), doc.clone());
                (name, doc)
            })
            .collect();
        let local = Local::at(&fake.socket());
        let error = converge(&local, &def(), &pace()).unwrap_err();
        assert!(error.starts_with("image.builder_foreign"), "{error}");
        assert_eq!(writes(&fake), Vec::new());
        for (name, doc) in held {
            assert_eq!(fake.doc(&instance_doc(&name)), Some(doc));
        }
        assert_eq!(stable_target(&fake), Some(json!(OLD)));
        assert_eq!(ran.lock().expect("ran").clone(), Vec::new());
    }

    /// Build containers an older definition left behind in its reserved names are removed when they carry its mark;
    /// unmarked ones, conflicting marks, malformed names and unrelated containers stay.
    #[test]
    fn old_owned_build_containers_are_swept_and_others_left() {
        let (fake, _) = node(0, 0);
        let old = "orbit-instance-0123456789ab";
        let owned = [format!("{old}-build"), format!("{old}-build-2")];
        let kept = [
            ("orbit-instance-ba9876543210-build", json!({})),
            (
                "orbit-instance-ba9876543210-build-1",
                json!({BUILDER_KEY: old}),
            ),
            (
                "orbit-instance-0123456789ab-build-7",
                json!({BUILDER_KEY: old}),
            ),
            (
                "orbit-instance-0123456789AB-build",
                json!({BUILDER_KEY: "orbit-instance-0123456789AB"}),
            ),
            ("app-build", json!({BUILDER_KEY: old})),
        ];
        for name in &owned {
            fake.insert(
                &instance_doc(name),
                json!({"name": name, "status": "Stopped", "config": {BUILDER_KEY: old}}),
            );
        }
        for (name, config) in &kept {
            fake.insert(
                &instance_doc(name),
                json!({"name": name, "status": "Running", "config": config}),
            );
        }
        let mut names: Vec<&str> = owned.iter().map(String::as_str).collect();
        names.extend(kept.iter().map(|(name, _)| *name));
        list(&fake, &names);
        let local = Local::at(&fake.socket());
        assert_eq!(converge(&local, &def(), &pace()), Ok(true));
        for name in &owned {
            assert_eq!(fake.doc(&instance_doc(name)), None, "{name}");
        }
        for (name, _) in &kept {
            assert!(fake.doc(&instance_doc(name)).is_some(), "{name}");
        }
    }

    /// A publish whose answer is lost after Incus made the image is recovered by reading the alias back.
    #[test]
    fn a_lost_publish_answer_is_recovered_from_the_alias() {
        let (fake, _) = node(0, 0);
        fake.lose_publish_answers();
        let local = Local::at(&fake.socket());
        assert_eq!(converge(&local, &def(), &pace()), Ok(true));
        let image = fake
            .doc(&alias_doc(&def().versioned_alias()))
            .expect("the versioned alias");
        assert_eq!(stable_target(&fake), Some(image["target"].clone()));
        assert!(
            fake.doc(&format!("/1.0/instances/{}?project={PROJECT}", builder()))
                .is_none()
        );
    }

    /// When the image exists but its build container was left behind, the next run removes the container without
    /// building again and points the stable alias.
    #[test]
    fn a_published_image_with_a_leftover_container_is_not_rebuilt() {
        let (fake, ran) = node(0, 0);
        let local = Local::at(&fake.socket());
        assert_eq!(converge(&local, &def(), &pace()), Ok(true));
        let alias = def().versioned_alias();
        let current = fake.doc(&alias_doc(&alias)).expect("versioned")["target"].clone();
        fake.insert(
            &alias_doc(STABLE),
            json!({"name": STABLE, "target": OLD, "description": ""}),
        );
        let leftover = format!("/1.0/instances/{}?project={PROJECT}", builder());
        fake.insert(
            &leftover,
            json!({"name": builder(), "status": "Stopped", "config": {BUILDER_KEY: alias}}),
        );
        let execs = ran.lock().expect("ran").len();
        assert_eq!(converge(&local, &def(), &pace()), Ok(true));
        assert!(fake.doc(&leftover).is_none());
        assert_eq!(ran.lock().expect("ran").len(), execs);
        assert_eq!(stable_target(&fake), Some(current));
    }
}
