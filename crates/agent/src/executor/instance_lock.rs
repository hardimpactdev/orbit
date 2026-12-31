//! One mutating change of an Instance at a time. The agent runs several orders at once, and Instance lifecycle (power and
//! development or production transfer included), Process, Schedule, attachment access (ACL, `/etc/hosts`, CA trust), and `.env` / release
//! environment actions rewrite shared per-Instance state; so they run one after the other on the same Instance. The Hub already holds the second
//! request until the first Operation ends; this lock is the agent's own defence.

use std::collections::HashMap;
use std::sync::{Condvar, LazyLock, Mutex, PoisonError};
use std::time::{Duration, Instant};

use orbit_proto::action;
use serde_json::Value;

/// The Instances an order holds now.
struct Held {
    ids: Mutex<HashMap<u64, Activity>>,
    freed: Condvar,
}

enum Activity {
    Held,
    Finished(Instant),
}

static HELD: LazyLock<Held> = LazyLock::new(|| Held {
    ids: Mutex::default(),
    freed: Condvar::new(),
});

/// The Instance whose state the order mutates: lifecycle, power, transfer, setup, mail, environment/access changes
/// (including release environment refreshes), `schedule.*` changes, and `process.*` changes of an Instance's Process.
/// None for reads, node-owned Processes and `instance.exec`, which takes its own bounded hold ([`hold_within`]).
pub fn instance_of(kind: &str, params: &Value) -> Option<u64> {
    let changes = matches!(
        kind,
        action::INSTANCE_CREATE
            | action::INSTANCE_CHECK
            | action::INSTANCE_TASK_EXPORT
            | action::INSTANCE_TASK_VERIFY
            | action::INSTANCE_TASK_MERGE_BASE
            | action::INSTANCE_TASK_SYNC
            | action::INSTANCE_DEPLOY
            | action::INSTANCE_SPLIT_WORKER_PREPARE
            | action::INSTANCE_SPLIT_WEB_DEPLOY
            | action::INSTANCE_SPLIT_WORKER_CUTOVER
            | action::INSTANCE_DESTROY
            | action::INSTANCE_ROLLBACK
            | action::INSTANCE_SETUP
            | action::INSTANCE_MAILPIT_SETUP
            | action::INSTANCE_CONNECTION_ENVIRONMENT
            | action::INSTANCE_SYNC_ENVIRONMENT
            | action::INSTANCE_RELEASE_ENVIRONMENT
            | action::INSTANCE_SLEEP
            | action::INSTANCE_SLEEP_FROZEN
            | action::INSTANCE_WAKE
            | action::INSTANCE_DEV_ENV
            | action::INSTANCE_TRANSFER_EXPORT
            | action::INSTANCE_TRANSFER_IMPORT
            | action::INSTANCE_TRANSFER_PUBLISH_CONN
            | action::INSTANCE_TRANSFER_RESTORE
            | action::SCHEDULE_CREATE
            | action::SCHEDULE_ENABLE
            | action::SCHEDULE_DISABLE
            | action::SCHEDULE_RUN
            | action::SCHEDULE_DESTROY
            | action::SCHEDULE_INSTALL_INSTANCE_DEFINITIONS
            | action::PROCESS_CREATE
            | action::PROCESS_UPDATE
            | action::PROCESS_START
            | action::PROCESS_STOP
            | action::PROCESS_RESTART
            | action::PROCESS_DESTROY
            | action::PROCESS_INSTALL_INSTANCE_DEFINITIONS
    );
    changes.then(|| params["instance_id"].as_u64()).flatten()
}

/// The hold on one Instance; dropping it lets the next order of that Instance run.
#[must_use = "the Instance is free again as soon as the guard drops"]
pub struct Guard {
    id: u64,
    previous: Option<Instant>,
    record_activity: bool,
}

impl Guard {
    /// Keep a power transition or background maintenance hold from starting a fresh idle window.
    pub fn preserve_activity(&mut self) {
        self.record_activity = false;
    }
}

/// Waits until no other order holds Instance `id`, then holds it.
pub fn hold(id: u64) -> Guard {
    let mut ids = HELD.ids.lock().unwrap_or_else(PoisonError::into_inner);
    while matches!(ids.get(&id), Some(Activity::Held)) {
        ids = HELD.freed.wait(ids).unwrap_or_else(PoisonError::into_inner);
    }
    let previous = match ids.insert(id, Activity::Held) {
        Some(Activity::Finished(at)) => Some(at),
        _ => None,
    };
    Guard {
        id,
        previous,
        record_activity: true,
    }
}

