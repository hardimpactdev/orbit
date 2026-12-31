//! The scrape of the Hub's durable event counters. It only renders what one read of the counters found.

use std::{
    fmt::{Display, Write as _},
    time::Duration,
};

use chrono::{DateTime, Utc};
use orbit_extension::{
    Host, HostResult,
    counters::{Baseline, Bounds, Durations, EventCounters, Series},
};

/// Whether the scrape shows what Tasks counted. Its switch hides that, and the counting goes on without it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Tasks {
    Shown,
    Hidden,
}

pub(super) async fn scrape(host: &dyn Host) -> HostResult<String> {
    let tasks = if host.extension_enabled("tasks").await? {
        Tasks::Shown
    } else {
        Tasks::Hidden
    };
    Ok(exposition(&host.event_counters().await?, tasks))
}

fn exposition(counters: &EventCounters, tasks: Tasks) -> String {
    let mut text = Text {
        epoch: &counters.epoch,
        text: String::new(),
    };
    let metric = "orbit_counter_epoch_start_timestamp_seconds";
    text.head(
        metric,
        "gauge",
        "When the epoch of every counter here started. A database restore starts another one.",
    );
    text.sample(metric, &[], seconds(counters.started_at));
    text.counter(
        "orbit_operations",
        "Finished Operations by recorded kind, recorded node and first final status.",
        ["kind", "node", "status"],
        &counters.operations,
    );
    text.durations(
        "orbit_operation_duration",
        "Time from the creation of an Operation to its finish by recorded kind.",
        "kind",
        &Durations::OPERATIONS,
        &counters.durations,
    );
    text.counter(
        "orbit_production_deploys",
        "Finished deploys of production Instances by first result.",
        ["project_id", "result"],
        &counters.deploys,
    );
    if tasks == Tasks::Shown {
        text.durations(
            "orbit_merge_to_production",
            "Time from a merge to the finish of the first production release that has it.",
            "project_id",
            &Durations::DELIVERIES,
            &counters.deliveries,
        );
        text.counter(
            "orbit_task_results",
            "Top-level tasks by the result they first ended with.",
            ["project_id", "result"],
            &counters.tasks,
        );
        text.counter(
            "orbit_task_tokens",
            "Tokens of the complete conversations of ended tasks by model.",
            ["provider", "model", "type"],
            &counters.tokens,
        );
        text.counter(
            "orbit_task_unattributed_tokens",
            "Tokens of the same conversations whose usage names no model.",
            ["type"],
            &counters.unattributed,
        );
    }
    text.text
}

fn seconds(at: DateTime<Utc>) -> f64 {
    in_seconds(u64::try_from(at.timestamp_millis()).unwrap_or(0))
}

fn in_seconds(milliseconds: u64) -> f64 {
    Duration::from_millis(milliseconds).as_secs_f64()
}

struct Text<'a> {
    epoch: &'a str,
    text: String,
}

impl Text<'_> {
    fn head(&mut self, metric: &str, kind: &str, help: &str) {
        writeln!(self.text, "# HELP {metric} {help}\n# TYPE {metric} {kind}")
            .expect("writing to a String cannot fail");
    }

    fn sample(&mut self, metric: &str, labels: &[(&str, &str)], value: impl Display) {
        write!(self.text, "{metric}{{epoch=\"{}\"", self.epoch)
            .expect("writing to a String cannot fail");
        for (name, label) in labels {
            let label = label
                .replace('\\', "\\\\")
                .replace('"', "\\\"")
                .replace('\n', "\\n");
            write!(self.text, ",{name}=\"{label}\"").expect("writing to a String cannot fail");
        }
        writeln!(self.text, "}} {value}").expect("writing to a String cannot fail");
    }

    /// `{name}_total`, and when each of its series started.
    fn counter<const LABELS: usize>(
        &mut self,
        name: &str,
        help: &str,
        names: [&str; LABELS],
        series: &[Series<LABELS>],
    ) {
        if series.is_empty() {
            return;
        }
        let labels = |one: &Series<LABELS>| -> Vec<(String, String)> {
            let names = names.iter().map(ToString::to_string);
            names.zip(one.labels.iter().cloned()).collect()
        };
        let metric = format!("{name}_total");
        self.head(&metric, "counter", help);
        for one in series {
            self.sample(&metric, &borrowed(&labels(one)), one.value);
        }
        self.baselines(name, series.iter().map(|one| (labels(one), one.baseline)));
    }

    fn baselines(
        &mut self,
        name: &str,
        series: impl Iterator<Item = (Vec<(String, String)>, Baseline)>,
    ) {
        let metric = format!("{name}_baseline_timestamp_seconds");
        self.head(
            &metric,
            "gauge",
            "When the series was recorded: at zero, or with its first count when the baseline is missing.",
        );
        for (labels, baseline) in series {
            let mut labels = borrowed(&labels);
            labels.push(("baseline", if baseline.zero { "zero" } else { "missing" }));
            self.sample(&metric, &labels, seconds(baseline.at));
        }
    }

    /// The histogram `{name}_seconds` by `label`, and when each of its series started.
    fn durations(
        &mut self,
        name: &str,
        help: &str,
        label: &str,
        bounds: &Bounds,
        durations: &[Durations],
    ) {
        if durations.is_empty() {
            return;
        }
        let metric = format!("{name}_seconds");
        self.head(&metric, "histogram", help);
        let bucket = format!("{metric}_bucket");
        for one in durations {
            let own = (label, one.label.as_str());
            let bounds = bounds.iter().map(u32::to_string);
            let bounds = bounds.chain(["+Inf".to_owned()]);
            for (bound, count) in bounds.zip(one.cumulative) {
                self.sample(&bucket, &[own, ("le", &bound)], count);
            }
            self.sample(&format!("{metric}_sum"), &[own], in_seconds(one.sum_ms));
            let count = one.cumulative[one.cumulative.len() - 1];
            self.sample(&format!("{metric}_count"), &[own], count);
        }
        self.baselines(
            name,
            durations
                .iter()
                .map(|one| (vec![(label.to_owned(), one.label.clone())], one.baseline)),
        );
    }
}

