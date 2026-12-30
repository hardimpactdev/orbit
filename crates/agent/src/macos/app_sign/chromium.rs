//! Standalone Chromium (CEF) runtime signing execution on a physical signing Mac.
//!
//! Invokes the embedded trusted `conn/apps/gpui/scripts/mini_sign_chromium_runtime.py` staged
//! root-owned immutable (`0400 root:wheel` + signing-user-only Darwin ACL) under `/Library/Developer/CommandLineTools/usr/bin/python3 -I`
//! as the unprivileged active console `primary_user`, then independently inspects the sealed signed
//! ZIP, verifies the script receipt against the sealed ZIP bytes, freshly re-extracts and runs
//! `codesign` verification (configured Apple Team ID, hardened runtime, secure timestamp, strict
//! designated requirements, zero entitlements, library validation intact) on all 4 framework
//! targets, and binds the re-extracted tree back to the sealed ZIP before create-once upload.

use std::collections::{BTreeMap, BTreeSet};
use std::io::Write as _;
#[cfg(not(test))]
use std::os::unix::fs::MetadataExt as _;
#[cfg(test)]
use std::path::Path;
use std::path::PathBuf;
use std::time::Duration;

use orbit_proto::ActionError;
use orbit_proto::macos_signing::{
    CEF_FRAMEWORK_NAME, CEF_PYTHON_EXECUTABLE, CEF_UPSTREAM_BYTES, CEF_UPSTREAM_SHA256,
    ChromiumSignOrder, ChromiumSignReceipt, MAX_CEF_ARCHIVE_ENTRIES, MAX_CEF_EXTRACTED_BYTES,
    MAX_CEF_SIGNED_ZIP_BYTES, MAX_CEF_UPSTREAM_BYTES, MIN_CEF_SIGNED_ZIP_BYTES, OutputObjectRef,
    Sha256Hex, designated_requirement_for, error_code,
};
use serde_json::Value;
use sha2::{Digest as _, Sha256};
use zip::CompressionMethod;
use zip::read::{ArchiveOffset, Config as ZipConfig, ZipArchive, ZipReadOptions};

use super::{
    ARCHIVE_TOOL_TIMEOUT, DITTO_PATH, EMBEDDED_MINI_SIGN_CHROMIUM_PY, EntryKind,
    MAX_CENTRAL_DIR_BYTES, MKDIR_PATH, ObjectChannel, PLUTIL_PATH, QUICK_TOOL_TIMEOUT, RunControls,
    SigningScratch, ToolContext, ToolOutput, TreeEntry, bounded_label, check_not_fenced,
    check_unix_mode, expected_input, hex_digest, is_arm64_macho, is_disallowed_nested_bundle_dir,
    is_keychain_interaction_refused, is_macho_header, parse_top_level_plist_strings, path_str,
    scan_user_extracted_bundle, u32_le, validate_member_path, verify_signed_target,
};

/// Root-owned Apple Command Line Tools Python 3 interpreter required on physical `mini` (`3.9.6`).
pub(super) const PYTHON3_PATH: &str = CEF_PYTHON_EXECUTABLE;
pub(super) const SYSCTL_PATH: &str = "/usr/sbin/sysctl";
pub(super) const SCUTIL_PATH: &str = "/usr/sbin/scutil";
pub(super) const HOSTNAME_PATH: &str = "/bin/hostname";

/// Bounded execution timeout for `mini_sign_chromium_runtime.py` (within `ACTION_TIMEOUT` = 600s).
const CHROMIUM_SIGN_TIMEOUT: Duration = Duration::from_secs(420);

/// Maximum size accepted for the JSON receipt produced by `mini_sign_chromium_runtime.py` (1 MiB).
const MAX_SCRIPT_RECEIPT_BYTES: u64 = 1024 * 1024;

/// Tight CEF-only signed ZIP ceiling (256 MiB, matching `mini_sign_chromium_runtime.py` and proto).
pub(super) const MAX_CEF_SIGNED_ZIP_BYTES_LOCAL: u64 = MAX_CEF_SIGNED_ZIP_BYTES;

/// Tight CEF-only extracted ceiling (512 MiB, matching `mini_sign_chromium_runtime.py` and proto).
const MAX_CEF_EXTRACTED_BYTES_LOCAL: u64 = MAX_CEF_EXTRACTED_BYTES;

const SCRIPT_RECEIPT_SCHEMA_VERSION: u64 = 2;
/// The receipt's statement that Conn's own `.app` signing is on, which a runtime receipt never says.
const CONN_APP_SIGNING_FIELD: &str = "conn_app_signing_enabled";
const EXPECTED_SCRIPT_TARGET: &str = "conn-cef-runtime-darwin-arm64";
const SCRIPT_IN_NAME: &str = "mini_sign_chromium_runtime.py";
const UPSTREAM_IN_NAME: &str = "cef-upstream.tar.bz2";
const SIGNED_ZIP_IN_NAME: &str = "cef-signed.zip";
const SCRIPT_RECEIPT_IN_NAME: &str = "cef-receipt.json";
const FW_PLIST_IN_NAME: &str = "cef-fw-Info.plist";

const EXPECTED_FW_INFO_PLIST: &[(&str, &str)] = &[
    ("CFBundleIdentifier", "org.cef.framework"),
    ("CFBundleExecutable", "Chromium Embedded Framework"),
    ("CFBundlePackageType", "FMWK"),
];

/// Expected inside-out CEF signing targets (3 nested dylibs + shallow framework bundle).
struct ExpectedCefTarget {
    step: u64,
    kind: &'static str,
    target_rel: &'static str,
    macho_rel: &'static str,
    identifier: &'static str,
    deep_verify: bool,
}

const EXPECTED_CEF_TARGETS: &[ExpectedCefTarget] = &[
    ExpectedCefTarget {
        step: 1,
        kind: "macho_dylib",
        target_rel: "Chromium Embedded Framework.framework/Libraries/libcef_sandbox.dylib",
        macho_rel: "Chromium Embedded Framework.framework/Libraries/libcef_sandbox.dylib",
        identifier: "org.cef.framework.libcef_sandbox",
        deep_verify: false,
    },
    ExpectedCefTarget {
        step: 2,
        kind: "macho_dylib",
        target_rel: "Chromium Embedded Framework.framework/Libraries/libvk_swiftshader.dylib",
        macho_rel: "Chromium Embedded Framework.framework/Libraries/libvk_swiftshader.dylib",
        identifier: "org.cef.framework.libvk_swiftshader",
        deep_verify: false,
    },
    ExpectedCefTarget {
        step: 3,
        kind: "macho_dylib",
        target_rel: "Chromium Embedded Framework.framework/Libraries/libvulkan.dylib",
        macho_rel: "Chromium Embedded Framework.framework/Libraries/libvulkan.dylib",
        identifier: "org.cef.framework.libvulkan",
        deep_verify: false,
    },
    ExpectedCefTarget {
        step: 4,
        kind: "framework_bundle",
        target_rel: "Chromium Embedded Framework.framework",
        macho_rel: "Chromium Embedded Framework.framework/Chromium Embedded Framework",
        identifier: "org.cef.framework",
        deep_verify: true,
    },
];

/// Expected upstream CEF redistribution notices shipped alongside the framework.
struct PinnedNoticeSpec {
    upstream_path: &'static str,
    package_path: &'static str,
    pinned_bytes: u64,
    pinned_sha256: &'static str,
}

const EXPECTED_NOTICES: &[PinnedNoticeSpec] = &[
    PinnedNoticeSpec {
        upstream_path: "LICENSE.txt",
        package_path: "notices/LICENSE.txt",
        pinned_bytes: 1_662,
        pinned_sha256: "058c3827ffb827ff3edda471ae7e1bb1d1aa5931985f0126043ccd33409e792f",
    },
    PinnedNoticeSpec {
        upstream_path: "CREDITS.html",
        package_path: "notices/CREDITS.html",
        pinned_bytes: 5_299_626,
        pinned_sha256: "8de6e17eb43cce00aea049179433608219423bb2bf41d34c6e651015a88e6d6a",
    },
    PinnedNoticeSpec {
        upstream_path: "README.txt",
        package_path: "notices/README.txt",
        pinned_bytes: 7_512,
        pinned_sha256: "033e6018f28ab88f1577a5bc42a01afc0dd270db8a3f1bbf590847ff9e058660",
    },
];

/// Expected upstream CEF tarball pin. Production always uses the compiled-in constants; tests may
/// supply synthetic archive pins without modifying production code paths.
#[derive(Clone, Copy)]
pub(super) struct UpstreamPin<'a> {
    pub(super) sha256: &'a str,
    pub(super) bytes: u64,
    pub(super) enforce_pinned_notices: bool,
}

impl UpstreamPin<'static> {
    pub(super) const PRODUCTION: Self = Self {
        sha256: CEF_UPSTREAM_SHA256,
        bytes: CEF_UPSTREAM_BYTES,
        enforce_pinned_notices: true,
    };
}

/// Parsed verified fields from `mini_sign_chromium_runtime.py`'s receipt JSON.
struct VerifiedScriptReceipt {
    signed_entry_count: usize,
    signed_extracted_bytes: u64,
    target_macho_digests: BTreeMap<String, (u64, String)>,
    notice_digests: BTreeMap<String, (u64, String)>,
}

/// Inspected sealed signed CEF framework ZIP inventory and verified Mach-O/notice digests.
struct InspectedCefZip {
    tree: BTreeMap<String, TreeEntry>,
    entry_count: usize,
    extracted_bytes: u64,
    dylib_headers_ok: BTreeSet<String>,
}

/// Thin 64-bit little-endian arm64 `MH_DYLIB` Mach-O (`CPU_SUBTYPE_ARM64_ALL`).
fn is_arm64_macho_dylib(bytes: &[u8]) -> bool {
    bytes.len() >= 32
        && is_arm64_macho(bytes)
        && u32_le(bytes, 8) == Some(0)
        && u32_le(bytes, 12) == Some(6)
}

/// Proves execution runs on physical `mini` (never a VM, never another hostname) before touching
/// archives or signing tools.
pub(super) fn verify_physical_signing_host(tools: ToolContext<'_>) -> Result<(), ActionError> {
    let hv = tools.run(
        SYSCTL_PATH,
        &["-n", "kern.hv_vmm_present"],
        QUICK_TOOL_TIMEOUT,
        error_code::HOST_REFUSED,
        "sysctl kern.hv_vmm_present",
    )?;
    if hv.stdout.trim() != "0" {
        return Err(ActionError::coded(
            error_code::HOST_REFUSED,
            "macos.app_sign refuses to execute inside a virtual machine",
        ));
    }

    let local_host = tools.run(
        SCUTIL_PATH,
        &["--get", "LocalHostName"],
        QUICK_TOOL_TIMEOUT,
        error_code::HOST_REFUSED,
        "scutil LocalHostName",
    )?;
    let local_name = local_host.stdout.trim();
    if local_name.is_empty() {
        return Err(ActionError::coded(
            error_code::HOST_REFUSED,
            "LocalHostName must be non-empty on physical signing host",
        ));
    }

    let short_host = tools.run(
        HOSTNAME_PATH,
        &["-s"],
        QUICK_TOOL_TIMEOUT,
        error_code::HOST_REFUSED,
        "hostname -s",
    )?;
    let short_name = short_host.stdout.trim();
    if short_name.is_empty() || !local_name.eq_ignore_ascii_case(short_name) {
        return Err(ActionError::coded(
            error_code::HOST_REFUSED,
            "LocalHostName and hostname -s must be non-empty and consistent on physical signing host",
        ));
    }
    Ok(())
}

/// Verifies Apple Command Line Tools Python 3 (`/Library/Developer/CommandLineTools/usr/bin/python3`)
/// is root-owned (non-writable by group/world in production) and executes cleanly under `-I` with
/// Python 3.9+.
fn verify_python_interpreter(tools: ToolContext<'_>) -> Result<(), ActionError> {
    #[cfg(not(test))]
    {
        let meta = std::fs::metadata(PYTHON3_PATH).map_err(|_| {
            ActionError::coded(
                error_code::HOST_REFUSED,
                "Apple Command Line Tools python3 is unavailable on signing host",
            )
        })?;
        let mode = meta.mode() & 0o7777;
        if !meta.is_file() || meta.uid() != 0 || (mode & 0o022) != 0 || (mode & 0o111) == 0 {
            return Err(ActionError::coded(
                error_code::HOST_REFUSED,
                "Apple Command Line Tools python3 must be a root-owned non-writable executable",
            ));
        }
    }

    let out = tools.run(
        PYTHON3_PATH,
        &["-I", "--version"],
        QUICK_TOOL_TIMEOUT,
        error_code::HOST_REFUSED,
        "python3 -I --version",
    )?;
    let combined = if out.stdout.trim().is_empty() {
        out.stderr.trim()
    } else {
        out.stdout.trim()
    };
    if !is_supported_python_version(combined) {
        return Err(ActionError::coded(
            error_code::HOST_REFUSED,
            "Apple Command Line Tools python3 version must be Python 3.9+",
        ));
    }
    Ok(())
}

fn is_supported_python_version(output: &str) -> bool {
    let Some(rest) = output.trim().strip_prefix("Python ") else {
        return false;
    };
    let mut parts = rest.split('.');
    let Some(major) = parts.next().and_then(|s| s.parse::<u32>().ok()) else {
        return false;
    };
    let Some(minor) = parts.next().and_then(|s| s.parse::<u32>().ok()) else {
        return false;
    };
    major == 3 && minor >= 9
}

