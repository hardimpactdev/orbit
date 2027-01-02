//! The scrape of the message bus. It renders what the Hub counted on its link, and what the bus said of itself for this scrape.
//! Without such an answer there is no series of the bus at all: an older value would be stale, and a zero would look like a
//! restart of its counters.

use std::fmt::{Display, Write as _};

use orbit_extension::{BUS_CALL_BOUNDS, BusMetrics, counters::bound_label};

/// The roles that a connection has by its principal, with what each principal of them starts with.
const ROLES: [(&str, &str); 3] = [("node", "node:"), ("bus", "bus:"), ("user", "user:")];
const HUB: &str = "hub";
/// The role of a principal that none of the others fits. It has a series only when there is one.
const OTHER: &str = "other";

pub(super) fn exposition(metrics: &BusMetrics) -> String {
    let mut text = Text(String::new());
    let hub = &metrics.hub;
    text.gauge(
        "orbit_bus_hub_connected",
        "Whether the Hub has a connection to the message bus.",
        u8::from(hub.connected),
    );
    text.counter(
        "orbit_bus_hub_connections_total",
        "Connections that the Hub got to the message bus since it started.",
        hub.connections_total,
    );
    text.gauge(
        "orbit_bus_hub_in_flight_calls",
        "Calls of the Hub over the message bus that are open.",
        hub.in_flight_calls,
    );
    let metric = "orbit_bus_hub_calls_total";
    text.head(
        metric,
        "counter",
        "Calls of the Hub over the message bus that ended since it started, by outcome.",
    );
    let calls = &hub.calls;
    for (outcome, count) in [
        ("ok", calls.ok),
        ("timeout", calls.timeout),
        ("refused", calls.refused),
        ("lost", calls.lost),
        ("frame", calls.frame),
        ("cancelled", calls.cancelled),
    ] {
        text.labelled(metric, "outcome", outcome, count);
    }
    let metric = "orbit_bus_hub_call_duration_seconds";
    text.head(
        metric,
        "histogram",
        "How long the calls took that were not cancelled.",
    );
    let durations = &hub.call_durations;
    let bounds = BUS_CALL_BOUNDS.into_iter().map(bound_label);
    for (bound, count) in bounds.chain(["+Inf".into()]).zip(durations.cumulative) {
        text.labelled(&format!("{metric}_bucket"), "le", &bound, count);
    }
    text.sample(&format!("{metric}_sum"), durations.sum.as_secs_f64());
    text.sample(&format!("{metric}_count"), durations.count);

    text.gauge(
        "orbit_bus_inspect_up",
        "Whether the message bus told its state for this scrape. Without that it has no series here.",
        u8::from(metrics.broker.is_some()),
    );
    let Some(report) = &metrics.broker else {
        return text.0;
    };
    let metric = "orbit_bus_connections";
    text.head(
        metric,
        "gauge",
        "Connections to the message bus by the role of who is connected.",
    );
    let of = |role: &str| {
        let principals = report.connections.iter().map(|one| &*one.principal);
        principals.filter(|one| self::role(one) == role).count()
    };
    for role in [HUB].into_iter().chain(ROLES.map(|(role, _)| role)) {
        text.labelled(metric, "role", role, of(role));
    }
    let other = of(OTHER);
    if other > 0 {
        text.labelled(metric, "role", OTHER, other);
    }
    text.gauge(
        "orbit_bus_nodes_online",
        "Nodes that are connected to the message bus.",
        report.nodes_online.len(),
    );
    text.gauge(
        "orbit_bus_streams",
        "Open streams that last. A call or a log counts at both of its ends.",
        report.streams,
    );
    text.gauge(
        "orbit_bus_subscriptions",
        "Open subscriptions.",
        report.subscriptions,
    );
    text.gauge(
        "orbit_bus_services",
        "Subjects that are served.",
        report.services,
    );
    text.gauge(
        "orbit_bus_directory_loaded",
        "Whether the message bus has the directory of who may use it.",
        u8::from(report.directory.is_some()),
    );
    if let Some(directory) = &report.directory {
        text.gauge(
            "orbit_bus_directory_version",
            "The version of that directory.",
            directory.version,
        );
        text.gauge(
            "orbit_bus_directory_principals",
            "How many principals that directory names.",
            directory.principals,
        );
    }
    let counters = &report.counters;
    for (metric, help, count) in [
        (
            "orbit_bus_messages_delivered_total",
            "Messages that reached the queue of a subscriber since the message bus started.",
            counters.delivered,
        ),
        (
            "orbit_bus_messages_missed_total",
            "Messages that a subscriber was too slow for.",
            counters.missed,
        ),
        (
            "orbit_bus_quota_refused_total",
            "Requests that a limit refused.",
            counters.quota_refused,
        ),
        (
            "orbit_bus_forbidden_total",
            "Requests and messages that the rights in the directory refused.",
            counters.forbidden,
        ),
        (
            "orbit_bus_connections_refused_total",
            "Connections that were not let in.",
            counters.refused_connections,
        ),
        (
            "orbit_bus_connections_revoked_total",
            "Connections that a revocation ended.",
            counters.revoked_connections,
        ),
    ] {
        text.counter(metric, help, count);
    }
    text.0
}

