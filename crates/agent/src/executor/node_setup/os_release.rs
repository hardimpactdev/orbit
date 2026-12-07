//! Strict `/etc/os-release` parser.
//!
//! Ported from `apps/agent/src/commands/os_release.rs` (`feat/gateway-rust-migration`): reads `ID`
//! and `VERSION_CODENAME` directly without ever sourcing the file in a shell. Each must appear
//! once, with optional matching single or double quotes, as ASCII letters, digits, `.`, `_`, or `-`.

use std::fs;

use super::{Files, SetupError};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OsRelease {
    pub id: String,
    pub codename: String,
}

fn value(raw: &str) -> Option<&str> {
    let unquoted = match raw.as_bytes().first() {
        Some(quote @ (b'"' | b'\'')) => raw
            .strip_prefix(*quote as char)?
            .strip_suffix(*quote as char)?,
        _ => raw,
    };
    (!unquoted.is_empty()
        && unquoted
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b'-')))
    .then_some(unquoted)
}

/// Parses `ID` and `VERSION_CODENAME` from `/etc/os-release` text.
pub fn parse(text: &str) -> Result<OsRelease, ()> {
    let (mut id, mut codename) = (None, None);
    for line in text.lines() {
        let slot = if let Some(raw) = line.strip_prefix("ID=") {
            (&mut id, raw)
        } else if let Some(raw) = line.strip_prefix("VERSION_CODENAME=") {
            (&mut codename, raw)
        } else {
            continue;
        };
        if slot.0.is_some() {
            return Err(());
        }
        *slot.0 = Some(value(slot.1).ok_or(())?.to_owned());
    }
    match (id, codename) {
        (Some(id), Some(codename)) => Ok(OsRelease { id, codename }),
        _ => Err(()),
    }
}

/// Verifies `/etc/os-release` names Ubuntu on one of `releases`.
pub fn check_platform(files: &Files, releases: &[String]) -> Result<OsRelease, SetupError> {
    let release = fs::read_to_string(files.path("/etc/os-release"))
        .ok()
        .and_then(|s| parse(&s).ok());
    match release {
        Some(r) if r.id == "ubuntu" && releases.contains(&r.codename) => Ok(r),
        Some(r) => Err(SetupError::Unsupported {
            id: r.id,
            codename: r.codename,
        }),
        None => Err(SetupError::Unsupported {
            id: "unknown".into(),
            codename: "unknown".into(),
        }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_the_id_and_codename_once_each() {
        assert_eq!(
            parse("# comment\nNAME=\"Ubuntu\"\nID=ubuntu\nVERSION_CODENAME='resolute'\n"),
            Ok(OsRelease {
                id: "ubuntu".into(),
                codename: "resolute".into(),
            })
        );
        for malformed in [
            "ID=ubuntu\n",
            "ID=ubuntu\nID=debian\nVERSION_CODENAME=x\n",
            "ID=\"ubuntu\nVERSION_CODENAME=x\n",
            "ID=ubu ntu\nVERSION_CODENAME=x\n",
            "ID=\nVERSION_CODENAME=x\n",
            "ID=ubuntu\nVERSION_CODENAME=$(touch injected)\n",
        ] {
            assert!(parse(malformed).is_err(), "{malformed}");
        }
    }
}