/// The embedded script as the Agent runs it: its receipt states Conn's `.app` signing under [`CONN_APP_SIGNING_FIELD`].
///
/// The script is the desktop client's, whose own runtime builder shares the constant, and names the member itself. The
/// Agent owns the receipt it asks for, so it sets that one name. A script that does not write the constant to exactly one
/// quoted member is refused before anything runs.
fn chromium_script() -> Result<String, ActionError> {
    const VALUE: &str = "\": CONN_MAC_APP_SIGNING_ENABLED,";
    let unexpected = || {
        ActionError::coded(
            error_code::SIGN_FAILED,
            "embedded mini_sign_chromium_runtime.py does not state Conn app signing exactly once",
        )
    };
    let script = std::str::from_utf8(EMBEDDED_MINI_SIGN_CHROMIUM_PY).map_err(|_| unexpected())?;
    let (before, after) = script.split_once(VALUE).ok_or_else(unexpected)?;
    let (before, member) = before.rsplit_once('"').ok_or_else(unexpected)?;
    let is_name = |b: u8| b.is_ascii_lowercase() || b == b'_';
    if after.contains(VALUE) || member.is_empty() || !member.bytes().all(is_name) {
        return Err(unexpected());
    }
    Ok(format!("{before}\"{CONN_APP_SIGNING_FIELD}{VALUE}{after}"))
}

fn stage_embedded_chromium_script(scratch: &SigningScratch) -> Result<PathBuf, ActionError> {
    let script = chromium_script()?;
    let mut file = scratch
        .create_in_file(SCRIPT_IN_NAME)
        .map_err(|err| ActionError::coded(error_code::SIGN_FAILED, err))?;
    file.write_all(script.as_bytes()).map_err(|_| {
        ActionError::coded(
            error_code::SIGN_FAILED,
            "failed to stage embedded mini_sign_chromium_runtime.py",
        )
    })?;
    scratch
        .seal_in_file_fd(&file)
        .map_err(|err| ActionError::coded(error_code::SIGN_FAILED, err))?;
    Ok(scratch.in_file_path(SCRIPT_IN_NAME))
}

/// Classifies a non-zero `mini_sign_chromium_runtime.py` exit into Orbit's stable signing error
/// codes without echoing raw stdout/stderr into diagnostics or logs.
fn classify_chromium_script_failure(out: &ToolOutput) -> ActionError {
    if is_keychain_interaction_refused(out) {
        return ActionError::coded(
            error_code::SESSION_UNAVAILABLE,
            "Chromium signing failed: non-interactive keychain access unavailable",
        );
    }
    let exit_code = out
        .code
        .map_or_else(|| "signal".to_owned(), |c| c.to_string());
    let bracketed = out.stderr.lines().find_map(|line| {
        let rest = line.trim().strip_prefix("mini_sign_chromium_runtime: [")?;
        let end = rest.find(']')?;
        Some(&rest[..end])
    });
    match bracketed {
        Some(error_code::VALIDATION_FAILED) => ActionError::coded(
            error_code::VALIDATION_FAILED,
            format!("mini_sign_chromium_runtime rejected signing inputs (exit status {exit_code})"),
        ),
        Some(error_code::HOST_REFUSED) => ActionError::coded(
            error_code::HOST_REFUSED,
            format!(
                "mini_sign_chromium_runtime refused host environment (exit status {exit_code})"
            ),
        ),
        Some(error_code::SESSION_UNAVAILABLE) => ActionError::coded(
            error_code::SESSION_UNAVAILABLE,
            format!(
                "mini_sign_chromium_runtime signing session unavailable (exit status {exit_code})"
            ),
        ),
        Some(error_code::IDENTITY_UNAVAILABLE) => ActionError::coded(
            error_code::IDENTITY_UNAVAILABLE,
            format!(
                "mini_sign_chromium_runtime signing identity unavailable (exit status {exit_code})"
            ),
        ),
        Some(error_code::INPUT_MISMATCH) => ActionError::coded(
            error_code::INPUT_MISMATCH,
            format!(
                "mini_sign_chromium_runtime rejected upstream CEF archive digest/size (exit status {exit_code})"
            ),
        ),
        Some(error_code::ARCHIVE_INVALID) => ActionError::coded(
            error_code::ARCHIVE_INVALID,
            format!(
                "mini_sign_chromium_runtime rejected malformed archive (exit status {exit_code})"
            ),
        ),
        Some(error_code::POLICY_VIOLATION) => ActionError::coded(
            error_code::POLICY_VIOLATION,
            format!(
                "mini_sign_chromium_runtime rejected CEF signing policy violation (exit status {exit_code})"
            ),
        ),
        Some(error_code::VERIFY_FAILED) => ActionError::coded(
            error_code::VERIFY_FAILED,
            format!(
                "mini_sign_chromium_runtime post-sign verification failed (exit status {exit_code})"
            ),
        ),
        Some(error_code::OUTPUT_FAILED) => ActionError::coded(
            error_code::OUTPUT_FAILED,
            format!(
                "mini_sign_chromium_runtime failed to write output archive (exit status {exit_code})"
            ),
        ),
        _ => ActionError::coded(
            error_code::SIGN_FAILED,
            format!("mini_sign_chromium_runtime failed (exit status {exit_code})"),
        ),
    }
}

/// Strictly validates the JSON receipt emitted by `mini_sign_chromium_runtime.py` and binds it to
/// the order, pinned upstream digest, and sealed signed ZIP bytes/SHA-256.
#[expect(
    clippy::too_many_arguments,
    reason = "validates every independent field of the Chromium signing script receipt"
)]
fn validate_script_receipt(
    receipt_val: &Value,
    stdout_text: &str,
    order: &ChromiumSignOrder,
    pin: UpstreamPin<'_>,
    pkg_root: &str,
    team_id: &str,
    sealed_zip_bytes: u64,
    sealed_zip_sha: &str,
) -> Result<VerifiedScriptReceipt, ActionError> {
    let stdout_val: Value = serde_json::from_str(stdout_text.trim()).map_err(|_| {
        ActionError::coded(
            error_code::VERIFY_FAILED,
            "mini_sign_chromium_runtime stdout did not contain valid JSON receipt",
        )
    })?;
    if stdout_val != *receipt_val {
        return Err(ActionError::coded(
            error_code::VERIFY_FAILED,
            "mini_sign_chromium_runtime stdout receipt disagreed with sealed receipt file",
        ));
    }

    let obj = receipt_val.as_object().ok_or_else(|| {
        ActionError::coded(
            error_code::VERIFY_FAILED,
            "mini_sign_chromium_runtime receipt must be a JSON object",
        )
    })?;

    let req_str = |key: &str| -> Result<&str, ActionError> {
        obj.get(key).and_then(Value::as_str).ok_or_else(|| {
            ActionError::coded(
                error_code::VERIFY_FAILED,
                format!("Chromium script receipt missing string field {key}"),
            )
        })
    };
    let req_u64 = |key: &str| -> Result<u64, ActionError> {
        obj.get(key).and_then(Value::as_u64).ok_or_else(|| {
            ActionError::coded(
                error_code::VERIFY_FAILED,
                format!("Chromium script receipt missing integer field {key}"),
            )
        })
    };
    let req_bool = |key: &str| -> Result<bool, ActionError> {
        obj.get(key).and_then(Value::as_bool).ok_or_else(|| {
            ActionError::coded(
                error_code::VERIFY_FAILED,
                format!("Chromium script receipt missing boolean field {key}"),
            )
        })
    };

    if req_u64("schema_version")? != SCRIPT_RECEIPT_SCHEMA_VERSION {
        return Err(ActionError::coded(
            error_code::VERIFY_FAILED,
            "Chromium script receipt schema_version mismatch",
        ));
    }
    if req_str("target")? != EXPECTED_SCRIPT_TARGET {
        return Err(ActionError::coded(
            error_code::VERIFY_FAILED,
            "Chromium script receipt target mismatch",
        ));
    }
    if req_str("package_root_name")? != pkg_root {
        return Err(ActionError::coded(
            error_code::VERIFY_FAILED,
            "Chromium script receipt package_root_name mismatch",
        ));
    }
    if req_str("team_id")? != team_id {
        return Err(ActionError::coded(
            error_code::VERIFY_FAILED,
            "Chromium script receipt team_id mismatch",
        ));
    }
    if !req_bool("hardened_runtime")? {
        return Err(ActionError::coded(
            error_code::VERIFY_FAILED,
            "Chromium script receipt did not confirm hardened_runtime=true",
        ));
    }
    if !req_bool("library_validation_intact")? {
        return Err(ActionError::coded(
            error_code::POLICY_VIOLATION,
            "Chromium script receipt did not confirm library_validation_intact=true",
        ));
    }
    if req_bool(CONN_APP_SIGNING_FIELD)? {
        return Err(ActionError::coded(
            error_code::POLICY_VIOLATION,
            "Chromium script receipt unexpectedly reported conn_app_signing_enabled=true",
        ));
    }
    let top_entitlements = obj
        .get("entitlements")
        .and_then(Value::as_array)
        .ok_or_else(|| {
            ActionError::coded(
                error_code::POLICY_VIOLATION,
                "Chromium script receipt missing entitlements array",
            )
        })?;
    if !top_entitlements.is_empty() {
        return Err(ActionError::coded(
            error_code::POLICY_VIOLATION,
            "Chromium script receipt reported non-empty entitlements (expected zero)",
        ));
    }
    if req_str("cef_version")? != order.chromium.cef_version() {
        return Err(ActionError::coded(
            error_code::VERIFY_FAILED,
            "Chromium script receipt cef_version mismatch",
        ));
    }
    if req_str("cef_platform")? != order.chromium.platform() {
        return Err(ActionError::coded(
            error_code::VERIFY_FAILED,
            "Chromium script receipt cef_platform mismatch",
        ));
    }
    if req_str("cef_archive_sha256")? != pin.sha256 {
        return Err(ActionError::coded(
            error_code::VERIFY_FAILED,
            "Chromium script receipt cef_archive_sha256 does not match pinned upstream archive",
        ));
    }

    // Bind script receipt to the exact sealed signed ZIP bytes and SHA-256 computed by root.
    if req_u64("signed_zip_bytes")? != sealed_zip_bytes
        || req_str("signed_zip_sha256")? != sealed_zip_sha
    {
        return Err(ActionError::coded(
            error_code::VERIFY_FAILED,
            "Chromium script receipt signed_zip_bytes/sha256 does not match sealed output ZIP",
        ));
    }

    let entry_count_u64 = req_u64("signed_entry_count")?;
    let signed_entry_count = usize::try_from(entry_count_u64).map_err(|_| {
        ActionError::coded(
            error_code::VERIFY_FAILED,
            "Chromium script receipt signed_entry_count overflow",
        )
    })?;
    if signed_entry_count == 0 || signed_entry_count > MAX_CEF_ARCHIVE_ENTRIES {
        return Err(ActionError::coded(
            error_code::VERIFY_FAILED,
            "Chromium script receipt signed_entry_count out of bounds",
        ));
    }
    let signed_extracted_bytes = req_u64("signed_extracted_bytes")?;
    if signed_extracted_bytes == 0 || signed_extracted_bytes > MAX_CEF_EXTRACTED_BYTES_LOCAL {
        return Err(ActionError::coded(
            error_code::VERIFY_FAILED,
            "Chromium script receipt signed_extracted_bytes out of bounds",
        ));
    }

    // Validate all 4 inside-out signed targets (3 dylibs + framework), zero entitlements everywhere.
    let signed_targets = obj
        .get("signed_targets")
        .and_then(Value::as_array)
        .ok_or_else(|| {
            ActionError::coded(
                error_code::VERIFY_FAILED,
                "Chromium script receipt missing signed_targets array",
            )
        })?;
    if signed_targets.len() != EXPECTED_CEF_TARGETS.len() {
        return Err(ActionError::coded(
            error_code::VERIFY_FAILED,
            format!(
                "Chromium script receipt reported {} signed_targets, expected {}",
                signed_targets.len(),
                EXPECTED_CEF_TARGETS.len()
            ),
        ));
    }

    let mut target_macho_digests = BTreeMap::new();
    for (got, expected) in signed_targets.iter().zip(EXPECTED_CEF_TARGETS) {
        let t_obj = got.as_object().ok_or_else(|| {
            ActionError::coded(
                error_code::VERIFY_FAILED,
                "Chromium script receipt signed_target entry is not an object",
            )
        })?;
        let step_ok = t_obj.get("step").and_then(Value::as_u64) == Some(expected.step);
        let kind_ok = t_obj.get("kind").and_then(Value::as_str) == Some(expected.kind);
        let target_ok =
            t_obj.get("target_path").and_then(Value::as_str) == Some(expected.target_rel);
        let macho_ok = t_obj.get("macho_path").and_then(Value::as_str) == Some(expected.macho_rel);
        let id_ok = t_obj.get("identifier").and_then(Value::as_str) == Some(expected.identifier);
        let team_ok = t_obj.get("team_id").and_then(Value::as_str) == Some(team_id);
        let runtime_ok = t_obj.get("hardened_runtime").and_then(Value::as_bool) == Some(true);
        let lv_ok = t_obj
            .get("library_validation_intact")
            .and_then(Value::as_bool)
            == Some(true);
        let ent_ok = t_obj
            .get("entitlements")
            .and_then(Value::as_array)
            .is_some_and(Vec::is_empty);
        if !ent_ok || !lv_ok {
            return Err(ActionError::coded(
                error_code::POLICY_VIOLATION,
                format!(
                    "Chromium target {} violated zero-entitlements or library-validation policy",
                    expected.identifier
                ),
            ));
        }
        if !(step_ok && kind_ok && target_ok && macho_ok && id_ok && team_ok && runtime_ok) {
            return Err(ActionError::coded(
                error_code::VERIFY_FAILED,
                format!(
                    "Chromium script receipt target metadata mismatch for {}",
                    expected.identifier
                ),
            ));
        }
        let macho_bytes = t_obj
            .get("signed_macho_bytes")
            .and_then(Value::as_u64)
            .filter(|&n| n > 0 && n <= MAX_CEF_EXTRACTED_BYTES_LOCAL)
            .ok_or_else(|| {
                ActionError::coded(
                    error_code::VERIFY_FAILED,
                    format!(
                        "Chromium script receipt invalid signed_macho_bytes for {}",
                        expected.identifier
                    ),
                )
            })?;
        let macho_sha = t_obj
            .get("signed_macho_sha256")
            .and_then(Value::as_str)
            .filter(|s| Sha256Hex::parse(s).is_some_and(|h| h.as_str() == *s))
            .ok_or_else(|| {
                ActionError::coded(
                    error_code::VERIFY_FAILED,
                    format!(
                        "Chromium script receipt invalid signed_macho_sha256 for {}",
                        expected.identifier
                    ),
                )
            })?;
        target_macho_digests.insert(
            expected.macho_rel.to_owned(),
            (macho_bytes, macho_sha.to_owned()),
        );
    }

    // Validate exact 3 redistribution notices.
    let notices = obj
        .get("redistribution_notices")
        .and_then(Value::as_array)
        .ok_or_else(|| {
            ActionError::coded(
                error_code::VERIFY_FAILED,
                "Chromium script receipt missing redistribution_notices array",
            )
        })?;
    if notices.len() != EXPECTED_NOTICES.len() {
        return Err(ActionError::coded(
            error_code::VERIFY_FAILED,
            "Chromium script receipt redistribution_notices count mismatch",
        ));
    }
    let mut notice_digests = BTreeMap::new();
    for (got, expected) in notices.iter().zip(EXPECTED_NOTICES) {
        let n_obj = got.as_object().ok_or_else(|| {
            ActionError::coded(
                error_code::VERIFY_FAILED,
                "Chromium script receipt notice entry is not an object",
            )
        })?;
        if n_obj.get("upstream_path").and_then(Value::as_str) != Some(expected.upstream_path)
            || n_obj.get("package_path").and_then(Value::as_str) != Some(expected.package_path)
        {
            return Err(ActionError::coded(
                error_code::VERIFY_FAILED,
                "Chromium script receipt redistribution notice path mismatch",
            ));
        }
        let n_bytes = n_obj
            .get("bytes")
            .and_then(Value::as_u64)
            .filter(|&n| n > 0)
            .ok_or_else(|| {
                ActionError::coded(
                    error_code::VERIFY_FAILED,
                    "Chromium script receipt invalid notice byte size",
                )
            })?;
        let n_sha = n_obj
            .get("sha256")
            .and_then(Value::as_str)
            .filter(|s| Sha256Hex::parse(s).is_some_and(|h| h.as_str() == *s))
            .ok_or_else(|| {
                ActionError::coded(
                    error_code::VERIFY_FAILED,
                    "Chromium script receipt invalid notice sha256",
                )
            })?;
        if pin.enforce_pinned_notices
            && (n_bytes != expected.pinned_bytes || n_sha != expected.pinned_sha256)
        {
            return Err(ActionError::coded(
                error_code::POLICY_VIOLATION,
                format!(
                    "Chromium script receipt notice {} did not match pinned upstream digest",
                    expected.package_path
                ),
            ));
        }
        notice_digests.insert(
            expected.package_path.to_owned(),
            (n_bytes, n_sha.to_owned()),
        );
    }

    Ok(VerifiedScriptReceipt {
        signed_entry_count,
        signed_extracted_bytes,
        target_macho_digests,
        notice_digests,
    })
}

