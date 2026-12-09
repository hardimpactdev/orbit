//! Proves that a production release's started units keep running (`gw:families/instance/stability.rs`) before the
//! Operation records it as live or as the restored live. Only production uses it: there the window guards traffic that
//! already moved. A development create or deploy checks each unit once with `systemctl is-active` and answers at once.
//!
//! A service that exits at once while `Restart=` is set reads `active` right after its start, so one read cannot prove it. We read each unit's
//! `ActiveState` and `NRestarts`, wait at least [`DELAY`], and read each unit again, requiring `active` with the same
//! `NRestarts`. Every first read comes before the second reads, so several units wait about [`DELAY`] in total.

use std::time::{Duration, Instant};

use super::super::exec;

/// How long started units must stay `active` without restarting: exceeds `RestartSec=2` on FrankenPHP and Process
/// units so a startup crash-loop is caught in `ActiveState` or `NRestarts`.
pub const DELAY: Duration = Duration::from_secs(3);

/// One `systemctl show` reading of a service unit.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct UnitReading {
    pub active: bool,
    pub restarts: u64,
}

/// Parses `systemctl show --property=ActiveState,NRestarts -- <unit>` output.
pub fn parse_reading(text: &str) -> Option<UnitReading> {
    let mut active = None;
    let mut restarts = None;
    for line in text.lines() {
        if let Some(value) = line.strip_prefix("ActiveState=") {
            active = Some(value.trim() == "active");
        } else if let Some(value) = line.strip_prefix("NRestarts=") {
            restarts = value.trim().parse::<u64>().ok();
        }
    }
    Some(UnitReading {
        active: active?,
        restarts: restarts?,
    })
}

/// Reads every unit's `ActiveState` and `NRestarts`, waits until at least `delay` has passed since each unit's first
/// read, and reads every unit again. Fails when any unit is not active on either read or its `NRestarts` grew.
pub fn check_pair(
    units: &[String],
    delay: Duration,
    mut read: impl FnMut(&str) -> Result<UnitReading, String>,
    mut now: impl FnMut() -> Duration,
    mut sleep: impl FnMut(Duration),
) -> Result<(), String> {
    if units.is_empty() {
        return Ok(());
    }
    let mut first = Vec::with_capacity(units.len());
    for unit in units {
        let reading = read(unit)?;
        if !reading.active {
            return Err(format!("{unit} is not active"));
        }
        first.push((unit.as_str(), reading.restarts, now()));
    }
    for (unit, restarts, read_at) in first {
        let due = read_at + delay;
        let current = now();
        if due > current {
            sleep(due - current);
        }
        let second = read(unit)?;
        if !second.active {
            return Err(format!("{unit} is not active after stability window"));
        }
        if second.restarts != restarts {
            return Err(format!(
                "{unit} restarted during stability window ({restarts} -> {})",
                second.restarts
            ));
        }
    }
    Ok(())
}

fn read_unit(project: &str, name: &str, unit: &str) -> Result<UnitReading, String> {
    let out = exec(
        project,
        name,
        15,
        &[
            "systemctl",
            "show",
            "--property=ActiveState,NRestarts",
            "--",
            unit,
        ],
    )?;
    parse_reading(&out).ok_or_else(|| format!("{unit}: unreadable systemctl show output"))
}

/// Checks that every service unit in `units` inside `(project, name)` stays `active` with an unchanged `NRestarts`
/// across [`DELAY`].
pub fn check_units(project: &str, name: &str, units: &[String]) -> Result<(), String> {
    let origin = Instant::now();
    check_pair(
        units,
        DELAY,
        |unit| read_unit(project, name, unit),
        || origin.elapsed(),
        std::thread::sleep,
    )
}

#[cfg(test)]
mod tests {
    use std::cell::{Cell, RefCell};
    use std::collections::BTreeMap;

    use super::*;

    #[test]
    fn parse_reading_extracts_active_state_and_n_restarts() {
        assert_eq!(
            parse_reading("ActiveState=active\nNRestarts=2\n"),
            Some(UnitReading {
                active: true,
                restarts: 2,
            })
        );
        assert_eq!(
            parse_reading("ActiveState=activating\nNRestarts=0\n"),
            Some(UnitReading {
                active: false,
                restarts: 0,
            })
        );
        assert_eq!(parse_reading("ActiveState=active\n"), None);
        assert_eq!(parse_reading("ActiveState=active\nNRestarts=abc\n"), None);
    }

