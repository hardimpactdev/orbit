//! Each agent sleeps its idle Instances from Caddy's per-host counters and, for active authoritative
//! development defaults (including headless defaults), sleeps them even when global idle hibernation
//! (`ORBIT_HIBERNATION_CONTAINER_SLEEP`) is disabled.

use std::{
    collections::{BTreeMap, BTreeSet},
    sync::{Arc, Mutex, PoisonError},
    time::{Duration, Instant},
};

use orbit_proto::{
    DefaultIdleSleepRequest, DefaultSleepPolicy, IdleSleepReply, IdleSleepRequest, PowerState, ask,
};

use orbit_caddy::{
    State,
    metrics::{self, Activity},
};

use crate::executor::{Context, instance};

/// How long the Hub may take to say whether an Instance may sleep.
const IDLE_REPLY: Duration = Duration::from_secs(3);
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

/// Tracks recent active user use (visit wakes, explicit wakes, and observed Caddy HTTP traffic growth) so automatic
/// post-refresh default sleep never interrupts an actively used default.
pub struct RecentUse {
    inner: Mutex<RecentState>,
}

struct RecentState {
    epoch: Instant,
    http: Activity,
    explicit_use: BTreeMap<u64, Instant>,
}

impl Default for RecentUse {
    fn default() -> Self {
        Self {
            inner: Mutex::new(RecentState {
                epoch: Instant::now(),
                http: Activity::default(),
                explicit_use: BTreeMap::new(),
            }),
        }
    }
}

impl RecentUse {
    /// Records an active user wake (website visit on `wake.sock` or explicit `instance:wake`).
    pub fn record_use(&self, instance_id: u64) {
        let mut state = self.inner.lock().unwrap_or_else(PoisonError::into_inner);
        state.explicit_use.insert(instance_id, Instant::now());
    }

    /// Feeds a fresh Caddy per-host request sample into the shared HTTP activity tracker.
    pub fn sample_http(&self, counts: &BTreeMap<String, u64>) {
        let mut state = self.inner.lock().unwrap_or_else(PoisonError::into_inner);
        let now = i64::try_from(state.epoch.elapsed().as_secs()).unwrap_or(i64::MAX);
        state.http.sample(counts, now);
    }

    /// Whether `instance_id` has an active explicit/visit wake or observed HTTP traffic growth on `hosts` within `idle`.
    pub fn is_recent(&self, instance_id: u64, hosts: &[String], idle: Duration) -> bool {
        let state = self.inner.lock().unwrap_or_else(PoisonError::into_inner);
        if state
            .explicit_use
            .get(&instance_id)
            .is_some_and(|at| at.elapsed() < idle)
        {
            return true;
        }
        if !hosts.is_empty()
            && let Some(last) = state.http.observed_visit(hosts.iter().map(String::as_str))
        {
            let now = i64::try_from(state.epoch.elapsed().as_secs()).unwrap_or(i64::MAX);
            let idle_secs = i64::try_from(idle.as_secs()).unwrap_or(i64::MAX);
            if now.saturating_sub(last) < idle_secs {
                return true;
            }
        }
        false
    }

    /// Checks whether `instance_id` has recent active use, sampling Caddy's per-host metrics first when it has routed
    /// sites on this node.
    pub fn has_recent_activity(
        &self,
        roles: &crate::executor::roles::Settings,
        instance_id: u64,
        idle: Duration,
    ) -> bool {
        if self.is_recent(instance_id, &[], idle) {
            return true;
        }
        let sampled = orbit_caddy::block_on(async {
            let caddy = crate::executor::roles::caddy::node(roles);
            let hosts: Vec<String> = {
                let Ok(held) = caddy.hold().await else {
                    return Vec::new();
                };
                held.state()
                    .sites
                    .values()
                    .filter(|site| site.instance() == Some(instance_id))
                    .map(|site| site.domain.clone())
                    .collect()
            };
            if hosts.is_empty() {
                return hosts;
            }
            if let Ok(Ok(text)) =
                tokio::time::timeout(Duration::from_secs(2), caddy.admin().metrics()).await
            {
                self.sample_http(&metrics::requests_per_host(&text));
            }
            hosts
        });
        let hosts = sampled.unwrap_or_default();
        self.is_recent(instance_id, &hosts, idle)
    }
}

