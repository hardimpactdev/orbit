//! Each site's last visit, from Caddy's request counters.
//!
//! Caddy counts the requests of every host it serves (`metrics.per_host`, [`super::build`]) and serves the counters
//! on its admin socket at `GET /metrics`. The agent reads them once per idle sweep
//! ([`Activity::sample`]). Between two reads a host whose
//! count grew had a visit, so its last visit is the time of the read that saw the growth; a host that first appears
//! grew from zero. A count that dropped (Caddy restarted) is a new baseline, never a negative change. An agent that
//! starts begins its watch at its first read: nothing proves an older visit, and nothing proves there was none.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use super::build::{EDGE_CACHE_ORIGIN, SITE_HANDLER};

/// The metric Caddy counts every request in, once per handler the request passes.
const REQUESTS: &str = "caddy_http_requests_total";
/// The metric Caddy counts every answer in, by its code too.
const DURATIONS: &str = "caddy_http_request_duration_seconds_count";

/// The request count of each host in Caddy's metrics text, summed over its series (servers and handlers). Hosts
/// Caddy does not know are counted under its own `_other` label, which names no site.
pub fn requests_per_host(text: &str) -> BTreeMap<String, u64> {
    let mut hosts = BTreeMap::new();
    for line in text.lines() {
        let Some(rest) = line.strip_prefix(REQUESTS) else {
            continue;
        };
        let Some((labels, value)) = rest.strip_prefix('{').and_then(|r| r.split_once('}')) else {
            continue;
        };
        let Some(host) = label(labels, "host") else {
            continue;
        };
        let Some(count) = count(value) else {
            continue;
        };
        *hosts.entry(host).or_insert(0) += count;
    }
    hosts
}

/// How many requests there were, and how many of them got a code from 500.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Answers {
    pub requests: u64,
    pub failures: u64,
}

impl Answers {
    pub fn add(&mut self, more: Self) {
        self.requests += more.requests;
        self.failures += more.failures;
    }
}

/// What Caddy counted since it loaded the configuration that it has.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Sites {
    /// When it loaded that, as it says it. It forgets every counter then.
    pub loaded: Option<String>,
    /// By server and host, with a space between. Each request is in it once: by the one handler of a site ([`SITE_HANDLER`]), and
    /// behind an edge cache by the proxy that asks the origin.
    pub counts: BTreeMap<String, Answers>,
}

/// The requests that each site got, from Caddy's metrics `text`.
pub fn sites(text: &str) -> Sites {
    let mut sites = Sites::default();
    for line in text.lines() {
        if let Some(loaded) =
            line.strip_prefix("caddy_config_last_reload_success_timestamp_seconds ")
        {
            sites.loaded = Some(loaded.trim().to_owned());
            continue;
        }
        let (rest, failed) = if let Some(rest) = line.strip_prefix(REQUESTS) {
            (rest, false)
        } else if let Some(rest) = line.strip_prefix(DURATIONS) {
            (rest, true)
        } else {
            continue;
        };
        let Some((labels, value)) = rest
            .strip_prefix('{')
            .and_then(|rest| rest.rsplit_once('}'))
        else {
            continue;
        };
        let code = || label(labels, "code").and_then(|code| code.parse::<u16>().ok());
        if failed && code().is_none_or(|code| code < 500) {
            continue;
        }
        let (Some(server), Some(host), Some(count)) =
            (label(labels, "server"), label(labels, "host"), count(value))
        else {
            continue;
        };
        let handler = if server == EDGE_CACHE_ORIGIN {
            "reverse_proxy"
        } else {
            SITE_HANDLER
        };
        if label(labels, "handler").as_deref() != Some(handler) {
            continue;
        }
        let own = sites.counts.entry(format!("{server} {host}")).or_default();
        if failed {
            own.failures += count;
        } else {
            own.requests += count;
        }
    }
    sites
}

/// Prometheus writes counters as floats (`2`, `1.5e+06`); a count is whole.
fn count(value: &str) -> Option<u64> {
    let count = value.trim().parse::<f64>().ok();
    #[expect(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        reason = "a finite, non-negative request count"
    )]
    count
        .filter(|count| count.is_finite() && *count >= 0.0)
        .map(|count| count as u64)
}

/// The value of label `name` in a Prometheus label set (`a="x",host="shop.orbit"`).
fn label(labels: &str, name: &str) -> Option<String> {
    let mut rest = labels;
    while !rest.is_empty() {
        let (key, after) = rest.split_once("=\"")?;
        let mut value = String::new();
        let mut chars = after.char_indices();
        let end = loop {
            match chars.next()? {
                (i, '"') => break i,
                (_, '\\') => value.push(chars.next()?.1),
                (_, c) => value.push(c),
            }
        };
        if key.trim_start_matches(',') == name {
            return Some(value);
        }
        rest = after[end + 1..].trim_start_matches(',');
    }
    None
}

