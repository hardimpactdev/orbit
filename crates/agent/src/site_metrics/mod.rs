//! Passive website measurements for the Linux host exporter. One VSL stream per ingress,
//! no per-request files or network calls. Prometheus stores the history across scrapes.

mod varnish;

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, PoisonError};
use std::time::Duration;

use orbit_proto::metrics::page_key;

use crate::executor::roles;

// Untrusted paths must never create unbounded series. Overflow still counts towards site totals.
const PAGE_LIMIT: usize = 128;
const SERIES_LIMIT: usize = 384;
pub(crate) const DIRECTORY: &str = orbit_proto::metrics::TEXTFILE_DIRECTORY;
static METRICS: Mutex<Metrics> = Mutex::new(Metrics::new());

#[derive(Default, Clone)]
struct DurationSum {
    count: u64,
    seconds: f64,
}

impl DurationSum {
    fn record(&mut self, seconds: f64) {
        self.count += 1;
        self.seconds += seconds;
    }
}

#[derive(Default, Clone)]
struct Production {
    asleep: bool,
    wakes: BTreeMap<String, [DurationSum; 2]>,
}

#[derive(Default, Clone)]
struct Site {
    origin: Option<String>,
    requests: BTreeMap<(String, String, String, String), u64>,
    fetch: DurationSum,
    pages: BTreeSet<String>,
}

#[derive(Clone)]
struct Metrics {
    sites: BTreeMap<String, Site>,
    origins: BTreeMap<String, u64>,
    instances: BTreeMap<u64, Production>,
}

impl Metrics {
    const fn new() -> Self {
        Self {
            origins: BTreeMap::new(),
            sites: BTreeMap::new(),
            instances: BTreeMap::new(),
        }
    }

    fn select(
        &mut self,
        hosts: BTreeMap<String, Option<String>>,
        releases: &BTreeMap<u64, bool>,
        origins: BTreeMap<String, u64>,
    ) {
        self.sites.retain(|name, _| hosts.contains_key(name));
        self.instances.retain(|id, _| releases.contains_key(id));
        self.origins = origins;
        for (host, origin) in hosts {
            let site = self.sites.entry(host).or_default();
            if site.origin != origin {
                *site = Site {
                    origin,
                    ..Site::default()
                };
            }
        }
        for (&id, &asleep) in releases {
            self.instances.entry(id).or_default().asleep = asleep;
        }
    }

    fn render(&self, reader_up: bool) -> String {
        let mut out = String::new();
        if self.sites.is_empty() && self.instances.is_empty() {
            return out;
        }
        for gauge in ["reader_up", "asleep", "release_info"] {
            writeln!(out, "# TYPE orbit_site_{gauge} gauge").expect("write to string");
        }
        for counter in [
            "requests",
            "edge_requests",
            "page_wakes",
            "wakes",
            "wake_seconds",
            "origin_wait_seconds",
            "origin_wait_count",
        ] {
            writeln!(out, "# TYPE orbit_site_{counter}_total counter").expect("write to string");
        }
        for (host, id) in &self.origins {
            line(
                &mut out,
                "release_info",
                &format!("origin=\"{host}\",orbit_instance=\"{id}\""),
                1,
            );
        }
        for (host, site) in &self.sites {
            let labels = format!("site=\"{host}\"");
            let origin = site.origin.as_deref().unwrap_or_default();
            line(
                &mut out,
                "reader_up",
                &format!("{labels},origin=\"{origin}\""),
                u8::from(reader_up),
            );
            line(
                &mut out,
                "edge_requests_total",
                &labels,
                site.requests.values().sum::<u64>(),
            );
            for ((page, class, outcome, status), count) in &site.requests {
                let key = format!(
                    "{labels},page_key=\"{page}\",kind=\"{class}\",outcome=\"{outcome}\",status=\"{status}\""
                );
                line(&mut out, "requests_total", &key, count);
            }
            line(
                &mut out,
                "origin_wait_seconds_total",
                &labels,
                site.fetch.seconds,
            );
            line(
                &mut out,
                "origin_wait_count_total",
                &labels,
                site.fetch.count,
            );
        }
        for (id, instance) in &self.instances {
            let labels = format!("orbit_instance=\"{id}\"");
            line(&mut out, "asleep", &labels, u8::from(instance.asleep));
            let mut total = 0;
            let mut seconds = 0.0;
            for (page, wakes) in &instance.wakes {
                for (trigger, sum) in ["request", "refresh"].into_iter().zip(wakes) {
                    if sum.count > 0 {
                        let key = format!("{labels},page_key=\"{page}\",trigger=\"{trigger}\"");
                        line(&mut out, "page_wakes_total", &key, sum.count);
                        total += sum.count;
                        seconds += sum.seconds;
                    }
                }
            }
            line(&mut out, "wakes_total", &labels, total);
            line(&mut out, "wake_seconds_total", &labels, seconds);
        }
        out
    }
}

