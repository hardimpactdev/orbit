//! Generic, policy-driven macOS `.app` and standalone binary signing engine executed from
//! root-owned `apple-signing.toml` (`[[bundles]]` and `[[binaries]]`).
//!
//! Enforces all hard-coded fail-closed security invariants regardless of TOML configuration:
//! - Hard-coded forbidden entitlements are never permitted anywhere.
//! - Provisioning profiles are loaded strictly from root-owned `0600` single-link files under
//!   `<state_dir>/profiles/`, CMS-decoded via `/usr/bin/security cms -D`, verified against pinned
//!   UUID, Team ID, and declared entitlements, and installed strictly from local disk.
//! - Synthesized entitlement XML plists are XML-escaped, linted with `/usr/bin/plutil -lint`,
//!   and verified post-sign for exact typed map equality.
//! - Duplicate `<key>` entries are rejected at every `<dict>` depth in `Info.plist`,
//!   `NSExtension`, entitlements, and provisioning profile CMS plists.
//! - Zero Mach-O binaries inside `allowed_resource_bundles`, strict top-level Safari `.js`
//!   allowlist under `.appex` Resources, and bounded `<nested_bundle>/Contents/MacOS/<name> ->
//!   ../Resources/<name>` symlinks only when explicitly opted in on a nested bundle helper.

use std::collections::{BTreeMap, BTreeSet};
use std::io::{Read as _, Write as _};
use std::path::Path;
use std::time::Duration;

use orbit_proto::ActionError;
use orbit_proto::macos_signing::{
    AppSignOrder, AppSignReceipt, BinarySignOrder, BinarySignReceipt, CONN_MAC_CEF_PLIST_KEYS,
    MAX_ARCHIVE_BYTES, MAX_BINARY_ARCHIVE_BYTES, OutputObjectRef, Sha256Hex, SignHelperTarget,
    SignedCefRuntimeBinding, designated_requirement_for, error_code,
    validate_launch_agent_template_xml as proto_validate_launch_agent_template_xml,
};
use serde::Deserialize;
use serde_json::Value;
use sha2::{Digest as _, Sha256};

use super::policy_config::{
    self, AppleSigningPolicy, BundleIdentityPolicy, EntitlementValue, HelperKind,
    LaunchAgentTemplatePolicy, ProvisionProfilePolicy, SigningBinaryPolicy, SigningBundlePolicy,
    SigningHelperPolicy,
};
use super::{
    ARCHIVE_TOOL_TIMEOUT, CHMOD_PATH, CODESIGN_PATH, DITTO_PATH, EntryKind, ExpectedMachoFileType,
    HostState, MKDIR_PATH, ObjectChannel, PLUTIL_PATH, QUICK_TOOL_TIMEOUT, RunControls,
    SECURITY_PATH, SIGN_TOOL_TIMEOUT, SigningIdentity, SigningScratch, SymlinkPolicy, TAR_PATH,
    ToolContext, TreeEntry, XCRUN_PATH, ZipCaptureTarget, bounded_label, check_not_fenced,
    chromium, expected_input, hex_digest, inspect_and_baseline_tar_gz,
    inspect_and_baseline_zip_with_symlinks, is_arm64_macho_filetype,
    is_disallowed_nested_bundle_dir, parse_top_level_plist_values, path_str, read_xml_text_until,
    scan_user_extracted_binary, scan_user_extracted_bundle_with_symlinks, unescape_xml,
    verify_designated_requirement, verify_no_entitlements, verify_signature_details,
    verify_signed_executables, verify_signed_executables_typed, verify_signed_target,
};

/// Maximum LaunchAgent template plist size in bytes.
const MAX_LAUNCH_AGENT_PLIST_BYTES: u64 = 4096;

/// Maximum `Info.plist` size read from sealed staging before XML duplicate-key validation.
const MAX_INFO_PLIST_BYTES: u64 = 1024 * 1024;

/// Escapes special XML characters for safe plist serialization.
pub(super) fn escape_xml(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for ch in text.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&apos;"),
            _ => out.push(ch),
        }
    }
    out
}

/// Synthesizes an XML entitlements property list strictly from a local policy entitlement map.
///
/// Re-checks hard-coded forbidden entitlements fail-closed before synthesizing anything. Returns
/// `Ok(None)` when `entitlements` is empty.
pub(super) fn synthesize_entitlements_plist(
    entitlements: &BTreeMap<String, EntitlementValue>,
) -> Result<Option<Vec<u8>>, ActionError> {
    policy_config::validate_entitlements(entitlements, "entitlements")
        .map_err(|err| ActionError::coded(error_code::POLICY_VIOLATION, err))?;
    if entitlements.is_empty() {
        return Ok(None);
    }
    let mut xml = String::from(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n\
         <!DOCTYPE plist PUBLIC \"-//Apple//DTD PLIST 1.0//EN\" \"http://www.apple.com/DTDs/PropertyList-1.0.dtd\">\n\
         <plist version=\"1.0\">\n\
         <dict>\n",
    );
    for (key, value) in entitlements {
        xml.push_str("    <key>");
        xml.push_str(&escape_xml(key));
        xml.push_str("</key>\n");
        match value {
            EntitlementValue::Bool(true) => xml.push_str("    <true/>\n"),
            EntitlementValue::Bool(false) => xml.push_str("    <false/>\n"),
            EntitlementValue::String(s) => {
                xml.push_str("    <string>");
                xml.push_str(&escape_xml(s));
                xml.push_str("</string>\n");
            }
            EntitlementValue::Array(items) => {
                if items.is_empty() {
                    xml.push_str("    <array/>\n");
                } else {
                    xml.push_str("    <array>\n");
                    for item in items {
                        xml.push_str("        <string>");
                        xml.push_str(&escape_xml(item));
                        xml.push_str("</string>\n");
                    }
                    xml.push_str("    </array>\n");
                }
            }
        }
    }
    xml.push_str("</dict>\n</plist>\n");
    Ok(Some(xml.into_bytes()))
}

/// Strictly parses a flat XML entitlements property list into typed [`EntitlementValue`]s,
/// rejecting duplicate `<key>` entries, nested `<dict>`s, and unsupported value types.
pub(super) fn parse_entitlements_plist(
    stdout: &str,
) -> Result<BTreeMap<String, EntitlementValue>, ActionError> {
    let text = stdout.trim_start_matches('\u{feff}').trim();
    if text.is_empty() {
        return Ok(BTreeMap::new());
    }
    let Some(plist_pos) = text.find("<plist") else {
        return Err(ActionError::coded(
            error_code::VERIFY_FAILED,
            "entitlements output is not an XML property list",
        ));
    };
    let after_open = &text[plist_pos..];
    let Some(tag_end) = after_open.find('>') else {
        return Err(ActionError::coded(
            error_code::VERIFY_FAILED,
            "malformed entitlements property list",
        ));
    };
    let Some(close_pos) = after_open.rfind("</plist>") else {
        return Err(ActionError::coded(
            error_code::VERIFY_FAILED,
            "unclosed entitlements property list",
        ));
    };
    let s = after_open[tag_end + 1..close_pos].trim();

    let mut cursor = 0usize;
    let mut in_root_dict = false;
    let mut seen_root_dict = false;
    let mut in_array = false;
    let mut pending_key: Option<String> = None;
    let mut pending_array: Vec<String> = Vec::new();
    let mut entries: BTreeMap<String, EntitlementValue> = BTreeMap::new();

    while cursor < s.len() {
        let rest = &s[cursor..];
        let trimmed = rest.trim_start();
        cursor += rest.len() - trimmed.len();
        if cursor >= s.len() {
            break;
        }
        if s[cursor..].starts_with("<!--") {
            let Some(end) = s[cursor..].find("-->") else {
                return Err(ActionError::coded(
                    error_code::VERIFY_FAILED,
                    "unterminated XML comment in entitlements property list",
                ));
            };
            cursor += end + 3;
            continue;
        }
        if !s[cursor..].starts_with('<') {
            return Err(ActionError::coded(
                error_code::VERIFY_FAILED,
                "unexpected character data in entitlements property list",
            ));
        }
        let Some(tag_end_rel) = s[cursor..].find('>') else {
            return Err(ActionError::coded(
                error_code::VERIFY_FAILED,
                "unterminated XML tag in entitlements property list",
            ));
        };
        let tag = s[cursor + 1..cursor + tag_end_rel].trim();
        cursor += tag_end_rel + 1;

        match tag {
            "dict" => {
                if seen_root_dict || in_root_dict || in_array {
                    return Err(ActionError::coded(
                        error_code::POLICY_VIOLATION,
                        "entitlements property list contains disallowed nested or duplicate dict",
                    ));
                }
                seen_root_dict = true;
                in_root_dict = true;
            }
            "/dict" => {
                if !in_root_dict || in_array || pending_key.is_some() {
                    return Err(ActionError::coded(
                        error_code::VERIFY_FAILED,
                        "malformed entitlements dict structure",
                    ));
                }
                in_root_dict = false;
            }
            "dict/" => {
                if seen_root_dict || in_root_dict || in_array {
                    return Err(ActionError::coded(
                        error_code::POLICY_VIOLATION,
                        "entitlements property list contains disallowed nested dict",
                    ));
                }
                seen_root_dict = true;
            }
            "key" => {
                if !in_root_dict || in_array || pending_key.is_some() {
                    return Err(ActionError::coded(
                        error_code::VERIFY_FAILED,
                        "unexpected <key> in entitlements property list",
                    ));
                }
                let (content, next) = read_xml_text_until(s, cursor, "</key>")
                    .map_err(|err| err.with_code(error_code::VERIFY_FAILED))?;
                cursor = next;
                let key = unescape_xml(content)
                    .map_err(|err| err.with_code(error_code::VERIFY_FAILED))?;
                if entries.contains_key(&key) {
                    return Err(ActionError::coded(
                        error_code::POLICY_VIOLATION,
                        "entitlements property list contains duplicate key",
                    ));
                }
                pending_key = Some(key);
            }
            "true/" => {
                if in_array {
                    return Err(ActionError::coded(
                        error_code::POLICY_VIOLATION,
                        "non-string element inside entitlement array",
                    ));
                }
                let Some(key) = pending_key.take() else {
                    return Err(ActionError::coded(
                        error_code::VERIFY_FAILED,
                        "unexpected <true/> without key in entitlements property list",
                    ));
                };
                entries.insert(key, EntitlementValue::Bool(true));
            }
            "false/" => {
                if in_array {
                    return Err(ActionError::coded(
                        error_code::POLICY_VIOLATION,
                        "non-string element inside entitlement array",
                    ));
                }
                let Some(key) = pending_key.take() else {
                    return Err(ActionError::coded(
                        error_code::VERIFY_FAILED,
                        "unexpected <false/> without key in entitlements property list",
                    ));
                };
                entries.insert(key, EntitlementValue::Bool(false));
            }
            "string" => {
                let (content, next) = read_xml_text_until(s, cursor, "</string>")
                    .map_err(|err| err.with_code(error_code::VERIFY_FAILED))?;
                cursor = next;
                let val = unescape_xml(content)
                    .map_err(|err| err.with_code(error_code::VERIFY_FAILED))?;
                if in_array {
                    pending_array.push(val);
                } else {
                    let Some(key) = pending_key.take() else {
                        return Err(ActionError::coded(
                            error_code::VERIFY_FAILED,
                            "unexpected <string> without key in entitlements property list",
                        ));
                    };
                    entries.insert(key, EntitlementValue::String(val));
                }
            }
            "string/" => {
                if in_array {
                    pending_array.push(String::new());
                } else {
                    let Some(key) = pending_key.take() else {
                        return Err(ActionError::coded(
                            error_code::VERIFY_FAILED,
                            "unexpected <string/> without key in entitlements property list",
                        ));
                    };
                    entries.insert(key, EntitlementValue::String(String::new()));
                }
            }
            "array" => {
                if !in_root_dict || in_array || pending_key.is_none() {
                    return Err(ActionError::coded(
                        error_code::VERIFY_FAILED,
                        "unexpected <array> in entitlements property list",
                    ));
                }
                in_array = true;
                pending_array.clear();
            }
            "/array" => {
                if !in_array {
                    return Err(ActionError::coded(
                        error_code::VERIFY_FAILED,
                        "unbalanced </array> in entitlements property list",
                    ));
                }
                in_array = false;
                let Some(key) = pending_key.take() else {
                    return Err(ActionError::coded(
                        error_code::VERIFY_FAILED,
                        "missing key for </array> in entitlements property list",
                    ));
                };
                entries.insert(
                    key,
                    EntitlementValue::Array(std::mem::take(&mut pending_array)),
                );
            }
            "array/" => {
                if in_array {
                    return Err(ActionError::coded(
                        error_code::POLICY_VIOLATION,
                        "nested <array/> inside entitlement array",
                    ));
                }
                let Some(key) = pending_key.take() else {
                    return Err(ActionError::coded(
                        error_code::VERIFY_FAILED,
                        "unexpected <array/> without key in entitlements property list",
                    ));
                };
                entries.insert(key, EntitlementValue::Array(Vec::new()));
            }
            _ => {
                return Err(ActionError::coded(
                    error_code::POLICY_VIOLATION,
                    "unsupported XML tag in entitlements property list",
                ));
            }
        }
    }

    if !seen_root_dict || in_root_dict || in_array || pending_key.is_some() {
        return Err(ActionError::coded(
            error_code::VERIFY_FAILED,
            "entitlements property list has unbalanced structure",
        ));
    }
    Ok(entries)
}

