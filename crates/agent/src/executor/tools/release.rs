//! The `release` Tool Manager: a binary Tool from a checksummed tarball, such as the Conn Server or an agent CLI. The
//! Gateway sends the pinned version, the tarball URL, its SHA-256, the binary's path in the tarball and, for a service,
//! its systemd unit.
//!
//! Ported from Orbit's `swamp/ansible/tool-release.yml` (hardimpactdev/orbit `main`, ADR 0274 release Tools):
//! - The Tool's folder is `/opt/<prefix>/tools/<package>`, each version in `<version>-<run>` with Orbit's markers
//!   (`.orbit-version`, `.orbit-binary`), and the link is `/opt/<prefix>/tools/bin/<binary>`.
//! - A link that already points at the pinned version is `unchanged`. A link that is not Orbit's refuses
//!   (`tool.release_destination_unmanaged`).
//! - The download is checked against its SHA-256 before anything is unpacked (`tool.release_checksum_mismatch`), the
//!   binary is checked (`tool.release_layout_mismatch`), and a new link moves onto the link with one rename.
//! - Any failure removes the new folder and keeps the old link.
//!
//! Additions for Omega: the Conn Server is a release Tool, so a `unit` is restarted after the switch and checked active;
//! a unit that does not come back gets the old link and a restart again (`tool.release_restart_failed`). The tarball's
//! SHA-256 is kept as `.orbit-sha256` so a new pin for the same version reinstalls, and the result reports both digests
//! so the Gateway can compare them with the observer's. Versions other than the new and the previous one are pruned.

use std::fs;
use std::io::Read as _;
use std::os::unix::fs::{DirBuilderExt as _, PermissionsExt as _};
use std::path::{Component, Path, PathBuf};

use orbit_host::{System, strings};
use serde::Deserialize;
use serde_json::{Value, json};
use sha2::{Digest as _, Sha256};

use super::apt::{Apt, Kind, valid_package};
use super::{ToolError, ToolInput, resolve_processes, verify_processes, write_file};
use crate::executor::processes::check::Revert;

/// The largest tarball a release download may be.
const MAX_TARBALL_BYTES: u64 = 512 * 1024 * 1024;

/// What the Gateway pins for one release Tool version.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReleaseInput {
    /// The tarball (`.tar.gz`), `https` only.
    pub url: String,
    /// Its SHA-256 in lower-case hex.
    pub sha256: String,
    /// The binary's path inside the tarball, such as `conn-server/conn-server`.
    pub source: String,
    /// A systemd unit to restart after the switch, for a service such as the Conn Server.
    #[serde(default)]
    pub unit: Option<String>,
}

fn valid_version(version: &str) -> bool {
    (1..=64).contains(&version.len())
        && version.starts_with(|c: char| c.is_ascii_alphanumeric())
        && version
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._+-".contains(&b))
}

fn valid_source(source: &str) -> bool {
    let path = Path::new(source);
    !source.is_empty()
        && source.len() <= 255
        && !source.contains(['\n', '\0', '\\'])
        && path.components().all(|c| matches!(c, Component::Normal(_)))
        && path.file_name().is_some()
}

fn valid_unit(unit: &str) -> bool {
    unit.ends_with(".service")
        && unit.len() <= 128
        && !unit.starts_with('-')
        && unit
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"@._-".contains(&b))
}

impl ReleaseInput {
    pub(crate) fn validate(&self) -> Result<(), ToolError> {
        let invalid = |what: &str| Err(ToolError::new("tool.release_invalid", what.to_owned()));
        if !self.url.starts_with("https://")
            || self.url.len() > 2048
            || self
                .url
                .bytes()
                .any(|b| b <= b' ' || b == 127 || b == b'"' || b == b'\\')
        {
            return invalid("url");
        }
        if self.sha256.len() != 64
            || !self
                .sha256
                .bytes()
                .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
        {
            return invalid("sha256");
        }
        if !valid_source(&self.source) {
            return invalid("source");
        }
        if self.unit.as_deref().is_some_and(|u| !valid_unit(u)) {
            return invalid("unit");
        }
        Ok(())
    }
}

