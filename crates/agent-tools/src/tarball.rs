//! A pinned release tarball, shared by the `release` Tool Manager ([`crate::release`]) and the agent Tool
//! ([`crate::agent_install`]) on Linux and macOS: the pin's shape, a bounded HTTPS download checked against the pinned
//! SHA-256 before anything is unpacked, and the unpack that must yield the pinned executable.

use std::fs;
use std::io::{self, Read as _};
use std::os::unix::fs::{DirBuilderExt as _, OpenOptionsExt as _, PermissionsExt as _};
use std::path::{Component, Path, PathBuf};
use std::time::Duration;

use orbit_host::System;
use orbit_host::download::{Download, Transport};
use serde::Deserialize;

use crate::ToolError;
use crate::agent_install::runtime::sha256_file;

/// The largest tarball a release download may be.
const MAX_TARBALL_BYTES: u64 = 512 * 1024 * 1024;

/// What the Hub pins for one release Tool version.
#[derive(Clone, Deserialize)]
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
    /// The promoted release manifest entry the pin was taken from, when the Hub pinned it from one. Older pins and
    /// release Tools such as the Conn Server leave it out; `sha256` stays the always-checked integrity guard.
    #[serde(default)]
    pub manifest: Option<ManifestIdentity>,
}

/// A pin's promoted release manifest entry identity (`agent`, `linux-x86_64`), checked when present: the platform
/// before anything is downloaded, the unpacked executable's digest before it can be activated, and the component by the
/// Tool that knows which one it installs.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
pub struct ManifestIdentity {
    /// The manifest entry's component, such as `agent`.
    pub component: String,
    /// The manifest entry's platform, such as `linux-x86_64` or `darwin-arm64`.
    pub platform: String,
    /// The SHA-256 of the executable the archive must unpack, in lower-case hex. It is not the archive's digest: a
    /// signed macOS archive and its executable each have their own.
    #[serde(default)]
    pub binary_sha256: Option<String>,
}

/// This host's platform as a release manifest names it (`linux-x86_64`, `darwin-arm64`).
pub fn host_platform() -> String {
    manifest_platform(std::env::consts::OS, std::env::consts::ARCH)
}

fn manifest_platform(os: &str, arch: &str) -> String {
    match (os, arch) {
        ("macos", "aarch64") => "darwin-arm64".to_owned(),
        ("macos", _) => format!("darwin-{arch}"),
        _ => format!("{os}-{arch}"),
    }
}

fn valid_sha256(sha256: &str) -> bool {
    sha256.len() == 64
        && sha256
            .bytes()
            .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

fn valid_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 64
        && name
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b"_-".contains(&b))
}

impl std::fmt::Debug for ReleaseInput {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("ReleaseInput")
            .field("sha256", &self.sha256)
            .field("source", &self.source)
            .field("unit", &self.unit)
            .field("manifest", &self.manifest)
            .finish_non_exhaustive()
    }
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
        if !valid_sha256(&self.sha256) {
            return invalid("sha256");
        }
        if !valid_source(&self.source) {
            return invalid("source");
        }
        if self.unit.as_deref().is_some_and(|u| !valid_unit(u)) {
            return invalid("unit");
        }
        if let Some(manifest) = &self.manifest {
            if !valid_name(&manifest.component) {
                return invalid("manifest.component");
            }
            if !valid_name(&manifest.platform) {
                return invalid("manifest.platform");
            }
            if manifest
                .binary_sha256
                .as_deref()
                .is_some_and(|sha| !valid_sha256(sha))
            {
                return invalid("manifest.binary_sha256");
            }
        }
        Ok(())
    }

    /// Refuses the pin unless its manifest entry, when it names one, is the `platform` build (this host's
    /// [`host_platform`]) of one of `components` (`None` for a Tool that pins any component). Nothing is downloaded first.
    pub(crate) fn check_manifest(
        &self,
        components: Option<&[&str]>,
        platform: &str,
    ) -> Result<(), ToolError> {
        let Some(manifest) = &self.manifest else {
            return Ok(());
        };
        if let Some(components) = components
            && !components.contains(&manifest.component.as_str())
        {
            return Err(ToolError::new(
                "tool.release_component_mismatch",
                format!(
                    "the pin is a {} build, not {}",
                    manifest.component,
                    components.join(" or ")
                ),
            ));
        }
        if manifest.platform != platform {
            return Err(ToolError::new(
                "tool.release_platform_mismatch",
                format!(
                    "the pin is the {} build, not this host's {platform}",
                    manifest.platform
                ),
            ));
        }
        Ok(())
    }

    /// Refuses the unpacked `binary` unless it has the manifest entry's executable digest, when the pin names one.
    pub(crate) fn check_binary(&self, binary: &Path) -> Result<(), ToolError> {
        let Some(expected) = self
            .manifest
            .as_ref()
            .and_then(|m| m.binary_sha256.as_deref())
        else {
            return Ok(());
        };
        let found = sha256_file(binary)
            .map_err(|e| ToolError::new("tool.release_failed", format!("binary: {e}")))?;
        if found != expected {
            return Err(ToolError::new(
                "tool.release_binary_checksum_mismatch",
                format!("the unpacked executable's SHA-256 is {found}, not the pinned {expected}"),
            ));
        }
        Ok(())
    }
}