/// Verifies `codesign -d --entitlements - --xml` stdout matches the exact declared entitlement map
/// (zero extra keys, zero missing keys, exact typed values, and zero forbidden entitlements).
pub(super) fn verify_entitlements_map(
    stdout: &str,
    expected: &BTreeMap<String, EntitlementValue>,
) -> Result<(), ActionError> {
    policy_config::validate_entitlements(expected, "expected entitlements")
        .map_err(|err| ActionError::coded(error_code::POLICY_VIOLATION, err))?;
    if expected.is_empty() {
        return verify_no_entitlements(stdout);
    }
    let actual = parse_entitlements_plist(stdout)?;
    policy_config::validate_entitlements(&actual, "signed entitlements")
        .map_err(|err| ActionError::coded(error_code::POLICY_VIOLATION, err))?;
    if &actual != expected {
        return Err(ActionError::coded(
            error_code::POLICY_VIOLATION,
            "signed binary entitlements did not match exact declared policy map",
        ));
    }
    Ok(())
}

/// Decoded security-relevant fields from a CMS-decoded `.provisionprofile` XML plist.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct DecodedProvisionProfile {
    pub(super) uuid: String,
    pub(super) team_identifiers: Vec<String>,
    pub(super) entitlements: BTreeMap<String, EntitlementValue>,
}

/// Strictly parses a CMS-decoded `.provisionprofile` XML plist, rejecting duplicate `<key>`
/// entries at every `<dict>` depth and extracting `UUID`, `TeamIdentifier`, and `Entitlements`.
pub(super) fn parse_provision_profile_plist(
    xml: &str,
) -> Result<DecodedProvisionProfile, ActionError> {
    let text = xml.trim_start_matches('\u{feff}').trim();
    let Some(plist_pos) = text.find("<plist") else {
        return Err(ActionError::coded(
            error_code::POLICY_VIOLATION,
            "provision profile is not an XML property list",
        ));
    };
    let after_open = &text[plist_pos..];
    let Some(tag_end) = after_open.find('>') else {
        return Err(ActionError::coded(
            error_code::POLICY_VIOLATION,
            "malformed <plist> in provision profile",
        ));
    };
    let Some(close_pos) = after_open.rfind("</plist>") else {
        return Err(ActionError::coded(
            error_code::POLICY_VIOLATION,
            "missing </plist> in provision profile",
        ));
    };
    let s = after_open[tag_end + 1..close_pos].trim();

    #[derive(Clone, Copy, PartialEq, Eq)]
    enum Container {
        Dict,
        Array,
    }

    let mut cursor = 0usize;
    let mut stack: Vec<Container> = Vec::new();
    let mut dict_keys: Vec<BTreeSet<String>> = Vec::new();
    let mut seen_root_dict = false;
    let mut top_key: Option<String> = None;
    let mut in_team_array = false;
    let mut in_entitlements_dict = false;
    let mut ent_key: Option<String> = None;
    let mut in_ent_array = false;
    let mut ent_array: Vec<String> = Vec::new();

    let mut uuid: Option<String> = None;
    let mut team_identifiers: Vec<String> = Vec::new();
    let mut entitlements: BTreeMap<String, EntitlementValue> = BTreeMap::new();

    while cursor < s.len() {
        let rest = &s[cursor..];
        let trimmed = rest.trim_start();
        cursor += rest.len() - trimmed.len();
        if cursor >= s.len() {
            break;
        }
        if s[cursor..].starts_with("<!--") {
            let Some(end) = s[cursor..].find("-->") else {
                return Err(ActionError::coded(
                    error_code::POLICY_VIOLATION,
                    "unterminated XML comment in provision profile",
                ));
            };
            cursor += end + 3;
            continue;
        }
        if !s[cursor..].starts_with('<') {
            return Err(ActionError::coded(
                error_code::POLICY_VIOLATION,
                "unexpected text in provision profile",
            ));
        }
        let Some(tag_end_rel) = s[cursor..].find('>') else {
            return Err(ActionError::coded(
                error_code::POLICY_VIOLATION,
                "unterminated XML tag in provision profile",
            ));
        };
        let tag = s[cursor + 1..cursor + tag_end_rel].trim();
        cursor += tag_end_rel + 1;

        match tag {
            "dict" => {
                if in_ent_array {
                    return Err(ActionError::coded(
                        error_code::POLICY_VIOLATION,
                        "non-string <dict> inside provision profile entitlement array",
                    ));
                }
                if stack.is_empty() {
                    if seen_root_dict {
                        return Err(ActionError::coded(
                            error_code::POLICY_VIOLATION,
                            "provision profile has multiple root dicts",
                        ));
                    }
                    seen_root_dict = true;
                } else if stack.len() == 1 {
                    if top_key.as_deref() == Some("Entitlements") {
                        in_entitlements_dict = true;
                    }
                    top_key.take();
                } else if in_entitlements_dict {
                    ent_key.take();
                }
                stack.push(Container::Dict);
                dict_keys.push(BTreeSet::new());
            }
            "/dict" => {
                if stack.pop() != Some(Container::Dict) {
                    return Err(ActionError::coded(
                        error_code::POLICY_VIOLATION,
                        "unbalanced </dict> in provision profile",
                    ));
                }
                dict_keys.pop();
                if in_entitlements_dict && stack.len() == 1 {
                    in_entitlements_dict = false;
                    ent_key = None;
                }
            }
            "dict/" => {
                if in_ent_array {
                    return Err(ActionError::coded(
                        error_code::POLICY_VIOLATION,
                        "non-string <dict/> inside provision profile entitlement array",
                    ));
                }
                if stack.is_empty() {
                    seen_root_dict = true;
                } else if stack.len() == 1 {
                    top_key.take();
                } else if in_entitlements_dict && stack.len() == 2 {
                    ent_key.take();
                }
            }
            "array" => {
                if stack.is_empty() {
                    return Err(ActionError::coded(
                        error_code::POLICY_VIOLATION,
                        "provision profile root must be <dict>",
                    ));
                }
                if in_ent_array {
                    return Err(ActionError::coded(
                        error_code::POLICY_VIOLATION,
                        "nested <array> inside provision profile entitlement array",
                    ));
                }
                if stack.len() == 1 {
                    if top_key.as_deref() == Some("TeamIdentifier") {
                        in_team_array = true;
                    }
                    top_key.take();
                } else if in_entitlements_dict && stack.len() == 2 && ent_key.is_some() {
                    in_ent_array = true;
                    ent_array.clear();
                }
                stack.push(Container::Array);
            }
            "/array" => {
                if stack.pop() != Some(Container::Array) {
                    return Err(ActionError::coded(
                        error_code::POLICY_VIOLATION,
                        "unbalanced </array> in provision profile",
                    ));
                }
                if in_team_array && stack.len() == 1 {
                    in_team_array = false;
                }
                if in_ent_array && stack.len() == 2 {
                    in_ent_array = false;
                    if let Some(k) = ent_key.take() {
                        entitlements
                            .insert(k, EntitlementValue::Array(std::mem::take(&mut ent_array)));
                    }
                }
            }
            "array/" => {
                if in_ent_array {
                    return Err(ActionError::coded(
                        error_code::POLICY_VIOLATION,
                        "nested <array/> inside provision profile entitlement array",
                    ));
                }
                if stack.len() == 1 {
                    top_key.take();
                } else if in_entitlements_dict
                    && stack.len() == 2
                    && let Some(k) = ent_key.take()
                {
                    entitlements.insert(k, EntitlementValue::Array(Vec::new()));
                }
            }
            "key" => {
                if stack.last() != Some(&Container::Dict) {
                    return Err(ActionError::coded(
                        error_code::POLICY_VIOLATION,
                        "unexpected <key> outside <dict> in provision profile",
                    ));
                }
                let (content, next) = read_xml_text_until(s, cursor, "</key>")?;
                cursor = next;
                let key = unescape_xml(content)?;
                let Some(current_dict_keys) = dict_keys.last_mut() else {
                    return Err(ActionError::coded(
                        error_code::POLICY_VIOLATION,
                        "unexpected <key> outside <dict> in provision profile",
                    ));
                };
                if !current_dict_keys.insert(key.clone()) {
                    return Err(ActionError::coded(
                        error_code::POLICY_VIOLATION,
                        "provision profile contains duplicate <key>",
                    ));
                }
                if stack.len() == 1 {
                    top_key = Some(key);
                } else if in_entitlements_dict && stack.len() == 2 {
                    ent_key = Some(key);
                }
            }
            "string" => {
                let (content, next) = read_xml_text_until(s, cursor, "</string>")?;
                cursor = next;
                let val = unescape_xml(content)?;
                if stack.len() == 1 {
                    if top_key.take().as_deref() == Some("UUID") {
                        uuid = Some(val);
                    }
                } else if in_team_array && stack.len() == 2 {
                    team_identifiers.push(val);
                } else if in_ent_array && stack.len() == 3 {
                    ent_array.push(val);
                } else if in_entitlements_dict
                    && stack.len() == 2
                    && let Some(k) = ent_key.take()
                {
                    entitlements.insert(k, EntitlementValue::String(val));
                }
            }
            "string/" => {
                if stack.len() == 1 {
                    top_key.take();
                } else if in_ent_array && stack.len() == 3 {
                    ent_array.push(String::new());
                } else if in_entitlements_dict
                    && stack.len() == 2
                    && let Some(k) = ent_key.take()
                {
                    entitlements.insert(k, EntitlementValue::String(String::new()));
                }
            }
            "true/" => {
                if in_ent_array {
                    return Err(ActionError::coded(
                        error_code::POLICY_VIOLATION,
                        "non-string <true/> inside provision profile entitlement array",
                    ));
                }
                if stack.len() == 1 {
                    top_key.take();
                } else if in_entitlements_dict
                    && stack.len() == 2
                    && let Some(k) = ent_key.take()
                {
                    entitlements.insert(k, EntitlementValue::Bool(true));
                }
            }
            "false/" => {
                if in_ent_array {
                    return Err(ActionError::coded(
                        error_code::POLICY_VIOLATION,
                        "non-string <false/> inside provision profile entitlement array",
                    ));
                }
                if stack.len() == 1 {
                    top_key.take();
                } else if in_entitlements_dict
                    && stack.len() == 2
                    && let Some(k) = ent_key.take()
                {
                    entitlements.insert(k, EntitlementValue::Bool(false));
                }
            }
            "integer" | "real" | "data" | "date" => {
                if in_ent_array {
                    return Err(ActionError::coded(
                        error_code::POLICY_VIOLATION,
                        "non-string element inside provision profile entitlement array",
                    ));
                }
                let closing = format!("</{tag}>");
                let (_, next) = read_xml_text_until(s, cursor, &closing)?;
                cursor = next;
                if stack.len() == 1 {
                    top_key.take();
                } else if in_entitlements_dict && stack.len() == 2 {
                    ent_key.take();
                }
            }
            _ => {
                return Err(ActionError::coded(
                    error_code::POLICY_VIOLATION,
                    "unexpected XML tag in provision profile",
                ));
            }
        }
    }

    if !seen_root_dict || !stack.is_empty() {
        return Err(ActionError::coded(
            error_code::POLICY_VIOLATION,
            "provision profile XML structure is unbalanced",
        ));
    }
    let Some(uuid) = uuid else {
        return Err(ActionError::coded(
            error_code::POLICY_VIOLATION,
            "provision profile is missing UUID",
        ));
    };
    Ok(DecodedProvisionProfile {
        uuid,
        team_identifiers,
        entitlements,
    })
}