/// The role of `principal`. The rest of its name is who it is, and never a label.
fn role(principal: &str) -> &'static str {
    if principal == HUB {
        return HUB;
    }
    let known = ROLES.iter().find(|(_, start)| principal.starts_with(start));
    known.map_or(OTHER, |(role, _)| role)
}

struct Text(String);

impl Text {
    fn head(&mut self, metric: &str, kind: &str, help: &str) {
        writeln!(self.0, "# HELP {metric} {help}\n# TYPE {metric} {kind}")
            .expect("writing to a String cannot fail");
    }

    fn sample(&mut self, metric: &str, value: impl Display) {
        writeln!(self.0, "{metric} {value}").expect("writing to a String cannot fail");
    }

    /// A sample with one label, whose value is a constant of this file or a bound.
    fn labelled(&mut self, metric: &str, name: &str, label: &str, value: impl Display) {
        writeln!(self.0, "{metric}{{{name}=\"{label}\"}} {value}")
            .expect("writing to a String cannot fail");
    }

    fn gauge(&mut self, metric: &str, help: &str, value: impl Display) {
        self.head(metric, "gauge", help);
        self.sample(metric, value);
    }

    fn counter(&mut self, metric: &str, help: &str, value: u64) {
        self.head(metric, "counter", help);
        self.sample(metric, value);
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use orbit_extension::{BusCallCounts, BusCallDurationHistogram, BusHubMetrics};
    use serde_json::{Value, json};

    use super::*;

    const HUB_SIDE: &str = r#"orbit_bus_hub_connected 1
orbit_bus_hub_connections_total 2
orbit_bus_hub_in_flight_calls 3
orbit_bus_hub_calls_total{outcome="ok"} 4
orbit_bus_hub_calls_total{outcome="timeout"} 5
orbit_bus_hub_calls_total{outcome="refused"} 6
orbit_bus_hub_calls_total{outcome="lost"} 7
orbit_bus_hub_calls_total{outcome="frame"} 8
orbit_bus_hub_calls_total{outcome="cancelled"} 9
orbit_bus_hub_call_duration_seconds_bucket{le="0.001"} 1
orbit_bus_hub_call_duration_seconds_bucket{le="0.002"} 2
orbit_bus_hub_call_duration_seconds_bucket{le="0.005"} 3
orbit_bus_hub_call_duration_seconds_bucket{le="0.01"} 4
orbit_bus_hub_call_duration_seconds_bucket{le="0.025"} 5
orbit_bus_hub_call_duration_seconds_bucket{le="0.05"} 6
orbit_bus_hub_call_duration_seconds_bucket{le="0.1"} 7
orbit_bus_hub_call_duration_seconds_bucket{le="0.25"} 8
orbit_bus_hub_call_duration_seconds_bucket{le="0.5"} 9
orbit_bus_hub_call_duration_seconds_bucket{le="1"} 10
orbit_bus_hub_call_duration_seconds_bucket{le="5"} 11
orbit_bus_hub_call_duration_seconds_bucket{le="30"} 12
orbit_bus_hub_call_duration_seconds_bucket{le="+Inf"} 30
orbit_bus_hub_call_duration_seconds_sum 7.25
orbit_bus_hub_call_duration_seconds_count 30
"#;

    fn hub() -> BusHubMetrics {
        BusHubMetrics {
            connected: true,
            connections_total: 2,
            in_flight_calls: 3,
            calls: BusCallCounts {
                ok: 4,
                timeout: 5,
                refused: 6,
                lost: 7,
                frame: 8,
                cancelled: 9,
            },
            call_durations: BusCallDurationHistogram {
                cumulative: [1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 30],
                sum: Duration::from_millis(7250),
                count: 30,
            },
        }
    }

    /// A report with a connection of each of `principals`. Who and where anybody is has a name that no scrape may show.
    fn reported(principals: &[&str], directory: &Value) -> BusMetrics {
        let connections: Vec<_> = principals
            .iter()
            .map(|principal| {
                json!({
                    "connection_id": "secret-connection", "session_id": "secret-session",
                    "principal": principal, "remote": "secret-remote", "connected_at": 1,
                })
            })
            .collect();
        let report = json!({
            "bus_id": "secret-bus", "directory": directory, "hub_session_id": "secret-session",
            "connections": connections, "nodes_online": ["secret-a", "secret-b"],
            "streams": 11, "subscriptions": 12, "services": 13,
            "counters": {
                "delivered": 21, "missed": 22, "quota_refused": 23,
                "forbidden": 24, "refused_connections": 25, "revoked_connections": 26,
            },
        });
        BusMetrics {
            hub: hub(),
            broker: Some(serde_json::from_value(report).unwrap()),
        }
    }

    fn samples(text: &str) -> String {
        let lines = text.split_inclusive('\n');
        lines.filter(|line| !line.starts_with('#')).collect()
    }

    #[test]
    fn a_report_shows_both_ends_with_bounded_labels() {
        let principals = ["hub", "node:secret-a", "node:secret-b", "bus:secret-bus"];
        let directory = json!({"version": 14, "sha256": "secret-digest", "principals": 15});
        let text = exposition(&reported(&principals, &directory));
        let bus = r#"orbit_bus_inspect_up 1
orbit_bus_connections{role="hub"} 1
orbit_bus_connections{role="node"} 2
orbit_bus_connections{role="bus"} 1
orbit_bus_connections{role="user"} 0
orbit_bus_nodes_online 2
orbit_bus_streams 11
orbit_bus_subscriptions 12
orbit_bus_services 13
orbit_bus_directory_loaded 1
orbit_bus_directory_version 14
orbit_bus_directory_principals 15
orbit_bus_messages_delivered_total 21
orbit_bus_messages_missed_total 22
orbit_bus_quota_refused_total 23
orbit_bus_forbidden_total 24
orbit_bus_connections_refused_total 25
orbit_bus_connections_revoked_total 26
"#;
        assert_eq!(samples(&text), format!("{HUB_SIDE}{bus}"));
        assert!(!text.contains("secret"), "{text}");

        // Each family has one head of its own, right before its samples.
        let mut family = "";
        let mut families = Vec::new();
        for line in text.lines() {
            if let Some(help) = line.strip_prefix("# HELP ") {
                family = help.split_once(' ').unwrap().0;
                assert!(!families.contains(&family), "{family} comes twice");
                families.push(family);
            } else if let Some(kind) = line.strip_prefix("# TYPE ") {
                let expected = match family {
                    "orbit_bus_hub_call_duration_seconds" => "histogram",
                    counter if counter.ends_with("_total") => "counter",
                    _ => "gauge",
                };
                assert_eq!(kind, format!("{family} {expected}"));
            } else {
                assert!(line.starts_with(family), "{line} is not of {family}");
            }
        }
    }

    #[test]
    fn a_connection_has_the_role_of_its_principal_and_no_name() {
        let principals = [
            "hub",
            "node:secret-a",
            "bus:secret-bus",
            "user:secret-person",
            "user:hub",
            "hub:secret",
            "nodes",
            "",
        ];
        let text = exposition(&reported(&principals, &Value::Null));
        for sample in [
            r#"orbit_bus_connections{role="hub"} 1"#,
            r#"orbit_bus_connections{role="node"} 1"#,
            r#"orbit_bus_connections{role="bus"} 1"#,
            r#"orbit_bus_connections{role="user"} 2"#,
            r#"orbit_bus_connections{role="other"} 3"#,
            "orbit_bus_directory_loaded 0",
        ] {
            assert!(text.lines().any(|line| line == sample), "{sample}\n{text}");
        }
        assert!(!text.contains("secret"), "{text}");
        // A bus without a directory has no version of it, not version 0.
        assert!(!text.contains("orbit_bus_directory_version"));
        assert!(!text.contains("orbit_bus_directory_principals"));
    }

    #[test]
    fn a_bus_that_says_nothing_has_no_series() {
        for connected in [true, false] {
            let metrics = BusMetrics {
                hub: BusHubMetrics { connected, ..hub() },
                broker: None,
            };
            let text = exposition(&metrics);
            let hub = HUB_SIDE.replacen(
                "orbit_bus_hub_connected 1",
                &format!("orbit_bus_hub_connected {}", u8::from(connected)),
                1,
            );
            assert_eq!(samples(&text), format!("{hub}orbit_bus_inspect_up 0\n"));
            // No head of a family without a sample either.
            assert_eq!(text.matches("# TYPE ").count(), 6);
        }
    }
}
