//! The official signed CEF runtime cache (`cef` feature): bounded safe ZIP extraction into a
//! user-private, versioned cache slot, cross-process install locking, and slot and helper
//! verification before load.

use super::*;
use crc32fast::Hasher as Crc32Hasher;
use flate2::read::DeflateDecoder;
use serde::{Deserialize, Serialize};
use sha2::{Digest as _, Sha256};
use std::collections::{BTreeMap, BTreeSet};
use std::fs::{File, OpenOptions};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::Component;
use std::sync::atomic::{AtomicU64, Ordering};

/// Framework directory name inside the CEF archive (`archive::FRAMEWORK_NAME`).
pub(crate) const FRAMEWORK_NAME: &str = "Chromium Embedded Framework.framework";
/// Pseudo-bundle directory wrapping the framework (`archive::RUNTIME_BUNDLE_NAME`).
pub(crate) const RUNTIME_BUNDLE_NAME: &str = "Conn Web.bundle";

/// Separate runtime pseudo-bundle identifier for `Conn Web.bundle`.
const OFFICIAL_WEB_BUNDLE_ID: &str = "dev.hardimpact.conn.web";

/// Cache manifest schema version.
const MANIFEST_SCHEMA_VERSION: u32 = 1;
const MANIFEST_FILE_NAME: &str = "manifest.json";
const NOTICES_DIR_NAME: &str = "notices";

/// Thin arm64 Mach-O constants (little-endian `MH_DYLIB`).
const MH_MAGIC_64_LE: u32 = 0xFEED_FACF;
const CPU_TYPE_ARM64: u32 = 0x0100_000C;
const CPU_SUBTYPE_ARM64_ALL: u32 = 0;
const MH_DYLIB: u32 = 6;
const LC_SEGMENT_64: u32 = 0x19;
const LC_CODE_SIGNATURE: u32 = 0x1D;
const CSMAGIC_EMBEDDED_SIGNATURE: u32 = 0xFADE_0CC0;
const ARM64_PAGE_SIZE: u64 = 16 * 1024;

/// ZIP format signatures and constants.
const ZIP_LOCAL_HEADER_SIG: u32 = 0x0403_4B50;
const ZIP_CENTRAL_HEADER_SIG: u32 = 0x0201_4B50;
const ZIP_EOCD_SIG: u32 = 0x0605_4B50;
const ZIP64_LOCATOR_SIG: u32 = 0x0706_4B50;
const ZIP64_EOCD_SIG: u32 = 0x0606_4B50;
const ZIP_METHOD_STORED: u16 = 0;
const ZIP_METHOD_DEFLATED: u16 = 8;
const ZIP_FLAG_ENCRYPTED: u16 = 0x0001;
const ZIP_FLAG_DATA_DESCRIPTOR: u16 = 0x0008;
const ZIP_CREATE_SYSTEM_UNIX: u8 = 3;
const UNIX_FILE_TYPE_MASK: u32 = 0o17_0000;
const UNIX_S_IFDIR: u32 = 0o04_0000;
const UNIX_S_IFREG: u32 = 0o10_0000;
const UNIX_S_IFLNK: u32 = 0o12_0000;

const DISALLOWED_NESTED_BUNDLE_SUFFIXES: &[&str] = &[
    ".app",
    ".xpc",
    ".framework",
    ".appex",
    ".plugin",
    ".kext",
    ".qlgenerator",
    ".mdimporter",
];

/// Exact native binary specification inside `Chromium Embedded Framework.framework`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct NativeBinarySpec {
    /// Relative path inside `Chromium Embedded Framework.framework/`.
    pub(crate) rel_path: &'static str,
    /// Expected Apple Developer ID signing identifier.
    pub(crate) signing_identifier: &'static str,
    /// Whether this binary is the main framework bundle binary (verified with `--deep`).
    pub(crate) is_framework_main: bool,
}

/// Exact audited native inventory of pinned CEF `156.0.26+g8ea0c73+chromium-156.0.8078.88`
/// (`macosarm64`, matching `mini_sign_chromium_runtime.py`).
pub(crate) const FRAMEWORK_NATIVE_SPECS: &[NativeBinarySpec] = &[
    NativeBinarySpec {
        rel_path: "Libraries/libcef_sandbox.dylib",
        signing_identifier: "org.cef.framework.libcef_sandbox",
        is_framework_main: false,
    },
    NativeBinarySpec {
        rel_path: "Libraries/libvk_swiftshader.dylib",
        signing_identifier: "org.cef.framework.libvk_swiftshader",
        is_framework_main: false,
    },
    NativeBinarySpec {
        rel_path: "Libraries/libvulkan.dylib",
        signing_identifier: "org.cef.framework.libvulkan",
        is_framework_main: false,
    },
    NativeBinarySpec {
        rel_path: "Chromium Embedded Framework",
        signing_identifier: "org.cef.framework",
        is_framework_main: true,
    },
];

/// Exact upstream redistribution notice specification (`mini_sign_chromium_runtime.py`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct NoticeSpec {
    pub(crate) rel_path: &'static str,
    pub(crate) expected_bytes: u64,
    pub(crate) expected_sha256: &'static str,
}

pub(crate) const PRODUCTION_NOTICES: &[NoticeSpec] = &[
    NoticeSpec {
        rel_path: "notices/LICENSE.txt",
        expected_bytes: 1_662,
        expected_sha256: "058c3827ffb827ff3edda471ae7e1bb1d1aa5931985f0126043ccd33409e792f",
    },
    NoticeSpec {
        rel_path: "notices/CREDITS.html",
        expected_bytes: 5_299_626,
        expected_sha256: "8de6e17eb43cce00aea049179433608219423bb2bf41d34c6e651015a88e6d6a",
    },
    NoticeSpec {
        rel_path: "notices/README.txt",
        expected_bytes: 7_512,
        expected_sha256: "033e6018f28ab88f1577a5bc42a01afc0dd270db8a3f1bbf590847ff9e058660",
    },
];

const FRAMEWORK_INFO_PLIST_EXPECTED: &[(&str, &str)] = &[
    ("CFBundleIdentifier", "org.cef.framework"),
    ("CFBundleExecutable", "Chromium Embedded Framework"),
    ("CFBundlePackageType", "FMWK"),
    ("CFBundleShortVersionString", "156.0.26.0"),
    ("CFBundleVersion", "26.0"),
];

const REQUIRED_FRAMEWORK_RESOURCES: &[&str] = &[
    "Libraries/vk_swiftshader_icd.json",
    "Resources/Info.plist",
    "Resources/chrome_100_percent.pak",
    "Resources/chrome_200_percent.pak",
    "Resources/gpu_shader_cache.bin",
    "Resources/icudtl.dat",
    "Resources/resources.pak",
    "Resources/v8_context_snapshot.arm64.bin",
];

/// Verification policy tying archive bounds and expected redistribution notices together.
#[derive(Clone, Copy, Debug)]
pub(crate) struct OfficialPolicy<'a> {
    pub(crate) bounds: ZipBounds,
    pub(crate) notices: &'a [NoticeSpec],
}

impl OfficialPolicy<'static> {
    pub(crate) const PRODUCTION: Self = Self {
        bounds: ZipBounds::PRODUCTION,
        notices: PRODUCTION_NOTICES,
    };
}

/// Verified paths to the two staged official helper binaries inside `Contents/MacOS/`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct OfficialHelperPaths {
    pub(crate) helper_exe: PathBuf,
    pub(crate) renderer_exe: PathBuf,
}

// ---------------------------------------------------------------------------
// Official Cache Layout, Private 0700 Staging & Cross-Process Locking
// ---------------------------------------------------------------------------

/// Dedicated on-disk layout for verified official signed CEF runtimes.
///
/// Deliberately isolated from the dev cache (`<cef_base>/<CEF_VERSION>/`) and
/// ignores `CONN_GPUI_CEF_DIR` / `CONN_GPUI_CEF_PROFILE_DIR` environment overrides.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct OfficialCacheLayout {
    /// Base `~/Library/Application Support/conn-gpui/cef` directory.
    cef_base: PathBuf,
}

impl OfficialCacheLayout {
    pub(crate) fn new(cef_base: impl Into<PathBuf>) -> Self {
        Self {
            cef_base: cef_base.into(),
        }
    }

    /// Resolves the default official CEF base directory without honoring any env override.
    pub(crate) fn default_system() -> Result<Self, WebError> {
        Ok(Self::new(official_cef_root()?))
    }

    pub(crate) fn official_root(&self) -> PathBuf {
        self.cef_base.join("official")
    }

    pub(crate) fn locks_dir(&self) -> PathBuf {
        self.official_root().join("locks")
    }

    pub(crate) fn staging_root(&self) -> PathBuf {
        self.official_root().join("staging")
    }

    /// Immutable version+platform+archive-digest cache slot.
    ///
    /// Reused across Conn upgrades that pin the same CEF version and signed
    /// archive; new CEF versions or re-signed archives occupy sibling slots so
    /// existing caches remain preserved.
    pub(crate) fn slot_dir(&self, config: &OfficialRuntimeConfig) -> PathBuf {
        self.official_root()
            .join(format!("{}-{}", config.cef_version, config.platform))
            .join(&config.archive_sha256)
    }

    pub(crate) fn slot_lock_file(&self, config: &OfficialRuntimeConfig) -> PathBuf {
        let prefix = &config.archive_sha256[..16];
        self.locks_dir().join(format!(
            "{}-{}-{prefix}.lock",
            config.cef_version, config.platform
        ))
    }

    pub(crate) fn conn_web_bundle(&self, config: &OfficialRuntimeConfig) -> PathBuf {
        self.slot_dir(config).join(RUNTIME_BUNDLE_NAME)
    }

    pub(crate) fn framework_dir(&self, config: &OfficialRuntimeConfig) -> PathBuf {
        self.conn_web_bundle(config)
            .join("Contents")
            .join("Frameworks")
            .join(FRAMEWORK_NAME)
    }

    pub(crate) fn framework_binary(&self, config: &OfficialRuntimeConfig) -> PathBuf {
        self.framework_dir(config)
            .join("Chromium Embedded Framework")
    }

    pub(crate) fn notices_dir(&self, config: &OfficialRuntimeConfig) -> PathBuf {
        self.slot_dir(config).join(NOTICES_DIR_NAME)
    }

    pub(crate) fn profile_dir(&self) -> PathBuf {
        self.cef_base.join("profile")
    }

    pub(crate) fn log_file(&self) -> PathBuf {
        self.cef_base.join("cef.log")
    }
}

/// Exclusive cross-process file lock guarding official cache installation.
#[derive(Debug)]
pub(crate) struct CrossProcessInstallLock {
    _file: File,
}

impl CrossProcessInstallLock {
    /// Acquires a blocking exclusive file lock for `config` inside a private `0700` locks dir.
    pub(crate) fn acquire(
        layout: &OfficialCacheLayout,
        config: &OfficialRuntimeConfig,
    ) -> Result<Self, WebError> {
        ensure_private_tree_dir(&layout.cef_base, &layout.official_root())?;
        ensure_private_dir(&layout.locks_dir())?;
        let lock_path = layout.slot_lock_file(config);
        let file = open_nofollow_rw(&lock_path)?;
        file.lock().map_err(|err| {
            WebError::Runtime(format!(
                "failed to acquire official CEF install lock {}: {err}",
                lock_path.display()
            ))
        })?;
        Ok(Self { _file: file })
    }
}

static STAGE_COUNTER: AtomicU64 = AtomicU64::new(0);

/// Private `0700` staging directory that cleans itself up on drop.
#[derive(Debug)]
pub(crate) struct PrivateStagingDir {
    path: PathBuf,
}

impl PrivateStagingDir {
    pub(crate) fn create(layout: &OfficialCacheLayout) -> Result<Self, WebError> {
        ensure_private_tree_dir(&layout.cef_base, &layout.official_root())?;
        ensure_private_dir(&layout.staging_root())?;
        let pid = std::process::id();
        for _ in 0..64 {
            let seq = STAGE_COUNTER.fetch_add(1, Ordering::Relaxed);
            let now = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |d| d.as_nanos());
            let candidate = layout
                .staging_root()
                .join(format!(".stage-{pid}-{now}-{seq}"));
            match create_dir_0700_exclusive(&candidate) {
                Ok(()) => return Ok(Self { path: candidate }),
                Err(err) if err.kind() == io::ErrorKind::AlreadyExists => continue,
                Err(err) => return Err(err.into()),
            }
        }
        Err(WebError::Runtime(
            "failed to allocate unique private staging directory".into(),
        ))
    }

    pub(crate) fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for PrivateStagingDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

#[cfg(unix)]
fn create_dir_0700_exclusive(path: &Path) -> io::Result<()> {
    use std::os::unix::fs::{DirBuilderExt as _, PermissionsExt as _};
    fs::DirBuilder::new().mode(0o700).create(path)?;
    // Explicitly enforce 0700 regardless of process umask.
    fs::set_permissions(path, fs::Permissions::from_mode(0o700))
}

#[cfg(not(unix))]
fn create_dir_0700_exclusive(path: &Path) -> io::Result<()> {
    fs::create_dir(path)
}

#[cfg(unix)]
fn open_nofollow_rw(path: &Path) -> Result<File, WebError> {
    use std::os::unix::fs::{OpenOptionsExt as _, PermissionsExt as _};
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW)
        .open(path)?;
    let meta = file.metadata()?;
    if !meta.file_type().is_file() {
        return Err(WebError::Integrity(format!(
            "lock path {} is not a regular file",
            path.display()
        )));
    }
    let _ = fs::set_permissions(path, fs::Permissions::from_mode(0o600));
    Ok(file)
}

#[cfg(not(unix))]
fn open_nofollow_rw(path: &Path) -> Result<File, WebError> {
    Ok(OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(path)?)
}

#[cfg(unix)]
fn open_create_new_nofollow(path: &Path, mode: u32) -> Result<File, WebError> {
    use std::os::unix::fs::OpenOptionsExt as _;
    Ok(OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(mode)
        .custom_flags(libc::O_NOFOLLOW)
        .open(path)?)
}

#[cfg(not(unix))]
fn open_create_new_nofollow(path: &Path, _mode: u32) -> Result<File, WebError> {
    Ok(OpenOptions::new().write(true).create_new(true).open(path)?)
}

#[cfg(unix)]
fn ensure_private_dir(path: &Path) -> Result<(), WebError> {
    use std::os::unix::fs::{MetadataExt as _, PermissionsExt as _};
    match fs::symlink_metadata(path) {
        Ok(meta) => {
            if !meta.file_type().is_dir() {
                return Err(WebError::Integrity(format!(
                    "expected directory at {}, found symlink or non-directory",
                    path.display()
                )));
            }
            // SAFETY: `geteuid()` is always safe to call.
            let euid = unsafe { libc::geteuid() };
            if meta.uid() != euid {
                return Err(WebError::Integrity(format!(
                    "directory {} is not owned by current user",
                    path.display()
                )));
            }
            let perm = meta.mode() & 0o7777;
            if (perm & 0o7077) != 0 {
                fs::set_permissions(path, fs::Permissions::from_mode(0o700))?;
            }
            Ok(())
        }
        Err(err) if err.kind() == io::ErrorKind::NotFound => {
            create_dir_0700_exclusive(path)?;
            Ok(())
        }
        Err(err) => Err(err.into()),
    }
}

#[cfg(not(unix))]
fn ensure_private_dir(path: &Path) -> Result<(), WebError> {
    fs::create_dir_all(path)?;
    Ok(())
}

/// Ensures `base` exists (creating ancestors if needed without following a symlink at `base`
/// or `target`) and then ensures `target` is a private `0700` directory.
fn ensure_private_tree_dir(base: &Path, target: &Path) -> Result<(), WebError> {
    fs::create_dir_all(base)?;
    reject_symlink_path(base)?;
    ensure_private_dir(target)
}

fn reject_symlink_path(path: &Path) -> Result<(), WebError> {
    let meta = fs::symlink_metadata(path)?;
    if meta.file_type().is_symlink() {
        return Err(WebError::Integrity(format!(
            "refusing symlink in official CEF path: {}",
            path.display()
        )));
    }
    Ok(())
}

#[cfg(unix)]
fn check_owned_safe_dir(path: &Path) -> Result<(), WebError> {
    use std::os::unix::fs::MetadataExt as _;
    let meta = fs::symlink_metadata(path)?;
    if !meta.file_type().is_dir() {
        return Err(WebError::Integrity(format!(
            "official CEF path {} is not a real directory",
            path.display()
        )));
    }
    // SAFETY: `geteuid()` is always safe to call.
    let euid = unsafe { libc::geteuid() };
    if meta.uid() != euid {
        return Err(WebError::Integrity(format!(
            "official CEF directory {} is not owned by current user",
            path.display()
        )));
    }
    let perm = meta.mode() & 0o7777;
    if (perm & 0o7022) != 0 {
        return Err(WebError::Integrity(format!(
            "official CEF directory {} has unsafe permissions 0o{perm:o}",
            path.display()
        )));
    }
    Ok(())
}

