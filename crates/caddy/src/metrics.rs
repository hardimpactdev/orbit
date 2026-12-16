//! Each site's last visit, from Caddy's request counters.
//!
//! Caddy counts the requests of every host it serves (`metrics.per_host`, [`super::build`]) and serves the counters
//! on its admin socket at `GET /metrics`. The agent reads them once per idle sweep
//! ([`Activity::sample`]). Between two reads a host whose
//! count grew had a visit, so its last visit is the time of the read that saw the growth; a host that first appears
//! grew from zero. A count that dropped (Caddy restarted) is a new baseline, never a negative change. An agent that
//! starts begins its watch at its first read: nothing proves an older visit, and nothing proves there was none.

use std::collections::BTreeMap;

/// The metric Caddy counts every request in, once per handler the request passes.
const REQUESTS: &str = "caddy_http_requests_total";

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
        // Prometheus writes counters as floats (`2`, `1.5e+06`); a count is whole.
        let Some(count) = value
            .trim()
            .parse::<f64>()
            .ok()
            .filter(|v| v.is_finite() && *v >= 0.0)
        else {
            continue;
        };
        #[expect(
            clippy::cast_possible_truncation,
            clippy::cast_sign_loss,
            reason = "a finite, non-negative request count"
        )]
        let count = count as u64;
        *hosts.entry(host).or_insert(0) += count;
    }
    hosts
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
