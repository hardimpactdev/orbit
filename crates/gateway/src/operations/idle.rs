//! The idle sleep of development containers, run by the Gateway once per sleep interval.
//!
//! Each run asks every node that hosts development Instances for their last visits (`instance.activity`, a call the
//! agent answers from its Caddy's per-host request counters) and for the Instances it keeps asleep. That one read per
//! interval is the only periodic one: a wake on a visit needs no Gateway, and the agent tells the Gateway about it
//! ([`crate::power_notices`]). The run first lets the Gateway's `power` follow the node's sleeping set, which corrects a
//! notice that never arrived, then starts `instance.sleep` for each Instance idle for a whole window, at most
//! [`SLEEPS_PER_RUN`] per run.
//!
//! An Instance stays awake while it is production, on the never-sleep list, not active, held by an Operation, without a
//! site on its node, visited within the window, or changed by one of its own Operations within the window (a wake, a
//! deploy). Nothing sleeps by itself until `ORBIT_HIBERNATION_CONTAINER_SLEEP` is `true`.

use std::collections::BTreeMap;
use std::time::Duration;

use chrono::{DateTime, Utc};
use orbit_proto::PowerState;
use orbit_proto::rpc::{ActivityReply, InstanceActivity};

use super::{instances as ops, power};
use crate::{
    AppState,
    db::{
        self,
        instances::{self as idb, Instance},
    },
};

/// Sleeps one run starts at most; the rest wait for the next run.
pub const SLEEPS_PER_RUN: usize = 5;

/// When development containers sleep.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Settings {
    /// `ORBIT_HIBERNATION_CONTAINER_SLEEP` (`true` or `false`, default `false`): whether idle containers sleep.
    pub enabled: bool,
    /// `ORBIT_HIBERNATION_IDLE_SECONDS` (default 3,600): how long a container is idle before it sleeps.
    pub idle_seconds: i64,
    /// `ORBIT_HIBERNATION_SWEEP_SECONDS` (default 600, at least 60): the sleep interval, how often the run reads.
    pub sweep: Duration,
    /// `ORBIT_HIBERNATION_CONTAINER_NEVER_SLEEP`: comma-separated Instance ids that never sleep by themselves.
    pub never_sleep: Vec<i64>,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            enabled: false,
            idle_seconds: 3600,
            sweep: Duration::from_secs(600),
            never_sleep: Vec::new(),
        }
    }
}

impl Settings {
    /// The settings from `var` (the environment).
    pub fn from_env(var: impl Fn(&str) -> Option<String>) -> anyhow::Result<Self> {
        let defaults = Self::default();
        let enabled = match var("ORBIT_HIBERNATION_CONTAINER_SLEEP").as_deref() {
            None | Some("" | "false") => false,
            Some("true") => true,
            Some(_) => anyhow::bail!("ORBIT_HIBERNATION_CONTAINER_SLEEP must be true or false"),
        };
        let seconds = |name: &str, default: u64, least: u64| -> anyhow::Result<u64> {
            match var(name) {
                None => Ok(default),
                Some(v) => v
                    .trim()
                    .parse::<u64>()
                    .ok()
                    .filter(|s| *s >= least)
                    .ok_or_else(|| {
                        anyhow::anyhow!("{name} must be a number of seconds from {least}")
                    }),
            }
        };
        let idle = seconds(
            "ORBIT_HIBERNATION_IDLE_SECONDS",
            defaults.idle_seconds.unsigned_abs(),
            1,
        )?;
        let sweep = seconds(
            "ORBIT_HIBERNATION_SWEEP_SECONDS",
            defaults.sweep.as_secs(),
            60,
        )?;
        let never_sleep = var("ORBIT_HIBERNATION_CONTAINER_NEVER_SLEEP")
            .unwrap_or_default()
            .split(',')
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(|s| {
                s.parse::<i64>().ok().filter(|id| *id > 0).ok_or_else(|| {
                    anyhow::anyhow!(
                        "ORBIT_HIBERNATION_CONTAINER_NEVER_SLEEP must be comma-separated Instance ids"
                    )
                })
            })
            .collect::<anyhow::Result<_>>()?;
        Ok(Self {
            enabled,
            idle_seconds: i64::try_from(idle)?,
            sweep: Duration::from_secs(sweep),
            never_sleep,
        })
    }
}

/// What one run does with one Instance.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Decision {
    Sleep,
    /// The reason the Instance stays awake.
    Skip(&'static str),
}

/// What the run knows about one Instance.
#[derive(Debug, Clone, Copy, Default)]
pub struct Evidence {
    /// Its last visit, from its node; `None` when the node serves no site of it.
    pub last_visit: Option<i64>,
    /// When its newest Operation other than a sleep ended.
    pub last_operation: Option<DateTime<Utc>>,
    /// An Operation holds it now.
    pub busy: bool,
}

