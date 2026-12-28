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
    unattended_units_settled(systemctl)
}

/// Whether every unattended upgrade unit is settled. A unit that cannot be inspected is not.
fn unattended_units_settled(
    mut systemctl: impl FnMut(&[&str]) -> Result<(bool, String), String>,
) -> bool {
    UNATTENDED_UNITS
        .iter()
        .all(|unit| unit_settled(unit, &mut systemctl).unwrap_or(false))
}

/// Whether `unit` is absent, or inactive with nothing left to disable. Fails when systemd cannot report it.
fn unit_settled(
    unit: &str,
    systemctl: &mut impl FnMut(&[&str]) -> Result<(bool, String), String>,
) -> Result<bool, String> {
    let (ok, state) = systemctl(&[
        "show",
        "--property=LoadState,ActiveState,UnitFileState",
        unit,
    ])?;
    let has = |value| state.lines().any(|line| line == value);
    if has("LoadState=not-found") {
        return Ok(true);
    }
    if !ok {
        return Err(format!("could not inspect {unit}"));
    }
    Ok(has("ActiveState=inactive")
        && [
            "UnitFileState=disabled",
            "UnitFileState=masked",
            "UnitFileState=static",
        ]
        .into_iter()
        .any(has))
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
        // Even a no-op `disable` reloads systemd, so leave settled units alone.
        if unit_settled(unit, &mut systemctl)? {
            continue;
        }
        if !systemctl(&["disable", "--now", unit])?.0 {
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

    /// Runs the converge step with every unit in one state. Returns its result, the units it disabled and
    /// whether node state reports the units as disabled.
    fn converge_units(show: (bool, &str)) -> (Result<(), String>, Vec<String>, bool) {
        let mut disabled = Vec::new();
        let result = disable_unattended_upgrades("linux", |args| match args {
            ["show", ..] => Ok((show.0, show.1.into())),
            ["disable", "--now", unit] => {
                disabled.push(unit.to_string());
                Ok((true, String::new()))
            }
            _ => panic!("unexpected systemctl arguments {args:?}"),
        });
        let settled = unattended_units_settled(|args| {
            assert_eq!(args[0], "show");
            Ok((show.0, show.1.into()))
        });
        (result, disabled, settled)
    }

    #[test]
    fn unattended_units_already_settled_are_left_alone() {
        for show in [
            (
                true,
                "LoadState=loaded\nActiveState=inactive\nUnitFileState=disabled",
            ),
            (
                true,
                "LoadState=masked\nActiveState=inactive\nUnitFileState=masked",
            ),
            (
                true,
                "LoadState=loaded\nActiveState=inactive\nUnitFileState=static",
            ),
            (
                true,
                "LoadState=not-found\nActiveState=inactive\nUnitFileState=",
            ),
            (false, "LoadState=not-found"),
        ] {
            assert_eq!(converge_units(show), (Ok(()), Vec::new(), true), "{show:?}");
        }
    }

    #[test]
    fn unattended_units_not_settled_are_stopped_and_disabled() {
        for state in [
            "LoadState=loaded\nActiveState=inactive\nUnitFileState=enabled",
            "LoadState=loaded\nActiveState=active\nUnitFileState=enabled",
            "LoadState=loaded\nActiveState=active\nUnitFileState=disabled",
            "LoadState=loaded\nActiveState=active\nUnitFileState=static",
            // Neither state confirms that the unit is settled.
            "LoadState=loaded\nActiveState=inactive\nUnitFileState=",
            "",
        ] {
            assert_eq!(
                converge_units((true, state)),
                (Ok(()), UNATTENDED_UNITS.map(String::from).to_vec(), false),
                "{state:?}"
            );
        }
    }

    #[test]
    fn only_the_unsettled_unattended_unit_is_disabled() {
        let mut calls = Vec::new();
        disable_unattended_upgrades("linux", |args| {
            calls.push(format!("{} {}", args[0], args[args.len() - 1]));
            let file_state = match args {
                ["show", .., "apt-daily.timer"] => "enabled",
                _ => "disabled",
            };
            Ok((
                true,
                format!("LoadState=loaded\nActiveState=inactive\nUnitFileState={file_state}"),
            ))
        })
        .unwrap();
        assert_eq!(
            calls,
            [
                "show apt-daily-upgrade.timer",
                "show apt-daily.timer",
                "disable apt-daily.timer",
                "show unattended-upgrades.service",
            ]
        );
        disable_unattended_upgrades("macos", |_| panic!("macOS invoked systemctl")).unwrap();
    }

    #[test]
    fn unattended_unit_inspection_and_disable_failures_surface() {
        let [first, ..] = UNATTENDED_UNITS;
        let settled = "LoadState=loaded\nActiveState=inactive\nUnitFileState=disabled";
        assert_eq!(
            converge_units((false, settled)),
            (Err(format!("could not inspect {first}")), Vec::new(), false)
        );
        let unavailable = |_: &[&str]| Err("could not run systemctl".to_owned());
        assert_eq!(
            disable_unattended_upgrades("linux", unavailable),
            Err("could not run systemctl".into())
        );
        assert!(!unattended_units_settled(unavailable));
        assert_eq!(
            disable_unattended_upgrades("linux", |args| Ok((args[0] == "show", String::new()))),
            Err(format!("could not stop and disable {first}"))
        );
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