#[cfg(not(unix))]
fn check_owned_safe_dir(path: &Path) -> Result<(), WebError> {
    let meta = fs::symlink_metadata(path)?;
    if !meta.file_type().is_dir() {
        return Err(WebError::Integrity(format!(
            "official CEF path {} is not a real directory",
            path.display()
        )));
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Thin arm64 Mach-O Inspection
// ---------------------------------------------------------------------------

#[cfg(test)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct ThinArm64Macho {
    pub(crate) filetype: u32,
    pub(crate) has_code_signature: bool,
}

/// Returns `true` if `data` begins with any Mach-O or universal/fat binary magic.
#[must_use]
pub(crate) fn is_macho_header(data: &[u8]) -> bool {
    if data.len() < 4 {
        return false;
    }
    let magic_be = u32::from_be_bytes([data[0], data[1], data[2], data[3]]);
    if matches!(
        magic_be,
        0xFEED_FACE | 0xCEFA_EDFE | 0xFEED_FACF | 0xCFFA_EDFE | 0xCAFE_BABF | 0xBFBA_FECA
    ) {
        return true;
    }
    if matches!(magic_be, 0xCAFE_BABE | 0xBEBA_FECA) && data.len() >= 8 {
        let nfat = if magic_be == 0xCAFE_BABE {
            u32::from_be_bytes([data[4], data[5], data[6], data[7]])
        } else {
            u32::from_le_bytes([data[4], data[5], data[6], data[7]])
        };
        return (1..=32).contains(&nfat);
    }
    false
}

/// Validates a thin arm64 Mach-O header and load commands (`chromium_runtime.py` parity).
#[cfg(test)]
#[must_use]
pub(crate) fn parse_thin_arm64_macho(data: &[u8]) -> Option<ThinArm64Macho> {
    if data.len() < 32 {
        return None;
    }
    let magic = read_u32_le(data, 0)?;
    let cputype = read_u32_le(data, 4)?;
    let cpusubtype = read_u32_le(data, 8)?;
    let filetype = read_u32_le(data, 12)?;
    let ncmds = read_u32_le(data, 16)?;
    let sizeofcmds = read_u32_le(data, 20)?;
    if magic != MH_MAGIC_64_LE || cputype != CPU_TYPE_ARM64 || cpusubtype != CPU_SUBTYPE_ARM64_ALL {
        return None;
    }
    let header_end = 32usize.checked_add(usize::try_from(sizeofcmds).ok()?)?;
    if header_end > data.len() {
        return None;
    }

    let mut off = 32usize;
    let mut linkedit: Option<(u64, u64)> = None;
    let mut code_sig: Option<(u64, u64)> = None;
    let mut segment_end = 0u64;
    let mut vm_end = 0u64;
    let data_len_u64 = u64::try_from(data.len()).ok()?;

    for idx in 0..ncmds {
        if off.checked_add(8)? > header_end {
            return None;
        }
        let cmd = read_u32_le(data, off)?;
        let cmdsize = usize::try_from(read_u32_le(data, off + 4)?).ok()?;
        if cmdsize < 8 || !cmdsize.is_multiple_of(8) || off.checked_add(cmdsize)? > header_end {
            return None;
        }
        if cmd == LC_SEGMENT_64 {
            if cmdsize < 72 {
                return None;
            }
            let segname = &data[off + 8..off + 24];
            let vmaddr = read_u64_le(data, off + 24)?;
            let vmsize = read_u64_le(data, off + 32)?;
            let fileoff = read_u64_le(data, off + 40)?;
            let filesize = read_u64_le(data, off + 48)?;
            let maxprot = read_u32_le(data, off + 56)?;
            let initprot = read_u32_le(data, off + 60)?;
            let nsects = usize::try_from(read_u32_le(data, off + 64)?).ok()?;
            let expected_cmdsize = 72usize.checked_add(nsects.checked_mul(80)?)?;
            if cmdsize != expected_cmdsize {
                return None;
            }
            let end_off = fileoff.checked_add(filesize)?;
            if fileoff != segment_end
                || !fileoff.is_multiple_of(ARM64_PAGE_SIZE)
                || end_off > data_len_u64
            {
                return None;
            }
            if vmaddr < vm_end || !vmaddr.is_multiple_of(ARM64_PAGE_SIZE) || vmsize < filesize {
                return None;
            }
            vm_end = vmaddr.checked_add(vmsize)?;
            segment_end = end_off;
            if segname == b"__LINKEDIT\0\0\0\0\0\0" {
                if linkedit.is_some() || cmdsize != 72 || initprot != 1 || (maxprot & 1) == 0 {
                    return None;
                }
                linkedit = Some((fileoff, filesize));
            }
        } else if cmd == LC_CODE_SIGNATURE {
            if cmdsize != 16 || idx != ncmds - 1 || off + cmdsize != header_end {
                return None;
            }
            let sig_off = u64::from(read_u32_le(data, off + 8)?);
            let sig_size = u64::from(read_u32_le(data, off + 12)?);
            code_sig = Some((sig_off, sig_size));
        }
        off += cmdsize;
    }
    if off != header_end {
        return None;
    }

    let has_code_signature = if let Some((sig_off, sig_size)) = code_sig {
        let (le_off, le_size) = linkedit?;
        if le_off.checked_add(le_size)? != data_len_u64
            || sig_size < 12
            || sig_off.checked_add(sig_size)? != data_len_u64
            || sig_off < le_off
            || !sig_off.is_multiple_of(16)
        {
            return None;
        }
        let sig_start = usize::try_from(sig_off).ok()?;
        let sb_magic = read_u32_be(data, sig_start)?;
        let sb_len = u64::from(read_u32_be(data, sig_start + 4)?);
        let blob_count = u64::from(read_u32_be(data, sig_start + 8)?);
        if sb_magic != CSMAGIC_EMBEDDED_SIGNATURE
            || blob_count == 0
            || sb_len < 12 + blob_count.checked_mul(8)?
            || sb_len > sig_size
        {
            return None;
        }
        true
    } else {
        false
    };

    Some(ThinArm64Macho {
        filetype,
        has_code_signature,
    })
}

/// Validates a thin arm64 signed `MH_DYLIB` on disk without loading the entire 238 MiB binary
/// into RAM (reads only header + load commands + trailing `LC_CODE_SIGNATURE` SuperBlob header).
fn validate_signed_arm64_dylib_file(path: &Path) -> Result<(), WebError> {
    let mut file = File::open(path)?;
    let file_len = file.metadata()?.len();
    let mut header = [0u8; 32];
    file.read_exact(&mut header).map_err(|_| {
        WebError::Integrity(format!(
            "native binary {} is too small to be a Mach-O",
            path.display()
        ))
    })?;
    let magic = read_u32_le(&header, 0).unwrap_or(0);
    let cputype = read_u32_le(&header, 4).unwrap_or(0);
    let cpusubtype = read_u32_le(&header, 8).unwrap_or(0);
    let filetype = read_u32_le(&header, 12).unwrap_or(0);
    let ncmds = read_u32_le(&header, 16).unwrap_or(0);
    let sizeofcmds = read_u32_le(&header, 20).unwrap_or(0);
    if magic != MH_MAGIC_64_LE
        || cputype != CPU_TYPE_ARM64
        || cpusubtype != CPU_SUBTYPE_ARM64_ALL
        || filetype != MH_DYLIB
    {
        return Err(WebError::Integrity(format!(
            "native binary {} is not a thin arm64 MH_DYLIB",
            path.display()
        )));
    }
    let sizeofcmds_usize = usize::try_from(sizeofcmds).map_err(|_| {
        WebError::Integrity(format!(
            "native binary {} has invalid load-command table size",
            path.display()
        ))
    })?;
    if sizeofcmds_usize > 4 * 1024 * 1024 || 32u64.saturating_add(u64::from(sizeofcmds)) > file_len
    {
        return Err(WebError::Integrity(format!(
            "native binary {} load commands exceed bounds",
            path.display()
        )));
    }
    let mut cmds = vec![0u8; sizeofcmds_usize];
    file.read_exact(&mut cmds)?;

    let mut off = 0usize;
    let mut linkedit: Option<(u64, u64)> = None;
    let mut code_sig: Option<(u64, u64)> = None;
    let mut segment_end = 0u64;
    let mut vm_end = 0u64;

    for idx in 0..ncmds {
        if off.checked_add(8).is_none_or(|end| end > cmds.len()) {
            return Err(WebError::Integrity(format!(
                "native binary {} has truncated load command",
                path.display()
            )));
        }
        let cmd = read_u32_le(&cmds, off).unwrap_or(0);
        let cmdsize = usize::try_from(read_u32_le(&cmds, off + 4).unwrap_or(0)).unwrap_or(0);
        if cmdsize < 8 || !cmdsize.is_multiple_of(8) || off + cmdsize > cmds.len() {
            return Err(WebError::Integrity(format!(
                "native binary {} has malformed load command size",
                path.display()
            )));
        }
        if cmd == LC_SEGMENT_64 {
            if cmdsize < 72 {
                return Err(WebError::Integrity(format!(
                    "native binary {} has truncated LC_SEGMENT_64",
                    path.display()
                )));
            }
            let segname = &cmds[off + 8..off + 24];
            let vmaddr = read_u64_le(&cmds, off + 24).unwrap_or(0);
            let vmsize = read_u64_le(&cmds, off + 32).unwrap_or(0);
            let fileoff = read_u64_le(&cmds, off + 40).unwrap_or(0);
            let filesize = read_u64_le(&cmds, off + 48).unwrap_or(0);
            let maxprot = read_u32_le(&cmds, off + 56).unwrap_or(0);
            let initprot = read_u32_le(&cmds, off + 60).unwrap_or(0);
            let nsects = usize::try_from(read_u32_le(&cmds, off + 64).unwrap_or(0)).unwrap_or(0);
            let expected_cmdsize = nsects
                .checked_mul(80)
                .and_then(|v| v.checked_add(72))
                .ok_or_else(|| {
                    WebError::Integrity(format!(
                        "native binary {} section count overflow",
                        path.display()
                    ))
                })?;
            let end_off = fileoff.checked_add(filesize).ok_or_else(|| {
                WebError::Integrity(format!(
                    "native binary {} segment bounds overflow",
                    path.display()
                ))
            })?;
            if cmdsize != expected_cmdsize
                || fileoff != segment_end
                || !fileoff.is_multiple_of(ARM64_PAGE_SIZE)
                || end_off > file_len
                || vmaddr < vm_end
                || !vmaddr.is_multiple_of(ARM64_PAGE_SIZE)
                || vmsize < filesize
            {
                return Err(WebError::Integrity(format!(
                    "native binary {} has invalid segment layout",
                    path.display()
                )));
            }
            vm_end = vmaddr.checked_add(vmsize).ok_or_else(|| {
                WebError::Integrity(format!("native binary {} vmaddr overflow", path.display()))
            })?;
            segment_end = end_off;
            if segname == b"__LINKEDIT\0\0\0\0\0\0" {
                if linkedit.is_some() || cmdsize != 72 || initprot != 1 || (maxprot & 1) == 0 {
                    return Err(WebError::Integrity(format!(
                        "native binary {} has invalid __LINKEDIT segment",
                        path.display()
                    )));
                }
                linkedit = Some((fileoff, filesize));
            }
        } else if cmd == LC_CODE_SIGNATURE {
            if cmdsize != 16 || idx != ncmds - 1 || off + cmdsize != cmds.len() {
                return Err(WebError::Integrity(format!(
                    "native binary {} has misplaced LC_CODE_SIGNATURE",
                    path.display()
                )));
            }
            let sig_off = u64::from(read_u32_le(&cmds, off + 8).unwrap_or(0));
            let sig_size = u64::from(read_u32_le(&cmds, off + 12).unwrap_or(0));
            code_sig = Some((sig_off, sig_size));
        }
        off += cmdsize;
    }

    if off != cmds.len() {
        return Err(WebError::Integrity(format!(
            "native binary {} load commands did not consume header",
            path.display()
        )));
    }
    let (sig_off, sig_size) = code_sig.ok_or_else(|| {
        WebError::Integrity(format!(
            "native binary {} lacks embedded LC_CODE_SIGNATURE",
            path.display()
        ))
    })?;
    let (le_off, le_size) = linkedit.ok_or_else(|| {
        WebError::Integrity(format!(
            "native binary {} lacks __LINKEDIT segment",
            path.display()
        ))
    })?;
    if le_off.checked_add(le_size) != Some(file_len)
        || sig_size < 12
        || sig_off.checked_add(sig_size) != Some(file_len)
        || sig_off < le_off
        || !sig_off.is_multiple_of(16)
    {
        return Err(WebError::Integrity(format!(
            "native binary {} has invalid LC_CODE_SIGNATURE bounds",
            path.display()
        )));
    }
    file.seek(SeekFrom::Start(sig_off))?;
    let mut sb_hdr = [0u8; 12];
    file.read_exact(&mut sb_hdr)?;
    let sb_magic = read_u32_be(&sb_hdr, 0).unwrap_or(0);
    let sb_len = u64::from(read_u32_be(&sb_hdr, 4).unwrap_or(0));
    let blob_count = u64::from(read_u32_be(&sb_hdr, 8).unwrap_or(0));
    if sb_magic != CSMAGIC_EMBEDDED_SIGNATURE
        || blob_count == 0
        || sb_len < 12 + blob_count.saturating_mul(8)
        || sb_len > sig_size
    {
        return Err(WebError::Integrity(format!(
            "native binary {} has malformed code signature SuperBlob",
            path.display()
        )));
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Bounded Safe ZIP Reader & Extractor
// ---------------------------------------------------------------------------

#[derive(Debug)]
struct ZipCentralEntry {
    name: String,
    flags: u16,
    method: u16,
    crc32: u32,
    compressed_size: u64,
    uncompressed_size: u64,
    local_header_offset: u64,
    unix_mode: u32,
    is_dir: bool,
}

#[derive(Debug)]
struct ExtractionResult {
    files: BTreeMap<String, ManifestFileEntry>,
}

/// Validates `zip_path` (exact byte length and SHA-256 on one open file descriptor)
/// and safely extracts the signed CEF framework and notices into `slot_staging`.
///
/// Produces:
/// - `<slot_staging>/Conn Web.bundle/Contents/Info.plist`
/// - `<slot_staging>/Conn Web.bundle/Contents/Frameworks/Chromium Embedded Framework.framework/...`
/// - `<slot_staging>/notices/{LICENSE.txt,CREDITS.html,README.txt}`
fn extract_signed_zip_safe(
    zip_path: &Path,
    config: &OfficialRuntimeConfig,
    policy: OfficialPolicy<'_>,
    slot_staging: &Path,
) -> Result<ExtractionResult, WebError> {
    let zip_meta = fs::symlink_metadata(zip_path)?;
    if !zip_meta.file_type().is_file() {
        return Err(WebError::Integrity(
            "official CEF ZIP must be a regular non-symlink file".into(),
        ));
    }

    let mut file = File::open(zip_path)?;
    let (actual_bytes, actual_sha256) = hash_file_sha256(&mut file)?;
    if actual_bytes < policy.bounds.min_zip_bytes || actual_bytes > policy.bounds.max_zip_bytes {
        return Err(WebError::Integrity(format!(
            "signed CEF ZIP size {actual_bytes} outside allowed {}..={} bytes",
            policy.bounds.min_zip_bytes, policy.bounds.max_zip_bytes
        )));
    }
    if actual_bytes != config.archive_bytes {
        return Err(WebError::Integrity(format!(
            "signed CEF ZIP size {actual_bytes} does not match Info.plist OrbitCefArchiveBytes {}",
            config.archive_bytes
        )));
    }
    if actual_sha256 != config.archive_sha256 {
        return Err(WebError::Integrity(
            "signed CEF ZIP SHA-256 does not match Info.plist OrbitCefArchiveSha256".into(),
        ));
    }

    // Verify ZIP magic PK\x03\x04 at offset 0.
    file.seek(SeekFrom::Start(0))?;
    let mut magic = [0u8; 4];
    file.read_exact(&mut magic)?;
    if u32::from_le_bytes(magic) != ZIP_LOCAL_HEADER_SIG {
        return Err(WebError::Integrity(
            "signed CEF runtime archive is missing ZIP local file header magic".into(),
        ));
    }

    let (cd_offset, cd_size, total_entries) =
        parse_zip_eocd(&mut file, actual_bytes, policy.bounds)?;
    let entries = parse_zip_central_directory(
        &mut file,
        cd_offset,
        cd_size,
        total_entries,
        &config.package_root,
        policy,
    )?;

    let bundle_contents = slot_staging.join(RUNTIME_BUNDLE_NAME).join("Contents");
    let frameworks_dir = bundle_contents.join("Frameworks");
    let fw_dest_root = frameworks_dir.join(FRAMEWORK_NAME);
    let notices_dest_root = slot_staging.join(NOTICES_DIR_NAME);
    create_dir_tree_0755(&fw_dest_root)?;
    create_dir_tree_0755(&notices_dest_root)?;

    let native_set: BTreeSet<&str> = FRAMEWORK_NATIVE_SPECS.iter().map(|s| s.rel_path).collect();
    let notice_map: BTreeMap<&str, &NoticeSpec> =
        policy.notices.iter().map(|n| (n.rel_path, n)).collect();
    let root_prefix = format!("{}/", config.package_root);
    let fw_prefix = format!("{FRAMEWORK_NAME}/");

    let mut extracted_files: BTreeMap<String, ManifestFileEntry> = BTreeMap::new();
    let mut total_extracted: u64 = 0;

    for entry in &entries {
        if entry.name == config.package_root {
            continue;
        }
        let Some(rel_in_pkg) = entry.name.strip_prefix(&root_prefix) else {
            return Err(WebError::Integrity(format!(
                "ZIP entry {:?} sits outside {}",
                entry.name, config.package_root
            )));
        };

        // Determine destination path inside slot_staging and slot-relative manifest path.
        let (dest_path, slot_rel, expected_exec, expected_notice) = if rel_in_pkg == FRAMEWORK_NAME
        {
            if !entry.is_dir {
                return Err(WebError::Integrity(format!(
                    "{FRAMEWORK_NAME} must be a directory"
                )));
            }
            continue;
        } else if let Some(fw_rel) = rel_in_pkg.strip_prefix(&fw_prefix) {
            let dest = fw_dest_root.join(fw_rel);
            let slot_rel =
                format!("{RUNTIME_BUNDLE_NAME}/Contents/Frameworks/{FRAMEWORK_NAME}/{fw_rel}");
            let is_native = !entry.is_dir && native_set.contains(fw_rel);
            (dest, slot_rel, is_native, None)
        } else if rel_in_pkg == NOTICES_DIR_NAME {
            if !entry.is_dir {
                return Err(WebError::Integrity("notices must be a directory".into()));
            }
            continue;
        } else if let Some(spec) = notice_map.get(rel_in_pkg).copied() {
            if entry.is_dir {
                return Err(WebError::Integrity(format!(
                    "redistribution notice {rel_in_pkg} must be a regular file"
                )));
            }
            let dest = slot_staging.join(rel_in_pkg);
            (dest, rel_in_pkg.to_owned(), false, Some(spec))
        } else {
            return Err(WebError::Integrity(format!(
                "unexpected entry in signed CEF ZIP: {rel_in_pkg:?}"
            )));
        };

        if entry.is_dir {
            create_dir_tree_0755(&dest_path)?;
            continue;
        }

        let perm = entry.unix_mode & 0o777;
        if expected_exec {
            if perm != 0o755 {
                return Err(WebError::Integrity(format!(
                    "native binary {slot_rel} has mode 0o{perm:o}, expected 0o755"
                )));
            }
        } else if (perm & 0o111) != 0 {
            return Err(WebError::Integrity(format!(
                "non-native file {slot_rel} has disallowed execute mode 0o{perm:o}"
            )));
        }

        let payload_offset = verify_zip_local_header(&mut file, entry, cd_offset)?;
        if let Some(parent) = dest_path.parent() {
            create_dir_tree_0755(parent)?;
        }

        let remaining = policy
            .bounds
            .max_extracted_bytes
            .checked_sub(total_extracted)
            .ok_or_else(|| {
                WebError::Integrity("signed CEF ZIP exceeded extracted byte limit".into())
            })?;
        if entry.uncompressed_size > remaining {
            return Err(WebError::Integrity(format!(
                "signed CEF ZIP extracted bytes exceed cap {}",
                policy.bounds.max_extracted_bytes
            )));
        }

        let target_mode = if expected_exec { 0o755 } else { 0o644 };
        let (written_bytes, file_sha256, header_prefix) = extract_zip_member(
            &mut file,
            payload_offset,
            entry,
            &dest_path,
            target_mode,
            remaining,
        )?;
        total_extracted = total_extracted.saturating_add(written_bytes);

        if !expected_exec && is_macho_header(&header_prefix) {
            return Err(WebError::Integrity(format!(
                "unauthorized Mach-O binary in signed CEF ZIP: {slot_rel}"
            )));
        }
        if let Some(notice_spec) = expected_notice
            && (written_bytes != notice_spec.expected_bytes
                || file_sha256 != notice_spec.expected_sha256)
        {
            return Err(WebError::Integrity(format!(
                "redistribution notice {} size/SHA-256 mismatch",
                notice_spec.rel_path
            )));
        }

        extracted_files.insert(
            slot_rel,
            ManifestFileEntry {
                bytes: written_bytes,
                sha256: file_sha256,
                mode: target_mode,
            },
        );
    }

    // Write minimal non-launchable `Conn Web.bundle/Contents/Info.plist`.
    let web_plist_bytes = official_runtime_bundle_plist(OFFICIAL_WEB_BUNDLE_ID);
    let web_plist_path = bundle_contents.join("Info.plist");
    let mut plist_file = open_create_new_nofollow(&web_plist_path, 0o644)?;
    plist_file.write_all(web_plist_bytes.as_bytes())?;
    plist_file.sync_all()?;
    set_unix_mode(&web_plist_path, 0o644)?;
    let web_plist_sha256 = hex(&Sha256::digest(web_plist_bytes.as_bytes()));
    extracted_files.insert(
        format!("{RUNTIME_BUNDLE_NAME}/Contents/Info.plist"),
        ManifestFileEntry {
            bytes: web_plist_bytes.len() as u64,
            sha256: web_plist_sha256,
            mode: 0o644,
        },
    );

    Ok(ExtractionResult {
        files: extracted_files,
    })
}

fn parse_zip_eocd(
    file: &mut File,
    file_len: u64,
    bounds: ZipBounds,
) -> Result<(u64, u64, usize), WebError> {
    if file_len < 22 {
        return Err(WebError::Integrity(
            "ZIP archive truncated (< 22 bytes)".into(),
        ));
    }
    let tail_len = usize::try_from(file_len.min(65_557)).unwrap_or(65_557);
    let tail_start = file_len - tail_len as u64;
    file.seek(SeekFrom::Start(tail_start))?;
    let mut tail = vec![0u8; tail_len];
    file.read_exact(&mut tail)?;

    let mut eocd_pos: Option<usize> = None;
    for pos in (0..=tail_len - 22).rev() {
        if read_u32_le(&tail, pos) == Some(ZIP_EOCD_SIG) {
            let comment_len = usize::from(read_u16_le(&tail, pos + 20).unwrap_or(u16::MAX));
            if pos + 22 + comment_len == tail_len {
                eocd_pos = Some(pos);
                break;
            }
        }
    }
    let eocd_rel = eocd_pos
        .ok_or_else(|| WebError::Integrity("ZIP archive missing valid EOCD record".into()))?;
    let eocd_abs = tail_start + eocd_rel as u64;

    let disk_num = read_u16_le(&tail, eocd_rel + 4).unwrap_or(u16::MAX);
    let cd_disk = read_u16_le(&tail, eocd_rel + 6).unwrap_or(u16::MAX);
    let entries_on_disk = u64::from(read_u16_le(&tail, eocd_rel + 8).unwrap_or(0));
    let entries_total = u64::from(read_u16_le(&tail, eocd_rel + 10).unwrap_or(0));
    let mut cd_size = u64::from(read_u32_le(&tail, eocd_rel + 12).unwrap_or(0));
    let mut cd_offset = u64::from(read_u32_le(&tail, eocd_rel + 16).unwrap_or(0));
    let mut total_entries_u64 = entries_total;

    if disk_num != 0 || cd_disk != 0 {
        return Err(WebError::Integrity(
            "multi-disk ZIP archives are not supported".into(),
        ));
    }

    // Handle ZIP64 EOCD locator immediately preceding EOCD when sentinel fields are present.
    let needs_zip64 = entries_on_disk == u64::from(u16::MAX)
        || entries_total == u64::from(u16::MAX)
        || cd_size == u64::from(u32::MAX)
        || cd_offset == u64::from(u32::MAX);
    if needs_zip64 {
        if eocd_abs < 20 {
            return Err(WebError::Integrity("truncated ZIP64 EOCD locator".into()));
        }
        file.seek(SeekFrom::Start(eocd_abs - 20))?;
        let mut loc = [0u8; 20];
        file.read_exact(&mut loc)?;
        if read_u32_le(&loc, 0) != Some(ZIP64_LOCATOR_SIG) {
            return Err(WebError::Integrity("missing ZIP64 EOCD locator".into()));
        }
        let z64_disk = read_u32_le(&loc, 4).unwrap_or(u32::MAX);
        let z64_off = read_u64_le(&loc, 8).unwrap_or(u64::MAX);
        let z64_disks = read_u32_le(&loc, 16).unwrap_or(0);
        if z64_disk != 0 || z64_disks != 1 || z64_off.saturating_add(56) > eocd_abs - 20 {
            return Err(WebError::Integrity("invalid ZIP64 EOCD locator".into()));
        }
        file.seek(SeekFrom::Start(z64_off))?;
        let mut z64 = [0u8; 56];
        file.read_exact(&mut z64)?;
        if read_u32_le(&z64, 0) != Some(ZIP64_EOCD_SIG) {
            return Err(WebError::Integrity("invalid ZIP64 EOCD signature".into()));
        }
        let z64_entries_disk = read_u64_le(&z64, 24).unwrap_or(0);
        let z64_entries_total = read_u64_le(&z64, 32).unwrap_or(0);
        if z64_entries_disk != z64_entries_total {
            return Err(WebError::Integrity(
                "ZIP64 disk/total entry count mismatch".into(),
            ));
        }
        total_entries_u64 = z64_entries_total;
        cd_size = read_u64_le(&z64, 40).unwrap_or(0);
        cd_offset = read_u64_le(&z64, 48).unwrap_or(0);
    } else if entries_on_disk != entries_total {
        return Err(WebError::Integrity(
            "ZIP disk/total entry count mismatch".into(),
        ));
    }

    if total_entries_u64 == 0 || total_entries_u64 > bounds.max_entries as u64 {
        return Err(WebError::Integrity(format!(
            "ZIP entry count {total_entries_u64} outside 1..={}",
            bounds.max_entries
        )));
    }
    if cd_size > bounds.max_central_dir_bytes {
        return Err(WebError::Integrity(format!(
            "ZIP central directory size {cd_size} exceeds cap {}",
            bounds.max_central_dir_bytes
        )));
    }
    if cd_offset
        .checked_add(cd_size)
        .is_none_or(|end| end > eocd_abs)
    {
        return Err(WebError::Integrity(
            "ZIP central directory bounds extend past EOCD".into(),
        ));
    }
    let total_entries = usize::try_from(total_entries_u64)
        .map_err(|_| WebError::Integrity("ZIP entry count overflow".into()))?;
    Ok((cd_offset, cd_size, total_entries))
}

fn parse_zip_central_directory(
    file: &mut File,
    cd_offset: u64,
    cd_size: u64,
    total_entries: usize,
    package_root: &str,
    policy: OfficialPolicy<'_>,
) -> Result<Vec<ZipCentralEntry>, WebError> {
    let cd_len = usize::try_from(cd_size)
        .map_err(|_| WebError::Integrity("ZIP central directory size overflow".into()))?;
    file.seek(SeekFrom::Start(cd_offset))?;
    let mut cd = vec![0u8; cd_len];
    file.read_exact(&mut cd)?;

    let root_prefix = format!("{package_root}/");
    let mut entries = Vec::with_capacity(total_entries);
    let mut seen_lower: BTreeSet<String> = BTreeSet::new();
    let mut seen_dirs: BTreeSet<String> = BTreeSet::new();
    let mut seen_files: BTreeSet<String> = BTreeSet::new();
    let mut pos = 0usize;

    for _ in 0..total_entries {
        if pos.checked_add(46).is_none_or(|end| end > cd.len()) {
            return Err(WebError::Integrity(
                "truncated ZIP central directory header".into(),
            ));
        }
        if read_u32_le(&cd, pos) != Some(ZIP_CENTRAL_HEADER_SIG) {
            return Err(WebError::Integrity(
                "invalid ZIP central directory entry signature".into(),
            ));
        }
        let version_made_by = read_u16_le(&cd, pos + 4).unwrap_or(0);
        let create_system = (version_made_by >> 8) as u8;
        let flags = read_u16_le(&cd, pos + 8).unwrap_or(0);
        let method = read_u16_le(&cd, pos + 10).unwrap_or(u16::MAX);
        let crc32 = read_u32_le(&cd, pos + 16).unwrap_or(0);
        let mut comp_size = u64::from(read_u32_le(&cd, pos + 20).unwrap_or(0));
        let mut uncomp_size = u64::from(read_u32_le(&cd, pos + 24).unwrap_or(0));
        let name_len = usize::from(read_u16_le(&cd, pos + 28).unwrap_or(0));
        let extra_len = usize::from(read_u16_le(&cd, pos + 30).unwrap_or(0));
        let comment_len = usize::from(read_u16_le(&cd, pos + 32).unwrap_or(0));
        let external_attr = read_u32_le(&cd, pos + 38).unwrap_or(0);
        let mut local_offset = u64::from(read_u32_le(&cd, pos + 42).unwrap_or(0));

        let name_start = pos + 46;
        let extra_start = name_start
            .checked_add(name_len)
            .ok_or_else(|| WebError::Integrity("ZIP header offset overflow".into()))?;
        let comment_start = extra_start
            .checked_add(extra_len)
            .ok_or_else(|| WebError::Integrity("ZIP header offset overflow".into()))?;
        let next_pos = comment_start
            .checked_add(comment_len)
            .ok_or_else(|| WebError::Integrity("ZIP header offset overflow".into()))?;
        if next_pos > cd.len() {
            return Err(WebError::Integrity(
                "truncated ZIP central directory variable fields".into(),
            ));
        }

        let raw_name = std::str::from_utf8(&cd[name_start..extra_start])
            .map_err(|_| WebError::Integrity("ZIP entry filename is not valid UTF-8".into()))?;
        let extra = &cd[extra_start..comment_start];
        apply_zip64_extra(extra, &mut uncomp_size, &mut comp_size, &mut local_offset)?;

        if (flags & ZIP_FLAG_ENCRYPTED) != 0 {
            return Err(WebError::Integrity(format!(
                "encrypted ZIP entry is forbidden: {raw_name:?}"
            )));
        }
        if method != ZIP_METHOD_STORED && method != ZIP_METHOD_DEFLATED {
            return Err(WebError::Integrity(format!(
                "unsupported ZIP compression method {method} for {raw_name:?}"
            )));
        }
        if create_system != ZIP_CREATE_SYSTEM_UNIX {
            return Err(WebError::Integrity(format!(
                "ZIP entry {raw_name:?} lacks Unix create_system (got {create_system})"
            )));
        }

        let unix_mode = external_attr >> 16;
        let ftype = unix_mode & UNIX_FILE_TYPE_MASK;
        let is_dir = ftype == UNIX_S_IFDIR;
        let is_reg = ftype == UNIX_S_IFREG;
        if ftype == UNIX_S_IFLNK {
            return Err(WebError::Integrity(format!(
                "symlink entry is forbidden in signed CEF ZIP: {raw_name:?}"
            )));
        }
        if !is_dir && !is_reg {
            return Err(WebError::Integrity(format!(
                "disallowed Unix file type 0o{ftype:o} in signed CEF ZIP: {raw_name:?}"
            )));
        }
        if is_dir && (uncomp_size != 0 || comp_size != 0) {
            return Err(WebError::Integrity(format!(
                "directory ZIP entry carries payload: {raw_name:?}"
            )));
        }
        if !is_dir && raw_name.ends_with('/') {
            return Err(WebError::Integrity(format!(
                "non-directory ZIP entry ends with '/': {raw_name:?}"
            )));
        }

        let norm = validate_archive_rel_path(raw_name)?;
        if norm != package_root && !norm.starts_with(&root_prefix) {
            return Err(WebError::Integrity(format!(
                "ZIP entry {norm:?} sits outside pinned root {package_root:?}"
            )));
        }
        if norm == package_root && !is_dir {
            return Err(WebError::Integrity(format!(
                "ZIP root {package_root:?} must be a directory"
            )));
        }

        let lower = norm.to_ascii_lowercase();
        if !seen_lower.insert(lower) {
            return Err(WebError::Integrity(format!(
                "duplicate or case-colliding ZIP entry: {norm:?}"
            )));
        }
        validate_unix_mode(&norm, unix_mode, is_dir)?;

        if let Some(rel) = norm.strip_prefix(&root_prefix) {
            // Check nested bundle and ancestor/child collisions.
            let segs: Vec<&str> = rel.split('/').collect();
            for i in 1..segs.len() {
                let parent = segs[..i].join("/");
                if seen_files.contains(&parent) {
                    return Err(WebError::Integrity(format!(
                        "ZIP entry {rel:?} collides with file ancestor {parent:?}"
                    )));
                }
                seen_dirs.insert(parent);
            }
            if is_dir {
                if seen_files.contains(rel) {
                    return Err(WebError::Integrity(format!(
                        "ZIP directory {rel:?} collides with file entry"
                    )));
                }
                seen_dirs.insert(rel.to_owned());
            } else {
                if seen_dirs.contains(rel) {
                    return Err(WebError::Integrity(format!(
                        "ZIP file {rel:?} collides with directory entry"
                    )));
                }
                seen_files.insert(rel.to_owned());
            }
        }

        if uncomp_size > policy.bounds.max_extracted_bytes {
            return Err(WebError::Integrity(format!(
                "ZIP entry {norm:?} uncompressed size exceeds cap {}",
                policy.bounds.max_extracted_bytes
            )));
        }

        entries.push(ZipCentralEntry {
            name: norm,
            flags,
            method,
            crc32,
            compressed_size: comp_size,
            uncompressed_size: uncomp_size,
            local_header_offset: local_offset,
            unix_mode,
            is_dir,
        });
        pos = next_pos;
    }

    if pos != cd.len() {
        return Err(WebError::Integrity(
            "unexpected trailing bytes in ZIP central directory".into(),
        ));
    }

    Ok(entries)
}

fn apply_zip64_extra(
    extra: &[u8],
    uncomp_size: &mut u64,
    comp_size: &mut u64,
    local_offset: &mut u64,
) -> Result<(), WebError> {
    let need_uncomp = *uncomp_size == u64::from(u32::MAX);
    let need_comp = *comp_size == u64::from(u32::MAX);
    let need_off = *local_offset == u64::from(u32::MAX);
    if !need_uncomp && !need_comp && !need_off {
        return Ok(());
    }
    let mut off = 0usize;
    while off + 4 <= extra.len() {
        let header_id = read_u16_le(extra, off).unwrap_or(0);
        let data_size = usize::from(read_u16_le(extra, off + 2).unwrap_or(0));
        off += 4;
        if off + data_size > extra.len() {
            return Err(WebError::Integrity("truncated ZIP extra field".into()));
        }
        if header_id == 0x0001 {
            let block = &extra[off..off + data_size];
            let mut bpos = 0usize;
            if need_uncomp {
                *uncomp_size = read_u64_le(block, bpos).ok_or_else(|| {
                    WebError::Integrity("truncated ZIP64 uncompressed size".into())
                })?;
                bpos += 8;
            }
            if need_comp {
                *comp_size = read_u64_le(block, bpos)
                    .ok_or_else(|| WebError::Integrity("truncated ZIP64 compressed size".into()))?;
                bpos += 8;
            }
            if need_off {
                *local_offset = read_u64_le(block, bpos)
                    .ok_or_else(|| WebError::Integrity("truncated ZIP64 local offset".into()))?;
            }
            return Ok(());
        }
        off += data_size;
    }
    Err(WebError::Integrity(
        "ZIP entry uses 0xFFFFFFFF sentinel without ZIP64 extra field".into(),
    ))
}

fn verify_zip_local_header(
    file: &mut File,
    entry: &ZipCentralEntry,
    cd_offset: u64,
) -> Result<u64, WebError> {
    if entry.local_header_offset.saturating_add(30) > cd_offset {
        return Err(WebError::Integrity(format!(
            "ZIP local header offset out of bounds for {:?}",
            entry.name
        )));
    }
    file.seek(SeekFrom::Start(entry.local_header_offset))?;
    let mut hdr = [0u8; 30];
    file.read_exact(&mut hdr)?;
    if read_u32_le(&hdr, 0) != Some(ZIP_LOCAL_HEADER_SIG) {
        return Err(WebError::Integrity(format!(
            "missing ZIP local header magic for {:?}",
            entry.name
        )));
    }
    let local_flags = read_u16_le(&hdr, 6).unwrap_or(0);
    let local_method = read_u16_le(&hdr, 8).unwrap_or(u16::MAX);
    let local_crc = read_u32_le(&hdr, 14).unwrap_or(0);
    let local_comp = u64::from(read_u32_le(&hdr, 18).unwrap_or(0));
    let local_uncomp = u64::from(read_u32_le(&hdr, 22).unwrap_or(0));
    let local_name_len = usize::from(read_u16_le(&hdr, 26).unwrap_or(0));
    let local_extra_len = usize::from(read_u16_le(&hdr, 28).unwrap_or(0));

    let payload_offset = entry
        .local_header_offset
        .checked_add(30)
        .and_then(|v| v.checked_add(local_name_len as u64))
        .and_then(|v| v.checked_add(local_extra_len as u64))
        .ok_or_else(|| WebError::Integrity("ZIP local header offset overflow".into()))?;
    if payload_offset
        .checked_add(entry.compressed_size)
        .is_none_or(|end| end > cd_offset)
    {
        return Err(WebError::Integrity(format!(
            "ZIP member payload overlaps central directory for {:?}",
            entry.name
        )));
    }

    let mut local_name_bytes = vec![0u8; local_name_len];
    file.read_exact(&mut local_name_bytes)?;
    let local_name = std::str::from_utf8(&local_name_bytes).map_err(|_| {
        WebError::Integrity(format!(
            "ZIP local filename is not valid UTF-8 for {:?}",
            entry.name
        ))
    })?;
    let expected_raw = if entry.is_dir {
        format!("{}/", entry.name)
    } else {
        entry.name.clone()
    };
    if local_name != expected_raw && local_name.trim_end_matches('/') != entry.name {
        return Err(WebError::Integrity(format!(
            "ZIP local filename {local_name:?} disagrees with central directory {:?}",
            entry.name
        )));
    }
    if local_method != entry.method
        || (local_flags & ZIP_FLAG_ENCRYPTED) != (entry.flags & ZIP_FLAG_ENCRYPTED)
    {
        return Err(WebError::Integrity(format!(
            "ZIP local/central method or encryption mismatch for {:?}",
            entry.name
        )));
    }
    if (local_flags & ZIP_FLAG_DATA_DESCRIPTOR) == 0 {
        let comp_ok = local_comp == u64::from(u32::MAX) || local_comp == entry.compressed_size;
        let uncomp_ok =
            local_uncomp == u64::from(u32::MAX) || local_uncomp == entry.uncompressed_size;
        if local_crc != entry.crc32 || !comp_ok || !uncomp_ok {
            return Err(WebError::Integrity(format!(
                "ZIP local/central CRC or size mismatch for {:?}",
                entry.name
            )));
        }
    }
    Ok(payload_offset)
}

fn extract_zip_member(
    file: &mut File,
    payload_offset: u64,
    entry: &ZipCentralEntry,
    dest_path: &Path,
    mode: u32,
    remaining_cap: u64,
) -> Result<(u64, String, Vec<u8>), WebError> {
    file.seek(SeekFrom::Start(payload_offset))?;
    let compressed_reader = file.take(entry.compressed_size);
    let mut out = open_create_new_nofollow(dest_path, mode)?;
    let mut crc = Crc32Hasher::new();
    let mut sha = Sha256::new();
    let mut header_prefix = Vec::with_capacity(8);
    let mut written: u64 = 0;

    let copy_bounded = |reader: &mut dyn Read,
                        out: &mut File,
                        crc: &mut Crc32Hasher,
                        sha: &mut Sha256,
                        header_prefix: &mut Vec<u8>,
                        written: &mut u64|
     -> Result<(), WebError> {
        let mut buf = [0u8; 64 * 1024];
        loop {
            let n = reader.read(&mut buf)?;
            if n == 0 {
                break;
            }
            *written = written.saturating_add(n as u64);
            if *written > remaining_cap || *written > entry.uncompressed_size {
                return Err(WebError::Integrity(format!(
                    "ZIP member {:?} decompressed payload exceeded declared or global cap",
                    entry.name
                )));
            }
            if header_prefix.len() < 8 {
                let take = (8 - header_prefix.len()).min(n);
                header_prefix.extend_from_slice(&buf[..take]);
            }
            crc.update(&buf[..n]);
            sha.update(&buf[..n]);
            out.write_all(&buf[..n])?;
        }
        Ok(())
    };

    match entry.method {
        ZIP_METHOD_STORED => {
            let mut bounded = compressed_reader;
            copy_bounded(
                &mut bounded,
                &mut out,
                &mut crc,
                &mut sha,
                &mut header_prefix,
                &mut written,
            )?;
        }
        ZIP_METHOD_DEFLATED => {
            let mut decoder = DeflateDecoder::new(compressed_reader);
            copy_bounded(
                &mut decoder,
                &mut out,
                &mut crc,
                &mut sha,
                &mut header_prefix,
                &mut written,
            )?;
        }
        other => {
            return Err(WebError::Integrity(format!(
                "unsupported ZIP compression method {other}"
            )));
        }
    }

    if written != entry.uncompressed_size {
        return Err(WebError::Integrity(format!(
            "ZIP member {:?} decompressed size {written} != declared {}",
            entry.name, entry.uncompressed_size
        )));
    }
    let actual_crc = crc.finalize();
    if actual_crc != entry.crc32 {
        return Err(WebError::Integrity(format!(
            "ZIP member {:?} CRC-32 mismatch (0x{actual_crc:08x} != 0x{:08x})",
            entry.name, entry.crc32
        )));
    }
    out.sync_all()?;
    set_unix_mode(dest_path, mode)?;
    Ok((written, hex(&sha.finalize()), header_prefix))
}

fn validate_archive_rel_path(raw: &str) -> Result<String, WebError> {
    if raw.contains('\0') || raw.contains('\\') {
        return Err(WebError::Integrity(format!(
            "unsafe path character in archive entry {raw:?}"
        )));
    }
    if raw.bytes().any(|b| b < 0x20 || b == 0x7F) {
        return Err(WebError::Integrity(format!(
            "control character in archive entry {raw:?}"
        )));
    }
    if raw.starts_with('/') {
        return Err(WebError::Integrity(format!(
            "absolute path not allowed in archive: {raw:?}"
        )));
    }
    let norm = raw.trim_end_matches('/');
    if norm.is_empty() {
        return Err(WebError::Integrity(format!("empty archive path: {raw:?}")));
    }
    for seg in norm.split('/') {
        if seg.is_empty()
            || seg == "."
            || seg == ".."
            || seg == "__MACOSX"
            || seg == ".DS_Store"
            || seg.starts_with("._")
        {
            return Err(WebError::Integrity(format!(
                "unsafe or disallowed path segment {seg:?} in {raw:?}"
            )));
        }
    }
    // Also verify Rust's Path component view sees only Normal components.
    for comp in Path::new(norm).components() {
        if !matches!(comp, Component::Normal(_)) {
            return Err(WebError::Integrity(format!(
                "non-normal path component in {raw:?}"
            )));
        }
    }
    Ok(norm.to_owned())
}

fn validate_unix_mode(label: &str, mode: u32, is_dir: bool) -> Result<u32, WebError> {
    let perm = mode & 0o7777;
    if (perm & 0o7000) != 0 {
        return Err(WebError::Integrity(format!(
            "{label}: setuid/setgid/sticky mode 0o{perm:o} is not allowed"
        )));
    }
    if (perm & 0o022) != 0 {
        return Err(WebError::Integrity(format!(
            "{label}: group/world-writable mode 0o{perm:o} is not allowed"
        )));
    }
    if is_dir {
        if (perm & 0o777) != 0o755 {
            return Err(WebError::Integrity(format!(
                "{label}: directory mode 0o{perm:o}, expected 0o755"
            )));
        }
    } else if (perm & 0o444) != 0o444 {
        return Err(WebError::Integrity(format!(
            "{label}: file mode 0o{perm:o} is not readable"
        )));
    }
    Ok(perm)
}

fn create_dir_tree_0755(path: &Path) -> Result<(), WebError> {
    if path.exists() {
        reject_symlink_path(path)?;
        return Ok(());
    }
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
        && !parent.exists()
    {
        create_dir_tree_0755(parent)?;
    }
    match fs::create_dir(path) {
        Ok(()) => set_unix_mode(path, 0o755),
        Err(err) if err.kind() == io::ErrorKind::AlreadyExists => {
            reject_symlink_path(path)?;
            Ok(())
        }
        Err(err) => Err(err.into()),
    }
}

fn official_runtime_bundle_plist(bundle_id: &str) -> String {
    format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>CFBundleIdentifier</key><string>{bundle_id}</string>
  <key>CFBundleInfoDictionaryVersion</key><string>6.0</string>
  <key>CFBundleName</key><string>Conn Web</string>
  <key>CFBundlePackageType</key><string>BNDL</string>
  <key>CFBundleShortVersionString</key><string>1.0</string>
  <key>CFBundleVersion</key><string>1</string>
</dict>
</plist>
"#
    )
}

// ---------------------------------------------------------------------------
// Sealed Cache Manifest, Install, Reuse Verification & Helper Verification
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct ManifestFileEntry {
    bytes: u64,
    sha256: String,
    mode: u32,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct OfficialCacheManifest {
    schema_version: u32,
    cef_version: String,
    platform: String,
    archive_sha256: String,
    archive_bytes: u64,
    package_root: String,
    target_cdhashes: BTreeMap<String, String>,
    files: BTreeMap<String, ManifestFileEntry>,
}

/// Depth of file-content hashing during cache reuse verification.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ReuseHashMode {
    /// Hash unsealed files (`Info.plist`, `notices/*`, `_CodeSignature/CodeResources`)
    /// and rely on `codesign --verify --strict` + `CDHash` binding for the
    /// framework Mach-Os and sealed resources.
    SignatureBound,
    /// Re-hash every single file in the slot against `manifest.json` in addition to
    /// signature and inventory verification.
    #[cfg(test)]
    FullTree,
}

/// Installs an official signed CEF runtime ZIP from `zip_path` into `layout`'s versioned
/// official cache slot under `lock` (already acquired by the caller).
///
/// Extracts into a private `0700` staging directory, validates native inventory, notices,
/// and all 4 nested Developer ID signatures, writes `manifest.json`, and atomically
/// publishes the slot while preserving all other cached slots.
pub(crate) fn install_official_from_zip_locked(
    _lock: &CrossProcessInstallLock,
    zip_path: &Path,
    config: &OfficialRuntimeConfig,
    layout: &OfficialCacheLayout,
    policy: OfficialPolicy<'_>,
    verifier: &dyn SignatureVerifier,
) -> Result<(), WebError> {
    let staging = PrivateStagingDir::create(layout)?;
    let slot_staging = staging.path().join("slot");
    create_dir_0700_exclusive(&slot_staging)?;

    let extracted = extract_signed_zip_safe(zip_path, config, policy, &slot_staging)?;
    let target_cdhashes = verify_slot_contents(
        &slot_staging,
        policy,
        verifier,
        None,
        ReuseHashMode::SignatureBound,
    )?;

    let manifest = OfficialCacheManifest {
        schema_version: MANIFEST_SCHEMA_VERSION,
        cef_version: config.cef_version.clone(),
        platform: config.platform.to_owned(),
        archive_sha256: config.archive_sha256.clone(),
        archive_bytes: config.archive_bytes,
        package_root: config.package_root.clone(),
        target_cdhashes,
        files: extracted.files,
    };
    let manifest_json = serde_json::to_vec_pretty(&manifest).map_err(|err| {
        WebError::Runtime(format!("failed to serialize official CEF manifest: {err}"))
    })?;
    let manifest_path = slot_staging.join(MANIFEST_FILE_NAME);
    let mut mf = open_create_new_nofollow(&manifest_path, 0o600)?;
    mf.write_all(&manifest_json)?;
    mf.sync_all()?;
    set_unix_mode(&manifest_path, 0o600)?;
    set_unix_mode(&slot_staging, 0o700)?;

    // Publish atomically into `<official_root>/<version>-<platform>/<archive_sha256>/`.
    let slot_dest = layout.slot_dir(config);
    let version_parent = slot_dest
        .parent()
        .ok_or_else(|| WebError::Runtime("invalid official cache slot path".into()))?;
    ensure_private_dir(version_parent)?;

    if fs::symlink_metadata(&slot_dest).is_ok() {
        let displaced = version_parent.join(format!(
            ".replaced-{}-{}",
            std::process::id(),
            STAGE_COUNTER.fetch_add(1, Ordering::Relaxed)
        ));
        fs::rename(&slot_dest, &displaced)?;
        if let Err(err) = fs::rename(&slot_staging, &slot_dest) {
            let _ = fs::rename(&displaced, &slot_dest);
            return Err(err.into());
        }
        let _ = fs::remove_dir_all(&displaced);
    } else {
        fs::rename(&slot_staging, &slot_dest)?;
    }

    Ok(())
}

/// Fast non-network presence check for `WebRuntime::is_installed()` in official mode.
///
/// Checks private directory ownership, valid `manifest.json` matching `config`,
/// presence of all 4 native binaries, `_CodeSignature/CodeResources`, and all 3 notices, and
/// that `Conn Web.bundle/Contents/Info.plist` is the one this build generates.
/// Full signature and integrity verification always runs before any framework load.
pub(crate) fn is_official_slot_present(
    layout: &OfficialCacheLayout,
    config: &OfficialRuntimeConfig,
    policy: OfficialPolicy<'_>,
) -> bool {
    let slot_dir = layout.slot_dir(config);
    if check_owned_safe_dir(&slot_dir).is_err() {
        return false;
    }
    let Ok(manifest) = read_and_validate_manifest(&slot_dir, config) else {
        return false;
    };
    let fw_dir = layout.framework_dir(config);
    let natives_ok = FRAMEWORK_NATIVE_SPECS.iter().all(|spec| {
        fs::symlink_metadata(fw_dir.join(spec.rel_path)).is_ok_and(|m| m.file_type().is_file())
    });
    let code_res_ok = fs::symlink_metadata(fw_dir.join("_CodeSignature").join("CodeResources"))
        .is_ok_and(|m| m.file_type().is_file());
    let notices_ok = policy.notices.iter().all(|n| {
        fs::symlink_metadata(slot_dir.join(n.rel_path))
            .is_ok_and(|m| m.file_type().is_file() && m.len() == n.expected_bytes)
    });
    natives_ok && code_res_ok && notices_ok && is_web_bundle_plist_current(&slot_dir, &manifest)
}

/// Whether the slot's `Conn Web.bundle/Contents/Info.plist` is a regular, singly linked file
/// with exactly the content this build generates, recorded as such in `manifest`. The slot path
/// names only the archive, so another build's generated plist can sit in it.
fn is_web_bundle_plist_current(slot_dir: &Path, manifest: &OfficialCacheManifest) -> bool {
    let rel_path = format!("{RUNTIME_BUNDLE_NAME}/Contents/Info.plist");
    let path = slot_dir.join(&rel_path);
    let expected = official_runtime_bundle_plist(OFFICIAL_WEB_BUNDLE_ID);
    let Some(entry) = manifest.files.get(&rel_path) else {
        return false;
    };
    let Ok(meta) = fs::symlink_metadata(&path) else {
        return false;
    };
    // The length first: a file of another size is never read.
    if !meta.file_type().is_file() || meta.len() != expected.len() as u64 {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt as _;
        if meta.nlink() != 1 || entry.mode != meta.mode() & 0o7777 {
            return false;
        }
    }
    entry.bytes == meta.len()
        && entry.sha256 == hex(&Sha256::digest(expected.as_bytes()))
        && fs::read(&path).is_ok_and(|actual| actual == expected.as_bytes())
}

/// Verifies an installed official cache slot before loading or reusing it.
///
/// Enforces:
/// - Private directory ownership and no symlinks/hardlinks anywhere in the slot
/// - `manifest.json` matches exact `Info.plist` pin (`cef_version`, `platform`,
///   `archive_sha256`, `archive_bytes`)
/// - Exact file set, sizes, and Unix modes match `manifest.json`
/// - Native inventory is **exact**: only `Chromium Embedded Framework` + the 3 known
///   `Libraries/*.dylib` thin arm64 `MH_DYLIB` binaries inside `Conn Web.bundle`
/// - `Resources/Info.plist` and required resources match pinned upstream CEF
/// - All 3 redistribution notices match exact pinned sizes and SHA-256 digests
/// - All 4 nested Developer ID targets pass team `9SVJ4SYB9B`, identifier, hardened
///   runtime, timestamp, designated requirement, zero-entitlements, and `CDHash` checks
pub(crate) fn verify_cached_official_slot(
    layout: &OfficialCacheLayout,
    config: &OfficialRuntimeConfig,
    policy: OfficialPolicy<'_>,
    verifier: &dyn SignatureVerifier,
    hash_mode: ReuseHashMode,
) -> Result<(), WebError> {
    let slot_dir = layout.slot_dir(config);
    if fs::symlink_metadata(&slot_dir).is_err() {
        return Err(WebError::NotInstalled);
    }
    check_owned_safe_dir(&layout.official_root())?;
    if let Some(parent) = slot_dir.parent() {
        check_owned_safe_dir(parent)?;
    }
    check_owned_safe_dir(&slot_dir)?;

    let manifest = read_and_validate_manifest(&slot_dir, config)?;
    let _cdhashes = verify_slot_contents(&slot_dir, policy, verifier, Some(&manifest), hash_mode)?;
    Ok(())
}

/// Verifies both staged official helper executables in `<App>.app/Contents/MacOS/`.
pub(crate) fn verify_official_helpers(
    config: &OfficialRuntimeConfig,
    verifier: &dyn SignatureVerifier,
) -> Result<OfficialHelperPaths, WebError> {
    let helper_exe = config.helper_exe_path();
    let renderer_exe = config.renderer_exe_path();

    verify_staged_helper_binary(&helper_exe, HelperBinaryRole::Helper, verifier)?;
    verify_staged_helper_binary(&renderer_exe, HelperBinaryRole::Renderer, verifier)?;

    Ok(OfficialHelperPaths {
        helper_exe,
        renderer_exe,
    })
}

fn read_and_validate_manifest(
    slot_dir: &Path,
    config: &OfficialRuntimeConfig,
) -> Result<OfficialCacheManifest, WebError> {
    let manifest_path = slot_dir.join(MANIFEST_FILE_NAME);
    let meta = fs::symlink_metadata(&manifest_path).map_err(|err| {
        WebError::Integrity(format!(
            "official CEF cache slot missing {MANIFEST_FILE_NAME}: {err}"
        ))
    })?;
    if !meta.file_type().is_file() {
        return Err(WebError::Integrity(format!(
            "{MANIFEST_FILE_NAME} must be a regular non-symlink file"
        )));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt as _;
        if meta.nlink() != 1 {
            return Err(WebError::Integrity(format!(
                "{MANIFEST_FILE_NAME} must not be hardlinked"
            )));
        }
        let perm = meta.mode() & 0o7777;
        if (perm & 0o7022) != 0 {
            return Err(WebError::Integrity(format!(
                "{MANIFEST_FILE_NAME} has unsafe permissions 0o{perm:o}"
            )));
        }
    }
    if meta.len() > 4 * 1024 * 1024 {
        return Err(WebError::Integrity(format!(
            "{MANIFEST_FILE_NAME} exceeds 4 MiB safety limit"
        )));
    }

    let bytes = fs::read(&manifest_path)?;
    let manifest: OfficialCacheManifest = serde_json::from_slice(&bytes)
        .map_err(|err| WebError::Integrity(format!("corrupt {MANIFEST_FILE_NAME}: {err}")))?;
    if manifest.schema_version != MANIFEST_SCHEMA_VERSION {
        return Err(WebError::Integrity(format!(
            "unsupported official cache manifest schema {}",
            manifest.schema_version
        )));
    }
    if manifest.cef_version != config.cef_version
        || manifest.platform != config.platform
        || manifest.archive_sha256 != config.archive_sha256
        || manifest.archive_bytes != config.archive_bytes
        || manifest.package_root != config.package_root
    {
        return Err(WebError::Integrity(
            "official CEF cache manifest does not match Info.plist pin".into(),
        ));
    }
    Ok(manifest)
}

fn verify_slot_contents(
    slot_dir: &Path,
    policy: OfficialPolicy<'_>,
    verifier: &dyn SignatureVerifier,
    expected_manifest: Option<&OfficialCacheManifest>,
    hash_mode: ReuseHashMode,
) -> Result<BTreeMap<String, String>, WebError> {
    let mut seen_lower: BTreeSet<String> = BTreeSet::new();
    let mut seen_files: BTreeMap<String, (u64, u32)> = BTreeMap::new();
    let mut seen_natives: BTreeSet<String> = BTreeSet::new();

    let native_map: BTreeMap<&str, &NativeBinarySpec> = FRAMEWORK_NATIVE_SPECS
        .iter()
        .map(|s| (s.rel_path, s))
        .collect();
    let notice_map: BTreeMap<&str, &NoticeSpec> =
        policy.notices.iter().map(|n| (n.rel_path, n)).collect();
    let fw_slot_prefix = format!("{RUNTIME_BUNDLE_NAME}/Contents/Frameworks/{FRAMEWORK_NAME}/");
    let web_plist_rel = format!("{RUNTIME_BUNDLE_NAME}/Contents/Info.plist");
    let code_resources_rel = format!("{fw_slot_prefix}_CodeSignature/CodeResources");
    let fw_info_plist_rel = format!("{fw_slot_prefix}Resources/Info.plist");

    let mut total_entries = 0usize;
    let mut total_bytes = 0u64;

    walk_slot_dir(
        slot_dir,
        slot_dir,
        &mut |rel_path, full_path, meta, is_dir| {
            total_entries += 1;
            // Allow manifest.json + Conn Web.bundle wrapper directories beyond ZIP entry cap.
            if total_entries > policy.bounds.max_entries + 16 {
                return Err(WebError::Integrity(
                    "official CEF cache slot exceeds entry count cap".into(),
                ));
            }
            let _ = validate_archive_rel_path(rel_path)?;
            let lower = rel_path.to_ascii_lowercase();
            if !seen_lower.insert(lower) {
                return Err(WebError::Integrity(format!(
                    "case-colliding entry in official CEF cache: {rel_path:?}"
                )));
            }

            if rel_path == MANIFEST_FILE_NAME {
                if is_dir {
                    return Err(WebError::Integrity(
                        "manifest.json must be a regular file".into(),
                    ));
                }
                return Ok(());
            }

            // Enforce strict top-level containment: ONLY `Conn Web.bundle` and `notices`.
            let top = rel_path.split('/').next().unwrap_or("");
            if top != RUNTIME_BUNDLE_NAME && top != NOTICES_DIR_NAME {
                return Err(WebError::Integrity(format!(
                    "unexpected top-level entry in official CEF cache: {rel_path:?}"
                )));
            }

            #[cfg(unix)]
            let mode = {
                use std::os::unix::fs::MetadataExt as _;
                if !is_dir && meta.nlink() != 1 {
                    return Err(WebError::Integrity(format!(
                        "hardlinked file not permitted in official CEF cache: {rel_path:?}"
                    )));
                }
                validate_unix_mode(rel_path, meta.mode(), is_dir)? & 0o777
            };
            #[cfg(not(unix))]
            let mode = if is_dir { 0o755 } else { 0o644 };

            if is_dir {
                if let Some(fw_rel) = rel_path.strip_prefix(&fw_slot_prefix) {
                    if fw_rel != "_CodeSignature"
                        && fw_rel.split('/').any(|s| s == "_CodeSignature")
                    {
                        return Err(WebError::Integrity(format!(
                            "unexpected _CodeSignature directory in framework: {fw_rel:?}"
                        )));
                    }
                    for seg in fw_rel.split('/') {
                        let seg_low = seg.to_ascii_lowercase();
                        if DISALLOWED_NESTED_BUNDLE_SUFFIXES
                            .iter()
                            .any(|suf| seg_low.ends_with(suf))
                        {
                            return Err(WebError::Integrity(format!(
                                "disallowed nested bundle inside CEF framework: {fw_rel:?}"
                            )));
                        }
                    }
                } else {
                    let allowed_wrapper_dir = matches!(
                        rel_path,
                        "Conn Web.bundle"
                            | "Conn Web.bundle/Contents"
                            | "Conn Web.bundle/Contents/Frameworks"
                            | "Conn Web.bundle/Contents/Frameworks/Chromium Embedded Framework.framework"
                            | "notices"
                    );
                    if !allowed_wrapper_dir {
                        return Err(WebError::Integrity(format!(
                            "unexpected directory in official CEF cache: {rel_path:?}"
                        )));
                    }
                }
                return Ok(());
            }

            let file_len = meta.len();
            total_bytes = total_bytes.saturating_add(file_len);
            if total_bytes > policy.bounds.max_extracted_bytes {
                return Err(WebError::Integrity(
                    "official CEF cache exceeds extracted size cap".into(),
                ));
            }

            if rel_path == web_plist_rel {
                if (mode & 0o111) != 0 {
                    return Err(WebError::Integrity(
                        "Conn Web.bundle Info.plist must not be executable".into(),
                    ));
                }
            } else if let Some(notice_spec) = notice_map.get(rel_path).copied() {
                if (mode & 0o111) != 0 {
                    return Err(WebError::Integrity(format!(
                        "redistribution notice {rel_path} must not be executable"
                    )));
                }
                let mut f = File::open(full_path)?;
                let mut prefix = [0u8; 8];
                let n = f.read(&mut prefix)?;
                if is_macho_header(&prefix[..n]) {
                    return Err(WebError::Integrity(format!(
                        "redistribution notice {rel_path} has Mach-O header"
                    )));
                }
                f.seek(SeekFrom::Start(0))?;
                let (actual_len, actual_sha) = hash_file_sha256(&mut f)?;
                if actual_len != notice_spec.expected_bytes
                    || actual_sha != notice_spec.expected_sha256
                {
                    return Err(WebError::Integrity(format!(
                        "redistribution notice {rel_path} failed integrity check"
                    )));
                }
            } else if let Some(fw_rel) = rel_path.strip_prefix(&fw_slot_prefix) {
                if fw_rel == "_CodeSignature/CodeResources" {
                    if (mode & 0o111) != 0 || file_len == 0 {
                        return Err(WebError::Integrity(
                            "framework _CodeSignature/CodeResources is invalid".into(),
                        ));
                    }
                } else if fw_rel.split('/').any(|s| s == "_CodeSignature") {
                    return Err(WebError::Integrity(format!(
                        "unexpected _CodeSignature file in framework: {fw_rel:?}"
                    )));
                } else if native_map.contains_key(fw_rel) {
                    if mode != 0o755 {
                        return Err(WebError::Integrity(format!(
                            "framework native binary {fw_rel} has mode 0o{mode:o}, expected 0o755"
                        )));
                    }
                    validate_signed_arm64_dylib_file(full_path)?;
                    seen_natives.insert(fw_rel.to_owned());
                } else {
                    if (mode & 0o111) != 0 {
                        return Err(WebError::Integrity(format!(
                            "non-native framework file {fw_rel} has execute bit 0o{mode:o}"
                        )));
                    }
                    let low = fw_rel.to_ascii_lowercase();
                    if low.ends_with(".dylib") || low.ends_with(".so") {
                        return Err(WebError::Integrity(format!(
                            "unauthorized shared library in CEF framework: {fw_rel:?}"
                        )));
                    }
                    let mut f = File::open(full_path)?;
                    let mut prefix = [0u8; 8];
                    let n = f.read(&mut prefix)?;
                    if is_macho_header(&prefix[..n]) {
                        return Err(WebError::Integrity(format!(
                            "unauthorized Mach-O binary in CEF framework: {fw_rel:?}"
                        )));
                    }
                }
            } else {
                return Err(WebError::Integrity(format!(
                    "unexpected file in official CEF cache: {rel_path:?}"
                )));
            }

            seen_files.insert(rel_path.to_owned(), (file_len, mode));
            Ok(())
        },
    )?;

    // Exact native binary inventory: all 4 pinned binaries, none missing.
    for spec in FRAMEWORK_NATIVE_SPECS {
        if !seen_natives.contains(spec.rel_path) {
            return Err(WebError::Integrity(format!(
                "CEF framework missing required native binary: {}",
                spec.rel_path
            )));
        }
    }
    if seen_natives.len() != FRAMEWORK_NATIVE_SPECS.len() {
        return Err(WebError::Integrity(
            "CEF framework native binary count mismatch".into(),
        ));
    }

    // Required framework resources and CodeResources.
    if !seen_files.contains_key(&code_resources_rel) {
        return Err(WebError::Integrity(
            "signed CEF framework missing _CodeSignature/CodeResources".into(),
        ));
    }
    for req_res in REQUIRED_FRAMEWORK_RESOURCES {
        let key = format!("{fw_slot_prefix}{req_res}");
        if !seen_files.contains_key(&key) {
            return Err(WebError::Integrity(format!(
                "CEF framework missing required resource: {req_res}"
            )));
        }
    }

    // Verify all 3 pinned notices were present.
    for notice in policy.notices {
        if !seen_files.contains_key(notice.rel_path) {
            return Err(WebError::Integrity(format!(
                "official CEF cache missing redistribution notice: {}",
                notice.rel_path
            )));
        }
    }

    // Verify framework Resources/Info.plist matches exact pinned version & identifier.
    verify_framework_info_plist(&slot_dir.join(&fw_info_plist_rel))?;

    // Verify `Conn Web.bundle/Contents/Info.plist` matches exact expected content.
    let actual_web_plist = fs::read_to_string(slot_dir.join(&web_plist_rel))?;
    if actual_web_plist != official_runtime_bundle_plist(OFFICIAL_WEB_BUNDLE_ID) {
        return Err(WebError::Integrity(
            "Conn Web.bundle/Contents/Info.plist was modified".into(),
        ));
    }

    // Reconcile against manifest.json on reuse.
    if let Some(manifest) = expected_manifest {
        if manifest.files.len() != seen_files.len() {
            return Err(WebError::Integrity(format!(
                "official CEF cache file count mismatch (on disk {}, manifest {})",
                seen_files.len(),
                manifest.files.len()
            )));
        }
        for (rel, (disk_bytes, disk_mode)) in &seen_files {
            let Some(expected) = manifest.files.get(rel) else {
                return Err(WebError::Integrity(format!(
                    "unexpected file not recorded in manifest: {rel:?}"
                )));
            };
            if expected.bytes != *disk_bytes || expected.mode != *disk_mode {
                return Err(WebError::Integrity(format!(
                    "file metadata mismatch for {rel:?} (bytes/mode tampered)"
                )));
            }
            let must_hash_file = match hash_mode {
                #[cfg(test)]
                ReuseHashMode::FullTree => true,
                ReuseHashMode::SignatureBound => {
                    rel == &web_plist_rel
                        || rel == &code_resources_rel
                        || rel == &fw_info_plist_rel
                        || notice_map.contains_key(rel.as_str())
                }
            };
            if must_hash_file {
                let mut f = File::open(slot_dir.join(rel))?;
                let (actual_len, actual_sha) = hash_file_sha256(&mut f)?;
                if actual_len != expected.bytes || actual_sha != expected.sha256 {
                    return Err(WebError::Integrity(format!(
                        "file digest mismatch for {rel:?} (cache integrity failed)"
                    )));
                }
            }
        }
    }

    // Verify nested Developer ID signatures on all 3 Libraries/*.dylib and the framework bundle.
    let fw_dir = slot_dir
        .join(RUNTIME_BUNDLE_NAME)
        .join("Contents")
        .join("Frameworks")
        .join(FRAMEWORK_NAME);
    let mut cdhashes = BTreeMap::new();
    let is_fresh_install = expected_manifest.is_none();
    for spec in FRAMEWORK_NATIVE_SPECS {
        let target_path = if spec.is_framework_main {
            fw_dir.clone()
        } else {
            fw_dir.join(spec.rel_path)
        };
        // On fresh install, run `--deep` on the framework bundle and `-d -r-` on all 4 targets.
        // On reuse, all 3 nested dylibs are verified explicitly right before the framework, so
        // omitting `--deep` avoids double-verifying them while `--verify --strict` still checks
        // `_CodeSignature/CodeResources` and `--test-requirement` still enforces the exact policy.
        let verified = verifier.verify_target(
            &target_path,
            &SignedTargetSpec {
                identifier: spec.signing_identifier,
                entitlements: EntitlementPolicy::None,
                deep: is_fresh_install && spec.is_framework_main,
                check_embedded_requirement: is_fresh_install,
            },
        )?;
        if let Some(manifest) = expected_manifest {
            let expected_cdhash = manifest.target_cdhashes.get(spec.rel_path).ok_or_else(|| {
                WebError::Integrity(format!("manifest missing CDHash for {}", spec.rel_path))
            })?;
            if expected_cdhash != &verified.cdhash {
                return Err(WebError::Integrity(format!(
                    "signed CDHash mismatch for {} (cache substitution detected)",
                    spec.rel_path
                )));
            }
        }
        cdhashes.insert(spec.rel_path.to_owned(), verified.cdhash);
    }

    Ok(cdhashes)
}

fn verify_framework_info_plist(path: &Path) -> Result<(), WebError> {
    let val = plist::Value::from_file(path).map_err(|err| {
        WebError::Integrity(format!("invalid CEF framework Resources/Info.plist: {err}"))
    })?;
    let dict = val.as_dictionary().ok_or_else(|| {
        WebError::Integrity("CEF framework Resources/Info.plist root must be a dictionary".into())
    })?;
    for (key, expected) in FRAMEWORK_INFO_PLIST_EXPECTED {
        let actual = dict.get(key).and_then(plist::Value::as_string);
        if actual != Some(*expected) {
            return Err(WebError::Integrity(format!(
                "CEF framework Info.plist {key}={actual:?}, expected {expected:?}"
            )));
        }
    }
    Ok(())
}

fn walk_slot_dir(
    root: &Path,
    dir: &Path,
    visit: &mut dyn FnMut(&str, &Path, &fs::Metadata, bool) -> Result<(), WebError>,
) -> Result<(), WebError> {
    let mut entries: Vec<(String, PathBuf)> = Vec::new();
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let name = entry
            .file_name()
            .into_string()
            .map_err(|_| WebError::Integrity("non-UTF-8 filename in official CEF cache".into()))?;
        entries.push((name, entry.path()));
    }
    entries.sort_by(|a, b| a.0.cmp(&b.0));

    for (_name, path) in entries {
        let meta = fs::symlink_metadata(&path)?;
        if meta.file_type().is_symlink() {
            return Err(WebError::Integrity(format!(
                "symlink forbidden in official CEF cache: {}",
                path.display()
            )));
        }
        let rel = path
            .strip_prefix(root)
            .map_err(|_| WebError::Integrity("path escaped official CEF cache root".into()))?;
        let rel_str = rel
            .to_str()
            .ok_or_else(|| WebError::Integrity("non-UTF-8 relative path in CEF cache".into()))?
            .replace('\\', "/");
        if meta.file_type().is_dir() {
            visit(&rel_str, &path, &meta, true)?;
            walk_slot_dir(root, &path, visit)?;
        } else if meta.file_type().is_file() {
            visit(&rel_str, &path, &meta, false)?;
        } else {
            return Err(WebError::Integrity(format!(
                "special non-regular file forbidden in official CEF cache: {rel_str:?}"
            )));
        }
    }
    Ok(())
}

fn hash_file_sha256(file: &mut File) -> io::Result<(u64, String)> {
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 256 * 1024];
    let mut total = 0u64;
    loop {
        let n = file.read(&mut buf)?;
        if n == 0 {
            break;
        }
        total = total.saturating_add(n as u64);
        hasher.update(&buf[..n]);
    }
    Ok((total, hex(&hasher.finalize())))
}