#[derive(Default)]
struct Watch {
    http: Activity,
    /// An Instance must have had a local site for an entire idle window while awake.
    routed_since: BTreeMap<u64, (String, i64)>,
    /// An unrouted (headless) running development container must stay continuously awake for an entire idle window.
    headless_since: BTreeMap<u64, i64>,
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
        self.routed_since
            .retain(|id, _| routes.contains_key(id) && !state.sleeping.contains_key(id));
        let mut idle = Vec::new();
        for (id, (address, production, hosts)) in routes {
            if state.sleeping.contains_key(&id) {
                continue;
            }
            let watch = self
                .routed_since
                .entry(id)
                .or_insert_with(|| (address.to_owned(), now));
            if watch.0 != address {
                *watch = (address.to_owned(), now);
            }
            let last = self.http.last_visit(hosts).unwrap_or(now).max(watch.1);
            if now.saturating_sub(last) >= settings.idle_seconds
                && !settings.never_sleep.contains(&id)
            {
                idle.push((id, address.to_owned(), production));
            }
        }
        idle
    }

    fn headless_candidates(
        &mut self,
        settings: &Settings,
        state: &State,
        running_dev_ids: &[u64],
        now: i64,
    ) -> Vec<u64> {
        let routed: BTreeSet<u64> = state
            .sites
            .values()
            .filter_map(|site| site.instance())
            .collect();
        let active_headless: BTreeSet<u64> = running_dev_ids
            .iter()
            .copied()
            .filter(|id| !routed.contains(id) && !state.sleeping.contains_key(id))
            .collect();
        self.headless_since
            .retain(|id, _| active_headless.contains(id));
        let mut idle = Vec::new();
        for id in active_headless {
            let since = *self.headless_since.entry(id).or_insert(now);
            if now.saturating_sub(since) >= settings.idle_seconds
                && !settings.never_sleep.contains(&id)
            {
                idle.push(id);
            }
        }
        idle
    }
}

/// Bounded startup recovery retry delays (covering slow Incus/Caddy boot without an unbounded tight loop).
const STARTUP_RECOVERY_BACKOFF: [Duration; 6] = [
    Duration::from_secs(1),
    Duration::from_secs(2),
    Duration::from_secs(5),
    Duration::from_secs(10),
    Duration::from_secs(15),
    Duration::from_secs(30),
];
/// Number of prompt recovery attempts (~3.5 minutes) before falling back to the regular sweep interval.
const STARTUP_RECOVERY_FAST_ATTEMPTS: usize = 12;
/// How often running containers with `boot.autostart=false` are rechecked for newly applied exemptions
/// (such as `PATCH never_sleep: true`). Does no Hub RPC when no running container has `boot.autostart=false`.
const EXEMPT_AUTOSTART_CHECK_INTERVAL: Duration = Duration::from_secs(30);

fn startup_recovery_delay(failed_attempts: usize, sweep: Duration) -> Duration {
    if failed_attempts == 0 {
        return Duration::ZERO;
    }
    if failed_attempts > STARTUP_RECOVERY_FAST_ATTEMPTS {
        return sweep;
    }
    let idx = (failed_attempts - 1).min(STARTUP_RECOVERY_BACKOFF.len() - 1);
    STARTUP_RECOVERY_BACKOFF[idx].min(sweep)
}

async fn query_idle(ctx: &Context, id: u64, default_only: bool) -> Option<IdleSleepReply> {
    let link = ctx.link.as_ref()?;
    let payload = if default_only {
        serde_json::to_vec(&DefaultIdleSleepRequest {
            idle_default_instance_id: id,
        })
    } else {
        serde_json::to_vec(&IdleSleepRequest {
            idle_instance_id: id,
        })
    }
    .ok()?;
    let reply = link.uplink.ask(ask::POWER, payload, IDLE_REPLY).await;
    serde_json::from_slice(&reply.ok()?).ok()
}