fn line(out: &mut String, metric: &str, labels: &str, value: impl std::fmt::Display) {
    writeln!(out, "orbit_site_{metric}{{{labels}}} {value}").expect("write to string");
}

fn metrics() -> std::sync::MutexGuard<'static, Metrics> {
    METRICS.lock().unwrap_or_else(PoisonError::into_inner)
}

impl Production {
    fn record(&mut self, path: &str, refresh: bool, duration: Duration) {
        let mut key = page_key(path);
        if self.wakes.len() >= PAGE_LIMIT && !self.wakes.contains_key(&key) {
            key = "other".into();
        }
        self.wakes.entry(key).or_default()[usize::from(refresh)].record(duration.as_secs_f64());
    }
}

pub(crate) fn record_wake(instance_id: u64, path: &str, refresh: bool, duration: Duration) {
    if let Some(instance) = metrics().instances.get_mut(&instance_id) {
        instance.record(path, refresh, duration);
    }
}

fn record_request(
    host: &str,
    path: &str,
    class: &str,
    outcome: &str,
    status: u16,
    origin_seconds: Option<f64>,
) {
    if let Some(site) = metrics().sites.get_mut(host) {
        site.record(path, class, outcome, status, origin_seconds);
    }
}

impl Site {
    fn record(
        &mut self,
        path: &str,
        class: &str,
        outcome: &str,
        status: u16,
        origin_seconds: Option<f64>,
    ) {
        let mut page = "other".to_owned();
        if matches!(class, "page" | "inertia") && status < 400 {
            let key = page_key(path);
            if self.pages.contains(&key)
                || (self.pages.len() < PAGE_LIMIT && self.requests.len() < SERIES_LIMIT)
            {
                self.pages.insert(key.clone());
                page = key;
            }
        }
        let status = match status {
            404 => "404",
            304 => "304",
            200..=299 => "2xx",
            300..=399 => "3xx",
            400..=499 => "4xx",
            500..=599 => "5xx",
            _ => "other",
        };
        let mut key = (
            page,
            class.to_owned(),
            outcome.to_owned(),
            status.to_owned(),
        );
        if self.requests.len() >= SERIES_LIMIT && !self.requests.contains_key(&key) {
            key.0 = "other".to_owned();
        }
        *self.requests.entry(key).or_default() += 1;
        if let Some(seconds) = origin_seconds.filter(|s| s.is_finite() && *s >= 0.0) {
            self.fetch.record(seconds);
        }
    }
}

fn publish(path: &Path, text: &str) -> std::io::Result<()> {
    if text.is_empty() {
        return match std::fs::remove_file(path) {
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
            result => result,
        };
    }
    orbit_atomic_file::publish_file(path, text.as_bytes(), 0o644)
}

fn destination(settings: &roles::Settings) -> PathBuf {
    Path::new(DIRECTORY).join(format!("{}-sites.prom", settings.prefix))
}

pub(crate) fn withdraw(settings: &roles::Settings) {
    if let Err(error) = publish(&destination(settings), "") {
        tracing::warn!(%error, "could not withdraw site metrics");
    }
}