/// Holds Instance `id` once no other order does, or answers `None` when one still does after `limit`.
pub fn hold_within(id: u64, limit: Duration) -> Option<Guard> {
    let deadline = Instant::now() + limit;
    loop {
        if let Some(guard) = try_hold(id) {
            return Some(guard);
        }
        let ids = HELD.ids.lock().unwrap_or_else(PoisonError::into_inner);
        if matches!(ids.get(&id), Some(Activity::Held)) {
            let left = deadline.checked_duration_since(Instant::now())?;
            drop(HELD.freed.wait_timeout(ids, left));
        }
    }
}

/// Waits until no other order holds Instance `id`, then holds it without advancing its idle activity timestamp.
pub fn hold_preserving_activity(id: u64) -> Guard {
    let mut guard = hold(id);
    guard.preserve_activity();
    guard
}

/// Holds an Instance immediately if no active order currently holds it, preserving any prior finished timestamp.
pub fn try_hold(id: u64) -> Option<Guard> {
    let mut ids = HELD.ids.lock().unwrap_or_else(PoisonError::into_inner);
    if matches!(ids.get(&id), Some(Activity::Held)) {
        return None;
    }
    let previous = match ids.insert(id, Activity::Held) {
        Some(Activity::Finished(at)) => Some(at),
        _ => None,
    };
    Some(Guard {
        id,
        previous,
        record_activity: true,
    })
}

/// Try background maintenance without waiting for an order or resetting the idle window.
pub fn try_hold_preserving_activity(id: u64) -> Option<Guard> {
    let mut guard = try_hold(id)?;
    guard.preserve_activity();
    Some(guard)
}

fn is_recent(activity: &Activity, idle: Duration, now: Instant) -> bool {
    match activity {
        Activity::Held => true,
        Activity::Finished(at) => now.saturating_duration_since(*at) < idle,
    }
}

/// Holds an idle Instance only if no action has started or finished in its idle window.
pub fn try_hold_idle(id: u64, idle: Duration) -> Option<Guard> {
    let now = Instant::now();
    let mut ids = HELD.ids.lock().unwrap_or_else(PoisonError::into_inner);
    ids.retain(|_, activity| is_recent(activity, idle, now));
    if ids.contains_key(&id) {
        return None;
    }
    ids.insert(id, Activity::Held);
    Some(Guard {
        id,
        previous: None,
        record_activity: true,
    })
}

#[cfg(test)]
pub(crate) fn finished_at(id: u64) -> Option<Instant> {
    match HELD
        .ids
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .get(&id)
    {
        Some(Activity::Finished(at)) => Some(*at),
        _ => None,
    }
}

#[cfg(test)]
pub(crate) fn set_finished_at_for_test(id: u64, at: Instant) {
    HELD.ids
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .insert(id, Activity::Finished(at));
}