fn hex(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        use std::fmt::Write as _;
        let _ = write!(&mut out, "{b:02x}");
    }
    out
}

fn read_u16_le(data: &[u8], offset: usize) -> Option<u16> {
    let slice: [u8; 2] = data.get(offset..offset + 2)?.try_into().ok()?;
    Some(u16::from_le_bytes(slice))
}

fn read_u32_le(data: &[u8], offset: usize) -> Option<u32> {
    let slice: [u8; 4] = data.get(offset..offset + 4)?.try_into().ok()?;
    Some(u32::from_le_bytes(slice))
}

fn read_u32_be(data: &[u8], offset: usize) -> Option<u32> {
    let slice: [u8; 4] = data.get(offset..offset + 4)?.try_into().ok()?;
    Some(u32::from_be_bytes(slice))
}

fn read_u64_le(data: &[u8], offset: usize) -> Option<u64> {
    let slice: [u8; 8] = data.get(offset..offset + 8)?.try_into().ok()?;
    Some(u64::from_le_bytes(slice))
}

#[cfg(test)]
mod tests {
    use super::super::tests::{MockVerifier, official_info_plist, write_app_bundle};
    use super::*;
    use flate2::Compression;
    use flate2::write::DeflateEncoder;
    use std::cell::RefCell;

