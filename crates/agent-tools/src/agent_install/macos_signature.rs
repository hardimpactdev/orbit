//! Strict macOS Developer ID Application code-signature verification for candidate `orbit-agent`
//! binaries and `Orbit Agent.app` bundles before activation.
//!
//! Enforces the closed signing policy from [`orbit_proto::macos_signing`] for
//! [`ApprovedBinary::DarwinTechnician`] and [`ApprovedBundle::OrbitAgent`]:
//! - `codesign --verify --strict --verbose=2 --test-requirement =<designated_requirement>`
//!   (with `--deep` for `Orbit Agent.app` bundles)
//! - `codesign -dvv` (rejects ad-hoc signatures and requires exact `Identifier`,
//!   matching `TeamIdentifier`, hardened runtime, secure `Timestamp`, and the 3-certificate
//!   Apple Developer ID Application authority chain)
//! - `codesign -d -r-` (embedded designated requirement matches the approved canonical requirement)
//! - `codesign -d --entitlements - --xml` (zero entitlements)
//! - For `Orbit Agent.app`: real bundle layout, non-empty regular `Contents/Resources/Orbit.icns`,
//!   and exact `Contents/Info.plist` identity (`CFBundleIdentifier`, `CFBundleExecutable`,
//!   `CFBundlePackageType`, `CFBundleName`, `CFBundleDisplayName`, `CFBundleIconFile`).

use std::collections::BTreeMap;
use std::ffi::OsStr;
use std::fs;
use std::io::Read as _;
use std::os::unix::fs::{OpenOptionsExt as _, PermissionsExt as _};
use std::path::Path;
use std::sync::OnceLock;

use orbit_command::{BoundedCommand, Overflow};
use orbit_proto::macos_signing::{
    ApprovedBinary, ApprovedBundle, designated_requirement_for, is_valid_apple_team_id,
};

use crate::ToolError;

/// Exact macOS `codesign` binary path (never resolved from `PATH`).
const CODESIGN_PATH: &str = "/usr/bin/codesign";
/// Exact macOS `plutil` binary path for converting binary `Info.plist` files to XML.
#[cfg(target_os = "macos")]
const PLUTIL_PATH: &str = "/usr/bin/plutil";
/// Exact `CFBundleName` / `CFBundleDisplayName` required on `Orbit Agent.app`.
const EXPECTED_APP_DISPLAY_NAME: &str = "Orbit Agent";
/// Maximum `Contents/Info.plist` size read into memory (256 KiB).
const MAX_INFO_PLIST_BYTES: u64 = 256 * 1024;

/// Stable error code for refused macOS candidate signatures.
pub(super) const SIGNATURE_INVALID: &str = "tool.agent_signature_invalid";

/// Maximum captured stdout or stderr per `codesign` invocation (64 KiB).
const OUTPUT_LIMIT: usize = 64 * 1024;

/// Captured outcome of one `/usr/bin/codesign` invocation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct CodesignOutput {
    pub(super) success: bool,
    pub(super) code: Option<i32>,
    pub(super) stdout: String,
    pub(super) stderr: String,
}

fn invalid(detail: impl Into<String>) -> ToolError {
    ToolError::new(SIGNATURE_INVALID, detail)
}

/// Environment variable optionally supplying the trusted 10-character Apple Developer Team ID.
pub const ENV_APPLE_TEAM_ID: &str = "ORBIT_APPLE_TEAM_ID";

/// Cached self-executable Apple TeamIdentifier lookup for production builds (the running binary's
/// own signature is immutable for the lifetime of the process, so periodic `node_state` scans do
/// not repeatedly spawn `/usr/bin/codesign -dvv`).
#[cfg(not(test))]
static SELF_SIGNATURE_TEAM_ID: OnceLock<Result<String, String>> = OnceLock::new();

/// Resolves the trusted Apple Developer TeamIdentifier from `ORBIT_APPLE_TEAM_ID` or by inspecting
/// the currently running executable's own Apple Developer ID signature (`codesign -dvv`).
///
/// In non-test builds, when `ORBIT_APPLE_TEAM_ID` is unset, the running executable's own
/// `codesign -dvv` TeamIdentifier lookup is cached in a process-wide [`OnceLock`].
///
/// Fails closed if neither yields a valid 10-character uppercase alphanumeric Apple Team ID.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
pub fn resolve_trusted_team_id() -> Result<String, ToolError> {
    let env_val = std::env::var(ENV_APPLE_TEAM_ID).ok();
    if let Some(raw) = env_val.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        return validate_env_team_id(raw);
    }

    #[cfg(not(test))]
    {
        resolve_self_team_id_cached(&SELF_SIGNATURE_TEAM_ID, || {
            let current_exe = std::env::current_exe().ok();
            resolve_self_team_id_with(current_exe.as_deref(), run_codesign)
        })
    }

    #[cfg(test)]
    {
        let current_exe = std::env::current_exe().ok();
        resolve_self_team_id_with(current_exe.as_deref(), run_codesign)
    }
}

fn validate_env_team_id(raw: &str) -> Result<String, ToolError> {
    if !is_valid_apple_team_id(raw) {
        return Err(invalid(format!(
            "{ENV_APPLE_TEAM_ID} must be a 10-character uppercase alphanumeric Apple Team ID"
        )));
    }
    Ok(raw.to_owned())
}

fn resolve_self_team_id_cached(
    cache: &OnceLock<Result<String, String>>,
    resolve: impl FnOnce() -> Result<String, ToolError>,
) -> Result<String, ToolError> {
    match cache.get_or_init(|| resolve().map_err(|err| err.detail)) {
        Ok(team_id) => Ok(team_id.clone()),
        Err(detail) => Err(invalid(detail.clone())),
    }
}

fn resolve_self_team_id_with(
    current_exe: Option<&Path>,
    mut run: impl FnMut(&[&OsStr]) -> Result<CodesignOutput, String>,
) -> Result<String, ToolError> {
    let Some(exe) = current_exe else {
        return Err(invalid(
            "cannot determine trusted Apple Team ID: ORBIT_APPLE_TEAM_ID is unset and current executable path is unavailable",
        ));
    };
    let out = run_checked(
        &mut run,
        &[OsStr::new("-dvv"), exe.as_os_str()],
        "codesign -dvv (self)",
    )?;
    let combined = format!("{}\n{}", out.stdout, out.stderr);
    extract_self_team_id(&combined)
}

/// Testable implementation of [`resolve_trusted_team_id`].
#[cfg_attr(not(test), allow(dead_code))]
pub(super) fn resolve_trusted_team_id_with(
    env_team_id: Option<&str>,
    current_exe: Option<&Path>,
    run: impl FnMut(&[&OsStr]) -> Result<CodesignOutput, String>,
) -> Result<String, ToolError> {
    if let Some(raw) = env_team_id.map(str::trim).filter(|s| !s.is_empty()) {
        return validate_env_team_id(raw);
    }
    resolve_self_team_id_with(current_exe, run)
}

/// Extracts and validates the non-ad-hoc `TeamIdentifier` from `codesign -dvv` output on the
/// currently running executable.
fn extract_self_team_id(details: &str) -> Result<String, ToolError> {
    let mut teams = Vec::new();
    let mut is_adhoc = false;
    for raw in details.lines() {
        let line = raw.trim();
        if let Some(team) = line.strip_prefix("TeamIdentifier=") {
            teams.push(team.trim());
        } else if line == "Signature=adhoc"
            || (line.starts_with("CodeDirectory ") && has_codesign_flag(line, "adhoc"))
        {
            is_adhoc = true;
        }
    }
    if is_adhoc {
        return Err(invalid(
            "cannot derive trusted Apple Team ID from ad-hoc signed running executable; set ORBIT_APPLE_TEAM_ID or run a Developer ID signed binary",
        ));
    }
    if teams.len() != 1 || !is_valid_apple_team_id(teams[0]) {
        return Err(invalid(
            "running executable does not carry a valid Apple Developer TeamIdentifier; set ORBIT_APPLE_TEAM_ID or run a Developer ID signed binary",
        ));
    }
    Ok(teams[0].to_owned())
}

/// Verifies that `binary` carries a valid Apple Developer ID Application signature matching the
/// closed [`ApprovedBinary::DarwinTechnician`] signing policy before activation.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
pub(super) fn verify_binary(binary: &Path) -> Result<(), ToolError> {
    let trusted_team_id = resolve_trusted_team_id()?;
    verify_binary_with(binary, &trusted_team_id, run_codesign)
}

/// Verifies that `app_dir` is a valid, Developer ID Application-signed `Orbit Agent.app` bundle
/// matching the closed [`ApprovedBundle::OrbitAgent`] signing and metadata policy before activation.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
pub(super) fn verify_app_bundle(app_dir: &Path) -> Result<(), ToolError> {
    let trusted_team_id = resolve_trusted_team_id()?;
    verify_app_bundle_with(app_dir, &trusted_team_id, run_codesign)
}

