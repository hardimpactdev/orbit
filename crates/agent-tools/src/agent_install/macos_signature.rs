//! Strict macOS Developer ID Application code-signature verification for candidate `orbit-agent`
//! binaries before activation.
//!
//! Enforces the closed signing policy from [`orbit_proto::macos_signing`] for
//! [`ApprovedBinary::DarwinTechnician`]:
//! - `codesign --verify --strict --verbose=2 --test-requirement =<designated_requirement>`
//! - `codesign -dvv` (rejects ad-hoc signatures and requires exact `Identifier`,
//!   `TeamIdentifier=9SVJ4SYB9B`, hardened runtime, secure `Timestamp`, and the 3-certificate
//!   Apple Developer ID Application authority chain)
//! - `codesign -d -r-` (embedded designated requirement matches the approved canonical requirement)
//! - `codesign -d --entitlements - --xml` (zero entitlements)

use std::ffi::OsStr;
use std::path::Path;

use orbit_command::{BoundedCommand, Overflow};
use orbit_proto::macos_signing::{ApprovedBinary, TRUSTED_TEAM_ID};

use crate::ToolError;

/// Exact macOS `codesign` binary path (never resolved from `PATH`).
const CODESIGN_PATH: &str = "/usr/bin/codesign";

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

/// Verifies that `binary` carries a valid Apple Developer ID Application signature matching the
/// closed [`ApprovedBinary::DarwinTechnician`] signing policy before activation.
pub(super) fn verify_binary(binary: &Path) -> Result<(), ToolError> {
    verify_binary_with(binary, run_codesign)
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
    mut run: impl FnMut(&[&OsStr]) -> Result<CodesignOutput, String>,
) -> Result<(), ToolError> {
    let target = ApprovedBinary::DarwinTechnician;
    let expected_identifier = target.identifier();
    let expected_requirement = target.designated_requirement();
    if !target.allowed_entitlements().is_empty() {
        return Err(invalid(
            "Darwin Technician signing policy unexpectedly allows entitlements",
        ));
    }
    let test_req = format!("={expected_requirement}");
    let target_arg = binary.as_os_str();

    // 1. Cryptographically verify signature integrity, Apple anchor, Developer ID CA intermediate
    //    OID, Developer ID Application leaf OID, team 9SVJ4SYB9B, and exact identifier.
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

    // 2. Inspect signature metadata: reject ad-hoc signatures and require exact Identifier,
    //    TeamIdentifier, hardened runtime, secure timestamp, and 3-cert Apple Developer ID chain.
    let details = run_checked(&mut run, &[OsStr::new("-dvv"), target_arg], "codesign -dvv")?;
    let combined_details = format!("{}\n{}", details.stdout, details.stderr);
    verify_signature_details(&combined_details, expected_identifier)?;

    // 3. Verify the embedded designated requirement matches the approved canonical requirement.
    let req = run_checked(
        &mut run,
        &[OsStr::new("-d"), OsStr::new("-r-"), target_arg],
        "codesign -d -r-",
    )?;
    let combined_req = format!("{}\n{}", req.stdout, req.stderr);
    verify_designated_requirement(&combined_req, &expected_requirement)?;

    // 4. Verify zero entitlements are embedded in the binary.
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

/// Verifies `codesign -dvv` output for trusted team `9SVJ4SYB9B`, Apple Developer ID Application
/// authority chain, hardened runtime, secure timestamp, and exact `Identifier`.
fn verify_signature_details(details: &str, expected_identifier: &str) -> Result<(), ToolError> {
    let mut identifiers = Vec::new();
    let mut teams = Vec::new();
    let mut authorities = Vec::new();
    let mut timestamps = Vec::new();
    let mut code_directories = 0usize;
    let mut all_code_directories_have_runtime = true;
    let mut is_adhoc = false;

    for raw in details.lines() {
        let line = raw.trim();
        if let Some(id) = line.strip_prefix("Identifier=") {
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
    if identifiers.len() != 1 || identifiers[0] != expected_identifier {
        return Err(invalid(format!(
            "orbit-agent signature Identifier did not match expected {expected_identifier}"
        )));
    }
    if teams.len() != 1 || teams[0] != TRUSTED_TEAM_ID {
        return Err(invalid(format!(
            "orbit-agent signature TeamIdentifier did not match trusted team {TRUSTED_TEAM_ID}"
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
    let leaf_suffix = format!(" ({TRUSTED_TEAM_ID})");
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
            "orbit-agent signature has an unexpected authority chain (expected Apple Developer ID Application chain for team {TRUSTED_TEAM_ID})"
        )));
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
Identifier=dev.hardimpact.orbit-agent\n\
Format=Mach-O thin (arm64)\n\
CodeDirectory v=20500 size=4096 flags=0x10000(runtime) hashes=120+2 location=embedded\n\
Signature size=9028\n\
Authority=Developer ID Application: Hard Impact B.V. (9SVJ4SYB9B)\n\
Authority=Developer ID Certification Authority\n\
Authority=Apple Root CA\n\
Timestamp=Dec 15, 2026 at 12:00:00 PM\n\
Info.plist=not bound\n\
TeamIdentifier=9SVJ4SYB9B\n\
Runtime Version=15.0.0\n\
Sealed Resources=none\n\
Internal requirements count=1 size=216\n",
            binary.display()
        )
    }

    pub(super) fn valid_designated_requirement() -> String {
        let req = ApprovedBinary::DarwinTechnician
            .designated_requirement()
            .replace("exists", "/* exists */")
            .replace(r#""9SVJ4SYB9B""#, "9SVJ4SYB9B");
        format!("designated => {req}\n")
    }

    /// Fake `codesign` responder simulating a valid Developer ID Application signature.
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
}

#[cfg(test)]
mod tests {
    use super::test_support::*;
    use super::*;

    #[test]
    fn valid_developer_id_signature_passes_and_runs_exact_checks() {
        let binary = Path::new("/opt/orbit-agent/.v2.fetch/unpacked/orbit-agent");
        let expected_req = ApprovedBinary::DarwinTechnician.designated_requirement();
        let expected_test_req = format!("={expected_req}");
        let mut calls: Vec<Vec<String>> = Vec::new();
        let mut responder = valid_runner(binary, "");

        let result = verify_binary_with(binary, |args| {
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
                vec![
                    "--verify",
                    "--strict",
                    "--verbose=2",
                    "--test-requirement",
                    &expected_test_req,
                    "/opt/orbit-agent/.v2.fetch/unpacked/orbit-agent",
                ],
                vec!["-dvv", "/opt/orbit-agent/.v2.fetch/unpacked/orbit-agent"],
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
            let res = verify_binary_with(binary, valid_runner(binary, empty_plist));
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
            let err = verify_binary_with(binary, |_| {
                calls += 1;
                fail(exit_code, raw_stderr)
            })
            .unwrap_err();
            assert_eq!(err.code, SIGNATURE_INVALID, "{label}");
            assert_eq!(calls, 1, "{label}: must stop after --verify fails");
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
Identifier=dev.hardimpact.orbit-agent\n\
CodeDirectory v=20400 size=420 flags=0x2(adhoc) hashes=7+2 location=embedded\n\
Signature=adhoc\n\
TeamIdentifier=not set\n";
        let err =
            verify_signature_details(adhoc_details, "dev.hardimpact.orbit-agent").unwrap_err();
        assert_eq!(err.code, SIGNATURE_INVALID);
        assert!(err.detail.contains("ad-hoc"), "{err}");

        // Ad-hoc with hardened runtime flag still rejected.
        let adhoc_runtime =
            valid_details(binary).replace("flags=0x10000(runtime)", "flags=0x10002(adhoc,runtime)");
        let err =
            verify_signature_details(&adhoc_runtime, "dev.hardimpact.orbit-agent").unwrap_err();
        assert_eq!(err.code, SIGNATURE_INVALID);
        assert!(err.detail.contains("ad-hoc"), "{err}");

        // Ad-hoc CDHash designated requirement rejected.
        let expected = ApprovedBinary::DarwinTechnician.designated_requirement();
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
        let expected_id = "dev.hardimpact.orbit-agent";

        // Wrong TeamIdentifier + wrong leaf org team.
        let wrong_team = base.replace("9SVJ4SYB9B", "OTHER12345");
        let err = verify_signature_details(&wrong_team, expected_id).unwrap_err();
        assert_eq!(err.code, SIGNATURE_INVALID);
        assert!(err.detail.contains("TeamIdentifier"), "{err}");

        // Matching TeamIdentifier line, but wrong team in leaf Authority.
        let wrong_leaf_team = base.replace(
            "Authority=Developer ID Application: Hard Impact B.V. (9SVJ4SYB9B)",
            "Authority=Developer ID Application: Other Org (OTHER12345)",
        );
        let err = verify_signature_details(&wrong_leaf_team, expected_id).unwrap_err();
        assert_eq!(err.code, SIGNATURE_INVALID);
        assert!(err.detail.contains("authority chain"), "{err}");

        // Apple Development leaf instead of Developer ID Application.
        let dev_cert = base.replace(
            "Authority=Developer ID Application: Hard Impact B.V. (9SVJ4SYB9B)",
            "Authority=Apple Development: Hard Impact B.V. (9SVJ4SYB9B)",
        );
        assert_eq!(
            verify_signature_details(&dev_cert, expected_id)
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
            verify_signature_details(&wrong_intermediate, expected_id)
                .unwrap_err()
                .code,
            SIGNATURE_INVALID
        );

        // Wrong root CA.
        let wrong_root = base.replace("Authority=Apple Root CA", "Authority=Self Signed Root");
        assert_eq!(
            verify_signature_details(&wrong_root, expected_id)
                .unwrap_err()
                .code,
            SIGNATURE_INVALID
        );

        // Embedded designated requirement naming a different team.
        let expected_req = ApprovedBinary::DarwinTechnician.designated_requirement();
        let wrong_req = format!(
            "designated => {}\n",
            expected_req.replace("9SVJ4SYB9B", "OTHER12345")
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
        let expected_id = "dev.hardimpact.orbit-agent";

        let wrong_id = base.replace(
            "Identifier=dev.hardimpact.orbit-agent",
            "Identifier=dev.hardimpact.other-agent",
        );
        let err = verify_signature_details(&wrong_id, expected_id).unwrap_err();
        assert_eq!(err.code, SIGNATURE_INVALID);
        assert!(err.detail.contains("Identifier"), "{err}");

        // Duplicate Identifier lines are refused.
        let dup_id = format!("{base}Identifier=dev.hardimpact.orbit-agent\n");
        assert_eq!(
            verify_signature_details(&dup_id, expected_id)
                .unwrap_err()
                .code,
            SIGNATURE_INVALID
        );

        // Wrong identifier in embedded designated requirement.
        let expected_req = ApprovedBinary::DarwinTechnician.designated_requirement();
        let wrong_id_req = format!(
            "designated => {}\n",
            expected_req.replace("dev.hardimpact.orbit-agent", "orbit-agent")
        );
        assert_eq!(
            verify_designated_requirement(&wrong_id_req, &expected_req)
                .unwrap_err()
                .code,
            SIGNATURE_INVALID
        );

        // Default broadened requirement with Mac App Store OR branch is refused.
        let broadened = r#"designated => anchor apple generic and identifier "dev.hardimpact.orbit-agent" and (certificate leaf[field.1.2.840.113635.100.6.1.9] /* exists */ or certificate 1[field.1.2.840.113635.100.6.2.6] /* exists */ and certificate leaf[field.1.2.840.113635.100.6.1.13] /* exists */ and certificate leaf[subject.OU] = 9SVJ4SYB9B)"#;
        assert_eq!(
            verify_designated_requirement(broadened, &expected_req)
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
        let expected_id = "dev.hardimpact.orbit-agent";

        // Missing hardened runtime.
        let no_runtime = base.replace("flags=0x10000(runtime)", "flags=0x0(none)");
        let err = verify_signature_details(&no_runtime, expected_id).unwrap_err();
        assert_eq!(err.code, SIGNATURE_INVALID);
        assert!(err.detail.contains("hardened runtime"), "{err}");

        // A spoofed Executable path containing `flags=0x10000(runtime)` must not bypass the check.
        let spoofed_path = no_runtime.replace(
            "Executable=/tmp/orbit-agent",
            "Executable=/tmp/flags=0x10000(runtime)/orbit-agent",
        );
        assert_eq!(
            verify_signature_details(&spoofed_path, expected_id)
                .unwrap_err()
                .code,
            SIGNATURE_INVALID
        );

        // Missing secure timestamp (only local Signed Time).
        let no_timestamp = base.replace(
            "Timestamp=Dec 15, 2026 at 12:00:00 PM",
            "Signed Time=Dec 15, 2026 at 12:00:00 PM",
        );
        let err = verify_signature_details(&no_timestamp, expected_id).unwrap_err();
        assert_eq!(err.code, SIGNATURE_INVALID);
        assert!(err.detail.contains("secure timestamp"), "{err}");

        // Explicit `Timestamp=none` is rejected.
        let none_timestamp =
            base.replace("Timestamp=Dec 15, 2026 at 12:00:00 PM", "Timestamp=none");
        assert_eq!(
            verify_signature_details(&none_timestamp, expected_id)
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
                verify_binary_with(binary, valid_runner(binary, bad_entitlements)).unwrap_err();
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
}