    const TEST_NOTICE_LICENSE: &[u8] = b"CEF BSD License Notice\n";
    const TEST_NOTICE_CREDITS: &[u8] = b"<html><body>Chromium Credits</body></html>\n";
    const TEST_NOTICE_README: &[u8] = b"Chromium Embedded Framework README\n";

    fn test_notice_specs() -> Vec<NoticeSpec> {
        // Use leaked static strings only inside tests via helper or fixed test hashes.
        // We compute exact compile-time/fixture hashes dynamically in the helper below.
        let lic = Box::leak(hex(&Sha256::digest(TEST_NOTICE_LICENSE)).into_boxed_str());
        let cred = Box::leak(hex(&Sha256::digest(TEST_NOTICE_CREDITS)).into_boxed_str());
        let readme = Box::leak(hex(&Sha256::digest(TEST_NOTICE_README)).into_boxed_str());
        vec![
            NoticeSpec {
                rel_path: "notices/LICENSE.txt",
                expected_bytes: TEST_NOTICE_LICENSE.len() as u64,
                expected_sha256: lic,
            },
            NoticeSpec {
                rel_path: "notices/CREDITS.html",
                expected_bytes: TEST_NOTICE_CREDITS.len() as u64,
                expected_sha256: cred,
            },
            NoticeSpec {
                rel_path: "notices/README.txt",
                expected_bytes: TEST_NOTICE_README.len() as u64,
                expected_sha256: readme,
            },
        ]
    }