/// The linked version Orbit made.
#[derive(Debug, Clone)]
struct Linked {
    version: String,
    folder: PathBuf,
    target: PathBuf,
    sha256: Option<String>,
}

/// Where one release Tool lives.
pub struct Layout {
    /// `/opt/<prefix>/tools/<package>`
    pub root: PathBuf,
    /// `/opt/<prefix>/tools/bin/<binary>`
    pub link: PathBuf,
}

pub fn layout(fs_root: &Path, prefix: &str, package: &str, source: &str) -> Layout {
    let tools = fs_root.join(format!("opt/{prefix}/tools"));
    let binary = Path::new(source)
        .file_name()
        .map(|n| n.to_owned())
        .unwrap_or_default();
    Layout {
        root: tools.join(package),
        link: tools.join("bin").join(binary),
    }
}

fn read_marker(folder: &Path, name: &str) -> Option<String> {
    fs::read_to_string(folder.join(name))
        .ok()
        .map(|text| text.trim().to_owned())
        .filter(|text| !text.is_empty())
}

/// The version the link points at, when the link is Orbit's: it points at the pinned binary, or the one its install
/// recorded, inside a version folder right beneath the Tool's folder that holds Orbit's marker.
fn linked(layout: &Layout, source: &str) -> Result<Option<Linked>, ToolError> {
    let unmanaged = || {
        Err(ToolError::new(
            "tool.release_destination_unmanaged",
            format!("{} is not a link Orbit made", layout.link.display()),
        ))
    };
    let meta = match fs::symlink_metadata(&layout.link) {
        Ok(meta) => meta,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(ToolError::new("tool.release_failed", format!("link: {e}"))),
    };
    if !meta.file_type().is_symlink() {
        return unmanaged();
    }
    let target = fs::read_link(&layout.link)
        .map_err(|e| ToolError::new("tool.release_failed", format!("link: {e}")))?;
    let Ok(inside) = target.strip_prefix(&layout.root) else {
        return unmanaged();
    };
    let mut parts = inside.components();
    let (Some(Component::Normal(folder)), rest) = (parts.next(), parts.as_path()) else {
        return unmanaged();
    };
    let folder = layout.root.join(folder);
    let Some(version) = read_marker(&folder, ".orbit-version") else {
        return unmanaged();
    };
    let recorded = read_marker(&folder, ".orbit-binary");
    let rest = rest.to_string_lossy();
    if rest != source && recorded.as_deref() != Some(rest.as_ref()) {
        return unmanaged();
    }
    Ok(Some(Linked {
        version,
        sha256: read_marker(&folder, ".orbit-sha256"),
        folder,
        target,
    }))
}

fn sha256_file(path: &Path) -> std::io::Result<String> {
    let mut file = fs::File::open(path)?;
    let mut hasher = Sha256::new();
    let mut buffer = vec![0u8; 64 * 1024];
    loop {
        let n = file.read(&mut buffer)?;
        if n == 0 {
            break;
        }
        hasher.update(&buffer[..n]);
    }
    Ok(format!("{:x}", hasher.finalize()))
}

/// A folder removed when dropped, unless handed to [`Switched`].
struct Scratch(Option<PathBuf>);

impl Scratch {
    fn switched<'a, S: System>(
        mut self,
        system: &'a S,
        link: &'a Path,
        previous: Option<&'a Linked>,
        unit: Option<&'a str>,
        run: &'a str,
    ) -> Switched<'a, S> {
        let folder = self.0.take().expect("switched takes a live scratch folder");
        Switched {
            system,
            link,
            folder,
            previous,
            unit,
            run,
            committed: false,
            reverted: false,
        }
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        if let Some(path) = &self.0 {
            let _ = fs::remove_dir_all(path);
        }
    }
}

/// Keeps the live link consistent after the switch: on any error before [`Switched::commit`],
/// it reverts the link (if not already reverted) and removes the new version folder only once
/// nothing points into it.
struct Switched<'a, S: System> {
    system: &'a S,
    link: &'a Path,
    folder: PathBuf,
    previous: Option<&'a Linked>,
    unit: Option<&'a str>,
    run: &'a str,
    committed: bool,
    reverted: bool,
}