/// What the agent saw of one host.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Seen {
    count: u64,
    /// When a read last saw the count grow, or the watch's start.
    last: i64,
    /// When a read actually observed traffic grow after the initial baseline (`None` until observed).
    observed: Option<i64>,
}

/// The agent's watch of each host's requests.
#[derive(Debug, Default)]
pub struct Activity {
    hosts: BTreeMap<String, Seen>,
    /// The first read: a site no read has counted yet has no visit the agent knows of since then.
    started: Option<i64>,
}

impl Activity {
    /// Records one read of Caddy's counters, taken at `now` (monotonic seconds).
    pub fn sample(&mut self, counts: &BTreeMap<String, u64>, now: i64) {
        let initial = self.started.is_none();
        self.started.get_or_insert(now);
        for (host, &count) in counts {
            // A host no earlier read saw had a count of zero then: it was visited since, or the watch starts now.
            let seen = self.hosts.entry(host.clone()).or_insert(Seen {
                count,
                last: now,
                observed: (!initial && count > 0).then_some(now),
            });
            if count > seen.count {
                seen.last = now;
                seen.observed = Some(now);
            }
            // A drop is Caddy's restart: the new count is the baseline. Visits since the restart are not provable.
            seen.count = count;
        }
        // A host missing from the read has a count of zero: Caddy restarted and has not served it since.
        for (host, seen) in &mut self.hosts {
            if !counts.contains_key(host) {
                seen.count = 0;
            }
        }
    }

    /// The last visit of any of `hosts` (exact names or `*.` wildcards), or the watch's start when no read saw one.
    /// `None` before the first read.
    pub fn last_visit<'a>(&self, hosts: impl IntoIterator<Item = &'a str>) -> Option<i64> {
        let started = self.started?;
        let mut last = started;
        for wanted in hosts {
            for (host, seen) in &self.hosts {
                if covers(wanted, host) {
                    last = last.max(seen.last);
                }
            }
        }
        Some(last)
    }

    /// The last actually observed request growth for any of `hosts` after the initial baseline, or `None` if no
    /// requests were observed since the watch started.
    pub fn observed_visit<'a>(&self, hosts: impl IntoIterator<Item = &'a str>) -> Option<i64> {
        let mut last: Option<i64> = None;
        for wanted in hosts {
            for (host, seen) in &self.hosts {
                if covers(wanted, host)
                    && let Some(at) = seen.observed
                {
                    last = Some(last.map_or(at, |prev| prev.max(at)));
                }
            }
        }
        last
    }
}