/// Downloads `release`'s tarball to `tarball` through the node's egress proxy and checks its SHA-256 before anything is
/// unpacked.
pub fn download<S: System>(
    system: &S,
    release: &ReleaseInput,
    tarball: &Path,
) -> Result<(), ToolError> {
    let request = Download {
        url: &release.url,
        timeout: Duration::from_secs(600),
        max_bytes: MAX_TARBALL_BYTES,
        transport: Transport::Https,
    };
    system
        .download(&request, tarball)
        .map_err(|error| ToolError::new("tool.release_download_failed", error))?;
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

pub(crate) fn executable(path: &Path) -> bool {
    fs::symlink_metadata(path)
        .is_ok_and(|metadata| metadata.is_file() && metadata.permissions().mode() & 0o111 != 0)
}

/// Which symlink entries a tarball may unpack.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Symlinks {
    /// No symlink unpacks (the agent Tool).
    Reject,
    /// A relative symlink unpacks when its target stays inside the unpacked folder (the `release` Tool Manager).
    AllowInRoot,
}

/// Unpacks `tarball` into `folder` and returns `release.source` in it, which must be an executable file that resolves
/// inside `folder`. Only regular files, directories and (as `symlinks` allows) in-folder relative symlinks unpack, all
/// with relative, `..`-free paths, and the unpacked bytes stay under [`MAX_UNPACKED_BYTES`].
pub fn unpack(
    release: &ReleaseInput,
    tarball: &Path,
    folder: &Path,
    symlinks: Symlinks,
) -> Result<PathBuf, ToolError> {
    let mismatch = |what: String| ToolError::new("tool.release_layout_mismatch", what);
    extract(
        Source::new(tarball, Compression::Gzip),
        folder,
        MAX_UNPACKED_BYTES,
        symlinks,
    )
    .map_err(|e| mismatch(format!("the tarball does not unpack: {e}")))?;
    let binary = folder.join(&release.source);
    let resolved = fs::canonicalize(&binary)
        .map_err(|_| mismatch(format!("the tarball has no executable {}", release.source)))?;
    let inside = fs::canonicalize(folder)
        .is_ok_and(|folder| resolved.starts_with(&folder) && resolved != folder);
    if !inside {
        return Err(mismatch(format!(
            "{} resolves outside the unpacked tarball",
            release.source
        )));
    }
    if !executable(&resolved) {
        return Err(mismatch(format!(
            "the tarball has no executable {}",
            release.source
        )));
    }
    release.check_binary(&resolved)?;
    Ok(binary)
}