fn run_codesign(args: &[&OsStr]) -> Result<CodesignOutput, String> {
    let mut command = BoundedCommand::new(CODESIGN_PATH, super::COMMAND_LIMIT);
    command
        .args(args)
        .output_limit(OUTPUT_LIMIT)
        .on_overflow(Overflow::Kill);
    let out = command.run().map_err(|err| err.to_string())?;
    Ok(CodesignOutput {
        success: out.success(),
        code: out.code(),
        stdout: out.stdout_lossy(),
        stderr: String::from_utf8_lossy(&out.stderr).into_owned(),
    })
}

fn run_checked(
    run: &mut impl FnMut(&[&OsStr]) -> Result<CodesignOutput, String>,
    args: &[&OsStr],
    step: &str,
) -> Result<CodesignOutput, ToolError> {
    let out = run(args).map_err(|err| invalid(format!("{step} could not run: {err}")))?;
    if out.success {
        Ok(out)
    } else {
        let code = out
            .code
            .map_or_else(|| "signal".to_owned(), |c| c.to_string());
        // Never echo raw codesign output into ToolError, install records, or logs.
        Err(invalid(format!(
            "{step} refused the new orbit-agent (exit status {code})"
        )))
    }
}

/// Runs the full Developer ID Application verification sequence using `run` to execute `codesign`.
pub(super) fn verify_binary_with(
    binary: &Path,
    trusted_team_id: &str,
    mut run: impl FnMut(&[&OsStr]) -> Result<CodesignOutput, String>,
) -> Result<(), ToolError> {
    if !is_valid_apple_team_id(trusted_team_id) {
        return Err(invalid(
            "trusted Apple Team ID must be 10 uppercase ASCII alphanumeric characters",
        ));
    }
    let target = ApprovedBinary::DarwinTechnician;
    if !target.allowed_entitlements().is_empty() {
        return Err(invalid(
            "Darwin Technician signing policy unexpectedly allows entitlements",
        ));
    }
    // A standalone executable has no plist. Use the displayed ID only to select
    // a closed requirement, then verify that exact requirement cryptographically.
    let target_arg = binary.as_os_str();
    let details = run_checked(&mut run, &[OsStr::new("-dvv"), target_arg], "codesign -dvv")?;
    let combined_details = format!("{}\n{}", details.stdout, details.stderr);
    let identifier =
        verify_signature_details(&combined_details, target.identifiers(), trusted_team_id)?;
    let expected_requirement = designated_requirement_for(identifier, trusted_team_id);
    let test_req = format!("={expected_requirement}");
    run_checked(
        &mut run,
        &[
            OsStr::new("--verify"),
            OsStr::new("--strict"),
            OsStr::new("--verbose=2"),
            OsStr::new("--test-requirement"),
            OsStr::new(&test_req),
            target_arg,
        ],
        "codesign --verify --strict",
    )?;

    // Verify the embedded designated requirement matches the approved canonical requirement.
    let req = run_checked(
        &mut run,
        &[OsStr::new("-d"), OsStr::new("-r-"), target_arg],
        "codesign -d -r-",
    )?;
    let combined_req = format!("{}\n{}", req.stdout, req.stderr);
    verify_designated_requirement(&combined_req, &expected_requirement)?;

    // Verify zero entitlements are embedded in the binary.
    let ent = run_checked(
        &mut run,
        &[
            OsStr::new("-d"),
            OsStr::new("--entitlements"),
            OsStr::new("-"),
            OsStr::new("--xml"),
            target_arg,
        ],
        "codesign -d --entitlements - --xml",
    )?;
    verify_no_entitlements(&ent.stdout)?;

    Ok(())
}

/// Runs full `Orbit Agent.app` bundle layout, `Info.plist`, icon, and Developer ID Application
/// verification using `run` to execute `codesign`.
pub(super) fn verify_app_bundle_with(
    app_dir: &Path,
    trusted_team_id: &str,
    mut run: impl FnMut(&[&OsStr]) -> Result<CodesignOutput, String>,
) -> Result<(), ToolError> {
    if !is_valid_apple_team_id(trusted_team_id) {
        return Err(invalid(
            "trusted Apple Team ID must be 10 uppercase ASCII alphanumeric characters",
        ));
    }
    let target = ApprovedBundle::OrbitAgent;
    if !target.allowed_entitlements().is_empty() {
        return Err(invalid(
            "Orbit Agent app bundle policy unexpectedly allows entitlements",
        ));
    }

    // 1. Validate bundle directory structure, executable, icon, and Info.plist metadata before
    //    invoking codesign.
    let expected_identifier = verify_app_bundle_contents(app_dir, target)?;
    let expected_requirement = designated_requirement_for(expected_identifier, trusted_team_id);

    let test_req = format!("={expected_requirement}");
    let target_arg = app_dir.as_os_str();

    // 2. Cryptographically verify deep strict bundle integrity, Apple anchor, Developer ID CA
    //    intermediate OID, Developer ID Application leaf OID, trusted team, and exact bundle id.
    run_checked(
        &mut run,
        &[
            OsStr::new("--verify"),
            OsStr::new("--deep"),
            OsStr::new("--strict"),
            OsStr::new("--verbose=2"),
            OsStr::new("--test-requirement"),
            OsStr::new(&test_req),
            target_arg,
        ],
        "codesign --verify --deep --strict",
    )?;

    // 3. Inspect signature metadata: reject ad-hoc signatures and require exact Identifier,
    //    TeamIdentifier, hardened runtime, secure timestamp, 3-cert Apple Developer ID chain,
    //    and sealed app-bundle Format/Info.plist/Sealed Resources bindings.
    let details = run_checked(&mut run, &[OsStr::new("-dvv"), target_arg], "codesign -dvv")?;
    let combined_details = format!("{}\n{}", details.stdout, details.stderr);
    verify_signature_details(&combined_details, &[expected_identifier], trusted_team_id)?;
    verify_app_bundle_signature_details(&combined_details)?;

    // 4. Verify the embedded designated requirement matches the approved canonical requirement.
    let req = run_checked(
        &mut run,
        &[OsStr::new("-d"), OsStr::new("-r-"), target_arg],
        "codesign -d -r-",
    )?;
    let combined_req = format!("{}\n{}", req.stdout, req.stderr);
    verify_designated_requirement(&combined_req, &expected_requirement)?;

    // 5. Verify zero entitlements are embedded in the bundle.
    let ent = run_checked(
        &mut run,
        &[
            OsStr::new("-d"),
            OsStr::new("--entitlements"),
            OsStr::new("-"),
            OsStr::new("--xml"),
            target_arg,
        ],
        "codesign -d --entitlements - --xml",
    )?;
    verify_no_entitlements(&ent.stdout)?;

    Ok(())
}

fn check_real_dir(path: &Path, label: &str) -> Result<(), ToolError> {
    let meta = fs::symlink_metadata(path)
        .map_err(|_| invalid(format!("Orbit Agent.app is missing {label}")))?;
    if meta.file_type().is_symlink() || !meta.is_dir() {
        return Err(invalid(format!(
            "Orbit Agent.app {label} must be a real directory"
        )));
    }
    Ok(())
}

fn check_nonempty_regular_file(
    path: &Path,
    label: &str,
    require_exec: bool,
) -> Result<fs::Metadata, ToolError> {
    let meta = fs::symlink_metadata(path)
        .map_err(|_| invalid(format!("Orbit Agent.app is missing {label}")))?;
    if meta.file_type().is_symlink() || !meta.is_file() {
        return Err(invalid(format!(
            "Orbit Agent.app {label} must be a regular file"
        )));
    }
    if meta.len() == 0 {
        return Err(invalid(format!(
            "Orbit Agent.app {label} must not be empty"
        )));
    }
    if require_exec && meta.permissions().mode() & 0o111 == 0 {
        return Err(invalid(format!(
            "Orbit Agent.app {label} is not executable"
        )));
    }
    Ok(meta)
}