async fn eligible(ctx: &Context, id: u64, default_only: bool) -> bool {
    query_idle(ctx, id, default_only)
        .await
        .is_some_and(|reply| reply.eligible)
}

async fn default_sleep_policy(ctx: &Context, id: u64) -> Option<DefaultSleepPolicy> {
    query_idle(ctx, id, true)
        .await
        .and_then(|reply| reply.default_policy)
}

/// Whether a running container with `boot.autostart=false` should have `boot.autostart` cleared back to normal
/// last-power-state semantics: ONLY when explicitly exempted by the Agent's `never_sleep` list or positively
/// confirmed `DefaultSleepPolicy::Exempt` by the Hub — NEVER on `Busy`, `Ineligible`, `Eligible`, or unknown.
fn should_restore_running_autostart(
    id: u64,
    agent_never_sleep: &[u64],
    hub_policy: Option<DefaultSleepPolicy>,
) -> bool {
    agent_never_sleep.contains(&id) || hub_policy == Some(DefaultSleepPolicy::Exempt)
}

async fn reconcile_exempt_running_autostart(ctx: &Arc<Context>, settings: &Settings) {
    let local = Arc::clone(ctx);
    let running =
        match tokio::task::spawn_blocking(move || instance::running_dev_containers(&local.roles))
            .await
        {
            Ok(Ok(containers)) => containers,
            Ok(Err(error)) => {
                tracing::debug!(%error, "list running containers for exempt autostart check");
                return;
            }
            Err(error) => {
                tracing::error!(%error, "exempt autostart check task failed");
                return;
            }
        };
    for container in running {
        if !container.autostart_disabled {
            continue;
        }
        let policy = if settings.never_sleep.contains(&container.id) {
            None
        } else {
            default_sleep_policy(ctx, container.id).await
        };
        if !should_restore_running_autostart(container.id, &settings.never_sleep, policy) {
            continue;
        }
        let Some(_hold) = ctx.running.hold() else {
            break;
        };
        let local = Arc::clone(ctx);
        let project = container.project;
        let id = container.id;
        match tokio::task::spawn_blocking(move || {
            instance::restore_autostart_if_running(&local, &project, id)
        })
        .await
        {
            Ok(Ok(_)) => {}
            Ok(Err(error)) => {
                tracing::warn!(instance_id = id, %error, "restore autostart on exempt running default failed");
            }
            Err(error) => {
                tracing::error!(instance_id = id, %error, "restore autostart task failed");
            }
        }
    }
}

async fn run_startup_recovery(ctx: &Arc<Context>) -> bool {
    let local = Arc::clone(ctx);
    match tokio::task::spawn_blocking(move || instance::reconcile_stopped_defaults(&local)).await {
        Ok(Ok(recovered)) => {
            for id in recovered {
                super::notify(ctx, id, PowerState::Asleep, chrono::Utc::now());
            }
            true
        }
        Ok(Err(error)) => {
            tracing::warn!(%error, "reconcile stopped development defaults on startup");
            false
        }
        Err(error) => {
            tracing::error!(%error, "startup stopped-default recovery task failed");
            false
        }
    }
}

