//! Each agent sleeps its routed idle Instances from Caddy's per-host counters.

use std::{collections::BTreeMap, sync::Arc, time::Duration};

use orbit_proto::{IdleSleepReply, IdleSleepRequest, PowerState, subject};

use orbit_caddy::{
    State,
    metrics::{self, Activity},
};

use crate::executor::{Context, instance};

/// Maximum slow freezes started in one sweep.
const SLEEPS_PER_RUN: usize = 5;

/// When Instance containers sleep.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Settings {
    /// `ORBIT_HIBERNATION_CONTAINER_SLEEP` (`true` or `false`, default `false`): whether idle containers sleep.
    pub enabled: bool,
    /// `ORBIT_HIBERNATION_IDLE_SECONDS` (default 3,600): how long a container is idle before it sleeps.
    pub idle_seconds: i64,
    /// `ORBIT_HIBERNATION_SWEEP_SECONDS` (default 600, at least 60): the sleep interval, how often the run reads.
    pub sweep: Duration,
    /// `ORBIT_HIBERNATION_CONTAINER_NEVER_SLEEP`: comma-separated Instance ids that never sleep by themselves.
    pub never_sleep: Vec<u64>,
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
                s.parse::<u64>().ok().filter(|id| *id > 0).ok_or_else(|| {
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

#[derive(Default)]
struct Watch {
    http: Activity,
    /// An Instance must have had a local site for an entire idle window.
    routed_since: BTreeMap<u64, (String, i64)>,
}

impl Watch {
    fn candidates(
        &mut self,
        settings: &Settings,
        state: &State,
        counts: &BTreeMap<String, u64>,
        now: i64,
    ) -> Vec<(u64, String, bool)> {
        self.http.sample(counts, now);
        let mut routes = BTreeMap::<u64, (&str, bool, Vec<&str>)>::new();
        for site in state.sites.values() {
            if let Some(id) = site.instance()
                && let Some(address) = state.idle_address(site)
            {
                routes
                    .entry(id)
                    .or_insert_with(|| (address, site.release.is_some(), Vec::new()))
                    .2
                    .push(&site.domain);
            }
        }
        self.routed_since.retain(|id, _| routes.contains_key(id));
        let mut idle = Vec::new();
        for (id, (address, production, hosts)) in routes {
            let watch = self
                .routed_since
                .entry(id)
                .or_insert_with(|| (address.to_owned(), now));
            if watch.0 != address {
                *watch = (address.to_owned(), now);
            }
            let last = self.http.last_visit(hosts).unwrap_or(now).max(watch.1);
            if now.saturating_sub(last) >= settings.idle_seconds
                && !state.sleeping.contains_key(&id)
                && !settings.never_sleep.contains(&id)
            {
                idle.push((id, address.to_owned(), production));
            }
        }
        idle
    }
}

async fn eligible(ctx: &Context, id: u64) -> bool {
    let Some(nats) = &ctx.nats else {
        return false;
    };
    let Ok(payload) = serde_json::to_vec(&IdleSleepRequest {
        idle_instance_id: id,
    }) else {
        return false;
    };
    let reply = tokio::time::timeout(
        Duration::from_secs(3),
        nats.client.request(
            subject::power(&ctx.subject_prefix, &ctx.node),
            payload.into(),
        ),
    )
    .await;
    matches!(reply, Ok(Ok(reply)) if serde_json::from_slice::<IdleSleepReply>(&reply.payload)
        .is_ok_and(|reply| reply.eligible))
}

pub async fn run(ctx: Arc<Context>, settings: Settings) {
    if !settings.enabled {
        std::future::pending::<()>().await;
        return;
    }
    let mut tick = tokio::time::interval(settings.sweep);
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let started = std::time::Instant::now();
    let mut watch = Watch::default();
    loop {
        tick.tick().await;
        let caddy = crate::executor::roles::caddy::node(&ctx.roles);
        let sample = async {
            let held = caddy.hold().await?;
            if !held
                .state()
                .sites
                .values()
                .any(|site| site.instance().is_some())
            {
                watch = Watch::default();
                return Ok(Vec::new());
            }
            let text = tokio::time::timeout(Duration::from_secs(5), caddy.admin().metrics())
                .await
                .map_err(|error| error.to_string())?
                .map_err(|error| error.to_string())?;
            let now =
                i64::try_from(started.elapsed().as_secs()).map_err(|error| error.to_string())?;
            Ok::<_, String>(watch.candidates(
                &settings,
                held.state(),
                &metrics::requests_per_host(&text),
                now,
            ))
        };
        let candidates = match sample.await {
            Ok(candidates) => candidates,
            Err(error) => {
                watch = Watch::default();
                tracing::warn!(%error, "read Instance activity");
                continue;
            }
        };
        let mut slept = 0;
        let idle = Duration::from_secs(settings.idle_seconds.unsigned_abs());
        for (id, address, production) in candidates {
            if !eligible(&ctx, id).await {
                continue;
            }
            // While the agent's restart is next, the sleep is left for the restarted agent.
            let Some(_hold) = ctx.running.hold() else {
                break;
            };
            let local = Arc::clone(&ctx);
            match tokio::task::spawn_blocking(move || {
                instance::sleep_idle(&local, id, idle, address, production)
            })
            .await
            {
                Ok(Ok(Some(at))) => {
                    super::notify(&ctx, id, PowerState::Asleep, at);
                    slept += 1;
                    if slept >= SLEEPS_PER_RUN {
                        break;
                    }
                }
                Ok(Ok(None)) => {}
                Ok(Err(error)) => tracing::warn!(instance_id = id, %error, "idle sleep failed"),
                Err(error) => tracing::error!(instance_id = id, %error, "idle sleep task failed"),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use orbit_caddy::{Dial, Site};
    use serde_json::json;

    #[test]
    fn a_full_idle_window_is_required_for_an_awake_development_site() {
        let site = |id, domain, target| {
            let mut site = json!({"id": id, "domain": domain, "publication": "private"});
            if let Some(instance) = target {
                site["instance_id"] = json!(instance);
                site["upstream"] = json!("http://10.0.4.2:8080");
            } else {
                site["release"] = json!(99);
            }
            serde_json::from_value::<Site>(site).unwrap()
        };
        let state = State {
            sites: BTreeMap::from([
                (1, site(1, "idle.orbit", Some(1))),
                (2, site(2, "recent.orbit", Some(2))),
                (3, site(3, "always.orbit", Some(3))),
                (4, site(4, "prod.orbit", None)),
                (5, site(5, "asleep.orbit", Some(5))),
            ]),
            sleeping: BTreeMap::from([(5, Dial::unix("/run/orbit/wake.sock"))]),
            releases: BTreeMap::from([(99, Dial::http("10.0.4.99:8080"))]),
            ..State::default()
        };
        let settings = Settings {
            idle_seconds: 10,
            never_sleep: vec![3],
            ..Settings::default()
        };
        let mut watch = Watch::default();
        assert!(
            watch
                .candidates(&settings, &state, &BTreeMap::new(), 100)
                .is_empty()
        );
        let visits = BTreeMap::from([("recent.orbit".to_owned(), 1)]);
        assert!(watch.candidates(&settings, &state, &visits, 109).is_empty());
        assert_eq!(
            watch.candidates(&settings, &state, &visits, 110),
            [
                (1, "10.0.4.2".into(), false),
                (99, "10.0.4.99:8080".into(), true)
            ]
        );
    }
}