/// Whether `i` sleeps now.
pub fn decide(i: &Instance, settings: &Settings, now: DateTime<Utc>, e: &Evidence) -> Decision {
    let recent = |at: i64| now.timestamp() - at < settings.idle_seconds;
    match () {
        () if i.is_production() => Decision::Skip("not_development"),
        () if settings.never_sleep.contains(&i.id) => Decision::Skip("never_sleep"),
        () if i.status != idb::status::ACTIVE => Decision::Skip("not_active"),
        () if i.power == idb::power::ASLEEP => Decision::Skip("asleep"),
        () if e.busy => Decision::Skip("busy"),
        () => match e.last_visit {
            None => Decision::Skip("no_site"),
            Some(at) if recent(at) => Decision::Skip("http_active"),
            Some(_) if e.last_operation.is_some_and(|t| recent(t.timestamp())) => {
                Decision::Skip("operation_recent")
            }
            Some(_) if !settings.enabled => Decision::Skip("off"),
            Some(_) => Decision::Sleep,
        },
    }
}

/// Runs the idle check once per sleep interval until the Gateway stops. A run that fails is logged; the next one reads
/// again.
pub async fn run(state: AppState) {
    let mut tick = tokio::time::interval(state.hibernation.sweep);
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        tick.tick().await;
        let decisions = sweep(&state, Utc::now()).await;
        let slept = decisions
            .iter()
            .filter(|(_, d)| *d == Decision::Sleep)
            .count();
        if slept > 0 {
            tracing::info!(slept, "idle check started sleeps");
        }
    }
}

/// One run: answers the decision for each development Instance whose node answered.
pub async fn sweep(state: &AppState, now: DateTime<Utc>) -> Vec<(i64, Decision)> {
    let instances = match idb::list(&idb::Filter::default(), usize::MAX >> 1).await {
        Ok(all) => all,
        Err(err) => {
            tracing::warn!(%err, "idle check: read Instances");
            return Vec::new();
        }
    };
    let mut nodes: BTreeMap<String, Vec<Instance>> = BTreeMap::new();
    for i in instances
        .into_iter()
        .filter(|i| !i.is_production() && i.container.is_some())
    {
        nodes.entry(i.node.clone()).or_default().push(i);
    }
    let mut decisions = Vec::new();
    let mut sleeps = 0;
    for (node, list) in nodes {
        let call = InstanceActivity {
            instance_ids: list.iter().map(|i| i.id.unsigned_abs()).collect(),
        };
        let reply = match super::call(state, &node, &call).await {
            Ok(reply) => reply,
            Err(err) => {
                tracing::debug!(%node, %err, "idle check: node did not answer");
                continue;
            }
        };
        for mut i in list {
            let busy = ops::busy(i.id, &ops::busy_kinds()).await;
            follow_node(state, &mut i, &reply, busy).await;
            let evidence = Evidence {
                last_visit: reply.last_visit.get(&i.id.unsigned_abs()).copied(),
                last_operation: db::last_instance_operation(i.id, power::SLEEP)
                    .await
                    .unwrap_or_default(),
                busy,
            };
            let mut decision = decide(&i, &state.hibernation, now, &evidence);
            if decision == Decision::Sleep {
                if sleeps >= SLEEPS_PER_RUN {
                    decision = Decision::Skip("next_run");
                } else if let Err(err) =
                    crate::api::instances::power::start(state, &i.id.to_string(), power::SLEEP)
                        .await
                {
                    tracing::info!(instance = i.id, error = ?err, "idle check: sleep refused");
                    decision = Decision::Skip("refused");
                } else {
                    sleeps += 1;
                }
            }
            decisions.push((i.id, decision));
        }
    }
    decisions
}

/// Lets `i`'s recorded `power` follow its node's sleeping set while no Operation holds it: a visit woke it and its
/// notice was lost, or the Gateway lost a sleep's answer.
async fn follow_node(state: &AppState, i: &mut Instance, reply: &ActivityReply, busy: bool) {
    if busy || i.status != idb::status::ACTIVE {
        return;
    }
    let sleeping = reply.sleeping.contains(&i.id.unsigned_abs());
    let (observed, power) = if sleeping {
        (PowerState::Asleep, idb::power::ASLEEP)
    } else {
        (PowerState::Awake, idb::power::AWAKE)
    };
    if i.power == power {
        return;
    }
    match power::follow_node(state, i.id, &i.node, observed).await {
        Ok(()) => power.clone_into(&mut i.power),
        Err(err) => tracing::warn!(instance = i.id, %err, "idle check: record power"),
    }
}

#[cfg(test)]
mod tests;