    const TEST_BOUNDS: ZipBounds = ZipBounds {
        min_zip_bytes: 22,
        max_zip_bytes: 16 * 1024 * 1024,
        max_extracted_bytes: 32 * 1024 * 1024,
        max_entries: 256,
        max_central_dir_bytes: 1024 * 1024,
    };

    fn make_thin_arm64_macho(seed: &[u8], with_signature: bool) -> Vec<u8> {
        let page = ARM64_PAGE_SIZE as usize;
        let mut text_seg = vec![0u8; page];
        text_seg[512..512 + seed.len()].copy_from_slice(seed);

        let mut linkedit = Vec::new();
        linkedit.extend_from_slice(b"SYM");
        linkedit.extend_from_slice(seed);
        linkedit.extend_from_slice(&[0u8; 32]);

        let (ncmds, sizeofcmds, lc_sig) = if with_signature {
            let payload = b"FAKE_SIGNED_SUPERBLOB";
            let sb_len = (12 + 8 + payload.len()) as u32;
            let mut sb = Vec::new();
            sb.extend_from_slice(&CSMAGIC_EMBEDDED_SIGNATURE.to_be_bytes());
            sb.extend_from_slice(&sb_len.to_be_bytes());
            sb.extend_from_slice(&1u32.to_be_bytes());
            sb.extend_from_slice(&0u32.to_be_bytes());
            sb.extend_from_slice(&20u32.to_be_bytes());
            sb.extend_from_slice(payload);
            while !linkedit.len().is_multiple_of(16) {
                linkedit.push(0);
            }
            let sig_off = (page + linkedit.len()) as u32;
            let sig_size = sb.len() as u32;
            linkedit.extend_from_slice(&sb);
            let mut cmd = Vec::new();
            cmd.extend_from_slice(&LC_CODE_SIGNATURE.to_le_bytes());
            cmd.extend_from_slice(&16u32.to_le_bytes());
            cmd.extend_from_slice(&sig_off.to_le_bytes());
            cmd.extend_from_slice(&sig_size.to_le_bytes());
            (3u32, (72 + 72 + 16) as u32, cmd)
        } else {
            (2u32, (72 + 72) as u32, Vec::new())
        };

        let le_filesize = linkedit.len() as u64;
        let le_vmsize = le_filesize.div_ceil(ARM64_PAGE_SIZE) * ARM64_PAGE_SIZE;

        let mut hdr = Vec::new();
        hdr.extend_from_slice(&MH_MAGIC_64_LE.to_le_bytes());
        hdr.extend_from_slice(&CPU_TYPE_ARM64.to_le_bytes());
        hdr.extend_from_slice(&CPU_SUBTYPE_ARM64_ALL.to_le_bytes());
        hdr.extend_from_slice(&MH_DYLIB.to_le_bytes());
        hdr.extend_from_slice(&ncmds.to_le_bytes());
        hdr.extend_from_slice(&sizeofcmds.to_le_bytes());
        hdr.extend_from_slice(&0u32.to_le_bytes());
        hdr.extend_from_slice(&0u32.to_le_bytes());

        // __TEXT
        hdr.extend_from_slice(&LC_SEGMENT_64.to_le_bytes());
        hdr.extend_from_slice(&72u32.to_le_bytes());
        hdr.extend_from_slice(b"__TEXT\0\0\0\0\0\0\0\0\0\0");
        hdr.extend_from_slice(&0x1_0000_0000u64.to_le_bytes());
        hdr.extend_from_slice(&ARM64_PAGE_SIZE.to_le_bytes());
        hdr.extend_from_slice(&0u64.to_le_bytes());
        hdr.extend_from_slice(&ARM64_PAGE_SIZE.to_le_bytes());
        hdr.extend_from_slice(&5u32.to_le_bytes());
        hdr.extend_from_slice(&5u32.to_le_bytes());
        hdr.extend_from_slice(&0u32.to_le_bytes());
        hdr.extend_from_slice(&0u32.to_le_bytes());

        // __LINKEDIT
        hdr.extend_from_slice(&LC_SEGMENT_64.to_le_bytes());
        hdr.extend_from_slice(&72u32.to_le_bytes());
        hdr.extend_from_slice(b"__LINKEDIT\0\0\0\0\0\0");
        hdr.extend_from_slice(&(0x1_0000_0000u64 + ARM64_PAGE_SIZE).to_le_bytes());
        hdr.extend_from_slice(&le_vmsize.to_le_bytes());
        hdr.extend_from_slice(&ARM64_PAGE_SIZE.to_le_bytes());
        hdr.extend_from_slice(&le_filesize.to_le_bytes());
        hdr.extend_from_slice(&1u32.to_le_bytes());
        hdr.extend_from_slice(&1u32.to_le_bytes());
        hdr.extend_from_slice(&0u32.to_le_bytes());
        hdr.extend_from_slice(&0u32.to_le_bytes());

        hdr.extend_from_slice(&lc_sig);
        text_seg[..hdr.len()].copy_from_slice(&hdr);

        let mut full = text_seg;
        full.extend_from_slice(&linkedit);
        full
    }