/// Whether site domain `domain` serves request host `host`: the same name, or one label under a `*.` wildcard.
pub fn covers(domain: &str, host: &str) -> bool {
    match domain.strip_prefix("*.") {
        Some(parent) => host
            .strip_suffix(parent)
            .and_then(|label| label.strip_suffix('.'))
            .is_some_and(|label| !label.is_empty() && !label.contains('.')),
        None => domain == host,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The shape Caddy 2.11.7 serves with `metrics.per_host` (read from a real Caddy on its admin socket).
    const TEXT: &str = r#"# HELP caddy_http_requests_total Counter of HTTP(S) requests made.
# TYPE caddy_http_requests_total counter
caddy_http_requests_total{handler="reverse_proxy",host="a.test",server="s"} 2
caddy_http_requests_total{handler="subroute",host="a.test",server="s"} 2
caddy_http_requests_total{handler="static_response",host="b.test",server="s"} 1
caddy_http_requests_total{handler="static_response",host="_other",server="s"} 4
caddy_http_request_duration_seconds_count{code="200",handler="reverse_proxy",host="a.test",method="GET",server="s"} 2
caddy_http_requests_in_flight{handler="reverse_proxy",host="a.test",server="s"} 0
"#;

    #[test]
    fn counts_are_summed_per_host() {
        let counts = requests_per_host(TEXT);
        assert_eq!(
            counts,
            BTreeMap::from([
                ("_other".to_owned(), 4),
                ("a.test".to_owned(), 4),
                ("b.test".to_owned(), 1),
            ])
        );
        assert_eq!(
            requests_per_host(r#"caddy_http_requests_total{host="x\"y",server="s"} 1.5e+06"#),
            BTreeMap::from([("x\"y".to_owned(), 1_500_000)])
        );
        assert!(requests_per_host("caddy_http_requests_total{server=\"s\"} 3").is_empty());
        assert!(requests_per_host("caddy_http_requests_total{host=\"a\"} NaN").is_empty());
    }

    /// Each request once, with the failures of the same site, and nothing of the other handlers.
    #[test]
    fn a_site_counts_by_its_one_handler() {
        let text = format!(
            r#"{TEXT}caddy_config_last_reload_success_timestamp_seconds 1.7987426566524057e+09
caddy_http_requests_total{{handler="subroute",host="a.test",server="edge_cache_origin"}} 9
caddy_http_requests_total{{handler="reverse_proxy",host="a.test",server="edge_cache_origin"}} 1
caddy_http_request_duration_seconds_count{{code="499",handler="subroute",host="a.test",method="GET",server="s"}} 8
caddy_http_request_duration_seconds_count{{code="500",handler="subroute",host="a.test",method="GET",server="s"}} 1
caddy_http_request_duration_seconds_count{{code="502",handler="subroute",host="a.test",method="POST",server="s"}} 1
caddy_http_request_duration_seconds_bucket{{code="502",handler="subroute",host="a.test",method="POST",server="s",le="5"}} 7
"#
        );
        let found = sites(&text);
        assert_eq!(found.loaded.as_deref(), Some("1.7987426566524057e+09"));
        let of = |requests, failures| Answers { requests, failures };
        assert_eq!(
            found.counts,
            BTreeMap::from([
                ("s a.test".to_owned(), of(2, 2)),
                ("edge_cache_origin a.test".to_owned(), of(1, 0)),
            ])
        );
    }

    fn counts(pairs: &[(&str, u64)]) -> BTreeMap<String, u64> {
        pairs.iter().map(|(h, c)| ((*h).to_owned(), *c)).collect()
    }

    #[test]
    fn growth_is_a_visit_and_a_drop_is_a_new_baseline() {
        let mut activity = Activity::default();
        assert_eq!(activity.last_visit(["a.test"]), None);
        activity.sample(&counts(&[("a.test", 5), ("b.test", 1)]), 100);
        // The first read starts the watch: no visit is proven before it, none ruled out.
        assert_eq!(activity.last_visit(["a.test"]), Some(100));
        assert_eq!(activity.last_visit(["never.test"]), Some(100));
        activity.sample(&counts(&[("a.test", 7), ("b.test", 1)]), 700);
        assert_eq!(activity.last_visit(["a.test"]), Some(700));
        assert_eq!(activity.last_visit(["b.test"]), Some(100));
        // Caddy restarted: a.test's count fell from 7 to 2. A new baseline, not a visit; the next growth is one.
        activity.sample(&counts(&[("a.test", 2)]), 1300);
        assert_eq!(activity.last_visit(["a.test"]), Some(700));
        activity.sample(&counts(&[("a.test", 3), ("b.test", 1)]), 1900);
        assert_eq!(activity.last_visit(["a.test"]), Some(1900));
        // b.test vanished at the restart (count zero), then served one request: a visit.
        assert_eq!(activity.last_visit(["b.test"]), Some(1900));
        // A host first seen later was visited since the read before.
        activity.sample(
            &counts(&[("a.test", 3), ("b.test", 1), ("c.test", 9)]),
            2500,
        );
        assert_eq!(activity.last_visit(["c.test"]), Some(2500));
        activity.sample(&counts(&[("c.test", 10)]), 3100);
        assert_eq!(activity.last_visit(["c.test"]), Some(3100));
    }

    #[test]
    fn a_wildcard_site_counts_its_hosts() {
        let mut activity = Activity::default();
        activity.sample(&counts(&[("x.old.test", 1), ("a.b.old.test", 1)]), 10);
        activity.sample(&counts(&[("x.old.test", 1), ("a.b.old.test", 2)]), 20);
        // One label under the wildcard only.
        assert_eq!(activity.last_visit(["*.old.test"]), Some(10));
        activity.sample(&counts(&[("x.old.test", 2), ("a.b.old.test", 2)]), 30);
        assert_eq!(activity.last_visit(["*.old.test"]), Some(30));
        assert_eq!(activity.last_visit(["old.test"]), Some(10));
    }

    #[test]
    fn observed_visit_ignores_initial_baseline_and_tracks_real_growth() {
        let mut activity = Activity::default();
        assert_eq!(activity.observed_visit(["shop.orbit"]), None);
        // Initial baseline with historical requests does not count as an observed new visit.
        activity.sample(&counts(&[("shop.orbit", 42)]), 100);
        assert_eq!(activity.last_visit(["shop.orbit"]), Some(100));
        assert_eq!(activity.observed_visit(["shop.orbit"]), None);
        // Unchanged counter still reports no observed visit.
        activity.sample(&counts(&[("shop.orbit", 42)]), 200);
        assert_eq!(activity.observed_visit(["shop.orbit"]), None);
        // Real traffic growth records an observed visit.
        activity.sample(&counts(&[("shop.orbit", 43)]), 300);
        assert_eq!(activity.observed_visit(["shop.orbit"]), Some(300));
        // A new host appearing after startup with requests counts as observed.
        activity.sample(&counts(&[("shop.orbit", 43), ("new.orbit", 1)]), 400);
        assert_eq!(activity.observed_visit(["new.orbit"]), Some(400));
    }
}