fn borrowed(labels: &[(String, String)]) -> Vec<(&str, &str)> {
    labels
        .iter()
        .map(|(name, label)| (name.as_str(), label.as_str()))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_series_names_its_epoch_and_the_tasks_switch_hides_only_its_own() {
        let at = DateTime::from_timestamp(1_800_000_000, 500_000_000).unwrap();
        let baseline = |zero| Baseline { at, zero };
        let one = |zero| Series {
            labels: ["7".to_owned(), "completed".to_owned()],
            value: 2,
            baseline: baseline(zero),
        };
        let mut cumulative = [3; Durations::OPERATIONS.len() + 1];
        cumulative[0] = 1;
        let counters = EventCounters {
            epoch: "e1".into(),
            started_at: at,
            operations: vec![Series {
                labels: ["node.converge".into(), "*".into(), "failed".into()],
                value: 1,
                baseline: baseline(false),
            }],
            durations: vec![Durations {
                label: "a\"b\\c".into(),
                cumulative,
                sum_ms: 7250,
                baseline: baseline(true),
            }],
            deploys: Vec::new(),
            deliveries: vec![Durations {
                label: "7".into(),
                cumulative,
                sum_ms: 90_000,
                baseline: baseline(true),
            }],
            tasks: vec![one(true)],
            tokens: Vec::new(),
            unattributed: vec![Series {
                labels: ["input".into()],
                value: 9,
                baseline: baseline(true),
            }],
        };
        let shown = exposition(&counters, Tasks::Shown);
        for line in [
            r#"orbit_counter_epoch_start_timestamp_seconds{epoch="e1"} 1800000000.5"#,
            r#"orbit_operations_total{epoch="e1",kind="node.converge",node="*",status="failed"} 1"#,
            r#"orbit_operations_baseline_timestamp_seconds{epoch="e1",kind="node.converge",node="*",status="failed",baseline="missing"} 1800000000.5"#,
            "# TYPE orbit_operation_duration_seconds histogram",
            r#"orbit_operation_duration_seconds_bucket{epoch="e1",kind="a\"b\\c",le="1"} 1"#,
            r#"orbit_operation_duration_seconds_bucket{epoch="e1",kind="a\"b\\c",le="+Inf"} 3"#,
            r#"orbit_operation_duration_seconds_sum{epoch="e1",kind="a\"b\\c"} 7.25"#,
            r#"orbit_operation_duration_seconds_count{epoch="e1",kind="a\"b\\c"} 3"#,
            "# TYPE orbit_merge_to_production_seconds histogram",
            r#"orbit_merge_to_production_seconds_bucket{epoch="e1",project_id="7",le="60"} 1"#,
            r#"orbit_merge_to_production_seconds_bucket{epoch="e1",project_id="7",le="2592000"} 3"#,
            r#"orbit_merge_to_production_seconds_sum{epoch="e1",project_id="7"} 90"#,
            r#"orbit_merge_to_production_seconds_count{epoch="e1",project_id="7"} 3"#,
            r#"orbit_merge_to_production_baseline_timestamp_seconds{epoch="e1",project_id="7",baseline="zero"} 1800000000.5"#,
            "# TYPE orbit_task_results_total counter",
            r#"orbit_task_results_total{epoch="e1",project_id="7",result="completed"} 2"#,
            r#"orbit_task_results_baseline_timestamp_seconds{epoch="e1",project_id="7",result="completed",baseline="zero"} 1800000000.5"#,
            r#"orbit_task_unattributed_tokens_total{epoch="e1",type="input"} 9"#,
        ] {
            assert!(shown.lines().any(|shown| shown == line), "{line}\n{shown}");
        }
        let hidden = exposition(&counters, Tasks::Hidden);
        assert!(!hidden.contains("orbit_task_"), "{hidden}");
        assert!(!hidden.contains("orbit_merge_"), "{hidden}");
        assert!(shown.starts_with(&hidden));
    }
}
