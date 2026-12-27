//! Host package maintenance and reboot reporting.

use std::{
    collections::BTreeSet,
    fs,
    io::{ErrorKind, Write},
    path::Path,
};

#[cfg(target_os = "linux")]
use orbit_host::{NodeSystem, System};
use orbit_proto::maintenance::AptUpgrade;
#[cfg(target_os = "linux")]
use serde::Deserialize;
use serde_json::Value;

const UNATTENDED_UNITS: [&str; 3] = [
    "apt-daily-upgrade.timer",
    "apt-daily.timer",
    "unattended-upgrades.service",
];

#[cfg(target_os = "linux")]
/// Whether the managed Linux host has stopped and disabled its unattended upgrade units.
pub(crate) fn apt_auto_upgrades_disabled() -> bool {
    UNATTENDED_UNITS.iter().all(|unit| {
        let Ok((ok, state)) = systemctl(&[
            "show",
            "--property=LoadState,ActiveState,UnitFileState",
            unit,
        ]) else {
            return false;
        };
        let has = |value| state.lines().any(|line| line == value);
        has("LoadState=not-found")
            || (ok
                && has("ActiveState=inactive")
                && [
                    "UnitFileState=disabled",
                    "UnitFileState=masked",
                    "UnitFileState=static",
                ]
                .into_iter()
                .any(has))
    })
}

#[cfg(target_os = "linux")]
pub(crate) fn converge_unattended_upgrades() -> Result<(), String> {
    disable_unattended_upgrades(std::env::consts::OS, systemctl)
}

#[cfg(target_os = "linux")]
fn systemctl(args: &[&str]) -> Result<(bool, String), String> {
    let mut command =
        orbit_command::BoundedCommand::new("systemctl", std::time::Duration::from_secs(120));
    command.args(args);
    let result = command
        .run()
        .map_err(|error| format!("could not run systemctl: {error}"))?;
    Ok((
        result.success(),
        String::from_utf8_lossy(&result.stdout).trim().into(),
    ))
}

fn disable_unattended_upgrades(
    platform: &str,
    mut systemctl: impl FnMut(&[&str]) -> Result<(bool, String), String>,
) -> Result<(), String> {
    if platform != "linux" {
        return Ok(());
    }
    for unit in UNATTENDED_UNITS {
        let (loaded, state) = systemctl(&["show", "--property=LoadState", "--value", unit])?;
        if state == "not-found" {
            continue;
        }
        if !loaded || !systemctl(&["disable", "--now", unit])?.0 {
            return Err(format!("could not stop and disable {unit}"));
        }
    }
    Ok(())
}

#[cfg(target_os = "linux")]
pub(crate) fn upgrade(params: &Value) -> Result<Value, String> {
    let input = AptUpgrade::deserialize(params).map_err(|error| error.to_string())?;
    if input
        .managed_packages
        .iter()
        .any(|package| !orbit_agent_tools::apt::valid_package(package))
    {
        return Err("invalid managed apt package name".into());
    }
    converge_unattended_upgrades()?;
    run_upgrade(
        std::env::consts::OS,
        &input,
        core_deb_packages(),
        Path::new("/etc/apt/preferences"),
        |seconds, argv| {
            let exit = NodeSystem::new().exec(seconds, argv, None)?;
            if exit.success() {
                Ok(())
            } else {
                // Apt can embed authenticated repository URLs in its output.
                Err(format!("apt-get failed (exit {:?})", exit.code))
            }
        },
    )
}

#[cfg(target_os = "linux")]
fn core_deb_packages() -> impl Iterator<Item = &'static str> {
    crate::executor::roles::pins::DEB_PACKAGES
        .iter()
        .map(|&(_, name)| name)
}

fn run_upgrade(
    platform: &str,
    input: &AptUpgrade,
    core_packages: impl IntoIterator<Item = &'static str>,
    preferences: &Path,
    mut run: impl FnMut(u32, &[String]) -> Result<(), String>,
) -> Result<Value, String> {
    if platform != "linux" {
        return Err("OS package upgrades require Linux".into());
    }
    let mut packages: BTreeSet<_> = input.managed_packages.iter().map(String::as_str).collect();
    for package in core_packages {
        packages.insert(package);
    }
    let mut scoped = tempfile::NamedTempFile::new().map_err(|error| error.to_string())?;
    for package in packages {
        // Put these rules before the host's preferences. Only the Core recipe or Tool policy
        // may upgrade these packages.
        write!(
            scoped,
            "Package: {package}:any\nPin: version /.+/\nPin-Priority: -1\n\n"
        )
        .map_err(|error| error.to_string())?;
    }
    match fs::read(preferences) {
        Ok(existing) => scoped
            .write_all(&existing)
            .map_err(|error| error.to_string())?,
        Err(error) if error.kind() == ErrorKind::NotFound => {}
        Err(error) => return Err(error.to_string()),
    }

    let command = |verb: &str| {
        [
            // Drain a refresh or upgrade the old timers already started.
            "/usr/bin/flock",
            "-w",
            "60",
            "/var/lib/apt/daily_lock",
            "/usr/bin/env",
            "DEBIAN_FRONTEND=noninteractive",
            "NEEDRESTART_MODE=l",
            "/usr/bin/apt-get",
            verb,
        ]
        .map(str::to_owned)
        .to_vec()
    };
    let mut update = command("update");
    update.extend(["-o".into(), "APT::Update::Error-Mode=any".into()]);
    run(300, &update)?;

    let mut upgrade = command("upgrade");
    upgrade.extend([
        "-y".into(),
        "-o".into(),
        "DPkg::Lock::Timeout=60".into(),
        "-o".into(),
        "Dpkg::Options::=--force-confdef".into(),
        "-o".into(),
        "Dpkg::Options::=--force-confold".into(),
        "-o".into(),
        format!("Dir::Etc::preferences={}", scoped.path().display()),
    ]);
    run(1_380, &upgrade)?;
    Ok(Value::Null)
}