/// Reconcile membership on a bounded cadence, independent of the number of visits.
/// The managed Caddy listener is present only while the host exporter and Metrics are enabled.
pub(crate) async fn run(settings: roles::Settings) {
    let path = destination(&settings);
    let dir = Path::new(DIRECTORY);
    let work_dir = PathBuf::from(roles::varnish::work_dir(&settings));
    let caddy = roles::caddy::node(&settings);
    let mut readers = tokio::task::JoinSet::new();
    let mut interval = tokio::time::interval(Duration::from_secs(15));
    interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut previous = None;
    loop {
        interval.tick().await;
        let mut hosts = BTreeMap::new();
        let mut origins = BTreeMap::new();
        let mut releases = BTreeMap::new();
        if dir.is_dir() {
            let Ok(held) = caddy.hold().await else {
                continue;
            };
            let state = held.state();
            if state.metrics_listener.is_some() {
                for site in state.sites.values() {
                    if !site
                        .domain
                        .bytes()
                        .all(|c| c.is_ascii_alphanumeric() || b".-_".contains(&c))
                    {
                        continue;
                    }
                    if site.edge_cache.is_some() {
                        let origin = site
                            .upstream
                            .as_deref()
                            .and_then(|url| orbit_caddy::Dial::from_url(url).ok())
                            .and_then(|dial| dial.production_host().map(str::to_ascii_lowercase));
                        hosts.insert(site.domain.to_ascii_lowercase(), origin);
                    }
                    if let Some(id) = site.release
                        && state.releases.contains_key(&id)
                    {
                        origins.insert(site.domain.to_ascii_lowercase(), id);
                    }
                }
                for &id in state.releases.keys() {
                    releases.insert(id, state.sleeping.contains_key(&id));
                }
            }
        }
        let active = !hosts.is_empty();
        metrics().select(hosts, &releases, origins);
        while let Some(result) = readers.try_join_next() {
            if active {
                tracing::warn!(?result, "Varnish metrics stream stopped");
            }
        }
        let up = !readers.is_empty();
        if !active {
            readers.abort_all();
        } else if !up {
            let dir = work_dir.clone();
            readers.spawn(async move { varnish::follow(&dir).await });
        }
        let current = metrics().clone();
        let snapshot = current.render(up);
        if previous.as_ref() == Some(&snapshot) && (snapshot.is_empty() || path.is_file()) {
            continue;
        }
        let dest = path.clone();
        let result =
            tokio::task::spawn_blocking(move || publish(&dest, &snapshot).map(|()| snapshot)).await;
        match result {
            Ok(Ok(text)) => previous = Some(text),
            error => tracing::warn!(?error, "could not publish site metrics"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_edge_and_waking_release_share_only_the_page_key_and_withdraw_together() {
        let mut counters = Metrics::new();
        let hosts = BTreeMap::from([("example.com".into(), Some("shop.prod".into()))]);
        let origins = BTreeMap::from([("shop.prod".into(), 42)]);
        counters.select(
            hosts.clone(),
            &BTreeMap::from([(42, true)]),
            origins.clone(),
        );
        assert!(
            counters
                .render(false)
                .contains("orbit_site_asleep{orbit_instance=\"42\"} 1")
        );
        let site = counters.sites.get_mut("example.com").unwrap();
        site.record("/pricing?invite=secret", "page", "miss", 200, Some(0.5));
        site.record("/pricing", "page", "refresh", 200, None);
        let release = counters.instances.get_mut(&42).unwrap();
        release.record("/pricing", true, Duration::from_millis(750));
        release.record("/pricing", false, Duration::from_millis(500));
        counters.select(hosts, &BTreeMap::from([(42, false)]), origins);
        let snapshot = counters.render(true);
        assert_eq!(snapshot.matches(&page_key("/pricing")).count(), 4);
        assert!(!snapshot.contains("pricing") && !snapshot.contains("secret"));
        assert!(
            snapshot.contains("orbit_site_origin_wait_seconds_total{site=\"example.com\"} 0.5")
        );
        assert!(snapshot.contains("orbit_site_wake_seconds_total{orbit_instance=\"42\"} 1.25"));
        assert!(snapshot.contains("orbit_site_wakes_total{orbit_instance=\"42\"} 2"));
        assert!(snapshot.contains("trigger=\"refresh\"} 1"));
        assert!(snapshot.contains("orbit_site_asleep{orbit_instance=\"42\"} 0"));
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("orbit-sites.prom");
        publish(&file, &snapshot).unwrap();
        assert_eq!(std::fs::read_to_string(&file).unwrap(), snapshot);
        counters.select(BTreeMap::new(), &BTreeMap::new(), BTreeMap::new());
        publish(&file, &counters.render(false)).unwrap();
        assert!(!file.exists());
    }

    #[test]
    fn hostile_paths_cannot_grow_series_without_limit_or_erase_site_totals() {
        let mut site = Site::default();
        let mut prod = Production::default();
        for n in 0..1000 {
            let path = format!("/{n}");
            site.record(&path, "error", "miss", 404, None);
            site.record(&path, "asset", "pass_cookie", 200, None);
            for outcome in ["miss", "hit", "refresh", "pass_auth"] {
                site.record(&path, "page", outcome, 200, None);
            }
            prod.record(&path, false, Duration::ZERO);
        }
        assert_eq!(site.requests.values().sum::<u64>(), 6000);
        assert!(site.pages.len() <= PAGE_LIMIT);
        assert!(site.requests.len() <= SERIES_LIMIT + 4);
        assert_eq!(prod.wakes.len(), PAGE_LIMIT + 1);
        assert_eq!(prod.wakes["other"][0].count, 1000 - PAGE_LIMIT as u64);
        assert!(
            site.requests
                .keys()
                .all(|(page, kind, _, _)| kind == "page" || page == "other")
        );
    }
}