fn read_info_plist_xml(path: &Path) -> Result<String, ToolError> {
    let meta = check_nonempty_regular_file(path, "Contents/Info.plist", false)?;
    if meta.len() > MAX_INFO_PLIST_BYTES {
        return Err(invalid(
            "Orbit Agent.app Contents/Info.plist exceeds maximum allowed size",
        ));
    }
    let file = fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW)
        .open(path)
        .map_err(|_| invalid("Orbit Agent.app Contents/Info.plist could not be opened"))?;
    let mut raw = Vec::new();
    file.take(MAX_INFO_PLIST_BYTES.saturating_add(1))
        .read_to_end(&mut raw)
        .map_err(|_| invalid("Orbit Agent.app Contents/Info.plist could not be read"))?;
    if raw.len() as u64 > MAX_INFO_PLIST_BYTES {
        return Err(invalid(
            "Orbit Agent.app Contents/Info.plist exceeds maximum allowed size",
        ));
    }
    if raw.starts_with(b"bplist") {
        #[cfg(target_os = "macos")]
        {
            let mut command = BoundedCommand::new(PLUTIL_PATH, super::COMMAND_LIMIT);
            command
                .args([
                    OsStr::new("-convert"),
                    OsStr::new("xml1"),
                    OsStr::new("-o"),
                    OsStr::new("-"),
                    path.as_os_str(),
                ])
                .output_limit(OUTPUT_LIMIT)
                .on_overflow(Overflow::Kill);
            let out = command
                .run()
                .map_err(|err| invalid(format!("plutil could not read Info.plist: {err}")))?;
            if !out.success() {
                return Err(invalid(
                    "plutil rejected Orbit Agent.app Contents/Info.plist",
                ));
            }
            return Ok(out.stdout_lossy());
        }
        #[cfg(not(target_os = "macos"))]
        {
            return Err(invalid(
                "binary Info.plist conversion requires macOS plutil",
            ));
        }
    }
    String::from_utf8(raw)
        .map_err(|_| invalid("Orbit Agent.app Contents/Info.plist is not valid UTF-8 XML"))
}

fn verify_app_bundle_contents(
    app_dir: &Path,
    target: ApprovedBundle,
) -> Result<&'static str, ToolError> {
    check_real_dir(app_dir, "bundle root")?;
    let contents = app_dir.join("Contents");
    check_real_dir(&contents, "Contents")?;
    let macos_dir = contents.join("MacOS");
    check_real_dir(&macos_dir, "Contents/MacOS")?;
    check_real_dir(&contents.join("Resources"), "Contents/Resources")?;
    let code_sig_dir = contents.join("_CodeSignature");
    check_real_dir(&code_sig_dir, "Contents/_CodeSignature")?;
    check_nonempty_regular_file(
        &code_sig_dir.join("CodeResources"),
        "Contents/_CodeSignature/CodeResources",
        false,
    )?;

    // Enforce zero nested helpers: Contents/MacOS must contain strictly the single approved
    // executable (`orbit-agent`).
    let mut macos_entries = Vec::new();
    let entries = fs::read_dir(&macos_dir)
        .map_err(|_| invalid("Orbit Agent.app Contents/MacOS could not be read"))?;
    for entry in entries {
        let entry =
            entry.map_err(|_| invalid("Orbit Agent.app Contents/MacOS entry could not be read"))?;
        macos_entries.push(entry.file_name());
    }
    if macos_entries.len() != 1 || macos_entries[0] != OsStr::new(target.executable_name()) {
        return Err(invalid(format!(
            "Orbit Agent.app Contents/MacOS must contain only {}",
            target.executable_name()
        )));
    }

    let main_exe = app_dir.join(target.main_executable_path());
    check_nonempty_regular_file(&main_exe, target.main_executable_path(), true)?;

    let icon_path = app_dir.join(target.icon_relative_path());
    check_nonempty_regular_file(&icon_path, target.icon_relative_path(), false)?;

    let plist_xml = read_info_plist_xml(&contents.join("Info.plist"))?;
    let strings = parse_top_level_plist_strings(&plist_xml)?;

    let check_eq = |key: &str, expected: &str| -> Result<(), ToolError> {
        match strings.get(key).map(String::as_str) {
            Some(actual) if actual == expected => Ok(()),
            Some(_) => Err(invalid(format!(
                "Orbit Agent.app Info.plist {key} did not match expected {expected}"
            ))),
            None => Err(invalid(format!(
                "Orbit Agent.app Info.plist is missing required key {key}"
            ))),
        }
    };
    // Unpacking enforces the archive root. The installer also verifies its
    // private copy under a temporary .stage name before the atomic swap.
    let identity = target
        .identity(
            super::runtime::APP_BUNDLE_NAME,
            strings.get("CFBundleIdentifier").map_or("", String::as_str),
            strings.get("CFBundleExecutable").map_or("", String::as_str),
            &[],
        )
        .ok_or_else(|| invalid("Orbit Agent.app name or Info.plist identity is not approved"))?;
    check_eq("CFBundlePackageType", "APPL")?;
    check_eq("CFBundleName", EXPECTED_APP_DISPLAY_NAME)?;
    check_eq("CFBundleDisplayName", EXPECTED_APP_DISPLAY_NAME)?;

    match strings.get("CFBundleIconFile").map(String::as_str) {
        Some(actual) if target.matches_icon_plist_value(actual) => {}
        Some(_) => {
            return Err(invalid(
                "Orbit Agent.app Info.plist CFBundleIconFile did not match expected Orbit icon",
            ));
        }
        None => {
            return Err(invalid(
                "Orbit Agent.app Info.plist is missing required key CFBundleIconFile",
            ));
        }
    }
    Ok(identity.bundle_id())
}

/// Parses top-level `<key>...</key><string>...</string>` entries from an XML property list's root
/// `<dict>` while properly skipping nested `<dict>` and `<array>` containers.
fn parse_top_level_plist_strings(xml: &str) -> Result<BTreeMap<String, String>, ToolError> {
    let text = xml.trim_start_matches('\u{feff}');
    let Some(plist_start) = text.find("<plist") else {
        return Err(invalid(
            "Orbit Agent.app Info.plist is missing <plist> root",
        ));
    };
    let after_plist = &text[plist_start..];
    let Some(plist_gt) = after_plist.find('>') else {
        return Err(invalid(
            "Orbit Agent.app Info.plist has malformed <plist> tag",
        ));
    };
    let after_open = &after_plist[plist_gt + 1..];
    let Some(dict_start) = after_open.find("<dict>") else {
        return Err(invalid(
            "Orbit Agent.app Info.plist is missing top-level <dict>",
        ));
    };

    let body = &after_open[dict_start + "<dict>".len()..];
    let mut pos = 0usize;
    let mut depth = 0usize;
    let mut pending_key: Option<String> = None;
    let mut keys = std::collections::BTreeSet::new();
    let mut strings = BTreeMap::new();

    while pos < body.len() {
        let Some(rel_lt) = body[pos..].find('<') else {
            break;
        };
        let tag_start = pos + rel_lt;
        if body[tag_start..].starts_with("<!--") {
            let Some(end_comment) = body[tag_start + 4..].find("-->") else {
                return Err(invalid(
                    "Orbit Agent.app Info.plist has unclosed XML comment",
                ));
            };
            pos = tag_start + 4 + end_comment + 3;
            continue;
        }
        let Some(rel_gt) = body[tag_start..].find('>') else {
            return Err(invalid("Orbit Agent.app Info.plist has unclosed XML tag"));
        };
        let tag_end = tag_start + rel_gt + 1;
        let tag = body[tag_start + 1..tag_end - 1].trim();
        let self_closing = tag.ends_with('/');
        let tag_name = tag
            .trim_start_matches('/')
            .trim_end_matches('/')
            .split_whitespace()
            .next()
            .unwrap_or("");
        let is_closing = tag.starts_with('/');

        if depth == 0 {
            if is_closing && tag_name == "dict" {
                return Ok(strings);
            }
            if !is_closing && !self_closing && tag_name == "key" {
                let Some(rel_close) = body[tag_end..].find("</key>") else {
                    return Err(invalid("Orbit Agent.app Info.plist has unclosed <key>"));
                };
                let raw_key = &body[tag_end..tag_end + rel_close];
                let key = xml_unescape(raw_key)?;
                if !keys.insert(key.clone()) {
                    return Err(invalid("Orbit Agent.app Info.plist has a duplicate key"));
                }
                pending_key = Some(key);
                pos = tag_end + rel_close + "</key>".len();
                continue;
            }
            if let Some(key) = pending_key.take() {
                if !is_closing && !self_closing && tag_name == "string" {
                    let Some(rel_close) = body[tag_end..].find("</string>") else {
                        return Err(invalid("Orbit Agent.app Info.plist has unclosed <string>"));
                    };
                    let raw_val = &body[tag_end..tag_end + rel_close];
                    strings.insert(key, xml_unescape(raw_val)?);
                    pos = tag_end + rel_close + "</string>".len();
                    continue;
                }
                if !is_closing && !self_closing && matches!(tag_name, "dict" | "array") {
                    depth += 1;
                }
                pos = tag_end;
                continue;
            }
            if !is_closing && !self_closing && matches!(tag_name, "dict" | "array") {
                depth += 1;
            }
        } else if !self_closing && matches!(tag_name, "dict" | "array") {
            if is_closing {
                depth -= 1;
            } else {
                depth += 1;
            }
        }
        pos = tag_end;
    }

    Err(invalid(
        "Orbit Agent.app Info.plist has unclosed root <dict>",
    ))
}