impl<S: System> Switched<'_, S> {
    fn switch_link_back(&self) -> Result<(), String> {
        if let Some(old) = self.previous {
            let back = self.link.with_extension(format!("back-{}", self.run));
            if let Err(e) = std::os::unix::fs::symlink(&old.target, &back)
                .and_then(|()| fs::rename(&back, self.link))
            {
                let _ = fs::remove_file(&back);
                return Err(format!("link: {e}"));
            }
        } else {
            match fs::remove_file(self.link) {
                Err(e) if e.kind() != std::io::ErrorKind::NotFound => {
                    return Err(format!("link: {e}"));
                }
                _ => {}
            }
        }
        Ok(())
    }

    fn revert(&mut self) -> Result<(), String> {
        self.reverted = true;
        self.switch_link_back()?;
        match self.unit {
            Some(unit) => restart(self.system, unit),
            None => Ok(()),
        }
    }

    fn commit(mut self) {
        self.committed = true;
    }
}

impl<S: System> Drop for Switched<'_, S> {
    fn drop(&mut self) {
        if self.committed {
            return;
        }
        if !self.reverted {
            let _ = self.revert();
        }
        if safe_to_remove_folder(self.link, &self.folder) {
            let _ = fs::remove_dir_all(&self.folder);
        }
    }
}

/// Only removes a rolled-back release folder once `link` is confirmed not to point inside it.
fn safe_to_remove_folder(link: &Path, folder: &Path) -> bool {
    match fs::read_link(link) {
        Ok(target) => !target.starts_with(folder),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => true,
        Err(_) => false,
    }
}

fn answer(
    input: &ToolInput,
    layout: &Layout,
    outcome: &str,
    linked: &Linked,
    unit: Option<&str>,
    restarted: bool,
) -> Value {
    json!({
        "package": input.package,
        "manager": "release",
        "status": "installed",
        "outcome": outcome,
        "installed_version": linked.version,
        "source_sha256": linked.sha256,
        "binary_sha256": sha256_file(&linked.target).ok(),
        "path": layout.link.display().to_string(),
        "unit": unit,
        "restarted": restarted,
        "acquired": outcome == "applied",
    })
}

fn restart<S: System>(system: &S, unit: &str) -> Result<(), String> {
    system.change(
        120,
        &strings(&["/usr/bin/systemctl", "restart", "--", unit]),
    )?;
    let exit = system.exec(
        30,
        &strings(&["/usr/bin/systemctl", "is-active", "--quiet", "--", unit]),
        None,
    )?;
    if exit.success() {
        Ok(())
    } else {
        Err(format!("{unit} is not active after the restart"))
    }
}

/// Installs, updates or converges one release Tool to its pinned version.
/// Downloads `release`'s tarball to `tarball` and checks its SHA-256 before anything is unpacked. The URL goes to curl
/// on standard input, never in its arguments.
pub(crate) fn download<S: System>(
    system: &S,
    release: &ReleaseInput,
    tarball: &Path,
) -> Result<(), ToolError> {
    let config = format!(
        "url = \"{}\"\noutput = \"{}\"\nfail\nsilent\nshow-error\nlocation\nmax-time = 600\nmax-filesize = {MAX_TARBALL_BYTES}\nproto = \"=https\"\n",
        release.url,
        tarball.display()
    );
    let exit = system
        .exec(
            660,
            &strings(&["/usr/bin/curl", "--config", "-"]),
            Some(config.as_bytes()),
        )
        .map_err(|e| ToolError::new("tool.release_download_failed", format!("curl: {e}")))?;
    if !exit.success() {
        return Err(ToolError::new(
            "tool.release_download_failed",
            format!("the download failed (curl exit {:?})", exit.code),
        ));
    }
    let found = sha256_file(tarball)
        .map_err(|e| ToolError::new("tool.release_failed", format!("tarball: {e}")))?;
    if found != release.sha256 {
        return Err(ToolError::new(
            "tool.release_checksum_mismatch",
            format!("the tarball's SHA-256 is {found}, not the pinned one"),
        ));
    }
    Ok(())
}

