//! Idle container sleep sweeper and due-Schedule wake loop (Orbit ADR 0261, ADR 0265).
//!
//! Ported from `branch:apps/gateway-rust/src/instance_sleep.rs` (skip-reason ordering and swap-full
//! cooldown) and `apps/gateway/app/Actions/Hibernation/SweepIdleAppDevRuntimesAction.php`.
//!
//! - [`run_sweep`] periodically asks each online node for `instance.activity` (Caddy access-log
//!   mtimes, present asleep markers, and active Schedule services), reconciles rebooted Instances
//!   whose asleep marker disappeared, and sleeps idle Instances.
//! - [`run_schedule_wake`] periodically checks asleep production Instances for due enabled
//!   Schedules (`calendar::is_due`) and wakes live without resetting HTTP activity.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use chrono::{DateTime, TimeDelta, Utc};
use orbit_proto::action;
use serde_json::{Value, json};

use super::{calendar, instances as instance_ops, is_online, power, send_action};
use crate::{
    AppState,
    db::{
        self,
        instances::{self as idb, AttachedNodeService, Instance, WakeActivity},
        schedules::{self as sdb, desired as schedule_desired, status as schedule_status},
    },
};

pub const DEFAULT_IDLE_SECONDS: i64 = 3600;
pub const DEFAULT_SWEEP_SECONDS: u64 = 600;
pub const DEFAULT_SCHEDULE_TICK_SECONDS: u64 = 15;

/// Runtime configuration for idle container sleep and schedule wake.
#[derive(Debug, Clone)]
pub struct HibernationConfig {
    /// Whether automatic idle sleep is enabled (`ORBIT_HIBERNATION_CONTAINER_SLEEP`).
    pub enabled: bool,
    /// Idle window in seconds before a container sleeps (`ORBIT_HIBERNATION_IDLE_SECONDS`).
    pub idle_seconds: i64,
    /// Interval in seconds between idle sweeps (`ORBIT_HIBERNATION_SWEEP_SECONDS`).
    pub sweep_seconds: u64,
    /// Interval in seconds between due-Schedule wake checks (`ORBIT_HIBERNATION_SCHEDULE_TICK_SECONDS`).
    pub schedule_tick_seconds: u64,
}

impl Default for HibernationConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            idle_seconds: DEFAULT_IDLE_SECONDS,
            sweep_seconds: DEFAULT_SWEEP_SECONDS,
            schedule_tick_seconds: DEFAULT_SCHEDULE_TICK_SECONDS,
        }
    }
}

impl HibernationConfig {
    /// Parses `ORBIT_HIBERNATION_CONTAINER_SLEEP`: `"true"`, `"1"`, `"on"`, `"without_t3"` enable sleep;
    /// `"false"`, `"0"`, `"off"` disable it.
    pub fn parse_enabled(raw: &str) -> Result<bool, String> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "true" | "1" | "on" | "without_t3" => Ok(true),
            "false" | "0" | "off" => Ok(false),
            _ => Err(format!(
                "ORBIT_HIBERNATION_CONTAINER_SLEEP must be true, without_t3, or false (got {raw:?})"
            )),
        }
    }
}

/// Shared hibernation runtime state: configuration and per-Instance `swap_full` cooldowns.
#[derive(Clone)]
pub struct HibernationState {
    pub config: HibernationConfig,
    swap_full_until: Arc<Mutex<HashMap<i64, DateTime<Utc>>>>,
}

impl HibernationState {
    pub fn new(config: HibernationConfig) -> Self {
        Self {
            config,
            swap_full_until: Arc::new(Mutex::new(HashMap::new())),
        }
    }

    /// Suppresses idle sleep for Instance `id` for one full idle window after a `swap_full` failure (ADR 0265).
    pub fn record_swap_full(&self, id: i64, now: DateTime<Utc>) {
        let until = now + TimeDelta::seconds(self.config.idle_seconds.max(60));
        self.swap_full_until
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(id, until);
    }

    pub fn is_swap_full_cooling(&self, id: i64, now: DateTime<Utc>) -> bool {
        self.swap_full_until
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(&id)
            .is_some_and(|until| *until > now)
    }

    pub fn clear_swap_full(&self, id: i64) {
        self.swap_full_until
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(&id);
    }
}