fn xml_unescape(text: &str) -> Result<String, ToolError> {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(amp) = rest.find('&') {
        out.push_str(&rest[..amp]);
        let after = &rest[amp + 1..];
        let Some(semi) = after.find(';') else {
            return Err(invalid(
                "Orbit Agent.app Info.plist contains malformed XML entity",
            ));
        };
        let entity = &after[..semi];
        match entity {
            "amp" => out.push('&'),
            "lt" => out.push('<'),
            "gt" => out.push('>'),
            "quot" => out.push('"'),
            "apos" => out.push('\''),
            _ => {
                return Err(invalid(
                    "Orbit Agent.app Info.plist contains unsupported XML entity",
                ));
            }
        }
        rest = &after[semi + 1..];
    }
    out.push_str(rest);
    Ok(out)
}

/// Verifies `codesign -dvv` output for `trusted_team_id`, Apple Developer ID Application
/// authority chain, hardened runtime, secure timestamp, and exact `Identifier`.
fn verify_signature_details(
    details: &str,
    approved: &[&'static str],
    trusted_team_id: &str,
) -> Result<&'static str, ToolError> {
    let mut identifiers = Vec::new();
    let mut teams = Vec::new();
    let mut authorities = Vec::new();
    let mut timestamps = Vec::new();
    let mut code_directories = 0usize;
    let mut all_code_directories_have_runtime = true;
    let mut is_adhoc = false;

    for raw in details.lines() {
        let line = raw.trim();
        if let Some(id) = raw.trim_start().strip_prefix("Identifier=") {
            identifiers.push(id);
        } else if let Some(team) = line.strip_prefix("TeamIdentifier=") {
            teams.push(team);
        } else if let Some(auth) = line.strip_prefix("Authority=") {
            authorities.push(auth);
        } else if line == "Signature=adhoc" {
            is_adhoc = true;
        } else if let Some(ts) = line.strip_prefix("Timestamp=") {
            timestamps.push(ts.trim());
        } else if line.starts_with("CodeDirectory ") {
            code_directories += 1;
            if has_codesign_flag(line, "adhoc") {
                is_adhoc = true;
            }
            if !has_codesign_flag(line, "runtime") {
                all_code_directories_have_runtime = false;
            }
        }
    }

    if is_adhoc {
        return Err(invalid(
            "orbit-agent signature is ad-hoc; Developer ID Application signature is required",
        ));
    }
    let identifier = approved
        .iter()
        .copied()
        .find(|id| identifiers.as_slice() == [*id])
        .ok_or_else(|| {
            invalid("orbit-agent signature Identifier did not match the approved identity")
        })?;
    if teams.len() != 1 || teams[0] != trusted_team_id {
        return Err(invalid(format!(
            "orbit-agent signature TeamIdentifier did not match trusted team {trusted_team_id}"
        )));
    }
    if code_directories == 0 || !all_code_directories_have_runtime {
        return Err(invalid(
            "orbit-agent signature does not enable hardened runtime",
        ));
    }
    if timestamps.len() != 1
        || timestamps[0].is_empty()
        || timestamps[0].eq_ignore_ascii_case("none")
    {
        return Err(invalid(
            "orbit-agent signature does not carry a secure timestamp",
        ));
    }
    let leaf_suffix = format!(" ({trusted_team_id})");
    let leaf_ok = authorities.first().is_some_and(|leaf| {
        leaf.strip_prefix("Developer ID Application: ")
            .and_then(|rest| rest.strip_suffix(&leaf_suffix))
            .is_some_and(|org| !org.trim().is_empty())
    });
    if authorities.len() != 3
        || !leaf_ok
        || authorities[1] != "Developer ID Certification Authority"
        || authorities[2] != "Apple Root CA"
    {
        return Err(invalid(format!(
            "orbit-agent signature has an unexpected authority chain (expected Apple Developer ID Application chain for team {trusted_team_id})"
        )));
    }
    Ok(identifier)
}

/// Enforces app-bundle-specific `codesign -dvv` bindings so a standalone Mach-O signature
/// (`Format=Mach-O ...`, `Info.plist=not bound`, `Sealed Resources=none`) can never satisfy
/// `verify_app_bundle_with`.
fn verify_app_bundle_signature_details(details: &str) -> Result<(), ToolError> {
    let mut formats = Vec::new();
    let mut info_plist_lines = Vec::new();
    let mut sealed_resource_lines = Vec::new();

    for raw in details.lines() {
        let line = raw.trim();
        if let Some(fmt) = line.strip_prefix("Format=") {
            formats.push(fmt);
        } else if line.starts_with("Info.plist") {
            info_plist_lines.push(line);
        } else if line.starts_with("Sealed Resources") {
            sealed_resource_lines.push(line);
        }
    }

    if formats.len() != 1 || !formats[0].starts_with("app bundle") {
        return Err(invalid(
            "Orbit Agent.app signature Format is not an app bundle",
        ));
    }

    let info_bound_ok = info_plist_lines.len() == 1
        && info_plist_lines[0]
            .strip_prefix("Info.plist entries=")
            .and_then(|rest| rest.split_whitespace().next())
            .and_then(|num| num.parse::<usize>().ok())
            .is_some_and(|count| count > 0);
    if !info_bound_ok {
        return Err(invalid(
            "Orbit Agent.app signature does not bind Contents/Info.plist",
        ));
    }

    let sealed_ok = sealed_resource_lines.len() == 1
        && sealed_resource_lines[0]
            .strip_prefix("Sealed Resources version=2")
            .is_some_and(|rest| rest.is_empty() || rest.starts_with(char::is_whitespace));
    if !sealed_ok {
        return Err(invalid(
            "Orbit Agent.app signature does not carry v2 Sealed Resources",
        ));
    }

    Ok(())
}

fn has_codesign_flag(line: &str, wanted: &str) -> bool {
    let Some(idx) = line.find("flags=0x") else {
        return false;
    };
    let rest = &line[idx + "flags=0x".len()..];
    let hex_len = rest.bytes().take_while(u8::is_ascii_hexdigit).count();
    if hex_len == 0 {
        return false;
    }
    let after_hex = &rest[hex_len..];
    let Some(inner) = after_hex
        .strip_prefix('(')
        .and_then(|s| s.split(')').next())
    else {
        return false;
    };
    inner.split(',').any(|flag| flag.trim() == wanted)
}

/// Canonicalizes a `codesign` designated requirement string so `/* exists */` comments, quotes
/// around plain tokens, and whitespace compare stably across `codesign -d -r-` output.
fn canonical_requirement(text: &str) -> String {
    let mut normalized = String::with_capacity(text.len());
    let mut rest = text;
    // Normalize `/* exists */` comments printed by `codesign -d -r-` back to `exists`.
    while let Some(start) = rest.find("/*") {
        normalized.push_str(&rest[..start]);
        let after = &rest[start + 2..];
        if let Some(end) = after.find("*/") {
            let inside = after[..end].trim();
            if inside == "exists" {
                normalized.push_str("exists");
            } else {
                normalized.push_str("/*");
                normalized.push_str(&after[..end]);
                normalized.push_str("*/");
            }
            rest = &after[end + 2..];
        } else {
            normalized.push_str(&rest[start..]);
            rest = "";
            break;
        }
    }
    normalized.push_str(rest);

    // Strip quotes around plain `[A-Za-z0-9.-]+` tokens.
    let mut unquoted = String::with_capacity(normalized.len());
    let bytes = normalized.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'"'
            && let Some(rel_end) = normalized[i + 1..].find('"')
        {
            let token = &normalized[i + 1..i + 1 + rel_end];
            if !token.is_empty()
                && token
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'.' || b == b'-')
            {
                unquoted.push_str(token);
                i += rel_end + 2;
                continue;
            }
        }
        let Some(ch) = normalized[i..].chars().next() else {
            break;
        };
        unquoted.push(ch);
        i += ch.len_utf8();
    }

    unquoted.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Verifies `codesign -d -r-` output embeds the exact expected designated requirement.
fn verify_designated_requirement(output: &str, expected: &str) -> Result<(), ToolError> {
    let lines: Vec<&str> = output
        .lines()
        .filter_map(|line| line.trim().strip_prefix("designated => "))
        .collect();
    if lines.len() != 1 {
        return Err(invalid(format!(
            "orbit-agent expected one designated requirement, found {}",
            lines.len()
        )));
    }
    if canonical_requirement(lines[0]) != canonical_requirement(expected) {
        return Err(invalid(
            "orbit-agent embedded designated requirement did not match approved Developer ID requirement",
        ));
    }
    Ok(())
}