/// Unpacks `tarball` into `folder` and returns `release.source` in it, which must be an executable file.
pub(crate) fn unpack<S: System>(
    system: &S,
    release: &ReleaseInput,
    tarball: &Path,
    folder: &Path,
) -> Result<PathBuf, ToolError> {
    system
        .change(
            300,
            &[
                "/usr/bin/tar".into(),
                "-xzf".into(),
                tarball.display().to_string(),
                "-C".into(),
                folder.display().to_string(),
                "--no-same-owner".into(),
            ],
        )
        .map_err(|e| {
            ToolError::new(
                "tool.release_layout_mismatch",
                format!("the tarball does not unpack: {e}"),
            )
        })?;
    let binary = folder.join(&release.source);
    let executable = fs::symlink_metadata(&binary)
        .is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0);
    if !executable {
        return Err(ToolError::new(
            "tool.release_layout_mismatch",
            format!("the tarball has no executable {}", release.source),
        ));
    }
    Ok(binary)
}

pub fn write<S: System>(
    apt: &Apt<'_, S>,
    kind: Kind,
    input: &ToolInput,
) -> Result<Value, ToolError> {
    let (system, fs_root, prefix) = (apt.system, apt.root.as_path(), apt.prefix.as_str());
    let release = input
        .release
        .as_ref()
        .ok_or_else(|| ToolError::new("tool.release_invalid", "a release Tool needs release"))?;
    release.validate()?;
    if !valid_package(&input.package) {
        return Err(ToolError::new("tool.package_invalid", "package"));
    }
    input.validate_processes(prefix)?;
    let version = input
        .desired_version
        .as_deref()
        .filter(|v| valid_version(v))
        .ok_or_else(|| {
            ToolError::new(
                "tool.release_invalid",
                "a release Tool needs an exact desired_version",
            )
        })?;
    let layout = layout(fs_root, prefix, &input.package, &release.source);
    let current = linked(&layout, &release.source)?;
    let unit = release.unit.as_deref();
    if let Some(current) = &current {
        if kind == Kind::Install && !input.package_owned {
            return Err(ToolError::new(
                "tool.package_already_installed",
                format!(
                    "{} {} is linked and Orbit does not own it",
                    input.package, current.version
                ),
            ));
        }
        if current.version == version && current.sha256.as_deref() == Some(release.sha256.as_str())
        {
            return Ok(answer(input, &layout, "unchanged", current, unit, false));
        }
    } else if kind == Kind::Update {
        return Err(ToolError::new(
            "tool.version_probe_failed",
            format!("{} is not installed", input.package),
        ));
    }

    // Resolve every dependent Process target before downloading or switching anything.
    let mut targets = resolve_processes(apt, input)?;

    let failed = |what: &str, e: std::io::Error| {
        ToolError::new("tool.release_failed", format!("{what}: {e}"))
    };
    for folder in [&layout.root, layout.link.parent().unwrap_or(Path::new("/"))] {
        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o755)
            .create(folder)
            .map_err(|e| failed("folder", e))?;
    }
    let run = uuid::Uuid::new_v4().simple().to_string();
    let stage_path = layout.root.join(format!(".stage-{run}"));
    fs::DirBuilder::new()
        .mode(0o700)
        .create(&stage_path)
        .map_err(|e| failed("stage", e))?;
    let _stage = Scratch(Some(stage_path.clone()));
    let tarball = stage_path.join("release.tar.gz");

    download(system, release, &tarball)?;

    let folder = layout.root.join(format!("{version}-{}", &run[..12]));
    fs::DirBuilder::new()
        .mode(0o755)
        .create(&folder)
        .map_err(|e| failed("version folder", e))?;
    let new_folder = Scratch(Some(folder.clone()));
    let binary = unpack(system, release, &tarball, &folder)?;
    for (name, value) in [
        (".orbit-version", version),
        (".orbit-binary", release.source.as_str()),
        (".orbit-sha256", release.sha256.as_str()),
    ] {
        write_file(&folder.join(name), format!("{value}\n").as_bytes(), 0o644)
            .map_err(|e| failed("marker", e))?;
    }

    // One rename: a reader finds the old binary or the new one, never neither.
    let next = layout.link.with_extension(format!("next-{run}"));
    std::os::unix::fs::symlink(&binary, &next).map_err(|e| failed("link", e))?;
    if let Err(e) = fs::rename(&next, &layout.link) {
        let _ = fs::remove_file(&next);
        return Err(failed("link", e));
    }
    // Every error after the rename reverts the link (and unit) and drops the new folder only once nothing points at it.
    let mut switched = new_folder.switched(system, &layout.link, current.as_ref(), unit, &run);
    if fs::read_link(&layout.link).ok().as_deref() != Some(binary.as_path()) {
        return Err(ToolError::new(
            "tool.release_link_failed",
            format!("{} does not point at the new binary", layout.link.display()),
        ));
    }
    let restarted = match unit {
        Some(unit) => {
            restart(system, unit).map_err(|e| ToolError::new("tool.release_restart_failed", e))?;
            true
        }
        None => false,
    };
    // Every Process that runs this Tool's program restarts on the new version; one that fails switches the Tool back.
    verify_processes(apt, input, &mut targets, || {
        switched.revert().map_err(Revert::Failed)
    })?;
    switched.commit();

    // Keep the new and the previous version; prune Orbit's other version folders.
    let keep: Vec<PathBuf> = std::iter::once(folder.clone())
        .chain(current.iter().map(|c| c.folder.clone()))
        .collect();
    for entry in fs::read_dir(&layout.root).into_iter().flatten().flatten() {
        let path = entry.path();
        if !keep.contains(&path) && path.join(".orbit-version").is_file() {
            let _ = fs::remove_dir_all(&path);
        }
    }
    let now = Linked {
        version: version.to_owned(),
        folder,
        target: binary,
        sha256: Some(release.sha256.clone()),
    };
    Ok(answer(input, &layout, "applied", &now, unit, restarted))
}