/// Why an Instance was not put to sleep in this sweep (ordered per Orbit ADR 0265).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SkipReason {
    Off,
    NotLive,
    NotActive,
    AlreadyAsleep,
    NeverSleep,
    KeepAlive,
    Busy,
    SwapFull,
    Active,
}

/// Pure sweep decision for one Instance.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SleepDecision {
    Sleep,
    Skip(SkipReason),
}

/// Inputs for [`evaluate_sleep`].
#[derive(Debug, Clone)]
pub struct SleepCandidate<'a> {
    pub enabled: bool,
    pub instance: &'a Instance,
    pub node_services: &'a [AttachedNodeService],
    pub keep_alive: bool,
    pub busy_operation: bool,
    pub active_schedule: bool,
    pub swap_full_cooling: bool,
    /// Modification time of the Instance's Caddy access log (UTC), if present.
    pub last_http_visit: Option<DateTime<Utc>>,
}

/// Evaluates whether an Instance should sleep right now (ADR 0265 reason order).
pub fn evaluate_sleep(
    c: &SleepCandidate<'_>,
    now: DateTime<Utc>,
    idle_seconds: i64,
) -> SleepDecision {
    if !c.enabled {
        return SleepDecision::Skip(SkipReason::Off);
    }
    let has_runtime = if c.instance.is_production() {
        c.instance.release_live.is_some()
    } else {
        c.instance.container.is_some()
    };
    if !has_runtime {
        return SleepDecision::Skip(SkipReason::NotLive);
    }
    if c.instance.status != idb::status::ACTIVE {
        return SleepDecision::Skip(SkipReason::NotActive);
    }
    if c.instance.power == idb::power::ASLEEP {
        return SleepDecision::Skip(SkipReason::AlreadyAsleep);
    }
    if idb::effective_never_sleep(c.instance.never_sleep, c.node_services) {
        return SleepDecision::Skip(SkipReason::NeverSleep);
    }
    if c.keep_alive {
        return SleepDecision::Skip(SkipReason::KeepAlive);
    }
    if c.busy_operation || c.active_schedule {
        return SleepDecision::Skip(SkipReason::Busy);
    }
    if c.swap_full_cooling {
        return SleepDecision::Skip(SkipReason::SwapFull);
    }
    // Activity is the latest of HTTP access log, last wake that counted as activity, or creation.
    // A Schedule wake uses WakeActivity::Preserve, so it never advances `last_woken_at`.
    let last_activity = [
        c.last_http_visit,
        c.instance.last_woken_at,
        Some(c.instance.created_at),
    ]
    .into_iter()
    .flatten()
    .max()
    .unwrap_or(c.instance.created_at);
    let cutoff = now - TimeDelta::seconds(idle_seconds);
    if last_activity > cutoff {
        return SleepDecision::Skip(SkipReason::Active);
    }
    SleepDecision::Sleep
}

/// Summary of one [`sweep_once`] pass.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct SweepReport {
    pub slept: Vec<i64>,
    pub reconciled_awake: Vec<i64>,
    pub skipped: Vec<(i64, SkipReason)>,
}

