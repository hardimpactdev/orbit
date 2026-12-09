//! Restarts and checks Processes after an upgrade and verifies rollback.

use std::time::{Duration, Instant};

use orbit_proto::{HealthCheck, is_process_name};
use serde::Deserialize;

/// One read of a Process: whether it runs, and a value that changes with every start of it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Run {
    pub up: bool,
    pub start: String,
}

/// One Process the step restarts and checks.
pub trait Checked {
    /// The unit or container, for errors.
    fn label(&self) -> String;
    /// Restarts it. A docker Process is started by its switch, so its restart does nothing.
    fn restart(&mut self) -> Result<(), String>;
    fn read(&mut self) -> Result<Run, String>;
    /// Runs its health check once; `None` when it has none.
    fn health(&mut self) -> Option<Result<(), String>>;
    fn health_within(&self) -> Duration;
    /// Called after `revert` brings back the previous version, before checking it again.
    fn after_revert(&mut self) {}
}

/// How the step waits. Tests count time instead of sleeping.
pub trait Wait {
    fn elapsed(&self) -> Duration;
    fn sleep(&self, time: Duration);
}

/// The wall clock.
pub struct Clock(Instant);

impl Clock {
    pub fn new() -> Self {
        Self(Instant::now())
    }
}

impl Default for Clock {
    fn default() -> Self {
        Self::new()
    }
}

impl Wait for Clock {
    fn elapsed(&self) -> Duration {
        self.0.elapsed()
    }
    fn sleep(&self, time: Duration) {
        std::thread::sleep(time);
    }
}

#[derive(Debug, Clone, Copy)]
pub struct Timing {
    /// How long a restarted Process may take to run.
    pub up_within: Duration,
    /// How long it must then stay up with the same start.
    pub settle: Duration,
    /// The time between reads.
    pub poll: Duration,
}

impl Timing {
    pub const DEFAULT: Self = Self {
        up_within: Duration::from_secs(30),
        settle: Duration::from_secs(5),
        poll: Duration::from_secs(1),
    };
}

/// Restarts one Process and checks it; the error says why it failed.
pub fn check(target: &mut dyn Checked, wait: &dyn Wait, timing: Timing) -> Result<(), String> {
    let label = target.label();
    target
        .restart()
        .map_err(|e| format!("{label} did not restart: {e}"))?;
    let deadline = wait.elapsed() + timing.up_within;
    let first = loop {
        let run = target.read().map_err(|e| format!("{label}: {e}"))?;
        if run.up {
            break run;
        }
        if wait.elapsed() >= deadline {
            return Err(format!(
                "{label} is not running {} s after the restart",
                timing.up_within.as_secs()
            ));
        }
        wait.sleep(timing.poll);
    };
    wait.sleep(timing.settle);
    let second = target.read().map_err(|e| format!("{label}: {e}"))?;
    if !second.up || second.start != first.start {
        return Err(format!(
            "{label} stopped or restarted within {} s",
            timing.settle.as_secs()
        ));
    }
    let deadline = wait.elapsed() + target.health_within();
    loop {
        match target.health() {
            None | Some(Ok(())) => return Ok(()),
            Some(Err(e)) if wait.elapsed() >= deadline => {
                return Err(format!("{label}: the health check failed: {e}"));
            }
            Some(Err(_)) => wait.sleep(timing.poll),
        }
    }
}

/// Why a switch back did not happen.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Revert {
    /// Nothing to switch back to, such as an apt version the repository no longer offers.
    Unavailable(String),
    Failed(String),
}

/// How [`verify`] failed. Each names the first Process that failed and why.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Failure {
    /// The previous version is back, and every Process passed its check on it.
    RolledBack { reason: String },
    /// The new version stays: there is nothing to switch back to.
    RollbackUnavailable { reason: String, why: String },
    /// The switch back failed, or a Process failed its check on the previous version too.
    RollbackFailed { reason: String, why: String },
}