/// Independently inspects the immutable sealed signed CEF ZIP under `in/` in Rust: enforces tight
/// 256 MiB ZIP / 512 MiB extracted / 2048 entry bounds, Unix modes, zero symlinks, header
/// consistency, exact root `conn-cef-<version>-<platform>/`, ONLY `Chromium Embedded Framework.framework/`
/// and `notices/{LICENSE.txt,CREDITS.html,README.txt}`, exact 4 arm64 `MH_DYLIB` binaries, zero
/// extra executables or bundles, and captures `Resources/Info.plist` for `plutil` verification.
fn inspect_signed_cef_zip(
    scratch: &SigningScratch,
    in_zip_name: &str,
    pkg_root: &str,
) -> Result<InspectedCefZip, ActionError> {
    let err_code = error_code::VERIFY_FAILED;
    let (file, st) = scratch
        .open_in_file(in_zip_name)
        .map_err(|_| ActionError::coded(err_code, "failed to open sealed signed CEF zip"))?;
    let file_len = u64::try_from(st.st_size)
        .map_err(|_| ActionError::coded(err_code, "failed to stat sealed signed CEF zip"))?;
    if !(22..=MAX_CEF_SIGNED_ZIP_BYTES_LOCAL).contains(&file_len) {
        return Err(ActionError::coded(
            err_code,
            format!("signed CEF zip length {file_len} is out of bounds"),
        ));
    }

    let config = ZipConfig {
        archive_offset: ArchiveOffset::Known(0),
    };
    let mut archive = ZipArchive::with_config(config, file)
        .map_err(|_| ActionError::coded(err_code, "signed CEF output is not a valid plain zip"))?;
    let entry_count = archive.len();
    if entry_count == 0 || entry_count > MAX_CEF_ARCHIVE_ENTRIES {
        return Err(ActionError::coded(
            err_code,
            format!(
                "signed CEF zip entry count {entry_count} outside 1..={MAX_CEF_ARCHIVE_ENTRIES}"
            ),
        ));
    }
    if file_len.saturating_sub(archive.central_directory_start()) > MAX_CENTRAL_DIR_BYTES {
        return Err(ActionError::coded(
            err_code,
            "signed CEF zip central directory exceeds size cap",
        ));
    }
    if archive.has_duplicate_names() {
        return Err(ActionError::coded(
            err_code,
            "signed CEF zip contains duplicate entry names",
        ));
    }
    if archive
        .has_overlapping_entries()
        .map_err(|_| ActionError::coded(err_code, "corrupt signed CEF zip entry offsets"))?
    {
        return Err(ActionError::coded(
            err_code,
            "signed CEF zip contains overlapping entries",
        ));
    }

    let pkg_prefix = format!("{pkg_root}/");
    let fw_plist_rel = format!("{CEF_FRAMEWORK_NAME}/Resources/Info.plist");
    let mut total_uncompressed = 0u64;
    let mut seen_lower = BTreeSet::new();
    let mut inventory: BTreeMap<String, TreeEntry> = BTreeMap::new();
    let mut dylib_headers_ok = BTreeSet::new();
    let mut captured_fw_plist = false;

    for index in 0..entry_count {
        let (name, is_dir, perm, uncompressed_size) = {
            let entry = archive
                .by_index_raw(index)
                .map_err(|_| ActionError::coded(err_code, "corrupt signed CEF zip entry"))?;
            let raw_name = entry
                .name()
                .map_err(|_| ActionError::coded(err_code, "signed CEF zip entry path not UTF-8"))?;
            let safe_name = bounded_label(&raw_name, 96);
            if entry.encrypted() {
                return Err(ActionError::coded(
                    err_code,
                    format!("{safe_name}: encrypted zip members are not accepted"),
                ));
            }
            if !matches!(
                entry.compression(),
                CompressionMethod::Stored | CompressionMethod::Deflated
            ) {
                return Err(ActionError::coded(
                    err_code,
                    format!("{safe_name}: unsupported zip compression method"),
                ));
            }
            if entry.system() != zip::System::Unix {
                return Err(ActionError::coded(
                    err_code,
                    format!("{safe_name}: zip member lacks Unix file mode"),
                ));
            }
            let unix_mode = entry.external_attributes() >> 16;
            if entry.is_symlink() {
                return Err(ActionError::coded(
                    err_code,
                    format!("{safe_name}: symlink zip members are not accepted in CEF package"),
                ));
            }
            let file_type = unix_mode & 0o170_000;
            let is_dir = match file_type {
                0o100_000 => false,
                0o040_000 => true,
                0o120_000 => {
                    return Err(ActionError::coded(
                        err_code,
                        format!("{safe_name}: symlink zip members are not accepted in CEF package"),
                    ));
                }
                _ => {
                    return Err(ActionError::coded(
                        err_code,
                        format!("{safe_name}: unsupported zip file type 0o{file_type:o}"),
                    ));
                }
            };
            let perm = unix_mode & 0o7777;
            check_unix_mode(&safe_name, perm, is_dir).map_err(|err| err.with_code(err_code))?;
            let size = entry.size();
            if is_dir && size != 0 {
                return Err(ActionError::coded(
                    err_code,
                    format!("{safe_name}: directory member carries non-zero data"),
                ));
            }
            if !is_dir && raw_name.ends_with('/') {
                return Err(ActionError::coded(
                    err_code,
                    format!("{safe_name}: regular file member ends with '/'"),
                ));
            }
            if entry.enclosed_name().is_none() {
                return Err(ActionError::coded(
                    err_code,
                    format!("{safe_name}: unsafe zip member path"),
                ));
            }
            (raw_name.into_owned(), is_dir, perm, size)
        };

        let normalized =
            validate_member_path(&name, pkg_root, is_dir).map_err(|err| err.with_code(err_code))?;
        if !seen_lower.insert(normalized.to_ascii_lowercase()) {
            return Err(ActionError::coded(
                err_code,
                format!(
                    "{}: duplicate or case-colliding signed CEF zip entry",
                    bounded_label(normalized, 96)
                ),
            ));
        }

        let mut consistent = archive
            .by_index_with_options(
                index,
                ZipReadOptions::new().enforce_header_consistency(true),
            )
            .map_err(|_| {
                ActionError::coded(
                    err_code,
                    "signed CEF zip local header disagrees with central directory",
                )
            })?;

        if normalized == pkg_root {
            if !is_dir {
                return Err(ActionError::coded(
                    err_code,
                    "signed CEF package root is not a real directory",
                ));
            }
            continue;
        }

        let Some(rel) = normalized.strip_prefix(&pkg_prefix) else {
            return Err(ActionError::coded(
                err_code,
                format!(
                    "{}: member sits outside {pkg_root}/",
                    bounded_label(normalized, 96)
                ),
            ));
        };

        let mut cursor = 0usize;
        while let Some(slash) = rel[cursor..].find('/') {
            let parent = &rel[..cursor + slash];
            match inventory.get(parent) {
                Some(TreeEntry {
                    kind: EntryKind::Dir,
                    ..
                }) => {}
                Some(_) => {
                    return Err(ActionError::coded(
                        err_code,
                        format!(
                            "{}: signed CEF zip entry collides with ancestor file",
                            bounded_label(rel, 96)
                        ),
                    ));
                }
                None => {
                    if inventory.len() >= MAX_CEF_ARCHIVE_ENTRIES {
                        return Err(ActionError::coded(
                            err_code,
                            format!("signed CEF zip exceeds {MAX_CEF_ARCHIVE_ENTRIES} entries"),
                        ));
                    }
                    inventory.insert(
                        parent.to_owned(),
                        TreeEntry {
                            kind: EntryKind::Dir,
                            mode: 0o755,
                        },
                    );
                }
            }
            cursor += slash + 1;
        }

        if is_dir {
            match inventory.get_mut(rel) {
                Some(TreeEntry {
                    kind: EntryKind::Dir,
                    mode,
                }) => *mode = perm,
                Some(_) => {
                    return Err(ActionError::coded(
                        err_code,
                        format!(
                            "{}: directory collides with file entry",
                            bounded_label(rel, 96)
                        ),
                    ));
                }
                None => {
                    if inventory.len() >= MAX_CEF_ARCHIVE_ENTRIES {
                        return Err(ActionError::coded(
                            err_code,
                            format!("signed CEF zip exceeds {MAX_CEF_ARCHIVE_ENTRIES} entries"),
                        ));
                    }
                    inventory.insert(
                        rel.to_owned(),
                        TreeEntry {
                            kind: EntryKind::Dir,
                            mode: perm,
                        },
                    );
                }
            }
        } else {
            if inventory.contains_key(rel) {
                return Err(ActionError::coded(
                    err_code,
                    format!(
                        "{}: file collides with directory entry",
                        bounded_label(rel, 96)
                    ),
                ));
            }
            if inventory.len() >= MAX_CEF_ARCHIVE_ENTRIES {
                return Err(ActionError::coded(
                    err_code,
                    format!("signed CEF zip exceeds {MAX_CEF_ARCHIVE_ENTRIES} entries"),
                ));
            }
            let mut capture_file = if rel == fw_plist_rel {
                captured_fw_plist = true;
                Some(
                    scratch
                        .create_in_file(FW_PLIST_IN_NAME)
                        .map_err(|err| ActionError::coded(err_code, err))?,
                )
            } else {
                None
            };
            let (actual_size, sha256, is_macho, is_arm64, is_arm64_dylib) =
                stream_inspect_cef_member(
                    &mut consistent,
                    &mut total_uncompressed,
                    capture_file.as_mut(),
                    err_code,
                )?;
            if actual_size != uncompressed_size {
                return Err(ActionError::coded(
                    err_code,
                    format!(
                        "{}: decompressed size disagrees with zip header",
                        bounded_label(rel, 96)
                    ),
                ));
            }
            if let Some(file) = capture_file {
                scratch
                    .seal_in_file_fd(&file)
                    .map_err(|err| ActionError::coded(err_code, err))?;
            }
            if is_arm64_dylib {
                dylib_headers_ok.insert(rel.to_owned());
            }
            inventory.insert(
                rel.to_owned(),
                TreeEntry {
                    kind: EntryKind::File {
                        size: actual_size,
                        sha256,
                        is_macho,
                        is_arm64_macho: is_arm64,
                    },
                    mode: perm,
                },
            );
        }
    }

    if !captured_fw_plist {
        return Err(ActionError::coded(
            err_code,
            "signed CEF package missing Chromium Embedded Framework.framework/Resources/Info.plist",
        ));
    }

    Ok(InspectedCefZip {
        tree: inventory,
        entry_count,
        extracted_bytes: total_uncompressed,
        dylib_headers_ok,
    })
}