/// Returns `true` ONLY for standard, non-restricted macOS App Sandbox and hardened-runtime
/// entitlements that Apple Developer ID / Direct Distribution `.provisionprofile` files never
/// carry in their `Entitlements` dictionary.
///
/// Restricted/provisioned keys (`com.apple.application-identifier`, `com.apple.developer.*`,
/// `com.apple.security.application-groups`, `keychain-access-groups`, `aps-environment`, and any
/// unknown key) MUST return `false` so they remain strictly required to be covered by the
/// provisioning profile. All forbidden entitlements remain unconditionally rejected by
/// `policy_config::validate_entitlements`.
pub(super) fn is_unprovisioned_macos_entitlement(key: &str) -> bool {
    matches!(
        key,
        "com.apple.security.app-sandbox"
            | "com.apple.security.network.client"
            | "com.apple.security.network.server"
            | "com.apple.security.files.user-selected.read-only"
            | "com.apple.security.files.user-selected.read-write"
            | "com.apple.security.files.downloads.read-only"
            | "com.apple.security.files.downloads.read-write"
            | "com.apple.security.files.bookmarks.app-scope"
            | "com.apple.security.files.bookmarks.document-scope"
            | "com.apple.security.assets.pictures.read-only"
            | "com.apple.security.assets.pictures.read-write"
            | "com.apple.security.assets.music.read-only"
            | "com.apple.security.assets.music.read-write"
            | "com.apple.security.assets.movies.read-only"
            | "com.apple.security.assets.movies.read-write"
            | "com.apple.security.device.audio-input"
            | "com.apple.security.device.camera"
            | "com.apple.security.device.bluetooth"
            | "com.apple.security.device.usb"
            | "com.apple.security.device.print"
            | "com.apple.security.print"
            | "com.apple.security.personal-information.addressbook"
            | "com.apple.security.personal-information.calendars"
            | "com.apple.security.personal-information.location"
            | "com.apple.security.personal-information.photos-library"
            | "com.apple.security.cs.allow-jit"
    )
}

/// Checks whether `pattern` (supporting a non-empty prefix with trailing `*` wildcard as in Apple
/// provisioning profile `application-identifier` / `keychain-access-groups`) covers `value`.
///
/// Bare `"*"` is explicitly refused so wildcard-only patterns can never match arbitrary strings or
/// foreign Team IDs.
fn profile_string_covers(pattern: &str, value: &str) -> bool {
    if pattern == value {
        return true;
    }
    pattern
        .strip_suffix('*')
        .is_some_and(|prefix| !prefix.is_empty() && value.starts_with(prefix))
}

/// Verifies a CMS-decoded provisioning profile matches the pinned UUID, Team ID, and covers
/// every restricted/provisioned entitlement declared in local policy.
pub(super) fn verify_provision_profile_cms(
    cms_xml: &str,
    profile: &ProvisionProfilePolicy,
    team_id: &str,
    declared_entitlements: &BTreeMap<String, EntitlementValue>,
) -> Result<(), ActionError> {
    let decoded = parse_provision_profile_plist(cms_xml)?;
    if !decoded.uuid.eq_ignore_ascii_case(&profile.uuid) {
        return Err(ActionError::coded(
            error_code::POLICY_VIOLATION,
            "provision profile UUID does not match pinned policy UUID",
        ));
    }
    if !decoded.team_identifiers.iter().any(|t| t == team_id) {
        return Err(ActionError::coded(
            error_code::POLICY_VIOLATION,
            "provision profile TeamIdentifier does not contain configured signing team_id",
        ));
    }
    for (key, want) in declared_entitlements {
        if is_unprovisioned_macos_entitlement(key) {
            continue;
        }
        let Some(granted) = decoded.entitlements.get(key) else {
            return Err(ActionError::coded(
                error_code::POLICY_VIOLATION,
                format!(
                    "provision profile Entitlements does not cover declared key {}",
                    bounded_label(key, 64)
                ),
            ));
        };
        let covered = match (granted, want) {
            (EntitlementValue::Bool(g), EntitlementValue::Bool(w)) => g == w,
            (EntitlementValue::String(g), EntitlementValue::String(w)) => {
                profile_string_covers(g, w)
            }
            (EntitlementValue::Array(gs), EntitlementValue::Array(ws)) => ws
                .iter()
                .all(|w| gs.iter().any(|g| profile_string_covers(g, w))),
            (EntitlementValue::Array(gs), EntitlementValue::String(w)) => {
                gs.iter().any(|g| profile_string_covers(g, w))
            }
            _ => false,
        };
        if !covered {
            return Err(ActionError::coded(
                error_code::POLICY_VIOLATION,
                format!(
                    "provision profile Entitlements value does not cover declared key {}",
                    bounded_label(key, 64)
                ),
            ));
        }
    }
    Ok(())
}

/// Validates a LaunchAgent template XML plist against a generic [`LaunchAgentTemplatePolicy`],
/// enforcing strict `Program == None` / `BundleProgram == None`, duplicate-key rejection, and
/// raw-string + `/probe` double-parse validation so XML entities cannot smuggle placeholders.
pub(super) fn validate_launch_agent_template_xml(
    policy: &LaunchAgentTemplatePolicy,
    xml: &[u8],
) -> bool {
    if xml.len() as u64 > MAX_LAUNCH_AGENT_PLIST_BYTES {
        return false;
    }
    let Ok(xml_str) = std::str::from_utf8(xml) else {
        return false;
    };
    // Reject duplicate keys across all dicts before deserializing.
    if parse_top_level_plist_values(xml_str).is_err() {
        return false;
    }
    proto_validate_launch_agent_template_xml(
        xml,
        &policy.label,
        &policy.placeholder,
        &policy.suffix,
        &policy.trailing_args,
    )
}

/// Resolves the input archive's top-level `.app` directory name against `identity.bundle_names`.
fn resolve_policy_input_bundle_root<'a>(
    scratch: &SigningScratch,
    in_zip_name: &str,
    identity: &'a BundleIdentityPolicy,
) -> Result<&'a str, ActionError> {
    let (file, _st) = scratch.open_in_file(in_zip_name).map_err(|_| {
        ActionError::coded(error_code::ARCHIVE_INVALID, "failed to open zip archive")
    })?;
    let config = zip::read::Config {
        archive_offset: zip::read::ArchiveOffset::Known(0),
    };
    let archive = zip::read::ZipArchive::with_config(config, file).map_err(|_| {
        ActionError::coded(error_code::ARCHIVE_INVALID, "not a valid plain zip archive")
    })?;
    let first_name = archive
        .file_names()
        .next()
        .and_then(Result::ok)
        .map(std::borrow::Cow::into_owned)
        .unwrap_or_default();
    let first_root = first_name.split('/').next().unwrap_or_default();
    Ok(identity
        .bundle_names
        .iter()
        .map(String::as_str)
        .find(|name| *name == first_root)
        .unwrap_or_else(|| identity.primary_bundle_name()))
}