/// Unpacks the `.tar.gz` `tarball` into the empty folder `folder` with the same bounds and refusals as [`unpack`], for
/// a caller that checks the unpacked layout itself.
///
/// # Errors
///
/// Fails when the tarball cannot be read or holds an entry [`unpack`] refuses: an escaping path, a duplicate path, a
/// link `symlinks` does not allow, a hardlink, device or FIFO, or more content than the unpack bound.
pub fn unpack_tree(tarball: &Path, folder: &Path, symlinks: Symlinks) -> io::Result<()> {
    extract(
        Source::new(tarball, Compression::Gzip),
        folder,
        MAX_UNPACKED_BYTES,
        symlinks,
    )
}

/// How a tarball is compressed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Compression {
    /// `.tar.gz`.
    Gzip,
    /// `.tar.xz`.
    Xz,
}

/// Unpacks `tarball`, whose entries all lie in the one folder `top` (`node-v24.24.0-linux-x64/...`), into the empty
/// folder `folder` without that first part, with the same bounds and refusals as [`unpack_tree`]. A link must stay
/// inside `folder` too.
///
/// # Errors
///
/// Fails when the tarball cannot be read, holds an entry outside `top`, or holds an entry [`unpack_tree`] refuses.
pub fn unpack_tree_under(
    tarball: &Path,
    compression: Compression,
    top: &str,
    folder: &Path,
    symlinks: Symlinks,
) -> io::Result<()> {
    let mut source = Source::new(tarball, compression);
    source.top = Some(Path::new(top));
    extract(source, folder, MAX_UNPACKED_BYTES, symlinks)
}

/// The most memory the XZ decoder may hold for its dictionary, in KiB: 256 MiB, above `xz -9`'s 64 MiB.
const XZ_MEMORY_KIB: u32 = 256 * 1024;

/// A tarball to unpack: its file, compression, and the one top folder every entry must lie in, which is left out.
struct Source<'a> {
    tarball: &'a Path,
    compression: Compression,
    top: Option<&'a Path>,
}

impl<'a> Source<'a> {
    fn new(tarball: &'a Path, compression: Compression) -> Self {
        Self {
            tarball,
            compression,
            top: None,
        }
    }

    fn open(&self) -> io::Result<Box<dyn io::Read>> {
        let file = io::BufReader::new(fs::File::open(self.tarball)?);
        Ok(match self.compression {
            Compression::Gzip => Box::new(flate2::bufread::GzDecoder::new(file)),
            Compression::Xz => Box::new(lzma_rust2::XzReader::new_mem_limit(
                file,
                true,
                XZ_MEMORY_KIB,
            )),
        })
    }
}

/// Unpacks the uncompressed tar stream `stream` into the empty folder `folder` with the same bounds and refusals as
/// [`unpack_tree`], for a caller that decodes the archive itself, such as a Debian package's file system tree.
///
/// # Errors
///
/// Fails when the stream cannot be read, is not a whole tar archive, or holds an entry [`unpack_tree`] refuses.
pub fn unpack_tar_stream(
    stream: impl io::Read,
    folder: &Path,
    symlinks: Symlinks,
) -> io::Result<()> {
    extract_from(stream, None, folder, MAX_UNPACKED_BYTES, symlinks)
}

/// The most bytes a tarball may unpack to, across all its files.
const MAX_UNPACKED_BYTES: u64 = 2 * MAX_TARBALL_BYTES;
/// The most entries a tarball may hold.
const MAX_ENTRIES: usize = 100_000;

/// The symlink target `target` of the link at `relative`, as a path relative to the folder, or `None` when it is not a
/// safe in-folder target. A target is relative, may start with `..` parts (each must stay inside the folder) and then
/// holds only plain names: a `..` after a name would resolve through whatever that name later becomes.
fn safe_link_target(relative: &Path, target: &Path) -> Option<PathBuf> {
    let mut resolved: Vec<_> = relative
        .parent()
        .into_iter()
        .flat_map(Path::components)
        .collect();
    let mut named = false;
    for component in target.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir if !named => {
                resolved.pop()?;
            }
            Component::Normal(_) => {
                named = true;
                resolved.push(component);
            }
            _ => return None,
        }
    }
    (named && !resolved.is_empty()).then(|| resolved.iter().collect())
}