/// The step after a switch: restart and check each Process in order. On the first failure, `revert` switches back, and
/// every Process is restarted and checked again on the previous version.
pub fn verify(
    targets: &mut [Box<dyn Checked + '_>],
    wait: &dyn Wait,
    timing: Timing,
    revert: impl FnOnce() -> Result<(), Revert>,
) -> Result<(), Failure> {
    let Err(reason) = check_all(targets, wait, timing) else {
        return Ok(());
    };
    match revert() {
        Err(Revert::Unavailable(why)) => return Err(Failure::RollbackUnavailable { reason, why }),
        Err(Revert::Failed(why)) => return Err(Failure::RollbackFailed { reason, why }),
        Ok(()) => {}
    }
    for target in targets.iter_mut() {
        target.after_revert();
    }
    match check_all(targets, wait, timing) {
        Ok(()) => Err(Failure::RolledBack { reason }),
        Err(why) => Err(Failure::RollbackFailed {
            reason,
            why: format!("on the previous version: {why}"),
        }),
    }
}

fn check_all(
    targets: &mut [Box<dyn Checked + '_>],
    wait: &dyn Wait,
    timing: Timing,
) -> Result<(), String> {
    for target in targets.iter_mut() {
        check(target.as_mut(), wait, timing)?;
    }
    Ok(())
}

/// A Process the Gateway names as a user of a Tool: its systemd unit on the node, in a
/// development Instance container, or in a production Instance's live release (`flavor: "production"`).
#[derive(Debug, Clone, Deserialize)]
pub struct Dependent {
    #[serde(default)]
    pub instance_id: Option<u64>,
    #[serde(default)]
    pub flavor: Option<String>,
    pub process_id: u64,
    pub name: String,
    #[serde(default)]
    pub health_check: Option<HealthCheck>,
}

impl Dependent {
    pub fn is_production(&self) -> bool {
        self.flavor.as_deref() == Some("production")
    }

    pub fn validate(&self) -> Result<(), String> {
        if self.process_id == 0 || !is_process_name(&self.name) {
            return Err("process.invalid: the Process request does not pass its checks (the unit name belongs to the Process)".into());
        }
        match (self.flavor.as_deref(), self.instance_id) {
            (None, _) | (Some("production"), Some(_)) => {}
            (Some("production"), None) => {
                return Err("a production Process names its instance_id".into());
            }
            (Some(_), _) => return Err("flavor must be production".into()),
        }
        if let Some(check) = &self.health_check {
            check.validate().map_err(|e| e.to_string())?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::{Cell, RefCell};
    use std::rc::Rc;

    /// Counts time: a sleep moves it on.
    #[derive(Default)]
    struct Counted(Cell<Duration>);

    impl Wait for Counted {
        fn elapsed(&self) -> Duration {
            self.0.get()
        }
        fn sleep(&self, time: Duration) {
            self.0.set(self.0.get() + time);
        }
    }

    /// Which version runs, shared by the fake Processes and the fake switch.
    #[derive(Default)]
    struct Shared {
        new: Cell<bool>,
        log: RefCell<Vec<String>>,
    }

    /// A Process that crashes, restarting, while the new version runs, when `breaks_on_new`.
    struct Fake {
        name: &'static str,
        shared: Rc<Shared>,
        breaks_on_new: bool,
        unhealthy: bool,
        reads: u32,
    }

    impl Checked for Fake {
        fn label(&self) -> String {
            self.name.into()
        }
        fn restart(&mut self) -> Result<(), String> {
            let version = if self.shared.new.get() { "new" } else { "old" };
            self.shared
                .log
                .borrow_mut()
                .push(format!("restart {} on {version}", self.name));
            Ok(())
        }
        fn read(&mut self) -> Result<Run, String> {
            self.reads += 1;
            let crashing = self.breaks_on_new && self.shared.new.get();
            Ok(Run {
                up: true,
                start: if crashing {
                    self.reads.to_string()
                } else {
                    "0".into()
                },
            })
        }
        fn health(&mut self) -> Option<Result<(), String>> {
            self.unhealthy.then(|| Err("exit 1".into()))
        }
        fn health_within(&self) -> Duration {
            Duration::from_secs(3)
        }
    }

    fn targets(shared: &Rc<Shared>, breaks: bool) -> Vec<Box<dyn Checked>> {
        ["a", "b"]
            .into_iter()
            .map(|name| {
                Box::new(Fake {
                    name,
                    shared: shared.clone(),
                    breaks_on_new: breaks && name == "b",
                    unhealthy: false,
                    reads: 0,
                }) as Box<dyn Checked>
            })
            .collect()
    }

    #[test]
    fn a_good_version_checks_every_process_and_keeps_it() {
        let shared = Rc::new(Shared::default());
        shared.new.set(true);
        let mut list = targets(&shared, false);
        let wait = Counted::default();
        verify(&mut list, &wait, Timing::DEFAULT, || panic!("no revert")).unwrap();
        assert_eq!(
            *shared.log.borrow(),
            ["restart a on new", "restart b on new"]
        );
        assert_eq!(wait.elapsed(), Duration::from_secs(10), "5 s per Process");
    }

    #[test]
    fn a_process_that_keeps_restarting_switches_back_and_checks_again() {
        let shared = Rc::new(Shared::default());
        shared.new.set(true);
        let mut list = targets(&shared, true);
        let back = shared.clone();
        let failed = verify(&mut list, &Counted::default(), Timing::DEFAULT, || {
            back.new.set(false);
            Ok(())
        })
        .unwrap_err();
        assert_eq!(
            failed,
            Failure::RolledBack {
                reason: "b stopped or restarted within 5 s".into()
            }
        );
        assert_eq!(
            *shared.log.borrow(),
            [
                "restart a on new",
                "restart b on new",
                "restart a on old",
                "restart b on old"
            ]
        );
    }

    #[test]
    fn no_way_back_or_a_failing_previous_version_is_reported() {
        let shared = Rc::new(Shared::default());
        shared.new.set(true);
        let failed = verify(
            &mut targets(&shared, true),
            &Counted::default(),
            Timing::DEFAULT,
            || Err(Revert::Unavailable("jq=1.6 is not offered".into())),
        )
        .unwrap_err();
        assert!(matches!(failed, Failure::RollbackUnavailable { .. }));

        // The switch back "worked" but the previous version crashes too.
        let failed = verify(
            &mut targets(&shared, true),
            &Counted::default(),
            Timing::DEFAULT,
            || Ok(()),
        )
        .unwrap_err();
        assert!(
            matches!(&failed, Failure::RollbackFailed { why, .. } if why.starts_with("on the previous version")),
            "{failed:?}"
        );
    }

    #[test]
    fn a_failing_health_check_fails_after_its_timeout() {
        let shared = Rc::new(Shared::default());
        let mut fake = Fake {
            name: "web",
            shared,
            breaks_on_new: false,
            unhealthy: true,
            reads: 0,
        };
        let wait = Counted::default();
        let error = check(&mut fake, &wait, Timing::DEFAULT).unwrap_err();
        assert_eq!(error, "web: the health check failed: exit 1");
        assert_eq!(wait.elapsed(), Duration::from_secs(5 + 3));
    }

    #[test]
    fn health_checks_and_dependents_are_checked() {
        let ok = HealthCheck {
            command: vec!["redis-cli".into(), "ping".into()],
            timeout_seconds: Some(10),
        };
        assert!(ok.validate().is_ok());
        for bad in [
            HealthCheck {
                command: vec![],
                timeout_seconds: None,
            },
            HealthCheck {
                command: vec!["bin/check".into()],
                timeout_seconds: None,
            },
            HealthCheck {
                command: vec!["/bin/true".into()],
                timeout_seconds: Some(0),
            },
        ] {
            assert!(bad.validate().is_err(), "{bad:?}");
        }
        let dependent: Dependent =
            serde_json::from_value(serde_json::json!({"process_id": 3, "name": "web"})).unwrap();
        assert!(dependent.validate().is_ok());
        let bad: Dependent =
            serde_json::from_value(serde_json::json!({"process_id": 0, "name": "web"})).unwrap();
        assert!(bad.validate().is_err());

        // Production dependents carry `flavor: "production"` with an `instance_id`.
        let prod: Dependent = serde_json::from_value(serde_json::json!({
            "process_id": 3, "name": "web", "instance_id": 9, "flavor": "production"
        }))
        .unwrap();
        assert!(prod.validate().is_ok());
        let no_instance: Dependent = serde_json::from_value(serde_json::json!({
            "process_id": 3, "name": "web", "flavor": "production"
        }))
        .unwrap();
        assert!(no_instance.validate().is_err());
        let bad_flavor: Dependent = serde_json::from_value(serde_json::json!({
            "process_id": 3, "name": "web", "instance_id": 9, "flavor": "development"
        }))
        .unwrap();
        assert!(bad_flavor.validate().is_err());
    }
}
