//! Base package installation and narrowly suspended owned DNS.
//!
//! Ported from `apps/agent/src/commands/node_bootstrap.rs` (`feat/gateway-rust-migration`):
//! runs `apt-get update` and `apt-get install --no-upgrade --no-install-recommends` for Orbit's
//! base packages (so already-installed held packages on shared nodes are never upgraded).
//! When `apt-get update` fails and package-source hosts do not resolve, inspects
//! `/etc/wireguard/<prefix>.dns-link` and live `resolvectl` state under the WireGuard peer lock
//! (`/run/lock/<prefix>-wireguard.lock`). Only a trusted Orbit route-all DNS record under
//! `DnsPolicy::Managed` is suspended during the install, and both `dns` and `domain` are restored
//! unconditionally before the peer lock releases.

use std::{fs, net::IpAddr, os::unix::fs::MetadataExt, time::Duration};

use super::{DnsPolicy, Files, Host, Invocation, RequireSuccess, SetupError, run};

const APT_OPTIONS: &[&str] = &[
    "-o",
    "DPkg::Lock::Timeout=300",
    "-o",
    "Acquire::Retries=0",
    "-o",
    "Acquire::http::Timeout=15",
    "-o",
    "Acquire::https::Timeout=15",
];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PackagesOutcome {
    pub dns_suspended: bool,
}

/// Extracts unique package-source hostnames from `apt-get --print-uris update` output.
pub fn source_hosts(text: &str) -> Result<Vec<String>, SetupError> {
    let mut hosts = Vec::new();
    for line in text.lines().filter_map(|s| s.strip_prefix('\'')) {
        let uri = line.split('\'').next().unwrap_or_default();
        if ["file:", "copy:", "cdrom:"]
            .iter()
            .any(|s| uri.starts_with(s))
        {
            continue;
        }
        let authority = ["http://", "https://", "ftp://"]
            .iter()
            .find_map(|s| uri.strip_prefix(s))
            .ok_or_else(|| SetupError::dns("Unsupported package-source transport"))?
            .split('/')
            .next()
            .unwrap_or_default()
            .rsplit('@')
            .next()
            .unwrap_or_default();
        let host = if let Some(ip) = authority.strip_prefix('[') {
            ip.split_once(']')
                .ok_or_else(|| SetupError::dns("Malformed package-source host"))?
                .0
        } else {
            authority.split(':').next().unwrap_or_default()
        };
        if !host
            .as_bytes()
            .first()
            .is_some_and(u8::is_ascii_alphanumeric)
            || !host
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || b".:-".contains(&c))
        {
            return Err(SetupError::dns("Malformed package-source host"));
        }
        if !hosts.iter().any(|s| s == host) {
            hosts.push(host.to_owned());
        }
    }
    Ok(hosts)
}

fn resolves(host: &mut impl Host, hosts: &[String]) -> Result<bool, SetupError> {
    for name in hosts {
        if run(
            host,
            &["/usr/bin/getent", "ahosts", name],
            5,
            "dns-probe",
            RequireSuccess::No,
        )?
        .code
            != 0
        {
            return Ok(false);
        }
    }
    Ok(true)
}

/// Parses `Link <digits> (<interface>): <value>` from `resolvectl` output.
fn parse_resolvectl_link<'a>(line: &'a str, interface: &str) -> Option<&'a str> {
    let rest = line.strip_prefix("Link ")?;
    let (digits, rest) = rest.split_once(' ')?;
    if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    rest.strip_prefix('(')?
        .strip_prefix(interface)?
        .strip_prefix("): ")
}