/// Refuses `relative` when it, or any folder on the way to it, is already a symlink in `folder`, so no entry is
/// written through a link.
fn refuse_through_symlink(folder: &Path, relative: &Path) -> io::Result<()> {
    let mut walked = folder.to_path_buf();
    for part in relative.components() {
        walked.push(part);
        match fs::symlink_metadata(&walked) {
            Ok(metadata) if metadata.file_type().is_symlink() => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("entry {} passes through a symlink", relative.display()),
                ));
            }
            Ok(_) => {}
            Err(e) if e.kind() == io::ErrorKind::NotFound => break,
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

/// Unpacks the tarball `source` into the empty folder `folder` ([`extract_from`]).
fn extract(
    source: Source<'_>,
    folder: &Path,
    max_bytes: u64,
    symlinks: Symlinks,
) -> io::Result<()> {
    extract_from(source.open()?, source.top, folder, max_bytes, symlinks)
}

/// Unpacks the uncompressed tar stream `stream` into the empty folder `folder`, without the one folder `top` every
/// entry must lie in when it is given: regular files (mode masked to 0755 at most), directories and, when `symlinks`
/// allows, relative symlinks that stay inside `folder`; every path relative and free of `..`, no entry written through
/// a symlink, no path named twice (a folder may repeat), no regular entry cut short of its recorded size, and at most
/// `max_bytes` of file content in all. Hardlinks, devices and FIFOs never unpack.
fn extract_from(
    stream: impl io::Read,
    top: Option<&Path>,
    folder: &Path,
    max_bytes: u64,
    symlinks: Symlinks,
) -> io::Result<()> {
    let refuse = |what: String| Err(io::Error::new(io::ErrorKind::InvalidData, what));
    let mut archive = tar::Archive::new(stream);
    let mut left = max_bytes;
    let mut seen: std::collections::HashMap<PathBuf, bool> = std::collections::HashMap::new();
    for (count, entry) in archive.entries()?.enumerate() {
        if count >= MAX_ENTRIES {
            return refuse(format!("more than {MAX_ENTRIES} entries"));
        }
        let mut entry = entry?;
        let path = entry.path()?.into_owned();
        let mut relative = PathBuf::new();
        for component in path.components() {
            match component {
                Component::Normal(part) => relative.push(part),
                Component::CurDir => {}
                _ => return refuse(format!("entry {} leaves the folder", path.display())),
            }
        }
        let kind = entry.header().entry_type();
        if let Some(top) = top
            && kind != tar::EntryType::XGlobalHeader
        {
            let Ok(inner) = relative.strip_prefix(top) else {
                return refuse(format!(
                    "entry {} is outside {}",
                    path.display(),
                    top.display()
                ));
            };
            relative = inner.to_path_buf();
            if relative.as_os_str().is_empty() {
                if kind == tar::EntryType::Directory {
                    continue;
                }
                return refuse(format!("entry {} is not a folder", path.display()));
            }
        }
        if kind != tar::EntryType::XGlobalHeader {
            refuse_through_symlink(folder, &relative)?;
            // A path named twice would let a later entry silently replace an earlier one; only folders may repeat.
            let folder_entry = kind == tar::EntryType::Directory;
            if let Some(was_folder) = seen.insert(relative.clone(), folder_entry)
                && !(was_folder && folder_entry)
            {
                return refuse(format!("entry {} appears twice", path.display()));
            }
        }
        match kind {
            tar::EntryType::XGlobalHeader => continue,
            tar::EntryType::Symlink if symlinks == Symlinks::AllowInRoot => {
                if relative.as_os_str().is_empty() {
                    return refuse(format!("entry {} has no name", path.display()));
                }
                let target = entry.link_name()?.map(std::borrow::Cow::into_owned);
                let Some(target) = target else {
                    return refuse(format!("symlink {} has no target", path.display()));
                };
                if safe_link_target(&relative, &target).is_none() {
                    return refuse(format!(
                        "symlink {} points to {}, outside the folder",
                        path.display(),
                        target.display()
                    ));
                }
                let link = folder.join(&relative);
                if let Some(parent) = link.parent() {
                    fs::DirBuilder::new()
                        .recursive(true)
                        .mode(0o755)
                        .create(parent)?;
                }
                std::os::unix::fs::symlink(&target, &link)?;
            }
            tar::EntryType::Directory => {
                if relative.as_os_str().is_empty() {
                    continue;
                }
                fs::DirBuilder::new()
                    .recursive(true)
                    .mode(0o755)
                    .create(folder.join(&relative))?;
            }
            tar::EntryType::Regular | tar::EntryType::Continuous => {
                if relative.as_os_str().is_empty() {
                    return refuse(format!("entry {} has no name", path.display()));
                }
                let target = folder.join(&relative);
                if let Some(parent) = target.parent() {
                    fs::DirBuilder::new()
                        .recursive(true)
                        .mode(0o755)
                        .create(parent)?;
                }
                let mode = entry.header().mode().unwrap_or(0o644) & 0o755;
                let mut file = fs::OpenOptions::new()
                    .write(true)
                    .create(true)
                    .truncate(true)
                    .mode(mode)
                    .custom_flags(libc::O_NOFOLLOW)
                    .open(&target)?;
                let written = io::copy(&mut (&mut entry).take(left.saturating_add(1)), &mut file)?;
                if written > left {
                    return refuse(format!("it unpacks to more than {max_bytes} bytes"));
                }
                if written != entry.size() {
                    return refuse(format!("entry {} is cut short", path.display()));
                }
                left -= written;
                fs::set_permissions(&target, fs::Permissions::from_mode(mode))?;
            }
            other => {
                return refuse(format!(
                    "entry {} is a {other:?}, not a file or folder",
                    path.display()
                ));
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn native_manifest_names_match_published_agent_pins() {
        assert_eq!(manifest_platform("linux", "aarch64"), "linux-aarch64");
        assert_eq!(manifest_platform("macos", "aarch64"), "darwin-arm64");
        assert_eq!(manifest_platform("linux", "x86_64"), "linux-x86_64");
    }

    fn scratch() -> PathBuf {
        let dir = std::env::temp_dir().join(format!("orbit-tarball-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(dir.join("out")).unwrap();
        dir
    }

    /// Writes a `.tar.gz` from `entries` built by `add` and returns its path.
    fn archive(
        dir: &Path,
        add: impl FnOnce(&mut tar::Builder<flate2::write::GzEncoder<fs::File>>),
    ) -> PathBuf {
        let path = dir.join("t.tar.gz");
        let gz = flate2::write::GzEncoder::new(
            fs::File::create(&path).unwrap(),
            flate2::Compression::fast(),
        );
        let mut builder = tar::Builder::new(gz);
        add(&mut builder);
        builder.into_inner().unwrap().finish().unwrap();
        path
    }

    fn file(
        builder: &mut tar::Builder<flate2::write::GzEncoder<fs::File>>,
        name: &str,
        body: &[u8],
    ) {
        let mut header = tar::Header::new_gnu();
        header.set_size(body.len() as u64);
        header.set_mode(0o755);
        header.set_entry_type(tar::EntryType::Regular);
        builder.append_data(&mut header, name, body).unwrap();
    }

    fn release(source: &str) -> ReleaseInput {
        ReleaseInput {
            url: "https://example.test/a.tar.gz".into(),
            sha256: "a".repeat(64),
            source: source.into(),
            unit: None,
            manifest: None,
        }
    }

    #[test]
    fn unpacks_files_and_folders() {
        let dir = scratch();
        let tarball = archive(&dir, |b| file(b, "pkg/orbit-agent", b"agent"));
        let binary = unpack(
            &release("pkg/orbit-agent"),
            &tarball,
            &dir.join("out"),
            Symlinks::Reject,
        )
        .unwrap();
        assert_eq!(fs::read(&binary).unwrap(), b"agent");
        assert_eq!(
            fs::metadata(&binary).unwrap().permissions().mode() & 0o777,
            0o755
        );
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_symlink_entry_is_refused() {
        let dir = scratch();
        let tarball = archive(&dir, |b| {
            let mut header = tar::Header::new_gnu();
            header.set_entry_type(tar::EntryType::Symlink);
            header.set_size(0);
            header.set_mode(0o777);
            b.append_link(&mut header, "orbit-agent", "/usr/bin/true")
                .unwrap();
        });
        let error = unpack(
            &release("orbit-agent"),
            &tarball,
            &dir.join("out"),
            Symlinks::Reject,
        )
        .unwrap_err();
        assert_eq!(error.code, "tool.release_layout_mismatch");
        assert!(error.detail.contains("Symlink"), "{}", error.detail);
        assert!(fs::symlink_metadata(dir.join("out/orbit-agent")).is_err());
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_hardlink_or_escaping_entry_is_refused() {
        let dir = scratch();
        let tarball = archive(&dir, |b| {
            let mut header = tar::Header::new_gnu();
            header.set_entry_type(tar::EntryType::Link);
            header.set_size(0);
            b.append_link(&mut header, "orbit-agent", "../../etc/passwd")
                .unwrap();
        });
        assert!(
            extract(
                Source::new(&tarball, Compression::Gzip),
                &dir.join("out"),
                1 << 20,
                Symlinks::Reject
            )
            .is_err()
        );

        // A raw header lets a `..` path through the builder's own check.
        let tarball = archive(&dir, |b| {
            let mut header = tar::Header::new_old();
            header.as_old_mut().name[..13].copy_from_slice(b"../escaped-ag");
            header.set_size(1);
            header.set_mode(0o644);
            header.set_entry_type(tar::EntryType::Regular);
            header.set_cksum();
            b.append(&header, &b"x"[..]).unwrap();
        });
        let error = extract(
            Source::new(&tarball, Compression::Gzip),
            &dir.join("out"),
            1 << 20,
            Symlinks::Reject,
        )
        .unwrap_err();
        assert!(error.to_string().contains("leaves the folder"), "{error}");
        assert!(!dir.join("escaped-ag").exists());
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_path_named_twice_is_refused_but_a_folder_may_repeat() {
        let dir = scratch();
        let tarball = archive(&dir, |b| {
            file(b, "bin/tool", b"first");
            file(b, "bin/tool", b"second");
        });
        let error = unpack_tree(&tarball, &dir.join("out"), Symlinks::Reject).unwrap_err();
        assert!(error.to_string().contains("appears twice"), "{error}");
        fs::remove_dir_all(dir).unwrap();

        let dir = scratch();
        let tarball = archive(&dir, |b| {
            for _ in 0..2 {
                let mut header = tar::Header::new_gnu();
                header.set_entry_type(tar::EntryType::Directory);
                header.set_size(0);
                header.set_mode(0o755);
                b.append_data(&mut header, "bin/", std::io::empty())
                    .unwrap();
            }
            file(b, "bin/tool", b"tool");
        });
        unpack_tree(&tarball, &dir.join("out"), Symlinks::Reject).unwrap();
        assert_eq!(fs::read(dir.join("out/bin/tool")).unwrap(), b"tool");
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn the_unpacked_size_is_capped() {
        let dir = scratch();
        let tarball = archive(&dir, |b| {
            file(b, "a", &[0; 600]);
            file(b, "b", &[0; 600]);
        });
        let error = extract(
            Source::new(&tarball, Compression::Gzip),
            &dir.join("out"),
            1000,
            Symlinks::Reject,
        )
        .unwrap_err();
        assert!(
            error.to_string().contains("more than 1000 bytes"),
            "{error}"
        );
        assert!(
            extract(
                Source::new(&tarball, Compression::Gzip),
                &dir.join("out"),
                1200,
                Symlinks::Reject
            )
            .is_ok()
        );
        fs::remove_dir_all(dir).unwrap();
    }

    fn link(builder: &mut tar::Builder<flate2::write::GzEncoder<fs::File>>, name: &str, to: &str) {
        let mut header = tar::Header::new_gnu();
        header.set_entry_type(tar::EntryType::Symlink);
        header.set_size(0);
        header.set_mode(0o777);
        builder.append_link(&mut header, name, to).unwrap();
    }

    #[test]
    fn reject_mode_refuses_even_a_safe_internal_symlink() {
        let dir = scratch();
        let tarball = archive(&dir, |b| {
            file(b, "lib/tool", b"tool");
            link(b, "bin/tool", "../lib/tool");
        });
        let error = unpack(
            &release("lib/tool"),
            &tarball,
            &dir.join("out"),
            Symlinks::Reject,
        )
        .unwrap_err();
        assert_eq!(error.code, "tool.release_layout_mismatch");
        assert!(error.detail.contains("Symlink"), "{}", error.detail);
        assert!(fs::symlink_metadata(dir.join("out/bin/tool")).is_err());
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn allow_in_root_accepts_a_safe_internal_symlink() {
        let dir = scratch();
        let tarball = archive(&dir, |b| {
            file(b, "lib/tool", b"tool");
            link(b, "bin/tool", "../lib/tool");
        });
        let binary = unpack(
            &release("bin/tool"),
            &tarball,
            &dir.join("out"),
            Symlinks::AllowInRoot,
        )
        .unwrap();
        assert_eq!(fs::read(&binary).unwrap(), b"tool");
        assert_eq!(
            fs::read_link(dir.join("out/bin/tool")).unwrap(),
            Path::new("../lib/tool")
        );
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn allow_in_root_refuses_escaping_symlinks() {
        for target in [
            "../../etc/passwd",
            "/etc/passwd",
            "../../outside",
            "lib/../../outside",
            "lib/../tool",
        ] {
            let dir = scratch();
            let tarball = archive(&dir, |b| link(b, "bin/tool", target));
            let error = extract(
                Source::new(&tarball, Compression::Gzip),
                &dir.join("out"),
                1 << 20,
                Symlinks::AllowInRoot,
            )
            .unwrap_err();
            assert!(error.to_string().contains("symlink"), "{target}: {error}");
            assert!(fs::symlink_metadata(dir.join("out/bin/tool")).is_err());
            fs::remove_dir_all(dir).unwrap();
        }
    }

    #[test]
    fn allow_in_root_refuses_writing_through_a_symlinked_folder() {
        let dir = scratch();
        fs::create_dir_all(dir.join("out/real")).unwrap();
        let tarball = archive(&dir, |b| {
            link(b, "via", "real");
            file(b, "via/evil", b"x");
        });
        let error = extract(
            Source::new(&tarball, Compression::Gzip),
            &dir.join("out"),
            1 << 20,
            Symlinks::AllowInRoot,
        )
        .unwrap_err();
        assert!(
            error.to_string().contains("passes through a symlink"),
            "{error}"
        );
        assert!(!dir.join("out/real/evil").exists());

        let tarball = archive(&dir, |b| {
            link(b, "dir", "real");
            let mut header = tar::Header::new_gnu();
            header.set_entry_type(tar::EntryType::Directory);
            header.set_size(0);
            header.set_mode(0o755);
            b.append_data(&mut header, "dir/", std::io::empty())
                .unwrap();
        });
        fs::remove_file(dir.join("out/via")).unwrap();
        fs::remove_file(dir.join("out/dir")).ok();
        assert!(
            extract(
                Source::new(&tarball, Compression::Gzip),
                &dir.join("out"),
                1 << 20,
                Symlinks::AllowInRoot
            )
            .is_err()
        );
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn allow_in_root_still_refuses_hardlinks_and_devices() {
        for kind in [
            tar::EntryType::Link,
            tar::EntryType::Char,
            tar::EntryType::Block,
            tar::EntryType::Fifo,
        ] {
            let dir = scratch();
            let tarball = archive(&dir, |b| {
                let mut header = tar::Header::new_gnu();
                header.set_entry_type(kind);
                header.set_size(0);
                if kind == tar::EntryType::Link {
                    b.append_link(&mut header, "x", "y").unwrap();
                } else {
                    b.append_data(&mut header, "x", std::io::empty()).unwrap();
                }
            });
            assert!(
                extract(
                    Source::new(&tarball, Compression::Gzip),
                    &dir.join("out"),
                    1 << 20,
                    Symlinks::AllowInRoot
                )
                .is_err(),
                "{kind:?}"
            );
            fs::remove_dir_all(dir).unwrap();
        }
    }

    type Gz = tar::Builder<flate2::write::GzEncoder<fs::File>>;
    type Add = fn(&mut Gz);

    /// Recompresses the `.tar.gz` at `tarball` as `.tar.xz` with the system `xz`.
    fn xz(tarball: &Path) -> PathBuf {
        let mut tar = Vec::new();
        flate2::read::GzDecoder::new(fs::File::open(tarball).unwrap())
            .read_to_end(&mut tar)
            .unwrap();
        let out = tarball.with_extension("xz");
        let mut child = std::process::Command::new("xz")
            .args(["-c", "-T1"])
            .stdin(std::process::Stdio::piped())
            .stdout(fs::File::create(&out).unwrap())
            .spawn()
            .unwrap();
        std::io::Write::write_all(&mut child.stdin.take().unwrap(), &tar).unwrap();
        assert!(child.wait().unwrap().success());
        out
    }

    #[test]
    fn an_xz_tarball_unpacks_under_its_one_top_folder() {
        let dir = scratch();
        let tarball = xz(&archive(&dir, |b| {
            let mut header = tar::Header::new_gnu();
            header.set_entry_type(tar::EntryType::Directory);
            header.set_size(0);
            header.set_mode(0o755);
            b.append_data(&mut header, "node-v1/", std::io::empty())
                .unwrap();
            file(b, "node-v1/lib/npm-cli.js", b"npm");
            link(b, "node-v1/bin/npm", "../lib/npm-cli.js");
        }));
        let out = dir.join("out");
        unpack_tree_under(
            &tarball,
            Compression::Xz,
            "node-v1",
            &out,
            Symlinks::AllowInRoot,
        )
        .unwrap();
        assert_eq!(fs::read(out.join("bin/npm")).unwrap(), b"npm");
        assert_eq!(
            fs::read_link(out.join("bin/npm")).unwrap(),
            Path::new("../lib/npm-cli.js")
        );
        assert!(!out.join("node-v1").exists());

        // An entry beside the top folder, a link that leaves the folder once the top is gone, and a corrupt stream.
        let refusals: [(Add, &str); 2] = [
            (|b| file(b, "other/x", b"x"), "outside node-v1"),
            (|b| link(b, "node-v1/up", "../x"), "outside the folder"),
        ];
        for (add, why) in refusals {
            let dir = scratch();
            let tarball = xz(&archive(&dir, add));
            let error = unpack_tree_under(
                &tarball,
                Compression::Xz,
                "node-v1",
                &dir.join("out"),
                Symlinks::AllowInRoot,
            )
            .unwrap_err();
            assert!(error.to_string().contains(why), "{error}");
            fs::remove_dir_all(dir).unwrap();
        }
        let mut bytes = fs::read(&tarball).unwrap();
        let middle = bytes.len() / 2;
        bytes[middle] ^= 0xff;
        fs::write(&tarball, bytes).unwrap();
        fs::remove_dir_all(&out).unwrap();
        fs::create_dir(&out).unwrap();
        assert!(
            unpack_tree_under(
                &tarball,
                Compression::Xz,
                "node-v1",
                &out,
                Symlinks::AllowInRoot
            )
            .is_err()
        );
        fs::remove_dir_all(dir).unwrap();
    }
}