/// Runs one idle sleep sweep across all online nodes.
pub async fn sweep_once(state: &AppState, now: DateTime<Utc>) -> SweepReport {
    let mut report = SweepReport::default();
    let cfg = &state.hibernation.config;
    let Ok(instances) = idb::list_active_for_sweep().await else {
        tracing::warn!("hibernation sweep: failed to list active instances");
        return report;
    };
    if !cfg.enabled {
        for i in instances {
            report.skipped.push((i.id, SkipReason::Off));
        }
        return report;
    }

    let mut by_node: BTreeMap<String, Vec<Instance>> = BTreeMap::new();
    for i in instances {
        by_node.entry(i.node.clone()).or_default().push(i);
    }
    let holding = instance_ops::holding_kinds();

    for (node_name, list) in by_node {
        let online = db::get_node(&node_name)
            .await
            .ok()
            .flatten()
            .is_some_and(|n| is_online(n.last_seen, now));
        if !online {
            continue;
        }
        let instance_ids: Vec<i64> = list.iter().map(|i| i.id).collect();
        let production_ids: Vec<i64> = list
            .iter()
            .filter(|i| {
                i.is_production() && i.release_live.is_some() && i.power != idb::power::ASLEEP
            })
            .map(|i| i.id)
            .collect();
        let activity = match send_action(
            state,
            &node_name,
            action::INSTANCE_ACTIVITY,
            json!({
                "instance_ids": instance_ids,
                "production_ids": production_ids,
            }),
        )
        .await
        {
            Ok(v) => v,
            Err(err) => {
                tracing::debug!(node = %node_name, %err, "hibernation sweep: activity read failed");
                continue;
            }
        };

        let markers: Option<HashSet<i64>> = activity
            .get("asleep_markers")
            .and_then(Value::as_array)
            .map(|arr| arr.iter().filter_map(Value::as_i64).collect());
        let active_schedules: HashSet<i64> = activity
            .get("active_schedules")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(Value::as_i64)
            .collect();

        for mut i in list {
            let busy_op = idb::busy(i.id, &holding).await.unwrap_or(true);
            // Reconcile stale DB `asleep` state if the node rebooted or a lifecycle switch cleared the marker.
            if i.power == idb::power::ASLEEP
                && !busy_op
                && let Some(present) = &markers
                && !present.contains(&i.id)
            {
                if idb::set_power_state(i.id, idb::power::AWAKE, now, WakeActivity::Preserve)
                    .await
                    .is_ok()
                {
                    i.power = idb::power::AWAKE.to_owned();
                    i.slept_at = None;
                    report.reconciled_awake.push(i.id);
                    tracing::info!(instance = i.id, node = %node_name, "reconciled rebooted instance to awake");
                }
            }

            let services = idb::attached_node_services(i.id).await.unwrap_or_default();
            let last_http_visit = activity
                .get("times")
                .and_then(|t| t.get(i.id.to_string()))
                .and_then(Value::as_i64)
                .and_then(|secs| DateTime::from_timestamp(secs, 0));

            let decision = evaluate_sleep(
                &SleepCandidate {
                    enabled: cfg.enabled,
                    instance: &i,
                    node_services: &services,
                    keep_alive: false,
                    busy_operation: busy_op,
                    active_schedule: active_schedules.contains(&i.id),
                    swap_full_cooling: state.hibernation.is_swap_full_cooling(i.id, now),
                    last_http_visit,
                },
                now,
                cfg.idle_seconds,
            );
            match decision {
                SleepDecision::Skip(reason) => {
                    report.skipped.push((i.id, reason));
                }
                SleepDecision::Sleep => {
                    let id = i.id;
                    match super::start(
                        state,
                        &i.node,
                        power::SLEEP,
                        json!({"instance_id": id, "origin": "idle_sweep"}),
                        move |s| power::sleep(s, id),
                    )
                    .await
                    {
                        Ok(_) => {
                            report.slept.push(id);
                            tracing::info!(instance = id, node = %node_name, "started idle sleep");
                        }
                        Err(err) => {
                            tracing::warn!(instance = id, node = %node_name, ?err, "failed to start idle sleep");
                        }
                    }
                }
            }
        }
    }
    report
}

/// Checks asleep production Instances for due enabled Schedules and wakes their live release (ADR 0265).
/// Returns the IDs of Instances woken in this tick.
pub async fn schedule_wake_once(state: &AppState, now: DateTime<Utc>) -> Vec<i64> {
    let mut woken = Vec::new();
    let Ok(asleep) = idb::list_asleep_production().await else {
        tracing::warn!("schedule wake: failed to list asleep production instances");
        return woken;
    };
    if asleep.is_empty() {
        return woken;
    }
    let holding = instance_ops::holding_kinds();

    for i in asleep {
        let online = db::get_node(&i.node)
            .await
            .ok()
            .flatten()
            .is_some_and(|n| is_online(n.last_seen, now));
        if !online {
            continue;
        }
        if idb::busy(i.id, &holding).await.unwrap_or(true) {
            continue;
        }
        let Ok(schedules) = sdb::for_instance(i.id).await else {
            continue;
        };
        let due = schedules.iter().any(|s| {
            if s.status != schedule_status::ACTIVE
                || s.desired_timer_state != schedule_desired::ENABLED
            {
                return false;
            }
            let reference = [s.last_run.last_run_at, i.slept_at, Some(s.created_at)]
                .into_iter()
                .flatten()
                .max()
                .unwrap_or(now);
            calendar::is_due(&s.calendar, reference, now)
        });
        if !due {
            continue;
        }
        match power::wake_for_schedule(state, &i).await {
            Ok(_) => {
                tracing::info!(instance = i.id, node = %i.node, "woke sleeping production live for due Schedule");
                woken.push(i.id);
            }
            Err(err) => {
                tracing::warn!(instance = i.id, node = %i.node, %err, "schedule wake failed");
            }
        }
    }
    woken
}