impl Drop for Guard {
    fn drop(&mut self) {
        let mut ids = HELD.ids.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(at) = self.record_activity.then(Instant::now).or(self.previous) {
            ids.insert(self.id, Activity::Finished(at));
        } else {
            ids.remove(&self.id);
        }
        HELD.freed.notify_all();
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::time::Duration;

    use serde_json::json;

    use super::*;

    #[test]
    fn only_changes_of_an_instances_processes_hold_it() {
        let i = json!({"instance_id": 7, "process_id": 3});
        assert_eq!(instance_of(action::INSTANCE_DEPLOY, &i), Some(7));
        assert_eq!(instance_of(action::PROCESS_CREATE, &i), Some(7));
        assert_eq!(instance_of(action::PROCESS_STOP, &i), Some(7));
        assert_eq!(
            instance_of(action::INSTANCE_CONNECTION_ENVIRONMENT, &i),
            Some(7)
        );
        assert_eq!(instance_of(action::INSTANCE_SYNC_ENVIRONMENT, &i), Some(7));
        assert_eq!(
            instance_of(action::INSTANCE_RELEASE_ENVIRONMENT, &i),
            Some(7)
        );
        assert_eq!(instance_of(action::INSTANCE_ROLLBACK, &i), Some(7));
        assert_eq!(
            instance_of(action::INSTANCE_SPLIT_WORKER_PREPARE, &i),
            Some(7)
        );
        assert_eq!(instance_of(action::INSTANCE_SPLIT_WEB_DEPLOY, &i), Some(7));
        assert_eq!(
            instance_of(action::INSTANCE_SPLIT_WORKER_CUTOVER, &i),
            Some(7)
        );
        // Power, transfer and Schedule changes hold the Instance too, so a visit's wake never runs beside an export.
        for kind in [
            action::INSTANCE_SLEEP,
            action::INSTANCE_SLEEP_FROZEN,
            action::INSTANCE_WAKE,
            action::INSTANCE_TRANSFER_EXPORT,
            action::INSTANCE_TRANSFER_IMPORT,
            action::INSTANCE_TRANSFER_PUBLISH_CONN,
            action::INSTANCE_TRANSFER_RESTORE,
            action::SCHEDULE_CREATE,
            action::SCHEDULE_ENABLE,
            action::SCHEDULE_DISABLE,
            action::SCHEDULE_RUN,
            action::SCHEDULE_DESTROY,
            action::SCHEDULE_INSTALL_INSTANCE_DEFINITIONS,
        ] {
            assert_eq!(instance_of(kind, &i), Some(7), "{kind}");
        }
        // A production transfer's orders hold the Instance as a development one's do: no deploy, rollback,
        // environment, Process or Schedule change runs beside its drain, import or restore.
        let production =
            json!({"flavor": "production", "instance_id": 7, "transfer": "op-transfer-1"});
        for kind in [
            action::INSTANCE_TRANSFER_EXPORT,
            action::INSTANCE_TRANSFER_IMPORT,
            action::INSTANCE_TRANSFER_RESTORE,
        ] {
            assert_eq!(instance_of(kind, &production), Some(7), "{kind}");
        }
        // A node's own Process and a read hold nothing.
        assert_eq!(
            instance_of(action::PROCESS_CREATE, &json!({"process_id": 3})),
            None
        );
        assert_eq!(instance_of(action::INSTANCE_LOGS, &i), None);
    }

    #[test]
    fn a_bounded_hold_gives_up_on_a_long_order_and_takes_a_freed_instance() {
        // `instance.exec` takes this hold itself, so dispatch does not wait for it.
        assert_eq!(
            instance_of(action::INSTANCE_EXEC, &json!({"instance_id": 7})),
            None
        );
        let id = 900_007;
        let order = hold(id);
        assert!(hold_within(id, Duration::from_millis(50)).is_none());
        let waiting =
            std::thread::spawn(move || hold_within(id, Duration::from_secs(30)).is_some());
        std::thread::sleep(Duration::from_millis(50));
        drop(order);
        assert!(waiting.join().unwrap());
    }

    #[test]
    fn a_busy_or_recent_instance_cannot_be_held_for_idle_sleep() {
        let id = 900_003;
        let idle = Duration::from_secs(3600);
        let order = hold(id);
        assert!(try_hold_idle(id, idle).is_none());
        drop(order);
        assert!(try_hold_idle(id, idle).is_none());
        assert!(try_hold_idle(900_004, idle).is_some());
    }

    #[test]
    fn a_power_transition_can_preserve_idle_time() {
        let id = 900_005;
        let idle = Duration::from_secs(3600);
        let mut sleep = try_hold_idle(id, idle).unwrap();
        sleep.preserve_activity();
        drop(sleep);
        let mut wake = hold(id);
        assert!(try_hold_idle(id, idle).is_none());
        wake.preserve_activity();
        drop(wake);
        assert!(try_hold_idle(id, idle).is_some());
    }

    #[test]
    fn try_hold_blocks_only_while_actively_held_and_preserves_activity() {
        let id = 900_006;
        let idle = Duration::from_secs(3600);
        let active = hold(id);
        assert!(try_hold(id).is_none());
        drop(active);
        // Inside idle window: try_hold_idle refuses, but try_hold (for startup recovery) succeeds.
        assert!(try_hold_idle(id, idle).is_none());
        let mut recovery = try_hold(id).expect("recovery acquires unheld instance");
        recovery.preserve_activity();
        drop(recovery);
        // Prior activity timestamp was preserved.
        assert!(try_hold_idle(id, idle).is_none());
    }

    #[test]
    fn a_second_order_of_the_instance_waits_and_another_instance_does_not() {
        // Ids no other test uses: the set is shared by the whole process.
        let first = hold(900_001);
        let done = Arc::new(AtomicBool::new(false));
        let waiter = {
            let done = Arc::clone(&done);
            std::thread::spawn(move || {
                let _second = hold(900_001);
                done.store(true, Ordering::SeqCst);
            })
        };
        drop(hold(900_002));
        std::thread::sleep(Duration::from_millis(100));
        assert!(
            !done.load(Ordering::SeqCst),
            "the second order ran while the first held the Instance"
        );
        drop(first);
        waiter.join().unwrap();
        assert!(done.load(Ordering::SeqCst));
    }

    #[test]
    fn hold_preserving_activity_preserves_prior_timestamp_protects_in_flight_and_honors_cutoff() {
        let idle = Duration::from_secs(3600);

        // 1. An idle Instance with no prior activity stays idle across repeated maintenance holds,
        //    including early/error returns.
        let idle_id = 900_010;
        let run_maintenance = |fail: bool| -> Result<(), &'static str> {
            let _guard = hold_preserving_activity(idle_id);
            assert!(try_hold_idle(idle_id, idle).is_none());
            assert!(try_hold(idle_id).is_none());
            if fail {
                return Err("transient failure");
            }
            Ok(())
        };
        assert!(run_maintenance(false).is_ok());
        assert!(run_maintenance(true).is_err());
        assert_eq!(finished_at(idle_id), None);
        assert!(try_hold_idle(idle_id, idle).is_some());

        // 2. While held, mutual exclusion blocks concurrent orders until maintenance finishes.
        let busy_id = 900_011;
        let maint = hold_preserving_activity(busy_id);
        let done = Arc::new(AtomicBool::new(false));
        let waiter = {
            let done = Arc::clone(&done);
            std::thread::spawn(move || {
                let _order = hold(busy_id);
                done.store(true, Ordering::SeqCst);
            })
        };
        std::thread::sleep(Duration::from_millis(50));
        assert!(
            !done.load(Ordering::SeqCst),
            "concurrent order entered while maintenance held the Instance"
        );
        assert!(try_hold_idle(busy_id, idle).is_none());
        drop(maint);
        waiter.join().unwrap();
        assert!(done.load(Ordering::SeqCst));
        // The real order that ran after maintenance DOES record activity and delays idle sleep.
        assert!(finished_at(busy_id).is_some());
        assert!(try_hold_idle(busy_id, idle).is_none());

        // 3. A previous real activity timestamp survives recurring maintenance verbatim and expires
        //    at the exact configured idle cutoff.
        let active_id = 900_012;
        drop(hold(active_id));
        let recorded = finished_at(active_id).expect("real order records activity");
        for fail in [false, true, false] {
            let outcome: Result<(), &'static str> = (|| {
                let _guard = hold_preserving_activity(active_id);
                assert!(try_hold_idle(active_id, idle).is_none());
                if fail {
                    return Err("error");
                }
                Ok(())
            })();
            assert_eq!(outcome.is_err(), fail);
            assert_eq!(
                finished_at(active_id),
                Some(recorded),
                "maintenance must neither advance nor erase prior real activity"
            );
        }
        assert!(
            try_hold_idle(active_id, idle).is_none(),
            "recent real activity delays idle sleep"
        );
        assert!(is_recent(
            &Activity::Finished(recorded),
            idle,
            recorded + Duration::from_secs(3599),
        ));
        assert!(!is_recent(
            &Activity::Finished(recorded),
            idle,
            recorded + idle,
        ));

        // 4. When monotonic clock allows constructing a pre-cutoff timestamp, try_hold_idle acquires
        //    the Instance right after recurring maintenance (neither advanced to `now` nor blocked).
        let expired_id = 900_013;
        if let Some(expired) = Instant::now().checked_sub(idle + Duration::from_secs(1)) {
            set_finished_at_for_test(expired_id, expired);
            drop(hold_preserving_activity(expired_id));
            assert!(
                try_hold_idle(expired_id, idle).is_some(),
                "default must sleep once prior activity passes the configured cutoff despite maintenance"
            );
        }
    }
}