/// Validates extracted bundle contents against a policy-driven [`SigningBundlePolicy`].
#[allow(clippy::too_many_arguments)]
pub(super) fn validate_policy_bundle(
    inventory: &BTreeMap<String, TreeEntry>,
    bundle_policy: &SigningBundlePolicy,
    identity: &BundleIdentityPolicy,
    helpers: &[&SigningHelperPolicy],
    release_version: &str,
    source_commit: &str,
    signed_cef_runtime: Option<&SignedCefRuntimeBinding>,
    info_plist_xml: &str,
    bundle_root: &str,
    allow_code_signature: bool,
) -> Result<(), ActionError> {
    if !identity.bundle_names.iter().any(|n| n == bundle_root) {
        return Err(ActionError::coded(
            error_code::POLICY_VIOLATION,
            format!(
                "{}: top-level bundle directory is not an approved name for this bundle",
                bounded_label(bundle_root, 96)
            ),
        ));
    }

    let plist = parse_top_level_plist_values(info_plist_xml)?;
    let check_plist = |key: &str, want: &str| -> Result<(), ActionError> {
        match plist.strings.get(key).map(String::as_str) {
            Some(actual) if actual == want => Ok(()),
            Some(_) => Err(ActionError::coded(
                error_code::POLICY_VIOLATION,
                format!("Info.plist {key} does not match expected policy value"),
            )),
            None => Err(ActionError::coded(
                error_code::POLICY_VIOLATION,
                format!("Info.plist is missing required key {key}"),
            )),
        }
    };

    check_plist("CFBundleIdentifier", &identity.bundle_id)?;
    check_plist("CFBundleExecutable", &identity.executable)?;
    check_plist("CFBundlePackageType", "APPL")?;
    check_plist("CFBundleShortVersionString", release_version)?;

    if let Some(commit_key) = &bundle_policy.commit_plist_key
        && (!bundle_policy.commit_plist_optional || plist.all_keys.contains(commit_key))
    {
        check_plist(commit_key, source_commit)?;
    }

    if bundle_root == identity.primary_bundle_name()
        && let Some(display_name) = &identity.display_name
    {
        check_plist("CFBundleName", display_name)?;
        check_plist("CFBundleDisplayName", display_name)?;
    }

    if let Some(icon_name) = &bundle_policy.icon_name {
        match plist.strings.get("CFBundleIconFile").map(String::as_str) {
            Some(actual)
                if actual.strip_suffix(".icns").unwrap_or(actual) == icon_name.as_str() => {}
            Some(_) => {
                return Err(ActionError::coded(
                    error_code::POLICY_VIOLATION,
                    "Info.plist CFBundleIconFile does not match expected policy value",
                ));
            }
            None => {
                return Err(ActionError::coded(
                    error_code::POLICY_VIOLATION,
                    "Info.plist is missing required key CFBundleIconFile",
                ));
            }
        }
        let icon_rel = format!("Contents/Resources/{icon_name}.icns");
        match inventory.get(&icon_rel) {
            Some(TreeEntry {
                kind: EntryKind::File { size, .. },
                ..
            }) if *size > 0 => {}
            _ => {
                return Err(ActionError::coded(
                    error_code::POLICY_VIOLATION,
                    format!("{icon_rel}: required app icon is missing or empty in bundle"),
                ));
            }
        }
    }

    let is_extra_allowed = |key: &str| {
        bundle_policy.commit_plist_key.as_deref() == Some(key)
            || bundle_policy
                .extra_allowed_plist_keys
                .iter()
                .any(|k| k == key)
    };
    match (bundle_policy.requires_cef_runtime, signed_cef_runtime) {
        (true, Some(cef)) => {
            cef.validate()
                .map_err(|err| ActionError::coded(error_code::POLICY_VIOLATION, err))?;
            let cef_keys = CONN_MAC_CEF_PLIST_KEYS;
            for key in &plist.all_keys {
                let lower = key.to_ascii_lowercase();
                let approved = is_extra_allowed(key)
                    || key == cef_keys.version
                    || key == cef_keys.archive_sha256
                    || key == cef_keys.archive_bytes;
                if !approved
                    && (lower.starts_with("orbit")
                        || lower.contains("cef")
                        || lower.contains("chromium")
                        || lower.contains("bootstrap"))
                {
                    return Err(ActionError::coded(
                        error_code::POLICY_VIOLATION,
                        format!(
                            "Info.plist contains unexpected key {}",
                            bounded_label(key, 64)
                        ),
                    ));
                }
            }
            check_plist(cef_keys.version, &cef.cef_version)?;
            if cef.signed_release_url().is_none() {
                return Err(ActionError::coded(
                    error_code::POLICY_VIOLATION,
                    "Info.plist CEF version/platform has no static official GitHub release URL",
                ));
            }
            check_plist(cef_keys.archive_sha256, cef.archive_sha256.as_str())?;
            let Some(&archive_bytes) = plist.integers.get(cef_keys.archive_bytes) else {
                return Err(ActionError::coded(
                    error_code::POLICY_VIOLATION,
                    format!(
                        "Info.plist is missing required integer key {}",
                        cef_keys.archive_bytes
                    ),
                ));
            };
            let expected_bytes = i64::try_from(cef.archive_bytes).map_err(|_| {
                ActionError::coded(
                    error_code::POLICY_VIOLATION,
                    "signed_cef_runtime archive_bytes exceeds plist integer range",
                )
            })?;
            if archive_bytes != expected_bytes {
                return Err(ActionError::coded(
                    error_code::POLICY_VIOLATION,
                    format!(
                        "Info.plist {} integer {archive_bytes} does not match approved {expected_bytes}",
                        cef_keys.archive_bytes
                    ),
                ));
            }
        }
        (true, None) => {
            return Err(ActionError::coded(
                error_code::POLICY_VIOLATION,
                "signed_cef_runtime binding is required for this bundle",
            ));
        }
        (false, Some(_)) => {
            return Err(ActionError::coded(
                error_code::POLICY_VIOLATION,
                "signed_cef_runtime binding is not permitted for this bundle",
            ));
        }
        (false, None) => {
            for key in &plist.all_keys {
                if is_extra_allowed(key) {
                    continue;
                }
                let lower = key.to_ascii_lowercase();
                if lower.starts_with("orbit")
                    || lower.contains("cef")
                    || lower.contains("chromium")
                    || lower.contains("bootstrap")
                {
                    return Err(ActionError::coded(
                        error_code::POLICY_VIOLATION,
                        format!(
                            "Info.plist contains disallowed key {}",
                            bounded_label(key, 64)
                        ),
                    ));
                }
            }
        }
    }

    // Refuse pre-existing embedded provisioning profiles in unsigned input archives:
    // provisioning profiles MUST be installed strictly from root-owned local disk.
    if !allow_code_signature {
        let mut forbidden_profile_dests: Vec<&str> = Vec::new();
        if let Some(prof) = &bundle_policy.provision_profile {
            forbidden_profile_dests.push(prof.bundle_rel_dest.as_str());
        }
        for helper in helpers {
            if let Some(prof) = &helper.provision_profile {
                forbidden_profile_dests.push(prof.bundle_rel_dest.as_str());
            }
        }
        for dest in forbidden_profile_dests {
            if inventory.keys().any(|rel| rel.eq_ignore_ascii_case(dest)) {
                return Err(ActionError::coded(
                    error_code::POLICY_VIOLATION,
                    format!(
                        "{dest}: unsigned input must not carry an embedded provisioning profile"
                    ),
                ));
            }
        }
        for rel in inventory.keys() {
            let lower = rel.to_ascii_lowercase();
            if lower.ends_with(".provisionprofile") || lower.ends_with(".mobileprovision") {
                return Err(ActionError::coded(
                    error_code::POLICY_VIOLATION,
                    format!(
                        "{}: unsigned input must not carry an embedded provisioning profile",
                        bounded_label(rel, 96)
                    ),
                ));
            }
        }
    }

    let main_exec_rel = identity.main_executable_path();
    let mut allowed_executables: BTreeMap<&str, HelperKind> = BTreeMap::new();
    allowed_executables.insert(main_exec_rel.as_str(), HelperKind::Macho);
    let mut allowed_nested_bundles: BTreeSet<&str> = BTreeSet::new();
    let mut appex_resources_prefixes: Vec<String> = Vec::new();
    for helper in helpers {
        allowed_executables.insert(helper.executable_rel_path.as_str(), helper.kind);
        if let Some(bp) = &helper.bundle_path {
            allowed_nested_bundles.insert(bp.as_str());
            if helper.kind == HelperKind::Appex {
                appex_resources_prefixes.push(format!("{bp}/Contents/Resources/"));
            }
        }
    }
    let allowed_resource_bundles: BTreeSet<&str> = bundle_policy
        .allowed_resource_bundles
        .iter()
        .map(String::as_str)
        .collect();
    let allowed_resource_bundles_lower: Vec<String> = bundle_policy
        .allowed_resource_bundles
        .iter()
        .map(|rb| rb.to_ascii_lowercase())
        .collect();
    let allowed_safari_js: BTreeSet<&str> = bundle_policy
        .allowed_safari_js
        .iter()
        .map(String::as_str)
        .collect();

    for (rel, entry) in inventory {
        if !allow_code_signature
            && rel
                .split('/')
                .any(|seg| seg.eq_ignore_ascii_case("_CodeSignature"))
        {
            return Err(ActionError::coded(
                error_code::POLICY_VIOLATION,
                "pre-existing signature metadata is not allowed in unsigned input",
            ));
        }

        let rel_lower = rel.to_ascii_lowercase();
        let inside_resource_bundle = allowed_resource_bundles_lower.iter().any(|rb_lower| {
            rel_lower == *rb_lower
                || rel_lower
                    .strip_prefix(rb_lower.as_str())
                    .is_some_and(|rest| rest.starts_with('/'))
        });

        match &entry.kind {
            EntryKind::Dir => {
                let last = rel.rsplit('/').next().unwrap_or(rel);
                let is_bundle_dir = last.to_ascii_lowercase().ends_with(".bundle");
                if is_bundle_dir {
                    if !allowed_resource_bundles.contains(rel.as_str()) {
                        return Err(ActionError::coded(
                            error_code::POLICY_VIOLATION,
                            format!(
                                "{}: resource bundle directory is not declared in allowed_resource_bundles",
                                bounded_label(rel, 96)
                            ),
                        ));
                    }
                } else if !allowed_nested_bundles.contains(rel.as_str())
                    && is_disallowed_nested_bundle_dir(rel)
                {
                    return Err(ActionError::coded(
                        error_code::POLICY_VIOLATION,
                        format!(
                            "{}: nested code bundle outside policy",
                            bounded_label(rel, 96)
                        ),
                    ));
                }
            }
            EntryKind::Symlink { .. } => {
                if inside_resource_bundle {
                    return Err(ActionError::coded(
                        error_code::POLICY_VIOLATION,
                        format!(
                            "{}: symlinks are not permitted inside resource bundles",
                            bounded_label(rel, 96)
                        ),
                    ));
                }
            }
            EntryKind::File {
                is_macho,
                is_arm64_macho: is_arm64,
                ..
            } => {
                let is_exec_mode = (entry.mode & 0o111) != 0;
                let lower = rel.to_ascii_lowercase();
                let is_shared_lib = lower.ends_with(".dylib") || lower.ends_with(".so");

                if inside_resource_bundle && (*is_macho || is_exec_mode || is_shared_lib) {
                    return Err(ActionError::coded(
                        error_code::POLICY_VIOLATION,
                        format!(
                            "{}: Mach-O or executable file is forbidden inside allowed_resource_bundles",
                            bounded_label(rel, 96)
                        ),
                    ));
                }

                if lower.ends_with(".js") {
                    let allowed_js = appex_resources_prefixes.iter().any(|prefix| {
                        rel.strip_prefix(prefix.as_str()).is_some_and(|rest| {
                            !rest.contains('/') && allowed_safari_js.contains(rest)
                        })
                    });
                    if !allowed_js {
                        return Err(ActionError::coded(
                            error_code::POLICY_VIOLATION,
                            format!(
                                "{}: JavaScript file is outside allowed_safari_js policy",
                                bounded_label(rel, 96)
                            ),
                        ));
                    }
                }

                if let Some(&kind) = allowed_executables.get(rel.as_str()) {
                    if !*is_arm64 {
                        return Err(ActionError::coded(
                            error_code::POLICY_VIOLATION,
                            format!("{rel}: approved executable is not a thin arm64 Mach-O binary"),
                        ));
                    }
                    let perm = entry.mode & 0o777;
                    let mode_ok = match kind {
                        HelperKind::Dylib => matches!(perm, 0o644 | 0o755),
                        HelperKind::NestedApp | HelperKind::Appex | HelperKind::Macho => {
                            perm == 0o755
                        }
                    };
                    if !mode_ok {
                        return Err(ActionError::coded(
                            error_code::POLICY_VIOLATION,
                            format!("{rel}: approved executable has disallowed mode 0o{perm:o}"),
                        ));
                    }
                } else if *is_macho || is_exec_mode || is_shared_lib {
                    return Err(ActionError::coded(
                        error_code::POLICY_VIOLATION,
                        format!(
                            "{}: unexpected executable or native binary outside signing policy",
                            bounded_label(rel, 96)
                        ),
                    ));
                }
            }
        }
    }

    for &required in allowed_executables.keys() {
        match inventory.get(required) {
            Some(TreeEntry {
                kind: EntryKind::File { .. },
                ..
            }) => {}
            _ => {
                return Err(ActionError::coded(
                    error_code::POLICY_VIOLATION,
                    format!("{required}: required approved executable is missing from bundle"),
                ));
            }
        }
    }

    if !allow_code_signature {
        let active_helper_map: BTreeMap<&str, &SigningHelperPolicy> =
            helpers.iter().map(|h| (h.id.as_str(), *h)).collect();
        for [first_id, second_id] in &bundle_policy.identical_presign_pairs {
            let (Some(first), Some(second)) = (
                active_helper_map.get(first_id.as_str()),
                active_helper_map.get(second_id.as_str()),
            ) else {
                continue;
            };
            let first_rel = first.executable_rel_path.as_str();
            let second_rel = second.executable_rel_path.as_str();
            match (inventory.get(first_rel), inventory.get(second_rel)) {
                (
                    Some(TreeEntry {
                        kind:
                            EntryKind::File {
                                size: first_size,
                                sha256: first_sha,
                                ..
                            },
                        ..
                    }),
                    Some(TreeEntry {
                        kind:
                            EntryKind::File {
                                size: second_size,
                                sha256: second_sha,
                                ..
                            },
                        ..
                    }),
                ) if first_size == second_size && first_sha == second_sha => {}
                _ => {
                    return Err(ActionError::coded(
                        error_code::POLICY_VIOLATION,
                        format!("{first_rel} and {second_rel} must have identical pre-sign bytes"),
                    ));
                }
            }
        }
    }

    Ok(())
}