/// Verifies `/etc/wireguard/<interface>.dns-link` and live `resolvectl` state belong to Orbit
/// route-all DNS (`<interface>\n<ip>\n.\n`), returning the server IP.
fn owned_dns(files: &Files, host: &mut impl Host, interface: &str) -> Result<String, SetupError> {
    let directory = files.path("/etc/wireguard");
    let marker = directory.join(format!("{interface}.dns-link"));
    if !fs::symlink_metadata(&directory).is_ok_and(|m| m.is_dir())
        || !fs::symlink_metadata(&marker)
            .is_ok_and(|m| m.is_file() && m.uid() == files.uid && m.mode() & 0o7777 == 0o600)
    {
        return Err(SetupError::dns("No trusted Orbit DNS ownership record"));
    }
    let text = fs::read_to_string(marker)
        .map_err(|_| SetupError::dns("Unreadable DNS ownership record"))?;
    let lines: Vec<&str> = text.lines().collect();
    if lines.len() != 3
        || lines[0] != interface
        || lines[2] != "."
        || lines[1].parse::<IpAddr>().is_err()
    {
        return Err(SetupError::dns("Retained DNS is not Orbit route-all DNS"));
    }
    let server = lines[1];
    for (property, expected) in [("dns", server), ("domain", "~.")] {
        let live = run(
            host,
            &["/usr/bin/resolvectl", property, interface],
            10,
            "dns-inspect",
            RequireSuccess::Yes,
        )?;
        let live = live.stdout.trim_end_matches('\n');
        if parse_resolvectl_link(live, interface) != Some(expected) {
            return Err(SetupError::dns(
                "Live resolver differs from Orbit ownership",
            ));
        }
    }
    Ok(server.into())
}

fn update(host: &mut impl Host, seconds: u64) -> Result<bool, SetupError> {
    let args = [
        &["/usr/bin/apt-get", "-o", "APT::Update::Error-Mode=any"][..],
        APT_OPTIONS,
        &["update"],
    ]
    .concat();
    Ok(run(host, &args, seconds, "package-update", RequireSuccess::No)?.code == 0)
}

/// Acquires the WireGuard peer lock, installs `packages` (narrowly suspending and restoring owned
/// route-all DNS if needed), and holds the peer lock until both restoration calls finish.
pub fn install_base_packages(
    files: &Files,
    host: &mut impl Host,
    recovery: &mut impl Host,
    interface: &str,
    packages: &[String],
    dns_policy: DnsPolicy,
    peer_lock_wait: Duration,
) -> Result<PackagesOutcome, SetupError> {
    let lock_dir = files.path("/run/lock");
    fs::create_dir_all(&lock_dir)
        .map_err(|e| SetupError::failed("peer-lock", format!("{}: {e}", lock_dir.display())))?;
    let lock_path = lock_dir.join(format!("{interface}-wireguard.lock"));
    let lock_str = lock_path.to_string_lossy();
    let _peer_lock =
        orbit_host::lock_exclusive(&orbit_host::NodeSystem::new(), &lock_str, peer_lock_wait)
            .map_err(|f| SetupError::failed("peer-lock", format!("{}: {}", f.code, f.detail)))?;

    let mut suspended = None;
    let result = (|| {
        if !update(host, 30)? {
            let uris = run(
                host,
                &["/usr/bin/apt-get", "--print-uris", "update"],
                20,
                "package-sources",
                RequireSuccess::Yes,
            )?;
            let hosts = source_hosts(&uris.stdout)?;
            if !resolves(host, &hosts)? {
                if dns_policy == DnsPolicy::Preserve {
                    return Err(SetupError::dns("Operator DNS is preserved"));
                }
                suspended = Some(owned_dns(files, host, interface)?);
                for property in ["dns", "domain"] {
                    run(
                        host,
                        &["/usr/bin/resolvectl", property, interface, ""],
                        10,
                        "dns-suspend",
                        RequireSuccess::Yes,
                    )?;
                }
                if !resolves(host, &hosts)? {
                    return Err(SetupError::dns(
                        "Existing network resolver cannot resolve package sources",
                    ));
                }
            }
            if !update(host, 180)? {
                return Err(SetupError::failed(
                    "package-update",
                    "apt-get update failed",
                ));
            }
        }
        let names: Vec<&str> = packages.iter().map(String::as_str).collect();
        let args = [
            &["/usr/bin/apt-get"][..],
            APT_OPTIONS,
            &[
                "install",
                "--yes",
                "--no-upgrade",
                "--no-install-recommends",
                "--",
            ],
            &names,
        ]
        .concat();
        run(host, &args, 300, "package-install", RequireSuccess::Yes)?;
        Ok(())
    })();

    let dns_suspended = suspended.is_some();
    if let Some(server) = suspended {
        let mut restored = true;
        for (property, value) in [("dns", server.as_str()), ("domain", "~.")] {
            restored &= recovery
                .execute(&Invocation::new(
                    &["/usr/bin/resolvectl", property, interface, value],
                    10,
                ))
                .is_ok_and(|o| o.code == 0);
        }
        if !restored {
            return Err(SetupError::Recovery);
        }
    }
    result.map(|()| PackagesOutcome { dns_suspended })
}
