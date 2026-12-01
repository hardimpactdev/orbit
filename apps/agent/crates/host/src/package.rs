//! One exact Debian package. The observer and signed read use the same dpkg status fields.
use orbit_agent_contract::debian::{status_rows, valid_package};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::{invalid, parse, strings, Failure, System};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Read {
    name: String,
}

#[derive(Deserialize)]
#[serde(tag = "state", rename_all = "lowercase", deny_unknown_fields)]
enum Desired {
    Present { name: String, version: String },
    Absent { name: String },
}

/// One installed coordinate. A hold on any installed architecture holds the name.
#[derive(Debug, Serialize)]
pub struct InstalledPackage {
    name: String,
    version: Option<String>,
    held: bool,
}

fn observed(name: String, text: &str) -> Result<InstalledPackage, Failure> {
    let mut version: Option<&str> = None;
    let mut held = false;
    for row in status_rows(text).filter(|row| row.name == name) {
        if let Some((v, h)) = row.installed() {
            if version.is_some_and(|prior| prior != v) {
                return Err(Failure::new(
                    "package.state_ambiguous",
                    "installed architectures disagree",
                ));
            }
            version = Some(v);
            held |= h;
        } else if !matches!(
            row.status.split(' ').collect::<Vec<_>>().as_slice(),
            [
                "deinstall" | "purge" | "unknown",
                "ok",
                "config-files" | "not-installed"
            ]
        ) {
            return Err(Failure::new(
                "package.state_ambiguous",
                "incomplete dpkg state",
            ));
        }
    }
    Ok(InstalledPackage {
        name,
        version: version.map(str::to_owned),
        held,
    })
}

/// Read one exact package from the host status database.
/// # Errors
/// Returns a stable failure for invalid names, unreadable state or conflicting installed versions.
pub fn package_read(system: &impl System, input: &Value) -> Result<InstalledPackage, Failure> {
    if !input.is_object() {
        return Err(invalid("expected a package object"));
    }
    let Read { name } = parse(input)?;
    if !valid_package(&name) {
        return Err(invalid("invalid Debian package name"));
    }
    let text = std::fs::read_to_string(system.path("/var/lib/dpkg/status"))
        .map_err(|e| Failure::new("package.read_failed", e.to_string()))?;
    observed(name, &text)
}

/// Commit a single checked libapt transaction and verify the resulting version.
/// # Errors
/// Returns a stable failure for an invalid coordinate, unavailable pin, hold, unsafe plan or failed transaction.
pub fn package_ensure(system: &impl System, input: &Value) -> Result<u32, Failure> {
    let (name, pin) = match parse(input)? {
        Desired::Present { name, version } => {
            if version.len() > 255
                || !version.starts_with(|c: char| c.is_ascii_digit())
                || !version
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b".:~+-".contains(&b))
            {
                return Err(invalid("invalid Debian version"));
            }
            (name, Some(version))
        }
        Desired::Absent { name } => (name, None),
    };
    if !valid_package(&name) {
        return Err(invalid("invalid Debian package name"));
    }
    let argv = strings(&[
        "/usr/bin/python3",
        "-I",
        "-c",
        include_str!("package_transaction.py"),
        &name,
        pin.as_deref().unwrap_or(""),
    ]);
    let (code, _) = system
        .status_input(300, &argv, None)
        .map_err(|e| Failure::new("package.transaction_failed", e))?;
    let changes = match code {
        Some(0) => 0,
        Some(10) => 1,
        other => {
            let reason = match other {
                Some(24) => "host.input_invalid",
                Some(20) => "package.held",
                Some(21) => "package.version_unavailable",
                Some(22) => "package.unsafe_plan",
                Some(23) => "package.state_ambiguous",
                _ => "package.transaction_failed",
            };
            return Err(Failure::new(
                reason,
                format!("APT transaction exit {other:?}"),
            ));
        }
    };
    if package_read(system, &serde_json::json!({"name": name}))?.version != pin {
        return Err(Failure::new(
            "package.not_converged",
            "dpkg read-back differs",
        ));
    }
    Ok(changes)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn held_across_architectures_and_partial_rows() {
        let a = "Package: sample\nStatus: install ok installed\nVersion: 1.0";
        let b = "Package: sample\nStatus: hold ok installed\nVersion: 1.0";
        assert!(
            observed("sample".into(), &format!("{a}\n\n{b}"))
                .expect("matching versions")
                .held
        );
        assert!(observed(
            "sample".into(),
            &format!("{a}\n\n{}", b.replace("1.0", "2.0"))
        )
        .is_err());
        assert!(observed("sample".into(), &a.replace("ok installed", "ok unpacked")).is_err());
    }
}