/// Verifies `codesign -d --entitlements - --xml` stdout grants zero entitlements.
fn verify_no_entitlements(stdout: &str) -> Result<(), ToolError> {
    let text = stdout.trim_start_matches('\u{feff}').trim();
    if text.is_empty() {
        return Ok(());
    }
    if text.contains("<key>") {
        return Err(invalid(
            "orbit-agent signature carries entitlements outside policy (expected none)",
        ));
    }
    let Some(plist_pos) = text.find("<plist") else {
        return Err(invalid(
            "orbit-agent entitlements output is not an empty property list",
        ));
    };
    let after_open = &text[plist_pos..];
    let Some(tag_end) = after_open.find('>') else {
        return Err(invalid("orbit-agent malformed entitlements property list"));
    };
    let Some(close_pos) = after_open.rfind("</plist>") else {
        return Err(invalid("orbit-agent unclosed entitlements property list"));
    };
    if !after_open[close_pos + "</plist>".len()..].trim().is_empty() {
        return Err(invalid(
            "orbit-agent entitlements property list has trailing content",
        ));
    }
    let inner = after_open[tag_end + 1..close_pos].trim();
    let collapsed: String = inner.chars().filter(|c| !c.is_whitespace()).collect();
    if matches!(collapsed.as_str(), "<dict/>" | "<dict></dict>") {
        Ok(())
    } else {
        Err(invalid(
            "orbit-agent entitlements property list is not empty",
        ))
    }
}

#[cfg(test)]
pub(super) mod test_support {
    use super::*;

    pub(in super::super) const TEST_TEAM_ID: &str = "TEAMID1234";

    pub(super) fn ok(stdout: &str, stderr: &str) -> Result<CodesignOutput, String> {
        Ok(CodesignOutput {
            success: true,
            code: Some(0),
            stdout: stdout.into(),
            stderr: stderr.into(),
        })
    }

    pub(in super::super) fn fail(code: i32, stderr: &str) -> Result<CodesignOutput, String> {
        Ok(CodesignOutput {
            success: false,
            code: Some(code),
            stdout: String::new(),
            stderr: stderr.into(),
        })
    }

    pub(super) fn valid_details(binary: &Path) -> String {
        format!(
            "Executable={}\n\
Identifier=dev.hardimpact.orbit.agent\n\
Format=Mach-O thin (arm64)\n\
CodeDirectory v=20500 size=4096 flags=0x10000(runtime) hashes=120+2 location=embedded\n\
Signature size=9028\n\
Authority=Developer ID Application: Example Corp ({TEST_TEAM_ID})\n\
Authority=Developer ID Certification Authority\n\
Authority=Apple Root CA\n\
Timestamp=Dec 15, 2026 at 12:00:00 PM\n\
Info.plist=not bound\n\
TeamIdentifier={TEST_TEAM_ID}\n\
Runtime Version=15.0.0\n\
Sealed Resources=none\n\
Internal requirements count=1 size=216\n",
            binary.display()
        )
    }