/// Background loop: sweeps idle Instances every `sweep_seconds`.
pub async fn run_sweep(state: AppState) {
    let secs = state.hibernation.config.sweep_seconds.max(1);
    let mut interval = tokio::time::interval(Duration::from_secs(secs));
    interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    // Skip the immediate startup tick so agents finish heartbeating first.
    interval.tick().await;
    loop {
        interval.tick().await;
        sweep_once(&state, Utc::now()).await;
    }
}

/// Background loop: wakes asleep production Instances when a Schedule is due.
pub async fn run_schedule_wake(state: AppState) {
    let secs = state.hibernation.config.schedule_tick_seconds.max(1);
    let mut interval = tokio::time::interval(Duration::from_secs(secs));
    interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    interval.tick().await;
    loop {
        interval.tick().await;
        schedule_wake_once(&state, Utc::now()).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::instances::AutoDeploy;

    fn prod_instance(now: DateTime<Utc>) -> Instance {
        Instance {
            id: 42,
            project_id: 1,
            node: "n1".into(),
            name: "prod".into(),
            branch: Some("main".into()),
            root: None,
            domain: Some("shop.orbit".into()),
            status: idb::status::ACTIVE.into(),
            container: Some("instance-42-aabbccddeeff".into()),
            address: Some("10.0.0.2".into()),
            starting_commit: Some("a".repeat(40)),
            source_instance_id: None,
            seed_snapshot: None,
            seed_commit: None,
            environment: serde_json::Map::new(),
            created_at: now - TimeDelta::hours(4),
            updated_at: now - TimeDelta::hours(4),
            kind: idb::kind::PRODUCTION.into(),
            candidate_instance_id: Some(1),
            release_live: Some("a".repeat(40)),
            release_old: None,
            release_artifact: Some("sha256:abc".into()),
            deployment_branch: None,
            shared_paths: None,
            auto_deploy: AutoDeploy::default(),
            power: idb::power::AWAKE.into(),
            never_sleep: None,
            last_woken_at: Some(now - TimeDelta::hours(2)),
            slept_at: None,
        }
    }

    #[test]
    fn evaluate_sleep_enforces_adr_0265_reason_ordering() {
        let now = Utc::now();
        let mut i = prod_instance(now);
        let no_services: Vec<AttachedNodeService> = Vec::new();
        let powersync = vec![AttachedNodeService {
            kind: "powersync".into(),
        }];

        // Idle production live sleeps.
        assert_eq!(
            evaluate_sleep(
                &SleepCandidate {
                    enabled: true,
                    instance: &i,
                    node_services: &no_services,
                    keep_alive: false,
                    busy_operation: false,
                    active_schedule: false,
                    swap_full_cooling: false,
                    last_http_visit: Some(now - TimeDelta::seconds(3601)),
                },
                now,
                3600
            ),
            SleepDecision::Sleep
        );

        // 1. Off beats everything.
        assert_eq!(
            evaluate_sleep(
                &SleepCandidate {
                    enabled: false,
                    instance: &i,
                    node_services: &no_services,
                    keep_alive: false,
                    busy_operation: false,
                    active_schedule: false,
                    swap_full_cooling: false,
                    last_http_visit: None,
                },
                now,
                3600
            ),
            SleepDecision::Skip(SkipReason::Off)
        );

        // 2. NotLive (no release_live yet).
        i.release_live = None;
        assert_eq!(
            evaluate_sleep(
                &SleepCandidate {
                    enabled: true,
                    instance: &i,
                    node_services: &no_services,
                    keep_alive: false,
                    busy_operation: false,
                    active_schedule: false,
                    swap_full_cooling: false,
                    last_http_visit: None,
                },
                now,
                3600
            ),
            SleepDecision::Skip(SkipReason::NotLive)
        );
        i.release_live = Some("a".repeat(40));

        // 3. NotActive.
        i.status = idb::status::CREATING.into();
        assert_eq!(
            evaluate_sleep(
                &SleepCandidate {
                    enabled: true,
                    instance: &i,
                    node_services: &no_services,
                    keep_alive: false,
                    busy_operation: false,
                    active_schedule: false,
                    swap_full_cooling: false,
                    last_http_visit: None,
                },
                now,
                3600
            ),
            SleepDecision::Skip(SkipReason::NotActive)
        );
        i.status = idb::status::ACTIVE.into();

        // 4. AlreadyAsleep.
        i.power = idb::power::ASLEEP.into();
        assert_eq!(
            evaluate_sleep(
                &SleepCandidate {
                    enabled: true,
                    instance: &i,
                    node_services: &no_services,
                    keep_alive: false,
                    busy_operation: false,
                    active_schedule: false,
                    swap_full_cooling: false,
                    last_http_visit: None,
                },
                now,
                3600
            ),
            SleepDecision::Skip(SkipReason::AlreadyAsleep)
        );
        i.power = idb::power::AWAKE.into();

        // 5. NeverSleep (explicit OR PowerSync default).
        assert_eq!(
            evaluate_sleep(
                &SleepCandidate {
                    enabled: true,
                    instance: &i,
                    node_services: &powersync,
                    keep_alive: false,
                    busy_operation: false,
                    active_schedule: false,
                    swap_full_cooling: false,
                    last_http_visit: None,
                },
                now,
                3600
            ),
            SleepDecision::Skip(SkipReason::NeverSleep)
        );
        // Explicit never_sleep = false overrides PowerSync default.
        i.never_sleep = Some(false);
        assert_eq!(
            evaluate_sleep(
                &SleepCandidate {
                    enabled: true,
                    instance: &i,
                    node_services: &powersync,
                    keep_alive: false,
                    busy_operation: false,
                    active_schedule: false,
                    swap_full_cooling: false,
                    last_http_visit: None,
                },
                now,
                3600
            ),
            SleepDecision::Sleep
        );
        i.never_sleep = None;

        // 6. KeepAlive.
        assert_eq!(
            evaluate_sleep(
                &SleepCandidate {
                    enabled: true,
                    instance: &i,
                    node_services: &no_services,
                    keep_alive: true,
                    busy_operation: false,
                    active_schedule: false,
                    swap_full_cooling: false,
                    last_http_visit: None,
                },
                now,
                3600
            ),
            SleepDecision::Skip(SkipReason::KeepAlive)
        );

        // 7. Busy (holding op OR active schedule service).
        assert_eq!(
            evaluate_sleep(
                &SleepCandidate {
                    enabled: true,
                    instance: &i,
                    node_services: &no_services,
                    keep_alive: false,
                    busy_operation: false,
                    active_schedule: true,
                    swap_full_cooling: false,
                    last_http_visit: None,
                },
                now,
                3600
            ),
            SleepDecision::Skip(SkipReason::Busy)
        );

        // 8. SwapFull.
        assert_eq!(
            evaluate_sleep(
                &SleepCandidate {
                    enabled: true,
                    instance: &i,
                    node_services: &no_services,
                    keep_alive: false,
                    busy_operation: false,
                    active_schedule: false,
                    swap_full_cooling: true,
                    last_http_visit: None,
                },
                now,
                3600
            ),
            SleepDecision::Skip(SkipReason::SwapFull)
        );

        // 9. Active (recent HTTP visit).
        assert_eq!(
            evaluate_sleep(
                &SleepCandidate {
                    enabled: true,
                    instance: &i,
                    node_services: &no_services,
                    keep_alive: false,
                    busy_operation: false,
                    active_schedule: false,
                    swap_full_cooling: false,
                    last_http_visit: Some(now - TimeDelta::seconds(1800)),
                },
                now,
                3600
            ),
            SleepDecision::Skip(SkipReason::Active)
        );
    }

    #[test]
    fn container_sleep_env_parser_accepts_orbit_values() {
        assert_eq!(HibernationConfig::parse_enabled("true"), Ok(true));
        assert_eq!(HibernationConfig::parse_enabled("without_t3"), Ok(true));
        assert_eq!(HibernationConfig::parse_enabled("false"), Ok(false));
        assert!(HibernationConfig::parse_enabled("maybe").is_err());
    }
}