/// Whether installed updates left a reboot marker on this Linux node.
pub(crate) fn reboot_required(platform: &str, marker: &Path) -> bool {
    platform == "linux" && marker.exists()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn disables_present_linux_units_and_ignores_absent_units() {
        let mut disabled = Vec::new();
        for service_present in [true, false, true] {
            disable_unattended_upgrades("linux", |args| match args {
                ["show", .., "unattended-upgrades.service"] if !service_present => {
                    Ok((false, "not-found".into()))
                }
                ["show", ..] => Ok((true, "loaded".into())),
                ["disable", "--now", unit] => {
                    disabled.push(unit.to_string());
                    Ok((true, String::new()))
                }
                _ => panic!("unexpected systemctl arguments {args:?}"),
            })
            .unwrap();
        }
        let [upgrade_timer, refresh_timer, service] = UNATTENDED_UNITS;
        assert_eq!(
            disabled,
            [
                upgrade_timer,
                refresh_timer,
                service,
                upgrade_timer,
                refresh_timer,
                upgrade_timer,
                refresh_timer,
                service,
            ]
        );
        disable_unattended_upgrades("macos", |_| panic!("macOS invoked systemctl")).unwrap();
    }

    #[test]
    fn reboot_flag_follows_the_linux_marker() {
        let dir = tempfile::tempdir().unwrap();
        let marker = dir.path().join("reboot-required");
        assert!(!reboot_required("linux", &marker));
        std::fs::write(&marker, "").unwrap();
        assert!(reboot_required("linux", &marker));
        assert!(!reboot_required("macos", &marker));
        std::fs::remove_file(&marker).unwrap();
        assert!(!reboot_required("linux", &marker));
    }

    #[test]
    fn os_upgrade_protects_core_deb_pins_without_hub_tools() {
        let dir = tempfile::tempdir().unwrap();
        let preferences = dir.path().join("preferences");
        let input = AptUpgrade {
            managed_packages: Vec::new(),
        };
        #[cfg(target_os = "linux")]
        let packages = core_deb_packages();
        #[cfg(not(target_os = "linux"))]
        let packages = ["caddy", "incus", "incus-base", "incus-client"];
        let mut verified = false;
        run_upgrade("linux", &input, packages, &preferences, |_, argv| {
            if argv[8] == "upgrade" {
                let path = argv
                    .iter()
                    .find_map(|s| s.strip_prefix("Dir::Etc::preferences="))
                    .expect("OS upgrade must pass the scoped preferences");
                let content = fs::read_to_string(path).unwrap();
                for package in ["caddy", "incus", "incus-base", "incus-client"] {
                    assert!(content.contains(&format!(
                        "Package: {package}:any\nPin: version /.+/\nPin-Priority: -1\n"
                    )));
                }
                verified = true;
            }
            Ok(())
        })
        .unwrap();
        assert!(verified);
    }

    #[test]
    fn os_update_precedes_upgrade_and_keeps_managed_packages_out() {
        let dir = tempfile::tempdir().unwrap();
        let preferences = dir.path().join("preferences");
        fs::write(&preferences, "existing policy").unwrap();
        let input = AptUpgrade {
            managed_packages: vec!["jq".into(), "caddy".into()],
        };
        let mut verbs = Vec::new();
        run_upgrade("linux", &input, ["caddy"], &preferences, |_, argv| {
            assert_eq!(
                &argv[..4],
                ["/usr/bin/flock", "-w", "60", "/var/lib/apt/daily_lock"]
            );
            verbs.push(argv[8].clone());
            if let Some(path) = argv
                .iter()
                .find_map(|s| s.strip_prefix("Dir::Etc::preferences="))
            {
                let content = fs::read_to_string(path).unwrap();
                assert_eq!(
                    content,
                    concat!(
                        "Package: caddy:any\nPin: version /.+/\nPin-Priority: -1\n\n",
                        "Package: jq:any\nPin: version /.+/\nPin-Priority: -1\n\n",
                        "existing policy",
                    )
                );
                assert!(
                    argv.iter()
                        .any(|arg| arg == "Dpkg::Options::=--force-confdef")
                );
                assert!(
                    argv.iter()
                        .any(|arg| arg == "Dpkg::Options::=--force-confold")
                );
            }
            Ok(())
        })
        .unwrap();
        assert_eq!(verbs, ["update", "upgrade"]);
        assert_eq!(fs::read_to_string(&preferences).unwrap(), "existing policy");
        assert!(
            run_upgrade("macos", &input, [], &preferences, |_, _| panic!(
                "ran apt on macOS"
            ))
            .is_err()
        );
        let mut attempts = 0;
        assert!(
            run_upgrade("linux", &input, ["caddy"], &preferences, |_, _| {
                attempts += 1;
                Err("update failed".into())
            })
            .is_err()
        );
        assert_eq!(attempts, 1);
    }
}