fn verify_policy_signed_tree_diff(
    baseline: &BTreeMap<String, TreeEntry>,
    signed: &BTreeMap<String, TreeEntry>,
    identity: &BundleIdentityPolicy,
    helpers: &[&SigningHelperPolicy],
    installed_profiles: &BTreeMap<String, String>,
) -> Result<(), ActionError> {
    let main_exec_rel = identity.main_executable_path();
    let mut allowed_executables: BTreeSet<&str> = BTreeSet::new();
    allowed_executables.insert(main_exec_rel.as_str());
    for helper in helpers {
        allowed_executables.insert(helper.executable_rel_path.as_str());
    }

    for (rel, before) in baseline {
        let Some(after) = signed.get(rel) else {
            return Err(ActionError::coded(
                error_code::VERIFY_FAILED,
                format!("{rel}: missing from re-extracted signed bundle"),
            ));
        };
        if after.mode != before.mode {
            return Err(ActionError::coded(
                error_code::VERIFY_FAILED,
                format!(
                    "{rel}: mode changed from 0o{:o} to 0o{:o}",
                    before.mode, after.mode
                ),
            ));
        }
        match (&before.kind, &after.kind) {
            (EntryKind::Dir, EntryKind::Dir) => {}
            (EntryKind::Symlink { target: a }, EntryKind::Symlink { target: b }) if a == b => {}
            (
                EntryKind::File {
                    sha256: before_sha, ..
                },
                EntryKind::File {
                    sha256: after_sha,
                    is_arm64_macho,
                    ..
                },
            ) => {
                if allowed_executables.contains(rel.as_str()) {
                    if !*is_arm64_macho {
                        return Err(ActionError::coded(
                            error_code::VERIFY_FAILED,
                            format!("{rel}: signed executable is no longer a valid arm64 Mach-O"),
                        ));
                    }
                } else if before_sha != after_sha {
                    return Err(ActionError::coded(
                        error_code::VERIFY_FAILED,
                        format!("{rel}: non-executable file changed during signing"),
                    ));
                }
            }
            _ => {
                return Err(ActionError::coded(
                    error_code::VERIFY_FAILED,
                    format!("{rel}: file type or symlink target changed during signing"),
                ));
            }
        }
    }

    let mut allowed_sig_dirs: Vec<String> = vec!["Contents/_CodeSignature".to_owned()];
    for helper in helpers {
        if let Some(bp) = &helper.bundle_path {
            allowed_sig_dirs.push(format!("{bp}/Contents/_CodeSignature"));
        }
    }

    for (rel, after) in signed {
        if baseline.contains_key(rel) {
            continue;
        }
        if let Some(expected_sha) = installed_profiles.get(rel) {
            match &after.kind {
                EntryKind::File { sha256, .. } if sha256 == expected_sha => continue,
                _ => {
                    return Err(ActionError::coded(
                        error_code::VERIFY_FAILED,
                        format!("{rel}: installed provisioning profile digest mismatch"),
                    ));
                }
            }
        }
        let under_sig_dir = allowed_sig_dirs.iter().any(|dir| {
            rel == dir
                || rel
                    .strip_prefix(dir.as_str())
                    .is_some_and(|rest| rest.starts_with('/'))
        });
        if !under_sig_dir {
            return Err(ActionError::coded(
                error_code::VERIFY_FAILED,
                format!("{rel}: unexpected file added outside Contents/_CodeSignature"),
            ));
        }
    }

    for (rel, expected_sha) in installed_profiles {
        match signed.get(rel) {
            Some(TreeEntry {
                kind: EntryKind::File { sha256, .. },
                ..
            }) if sha256 == expected_sha => {}
            _ => {
                return Err(ActionError::coded(
                    error_code::VERIFY_FAILED,
                    format!("{rel}: required installed provisioning profile missing or modified"),
                ));
            }
        }
    }

    for sig_dir in &allowed_sig_dirs {
        let code_resources = format!("{sig_dir}/CodeResources");
        match signed.get(&code_resources) {
            Some(TreeEntry {
                kind: EntryKind::File { size, .. },
                ..
            }) if *size > 0 => {}
            _ => {
                return Err(ActionError::coded(
                    error_code::VERIFY_FAILED,
                    format!("{code_resources} missing or empty in signed bundle"),
                ));
            }
        }
    }
    Ok(())
}

fn verify_policy_signed_target(
    tools: ToolContext<'_>,
    target: &Path,
    expected_identifier: &str,
    expected_team_id: &str,
    expected_requirement: &str,
    expected_entitlements: &BTreeMap<String, EntitlementValue>,
    deep: bool,
) -> Result<(), ActionError> {
    let target_str = path_str(target, error_code::VERIFY_FAILED)?;
    let test_req = format!("={expected_requirement}");
    let mut verify_args = vec!["--verify", "--strict"];
    if deep {
        verify_args.push("--deep");
    }
    verify_args.extend(["--verbose=2", "--test-requirement", &test_req, target_str]);
    tools.run(
        CODESIGN_PATH,
        &verify_args,
        SIGN_TOOL_TIMEOUT,
        error_code::VERIFY_FAILED,
        &format!("codesign verify {expected_identifier}"),
    )?;

    let details_out = tools.run(
        CODESIGN_PATH,
        &["-dvv", target_str],
        QUICK_TOOL_TIMEOUT,
        error_code::VERIFY_FAILED,
        &format!("codesign details {expected_identifier}"),
    )?;
    let combined_details = format!("{}\n{}", details_out.stdout, details_out.stderr);
    verify_signature_details(&combined_details, expected_identifier, expected_team_id)?;

    let req_out = tools.run(
        CODESIGN_PATH,
        &["-d", "-r-", target_str],
        QUICK_TOOL_TIMEOUT,
        error_code::VERIFY_FAILED,
        &format!("codesign requirements {expected_identifier}"),
    )?;
    let combined_req = format!("{}\n{}", req_out.stdout, req_out.stderr);
    verify_designated_requirement(&combined_req, expected_requirement)?;

    let ent_out = tools.run(
        CODESIGN_PATH,
        &["-d", "--entitlements", "-", "--xml", target_str],
        QUICK_TOOL_TIMEOUT,
        error_code::VERIFY_FAILED,
        &format!("codesign entitlements {expected_identifier}"),
    )?;
    verify_entitlements_map(&ent_out.stdout, expected_entitlements)?;
    Ok(())
}

/// Reads a sealed `Info.plist` from `in/` and converts it to canonical XML via `plutil -convert
/// xml1`, rejecting duplicate `<key>` entries in raw non-binary (`!bplist00`) XML *before*
/// `plutil` runs (because `plutil` parses via `CFDictionary` and silently deduplicates keys).
fn read_and_convert_info_plist(
    scratch: &SigningScratch,
    tools: &ToolContext<'_>,
    in_name: &str,
    err_code: &'static str,
    step: &'static str,
) -> Result<String, ActionError> {
    let raw = scratch
        .read_in_file(in_name, MAX_INFO_PLIST_BYTES)
        .map_err(|_| ActionError::coded(err_code, "failed to read staged Info.plist"))?;
    if !raw.starts_with(b"bplist00") {
        let raw_xml = std::str::from_utf8(&raw)
            .map_err(|_| ActionError::coded(err_code, "Info.plist is not valid UTF-8 XML"))?;
        parse_top_level_plist_values(raw_xml).map_err(|err| err.with_code(err_code))?;
    }
    let path = scratch.in_file_path(in_name);
    let path_s = path_str(&path, err_code)?;
    let out = tools.run(
        PLUTIL_PATH,
        &["-convert", "xml1", "-o", "-", path_s],
        QUICK_TOOL_TIMEOUT,
        err_code,
        step,
    )?;
    Ok(out.stdout)
}

fn load_and_validate_policy_helper_plists(
    scratch: &SigningScratch,
    tools: &ToolContext<'_>,
    inventory: &BTreeMap<String, TreeEntry>,
    targets: &[(&SigningHelperPolicy, String, String)],
    outer_bundle_id: &str,
    release_version: &str,
    err_code: &'static str,
) -> Result<(), ActionError> {
    for (helper, plist_rel, in_name) in targets {
        if !matches!(
            inventory.get(plist_rel.as_str()),
            Some(TreeEntry {
                kind: EntryKind::File { size, .. },
                ..
            }) if *size > 0
        ) {
            return Err(ActionError::coded(
                err_code,
                format!("{plist_rel}: required nested helper Info.plist is missing"),
            ));
        }
        let xml = read_and_convert_info_plist(
            scratch,
            tools,
            in_name,
            err_code,
            "plutil convert helper Info.plist",
        )?;
        let parsed = parse_top_level_plist_values(&xml).map_err(|err| err.with_code(err_code))?;
        let exec_name = helper
            .executable_rel_path
            .rsplit('/')
            .next()
            .unwrap_or_default();
        let helper_id = helper.identifier_for(outer_bundle_id).ok_or_else(|| {
            ActionError::coded(
                err_code,
                format!("helper {:?} missing signing identifier", helper.id),
            )
        })?;
        let expected_pkg_type = match helper.kind {
            HelperKind::NestedApp => "APPL",
            HelperKind::Appex => "XPC!",
            HelperKind::Macho | HelperKind::Dylib => continue,
        };
        let mut required = vec![
            ("CFBundleIdentifier", helper_id),
            ("CFBundleExecutable", exec_name),
            ("CFBundlePackageType", expected_pkg_type),
        ];
        if helper.launch_agent.is_some() {
            required.push(("CFBundleShortVersionString", release_version));
        }
        for (key, want) in required {
            if parsed.strings.get(key).map(String::as_str) != Some(want) {
                return Err(ActionError::coded(
                    err_code,
                    format!("{plist_rel} {key} does not match expected policy value"),
                ));
            }
        }
        if helper.kind == HelperKind::Appex && parsed.ns_extension_point != helper.extension_point {
            return Err(ActionError::coded(
                err_code,
                format!("{plist_rel} NSExtension.NSExtensionPointIdentifier does not match policy"),
            ));
        }
    }
    Ok(())
}

fn expected_macho_filetype_for_helper(kind: HelperKind) -> ExpectedMachoFileType {
    match kind {
        HelperKind::Dylib => ExpectedMachoFileType::Dylib,
        HelperKind::NestedApp | HelperKind::Appex | HelperKind::Macho => {
            ExpectedMachoFileType::Execute
        }
    }
}