/// Drops the link and Orbit's version folders. A unit is left as it is.
pub fn remove(fs_root: &Path, prefix: &str, input: &ToolInput) -> Result<Value, ToolError> {
    let release = input
        .release
        .as_ref()
        .ok_or_else(|| ToolError::new("tool.release_invalid", "a release Tool needs release"))?;
    release.validate()?;
    let layout = layout(fs_root, prefix, &input.package, &release.source);
    if !input.package_owned {
        return Ok(
            json!({"package": input.package, "manager": "release", "status": "removed", "outcome": "record_only", "package_removed": false}),
        );
    }
    let current = linked(&layout, &release.source)?;
    let failed = |e: std::io::Error| ToolError::new("tool.remove_failed", e.to_string());
    let mut removed = false;
    if current.is_some() {
        fs::remove_file(&layout.link).map_err(failed)?;
        removed = true;
    }
    for entry in fs::read_dir(&layout.root).into_iter().flatten().flatten() {
        let path = entry.path();
        if path.join(".orbit-version").is_file() {
            fs::remove_dir_all(&path).map_err(failed)?;
            removed = true;
        }
    }
    let _ = fs::remove_dir(&layout.root);
    let outcome = if removed { "applied" } else { "unchanged" };
    Ok(
        json!({"package": input.package, "manager": "release", "status": "removed", "outcome": outcome, "package_removed": removed}),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn safe_to_remove_folder_refuses_while_link_points_inside() {
        let root = std::env::temp_dir().join(format!("orbit-safe-rm-{}", uuid::Uuid::new_v4()));
        let old_dir = root.join("1.0.0");
        let new_dir = root.join("1.1.0");
        fs::create_dir_all(&old_dir).unwrap();
        fs::create_dir_all(&new_dir).unwrap();
        let link = root.join("bin");

        assert!(
            safe_to_remove_folder(&link, &new_dir),
            "absent link is safe"
        );

        std::os::unix::fs::symlink(new_dir.join("app"), &link).unwrap();
        assert!(
            !safe_to_remove_folder(&link, &new_dir),
            "link pointing into folder must keep it"
        );

        fs::remove_file(&link).unwrap();
        std::os::unix::fs::symlink(old_dir.join("app"), &link).unwrap();
        assert!(
            safe_to_remove_folder(&link, &new_dir),
            "link pointing to old folder makes new folder safe to remove"
        );

        let _ = fs::remove_dir_all(&root);
    }
}