    struct ZipBuilderEntry {
        name: String,
        unix_mode: u32,
        method: u16,
        flags: u16,
        create_system: u8,
        data: Vec<u8>,
    }

    fn build_zip(entries: &[ZipBuilderEntry]) -> Vec<u8> {
        let mut out = Vec::new();
        let mut central = Vec::new();

        for entry in entries {
            let local_offset = out.len() as u32;
            let mut crc = Crc32Hasher::new();
            crc.update(&entry.data);
            let crc32 = crc.finalize();

            let compressed = if entry.method == ZIP_METHOD_DEFLATED {
                let mut enc = DeflateEncoder::new(Vec::new(), Compression::fast());
                enc.write_all(&entry.data).expect("deflate write");
                enc.finish().expect("deflate finish")
            } else {
                entry.data.clone()
            };

            let name_bytes = entry.name.as_bytes();
            let (l_crc, l_comp, l_uncomp) = if (entry.flags & ZIP_FLAG_DATA_DESCRIPTOR) != 0 {
                (0u32, 0u32, 0u32)
            } else {
                (crc32, compressed.len() as u32, entry.data.len() as u32)
            };

            // Local file header
            out.extend_from_slice(&ZIP_LOCAL_HEADER_SIG.to_le_bytes());
            out.extend_from_slice(&20u16.to_le_bytes());
            out.extend_from_slice(&entry.flags.to_le_bytes());
            out.extend_from_slice(&entry.method.to_le_bytes());
            out.extend_from_slice(&0u16.to_le_bytes());
            out.extend_from_slice(&0u16.to_le_bytes());
            out.extend_from_slice(&l_crc.to_le_bytes());
            out.extend_from_slice(&l_comp.to_le_bytes());
            out.extend_from_slice(&l_uncomp.to_le_bytes());
            out.extend_from_slice(&(name_bytes.len() as u16).to_le_bytes());
            out.extend_from_slice(&0u16.to_le_bytes());
            out.extend_from_slice(name_bytes);
            out.extend_from_slice(&compressed);
            if (entry.flags & ZIP_FLAG_DATA_DESCRIPTOR) != 0 {
                out.extend_from_slice(&crc32.to_le_bytes());
                out.extend_from_slice(&(compressed.len() as u32).to_le_bytes());
                out.extend_from_slice(&(entry.data.len() as u32).to_le_bytes());
            }

            // Central directory header
            let version_made_by = (u16::from(entry.create_system) << 8) | 20;
            central.extend_from_slice(&ZIP_CENTRAL_HEADER_SIG.to_le_bytes());
            central.extend_from_slice(&version_made_by.to_le_bytes());
            central.extend_from_slice(&20u16.to_le_bytes());
            central.extend_from_slice(&entry.flags.to_le_bytes());
            central.extend_from_slice(&entry.method.to_le_bytes());
            central.extend_from_slice(&0u16.to_le_bytes());
            central.extend_from_slice(&0u16.to_le_bytes());
            central.extend_from_slice(&crc32.to_le_bytes());
            central.extend_from_slice(&(compressed.len() as u32).to_le_bytes());
            central.extend_from_slice(&(entry.data.len() as u32).to_le_bytes());
            central.extend_from_slice(&(name_bytes.len() as u16).to_le_bytes());
            central.extend_from_slice(&0u16.to_le_bytes());
            central.extend_from_slice(&0u16.to_le_bytes());
            central.extend_from_slice(&0u16.to_le_bytes());
            central.extend_from_slice(&0u16.to_le_bytes());
            central.extend_from_slice(&(entry.unix_mode << 16).to_le_bytes());
            central.extend_from_slice(&local_offset.to_le_bytes());
            central.extend_from_slice(name_bytes);
        }

        let cd_offset = out.len() as u32;
        let cd_size = central.len() as u32;
        out.extend_from_slice(&central);

        // EOCD
        out.extend_from_slice(&ZIP_EOCD_SIG.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&(entries.len() as u16).to_le_bytes());
        out.extend_from_slice(&(entries.len() as u16).to_le_bytes());
        out.extend_from_slice(&cd_size.to_le_bytes());
        out.extend_from_slice(&cd_offset.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out
    }

    fn framework_info_plist_xml() -> Vec<u8> {
        br#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>CFBundleIdentifier</key><string>org.cef.framework</string>
  <key>CFBundleExecutable</key><string>Chromium Embedded Framework</string>
  <key>CFBundlePackageType</key><string>FMWK</string>
  <key>CFBundleShortVersionString</key><string>156.0.26.0</string>
  <key>CFBundleVersion</key><string>26.0</string>
</dict>
</plist>
"#
        .to_vec()
    }

    fn synthetic_valid_signed_zip_entries(
        pkg_root: &str,
        use_data_descriptor: bool,
    ) -> Vec<ZipBuilderEntry> {
        let flags = if use_data_descriptor {
            ZIP_FLAG_DATA_DESCRIPTOR
        } else {
            0
        };
        let dir = |name: String| ZipBuilderEntry {
            name,
            unix_mode: UNIX_S_IFDIR | 0o755,
            method: ZIP_METHOD_STORED,
            flags: 0,
            create_system: ZIP_CREATE_SYSTEM_UNIX,
            data: Vec::new(),
        };
        let file = |name: String, mode: u32, data: Vec<u8>| ZipBuilderEntry {
            name,
            unix_mode: UNIX_S_IFREG | mode,
            method: ZIP_METHOD_DEFLATED,
            flags,
            create_system: ZIP_CREATE_SYSTEM_UNIX,
            data,
        };

        let mut entries = vec![
            dir(format!("{pkg_root}/")),
            dir(format!("{pkg_root}/{FRAMEWORK_NAME}/")),
            dir(format!("{pkg_root}/{FRAMEWORK_NAME}/Libraries/")),
            dir(format!("{pkg_root}/{FRAMEWORK_NAME}/Resources/")),
            dir(format!("{pkg_root}/{FRAMEWORK_NAME}/_CodeSignature/")),
            dir(format!("{pkg_root}/notices/")),
        ];

        for spec in FRAMEWORK_NATIVE_SPECS {
            entries.push(file(
                format!("{pkg_root}/{FRAMEWORK_NAME}/{}", spec.rel_path),
                0o755,
                make_thin_arm64_macho(spec.signing_identifier.as_bytes(), true),
            ));
        }

        entries.push(file(
            format!("{pkg_root}/{FRAMEWORK_NAME}/_CodeSignature/CodeResources"),
            0o644,
            b"<plist><dict/></plist>".to_vec(),
        ));
        for res in REQUIRED_FRAMEWORK_RESOURCES {
            let body = if *res == "Resources/Info.plist" {
                framework_info_plist_xml()
            } else {
                format!("resource:{res}").into_bytes()
            };
            entries.push(file(
                format!("{pkg_root}/{FRAMEWORK_NAME}/{res}"),
                0o644,
                body,
            ));
        }

        entries.push(file(
            format!("{pkg_root}/notices/LICENSE.txt"),
            0o644,
            TEST_NOTICE_LICENSE.to_vec(),
        ));
        entries.push(file(
            format!("{pkg_root}/notices/CREDITS.html"),
            0o644,
            TEST_NOTICE_CREDITS.to_vec(),
        ));
        entries.push(file(
            format!("{pkg_root}/notices/README.txt"),
            0o644,
            TEST_NOTICE_README.to_vec(),
        ));
        entries
    }

    #[test]
    #[expect(clippy::panic_in_result_fn, reason = "test assertions")]
    fn a_slot_this_build_would_not_generate_is_refused_and_replaced_in_place()
    -> Result<(), WebError> {
        let tmp = tempfile::tempdir()?;
        let notices = test_notice_specs();
        let policy = OfficialPolicy {
            bounds: TEST_BOUNDS,
            notices: &notices,
        };
        let pkg_root = package_root_name(CEF_VERSION, CEF_PLATFORM_ARM64);
        let zip_bytes = build_zip(&synthetic_valid_signed_zip_entries(&pkg_root, true));
        let zip_path = tmp.path().join("conn-cef-macos-arm64.zip");
        fs::write(&zip_path, &zip_bytes)?;
        let plist = official_info_plist(
            OFFICIAL_BUNDLE_ID,
            CEF_VERSION,
            &hex(&Sha256::digest(&zip_bytes)),
            zip_bytes.len() as u64,
        );
        let exe = write_app_bundle(tmp.path(), "Conn.app", "conn", Some(&plist), true);
        let RuntimeMode::Official(config) = resolve_runtime_mode_for_exe(&exe, false, TEST_BOUNDS)?
        else {
            panic!("expected Official mode");
        };
        let layout = OfficialCacheLayout::new(tmp.path().join("cef-cache"));
        let verifier = MockVerifier::accepting();
        let lock = CrossProcessInstallLock::acquire(&layout, &config)?;
        install_official_from_zip_locked(&lock, &zip_path, &config, &layout, policy, &verifier)?;
        drop(lock);

        // The slot as an install under another identifier wrote it, manifest included.
        let web_plist = layout.conn_web_bundle(&config).join("Contents/Info.plist");
        let plist_rel = format!("{RUNTIME_BUNDLE_NAME}/Contents/Info.plist");
        let manifest_path = layout.slot_dir(&config).join(MANIFEST_FILE_NAME);
        let written_by = |bundle_id: &str| -> Result<(), WebError> {
            let text = official_runtime_bundle_plist(bundle_id);
            fs::write(&web_plist, &text)?;
            let mut manifest: OfficialCacheManifest =
                serde_json::from_slice(&fs::read(&manifest_path)?).expect("manifest");
            let entry = manifest
                .files
                .get_mut(&plist_rel)
                .expect("the runtime bundle's Info.plist");
            entry.bytes = text.len() as u64;
            entry.sha256 = hex(&Sha256::digest(text.as_bytes()));
            fs::write(
                &manifest_path,
                serde_json::to_vec(&manifest).expect("manifest"),
            )?;
            Ok(())
        };
        let verify = || {
            verify_cached_official_slot(
                &layout,
                &config,
                policy,
                &verifier,
                ReuseHashMode::FullTree,
            )
        };
        assert!(
            fs::read_to_string(&web_plist)?.contains("<string>dev.hardimpact.conn.web</string>")
        );
        // The presence check and the check before boot always agree.
        let usable = |why: &str| {
            let present = is_official_slot_present(&layout, &config, policy);
            assert_eq!(present, verify().is_ok(), "{why}");
            present
        };
        assert!(usable("as installed"));
        // Another slot beside it, which nothing below may touch.
        let sibling = layout.official_root().join("legacy/slot");
        fs::create_dir_all(&sibling)?;
        fs::write(sibling.join("keep"), b"keep")?;

        let reinstall = || -> Result<(), WebError> {
            let lock = CrossProcessInstallLock::acquire(&layout, &config)?;
            install_official_from_zip_locked(&lock, &zip_path, &config, &layout, policy, &verifier)
        };
        let current = fs::read_to_string(&web_plist)?;
        let elsewhere = tmp.path().join("Info.plist");
        fs::write(&elsewhere, &current)?;

        // The second identifier is as long as the current one: only the content differs.
        for id in ["com.example.old.web", "com.example.old.web.app"] {
            written_by(id)?;
            assert!(!usable(id), "{id} is refused");
            reinstall()?;
            assert!(usable(id), "{id} is replaced");
            assert_eq!(fs::read_to_string(&web_plist)?, current);
        }

        // The right content behind a symlink or a second link.
        fs::remove_file(&web_plist)?;
        std::os::unix::fs::symlink(&elsewhere, &web_plist)?;
        assert!(!usable("symlink"));
        reinstall()?;
        fs::hard_link(&web_plist, tmp.path().join("second-link"))?;
        assert!(!usable("hard link"));
        reinstall()?;

        // The right content, recorded otherwise or not at all in the manifest.
        for edit in [
            |files: &mut BTreeMap<String, ManifestFileEntry>, rel: &str| {
                files.get_mut(rel).expect("entry").sha256 = "0".repeat(64);
            },
            |files: &mut BTreeMap<String, ManifestFileEntry>, rel: &str| {
                files.get_mut(rel).expect("entry").mode = 0o600;
            },
            |files: &mut BTreeMap<String, ManifestFileEntry>, rel: &str| {
                files.remove(rel);
            },
        ] {
            let mut manifest: OfficialCacheManifest =
                serde_json::from_slice(&fs::read(&manifest_path)?).expect("manifest");
            edit(&mut manifest.files, &plist_rel);
            fs::write(
                &manifest_path,
                serde_json::to_vec(&manifest).expect("manifest"),
            )?;
            assert!(!usable("manifest entry"));
            reinstall()?;
            assert!(usable("reinstalled"));
        }

        // Corruption only the full check sees is replaced the same way.
        fs::write(
            layout
                .framework_dir(&config)
                .join("_CodeSignature/CodeResources"),
            b"tampered",
        )?;
        assert!(verify().is_err());
        reinstall()?;
        assert!(usable("after corruption"));
        assert_eq!(fs::read(sibling.join("keep"))?, b"keep");
        let slots = layout.slot_dir(&config);
        let left = fs::read_dir(slots.parent().expect("version directory"))?.count();
        assert_eq!(left, 1, "nothing of the replaced slots is left");
        Ok(())
    }

    #[test]
    #[expect(clippy::panic_in_result_fn, reason = "test assertions")]
    fn install_reuse_tamper_and_upgrade_preservation_roundtrip() -> Result<(), WebError> {
        let tmp = tempfile::tempdir()?;
        let notices = test_notice_specs();
        let policy = OfficialPolicy {
            bounds: TEST_BOUNDS,
            notices: &notices,
        };
        let pkg_root = package_root_name(CEF_VERSION, CEF_PLATFORM_ARM64);
        // Exercise ditto-style data descriptors (bit 3) too!
        let zip_bytes = build_zip(&synthetic_valid_signed_zip_entries(&pkg_root, true));
        let zip_sha = hex(&Sha256::digest(&zip_bytes));
        let zip_path = tmp.path().join("conn-cef-macos-arm64.zip");
        fs::write(&zip_path, &zip_bytes)?;

        let plist = official_info_plist(
            OFFICIAL_BUNDLE_ID,
            CEF_VERSION,
            &zip_sha,
            zip_bytes.len() as u64,
        );
        // The cache one install populated is reused by the next one with the same CEF pin.
        let exe = write_app_bundle(tmp.path(), "Previous.app", "conn", Some(&plist), true);
        let RuntimeMode::Official(config) = resolve_runtime_mode_for_exe(&exe, false, TEST_BOUNDS)?
        else {
            panic!("expected Official mode");
        };

        let layout = OfficialCacheLayout::new(tmp.path().join("cef-cache"));
        let verifier = MockVerifier::accepting();
        let lock = CrossProcessInstallLock::acquire(&layout, &config)?;
        install_official_from_zip_locked(&lock, &zip_path, &config, &layout, policy, &verifier)?;
        drop(lock);

        // Fresh install runs --deep on the framework bundle and -d -r- on all 4 targets.
        assert_eq!(
            *verifier.calls.borrow(),
            vec![
                (
                    "org.cef.framework.libcef_sandbox".to_owned(),
                    EntitlementPolicy::None,
                    false,
                    true,
                ),
                (
                    "org.cef.framework.libvk_swiftshader".to_owned(),
                    EntitlementPolicy::None,
                    false,
                    true,
                ),
                (
                    "org.cef.framework.libvulkan".to_owned(),
                    EntitlementPolicy::None,
                    false,
                    true,
                ),
                (
                    "org.cef.framework".to_owned(),
                    EntitlementPolicy::None,
                    true,
                    true,
                ),
            ],
            "fresh install must verify all 4 targets with full requirement inspection and --deep on framework"
        );
        verifier.calls.borrow_mut().clear();

        // Verify staging was cleaned up and separate Conn Web.bundle + notices exist.
        assert!(
            is_official_slot_present(&layout, &config, policy),
            "installed official slot must be detected"
        );
        assert!(
            layout
                .conn_web_bundle(&config)
                .join("Contents/Info.plist")
                .is_file(),
            "separate Conn Web.bundle must exist"
        );
        assert!(
            layout.notices_dir(&config).join("LICENSE.txt").is_file(),
            "notices must be extracted and preserved"
        );

        // Offline reuse across Conn upgrade (renamed app bundle, same CEF pin) works without ZIP!
        fs::remove_file(&zip_path)?;
        let upgraded_exe = write_app_bundle(tmp.path(), "Conn.app", "conn", Some(&plist), true);
        let RuntimeMode::Official(upgraded_cfg) =
            resolve_runtime_mode_for_exe(&upgraded_exe, false, TEST_BOUNDS)?
        else {
            panic!("expected Official mode for upgraded app");
        };
        verify_cached_official_slot(
            &layout,
            &upgraded_cfg,
            policy,
            &verifier,
            ReuseHashMode::FullTree,
        )?;
        // Reuse checks all 4 targets individually without redundant --deep or extra -d -r- call.
        assert_eq!(
            *verifier.calls.borrow(),
            vec![
                (
                    "org.cef.framework.libcef_sandbox".to_owned(),
                    EntitlementPolicy::None,
                    false,
                    false,
                ),
                (
                    "org.cef.framework.libvk_swiftshader".to_owned(),
                    EntitlementPolicy::None,
                    false,
                    false,
                ),
                (
                    "org.cef.framework.libvulkan".to_owned(),
                    EntitlementPolicy::None,
                    false,
                    false,
                ),
                (
                    "org.cef.framework".to_owned(),
                    EntitlementPolicy::None,
                    false,
                    false,
                ),
            ],
            "reuse must verify all 4 targets without redundant --deep double-hashing or extra -d -r- calls"
        );
        verify_official_helpers(&upgraded_cfg, &verifier)?;

        // Installing another signed archive preserves the old cache slot.
        let mut alt_config = config.clone();
        alt_config.archive_sha256 = "b".repeat(64);
        let old_slot = layout.slot_dir(&config);
        let alt_slot = layout.slot_dir(&alt_config);
        assert_ne!(
            old_slot, alt_slot,
            "distinct archive hashes occupy distinct slots"
        );
        assert!(old_slot.is_dir(), "old cache slot must remain preserved");

        // Tamper detection: mutating a notice fails reuse check.
        fs::write(layout.notices_dir(&config).join("LICENSE.txt"), b"tampered")?;
        assert!(
            verify_cached_official_slot(
                &layout,
                &config,
                policy,
                &verifier,
                ReuseHashMode::SignatureBound,
            )
            .is_err(),
            "tampered notice must fail cache integrity verification"
        );

        // Restore notice, then test CDHash substitution rejection.
        fs::write(
            layout.notices_dir(&config).join("LICENSE.txt"),
            TEST_NOTICE_LICENSE,
        )?;
        let swapped_verifier = MockVerifier {
            calls: RefCell::new(Vec::new()),
            fail_identifier: None,
            override_cdhash: Some("f".repeat(40)),
        };
        assert!(
            verify_cached_official_slot(
                &layout,
                &config,
                policy,
                &swapped_verifier,
                ReuseHashMode::SignatureBound,
            )
            .is_err(),
            "CDHash mismatch must reject substituted signed framework"
        );

        // Unauthorized extra dylib inside framework fails reuse check.
        let rogue_dylib = layout
            .framework_dir(&config)
            .join("Libraries/libevil.dylib");
        fs::write(&rogue_dylib, make_thin_arm64_macho(b"evil", true))?;
        set_unix_mode(&rogue_dylib, 0o755)?;
        assert!(
            verify_cached_official_slot(
                &layout,
                &config,
                policy,
                &verifier,
                ReuseHashMode::SignatureBound,
            )
            .is_err(),
            "unauthorized extra dylib must fail native inventory check"
        );
        Ok(())
    }

    #[test]
    #[expect(clippy::panic_in_result_fn, reason = "test assertions")]
    fn zip_extraction_rejects_symlinks_traversal_and_unexpected_files() -> Result<(), WebError> {
        let tmp = tempfile::tempdir()?;
        let notices = test_notice_specs();
        let policy = OfficialPolicy {
            bounds: TEST_BOUNDS,
            notices: &notices,
        };
        let pkg_root = package_root_name(CEF_VERSION, CEF_PLATFORM_ARM64);
        let layout = OfficialCacheLayout::new(tmp.path().join("cef-cache"));
        let verifier = MockVerifier::accepting();

        let run_case = |entries: Vec<ZipBuilderEntry>| -> Result<(), WebError> {
            let zip_bytes = build_zip(&entries);
            let zip_sha = hex(&Sha256::digest(&zip_bytes));
            let zip_path = tmp.path().join("bad.zip");
            fs::write(&zip_path, &zip_bytes)?;
            let cfg = OfficialRuntimeConfig {
                bundle: OfficialBundle::ConnMac,
                source_commit: "0123456789abcdef0123456789abcdef01234567".to_owned(),
                app_bundle_dir: tmp.path().join("Conn.app"),
                macos_dir: tmp.path().join("Conn.app/Contents/MacOS"),
                cef_version: CEF_VERSION.to_owned(),
                platform: CEF_PLATFORM_ARM64,
                archive_sha256: zip_sha,
                archive_bytes: zip_bytes.len() as u64,
                release_url: official_release_url(CEF_VERSION, CEF_PLATFORM_ARM64)?,
                package_root: pkg_root.clone(),
            };
            let lock = CrossProcessInstallLock::acquire(&layout, &cfg)?;
            install_official_from_zip_locked(&lock, &zip_path, &cfg, &layout, policy, &verifier)
        };

        // 1. Symlink entry rejected.
        let mut sym_entries = synthetic_valid_signed_zip_entries(&pkg_root, false);
        sym_entries.push(ZipBuilderEntry {
            name: format!("{pkg_root}/{FRAMEWORK_NAME}/Resources/link"),
            unix_mode: UNIX_S_IFLNK | 0o777,
            method: ZIP_METHOD_STORED,
            flags: 0,
            create_system: ZIP_CREATE_SYSTEM_UNIX,
            data: b"Info.plist".to_vec(),
        });
        assert!(
            run_case(sym_entries).is_err(),
            "symlink ZIP entry must be rejected"
        );

        // 2. Path traversal entry rejected.
        let mut trav_entries = synthetic_valid_signed_zip_entries(&pkg_root, false);
        trav_entries.push(ZipBuilderEntry {
            name: format!("{pkg_root}/../escape.txt"),
            unix_mode: UNIX_S_IFREG | 0o644,
            method: ZIP_METHOD_DEFLATED,
            flags: 0,
            create_system: ZIP_CREATE_SYSTEM_UNIX,
            data: b"escape".to_vec(),
        });
        assert!(
            run_case(trav_entries).is_err(),
            "path traversal ZIP entry must be rejected"
        );

        // 3. Conn Web.bundle or helper inside ZIP rejected.
        let mut extra_entries = synthetic_valid_signed_zip_entries(&pkg_root, false);
        extra_entries.push(ZipBuilderEntry {
            name: format!("{pkg_root}/Conn Web.bundle/Contents/Info.plist"),
            unix_mode: UNIX_S_IFREG | 0o644,
            method: ZIP_METHOD_DEFLATED,
            flags: 0,
            create_system: ZIP_CREATE_SYSTEM_UNIX,
            data: b"<plist/>".to_vec(),
        });
        assert!(
            run_case(extra_entries).is_err(),
            "unexpected Conn Web.bundle inside ZIP must be rejected"
        );

        // 4. Missing redistribution notice rejected.
        let mut no_notice = synthetic_valid_signed_zip_entries(&pkg_root, false);
        no_notice.retain(|e| !e.name.ends_with("CREDITS.html"));
        assert!(
            run_case(no_notice).is_err(),
            "ZIP missing redistribution notice must be rejected"
        );

        // 5. Unauthorized Mach-O disguised as resource rejected.
        let mut rogue_macho = synthetic_valid_signed_zip_entries(&pkg_root, false);
        rogue_macho.push(ZipBuilderEntry {
            name: format!("{pkg_root}/{FRAMEWORK_NAME}/Resources/sneaky.bin"),
            unix_mode: UNIX_S_IFREG | 0o644,
            method: ZIP_METHOD_DEFLATED,
            flags: 0,
            create_system: ZIP_CREATE_SYSTEM_UNIX,
            data: make_thin_arm64_macho(b"sneaky", true),
        });
        assert!(
            run_case(rogue_macho).is_err(),
            "unauthorized Mach-O disguised as resource must be rejected"
        );

        // 6. Encrypted ZIP entry rejected.
        let mut enc_entries = synthetic_valid_signed_zip_entries(&pkg_root, false);
        enc_entries.last_mut().expect("non-empty entries").flags |= ZIP_FLAG_ENCRYPTED;
        assert!(
            run_case(enc_entries).is_err(),
            "encrypted ZIP entry must be rejected"
        );

        // 7. Case-colliding ZIP entry rejected.
        let mut case_entries = synthetic_valid_signed_zip_entries(&pkg_root, false);
        case_entries.push(ZipBuilderEntry {
            name: format!("{pkg_root}/{FRAMEWORK_NAME}/Resources/ICUDTL.DAT"),
            unix_mode: UNIX_S_IFREG | 0o644,
            method: ZIP_METHOD_DEFLATED,
            flags: 0,
            create_system: ZIP_CREATE_SYSTEM_UNIX,
            data: b"dup".to_vec(),
        });
        assert!(
            run_case(case_entries).is_err(),
            "case-colliding ZIP entry must be rejected"
        );

        // 8. ZIP exceeding extracted bytes cap (zip bomb) rejected.
        let tiny_bounds_policy = OfficialPolicy {
            bounds: ZipBounds {
                max_extracted_bytes: 1024,
                ..TEST_BOUNDS
            },
            notices: &notices,
        };
        let valid_zip = build_zip(&synthetic_valid_signed_zip_entries(&pkg_root, false));
        let valid_sha = hex(&Sha256::digest(&valid_zip));
        let bomb_path = tmp.path().join("bomb.zip");
        fs::write(&bomb_path, &valid_zip)?;
        let bomb_cfg = OfficialRuntimeConfig {
            bundle: OfficialBundle::ConnMac,
            source_commit: "0123456789abcdef0123456789abcdef01234567".to_owned(),
            app_bundle_dir: tmp.path().join("Conn.app"),
            macos_dir: tmp.path().join("Conn.app/Contents/MacOS"),
            cef_version: CEF_VERSION.to_owned(),
            platform: CEF_PLATFORM_ARM64,
            archive_sha256: valid_sha,
            archive_bytes: valid_zip.len() as u64,
            release_url: official_release_url(CEF_VERSION, CEF_PLATFORM_ARM64)?,
            package_root: pkg_root,
        };
        let lock = CrossProcessInstallLock::acquire(&layout, &bomb_cfg)?;
        assert!(
            install_official_from_zip_locked(
                &lock,
                &bomb_path,
                &bomb_cfg,
                &layout,
                tiny_bounds_policy,
                &verifier,
            )
            .is_err(),
            "ZIP exceeding max_extracted_bytes cap must be rejected"
        );
        Ok(())
    }

    #[test]
    #[expect(clippy::panic_in_result_fn, reason = "test assertions")]
    fn cross_process_lock_serializes_concurrent_installers() -> Result<(), WebError> {
        use std::sync::{Arc, atomic::AtomicBool};
        use std::time::Duration;

        let tmp = tempfile::tempdir()?;
        let layout = OfficialCacheLayout::new(tmp.path().join("cef-lock-test"));
        let config = OfficialRuntimeConfig {
            bundle: OfficialBundle::ConnMac,
            source_commit: "0123456789abcdef0123456789abcdef01234567".to_owned(),
            app_bundle_dir: tmp.path().join("Conn.app"),
            macos_dir: tmp.path().join("Conn.app/Contents/MacOS"),
            cef_version: CEF_VERSION.to_owned(),
            platform: CEF_PLATFORM_ARM64,
            archive_sha256: "c".repeat(64),
            archive_bytes: 150_000_000,
            release_url: official_release_url(CEF_VERSION, CEF_PLATFORM_ARM64)?,
            package_root: package_root_name(CEF_VERSION, CEF_PLATFORM_ARM64),
        };

        let first_lock = CrossProcessInstallLock::acquire(&layout, &config)?;
        let acquired_second = Arc::new(AtomicBool::new(false));
        let acquired_flag = Arc::clone(&acquired_second);

        let handle = std::thread::spawn(move || {
            let _second = CrossProcessInstallLock::acquire(&layout, &config)
                .expect("second lock acquisition");
            acquired_flag.store(true, Ordering::Release);
        });

        std::thread::sleep(Duration::from_millis(60));
        assert!(
            !acquired_second.load(Ordering::Acquire),
            "second installer must block while first holds cross-process lock"
        );
        drop(first_lock);
        handle.join().expect("lock thread panicked");
        assert!(
            acquired_second.load(Ordering::Acquire),
            "second installer must proceed once first releases cross-process lock"
        );
        Ok(())
    }

    #[test]
    #[cfg(unix)]
    #[expect(clippy::panic_in_result_fn, reason = "test assertions")]
    fn private_0700_staging_symlink_hardlink_and_helper_policy_checks() -> Result<(), WebError> {
        use std::os::unix::fs::{MetadataExt as _, symlink};

        let tmp = tempfile::tempdir()?;
        let notices = test_notice_specs();
        let policy = OfficialPolicy {
            bounds: TEST_BOUNDS,
            notices: &notices,
        };
        let pkg_root = package_root_name(CEF_VERSION, CEF_PLATFORM_ARM64);
        let zip_bytes = build_zip(&synthetic_valid_signed_zip_entries(&pkg_root, false));
        let zip_sha = hex(&Sha256::digest(&zip_bytes));
        let zip_path = tmp.path().join("signed.zip");
        fs::write(&zip_path, &zip_bytes)?;

        let plist = official_info_plist(
            OFFICIAL_BUNDLE_ID,
            CEF_VERSION,
            &zip_sha,
            zip_bytes.len() as u64,
        );
        let exe = write_app_bundle(tmp.path(), "Conn.app", "conn", Some(&plist), true);
        let RuntimeMode::Official(config) = resolve_runtime_mode_for_exe(&exe, false, TEST_BOUNDS)?
        else {
            panic!("expected Official mode");
        };

        let layout = OfficialCacheLayout::new(tmp.path().join("cef-priv"));
        let staging = PrivateStagingDir::create(&layout)?;
        let stage_mode = fs::symlink_metadata(staging.path())?.mode() & 0o7777;
        assert_eq!(stage_mode, 0o700, "private staging dir must be mode 0700");
        drop(staging);

        let verifier = MockVerifier::accepting();
        let lock = CrossProcessInstallLock::acquire(&layout, &config)?;
        install_official_from_zip_locked(&lock, &zip_path, &config, &layout, policy, &verifier)?;
        drop(lock);

        // Fresh install runs --deep on the framework bundle and -d -r- on all 4 targets.
        assert_eq!(
            *verifier.calls.borrow(),
            vec![
                (
                    "org.cef.framework.libcef_sandbox".to_owned(),
                    EntitlementPolicy::None,
                    false,
                    true,
                ),
                (
                    "org.cef.framework.libvk_swiftshader".to_owned(),
                    EntitlementPolicy::None,
                    false,
                    true,
                ),
                (
                    "org.cef.framework.libvulkan".to_owned(),
                    EntitlementPolicy::None,
                    false,
                    true,
                ),
                (
                    "org.cef.framework".to_owned(),
                    EntitlementPolicy::None,
                    true,
                    true,
                ),
            ],
            "fresh install must verify all 4 targets with full requirement inspection and --deep on framework"
        );
        verifier.calls.borrow_mut().clear();

        let slot_mode = fs::symlink_metadata(layout.slot_dir(&config))?.mode() & 0o7777;
        assert_eq!(
            slot_mode, 0o700,
            "published official cache slot must be mode 0700"
        );

        // Helper verifier checks exact identifiers and entitlements (None vs AllowJitOnly).
        let helper_verifier = MockVerifier::accepting();
        let helpers = verify_official_helpers(&config, &helper_verifier)?;
        assert_eq!(
            helpers.helper_exe,
            config.helper_exe_path(),
            "base helper path must be Contents/MacOS/conn-cef-helper"
        );
        assert_eq!(
            helpers.renderer_exe,
            config.renderer_exe_path(),
            "renderer helper path must be Contents/MacOS/conn-cef-renderer"
        );
        let calls = helper_verifier.calls.borrow().clone();
        assert_eq!(
            calls,
            vec![
                (
                    OFFICIAL_HELPER_SIGNING_ID.to_owned(),
                    EntitlementPolicy::None,
                    false,
                    false,
                ),
                (
                    OFFICIAL_RENDERER_SIGNING_ID.to_owned(),
                    EntitlementPolicy::AllowJitOnly,
                    false,
                    false,
                ),
            ],
            "helper verification must check exact identifiers and entitlement policies"
        );

        // Symlinked helper binary must be refused.
        let renderer_path = config.renderer_exe_path();
        let real_copy = tmp.path().join("real-renderer");
        fs::rename(&renderer_path, &real_copy)?;
        symlink(&real_copy, &renderer_path)?;
        assert!(
            verify_official_helpers(&config, &helper_verifier).is_err(),
            "symlinked helper executable must be refused"
        );
        fs::remove_file(&renderer_path)?;
        fs::rename(&real_copy, &renderer_path)?;

        // Symlink inside cached slot must be refused on reuse.
        let link_in_slot = layout.framework_dir(&config).join("Resources/evil-link");
        symlink("Info.plist", &link_in_slot)?;
        assert!(
            verify_cached_official_slot(
                &layout,
                &config,
                policy,
                &verifier,
                ReuseHashMode::SignatureBound,
            )
            .is_err(),
            "symlink inside cached slot must fail reuse verification"
        );
        fs::remove_file(&link_in_slot)?;

        // Hardlinked file inside cached slot must be refused on reuse.
        let notice_file = layout.notices_dir(&config).join("README.txt");
        let hardlink_outside = tmp.path().join("hardlink-readme");
        fs::hard_link(&notice_file, &hardlink_outside)?;
        assert!(
            verify_cached_official_slot(
                &layout,
                &config,
                policy,
                &verifier,
                ReuseHashMode::SignatureBound,
            )
            .is_err(),
            "hardlinked file inside cached slot must fail reuse verification"
        );
        fs::remove_file(&hardlink_outside)?;

        // World-writable slot directory must be refused on reuse.
        set_unix_mode(&layout.slot_dir(&config), 0o777)?;
        assert!(
            verify_cached_official_slot(
                &layout,
                &config,
                policy,
                &verifier,
                ReuseHashMode::SignatureBound,
            )
            .is_err(),
            "group/world-writable cache slot must fail reuse verification"
        );
        Ok(())
    }

    #[test]
    #[expect(clippy::panic_in_result_fn, reason = "test assertions")]
    fn macho_parser_and_official_default_layout_no_env_override() -> Result<(), WebError> {
        let signed = make_thin_arm64_macho(b"signed", true);
        let parsed = parse_thin_arm64_macho(&signed).expect("valid signed thin arm64 Mach-O");
        assert_eq!(parsed.filetype, MH_DYLIB, "must report MH_DYLIB filetype");
        assert!(parsed.has_code_signature, "must detect LC_CODE_SIGNATURE");

        let unsigned = make_thin_arm64_macho(b"unsigned", false);
        let parsed_u = parse_thin_arm64_macho(&unsigned).expect("valid unsigned thin arm64 Mach-O");
        assert!(
            !parsed_u.has_code_signature,
            "unsigned Mach-O must report has_code_signature=false"
        );

        assert!(
            parse_thin_arm64_macho(b"not a macho").is_none(),
            "non-Mach-O bytes must return None"
        );

        let sys_layout = OfficialCacheLayout::default_system()?;
        assert!(
            sys_layout
                .official_root()
                .ends_with("Library/Application Support/conn-gpui/cef/official"),
            "official layout must stay rooted in Application Support/conn-gpui/cef/official: {}",
            sys_layout.official_root().display()
        );
        assert!(
            sys_layout
                .profile_dir()
                .ends_with("Library/Application Support/conn-gpui/cef/profile"),
            "official profile must stay rooted in Application Support/conn-gpui/cef/profile"
        );
        Ok(())
    }
}