/// Verifies each captured Mach-O header under `in/` matches its expected thin arm64 filetype
/// (`MH_EXECUTE` vs `MH_DYLIB`) fail-closed before signing begins.
fn verify_captured_macho_headers(
    scratch: &SigningScratch,
    targets: &[(String, ExpectedMachoFileType)],
    in_names: &[String],
    err_code: &'static str,
) -> Result<(), ActionError> {
    for ((rel, expected_type), in_name) in targets.iter().zip(in_names) {
        let (mut file, _) = scratch.open_in_file(in_name).map_err(|_| {
            ActionError::coded(
                err_code,
                format!("{rel}: failed to read captured Mach-O header"),
            )
        })?;
        let mut header = [0u8; 32];
        if file.read_exact(&mut header).is_err()
            || !is_arm64_macho_filetype(&header, *expected_type)
        {
            return Err(ActionError::coded(
                err_code,
                format!(
                    "{rel}: approved binary is not a thin arm64 {} Mach-O",
                    expected_type.label()
                ),
            ));
        }
    }
    Ok(())
}

/// Executes a policy-driven `.app` signing order defined in `apple-signing.toml`.
#[allow(clippy::too_many_arguments)]
pub(super) fn run_policy_app_sign_body(
    order: AppSignOrder,
    bundle_policy: &SigningBundlePolicy,
    objects: &dyn ObjectChannel,
    scratch: &SigningScratch,
    tools: ToolContext<'_>,
    identity: &SigningIdentity,
    policy: &AppleSigningPolicy,
    host: &HostState,
    controls: &RunControls,
) -> Result<Value, ActionError> {
    let team_id = policy.identity.team_id.as_str();
    let Some(bundle_identity) = bundle_policy.identity_for_bundle_id(&order.expected_bundle_id)
    else {
        return Err(ActionError::coded(
            error_code::POLICY_VIOLATION,
            format!(
                "expected_bundle_id {:?} is not approved for signing target {:?}",
                order.expected_bundle_id, bundle_policy.id
            ),
        ));
    };

    let requested_helper_ids: Vec<&str> =
        order.helpers.iter().map(SignHelperTarget::as_str).collect();
    let ordered_helpers = bundle_policy
        .resolve_helper_layout(&requested_helper_ids)
        .map_err(|err| ActionError::coded(error_code::POLICY_VIOLATION, err))?;

    if bundle_policy.requires_cef_runtime {
        chromium::verify_physical_signing_host(tools)?;
    }

    // Load & verify all pinned local provisioning profiles before touching the archive.
    // Each entry stores `(policy, staged_in_name, sha256_digest)` so installation always copies
    // the exact sealed `in/profile-*` file staged here.
    let mut verified_profiles: Vec<(&ProvisionProfilePolicy, String, String)> = Vec::new();
    let profile_specs: Vec<(
        &ProvisionProfilePolicy,
        &BTreeMap<String, EntitlementValue>,
        String,
    )> = bundle_policy
        .provision_profile
        .iter()
        .map(|p| (p, &bundle_policy.entitlements, "profile-outer".to_owned()))
        .chain(ordered_helpers.iter().enumerate().filter_map(|(idx, h)| {
            h.provision_profile
                .as_ref()
                .map(|p| (p, &h.entitlements, format!("profile-helper-{idx}")))
        }))
        .collect();

    if !profile_specs.is_empty() {
        let state_dir = host.state_dir.as_deref().ok_or_else(|| {
            ActionError::coded(
                error_code::HOST_REFUSED,
                "provisioning profiles require a resolved agent state_dir",
            )
        })?;
        let enforce_root = host.enforce_root_profiles();
        for (prof, declared_ents, in_name) in profile_specs {
            let bytes =
                policy_config::read_verified_provision_profile(state_dir, prof, enforce_root)
                    .map_err(|err| ActionError::coded(error_code::POLICY_VIOLATION, err))?;
            let mut file = scratch
                .create_in_file(&in_name)
                .map_err(|err| ActionError::coded(error_code::SIGN_FAILED, err))?;
            file.write_all(&bytes).map_err(|_| {
                ActionError::coded(
                    error_code::SIGN_FAILED,
                    "failed to stage immutable provisioning profile",
                )
            })?;
            scratch
                .seal_in_file_fd(&file)
                .map_err(|err| ActionError::coded(error_code::SIGN_FAILED, err))?;
            let staged_path = scratch.in_file_path(&in_name);
            let staged_str = path_str(&staged_path, error_code::POLICY_VIOLATION)?;
            let cms_out = tools.run(
                SECURITY_PATH,
                &["cms", "-D", "-i", staged_str],
                QUICK_TOOL_TIMEOUT,
                error_code::POLICY_VIOLATION,
                "security cms decode provision profile",
            )?;
            verify_provision_profile_cms(&cms_out.stdout, prof, team_id, declared_ents)?;
            let digest = hex_digest(&Sha256::digest(&bytes));
            verified_profiles.push((prof, in_name, digest));
        }
    }

    // Download & seal unsigned input ZIP.
    check_not_fenced(controls)?;
    let (downloaded_bytes, downloaded_sha) = objects
        .download(
            order.input.object.as_str(),
            &scratch.in_zip,
            &expected_input(&order.input),
        )
        .map_err(|err| ActionError::coded(error_code::INPUT_UNAVAILABLE, err))?;
    if downloaded_bytes != order.input.bytes || downloaded_sha != order.input.sha256.as_str() {
        return Err(ActionError::coded(
            error_code::INPUT_MISMATCH,
            format!(
                "input archive digest/size mismatch (got {downloaded_bytes} bytes, expected {})",
                order.input.bytes
            ),
        ));
    }
    scratch
        .seal_in_file("input.zip")
        .map_err(|err| ActionError::coded(error_code::SIGN_FAILED, err))?;

    let symlinks = SymlinkPolicy {
        allowed_bundle_prefixes: ordered_helpers
            .iter()
            .filter(|h| h.allow_relative_resource_symlinks)
            .filter_map(|h| h.bundle_path.clone())
            .collect(),
    };

    let bundle_name = resolve_policy_input_bundle_root(scratch, "input.zip", bundle_identity)?;
    let main_exec_rel = bundle_identity.main_executable_path();
    let allowed_executables: Vec<(String, ExpectedMachoFileType)> =
        std::iter::once((main_exec_rel, ExpectedMachoFileType::Execute))
            .chain(ordered_helpers.iter().map(|h| {
                (
                    h.executable_rel_path.clone(),
                    expected_macho_filetype_for_helper(h.kind),
                )
            }))
            .collect();
    let baseline_exe_names: Vec<String> = (0..allowed_executables.len())
        .map(|idx| format!("baseline-exe-{idx}"))
        .collect();

    let helper_plist_targets: Vec<(&SigningHelperPolicy, String, String)> = ordered_helpers
        .iter()
        .enumerate()
        .filter_map(|(idx, &h)| {
            h.bundle_path.as_deref().map(|bp| {
                (
                    h,
                    format!("{bp}/Contents/Info.plist"),
                    format!("baseline-helper-plist-{idx}"),
                )
            })
        })
        .collect();

    let launch_agent_templates: Vec<(&LaunchAgentTemplatePolicy, String)> = bundle_policy
        .launch_agents
        .iter()
        .chain(
            ordered_helpers
                .iter()
                .filter_map(|h| h.launch_agent.as_ref()),
        )
        .enumerate()
        .map(|(idx, la)| (la, format!("baseline-launchd-{idx}.plist")))
        .collect();

    let mut baseline_captures: Vec<ZipCaptureTarget<'_>> = Vec::with_capacity(
        1 + allowed_executables.len() + helper_plist_targets.len() + launch_agent_templates.len(),
    );
    baseline_captures.push(ZipCaptureTarget {
        bundle_rel: "Contents/Info.plist",
        in_file_name: "baseline-Info.plist",
    });
    for ((rel, _), in_name) in allowed_executables.iter().zip(&baseline_exe_names) {
        baseline_captures.push(ZipCaptureTarget {
            bundle_rel: rel.as_str(),
            in_file_name: in_name.as_str(),
        });
    }
    for (_, rel, in_name) in &helper_plist_targets {
        baseline_captures.push(ZipCaptureTarget {
            bundle_rel: rel.as_str(),
            in_file_name: in_name.as_str(),
        });
    }
    for (la, in_name) in &launch_agent_templates {
        baseline_captures.push(ZipCaptureTarget {
            bundle_rel: la.resource_rel_path.as_str(),
            in_file_name: in_name.as_str(),
        });
    }

    let baseline = inspect_and_baseline_zip_with_symlinks(
        scratch,
        "input.zip",
        bundle_name,
        false,
        &baseline_captures,
        &symlinks,
    )?;

    for (la, in_name) in &launch_agent_templates {
        if !scratch
            .read_in_file(in_name, MAX_LAUNCH_AGENT_PLIST_BYTES)
            .is_ok_and(|bytes| validate_launch_agent_template_xml(la, &bytes))
        {
            return Err(ActionError::coded(
                error_code::POLICY_VIOLATION,
                format!(
                    "{}: invalid LaunchAgent template plist",
                    bounded_label(&la.resource_rel_path, 96)
                ),
            ));
        }
    }

    if !matches!(
        baseline.get("Contents/Info.plist"),
        Some(TreeEntry {
            kind: EntryKind::File { .. },
            ..
        })
    ) {
        return Err(ActionError::coded(
            error_code::POLICY_VIOLATION,
            "Contents/Info.plist is missing from bundle",
        ));
    }

    let baseline_plist_xml = read_and_convert_info_plist(
        scratch,
        &tools,
        "baseline-Info.plist",
        error_code::POLICY_VIOLATION,
        "plutil convert Info.plist",
    )?;
    validate_policy_bundle(
        &baseline,
        bundle_policy,
        bundle_identity,
        &ordered_helpers,
        &order.release_version,
        &order.source_commit,
        order.signed_cef_runtime.as_ref(),
        &baseline_plist_xml,
        bundle_name,
        false,
    )?;
    load_and_validate_policy_helper_plists(
        scratch,
        &tools,
        &baseline,
        &helper_plist_targets,
        &bundle_identity.bundle_id,
        &order.release_version,
        error_code::POLICY_VIOLATION,
    )?;
    verify_captured_macho_headers(
        scratch,
        &allowed_executables,
        &baseline_exe_names,
        error_code::POLICY_VIOLATION,
    )?;

    // Extract unsigned ZIP into primary_user work directory.
    let work_dir_str = path_str(&scratch.work_dir, error_code::ARCHIVE_INVALID)?;
    let out_dir_str = path_str(&scratch.out_dir, error_code::SIGN_FAILED)?;
    let verify_dir_str = path_str(&scratch.verify_dir, error_code::VERIFY_FAILED)?;
    let compare_dir_str = path_str(&scratch.compare_dir, error_code::VERIFY_FAILED)?;
    tools.run(
        MKDIR_PATH,
        &[
            "-m",
            "0700",
            work_dir_str,
            out_dir_str,
            verify_dir_str,
            compare_dir_str,
        ],
        QUICK_TOOL_TIMEOUT,
        error_code::SIGN_FAILED,
        "create user signing directories",
    )?;

    let in_zip_str = path_str(&scratch.in_zip, error_code::ARCHIVE_INVALID)?;
    tools.run(
        DITTO_PATH,
        &[
            "-x",
            "-k",
            "--norsrc",
            "--noextattr",
            "--noacl",
            in_zip_str,
            work_dir_str,
        ],
        ARCHIVE_TOOL_TIMEOUT,
        error_code::ARCHIVE_INVALID,
        "ditto extract input zip",
    )?;

    let app_dir = scratch.work_dir.join(bundle_name);

    // Install verified local provisioning profiles into the extracted bundle strictly as
    // primary_user using `cp` from our sealed root-owned `in/profile-*` files.
    let mut installed_profiles: BTreeMap<String, String> = BTreeMap::new();
    for (prof, in_name, digest) in &verified_profiles {
        let src_path = scratch.in_file_path(in_name);
        let dst_path = app_dir.join(&prof.bundle_rel_dest);
        let src_str = path_str(&src_path, error_code::SIGN_FAILED)?;
        let dst_str = path_str(&dst_path, error_code::SIGN_FAILED)?;
        tools.run(
            super::CP_PATH,
            &[src_str, dst_str],
            QUICK_TOOL_TIMEOUT,
            error_code::SIGN_FAILED,
            "install verified local provision profile",
        )?;
        tools.run(
            CHMOD_PATH,
            &["0644", dst_str],
            QUICK_TOOL_TIMEOUT,
            error_code::SIGN_FAILED,
            "chmod installed provision profile",
        )?;
        installed_profiles.insert(prof.bundle_rel_dest.clone(), digest.clone());
    }

    // Sign helpers inside-out in exact declared helper_layouts order.
    check_not_fenced(controls)?;
    for (idx, &helper) in ordered_helpers.iter().enumerate() {
        let helper_id = helper
            .identifier_for(&bundle_identity.bundle_id)
            .ok_or_else(|| {
                ActionError::coded(
                    error_code::POLICY_VIOLATION,
                    format!("helper {:?} missing signing identifier", helper.id),
                )
            })?;
        let helper_path = app_dir.join(helper.sign_target_rel_path());
        let helper_str = path_str(&helper_path, error_code::SIGN_FAILED)?;
        let req_arg = format!(
            "=designated => {}",
            designated_requirement_for(helper_id, team_id)
        );
        let ent_path = stage_and_lint_entitlements(
            scratch,
            tools,
            &helper.entitlements,
            &format!("entitlements-helper-{idx}.plist"),
        )?;
        let mut sign_args = vec![
            "--force",
            "--sign",
            &identity.sha1,
            "--options",
            "runtime",
            "--timestamp",
            "--identifier",
            helper_id,
            "--requirements",
            &req_arg,
        ];
        if let Some(path) = ent_path.as_deref() {
            sign_args.push("--entitlements");
            sign_args.push(path_str(path, error_code::SIGN_FAILED)?);
        }
        sign_args.push(helper_str);
        tools.run(
            CODESIGN_PATH,
            &sign_args,
            SIGN_TOOL_TIMEOUT,
            error_code::SIGN_FAILED,
            &format!("codesign helper {helper_id}"),
        )?;
    }

    // Sign outer bundle with synthesized local entitlements (if any).
    let app_str = path_str(&app_dir, error_code::SIGN_FAILED)?;
    let bundle_req = designated_requirement_for(&bundle_identity.bundle_id, team_id);
    let bundle_req_arg = format!("=designated => {bundle_req}");
    let outer_ent_path = stage_and_lint_entitlements(
        scratch,
        tools,
        &bundle_policy.entitlements,
        "entitlements-outer.plist",
    )?;
    let mut outer_args = vec![
        "--force",
        "--sign",
        &identity.sha1,
        "--options",
        "runtime",
        "--timestamp",
        "--identifier",
        &bundle_identity.bundle_id,
        "--requirements",
        &bundle_req_arg,
    ];
    if let Some(path) = outer_ent_path.as_deref() {
        outer_args.push("--entitlements");
        outer_args.push(path_str(path, error_code::SIGN_FAILED)?);
    }
    outer_args.push(app_str);
    tools.run(
        CODESIGN_PATH,
        &outer_args,
        SIGN_TOOL_TIMEOUT,
        error_code::SIGN_FAILED,
        &format!("codesign bundle {}", bundle_identity.bundle_id),
    )?;

    // Package signed bundle and seal into immutable `in/signed.zip`.
    let out_zip_str = path_str(&scratch.out_zip, error_code::SIGN_FAILED)?;
    tools.run(
        DITTO_PATH,
        &[
            "-c",
            "-k",
            "--keepParent",
            "--norsrc",
            "--noextattr",
            "--noacl",
            app_str,
            out_zip_str,
        ],
        ARCHIVE_TOOL_TIMEOUT,
        error_code::SIGN_FAILED,
        "ditto package signed zip",
    )?;

    let (final_bytes, final_sha) = scratch
        .seal_user_file_to_in(&["out", "signed.zip"], "signed.zip", MAX_ARCHIVE_BYTES)
        .map_err(|err| ActionError::coded(error_code::VERIFY_FAILED, err))?;

    // Inspect immutable `in/signed.zip`, verify policy, diff, and signature-normalized Mach-O bytes.
    let signed_exe_names: Vec<String> = (0..allowed_executables.len())
        .map(|idx| format!("signed-exe-{idx}"))
        .collect();
    let signed_helper_plist_targets: Vec<(&SigningHelperPolicy, String, String)> = ordered_helpers
        .iter()
        .enumerate()
        .filter_map(|(idx, &h)| {
            h.bundle_path.as_deref().map(|bp| {
                (
                    h,
                    format!("{bp}/Contents/Info.plist"),
                    format!("signed-helper-plist-{idx}"),
                )
            })
        })
        .collect();
    let mut signed_captures: Vec<ZipCaptureTarget<'_>> =
        Vec::with_capacity(1 + allowed_executables.len() + signed_helper_plist_targets.len());
    signed_captures.push(ZipCaptureTarget {
        bundle_rel: "Contents/Info.plist",
        in_file_name: "signed-Info.plist",
    });
    for ((rel, _), in_name) in allowed_executables.iter().zip(&signed_exe_names) {
        signed_captures.push(ZipCaptureTarget {
            bundle_rel: rel.as_str(),
            in_file_name: in_name.as_str(),
        });
    }
    for (_, rel, in_name) in &signed_helper_plist_targets {
        signed_captures.push(ZipCaptureTarget {
            bundle_rel: rel.as_str(),
            in_file_name: in_name.as_str(),
        });
    }

    let verified_tree = inspect_and_baseline_zip_with_symlinks(
        scratch,
        "signed.zip",
        bundle_name,
        true,
        &signed_captures,
        &symlinks,
    )?;
    let verify_plist_xml = read_and_convert_info_plist(
        scratch,
        &tools,
        "signed-Info.plist",
        error_code::VERIFY_FAILED,
        "plutil convert signed Info.plist",
    )?;
    validate_policy_bundle(
        &verified_tree,
        bundle_policy,
        bundle_identity,
        &ordered_helpers,
        &order.release_version,
        &order.source_commit,
        order.signed_cef_runtime.as_ref(),
        &verify_plist_xml,
        bundle_name,
        true,
    )
    .map_err(|err| err.with_code(error_code::VERIFY_FAILED))?;
    load_and_validate_policy_helper_plists(
        scratch,
        &tools,
        &verified_tree,
        &signed_helper_plist_targets,
        &bundle_identity.bundle_id,
        &order.release_version,
        error_code::VERIFY_FAILED,
    )?;
    verify_policy_signed_tree_diff(
        &baseline,
        &verified_tree,
        bundle_identity,
        &ordered_helpers,
        &installed_profiles,
    )?;
    verify_signed_executables_typed(
        tools,
        scratch,
        &baseline,
        &verified_tree,
        &allowed_executables,
    )?;

    // Freshly re-extract immutable `in/signed.zip` and verify every signature + exact entitlements.
    let sealed_out_zip_str = path_str(&scratch.sealed_out_zip, error_code::VERIFY_FAILED)?;
    tools.run(
        DITTO_PATH,
        &[
            "-x",
            "-k",
            "--norsrc",
            "--noextattr",
            "--noacl",
            sealed_out_zip_str,
            verify_dir_str,
        ],
        ARCHIVE_TOOL_TIMEOUT,
        error_code::VERIFY_FAILED,
        "ditto re-extract signed zip",
    )?;

    let verify_app = scratch.verify_dir.join(bundle_name);
    for &helper in &ordered_helpers {
        let helper_id = helper
            .identifier_for(&bundle_identity.bundle_id)
            .ok_or_else(|| {
                ActionError::coded(
                    error_code::VERIFY_FAILED,
                    format!("helper {:?} missing signing identifier", helper.id),
                )
            })?;
        let verify_helper = verify_app.join(helper.sign_target_rel_path());
        verify_policy_signed_target(
            tools,
            &verify_helper,
            helper_id,
            team_id,
            &designated_requirement_for(helper_id, team_id),
            &helper.entitlements,
            helper.bundle_path.is_some(),
        )?;
    }
    verify_policy_signed_target(
        tools,
        &verify_app,
        &bundle_identity.bundle_id,
        team_id,
        &bundle_req,
        &bundle_policy.entitlements,
        true,
    )?;

    let verified_on_disk =
        scan_user_extracted_bundle_with_symlinks(scratch, "verify", bundle_name, &symlinks)?;
    if verified_on_disk != verified_tree {
        return Err(ActionError::coded(
            error_code::VERIFY_FAILED,
            "re-extracted signed bundle differed from sealed archive during verification",
        ));
    }

    check_not_fenced(controls)?;

    if bundle_policy.notarize {
        let notary_profile = policy.primary_notary_profile().ok_or_else(|| {
            ActionError::coded(
                error_code::POLICY_VIOLATION,
                "notarization requires a notary_profiles entry in apple-signing.toml",
            )
        })?;
        #[derive(Deserialize)]
        struct Submission {
            status: String,
        }
        let output = tools.run(
            XCRUN_PATH,
            &[
                "notarytool",
                "submit",
                sealed_out_zip_str,
                "--keychain-profile",
                notary_profile,
                "--wait",
                "--output-format",
                "json",
            ],
            Duration::from_secs(480),
            error_code::VERIFY_FAILED,
            "notarize signed archive",
        )?;
        if !matches!(serde_json::from_str::<Submission>(&output.stdout), Ok(result) if result.status == "Accepted")
        {
            return Err(ActionError::coded(
                error_code::VERIFY_FAILED,
                "Apple did not confirm notarization",
            ));
        }
        check_not_fenced(controls)?;
    }

    let (uploaded_bytes, uploaded_sha) = objects
        .upload(
            order.output_object.as_str(),
            &scratch.sealed_out_zip,
            MAX_ARCHIVE_BYTES,
        )
        .map_err(|err| ActionError::coded(error_code::OUTPUT_FAILED, err))?;
    if uploaded_bytes != final_bytes || uploaded_sha != final_sha {
        return Err(ActionError::coded(
            error_code::OUTPUT_FAILED,
            "signed archive changed between verification and upload",
        ));
    }

    let sha256 = Sha256Hex::parse(&uploaded_sha).ok_or_else(|| {
        ActionError::coded(error_code::OUTPUT_FAILED, "computed invalid SHA-256 digest")
    })?;
    let signed_helpers: Vec<SignHelperTarget> = ordered_helpers
        .iter()
        .map(|h| {
            SignHelperTarget::parse(&h.id).ok_or_else(|| {
                ActionError::coded(error_code::OUTPUT_FAILED, "invalid helper target id")
            })
        })
        .collect::<Result<_, _>>()?;
    let receipt = AppSignReceipt {
        bundle: order.bundle.clone(),
        bundle_id: bundle_identity.bundle_id.clone(),
        team_id: team_id.to_owned(),
        signed_helpers,
        signed_cef_runtime: order.signed_cef_runtime.clone(),
        sha256,
        bytes: uploaded_bytes,
        output: OutputObjectRef {
            bucket: objects.out_bucket(),
            object: order.output_object.clone(),
        },
    };
    receipt
        .validate_against(&order, &objects.out_bucket(), Some(team_id))
        .map_err(|err| ActionError::coded(error_code::VERIFY_FAILED, err))?;
    serde_json::to_value(receipt)
        .map_err(|_| ActionError::coded(error_code::OUTPUT_FAILED, "failed to serialize receipt"))
}