pub async fn run(ctx: Arc<Context>, settings: Settings) {
    let mut tick = tokio::time::interval(settings.sweep);
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let mut exempt_tick =
        tokio::time::interval(EXEMPT_AUTOSTART_CHECK_INTERVAL.min(settings.sweep));
    exempt_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let started = std::time::Instant::now();
    let mut watch = Watch::default();

    // Non-blocking prompt startup recovery: retries with bounded backoff if Incus or Caddy is still
    // starting after a host reboot (e.g., > 14 s), then stops once recovery succeeds.
    let mut startup_recovered = false;
    let mut recovery_failures: usize = 0;
    let recovery_sleep = tokio::time::sleep(Duration::ZERO);
    tokio::pin!(recovery_sleep);

    loop {
        tokio::select! {
            () = &mut recovery_sleep, if !startup_recovered => {
                if run_startup_recovery(&ctx).await {
                    startup_recovered = true;
                    reconcile_exempt_running_autostart(&ctx, &settings).await;
                } else {
                    recovery_failures = recovery_failures.saturating_add(1);
                    let delay = startup_recovery_delay(recovery_failures, settings.sweep);
                    recovery_sleep.as_mut().reset(tokio::time::Instant::now() + delay);
                }
            }
            _ = exempt_tick.tick() => {
                if startup_recovered {
                    reconcile_exempt_running_autostart(&ctx, &settings).await;
                }
            }
            _ = tick.tick() => {
                let now = match i64::try_from(started.elapsed().as_secs()) {
                    Ok(now) => now,
                    Err(error) => {
                        tracing::warn!(%error, "read monotonic elapsed seconds");
                        continue;
                    }
                };
                let caddy = crate::executor::roles::caddy::node(&ctx.roles);
                let sample_routed = async {
                    let held = caddy.hold().await?;
                    let state = held.state().clone();
                    drop(held);
                    if !state.sites.values().any(|site| site.instance().is_some()) {
                        watch.routed_since.clear();
                        return Ok::<_, String>((state, Vec::new()));
                    }
                    let text = tokio::time::timeout(Duration::from_secs(5), caddy.admin().metrics())
                        .await
                        .map_err(|error| error.to_string())?
                        .map_err(|error| error.to_string())?;
                    let counts = metrics::requests_per_host(&text);
                    ctx.recent_use.sample_http(&counts);
                    let candidates = watch.candidates(&settings, &state, &counts, now);
                    Ok((state, candidates))
                };
                let (caddy_state, routed_candidates) = match sample_routed.await {
                    Ok(pair) => pair,
                    Err(error) => {
                        watch.routed_since.clear();
                        tracing::warn!(%error, "read Instance activity");
                        // Fall back to persisted Caddy state so headless default checks still work even if Caddy admin is busy.
                        let fallback = caddy.hold().await.map(|held| held.state().clone());
                        match fallback {
                            Ok(state) => (state, Vec::new()),
                            Err(_) => continue,
                        }
                    }
                };

                let local_ctx = Arc::clone(&ctx);
                let running_dev = match tokio::task::spawn_blocking(move || {
                    instance::running_dev_containers(&local_ctx.roles)
                })
                .await
                {
                    Ok(Ok(containers)) => containers,
                    Ok(Err(error)) => {
                        tracing::warn!(%error, "list running development containers for idle sweep");
                        Vec::new()
                    }
                    Err(error) => {
                        tracing::error!(%error, "list running development containers task failed");
                        Vec::new()
                    }
                };
                let running_dev_ids: Vec<u64> = running_dev.iter().map(|c| c.id).collect();
                let headless_candidates =
                    watch.headless_candidates(&settings, &caddy_state, &running_dev_ids, now);

                let mut slept = 0;
                let idle = Duration::from_secs(settings.idle_seconds.unsigned_abs());
                let routed_default_only = !settings.enabled;
                for (id, address, production) in routed_candidates {
                    if routed_default_only && production {
                        continue;
                    }
                    if !eligible(&ctx, id, routed_default_only).await {
                        continue;
                    }
                    // While the agent's restart is next, the sleep is left for the restarted agent.
                    let Some(_hold) = ctx.running.hold() else {
                        break;
                    };
                    let local = Arc::clone(&ctx);
                    match tokio::task::spawn_blocking(move || {
                        instance::sleep_idle(&local, id, idle, address, production, routed_default_only)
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
                if slept >= SLEEPS_PER_RUN {
                    continue;
                }
                for id in headless_candidates {
                    if !eligible(&ctx, id, true).await {
                        continue;
                    }
                    let Some(_hold) = ctx.running.hold() else {
                        break;
                    };
                    let local = Arc::clone(&ctx);
                    match tokio::task::spawn_blocking(move || {
                        instance::sleep_idle_headless(&local, id, idle)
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
                        Ok(Err(error)) => {
                            tracing::warn!(instance_id = id, %error, "headless idle sleep failed");
                        }
                        Err(error) => {
                            tracing::error!(instance_id = id, %error, "headless idle sleep task failed");
                        }
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use orbit_caddy::{Dial, Site};
    use serde_json::json;

    /// Over the message bus: whether an Instance may sleep is the Hub's word. Without one, nothing sleeps.
    #[tokio::test]
    async fn the_hub_says_over_the_bus_whether_an_instance_may_sleep() {
        use crate::test_bus::Line;

        let mut line = Line::start().await;
        let answer = |request: &[u8]| {
            let reply = if let Ok(query) = serde_json::from_slice::<IdleSleepRequest>(request) {
                IdleSleepReply {
                    eligible: query.idle_instance_id == 7,
                    default_policy: None,
                }
            } else {
                serde_json::from_slice::<DefaultIdleSleepRequest>(request).unwrap();
                IdleSleepReply {
                    eligible: false,
                    default_policy: Some(DefaultSleepPolicy::Exempt),
                }
            };
            Ok(serde_json::to_vec(&reply).unwrap())
        };
        line.answer(ask::POWER, answer).await;
        let mut ctx = crate::executor::tests::ctx();
        ctx.link = Some(crate::executor::Link {
            uplink: line.uplink(),
            runtime: tokio::runtime::Handle::current(),
        });
        assert!(eligible(&ctx, 7, false).await);
        assert!(!eligible(&ctx, 8, false).await);
        let policy = default_sleep_policy(&ctx, 7).await;
        assert_eq!(policy, Some(DefaultSleepPolicy::Exempt));
        line.silence();
        assert!(!eligible(&ctx, 7, false).await);
        assert_eq!(default_sleep_policy(&ctx, 7).await, None);
    }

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

    #[test]
    fn watch_resets_idle_window_after_sleep_and_does_not_interrupt_recent_visits() {
        let site = |id, domain, instance| {
            serde_json::from_value::<Site>(json!({
                "id": id,
                "domain": domain,
                "publication": "private",
                "instance_id": instance,
                "upstream": "http://10.0.4.2:8080",
            }))
            .unwrap()
        };
        let mut state = State {
            sites: BTreeMap::from([(1, site(1, "app.orbit", 10))]),
            ..State::default()
        };
        let settings = Settings {
            enabled: false,
            idle_seconds: 60,
            ..Settings::default()
        };
        let mut watch = Watch::default();
        // Put instance 10 to sleep before t=100; while sleeping it is never emitted and holds no stale routed_since.
        state
            .sleeping
            .insert(10, Dial::unix("/run/orbit/wake.sock"));
        assert!(
            watch
                .candidates(&settings, &state, &BTreeMap::new(), 100)
                .is_empty()
        );
        // Visit wakes instance 10 at t=500 (HTTP counter rises to 1).
        state.sleeping.remove(&10);
        let visits1 = BTreeMap::from([("app.orbit".to_owned(), 1)]);
        assert!(
            watch
                .candidates(&settings, &state, &visits1, 500)
                .is_empty()
        );
        // Still inside 60s window at t=550, and another visit arrives (counter -> 2).
        let visits2 = BTreeMap::from([("app.orbit".to_owned(), 2)]);
        assert!(
            watch
                .candidates(&settings, &state, &visits2, 550)
                .is_empty()
        );
        // At t=609 (59s after last visit), still awake (recent activity is never interrupted).
        assert!(
            watch
                .candidates(&settings, &state, &visits2, 609)
                .is_empty()
        );
        // At t=610 (60s after last visit), eligible to re-sleep.
        assert_eq!(
            watch.candidates(&settings, &state, &visits2, 610),
            [(10, "10.0.4.2".into(), false)]
        );
    }

    #[test]
    fn watch_tracks_headless_running_containers_and_respects_never_sleep() {
        let site = serde_json::from_value::<Site>(json!({
            "id": 1,
            "domain": "routed.orbit",
            "publication": "private",
            "instance_id": 1,
            "upstream": "http://10.0.4.2:8080",
        }))
        .unwrap();
        let state = State {
            sites: BTreeMap::from([(1, site)]),
            sleeping: BTreeMap::from([(2, Dial::unix("/run/orbit/wake.sock"))]),
            ..State::default()
        };
        let settings = Settings {
            enabled: false,
            idle_seconds: 30,
            never_sleep: vec![107],
            ..Settings::default()
        };
        let mut watch = Watch::default();
        // 1 is routed, 2 is already sleeping, 106 is headless (like Orbit #106), 107 is node never_sleep.
        let running = [1, 2, 106, 107];
        assert!(
            watch
                .headless_candidates(&settings, &state, &running, 100)
                .is_empty()
        );
        assert!(
            watch
                .headless_candidates(&settings, &state, &running, 129)
                .is_empty()
        );
        assert_eq!(
            watch.headless_candidates(&settings, &state, &running, 130),
            vec![106]
        );
    }

    #[test]
    fn recent_use_tracks_explicit_wakes_and_observed_http_growth_only() {
        let recent = RecentUse::default();
        let idle = Duration::from_secs(60);
        let hosts = vec!["shop.orbit".to_owned()];

        // Initial baseline count (even non-zero) is not active use.
        recent.sample_http(&BTreeMap::from([("shop.orbit".to_owned(), 10)]));
        assert!(!recent.is_recent(10, &hosts, idle));

        // Observed HTTP request growth IS active use.
        recent.sample_http(&BTreeMap::from([("shop.orbit".to_owned(), 11)]));
        assert!(recent.is_recent(10, &hosts, idle));
        assert!(!recent.is_recent(10, &hosts, Duration::ZERO));

        // Explicit/visit wake on a headless default IS active use.
        assert!(!recent.is_recent(106, &[], idle));
        recent.record_use(106);
        assert!(recent.is_recent(106, &[], idle));
    }

    #[test]
    fn exempt_running_autostart_restores_only_for_explicit_exemption_never_busy_ineligible_or_unknown()
     {
        // Agent's own never_sleep list always restores running autostart.
        assert!(should_restore_running_autostart(106, &[106], None));
        assert!(should_restore_running_autostart(
            106,
            &[106],
            Some(DefaultSleepPolicy::Busy)
        ));
        // Hub Exempt restores running autostart.
        assert!(should_restore_running_autostart(
            106,
            &[],
            Some(DefaultSleepPolicy::Exempt)
        ));
        // Eligible, Busy, Ineligible, and Unknown (None / timeout / older Hub) NEVER restore autostart.
        for policy in [
            Some(DefaultSleepPolicy::Eligible),
            Some(DefaultSleepPolicy::Busy),
            Some(DefaultSleepPolicy::Ineligible),
            None,
        ] {
            assert!(
                !should_restore_running_autostart(106, &[], policy),
                "{policy:?} must never be treated as exemption"
            );
        }
    }

    #[test]
    fn startup_recovery_backoff_retries_promptly_beyond_fourteen_seconds_and_bounds_at_sweep() {
        let sweep = Duration::from_secs(600);
        assert_eq!(startup_recovery_delay(0, sweep), Duration::ZERO);
        assert_eq!(startup_recovery_delay(1, sweep), Duration::from_secs(1));
        assert_eq!(startup_recovery_delay(2, sweep), Duration::from_secs(2));
        assert_eq!(startup_recovery_delay(3, sweep), Duration::from_secs(5));
        assert_eq!(startup_recovery_delay(4, sweep), Duration::from_secs(10));
        assert_eq!(startup_recovery_delay(5, sweep), Duration::from_secs(15));
        assert_eq!(startup_recovery_delay(6, sweep), Duration::from_secs(30));
        // Covers > 3 minutes of slow Incus/Caddy boot without waiting 600s or tight-looping.
        assert_eq!(startup_recovery_delay(12, sweep), Duration::from_secs(30));
        let fast_window: Duration = (1..=STARTUP_RECOVERY_FAST_ATTEMPTS)
            .map(|n| startup_recovery_delay(n, sweep))
            .sum();
        assert!(fast_window >= Duration::from_secs(180), "{fast_window:?}");
        // After the bounded fast window, falls back to the regular sweep interval.
        assert_eq!(startup_recovery_delay(13, sweep), sweep);
    }
}