    #[test]
    fn reads_every_unit_then_reads_each_again_after_the_delay() {
        let units = vec![
            "orbit-frankenphp.service".to_owned(),
            "orbit-process-4-queue.service".to_owned(),
        ];
        let clock = Cell::new(Duration::ZERO);
        let calls = RefCell::new(Vec::new());
        let readings = RefCell::new(BTreeMap::from([
            (
                "orbit-frankenphp.service",
                vec![
                    UnitReading {
                        active: true,
                        restarts: 0,
                    },
                    UnitReading {
                        active: true,
                        restarts: 0,
                    },
                ],
            ),
            (
                "orbit-process-4-queue.service",
                vec![
                    UnitReading {
                        active: true,
                        restarts: 2,
                    },
                    UnitReading {
                        active: true,
                        restarts: 2,
                    },
                ],
            ),
        ]));
        check_pair(
            &units,
            DELAY,
            |unit| {
                // Simulate each read taking 1 second.
                clock.set(clock.get() + Duration::from_secs(1));
                calls.borrow_mut().push((unit.to_owned(), clock.get()));
                Ok(readings.borrow_mut().get_mut(unit).unwrap().remove(0))
            },
            || clock.get(),
            |d| clock.set(clock.get() + d),
        )
        .unwrap();
        let calls = calls.into_inner();
        assert_eq!(
            calls,
            vec![
                (
                    "orbit-frankenphp.service".to_owned(),
                    Duration::from_secs(1)
                ),
                (
                    "orbit-process-4-queue.service".to_owned(),
                    Duration::from_secs(2)
                ),
                (
                    "orbit-frankenphp.service".to_owned(),
                    Duration::from_secs(2) + DELAY
                ),
                (
                    "orbit-process-4-queue.service".to_owned(),
                    Duration::from_secs(3) + DELAY
                ),
            ]
        );
    }

    #[test]
    fn fails_when_n_restarts_grows_or_unit_is_inactive() {
        let units = vec!["orbit-process-4-queue.service".to_owned()];
        // Crash-looping service: active on both reads, but NRestarts grew.
        let mut seq = vec![
            UnitReading {
                active: true,
                restarts: 2,
            },
            UnitReading {
                active: true,
                restarts: 3,
            },
        ]
        .into_iter();
        let clock = Cell::new(Duration::ZERO);
        let err = check_pair(
            &units,
            DELAY,
            |_| Ok(seq.next().unwrap()),
            || clock.get(),
            |d| clock.set(clock.get() + d),
        )
        .unwrap_err();
        assert!(
            err.contains("restarted during stability window (2 -> 3)"),
            "{err}"
        );

        // Unit waiting to restart on the second read.
        let mut seq = vec![
            UnitReading {
                active: true,
                restarts: 2,
            },
            UnitReading {
                active: false,
                restarts: 2,
            },
        ]
        .into_iter();
        let err = check_pair(
            &units,
            DELAY,
            |_| Ok(seq.next().unwrap()),
            || Duration::ZERO,
            |_| {},
        )
        .unwrap_err();
        assert!(err.contains("not active after stability window"), "{err}");

        // Unit already failed on the first read: fails without sleeping.
        let slept = Cell::new(false);
        let err = check_pair(
            &units,
            DELAY,
            |_| {
                Ok(UnitReading {
                    active: false,
                    restarts: 0,
                })
            },
            || Duration::ZERO,
            |_| slept.set(true),
        )
        .unwrap_err();
        assert!(err.contains("is not active"), "{err}");
        assert!(!slept.get());

        // Empty unit list passes without sleeping.
        check_pair(
            &[],
            DELAY,
            |_| panic!("no unit to read"),
            || Duration::ZERO,
            |_| panic!("no sleep"),
        )
        .unwrap();
    }

    /// A development create or deploy answers once its units read `active`: no development path waits out the window.
    #[test]
    fn development_instances_wait_for_no_stability_window() {
        for (file, source) in [
            ("machine.rs", include_str!("../machine.rs")),
            ("phases.rs", include_str!("../phases.rs")),
            ("mod.rs", include_str!("../mod.rs")),
        ] {
            assert!(
                !source.contains("check_units"),
                "{file} waits for stability"
            );
            assert!(!source.contains("NRestarts"), "{file} reads NRestarts");
        }
    }
}