fn stage_and_lint_entitlements(
    scratch: &SigningScratch,
    tools: ToolContext<'_>,
    entitlements: &BTreeMap<String, EntitlementValue>,
    in_name: &str,
) -> Result<Option<std::path::PathBuf>, ActionError> {
    let Some(plist_bytes) = synthesize_entitlements_plist(entitlements)? else {
        return Ok(None);
    };
    let mut file = scratch
        .create_in_file(in_name)
        .map_err(|err| ActionError::coded(error_code::SIGN_FAILED, err))?;
    file.write_all(&plist_bytes).map_err(|_| {
        ActionError::coded(
            error_code::SIGN_FAILED,
            "failed to stage immutable entitlements plist",
        )
    })?;
    scratch
        .seal_in_file_fd(&file)
        .map_err(|err| ActionError::coded(error_code::SIGN_FAILED, err))?;
    let staged = scratch.in_file_path(in_name);
    let staged_str = path_str(&staged, error_code::SIGN_FAILED)?;
    tools.run(
        PLUTIL_PATH,
        &["-lint", staged_str],
        QUICK_TOOL_TIMEOUT,
        error_code::SIGN_FAILED,
        "plutil lint synthesized entitlements plist",
    )?;
    Ok(Some(staged))
}

/// Executes a policy-driven standalone binary signing order defined in `apple-signing.toml`.
#[allow(clippy::too_many_arguments)]
pub(super) fn run_policy_binary_sign_body(
    order: BinarySignOrder,
    binary_policy: &SigningBinaryPolicy,
    objects: &dyn ObjectChannel,
    scratch: &SigningScratch,
    tools: ToolContext<'_>,
    identity: &SigningIdentity,
    team_id: &str,
    controls: &RunControls,
) -> Result<Value, ActionError> {
    if !binary_policy
        .identifiers
        .iter()
        .any(|id| id == &order.expected_identifier)
    {
        return Err(ActionError::coded(
            error_code::POLICY_VIOLATION,
            format!(
                "expected_identifier {:?} is not approved for binary target {:?}",
                order.expected_identifier, binary_policy.id
            ),
        ));
    }

    let binary_name = binary_policy.binary_name.as_str();
    let in_tar = scratch.in_file_path("input.tar.gz");
    let sealed_out_tar = scratch.in_file_path("signed.tar.gz");
    let out_tar = scratch.out_dir.join("signed.tar.gz");

    check_not_fenced(controls)?;
    let (downloaded_bytes, downloaded_sha) = objects
        .download(
            order.input.object.as_str(),
            &in_tar,
            &expected_input(&order.input),
        )
        .map_err(|err| ActionError::coded(error_code::INPUT_UNAVAILABLE, err))?;
    if downloaded_bytes != order.input.bytes || downloaded_sha != order.input.sha256.as_str() {
        return Err(ActionError::coded(
            error_code::INPUT_MISMATCH,
            format!(
                "input archive digest/size mismatch (got {downloaded_bytes} bytes, expected {})",
                order.input.bytes
            ),
        ));
    }
    scratch
        .seal_in_file("input.tar.gz")
        .map_err(|err| ActionError::coded(error_code::SIGN_FAILED, err))?;

    let baseline_bin = inspect_and_baseline_tar_gz(
        scratch,
        "input.tar.gz",
        binary_name,
        false,
        "baseline-exe-0",
    )?;
    if !baseline_bin.is_arm64_execute {
        return Err(ActionError::coded(
            error_code::POLICY_VIOLATION,
            format!("{binary_name}: approved executable is not a thin arm64 Mach-O executable"),
        ));
    }

    let work_dir_str = path_str(&scratch.work_dir, error_code::ARCHIVE_INVALID)?;
    let out_dir_str = path_str(&scratch.out_dir, error_code::SIGN_FAILED)?;
    let verify_dir_str = path_str(&scratch.verify_dir, error_code::VERIFY_FAILED)?;
    let compare_dir_str = path_str(&scratch.compare_dir, error_code::VERIFY_FAILED)?;
    tools.run(
        MKDIR_PATH,
        &[
            "-m",
            "0700",
            work_dir_str,
            out_dir_str,
            verify_dir_str,
            compare_dir_str,
        ],
        QUICK_TOOL_TIMEOUT,
        error_code::SIGN_FAILED,
        "create user signing directories",
    )?;

    let in_tar_str = path_str(&in_tar, error_code::ARCHIVE_INVALID)?;
    tools.run(
        TAR_PATH,
        &[
            "-xzpf",
            in_tar_str,
            "-C",
            work_dir_str,
            "--no-same-owner",
            "--no-xattrs",
            "--no-mac-metadata",
            "--no-fflags",
        ],
        ARCHIVE_TOOL_TIMEOUT,
        error_code::ARCHIVE_INVALID,
        "tar extract input binary",
    )?;

    check_not_fenced(controls)?;
    let work_bin = scratch.work_dir.join(binary_name);
    let work_bin_str = path_str(&work_bin, error_code::SIGN_FAILED)?;
    let binary_req = designated_requirement_for(&order.expected_identifier, team_id);
    let binary_req_arg = format!("=designated => {binary_req}");
    tools.run(
        CODESIGN_PATH,
        &[
            "--force",
            "--sign",
            &identity.sha1,
            "--options",
            "runtime",
            "--timestamp",
            "--identifier",
            &order.expected_identifier,
            "--requirements",
            &binary_req_arg,
            work_bin_str,
        ],
        SIGN_TOOL_TIMEOUT,
        error_code::SIGN_FAILED,
        &format!("codesign binary {}", order.expected_identifier),
    )?;
    tools.run(
        CHMOD_PATH,
        &["0755", work_bin_str],
        QUICK_TOOL_TIMEOUT,
        error_code::SIGN_FAILED,
        "chmod signed binary",
    )?;

    let out_tar_str = path_str(&out_tar, error_code::SIGN_FAILED)?;
    tools.run(
        TAR_PATH,
        &[
            "--format",
            "ustar",
            "--no-xattrs",
            "--no-mac-metadata",
            "--no-fflags",
            "-czf",
            out_tar_str,
            "-C",
            work_dir_str,
            binary_name,
        ],
        ARCHIVE_TOOL_TIMEOUT,
        error_code::SIGN_FAILED,
        "tar package signed binary",
    )?;

    let (final_bytes, final_sha) = scratch
        .seal_user_file_to_in(
            &["out", "signed.tar.gz"],
            "signed.tar.gz",
            MAX_BINARY_ARCHIVE_BYTES,
        )
        .map_err(|err| ActionError::coded(error_code::VERIFY_FAILED, err))?;

    let signed_bin =
        inspect_and_baseline_tar_gz(scratch, "signed.tar.gz", binary_name, true, "signed-exe-0")?;
    if !signed_bin.is_arm64_execute {
        return Err(ActionError::coded(
            error_code::VERIFY_FAILED,
            format!("{binary_name}: signed executable is no longer a thin arm64 Mach-O executable"),
        ));
    }
    if signed_bin.mode != baseline_bin.mode {
        return Err(ActionError::coded(
            error_code::VERIFY_FAILED,
            format!(
                "{binary_name}: mode changed from 0o{:o} to 0o{:o}",
                baseline_bin.mode, signed_bin.mode
            ),
        ));
    }

    let baseline_map = BTreeMap::from([(
        binary_name.to_owned(),
        TreeEntry {
            kind: EntryKind::File {
                size: baseline_bin.size,
                sha256: baseline_bin.sha256.clone(),
                is_macho: true,
                is_arm64_macho: baseline_bin.is_arm64_execute,
            },
            mode: baseline_bin.mode,
        },
    )]);
    let signed_map = BTreeMap::from([(
        binary_name.to_owned(),
        TreeEntry {
            kind: EntryKind::File {
                size: signed_bin.size,
                sha256: signed_bin.sha256.clone(),
                is_macho: true,
                is_arm64_macho: signed_bin.is_arm64_execute,
            },
            mode: signed_bin.mode,
        },
    )]);
    verify_signed_executables(
        tools,
        scratch,
        &baseline_map,
        &signed_map,
        &[binary_name.to_owned()],
    )?;

    let sealed_out_tar_str = path_str(&sealed_out_tar, error_code::VERIFY_FAILED)?;
    tools.run(
        TAR_PATH,
        &[
            "-xzpf",
            sealed_out_tar_str,
            "-C",
            verify_dir_str,
            "--no-same-owner",
            "--no-xattrs",
            "--no-mac-metadata",
            "--no-fflags",
        ],
        ARCHIVE_TOOL_TIMEOUT,
        error_code::VERIFY_FAILED,
        "tar re-extract signed binary",
    )?;

    let verify_bin = scratch.verify_dir.join(binary_name);
    verify_signed_target(
        tools,
        &verify_bin,
        &order.expected_identifier,
        team_id,
        &binary_req,
        &[],
        false,
    )?;

    let verified_on_disk = scan_user_extracted_binary(scratch, "verify", binary_name)?;
    if verified_on_disk != signed_bin {
        return Err(ActionError::coded(
            error_code::VERIFY_FAILED,
            "re-extracted signed binary differed from sealed archive during verification",
        ));
    }

    check_not_fenced(controls)?;

    let (uploaded_bytes, uploaded_sha) = objects
        .upload(
            order.output_object.as_str(),
            &sealed_out_tar,
            MAX_BINARY_ARCHIVE_BYTES,
        )
        .map_err(|err| ActionError::coded(error_code::OUTPUT_FAILED, err))?;
    if uploaded_bytes != final_bytes || uploaded_sha != final_sha {
        return Err(ActionError::coded(
            error_code::OUTPUT_FAILED,
            "signed archive changed between verification and upload",
        ));
    }

    let sha256 = Sha256Hex::parse(&uploaded_sha).ok_or_else(|| {
        ActionError::coded(error_code::OUTPUT_FAILED, "computed invalid SHA-256 digest")
    })?;
    let binary_sha256 = Sha256Hex::parse(&signed_bin.sha256).ok_or_else(|| {
        ActionError::coded(
            error_code::OUTPUT_FAILED,
            "computed invalid signed binary SHA-256 digest",
        )
    })?;
    let receipt = BinarySignReceipt {
        binary: order.binary.clone(),
        binary_name: binary_name.to_owned(),
        identifier: order.expected_identifier.clone(),
        team_id: team_id.to_owned(),
        source_commit: order.source_commit.clone(),
        binary_sha256,
        binary_bytes: signed_bin.size,
        sha256,
        bytes: uploaded_bytes,
        output: OutputObjectRef {
            bucket: objects.out_bucket(),
            object: order.output_object.clone(),
        },
    };
    receipt
        .validate_against(&order, &objects.out_bucket(), Some(team_id))
        .map_err(|err| ActionError::coded(error_code::VERIFY_FAILED, err))?;
    serde_json::to_value(receipt)
        .map_err(|_| ActionError::coded(error_code::OUTPUT_FAILED, "failed to serialize receipt"))
}