fn stream_inspect_cef_member<R: std::io::Read>(
    reader: &mut R,
    total_bytes: &mut u64,
    mut capture: Option<&mut std::fs::File>,
    err_code: &'static str,
) -> Result<(u64, String, bool, bool, bool), ActionError> {
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 64 * 1024];
    let mut header = [0u8; 32];
    let mut header_len = 0usize;
    let mut file_bytes = 0u64;
    loop {
        let n = reader
            .read(&mut buf)
            .map_err(|_| ActionError::coded(err_code, "failed to read signed CEF zip member"))?;
        if n == 0 {
            break;
        }
        let chunk_len = n as u64;
        file_bytes = file_bytes
            .checked_add(chunk_len)
            .ok_or_else(|| ActionError::coded(err_code, "CEF member size overflow"))?;
        *total_bytes = total_bytes
            .checked_add(chunk_len)
            .ok_or_else(|| ActionError::coded(err_code, "CEF extracted size overflow"))?;
        if *total_bytes > MAX_CEF_EXTRACTED_BYTES_LOCAL {
            return Err(ActionError::coded(
                err_code,
                format!("signed CEF zip exceeds {MAX_CEF_EXTRACTED_BYTES_LOCAL} extracted bytes"),
            ));
        }
        if header_len < header.len() {
            let take = (header.len() - header_len).min(n);
            header[header_len..header_len + take].copy_from_slice(&buf[..take]);
            header_len += take;
        }
        hasher.update(&buf[..n]);
        if let Some(dst) = capture.as_deref_mut() {
            dst.write_all(&buf[..n]).map_err(|_| {
                ActionError::coded(err_code, "failed to stage immutable CEF Info.plist")
            })?;
        }
    }
    let head = &header[..header_len];
    Ok((
        file_bytes,
        hex_digest(&hasher.finalize()),
        is_macho_header(head),
        is_arm64_macho(head),
        is_arm64_macho_dylib(head),
    ))
}

/// Validates the independently inspected sealed signed CEF ZIP tree against the closed CEF-only
/// layout policy, `Resources/Info.plist`, and the verified script receipt.
fn validate_signed_cef_tree(
    inspected: &InspectedCefZip,
    receipt: &VerifiedScriptReceipt,
    fw_info_plist_xml: &str,
) -> Result<(), ActionError> {
    if inspected.entry_count != receipt.signed_entry_count
        || inspected.extracted_bytes != receipt.signed_extracted_bytes
    {
        return Err(ActionError::coded(
            error_code::VERIFY_FAILED,
            "sealed signed CEF zip entry count or extracted bytes disagreed with receipt",
        ));
    }

    let fw_plist = parse_top_level_plist_strings(fw_info_plist_xml)
        .map_err(|err| err.with_code(error_code::VERIFY_FAILED))?;
    for &(key, want) in EXPECTED_FW_INFO_PLIST {
        if fw_plist.get(key).map(String::as_str) != Some(want) {
            return Err(ActionError::coded(
                error_code::VERIFY_FAILED,
                format!("signed CEF framework Info.plist {key} does not match expected policy"),
            ));
        }
    }

    let fw_slash = format!("{CEF_FRAMEWORK_NAME}/");
    let code_sig_dir = format!("{CEF_FRAMEWORK_NAME}/_CodeSignature");
    let code_resources_rel = format!("{CEF_FRAMEWORK_NAME}/_CodeSignature/CodeResources");

    // Top-level entries under `conn-cef-<version>-<platform>/` must be ONLY
    // `Chromium Embedded Framework.framework/` and `notices/` (no conn-app, helpers, or bundles).
    if !matches!(
        inspected.tree.get(CEF_FRAMEWORK_NAME),
        Some(TreeEntry {
            kind: EntryKind::Dir,
            ..
        })
    ) || !matches!(
        inspected.tree.get("notices"),
        Some(TreeEntry {
            kind: EntryKind::Dir,
            ..
        })
    ) {
        return Err(ActionError::coded(
            error_code::VERIFY_FAILED,
            "signed CEF package missing required framework or notices directory",
        ));
    }

    let expected_machos: BTreeSet<&str> =
        EXPECTED_CEF_TARGETS.iter().map(|t| t.macho_rel).collect();
    let expected_notices: BTreeSet<&str> =
        EXPECTED_NOTICES.iter().map(|n| n.package_path).collect();

    for (rel, entry) in &inspected.tree {
        if rel == CEF_FRAMEWORK_NAME || rel == "notices" {
            continue;
        }
        if let Some(fw_inner) = rel.strip_prefix(&fw_slash) {
            match &entry.kind {
                EntryKind::Dir => {
                    if rel != &code_sig_dir && rel.split('/').any(|seg| seg == "_CodeSignature") {
                        return Err(ActionError::coded(
                            error_code::VERIFY_FAILED,
                            format!("unexpected _CodeSignature directory in signed CEF: {rel}"),
                        ));
                    }
                    if is_disallowed_nested_bundle_dir(fw_inner) {
                        return Err(ActionError::coded(
                            error_code::POLICY_VIOLATION,
                            format!(
                                "{}: disallowed nested bundle inside CEF framework",
                                bounded_label(rel, 96)
                            ),
                        ));
                    }
                }
                EntryKind::File {
                    size,
                    sha256,
                    is_macho,
                    ..
                } => {
                    if rel == &code_resources_rel {
                        if *size == 0 || *is_macho || (entry.mode & 0o111) != 0 {
                            return Err(ActionError::coded(
                                error_code::VERIFY_FAILED,
                                "invalid CodeResources entry in signed CEF framework",
                            ));
                        }
                        continue;
                    }
                    if rel.split('/').any(|seg| seg == "_CodeSignature") {
                        return Err(ActionError::coded(
                            error_code::VERIFY_FAILED,
                            format!("unexpected _CodeSignature file in signed CEF: {rel}"),
                        ));
                    }
                    if expected_machos.contains(rel.as_str()) {
                        if !inspected.dylib_headers_ok.contains(rel) {
                            return Err(ActionError::coded(
                                error_code::VERIFY_FAILED,
                                format!("{rel}: signed CEF binary is not a thin arm64 MH_DYLIB"),
                            ));
                        }
                        if (entry.mode & 0o777) != 0o755 {
                            return Err(ActionError::coded(
                                error_code::VERIFY_FAILED,
                                format!("{rel}: signed CEF binary mode is not 0o755"),
                            ));
                        }
                        let Some((want_sz, want_sha)) = receipt.target_macho_digests.get(rel)
                        else {
                            return Err(ActionError::coded(
                                error_code::VERIFY_FAILED,
                                format!("{rel}: missing signed Mach-O digest in script receipt"),
                            ));
                        };
                        if size != want_sz || sha256 != want_sha {
                            return Err(ActionError::coded(
                                error_code::VERIFY_FAILED,
                                format!(
                                    "{rel}: signed Mach-O bytes/SHA-256 disagreed with receipt"
                                ),
                            ));
                        }
                    } else {
                        let lower = rel.to_ascii_lowercase();
                        if *is_macho
                            || (entry.mode & 0o111) != 0
                            || lower.ends_with(".dylib")
                            || lower.ends_with(".so")
                        {
                            return Err(ActionError::coded(
                                error_code::POLICY_VIOLATION,
                                format!(
                                    "{}: unexpected executable or native binary in signed CEF framework",
                                    bounded_label(rel, 96)
                                ),
                            ));
                        }
                    }
                }
                EntryKind::Symlink { .. } => {
                    return Err(ActionError::coded(
                        error_code::VERIFY_FAILED,
                        format!(
                            "{}: unexpected symlink inside signed CEF framework",
                            bounded_label(rel, 96)
                        ),
                    ));
                }
            }
        } else if rel.starts_with("notices/") {
            if !expected_notices.contains(rel.as_str()) {
                return Err(ActionError::coded(
                    error_code::POLICY_VIOLATION,
                    format!(
                        "{}: unexpected entry under notices/",
                        bounded_label(rel, 96)
                    ),
                ));
            }
            let EntryKind::File {
                size,
                sha256,
                is_macho,
                ..
            } = &entry.kind
            else {
                return Err(ActionError::coded(
                    error_code::VERIFY_FAILED,
                    format!("{rel}: notice entry must be a regular file"),
                ));
            };
            if *size == 0 || *is_macho || (entry.mode & 0o111) != 0 {
                return Err(ActionError::coded(
                    error_code::VERIFY_FAILED,
                    format!("{rel}: invalid redistribution notice file"),
                ));
            }
            let Some((want_sz, want_sha)) = receipt.notice_digests.get(rel) else {
                return Err(ActionError::coded(
                    error_code::VERIFY_FAILED,
                    format!("{rel}: missing notice digest in script receipt"),
                ));
            };
            if size != want_sz || sha256 != want_sha {
                return Err(ActionError::coded(
                    error_code::VERIFY_FAILED,
                    format!("{rel}: redistribution notice bytes/SHA-256 disagreed with receipt"),
                ));
            }
        } else {
            return Err(ActionError::coded(
                error_code::POLICY_VIOLATION,
                format!(
                    "{}: unexpected entry outside Chromium Embedded Framework.framework/ and notices/",
                    bounded_label(rel, 96)
                ),
            ));
        }
    }

    for &macho_rel in &expected_machos {
        if !matches!(
            inspected.tree.get(macho_rel),
            Some(TreeEntry {
                kind: EntryKind::File { .. },
                ..
            })
        ) {
            return Err(ActionError::coded(
                error_code::VERIFY_FAILED,
                format!("{macho_rel}: missing required signed CEF Mach-O"),
            ));
        }
    }
    for &notice_rel in &expected_notices {
        if !matches!(
            inspected.tree.get(notice_rel),
            Some(TreeEntry {
                kind: EntryKind::File { .. },
                ..
            })
        ) {
            return Err(ActionError::coded(
                error_code::VERIFY_FAILED,
                format!("{notice_rel}: missing required upstream redistribution notice"),
            ));
        }
    }
    if !matches!(
        inspected.tree.get(&code_resources_rel),
        Some(TreeEntry {
            kind: EntryKind::File { size, .. },
            ..
        }) if *size > 0
    ) {
        return Err(ActionError::coded(
            error_code::VERIFY_FAILED,
            "signed CEF framework missing _CodeSignature/CodeResources",
        ));
    }

    Ok(())
}