    pub(super) fn valid_designated_requirement() -> String {
        let req = ApprovedBinary::DarwinTechnician
            .designated_requirement(TEST_TEAM_ID)
            .replace("exists", "/* exists */")
            .replace(&format!(r#""{TEST_TEAM_ID}""#), TEST_TEAM_ID);
        format!("designated => {req}\n")
    }

    /// Fake `codesign` responder simulating a valid Developer ID Application signature on a bare
    /// `orbit-agent` binary.
    pub(in super::super) fn valid_runner(
        binary: &Path,
        entitlements_stdout: &str,
    ) -> impl FnMut(&[&OsStr]) -> Result<CodesignOutput, String> {
        let details = valid_details(binary);
        let req = valid_designated_requirement();
        let ent = entitlements_stdout.to_owned();
        let exe_stderr = format!("Executable={}\n", binary.display());
        move |args: &[&OsStr]| {
            let strs: Vec<&str> = args.iter().filter_map(|a| a.to_str()).collect();
            match strs.as_slice() {
                [
                    "--verify",
                    "--strict",
                    "--verbose=2",
                    "--test-requirement",
                    _,
                    _,
                ] => ok("", "valid on disk\nexplicit requirement satisfied\n"),
                ["-dvv", _] => ok("", &details),
                ["-d", "-r-", _] => ok(&req, &exe_stderr),
                ["-d", "--entitlements", "-", "--xml", _] => ok(&ent, &exe_stderr),
                other => Err(format!("unexpected codesign args: {other:?}")),
            }
        }
    }

    /// Fake `codesign` responder simulating a valid Developer ID Application signature on an
    /// `Orbit Agent.app` bundle (`--verify --deep --strict`).
    pub(in super::super) fn valid_app_bundle_runner(
        app_dir: &Path,
        entitlements_stdout: &str,
    ) -> impl FnMut(&[&OsStr]) -> Result<CodesignOutput, String> {
        let exe = app_dir.join("Contents/MacOS/orbit-agent");
        let details = valid_details(&exe)
            .replace(
                "Format=Mach-O thin (arm64)",
                "Format=app bundle with Mach-O thin (arm64)",
            )
            .replace("Info.plist=not bound", "Info.plist entries=9")
            .replace(
                "Sealed Resources=none",
                "Sealed Resources version=2 rules=13 files=2",
            );
        let req = valid_designated_requirement();
        let ent = entitlements_stdout.to_owned();
        let exe_stderr = format!("Executable={}\n", exe.display());
        move |args: &[&OsStr]| {
            let strs: Vec<&str> = args.iter().filter_map(|a| a.to_str()).collect();
            match strs.as_slice() {
                [
                    "--verify",
                    "--deep",
                    "--strict",
                    "--verbose=2",
                    "--test-requirement",
                    _,
                    _,
                ] => ok("", "valid on disk\nsatisfies its Designated Requirement\n"),
                ["-dvv", _] => ok("", &details),
                ["-d", "-r-", _] => ok(&req, &exe_stderr),
                ["-d", "--entitlements", "-", "--xml", _] => ok(&ent, &exe_stderr),
                other => Err(format!("unexpected codesign args: {other:?}")),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::test_support::*;
    use super::*;

    #[test]
    fn resolves_trusted_team_id_from_env_or_self_signature_and_fails_closed() {
        let exe = Path::new("/opt/orbit-agent/live/bin/orbit-agent");

        // Explicit valid env var takes precedence without invoking codesign.
        let resolved = resolve_trusted_team_id_with(Some(TEST_TEAM_ID), Some(exe), |_| {
            panic!("codesign must not be called when ORBIT_APPLE_TEAM_ID is set")
        })
        .expect("env team id");
        assert_eq!(resolved, TEST_TEAM_ID);

        // Invalid env var fails closed without falling back.
        let err = resolve_trusted_team_id_with(Some("bad-team"), Some(exe), |_| {
            panic!("codesign must not be called on invalid env")
        })
        .unwrap_err();
        assert_eq!(err.code, SIGNATURE_INVALID);

        // Unset env derives TeamIdentifier from currently running executable's codesign -dvv.
        let derived = resolve_trusted_team_id_with(None, Some(exe), |args| {
            assert_eq!(args, [OsStr::new("-dvv"), exe.as_os_str()]);
            ok("", &valid_details(exe))
        })
        .expect("self team id");
        assert_eq!(derived, TEST_TEAM_ID);

        // Ad-hoc running executable fails closed.
        let err = resolve_trusted_team_id_with(None, Some(exe), |_| {
            ok(
                "",
                "Executable=/tmp/orbit-agent\nSignature=adhoc\nTeamIdentifier=not set\n",
            )
        })
        .unwrap_err();
        assert_eq!(err.code, SIGNATURE_INVALID);

        // Neither env nor current_exe fails closed.
        let err = resolve_trusted_team_id_with(None, None, |_| ok("", "")).unwrap_err();
        assert_eq!(err.code, SIGNATURE_INVALID);
    }

    #[test]
    fn self_team_id_cache_invokes_codesign_once() {
        let exe = Path::new("/opt/orbit-agent/live/bin/orbit-agent");
        let cache = OnceLock::new();
        let mut invocations = 0usize;

        let first = resolve_self_team_id_cached(&cache, || {
            invocations += 1;
            resolve_self_team_id_with(Some(exe), |_| ok("", &valid_details(exe)))
        })
        .expect("first lookup");
        let second = resolve_self_team_id_cached(&cache, || {
            invocations += 1;
            panic!("cached self signature lookup must not re-run codesign")
        })
        .expect("cached lookup");
        assert_eq!(first, TEST_TEAM_ID);
        assert_eq!(second, TEST_TEAM_ID);
        assert_eq!(invocations, 1);

        let err_cache = OnceLock::new();
        let mut err_invocations = 0usize;
        let first_err = resolve_self_team_id_cached(&err_cache, || {
            err_invocations += 1;
            resolve_self_team_id_with(None, |_| ok("", ""))
        })
        .unwrap_err();
        let second_err = resolve_self_team_id_cached(&err_cache, || {
            err_invocations += 1;
            panic!("cached failure must not re-run codesign")
        })
        .unwrap_err();
        assert_eq!(first_err.code, SIGNATURE_INVALID);
        assert_eq!(second_err, first_err);
        assert_eq!(err_invocations, 1);
    }

    #[test]
    fn valid_developer_id_signature_passes_and_runs_exact_checks() {
        let binary = Path::new("/opt/orbit-agent/.v2.fetch/unpacked/orbit-agent");
        let expected_req = ApprovedBinary::DarwinTechnician.designated_requirement(TEST_TEAM_ID);
        let expected_test_req = format!("={expected_req}");
        let mut calls: Vec<Vec<String>> = Vec::new();
        let mut responder = valid_runner(binary, "");

        let result = verify_binary_with(binary, TEST_TEAM_ID, |args| {
            calls.push(
                args.iter()
                    .map(|a| a.to_string_lossy().into_owned())
                    .collect(),
            );
            responder(args)
        });
        assert_eq!(result, Ok(()));
        assert_eq!(
            calls,
            vec![
                vec!["-dvv", "/opt/orbit-agent/.v2.fetch/unpacked/orbit-agent"],
                vec![
                    "--verify",
                    "--strict",
                    "--verbose=2",
                    "--test-requirement",
                    &expected_test_req,
                    "/opt/orbit-agent/.v2.fetch/unpacked/orbit-agent",
                ],
                vec![
                    "-d",
                    "-r-",
                    "/opt/orbit-agent/.v2.fetch/unpacked/orbit-agent",
                ],
                vec![
                    "-d",
                    "--entitlements",
                    "-",
                    "--xml",
                    "/opt/orbit-agent/.v2.fetch/unpacked/orbit-agent",
                ],
            ]
        );

        // Empty XML plist shapes are also accepted as zero entitlements.
        for empty_plist in [
            "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<!DOCTYPE plist PUBLIC \"-//Apple//DTD PLIST 1.0//EN\" \"http://www.apple.com/DTDs/PropertyList-1.0.dtd\">\n<plist version=\"1.0\">\n<dict/>\n</plist>\n",
            "\u{feff}<plist version=\"1.0\"><dict>\n</dict></plist>",
        ] {
            let res = verify_binary_with(binary, TEST_TEAM_ID, valid_runner(binary, empty_plist));
            assert_eq!(res, Ok(()), "empty plist should pass: {empty_plist:?}");
        }
    }

    #[test]
    fn missing_and_tampered_signatures_fail_at_strict_verify_without_further_calls() {
        let binary = Path::new("/tmp/orbit-agent");
        for (label, exit_code, raw_stderr) in [
            ("missing signature", 1, "code object is not signed at all"),
            (
                "tampered binary",
                1,
                "main executable failed strict validation",
            ),
            (
                "ad-hoc refused by requirement",
                3,
                "test-requirement: code failed to satisfy specified code requirement(s)",
            ),
        ] {
            let mut calls = 0usize;
            let err = verify_binary_with(binary, TEST_TEAM_ID, |args| {
                calls += 1;
                if args[0] == "-dvv" {
                    return ok("", &valid_details(binary));
                }
                assert_eq!(args[0], "--verify");
                fail(exit_code, raw_stderr)
            })
            .unwrap_err();
            assert_eq!(err.code, SIGNATURE_INVALID, "{label}");
            assert_eq!(calls, 2, "{label}: must stop after --verify fails");
            assert!(
                !err.detail.contains(raw_stderr),
                "{label}: raw codesign stderr must not leak into ToolError"
            );
        }
    }

    #[test]
    fn adhoc_signature_is_rejected_even_in_detail_and_requirement_parsers() {
        let binary = Path::new("/tmp/orbit-agent");
        let adhoc_details = "Executable=/tmp/orbit-agent\n\
Identifier=dev.hardimpact.orbit.agent\n\
CodeDirectory v=20400 size=420 flags=0x2(adhoc) hashes=7+2 location=embedded\n\
Signature=adhoc\n\
TeamIdentifier=not set\n";
        let err = verify_signature_details(
            adhoc_details,
            ApprovedBinary::DarwinTechnician.identifiers(),
            TEST_TEAM_ID,
        )
        .unwrap_err();
        assert_eq!(err.code, SIGNATURE_INVALID);
        assert!(err.detail.contains("ad-hoc"), "{err}");

        // Ad-hoc with hardened runtime flag still rejected.
        let adhoc_runtime =
            valid_details(binary).replace("flags=0x10000(runtime)", "flags=0x10002(adhoc,runtime)");
        let err = verify_signature_details(
            &adhoc_runtime,
            ApprovedBinary::DarwinTechnician.identifiers(),
            TEST_TEAM_ID,
        )
        .unwrap_err();
        assert_eq!(err.code, SIGNATURE_INVALID);
        assert!(err.detail.contains("ad-hoc"), "{err}");

        // Ad-hoc CDHash designated requirement rejected.
        let expected = ApprovedBinary::DarwinTechnician.designated_requirement(TEST_TEAM_ID);
        let err = verify_designated_requirement(
            "designated => cdhash H\"0123456789abcdef0123456789abcdef01234567\"\n",
            &expected,
        )
        .unwrap_err();
        assert_eq!(err.code, SIGNATURE_INVALID);
    }

    #[test]
    fn wrong_team_and_authority_chain_are_rejected() {
        let binary = Path::new("/tmp/orbit-agent");
        let base = valid_details(binary);
        let expected_id = ApprovedBinary::DarwinTechnician.identifiers();

        // Wrong TeamIdentifier + wrong leaf org team.
        let wrong_team = base.replace(TEST_TEAM_ID, "OTHER12345");
        let err = verify_signature_details(&wrong_team, expected_id, TEST_TEAM_ID).unwrap_err();
        assert_eq!(err.code, SIGNATURE_INVALID);
        assert!(err.detail.contains("TeamIdentifier"), "{err}");

        // Matching TeamIdentifier line, but wrong team in leaf Authority.
        let wrong_leaf_team = base.replace(
            &format!("Authority=Developer ID Application: Example Corp ({TEST_TEAM_ID})"),
            "Authority=Developer ID Application: Other Org (OTHER12345)",
        );
        let err =
            verify_signature_details(&wrong_leaf_team, expected_id, TEST_TEAM_ID).unwrap_err();
        assert_eq!(err.code, SIGNATURE_INVALID);
        assert!(err.detail.contains("authority chain"), "{err}");

        // Apple Development leaf instead of Developer ID Application.
        let dev_cert = base.replace(
            &format!("Authority=Developer ID Application: Example Corp ({TEST_TEAM_ID})"),
            &format!("Authority=Apple Development: Example Corp ({TEST_TEAM_ID})"),
        );
        assert_eq!(
            verify_signature_details(&dev_cert, expected_id, TEST_TEAM_ID)
                .unwrap_err()
                .code,
            SIGNATURE_INVALID
        );

        // Wrong intermediate CA.
        let wrong_intermediate = base.replace(
            "Authority=Developer ID Certification Authority",
            "Authority=Apple Worldwide Developer Relations Certification Authority",
        );
        assert_eq!(
            verify_signature_details(&wrong_intermediate, expected_id, TEST_TEAM_ID)
                .unwrap_err()
                .code,
            SIGNATURE_INVALID
        );

        // Wrong root CA.
        let wrong_root = base.replace("Authority=Apple Root CA", "Authority=Self Signed Root");
        assert_eq!(
            verify_signature_details(&wrong_root, expected_id, TEST_TEAM_ID)
                .unwrap_err()
                .code,
            SIGNATURE_INVALID
        );

        // Embedded designated requirement naming a different team.
        let expected_req = ApprovedBinary::DarwinTechnician.designated_requirement(TEST_TEAM_ID);
        let wrong_req = format!(
            "designated => {}\n",
            expected_req.replace(TEST_TEAM_ID, "OTHER12345")
        );
        assert_eq!(
            verify_designated_requirement(&wrong_req, &expected_req)
                .unwrap_err()
                .code,
            SIGNATURE_INVALID
        );
    }

    #[test]
    fn wrong_identifier_and_drifted_designated_requirement_are_rejected() {
        let binary = Path::new("/tmp/orbit-agent");
        let base = valid_details(binary);
        let expected_id = ApprovedBinary::DarwinTechnician.identifiers();

        let wrong_id = base.replace(
            "Identifier=dev.hardimpact.orbit.agent",
            "Identifier=dev.hardimpact.other-agent",
        );
        let err = verify_signature_details(&wrong_id, expected_id, TEST_TEAM_ID).unwrap_err();
        assert_eq!(err.code, SIGNATURE_INVALID);
        assert!(err.detail.contains("Identifier"), "{err}");

        // Duplicate Identifier lines are refused.
        let dup_id = format!("{base}Identifier=dev.hardimpact.orbit.agent\n");
        assert_eq!(
            verify_signature_details(&dup_id, expected_id, TEST_TEAM_ID)
                .unwrap_err()
                .code,
            SIGNATURE_INVALID
        );

        // Wrong identifier in embedded designated requirement.
        let expected_req = ApprovedBinary::DarwinTechnician.designated_requirement(TEST_TEAM_ID);
        let wrong_id_req = format!(
            "designated => {}\n",
            expected_req.replace("dev.hardimpact.orbit.agent", "orbit-agent")
        );
        assert_eq!(
            verify_designated_requirement(&wrong_id_req, &expected_req)
                .unwrap_err()
                .code,
            SIGNATURE_INVALID
        );

        // Default broadened requirement with Mac App Store OR branch is refused.
        let broadened = format!(
            r#"designated => anchor apple generic and identifier "dev.hardimpact.orbit.agent" and (certificate leaf[field.1.2.840.113635.100.6.1.9] /* exists */ or certificate 1[field.1.2.840.113635.100.6.2.6] /* exists */ and certificate leaf[field.1.2.840.113635.100.6.1.13] /* exists */ and certificate leaf[subject.OU] = {TEST_TEAM_ID})"#
        );
        assert_eq!(
            verify_designated_requirement(&broadened, &expected_req)
                .unwrap_err()
                .code,
            SIGNATURE_INVALID
        );

        // Missing designated requirement line is refused.
        assert_eq!(
            verify_designated_requirement("Executable=/tmp/orbit-agent\n", &expected_req)
                .unwrap_err()
                .code,
            SIGNATURE_INVALID
        );
    }

    #[test]
    fn missing_hardened_runtime_or_secure_timestamp_is_rejected() {
        let binary = Path::new("/tmp/orbit-agent");
        let base = valid_details(binary);
        let expected_id = ApprovedBinary::DarwinTechnician.identifiers();

        // Missing hardened runtime.
        let no_runtime = base.replace("flags=0x10000(runtime)", "flags=0x0(none)");
        let err = verify_signature_details(&no_runtime, expected_id, TEST_TEAM_ID).unwrap_err();
        assert_eq!(err.code, SIGNATURE_INVALID);
        assert!(err.detail.contains("hardened runtime"), "{err}");

        // A spoofed Executable path containing `flags=0x10000(runtime)` must not bypass the check.
        let spoofed_path = no_runtime.replace(
            "Executable=/tmp/orbit-agent",
            "Executable=/tmp/flags=0x10000(runtime)/orbit-agent",
        );
        assert_eq!(
            verify_signature_details(&spoofed_path, expected_id, TEST_TEAM_ID)
                .unwrap_err()
                .code,
            SIGNATURE_INVALID
        );

        // Missing secure timestamp (only local Signed Time).
        let no_timestamp = base.replace(
            "Timestamp=Dec 15, 2026 at 12:00:00 PM",
            "Signed Time=Dec 15, 2026 at 12:00:00 PM",
        );
        let err = verify_signature_details(&no_timestamp, expected_id, TEST_TEAM_ID).unwrap_err();
        assert_eq!(err.code, SIGNATURE_INVALID);
        assert!(err.detail.contains("secure timestamp"), "{err}");

        // Explicit `Timestamp=none` is rejected.
        let none_timestamp =
            base.replace("Timestamp=Dec 15, 2026 at 12:00:00 PM", "Timestamp=none");
        assert_eq!(
            verify_signature_details(&none_timestamp, expected_id, TEST_TEAM_ID)
                .unwrap_err()
                .code,
            SIGNATURE_INVALID
        );
    }

    #[test]
    fn extra_entitlements_and_malformed_plist_are_rejected() {
        let binary = Path::new("/tmp/orbit-agent");
        for bad_entitlements in [
            r#"<?xml version="1.0" encoding="UTF-8"?>
<plist version="1.0">
<dict>
    <key>com.apple.security.cs.allow-jit</key>
    <true/>
</dict>
</plist>"#,
            r#"<plist version="1.0"><dict><key>com.apple.security.get-task-allow</key><true/></dict></plist>"#,
            r#"<plist version="1.0"><dict><key>com.apple.security.cs.disable-library-validation</key><true/></dict></plist>"#,
            "not xml at all",
            "<plist version=\"1.0\"><dict/></plist>trailing",
            "<plist version=\"1.0\"><array/></plist>",
        ] {
            let err =
                verify_binary_with(binary, TEST_TEAM_ID, valid_runner(binary, bad_entitlements))
                    .unwrap_err();
            assert_eq!(
                err.code, SIGNATURE_INVALID,
                "must reject entitlements: {bad_entitlements:?}"
            );
        }
    }

    #[test]
    fn missing_binary_or_unavailable_codesign_fails_closed() {
        let missing =
            std::env::temp_dir().join(format!("orbit-missing-codesign-{}", uuid::Uuid::new_v4()));
        let err = verify_binary(&missing).unwrap_err();
        assert_eq!(err.code, SIGNATURE_INVALID);
    }

    fn make_test_app_bundle(plist: &str, icon: Option<&[u8]>) -> std::path::PathBuf {
        let root = std::env::temp_dir().join(format!("orbit-app-sig-{}", uuid::Uuid::new_v4()));
        let app = root.join("Orbit Agent.app");
        fs::create_dir_all(app.join("Contents/MacOS")).unwrap();
        fs::create_dir_all(app.join("Contents/Resources")).unwrap();
        fs::create_dir_all(app.join("Contents/_CodeSignature")).unwrap();
        let exe = app.join("Contents/MacOS/orbit-agent");
        fs::write(&exe, b"signed orbit-agent").unwrap();
        fs::set_permissions(&exe, fs::Permissions::from_mode(0o755)).unwrap();
        fs::write(app.join("Contents/Info.plist"), plist).unwrap();
        fs::write(
            app.join("Contents/_CodeSignature/CodeResources"),
            b"<plist version=\"1.0\"><dict/></plist>\n",
        )
        .unwrap();
        if let Some(icon_bytes) = icon {
            fs::write(app.join("Contents/Resources/Orbit.icns"), icon_bytes).unwrap();
        }
        root
    }

    fn valid_app_plist(icon_value: &str) -> String {
        format!(
            r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>CFBundleIdentifier</key><string>dev.hardimpact.orbit.agent</string>
  <key>CFBundleExecutable</key><string>orbit-agent</string>
  <key>CFBundlePackageType</key><string>APPL</string>
  <key>CFBundleName</key><string>Orbit Agent</string>
  <key>CFBundleDisplayName</key><string>Orbit Agent</string>
  <key>CFBundleIconFile</key><string>{icon_value}</string>
  <key>OrbitAgentCommit</key><string>0123456789abcdef0123456789abcdef01234567</string>
  <key>LSUIElement</key><true/>
</dict>
</plist>"#
        )
    }

    #[test]
    fn technician_requires_one_consistent_approved_identity() {
        const CURRENT: &str = "dev.hardimpact.orbit.agent";
        const RETAINED: &str = "dev.hardimpact.orbit-agent";
        const UNKNOWN: &str = "synthetic-untrusted-value";
        let binary = Path::new("/tmp/orbit-agent");
        for (id, requirement, valid) in [
            (RETAINED, RETAINED, true),
            (RETAINED, CURRENT, false),
            (CURRENT, RETAINED, false),
            (UNKNOWN, UNKNOWN, false),
        ] {
            let mut runner = valid_runner(binary, "");
            let result = verify_binary_with(binary, TEST_TEAM_ID, |args| {
                if args[0] == "--verify" {
                    assert_eq!(
                        args[4],
                        OsStr::new(&format!(
                            "={}",
                            designated_requirement_for(id, TEST_TEAM_ID)
                        ))
                    );
                }
                let mut output = runner(args)?;
                output.stderr = output.stderr.replace(CURRENT, id);
                output.stdout = output.stdout.replace(CURRENT, requirement);
                Ok(output)
            });
            assert_eq!(result.is_ok(), valid);
            if let Err(err) = result {
                assert!(!err.detail.contains(UNKNOWN));
            }
        }

        for (plist, signed, requirement, valid) in [
            (RETAINED, RETAINED, RETAINED, true),
            (RETAINED, CURRENT, RETAINED, false),
            (CURRENT, RETAINED, CURRENT, false),
            (RETAINED, RETAINED, CURRENT, false),
            (UNKNOWN, UNKNOWN, UNKNOWN, false),
        ] {
            let root = make_test_app_bundle(
                &valid_app_plist("Orbit").replace(CURRENT, plist),
                Some(b"icon"),
            );
            let app = root.join("Orbit Agent.app");
            let mut runner = valid_app_bundle_runner(&app, "");
            let result = verify_app_bundle_with(&app, TEST_TEAM_ID, |args| {
                if args[0] == "--verify" {
                    assert_eq!(
                        args[5],
                        OsStr::new(&format!(
                            "={}",
                            designated_requirement_for(plist, TEST_TEAM_ID)
                        ))
                    );
                }
                let mut output = runner(args)?;
                output.stderr = output.stderr.replace(CURRENT, signed);
                output.stdout = output.stdout.replace(CURRENT, requirement);
                Ok(output)
            });
            fs::remove_dir_all(root).unwrap();
            assert_eq!(result.is_ok(), valid);
            if let Err(err) = result {
                assert!(!err.detail.contains(UNKNOWN));
            }
        }
    }

    #[test]
    fn valid_orbit_agent_app_bundle_passes_and_runs_deep_strict_checks() {
        for icon_val in ["Orbit", "Orbit.icns"] {
            let root = make_test_app_bundle(&valid_app_plist(icon_val), Some(b"icns-bytes"));
            let app = root.join("Orbit Agent.app");
            let expected_req = ApprovedBundle::OrbitAgent.designated_requirement(TEST_TEAM_ID);
            let expected_test_req = format!("={expected_req}");
            let mut calls: Vec<Vec<String>> = Vec::new();
            let mut responder = valid_app_bundle_runner(&app, "");

            let result = verify_app_bundle_with(&app, TEST_TEAM_ID, |args| {
                calls.push(
                    args.iter()
                        .map(|a| a.to_string_lossy().into_owned())
                        .collect(),
                );
                responder(args)
            });
            assert_eq!(result, Ok(()), "icon value {icon_val}");
            let app_str = app.to_string_lossy().into_owned();
            assert_eq!(
                calls,
                vec![
                    vec![
                        "--verify",
                        "--deep",
                        "--strict",
                        "--verbose=2",
                        "--test-requirement",
                        &expected_test_req,
                        &app_str,
                    ],
                    vec!["-dvv", &app_str],
                    vec!["-d", "-r-", &app_str],
                    vec!["-d", "--entitlements", "-", "--xml", &app_str],
                ]
            );
            let _ = fs::remove_dir_all(&root);
        }
    }

    #[test]
    fn app_bundle_rejects_bad_plist_missing_or_empty_icon_and_entitlements() {
        // Missing Orbit.icns fails before running codesign.
        let root = make_test_app_bundle(&valid_app_plist("Orbit"), None);
        let err = verify_app_bundle_with(&root.join("Orbit Agent.app"), TEST_TEAM_ID, |_| {
            panic!("must fail before calling codesign when icon is missing")
        })
        .unwrap_err();
        assert_eq!(err.code, SIGNATURE_INVALID);
        let _ = fs::remove_dir_all(&root);

        // Empty Orbit.icns fails before running codesign.
        let root = make_test_app_bundle(&valid_app_plist("Orbit"), Some(b""));
        let err = verify_app_bundle_with(&root.join("Orbit Agent.app"), TEST_TEAM_ID, |_| {
            panic!("must fail before calling codesign when icon is empty")
        })
        .unwrap_err();
        assert_eq!(err.code, SIGNATURE_INVALID);
        let _ = fs::remove_dir_all(&root);

        // Wrong CFBundleIdentifier, CFBundleDisplayName, CFBundleName, or CFBundleIconFile.
        let base = valid_app_plist("Orbit");
        for (label, bad_plist) in [
            (
                "duplicate bundle id",
                base.replace("<dict>", "<dict><key>CFBundleIdentifier</key><string>dev.hardimpact.orbit-agent</string>"),
            ),
            (
                "wrong bundle id",
                base.replace("dev.hardimpact.orbit.agent", "dev.hardimpact.other"),
            ),
            (
                "wrong display name",
                base.replace(
                    "<key>CFBundleDisplayName</key><string>Orbit Agent</string>",
                    "<key>CFBundleDisplayName</key><string>Wrong</string>",
                ),
            ),
            (
                "wrong bundle name",
                base.replace(
                    "<key>CFBundleName</key><string>Orbit Agent</string>",
                    "<key>CFBundleName</key><string>Wrong</string>",
                ),
            ),
            (
                "wrong icon key",
                base.replace(
                    "<key>CFBundleIconFile</key><string>Orbit</string>",
                    "<key>CFBundleIconFile</key><string>AppIcon</string>",
                ),
            ),
        ] {
            let root = make_test_app_bundle(&bad_plist, Some(b"icns-bytes"));
            let err = verify_app_bundle_with(&root.join("Orbit Agent.app"), TEST_TEAM_ID, |_| {
                panic!("must fail before codesign for {label}")
            })
            .unwrap_err();
            assert_eq!(err.code, SIGNATURE_INVALID, "{label}");
            let _ = fs::remove_dir_all(&root);
        }

        // Extra entitlements rejected on app bundle.
        let root = make_test_app_bundle(&valid_app_plist("Orbit"), Some(b"icns-bytes"));
        let app = root.join("Orbit Agent.app");
        let err = verify_app_bundle_with(
            &app,
            TEST_TEAM_ID,
            valid_app_bundle_runner(
                &app,
                r#"<plist version="1.0"><dict><key>com.apple.security.cs.allow-jit</key><true/></dict></plist>"#,
            ),
        )
        .unwrap_err();
        assert_eq!(err.code, SIGNATURE_INVALID);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn app_bundle_rejects_bare_macho_signature_missing_code_resources_and_extra_macos_files() {
        // 1. Missing or empty Contents/_CodeSignature/CodeResources rejected before codesign.
        let root = make_test_app_bundle(&valid_app_plist("Orbit"), Some(b"icns-bytes"));
        let app = root.join("Orbit Agent.app");
        fs::remove_file(app.join("Contents/_CodeSignature/CodeResources")).unwrap();
        let err = verify_app_bundle_with(&app, TEST_TEAM_ID, |_| {
            panic!("must fail before codesign when CodeResources is missing")
        })
        .unwrap_err();
        assert_eq!(err.code, SIGNATURE_INVALID);
        fs::write(app.join("Contents/_CodeSignature/CodeResources"), b"").unwrap();
        let err = verify_app_bundle_with(&app, TEST_TEAM_ID, |_| {
            panic!("must fail before codesign when CodeResources is empty")
        })
        .unwrap_err();
        assert_eq!(err.code, SIGNATURE_INVALID);
        let _ = fs::remove_dir_all(&root);

        // 2. Extra helper or file under Contents/MacOS/ rejected before codesign.
        let root = make_test_app_bundle(&valid_app_plist("Orbit"), Some(b"icns-bytes"));
        let app = root.join("Orbit Agent.app");
        let extra = app.join("Contents/MacOS/extra-helper");
        fs::write(&extra, b"extra").unwrap();
        fs::set_permissions(&extra, fs::Permissions::from_mode(0o755)).unwrap();
        let err = verify_app_bundle_with(&app, TEST_TEAM_ID, |_| {
            panic!("must fail before codesign when extra Contents/MacOS file exists")
        })
        .unwrap_err();
        assert_eq!(err.code, SIGNATURE_INVALID);
        let _ = fs::remove_dir_all(&root);

        // 3. Bare Mach-O codesign -dvv output (Format=Mach-O, Info.plist=not bound,
        //    Sealed Resources=none) and partial drifts are rejected by verify_app_bundle_with.
        let root = make_test_app_bundle(&valid_app_plist("Orbit"), Some(b"icns-bytes"));
        let app = root.join("Orbit Agent.app");
        let exe = app.join("Contents/MacOS/orbit-agent");
        let valid_bundle_dvv = valid_details(&exe)
            .replace(
                "Format=Mach-O thin (arm64)",
                "Format=app bundle with Mach-O thin (arm64)",
            )
            .replace("Info.plist=not bound", "Info.plist entries=9")
            .replace(
                "Sealed Resources=none",
                "Sealed Resources version=2 rules=13 files=2",
            );

        for (label, bad_dvv) in [
            ("bare mach-o dvv", valid_details(&exe)),
            (
                "wrong Format",
                valid_bundle_dvv.replace(
                    "Format=app bundle with Mach-O thin (arm64)",
                    "Format=Mach-O thin (arm64)",
                ),
            ),
            (
                "Info.plist not bound",
                valid_bundle_dvv.replace("Info.plist entries=9", "Info.plist=not bound"),
            ),
            (
                "Info.plist entries=0",
                valid_bundle_dvv.replace("Info.plist entries=9", "Info.plist entries=0"),
            ),
            (
                "Sealed Resources=none",
                valid_bundle_dvv.replace(
                    "Sealed Resources version=2 rules=13 files=2",
                    "Sealed Resources=none",
                ),
            ),
            (
                "Sealed Resources version=1",
                valid_bundle_dvv.replace(
                    "Sealed Resources version=2 rules=13 files=2",
                    "Sealed Resources version=1 rules=4 files=2",
                ),
            ),
        ] {
            let req = valid_designated_requirement();
            let exe_stderr = format!("Executable={}\n", exe.display());
            let err = verify_app_bundle_with(&app, TEST_TEAM_ID, |args| {
                let strs: Vec<&str> = args.iter().filter_map(|a| a.to_str()).collect();
                match strs.as_slice() {
                    [
                        "--verify",
                        "--deep",
                        "--strict",
                        "--verbose=2",
                        "--test-requirement",
                        _,
                        _,
                    ] => ok("", "valid on disk\n"),
                    ["-dvv", _] => ok("", &bad_dvv),
                    ["-d", "-r-", _] => ok(&req, &exe_stderr),
                    ["-d", "--entitlements", "-", "--xml", _] => ok("", &exe_stderr),
                    other => Err(format!("unexpected args: {other:?}")),
                }
            })
            .unwrap_err();
            assert_eq!(err.code, SIGNATURE_INVALID, "{label}");
        }
        let _ = fs::remove_dir_all(&root);
    }
}