/// Executes one sealed standalone Chromium (CEF) runtime signing order on a physical signing Mac.
pub(super) fn run_chromium_sign_body(
    order: ChromiumSignOrder,
    objects: &dyn ObjectChannel,
    scratch: &SigningScratch,
    tools: ToolContext<'_>,
    team_id: &str,
    controls: &RunControls,
    pin: UpstreamPin<'_>,
) -> Result<Value, ActionError> {
    // 1. Prove physical Mac host (not a VM, consistent LocalHostName and hostname -s) and
    //    root-owned Apple Command Line Tools python3 (`-I`, Python 3.9+) before touching archives.
    verify_physical_signing_host(tools)?;
    verify_python_interpreter(tools)?;

    // 2. Stream pinned upstream CEF `.tar.bz2` into root-owned immutable `in/cef-upstream.tar.bz2`
    //    and verify exact byte size and SHA-256 against the order and compiled-in pin.
    check_not_fenced(controls)?;
    if order.input.bytes != pin.bytes
        || order.input.bytes > MAX_CEF_UPSTREAM_BYTES
        || order.input.sha256.as_str() != pin.sha256
    {
        return Err(ActionError::coded(
            error_code::INPUT_MISMATCH,
            "Chromium signing order input pin did not match expected upstream CEF archive",
        ));
    }
    let upstream_in_path = scratch.in_file_path(UPSTREAM_IN_NAME);
    let (downloaded_bytes, downloaded_sha) = objects
        .download(
            order.input.object.as_str(),
            &upstream_in_path,
            &expected_input(&order.input),
        )
        .map_err(|err| ActionError::coded(error_code::INPUT_UNAVAILABLE, err))?;
    if downloaded_bytes != pin.bytes || downloaded_sha != pin.sha256 {
        return Err(ActionError::coded(
            error_code::INPUT_MISMATCH,
            format!(
                "upstream CEF archive digest/size mismatch (got {downloaded_bytes} bytes, expected {})",
                pin.bytes
            ),
        ));
    }
    scratch
        .seal_in_file(UPSTREAM_IN_NAME)
        .map_err(|err| ActionError::coded(error_code::SIGN_FAILED, err))?;

    // 3. Stage embedded trusted `mini_sign_chromium_runtime.py` into root-owned immutable `in/`.
    let script_in_path = stage_embedded_chromium_script(scratch)?;

    // 4. Create user-owned `out/` and `verify/` strictly as `primary_user`, then execute embedded
    //    `mini_sign_chromium_runtime.py` under `/Library/Developer/CommandLineTools/usr/bin/python3 -I`.
    check_not_fenced(controls)?;
    let out_dir_str = path_str(&scratch.out_dir, error_code::SIGN_FAILED)?;
    let verify_dir_str = path_str(&scratch.verify_dir, error_code::VERIFY_FAILED)?;
    tools.run(
        MKDIR_PATH,
        &["-m", "0700", out_dir_str, verify_dir_str],
        QUICK_TOOL_TIMEOUT,
        error_code::SIGN_FAILED,
        "create user signing directories",
    )?;

    let out_zip_path = scratch.out_dir.join("cef-signed.zip");
    let out_receipt_path = scratch.out_dir.join("cef-receipt.json");
    let script_in_str = path_str(&script_in_path, error_code::SIGN_FAILED)?;
    let upstream_in_str = path_str(&upstream_in_path, error_code::SIGN_FAILED)?;
    let out_zip_str = path_str(&out_zip_path, error_code::SIGN_FAILED)?;
    let out_receipt_str = path_str(&out_receipt_path, error_code::SIGN_FAILED)?;

    let script_out = tools.run_raw(
        PYTHON3_PATH,
        &[
            "-I",
            script_in_str,
            "--team-id",
            team_id,
            "--cef-archive",
            upstream_in_str,
            "--output-zip",
            out_zip_str,
            "--receipt-json",
            out_receipt_str,
        ],
        CHROMIUM_SIGN_TIMEOUT,
        error_code::SIGN_FAILED,
        "mini_sign_chromium_runtime.py",
    )?;
    if !script_out.success {
        return Err(classify_chromium_script_failure(&script_out));
    }

    // 5. Capture output ZIP and script receipt JSON once from `user/out/` into root-owned
    //    immutable `in/` (no symlinks, no hardlinks, owner-verified) so `primary_user` cannot
    //    mutate them during verification or upload.
    check_not_fenced(controls)?;
    let (final_bytes, final_sha) = scratch
        .seal_user_file_to_in(
            &["out", "cef-signed.zip"],
            SIGNED_ZIP_IN_NAME,
            MAX_CEF_SIGNED_ZIP_BYTES_LOCAL,
        )
        .map_err(|err| ActionError::coded(error_code::VERIFY_FAILED, err))?;
    scratch
        .seal_user_file_to_in(
            &["out", "cef-receipt.json"],
            SCRIPT_RECEIPT_IN_NAME,
            MAX_SCRIPT_RECEIPT_BYTES,
        )
        .map_err(|err| ActionError::coded(error_code::VERIFY_FAILED, err))?;
    let receipt_bytes = scratch
        .read_in_file(SCRIPT_RECEIPT_IN_NAME, MAX_SCRIPT_RECEIPT_BYTES)
        .map_err(|err| ActionError::coded(error_code::VERIFY_FAILED, err))?;
    let receipt_val: Value = serde_json::from_slice(&receipt_bytes).map_err(|_| {
        ActionError::coded(
            error_code::VERIFY_FAILED,
            "sealed Chromium script receipt is not valid JSON",
        )
    })?;

    // 6. Validate script receipt + bind to sealed ZIP bytes + independently inspect sealed ZIP.
    if pin.enforce_pinned_notices && final_bytes < MIN_CEF_SIGNED_ZIP_BYTES {
        return Err(ActionError::coded(
            error_code::VERIFY_FAILED,
            format!(
                "signed CEF zip size {final_bytes} is below pinned floor {MIN_CEF_SIGNED_ZIP_BYTES}"
            ),
        ));
    }
    let pkg_root = order.chromium.package_root_name();
    let verified_receipt = validate_script_receipt(
        &receipt_val,
        &script_out.stdout,
        &order,
        pin,
        pkg_root,
        team_id,
        final_bytes,
        &final_sha,
    )?;

    let inspected = inspect_signed_cef_zip(scratch, SIGNED_ZIP_IN_NAME, pkg_root)?;
    let fw_plist_path = scratch.in_file_path(FW_PLIST_IN_NAME);
    let fw_plist_str = path_str(&fw_plist_path, error_code::VERIFY_FAILED)?;
    let fw_plist_out = tools.run(
        PLUTIL_PATH,
        &["-convert", "xml1", "-o", "-", fw_plist_str],
        QUICK_TOOL_TIMEOUT,
        error_code::VERIFY_FAILED,
        "plutil convert CEF framework Info.plist",
    )?;
    validate_signed_cef_tree(&inspected, &verified_receipt, &fw_plist_out.stdout)?;

    // 7. Independently re-extract sealed `in/cef-signed.zip` via `ditto -x -k` and verify every
    //    one of the 4 signed targets (`codesign --verify`, `-dvv`, `-d -r-`, ZERO entitlements),
    //    then bind the on-disk `user/verify` tree back to immutable `in/cef-signed.zip`.
    let sealed_zip_path = scratch.in_file_path(SIGNED_ZIP_IN_NAME);
    let sealed_zip_str = path_str(&sealed_zip_path, error_code::VERIFY_FAILED)?;
    tools.run(
        DITTO_PATH,
        &[
            "-x",
            "-k",
            "--norsrc",
            "--noextattr",
            "--noacl",
            sealed_zip_str,
            verify_dir_str,
        ],
        ARCHIVE_TOOL_TIMEOUT,
        error_code::VERIFY_FAILED,
        "ditto re-extract signed CEF zip",
    )?;

    let verify_pkg_root = scratch.verify_dir.join(pkg_root);
    for target in EXPECTED_CEF_TARGETS {
        let target_path = verify_pkg_root.join(target.target_rel);
        let req = designated_requirement_for(target.identifier, team_id);
        verify_signed_target(
            tools,
            &target_path,
            target.identifier,
            team_id,
            &req,
            order.chromium.allowed_entitlements(),
            target.deep_verify,
        )?;
    }

    let verified_on_disk = scan_user_extracted_bundle(scratch, "verify", pkg_root)?;
    if verified_on_disk != inspected.tree {
        return Err(ActionError::coded(
            error_code::VERIFY_FAILED,
            "re-extracted signed CEF package differed from sealed archive during verification",
        ));
    }

    // 8. Refuse upload if cancelled or expired while signing/verifying.
    check_not_fenced(controls)?;

    // 9. Upload immutable verified `in/cef-signed.zip` once (create-once) and verify digest stability.
    let (uploaded_bytes, uploaded_sha) = objects
        .upload(
            order.output_object.as_str(),
            &sealed_zip_path,
            MAX_CEF_SIGNED_ZIP_BYTES_LOCAL,
        )
        .map_err(|err| ActionError::coded(error_code::OUTPUT_FAILED, err))?;
    if uploaded_bytes != final_bytes || uploaded_sha != final_sha {
        return Err(ActionError::coded(
            error_code::OUTPUT_FAILED,
            "signed CEF archive changed between verification and upload",
        ));
    }

    let sha256 = Sha256Hex::parse(&uploaded_sha).ok_or_else(|| {
        ActionError::coded(error_code::OUTPUT_FAILED, "computed invalid SHA-256 digest")
    })?;
    let receipt = ChromiumSignReceipt {
        chromium: order.chromium,
        cef_version: order.chromium.cef_version().to_owned(),
        platform: order.chromium.platform().to_owned(),
        package_root_name: pkg_root.to_owned(),
        framework_name: order.chromium.framework_name().to_owned(),
        identifier: order.chromium.identifier().to_owned(),
        team_id: team_id.to_owned(),
        signed_identifiers: order
            .chromium
            .signed_identifiers()
            .iter()
            .map(|s| (*s).to_owned())
            .collect(),
        upstream_sha256: order.input.sha256.clone(),
        sha256,
        bytes: uploaded_bytes,
        output: OutputObjectRef {
            bucket: objects.out_bucket(),
            object: order.output_object.clone(),
        },
    };
    receipt
        .validate_against_with_upstream(&order, &objects.out_bucket(), pin.sha256, Some(team_id))
        .map_err(|err| ActionError::coded(error_code::VERIFY_FAILED, err))?;

    serde_json::to_value(receipt).map_err(|_| {
        ActionError::coded(
            error_code::OUTPUT_FAILED,
            "failed to serialize Chromium signing receipt",
        )
    })
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;
    use std::fs;
    use std::io::{Cursor, Read as _};
    use std::os::unix::fs::{PermissionsExt as _, symlink};
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};

    use orbit_bulk::staging::Stored;
    use orbit_proto::bulk::Carrier;
    use orbit_proto::macos_signing::{
        ALLOW_JIT_ENTITLEMENT, ApprovedChromium, CEF_FRAMEWORK_IDENTIFIER,
        CEF_FRAMEWORK_NATIVE_IDENTIFIERS, CEF_PLATFORM, CEF_PYTHON_EXPECTED_VERSION,
        CEF_UPSTREAM_BYTES, CEF_UPSTREAM_SHA256, CEF_VERSION, InputArchive, ObjectKey, SignOrder,
        SignReceipt,
    };
    use serde_json::json;
    use zip::ZipWriter;
    use zip::write::SimpleFileOptions;

    use super::super::{
        CODESIGN_PATH, ENV_PATH, HostState, LAUNCHCTL_PATH, SECURITY_PATH, SigningUser,
        ToolRunError, ToolRunner, run,
    };
    use super::*;

    const SAMPLE_COMMIT: &str = "0123456789abcdef0123456789abcdef01234567";
    const PAGE: usize = 16_384;

    fn sha256_bytes(bytes: &[u8]) -> String {
        hex_digest(&Sha256::digest(bytes))
    }

    fn build_arm64_dylib(tag: &[u8]) -> Vec<u8> {
        let mut buf = vec![0u8; PAGE + 64];
        buf[0..4].copy_from_slice(&0xfeed_facfu32.to_le_bytes()); // MH_MAGIC_64
        buf[4..8].copy_from_slice(&0x0100_000cu32.to_le_bytes()); // CPU_TYPE_ARM64
        buf[8..12].copy_from_slice(&0u32.to_le_bytes()); // CPU_SUBTYPE_ARM64_ALL
        buf[12..16].copy_from_slice(&6u32.to_le_bytes()); // MH_DYLIB
        buf[256..256 + tag.len()].copy_from_slice(tag);
        buf
    }

    fn fw_info_plist_xml() -> &'static str {
        r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>CFBundleIdentifier</key><string>org.cef.framework</string>
  <key>CFBundleExecutable</key><string>Chromium Embedded Framework</string>
  <key>CFBundlePackageType</key><string>FMWK</string>
  <key>CFBundleShortVersionString</key><string>156.0.26.0</string>
  <key>CFBundleVersion</key><string>26.0</string>
</dict>
</plist>"#
    }

    const TEST_SIGNING_HOST: &str = "signer-mac";
    const TEST_TEAM_ID: &str = "TEAMID1234";

    fn mini_root_host() -> HostState {
        HostState {
            node: TEST_SIGNING_HOST.to_owned(),
            is_macos: true,
            effective_uid: 0,
            console_uid: Some(501),
            primary_user: Some(SigningUser {
                name: "signer".to_owned(),
                uid: 501,
                gid: 20,
                home: PathBuf::from("/Users/signer"),
            }),
            signing_policy: Some(super::super::policy_config::AppleSigningPolicy {
                schema: 1,
                identity: super::super::policy_config::AppleSigningIdentity {
                    team_id: TEST_TEAM_ID.to_owned(),
                    certificate_class: "Developer ID Application".to_owned(),
                    notary_profiles: vec!["orbit-notary".to_owned()],
                },
                bundles: Vec::new(),
                binaries: Vec::new(),
            }),
            state_dir: None,
            simulate_unprivileged_fs: true,
        }
    }

    struct FakeObjects {
        in_bucket: BTreeMap<String, Vec<u8>>,
        out_bucket: RefCell<BTreeMap<String, Vec<u8>>>,
        download_calls: RefCell<usize>,
    }

    impl FakeObjects {
        fn with_input(key: &str, bytes: Vec<u8>) -> Self {
            let mut in_bucket = BTreeMap::new();
            in_bucket.insert(key.to_owned(), bytes);
            Self {
                in_bucket,
                out_bucket: RefCell::new(BTreeMap::new()),
                download_calls: RefCell::new(0),
            }
        }
    }

    impl ObjectChannel for FakeObjects {
        fn out_bucket(&self) -> String {
            "orbit-out-mini".to_owned()
        }

        fn download(
            &self,
            object: &str,
            dest: &Path,
            expected: &Stored,
        ) -> Result<(u64, String), String> {
            *self.download_calls.borrow_mut() += 1;
            let data = self
                .in_bucket
                .get(object)
                .ok_or_else(|| format!("missing input object {object}"))?;
            if data.len() as u64 > expected.bytes {
                return Err("over limit".to_owned());
            }
            fs::write(dest, data).map_err(|e| e.to_string())?;
            Ok((data.len() as u64, sha256_bytes(data)))
        }

        fn upload(&self, object: &str, src: &Path, limit: u64) -> Result<(u64, String), String> {
            let data = fs::read(src).map_err(|e| e.to_string())?;
            if data.len() as u64 > limit {
                return Err("over limit".to_owned());
            }
            let mut bucket = self.out_bucket.borrow_mut();
            if bucket.contains_key(object) {
                return Err("output key already written".to_owned());
            }
            bucket.insert(object.to_owned(), data.clone());
            Ok((data.len() as u64, sha256_bytes(&data)))
        }
    }

    #[derive(Clone, Default)]
    struct ChromiumFaults {
        managername: Option<String>,
        security_output: Option<String>,
        hv_vmm_present: Option<String>,
        local_hostname: Option<String>,
        short_hostname: Option<String>,
        python_version: Option<String>,
        script_exit_stderr: Option<String>,
        stdout_receipt_mismatch: bool,
        tamper_receipt_zip_sha: bool,
        receipt_disable_lv: bool,
        receipt_extra_entitlement: bool,
        /// Members that state Conn app signing in place of the one the staged script writes.
        app_signing_members: Option<Vec<(String, Value)>>,
        inject_extra_top_entry: Option<(String, Vec<u8>)>,
        inject_zip_symlink: bool,
        override_entitlements: Option<String>,
        replace_out_zip_with_symlink: Option<PathBuf>,
        replace_out_zip_with_hardlink: Option<PathBuf>,
        tamper_verify_file_on_extract: bool,
        cancel_on_script: Option<Arc<AtomicBool>>,
    }

    struct FakeChromiumRunner {
        upstream_sha256: String,
        calls: RefCell<Vec<Vec<String>>>,
        verified_targets: RefCell<Vec<(String, bool)>>,
        faults: ChromiumFaults,
    }

    impl FakeChromiumRunner {
        fn new(upstream_sha256: &str) -> Self {
            Self::with_faults(upstream_sha256, ChromiumFaults::default())
        }

        fn with_faults(upstream_sha256: &str, faults: ChromiumFaults) -> Self {
            Self {
                upstream_sha256: upstream_sha256.to_owned(),
                calls: RefCell::new(Vec::new()),
                verified_targets: RefCell::new(Vec::new()),
                faults,
            }
        }

        fn strip_wrapper(argv: &[String]) -> (&str, &[String]) {
            let env_idx = argv
                .iter()
                .position(|a| a == ENV_PATH)
                .expect("env -i wrapper in argv");
            let tool_idx = argv[env_idx + 1..]
                .iter()
                .position(|a| {
                    matches!(
                        a.as_str(),
                        LAUNCHCTL_PATH
                            | SECURITY_PATH
                            | SYSCTL_PATH
                            | SCUTIL_PATH
                            | HOSTNAME_PATH
                            | PYTHON3_PATH
                            | MKDIR_PATH
                            | DITTO_PATH
                            | PLUTIL_PATH
                            | CODESIGN_PATH
                    )
                })
                .map(|rel| env_idx + 1 + rel)
                .expect("fixed system tool in argv");
            (argv[tool_idx].as_str(), &argv[tool_idx + 1..])
        }

        fn build_signed_cef_zip_and_receipt(&self) -> (Vec<u8>, Value) {
            let pkg_root = ApprovedChromium::CefFrameworkArm64.package_root_name();
            let dylibs: Vec<(&ExpectedCefTarget, Vec<u8>)> = EXPECTED_CEF_TARGETS
                .iter()
                .map(|t| (t, build_arm64_dylib(t.identifier.as_bytes())))
                .collect();
            let notices: Vec<(&PinnedNoticeSpec, Vec<u8>)> = vec![
                (&EXPECTED_NOTICES[0], b"BSD-3-Clause CEF license\n".to_vec()),
                (
                    &EXPECTED_NOTICES[1],
                    b"<html><body>Chromium credits</body></html>\n".to_vec(),
                ),
                (&EXPECTED_NOTICES[2], b"CEF binary README\n".to_vec()),
            ];
            let plist_bytes = fw_info_plist_xml().as_bytes().to_vec();
            let code_res_bytes = b"<plist><dict/></plist>".to_vec();
            let icd_bytes = b"{\"ICD\":{}}\n".to_vec();

            let mut entries: Vec<(String, u32, Vec<u8>)> = vec![
                (format!("{pkg_root}/"), 0o040_755, Vec::new()),
                (
                    format!("{pkg_root}/{CEF_FRAMEWORK_NAME}/"),
                    0o040_755,
                    Vec::new(),
                ),
                (
                    format!("{pkg_root}/{CEF_FRAMEWORK_NAME}/Libraries/"),
                    0o040_755,
                    Vec::new(),
                ),
                (
                    format!("{pkg_root}/{CEF_FRAMEWORK_NAME}/Resources/"),
                    0o040_755,
                    Vec::new(),
                ),
                (
                    format!("{pkg_root}/{CEF_FRAMEWORK_NAME}/_CodeSignature/"),
                    0o040_755,
                    Vec::new(),
                ),
                (format!("{pkg_root}/notices/"), 0o040_755, Vec::new()),
                (
                    format!("{pkg_root}/{CEF_FRAMEWORK_NAME}/Resources/Info.plist"),
                    0o100_644,
                    plist_bytes.clone(),
                ),
                (
                    format!("{pkg_root}/{CEF_FRAMEWORK_NAME}/Libraries/vk_swiftshader_icd.json"),
                    0o100_644,
                    icd_bytes.clone(),
                ),
                (
                    format!("{pkg_root}/{CEF_FRAMEWORK_NAME}/_CodeSignature/CodeResources"),
                    0o100_644,
                    code_res_bytes.clone(),
                ),
            ];
            for (target, bytes) in &dylibs {
                entries.push((
                    format!("{pkg_root}/{}", target.macho_rel),
                    0o100_755,
                    bytes.clone(),
                ));
            }
            for (notice, bytes) in &notices {
                entries.push((
                    format!("{pkg_root}/{}", notice.package_path),
                    0o100_644,
                    bytes.clone(),
                ));
            }
            if let Some((extra_rel, extra_bytes)) = &self.faults.inject_extra_top_entry {
                entries.push((
                    format!("{pkg_root}/{extra_rel}"),
                    0o100_755,
                    extra_bytes.clone(),
                ));
            }
            if self.faults.inject_zip_symlink {
                entries.push((
                    format!("{pkg_root}/{CEF_FRAMEWORK_NAME}/Versions"),
                    0o120_777,
                    b"A".to_vec(),
                ));
            }

            let mut cursor = Cursor::new(Vec::new());
            let mut extracted_bytes = 0u64;
            {
                let mut writer = ZipWriter::new(&mut cursor);
                for (path, mode, data) in &entries {
                    let options = SimpleFileOptions::default()
                        .compression_method(CompressionMethod::Stored)
                        .unix_permissions(*mode);
                    let ftype = *mode & 0o170_000;
                    if ftype == 0o040_000 {
                        writer.add_directory(path, options).expect("add zip dir");
                    } else if ftype == 0o120_000 {
                        writer
                            .add_symlink(path, std::str::from_utf8(data).unwrap(), options)
                            .expect("add zip symlink");
                    } else {
                        extracted_bytes += data.len() as u64;
                        writer.start_file(path, options).expect("add zip file");
                        writer.write_all(data).expect("write zip file");
                    }
                }
                writer.finish().expect("finish zip");
            }
            let zip_bytes = cursor.into_inner();
            let mut zip_sha = sha256_bytes(&zip_bytes);
            if self.faults.tamper_receipt_zip_sha {
                zip_sha = "f".repeat(64);
            }

            let signed_targets: Vec<Value> = dylibs
                .iter()
                .map(|(t, bytes)| {
                    json!({
                        "step": t.step,
                        "kind": t.kind,
                        "target_path": t.target_rel,
                        "macho_path": t.macho_rel,
                        "identifier": t.identifier,
                        "team_id": TEST_TEAM_ID,
                        "hardened_runtime": true,
                        "library_validation_intact": !self.faults.receipt_disable_lv,
                        "entitlements": if self.faults.receipt_extra_entitlement {
                            json!([ALLOW_JIT_ENTITLEMENT])
                        } else {
                            json!([])
                        },
                        "signed_macho_bytes": bytes.len() as u64,
                        "signed_macho_sha256": sha256_bytes(bytes),
                    })
                })
                .collect();
            let redistribution_notices: Vec<Value> = notices
                .iter()
                .map(|(n, bytes)| {
                    json!({
                        "upstream_path": n.upstream_path,
                        "package_path": n.package_path,
                        "bytes": bytes.len() as u64,
                        "sha256": sha256_bytes(bytes),
                    })
                })
                .collect();

            let mut receipt = json!({
                "schema_version": SCRIPT_RECEIPT_SCHEMA_VERSION,
                "target": EXPECTED_SCRIPT_TARGET,
                "cache_key": format!("{CEF_VERSION}-{CEF_PLATFORM}"),
                "package_root_name": pkg_root,
                "team_id": TEST_TEAM_ID,
                "hardened_runtime": true,
                "library_validation_intact": !self.faults.receipt_disable_lv,
                "entitlements": if self.faults.receipt_extra_entitlement {
                    json!([ALLOW_JIT_ENTITLEMENT])
                } else {
                    json!([])
                },
                "production_rollout_gate": "pending_packaged_same_team_guest_proof",
                "cef_version": CEF_VERSION,
                "cef_platform": CEF_PLATFORM,
                "cef_archive_sha256": self.upstream_sha256,
                "redistribution_notices": redistribution_notices,
                "signed_zip_path": "/tmp/out.zip",
                "signed_zip_sha256": zip_sha,
                "signed_zip_bytes": zip_bytes.len() as u64,
                "signed_entry_count": entries.len(),
                "signed_extracted_bytes": extracted_bytes,
                "signed_targets": signed_targets,
            });
            let members = self.faults.app_signing_members.clone().unwrap_or_else(|| {
                vec![(
                    app_signing_member(&chromium_script().unwrap()),
                    json!(false),
                )]
            });
            for (member, value) in members {
                receipt[member] = value;
            }
            (zip_bytes, receipt)
        }
    }

    fn extract_zip_for_test(zip_path: &Path, dest: &Path) -> Result<(), String> {
        let file = fs::File::open(zip_path).map_err(|e| e.to_string())?;
        let mut archive = ZipArchive::new(file).map_err(|e| e.to_string())?;
        for i in 0..archive.len() {
            let mut entry = archive.by_index(i).map_err(|e| e.to_string())?;
            let unix_mode = entry.unix_mode().unwrap_or(0o100_644);
            let ftype = unix_mode & 0o170_000;
            let perm = unix_mode & 0o7777;
            let name = entry.name().map_err(|e| e.to_string())?.into_owned();
            let target = dest.join(name.trim_end_matches('/'));
            if ftype == 0o040_000 {
                fs::create_dir_all(&target).map_err(|e| e.to_string())?;
                fs::set_permissions(&target, fs::Permissions::from_mode(perm))
                    .map_err(|e| e.to_string())?;
            } else if ftype == 0o100_000 {
                if let Some(parent) = target.parent() {
                    fs::create_dir_all(parent).map_err(|e| e.to_string())?;
                }
                let mut data = Vec::new();
                entry.read_to_end(&mut data).map_err(|e| e.to_string())?;
                fs::write(&target, &data).map_err(|e| e.to_string())?;
                fs::set_permissions(&target, fs::Permissions::from_mode(perm))
                    .map_err(|e| e.to_string())?;
            }
        }
        Ok(())
    }

    fn identifier_for_verify_path(target: &Path) -> &'static str {
        match target.file_name().and_then(|n| n.to_str()) {
            Some("libcef_sandbox.dylib") => "org.cef.framework.libcef_sandbox",
            Some("libvk_swiftshader.dylib") => "org.cef.framework.libvk_swiftshader",
            Some("libvulkan.dylib") => "org.cef.framework.libvulkan",
            Some(CEF_FRAMEWORK_NAME) => CEF_FRAMEWORK_IDENTIFIER,
            other => panic!("unexpected CEF verify target {other:?}"),
        }
    }

    impl ToolRunner for FakeChromiumRunner {
        fn run(&self, argv: &[String], _timeout: Duration) -> Result<ToolOutput, ToolRunError> {
            self.calls.borrow_mut().push(argv.to_vec());
            let (tool, args) = Self::strip_wrapper(argv);
            let ok = |stdout: String, stderr: String| {
                Ok(ToolOutput {
                    success: true,
                    code: Some(0),
                    stdout,
                    stderr,
                })
            };
            let fail = |msg: String| ToolRunError::Failed(msg);
            match tool {
                LAUNCHCTL_PATH => ok(
                    self.faults
                        .managername
                        .clone()
                        .unwrap_or_else(|| "Aqua\n".to_owned()),
                    String::new(),
                ),
                SECURITY_PATH => ok(
                    self.faults.security_output.clone().unwrap_or_else(|| {
                        format!(
                            "  1) AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA \"Developer ID Application: Example Signer ({TEST_TEAM_ID})\"\n     1 valid identities found\n"
                        )
                    }),
                    String::new(),
                ),
                SYSCTL_PATH => {
                    assert_eq!(args, ["-n", "kern.hv_vmm_present"]);
                    ok(
                        self.faults
                            .hv_vmm_present
                            .clone()
                            .unwrap_or_else(|| "0\n".to_owned()),
                        String::new(),
                    )
                }
                SCUTIL_PATH => {
                    assert_eq!(args, ["--get", "LocalHostName"]);
                    ok(
                        self.faults
                            .local_hostname
                            .clone()
                            .unwrap_or_else(|| format!("{TEST_SIGNING_HOST}\n")),
                        String::new(),
                    )
                }
                HOSTNAME_PATH => {
                    assert_eq!(args, ["-s"]);
                    ok(
                        self.faults
                            .short_hostname
                            .clone()
                            .unwrap_or_else(|| format!("{TEST_SIGNING_HOST}\n")),
                        String::new(),
                    )
                }
                PYTHON3_PATH => {
                    assert_eq!(args.first().map(String::as_str), Some("-I"));
                    if args.get(1).map(String::as_str) == Some("--version") {
                        let ver = self
                            .faults
                            .python_version
                            .clone()
                            .unwrap_or_else(|| format!("Python {CEF_PYTHON_EXPECTED_VERSION}\n"));
                        return ok(ver, String::new());
                    }
                    let script_path = Path::new(&args[1]);
                    assert_eq!(
                        script_path.file_name().and_then(|n| n.to_str()),
                        Some(SCRIPT_IN_NAME)
                    );
                    assert_eq!(
                        script_path
                            .parent()
                            .and_then(|p| p.file_name())
                            .and_then(|n| n.to_str()),
                        Some("in"),
                        "embedded script must be staged under root-owned immutable in/"
                    );
                    assert_eq!(
                        fs::read_to_string(script_path).unwrap(),
                        chromium_script().unwrap(),
                        "staged script bytes must match compiled-in mini_sign_chromium_runtime.py"
                    );
                    assert_eq!(args.get(2).map(String::as_str), Some("--team-id"));
                    assert_eq!(args.get(3).map(String::as_str), Some(TEST_TEAM_ID));
                    assert_eq!(args.get(4).map(String::as_str), Some("--cef-archive"));
                    let upstream_path = Path::new(&args[5]);
                    assert_eq!(
                        upstream_path
                            .parent()
                            .and_then(|p| p.file_name())
                            .and_then(|n| n.to_str()),
                        Some("in"),
                        "upstream tar.bz2 must be staged under root-owned immutable in/"
                    );
                    assert_eq!(args.get(6).map(String::as_str), Some("--output-zip"));
                    let out_zip = Path::new(&args[7]);
                    assert_eq!(args.get(8).map(String::as_str), Some("--receipt-json"));
                    let out_receipt = Path::new(&args[9]);

                    if let Some(flag) = &self.faults.cancel_on_script {
                        flag.store(true, Ordering::Release);
                    }
                    if let Some(stderr) = &self.faults.script_exit_stderr {
                        return Ok(ToolOutput {
                            success: false,
                            code: Some(1),
                            stdout: String::new(),
                            stderr: stderr.clone(),
                        });
                    }

                    let (zip_bytes, receipt_val) = self.build_signed_cef_zip_and_receipt();
                    fs::write(out_zip, &zip_bytes).map_err(|e| fail(e.to_string()))?;
                    if let Some(target) = &self.faults.replace_out_zip_with_symlink {
                        fs::remove_file(out_zip).map_err(|e| fail(e.to_string()))?;
                        symlink(target, out_zip).map_err(|e| fail(e.to_string()))?;
                    } else if let Some(target) = &self.faults.replace_out_zip_with_hardlink {
                        fs::remove_file(out_zip).map_err(|e| fail(e.to_string()))?;
                        fs::hard_link(target, out_zip).map_err(|e| fail(e.to_string()))?;
                    }
                    let receipt_str = serde_json::to_string_pretty(&receipt_val).unwrap();
                    fs::write(out_receipt, &receipt_str).map_err(|e| fail(e.to_string()))?;

                    let stdout_str = if self.faults.stdout_receipt_mismatch {
                        let mut alt = receipt_val;
                        alt["signed_entry_count"] = json!(999);
                        serde_json::to_string(&alt).unwrap()
                    } else {
                        receipt_str
                    };
                    ok(stdout_str, String::new())
                }
                MKDIR_PATH => {
                    let (mode, dirs) = if args.first().map(String::as_str) == Some("-m") {
                        let parsed =
                            u32::from_str_radix(&args[1], 8).map_err(|e| fail(e.to_string()))?;
                        (Some(parsed), &args[2..])
                    } else {
                        (None, args)
                    };
                    for dir in dirs {
                        fs::create_dir(dir).map_err(|e| fail(e.to_string()))?;
                        if let Some(m) = mode {
                            fs::set_permissions(dir, fs::Permissions::from_mode(m))
                                .map_err(|e| fail(e.to_string()))?;
                        }
                    }
                    ok(String::new(), String::new())
                }
                DITTO_PATH => {
                    assert_eq!(args.first().map(String::as_str), Some("-x"));
                    let zip = Path::new(&args[args.len() - 2]);
                    let dest = Path::new(&args[args.len() - 1]);
                    extract_zip_for_test(zip, dest).map_err(fail)?;
                    if self.faults.tamper_verify_file_on_extract {
                        let pkg_root = ApprovedChromium::CefFrameworkArm64.package_root_name();
                        let notice = dest.join(pkg_root).join("notices/LICENSE.txt");
                        fs::write(&notice, b"tampered-after-extract")
                            .map_err(|e| fail(e.to_string()))?;
                    }
                    ok(String::new(), String::new())
                }
                PLUTIL_PATH => {
                    let plist = Path::new(args.last().expect("plist path"));
                    let xml = fs::read_to_string(plist).map_err(|e| fail(e.to_string()))?;
                    ok(xml, String::new())
                }
                CODESIGN_PATH => {
                    let target = Path::new(args.last().expect("target"));
                    let id = identifier_for_verify_path(target);
                    if args.first().map(String::as_str) == Some("--verify") {
                        assert!(target.exists(), "verify target must exist");
                        let deep = args.iter().any(|a| a == "--deep");
                        self.verified_targets
                            .borrow_mut()
                            .push((id.to_owned(), deep));
                        ok(String::new(), String::new())
                    } else if args.first().map(String::as_str) == Some("-dvv") {
                        ok(
                            String::new(),
                            format!(
                                "Executable={}\nIdentifier={id}\nCodeDirectory v=20500 size=100 flags=0x10000(runtime) hashes=1\nAuthority=Developer ID Application: Example Signer ({TEST_TEAM_ID})\nAuthority=Developer ID Certification Authority\nAuthority=Apple Root CA\nTimestamp=Dec 15, 2026 at 12:00:00 PM\nTeamIdentifier={TEST_TEAM_ID}\n",
                                target.display()
                            ),
                        )
                    } else if args.first().map(String::as_str) == Some("-d")
                        && args.get(1).map(String::as_str) == Some("-r-")
                    {
                        let req = designated_requirement_for(id, TEST_TEAM_ID)
                            .replace("exists", "/* exists */");
                        ok(
                            format!("designated => {req}\n"),
                            format!("Executable={}\n", target.display()),
                        )
                    } else if args.first().map(String::as_str) == Some("-d")
                        && args.get(1).map(String::as_str) == Some("--entitlements")
                    {
                        let stdout = self
                            .faults
                            .override_entitlements
                            .clone()
                            .unwrap_or_else(|| {
                                "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<plist version=\"1.0\"><dict/></plist>\n".to_owned()
                            });
                        ok(stdout, String::new())
                    } else {
                        Err(fail(format!("unexpected codesign args: {args:?}")))
                    }
                }
                other => Err(fail(format!("unexpected tool {other}"))),
            }
        }
    }

    fn synthetic_chromium_order(upstream_bytes: &[u8]) -> ChromiumSignOrder {
        ChromiumSignOrder {
            chromium: ApprovedChromium::CefFrameworkArm64,
            cef_version: CEF_VERSION.to_owned(),
            platform: CEF_PLATFORM.to_owned(),
            expected_identifier: CEF_FRAMEWORK_IDENTIFIER.to_owned(),
            source_commit: SAMPLE_COMMIT.to_owned(),
            input: InputArchive {
                object: ObjectKey::parse("sign-in-cef00001").unwrap(),
                sha256: Sha256Hex::parse(&sha256_bytes(upstream_bytes)).unwrap(),
                bytes: upstream_bytes.len() as u64,
                carrier: Carrier::Nats,
            },
            output_object: ObjectKey::parse("sign-out-cef0001").unwrap(),
        }
    }

    fn production_chromium_order_json() -> Value {
        let order = ChromiumSignOrder {
            chromium: ApprovedChromium::CefFrameworkArm64,
            cef_version: CEF_VERSION.to_owned(),
            platform: CEF_PLATFORM.to_owned(),
            expected_identifier: CEF_FRAMEWORK_IDENTIFIER.to_owned(),
            source_commit: SAMPLE_COMMIT.to_owned(),
            input: InputArchive {
                object: ObjectKey::parse("sign-in-cef00001").unwrap(),
                sha256: Sha256Hex::parse(CEF_UPSTREAM_SHA256).unwrap(),
                bytes: CEF_UPSTREAM_BYTES,
                carrier: Carrier::Nats,
            },
            output_object: ObjectKey::parse("sign-out-cef0001").unwrap(),
        };
        serde_json::to_value(SignOrder::Chromium(order)).unwrap()
    }

    /// The receipt member `script` states Conn app signing under.
    fn app_signing_member(script: &str) -> String {
        let (before, _) = script
            .split_once("\": CONN_MAC_APP_SIGNING_ENABLED,")
            .expect("the script states Conn app signing");
        before.rsplit_once('"').expect("a quoted member").1.into()
    }

    /// The script the Agent runs is the embedded one but for the name of that one member.
    #[test]
    fn the_staged_script_states_app_signing_under_the_current_name_alone() {
        let embedded = std::str::from_utf8(EMBEDDED_MINI_SIGN_CHROMIUM_PY).unwrap();
        let staged = chromium_script().unwrap();
        assert_eq!(app_signing_member(&staged), CONN_APP_SIGNING_FIELD);
        assert!(staged.contains("\nCONN_MAC_APP_SIGNING_ENABLED = False\n"));
        let changed: Vec<_> = embedded
            .lines()
            .zip(staged.lines())
            .filter(|(before, after)| before != after)
            .collect();
        assert!(changed.len() <= 1, "{changed:?}");
        assert_eq!(embedded.lines().count(), staged.lines().count());
        assert_eq!(
            staged.replace(
                &format!("\"{CONN_APP_SIGNING_FIELD}\": "),
                &format!("\"{}\": ", app_signing_member(embedded)),
            ),
            embedded
        );
    }

    #[test]
    fn a_receipt_states_app_signing_as_off_under_the_current_name_or_is_refused() {
        let upstream = b"synthetic-cef-upstream-tar-bz2-payload";
        let upstream_sha = sha256_bytes(upstream);
        let user = mini_root_host().primary_user.expect("primary user");
        let sign = |members: Option<Vec<(String, Value)>>| {
            let objects = FakeObjects::with_input("sign-in-cef00001", upstream.to_vec());
            let runner = FakeChromiumRunner::with_faults(
                &upstream_sha,
                ChromiumFaults {
                    app_signing_members: members,
                    ..ChromiumFaults::default()
                },
            );
            let scratch = SigningScratch::new_simulated(user.clone()).unwrap();
            let result = run_chromium_sign_body(
                synthetic_chromium_order(upstream),
                &objects,
                &scratch,
                ToolContext {
                    runner: &runner,
                    user: &user,
                    tmp_dir: &scratch.tmp_dir,
                },
                TEST_TEAM_ID,
                &RunControls::default(),
                UpstreamPin {
                    sha256: &upstream_sha,
                    bytes: upstream.len() as u64,
                    enforce_pinned_notices: false,
                },
            );
            let uploaded = !objects.out_bucket.borrow().is_empty();
            assert_eq!(result.is_ok(), uploaded);
            result.map(drop).map_err(|err| err.code().to_owned())
        };
        let current = |value: Value| (CONN_APP_SIGNING_FIELD.to_owned(), value);
        assert_eq!(sign(None), Ok(()));
        assert_eq!(sign(Some(vec![current(json!(false))])), Ok(()));

        let missing = Err(error_code::VERIFY_FAILED.to_owned());
        assert_eq!(sign(Some(vec![])), missing);
        // The member the embedded script names, while it is another one, counts as little as any other.
        let embedded =
            app_signing_member(std::str::from_utf8(EMBEDDED_MINI_SIGN_CHROMIUM_PY).unwrap());
        for name in [embedded, "other_app_signing_enabled".to_owned()] {
            if name == CONN_APP_SIGNING_FIELD {
                continue;
            }
            let other = (name, json!(false));
            assert_eq!(sign(Some(vec![other.clone()])), missing);
            for malformed in [json!(null), json!("false"), json!(0), json!([])] {
                let members = vec![current(malformed), other.clone()];
                assert_eq!(sign(Some(members)), missing);
            }
        }
        assert_eq!(
            sign(Some(vec![current(json!(true))])),
            Err(error_code::POLICY_VIOLATION.to_owned())
        );
    }

    #[test]
    fn embedded_chromium_script_is_valid_standalone_mini_signer() {
        let src = std::str::from_utf8(EMBEDDED_MINI_SIGN_CHROMIUM_PY)
            .expect("embedded script must be UTF-8");
        assert!(src.contains(CEF_VERSION));
        assert!(src.contains(CEF_UPSTREAM_SHA256));
        assert!(src.contains("--team-id"));
        assert!(src.contains("--cef-archive"));
        assert!(src.contains("--output-zip"));
        assert!(src.contains("--receipt-json"));
        assert!(
            !src.contains("Conn Web.bundle"),
            "standalone CEF script must not reference Conn Web.bundle"
        );
    }

    #[test]
    fn chromium_sign_end_to_end_verifies_receipt_zip_signatures_and_uploads() {
        let upstream = b"synthetic-cef-upstream-tar-bz2-payload";
        let upstream_sha = sha256_bytes(upstream);
        let order = synthetic_chromium_order(upstream);
        order
            .validate_with_upstream(&upstream_sha, upstream.len() as u64)
            .expect("synthetic order valid");

        let host = mini_root_host();
        let user = host.primary_user.clone().expect("primary user");
        let objects = FakeObjects::with_input("sign-in-cef00001", upstream.to_vec());
        let runner = FakeChromiumRunner::new(&upstream_sha);
        let scratch = SigningScratch::new_simulated(user.clone()).unwrap();
        let scratch_root = scratch.root_path.clone();
        let tools = ToolContext {
            runner: &runner,
            user: &user,
            tmp_dir: &scratch.tmp_dir,
        };
        let pin = UpstreamPin {
            sha256: &upstream_sha,
            bytes: upstream.len() as u64,
            enforce_pinned_notices: false,
        };

        let out = run_chromium_sign_body(
            order.clone(),
            &objects,
            &scratch,
            tools,
            TEST_TEAM_ID,
            &RunControls::default(),
            pin,
        )
        .expect("chromium signing body succeeds");
        drop(scratch);
        assert!(!scratch_root.exists(), "scratch must be cleaned on exit");

        let decoded: SignReceipt = serde_json::from_value(out).expect("SignReceipt::Chromium");
        let SignReceipt::Chromium(receipt) = decoded else {
            panic!("expected SignReceipt::Chromium");
        };
        receipt
            .validate_against_with_upstream(
                &order,
                "orbit-out-mini",
                &upstream_sha,
                Some(TEST_TEAM_ID),
            )
            .expect("receipt validates against order");
        assert_eq!(receipt.team_id, TEST_TEAM_ID);
        assert_eq!(
            receipt.signed_identifiers,
            CEF_FRAMEWORK_NATIVE_IDENTIFIERS
                .iter()
                .map(|s| (*s).to_owned())
                .collect::<Vec<_>>()
        );

        let uploaded = objects
            .out_bucket
            .borrow()
            .get("sign-out-cef0001")
            .cloned()
            .expect("signed ZIP uploaded");
        assert_eq!(uploaded.len() as u64, receipt.bytes);
        assert_eq!(sha256_bytes(&uploaded), receipt.sha256.as_str());

        assert_eq!(
            *runner.verified_targets.borrow(),
            vec![
                ("org.cef.framework.libcef_sandbox".to_owned(), false),
                ("org.cef.framework.libvk_swiftshader".to_owned(), false),
                ("org.cef.framework.libvulkan".to_owned(), false),
                ("org.cef.framework".to_owned(), true),
            ]
        );
    }

    /// The order is the production one, so its download is the first thing that the simulated Mac cannot do.
    #[test]
    fn no_value_of_a_chromium_order_is_logged() {
        let order = production_chromium_order_json();
        let (log, logging) = crate::test_bus::logs();
        let refused = run(
            &mini_root_host(),
            &FakeObjects::with_input("sign-in-other001", Vec::new()),
            &FakeChromiumRunner::new(CEF_UPSTREAM_SHA256),
            &order,
        );
        drop(logging);
        assert_eq!(refused.unwrap_err().code(), error_code::INPUT_UNAVAILABLE);
        let logged = String::from_utf8_lossy(&log.lock().unwrap()).into_owned();
        assert!(logged.contains("resolved Developer ID signing identity"));
        for name in [
            "chromium",
            "cef_version",
            "platform",
            "expected_identifier",
            "source_commit",
        ] {
            let value = order[name].as_str().unwrap();
            assert!(!logged.contains(value), "{name} is logged: {logged}");
        }
        assert!(!logged.contains("CefFrameworkArm64") && !logged.contains("sign-"));
    }

    #[test]
    fn chromium_sign_refuses_bad_order_non_mini_vm_bad_python_and_non_aqua_via_public_run() {
        let valid_params = production_chromium_order_json();

        // 1. Bad order fields rejected before touching tools or object storage.
        for (mut bad, label) in [
            (
                {
                    let mut v = valid_params.clone();
                    v["input"]["sha256"] = json!("0".repeat(64));
                    v
                },
                "wrong upstream sha256",
            ),
            (
                {
                    let mut v = valid_params.clone();
                    v["input"]["bytes"] = json!(CEF_UPSTREAM_BYTES - 1);
                    v
                },
                "wrong upstream bytes",
            ),
            (
                {
                    let mut v = valid_params.clone();
                    v["cef_version"] = json!("156.0.99");
                    v
                },
                "wrong cef_version",
            ),
            (
                {
                    let mut v = valid_params.clone();
                    v["script"] = json!("/tmp/evil.py");
                    v
                },
                "injected script field",
            ),
        ] {
            let _ = &mut bad;
            let objects = FakeObjects::with_input("sign-in-cef00001", Vec::new());
            let runner = FakeChromiumRunner::new(CEF_UPSTREAM_SHA256);
            let err = run(&mini_root_host(), &objects, &runner, &bad).expect_err(label);
            assert_eq!(err.code(), error_code::VALIDATION_FAILED, "{label}: {err}");
            assert_eq!(*objects.download_calls.borrow(), 0);
            assert!(runner.calls.borrow().is_empty());
        }

        // 2. Host without apple-signing.toml policy refused before touching tools or object storage.
        let mut unconfigured_host = mini_root_host();
        unconfigured_host.signing_policy = None;
        let objects = FakeObjects::with_input("sign-in-cef00001", Vec::new());
        let runner = FakeChromiumRunner::new(CEF_UPSTREAM_SHA256);
        let err = run(&unconfigured_host, &objects, &runner, &valid_params)
            .expect_err("host without signing policy");
        assert_eq!(err.code(), error_code::HOST_REFUSED);
        assert_eq!(*objects.download_calls.borrow(), 0);
        assert!(runner.calls.borrow().is_empty());

        // 3. Non-Aqua session, wrong team identity, VM, wrong hostnames, and unsupported Python
        //    all refuse BEFORE downloading upstream archive.
        for (faults, want_code, label) in [
            (
                ChromiumFaults {
                    managername: Some("Background\n".into()),
                    ..ChromiumFaults::default()
                },
                error_code::SESSION_UNAVAILABLE,
                "non-Aqua session",
            ),
            (
                ChromiumFaults {
                    security_output: Some("     0 valid identities found\n".into()),
                    ..ChromiumFaults::default()
                },
                error_code::IDENTITY_UNAVAILABLE,
                "missing Developer ID identity",
            ),
            (
                ChromiumFaults {
                    hv_vmm_present: Some("1\n".into()),
                    ..ChromiumFaults::default()
                },
                error_code::HOST_REFUSED,
                "VM refused",
            ),
            (
                ChromiumFaults {
                    local_hostname: Some("studio\n".into()),
                    ..ChromiumFaults::default()
                },
                error_code::HOST_REFUSED,
                "wrong LocalHostName",
            ),
            (
                ChromiumFaults {
                    short_hostname: Some("nick\n".into()),
                    ..ChromiumFaults::default()
                },
                error_code::HOST_REFUSED,
                "wrong hostname -s",
            ),
            (
                ChromiumFaults {
                    python_version: Some("Python 3.8.10\n".into()),
                    ..ChromiumFaults::default()
                },
                error_code::HOST_REFUSED,
                "Python < 3.9 refused",
            ),
        ] {
            let objects = FakeObjects::with_input("sign-in-cef00001", Vec::new());
            let runner = FakeChromiumRunner::with_faults(CEF_UPSTREAM_SHA256, faults);
            let err = run(&mini_root_host(), &objects, &runner, &valid_params).expect_err(label);
            assert_eq!(err.code(), want_code, "{label}: {err}");
            assert_eq!(
                *objects.download_calls.borrow(),
                0,
                "{label} must refuse before download"
            );
        }

        // 4. Downloaded upstream bytes mismatching pinned size/digest fails with INPUT_MISMATCH
        //    without executing the Python signing script.
        let objects = FakeObjects::with_input("sign-in-cef00001", b"wrong-bytes".to_vec());
        let runner = FakeChromiumRunner::new(CEF_UPSTREAM_SHA256);
        let err = run(&mini_root_host(), &objects, &runner, &valid_params)
            .expect_err("upstream digest mismatch");
        assert_eq!(err.code(), error_code::INPUT_MISMATCH);
        assert!(
            !runner
                .calls
                .borrow()
                .iter()
                .any(|argv| argv.iter().any(|a| a == "--cef-archive")),
            "script must not execute on upstream mismatch"
        );
    }

    #[test]
    fn chromium_sign_rejects_tampered_receipt_zip_entitlements_extra_files_and_symlinks() {
        let upstream = b"synthetic-cef-upstream-tar-bz2-payload";
        let upstream_sha = sha256_bytes(upstream);
        let order = synthetic_chromium_order(upstream);
        let host = mini_root_host();
        let user = host.primary_user.clone().expect("primary user");
        let pin = UpstreamPin {
            sha256: &upstream_sha,
            bytes: upstream.len() as u64,
            enforce_pinned_notices: false,
        };

        let decoy = tempfile::NamedTempFile::new_in(super::super::SCRATCH_PARENT).unwrap();
        fs::write(decoy.path(), b"decoy-zip").unwrap();

        let cases: Vec<(ChromiumFaults, &str, &str)> = vec![
            (
                ChromiumFaults {
                    script_exit_stderr: Some(
                        "mini_sign_chromium_runtime: [macos_signing.policy_violation] secret-token-must-not-leak\n".into(),
                    ),
                    ..ChromiumFaults::default()
                },
                error_code::POLICY_VIOLATION,
                "script policy violation classified without leaking stderr",
            ),
            (
                ChromiumFaults {
                    script_exit_stderr: Some("errSecInteractionNotAllowed\n".into()),
                    ..ChromiumFaults::default()
                },
                error_code::SESSION_UNAVAILABLE,
                "script keychain interaction refused",
            ),
            (
                ChromiumFaults {
                    stdout_receipt_mismatch: true,
                    ..ChromiumFaults::default()
                },
                error_code::VERIFY_FAILED,
                "stdout receipt disagrees with file receipt",
            ),
            (
                ChromiumFaults {
                    tamper_receipt_zip_sha: true,
                    ..ChromiumFaults::default()
                },
                error_code::VERIFY_FAILED,
                "receipt signed_zip_sha256 does not bind to sealed ZIP",
            ),
            (
                ChromiumFaults {
                    receipt_disable_lv: true,
                    ..ChromiumFaults::default()
                },
                error_code::POLICY_VIOLATION,
                "receipt reports library_validation_intact=false",
            ),
            (
                ChromiumFaults {
                    receipt_extra_entitlement: true,
                    ..ChromiumFaults::default()
                },
                error_code::POLICY_VIOLATION,
                "receipt reports non-empty entitlements",
            ),
            (
                ChromiumFaults {
                    inject_extra_top_entry: Some((
                        "Conn Web.bundle/Contents/MacOS/conn-app".into(),
                        build_arm64_dylib(b"rogue"),
                    )),
                    ..ChromiumFaults::default()
                },
                error_code::POLICY_VIOLATION,
                "unexpected Conn Web.bundle / conn-app inside CEF ZIP",
            ),
            (
                ChromiumFaults {
                    inject_zip_symlink: true,
                    ..ChromiumFaults::default()
                },
                error_code::VERIFY_FAILED,
                "symlink inside shallow CEF ZIP",
            ),
            (
                ChromiumFaults {
                    override_entitlements: Some(
                        "<?xml version=\"1.0\"?><plist version=\"1.0\"><dict><key>com.apple.security.cs.allow-jit</key><true/></dict></plist>".into(),
                    ),
                    ..ChromiumFaults::default()
                },
                error_code::POLICY_VIOLATION,
                "CEF framework must have zero entitlements",
            ),
            (
                ChromiumFaults {
                    replace_out_zip_with_symlink: Some(decoy.path().to_path_buf()),
                    ..ChromiumFaults::default()
                },
                error_code::VERIFY_FAILED,
                "output ZIP symlink swap",
            ),
            (
                ChromiumFaults {
                    replace_out_zip_with_hardlink: Some(decoy.path().to_path_buf()),
                    ..ChromiumFaults::default()
                },
                error_code::VERIFY_FAILED,
                "output ZIP hardlink swap",
            ),
            (
                ChromiumFaults {
                    tamper_verify_file_on_extract: true,
                    ..ChromiumFaults::default()
                },
                error_code::VERIFY_FAILED,
                "tampered re-extracted verify tree",
            ),
        ];

        for (faults, want_code, label) in cases {
            let objects = FakeObjects::with_input("sign-in-cef00001", upstream.to_vec());
            let runner = FakeChromiumRunner::with_faults(&upstream_sha, faults);
            let scratch = SigningScratch::new_simulated(user.clone()).unwrap();
            let tools = ToolContext {
                runner: &runner,
                user: &user,
                tmp_dir: &scratch.tmp_dir,
            };
            let err = run_chromium_sign_body(
                order.clone(),
                &objects,
                &scratch,
                tools,
                TEST_TEAM_ID,
                &RunControls::default(),
                pin,
            )
            .expect_err(label);
            assert_eq!(err.code(), want_code, "{label}: {err}");
            assert!(
                !err.to_string().contains("secret-token-must-not-leak"),
                "raw stderr must never leak into ActionError"
            );
            assert!(
                objects.out_bucket.borrow().is_empty(),
                "{label} must not upload output"
            );
        }

        // Cancelled during script execution -> operation.cancelled, zero upload.
        let cancel = Arc::new(AtomicBool::new(false));
        let objects = FakeObjects::with_input("sign-in-cef00001", upstream.to_vec());
        let runner = FakeChromiumRunner::with_faults(
            &upstream_sha,
            ChromiumFaults {
                cancel_on_script: Some(Arc::clone(&cancel)),
                ..ChromiumFaults::default()
            },
        );
        let scratch = SigningScratch::new_simulated(user.clone()).unwrap();
        let tools = ToolContext {
            runner: &runner,
            user: &user,
            tmp_dir: &scratch.tmp_dir,
        };
        let err = run_chromium_sign_body(
            order,
            &objects,
            &scratch,
            tools,
            TEST_TEAM_ID,
            &RunControls {
                cancel: Some(cancel),
                expires_at: None,
            },
            pin,
        )
        .expect_err("cancelled order must stop before upload");
        assert_eq!(err.code(), "operation.cancelled");
        assert!(objects.out_bucket.borrow().is_empty());
    }
}
