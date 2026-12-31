//! The scrape of the Hub's durable event counters. It only renders what one read of the counters found.

use std::{
    fmt::{Display, Write as _},
    time::Duration,
};

use chrono::{DateTime, Utc};
use orbit_extension::{
    Host, HostResult,
    counters::{
        BOUNDS, Baseline, Bounds, COMMAND_BOUNDS, CYCLE_BOUNDS, DELIVERY_BOUNDS, Durations,
        EventCounters, OPERATION_BOUNDS, SCHEDULE_BOUNDS, Series, bound_label,
    },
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
        ["kind"],
        &OPERATION_BOUNDS,
        &counters.durations,
    );
    text.counter(
        "orbit_production_deploys",
        "Finished deploys of production Instances by first result.",
        ["project_id", "result"],
        &counters.deploys,
    );
    text.counter(
        "orbit_commands",
        "Recorded commands by calling node, orbit for the Hub itself or unknown for a refused stranger, and result. Successful reads do not count.",
        ["command", "caller", "status"],
        &counters.commands,
    );
    text.counter(
        "orbit_command_errors",
        "Failed commands by error code.",
        ["command", "code"],
        &counters.command_errors,
    );
    text.durations(
        "orbit_command_duration",
        "How long the counted commands took.",
        ["command"],
        &COMMAND_BOUNDS,
        &counters.command_durations,
    );
    text.counter(
        "orbit_schedule_runs",
        "Ended runs by ID of the Schedule, or of the Project schedule whose run the Hub started, and result.",
        ["schedule", "status"],
        &counters.schedule_runs,
    );
    text.durations(
        "orbit_schedule_run_duration",
        "Time from the start of a run to its end by the same ID. A run without a known start is not in it.",
        ["schedule"],
        &SCHEDULE_BOUNDS,
        &counters.schedule_durations,
    );
    if tasks == Tasks::Shown {
        text.durations(
            "orbit_merge_to_production",
            "Time from a merge to the finish of the first production release that has it.",
            ["project_id"],
            &DELIVERY_BOUNDS,
            &counters.deliveries,
        );
        text.counter(
            "orbit_task_results",
            "Top-level tasks by the result they first ended with.",
            ["project_id", "result"],
            &counters.tasks,
        );
        text.counter(
            "orbit_task_merges",
            "Top-level tasks whose pull request merged, counted at the merge and not at the end of the task.",
            ["project_id"],
            &counters.merges,
        );
        text.counter(
            "orbit_task_reviews",
            "Reviews of tasks that gave a verdict.",
            ["project_id", "verdict"],
            &counters.reviews,
        );
        text.counter(
            "orbit_task_attention",
            "Times that a top-level task needed attention by reason.",
            ["project_id", "cause"],
            &counters.attention,
        );
        text.durations(
            "orbit_task_delivery_duration",
            "Time from the start of a top-level task to its merge, and to its completion. A merged task is in both.",
            ["project_id", "until"],
            &CYCLE_BOUNDS,
            &counters.cycles,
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
        let metric = format!("{name}_total");
        self.head(&metric, "counter", help);
        for one in series {
            self.sample(&metric, &labelled(names, &one.labels), one.value);
        }
        self.baselines(
            name,
            names,
            series.iter().map(|one| (&one.labels, one.baseline)),
        );
    }

    /// When each series of `name` started.
    fn baselines<'s, const LABELS: usize>(
        &mut self,
        name: &str,
        names: [&str; LABELS],
        series: impl Iterator<Item = (&'s [String; LABELS], Baseline)>,
    ) {
        let metric = format!("{name}_baseline_timestamp_seconds");
        self.head(
            &metric,
            "gauge",
            "When the series was recorded: at zero, or with its first count when the baseline is missing.",
        );
        for (values, baseline) in series {
            let mut labels = labelled(names, values);
            labels.push(("baseline", if baseline.zero { "zero" } else { "missing" }));
            self.sample(&metric, &labels, seconds(baseline.at));
        }
    }

    /// The histogram `{name}_seconds`, and when each of its series started.
    fn durations<const LABELS: usize>(
        &mut self,
        name: &str,
        help: &str,
        names: [&str; LABELS],
        bounds: &Bounds,
        durations: &[Durations<LABELS>],
    ) {
        if durations.is_empty() {
            return;
        }
        let metric = format!("{name}_seconds");
        self.head(&metric, "histogram", help);
        let bucket = format!("{metric}_bucket");
        for one in durations {
            let own = labelled(names, &one.labels);
            let bounds = bounds.iter().map(|bound| bound_label(*bound));
            let bounds = bounds.chain(["+Inf".to_owned()]);
            for (bound, count) in bounds.zip(one.cumulative) {
                let mut labels = own.clone();
                labels.push(("le", &bound));
                self.sample(&bucket, &labels, count);
            }
            self.sample(&format!("{metric}_sum"), &own, in_seconds(one.sum_ms));
            self.sample(&format!("{metric}_count"), &own, one.cumulative[BOUNDS]);
        }
        let series = durations.iter().map(|one| (&one.labels, one.baseline));
        self.baselines(name, names, series);
    }
}

fn labelled<'a, const LABELS: usize>(
    names: [&'a str; LABELS],
    values: &'a [String; LABELS],
) -> Vec<(&'a str, &'a str)> {
    names
        .into_iter()
        .zip(values.iter().map(String::as_str))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// What the counters from before those of commands and schedules hold.
    fn counters() -> EventCounters {
        let at = DateTime::from_timestamp(1_800_000_000, 500_000_000).unwrap();
        let baseline = |zero| Baseline { at, zero };
        let one = |zero| Series {
            labels: ["7".to_owned(), "completed".to_owned()],
            value: 2,
            baseline: baseline(zero),
        };
        let mut cumulative = [3; BOUNDS + 1];
        cumulative[0] = 1;
        EventCounters {
            epoch: "e1".into(),
            started_at: at,
            operations: vec![Series {
                labels: ["node.converge".into(), "*".into(), "failed".into()],
                value: 1,
                baseline: baseline(false),
            }],
            durations: vec![Durations {
                labels: ["a\"b\\c".into()],
                cumulative,
                sum_ms: 7250,
                baseline: baseline(true),
            }],
            deploys: Vec::new(),
            deliveries: vec![Durations {
                labels: ["7".into()],
                cumulative,
                sum_ms: 90_000,
                baseline: baseline(true),
            }],
            tasks: vec![one(true)],
            merges: vec![Series {
                labels: ["7".into()],
                value: 4,
                baseline: baseline(true),
            }],
            reviews: vec![Series {
                labels: ["7".into(), "changes_requested".into()],
                value: 5,
                baseline: baseline(true),
            }],
            attention: vec![Series {
                labels: ["7".into(), "turn_failed".into()],
                value: 1,
                baseline: baseline(false),
            }],
            cycles: vec![Durations {
                labels: ["7".into(), "merge".into()],
                cumulative,
                sum_ms: 90_500,
                baseline: baseline(true),
            }],
            tokens: Vec::new(),
            unattributed: vec![Series {
                labels: ["input".into()],
                value: 9,
                baseline: baseline(true),
            }],
            commands: Vec::new(),
            command_errors: Vec::new(),
            command_durations: Vec::new(),
            schedule_runs: Vec::new(),
            schedule_durations: Vec::new(),
        }
    }

    /// The same with a failed command of a node and a run of a schedule.
    fn with_commands_and_schedules() -> EventCounters {
        let at = DateTime::from_timestamp(1_800_000_000, 500_000_000).unwrap();
        let baseline = |zero| Baseline { at, zero };
        let mut cumulative = [2; BOUNDS + 1];
        cumulative[0] = 1;
        let durations = |label: &str, sum_ms| Durations {
            labels: [label.into()],
            cumulative,
            sum_ms,
            baseline: baseline(false),
        };
        EventCounters {
            commands: vec![Series {
                labels: ["node:update".into(), "web-1".into(), "failed".into()],
                value: 2,
                baseline: baseline(false),
            }],
            command_errors: vec![Series {
                labels: ["node:update".into(), "node.unreachable".into()],
                value: 2,
                baseline: baseline(false),
            }],
            command_durations: vec![durations("node:update", 3)],
            schedule_runs: vec![Series {
                labels: ["s1".into(), "succeeded".into()],
                value: 2,
                baseline: baseline(true),
            }],
            schedule_durations: vec![durations("s1", 6500)],
            ..counters()
        }
    }

    #[test]
    fn every_series_names_its_epoch_and_the_tasks_switch_hides_only_its_own() {
        let counters = counters();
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
            "# TYPE orbit_task_merges_total counter",
            r#"orbit_task_merges_total{epoch="e1",project_id="7"} 4"#,
            r#"orbit_task_reviews_total{epoch="e1",project_id="7",verdict="changes_requested"} 5"#,
            r#"orbit_task_attention_total{epoch="e1",project_id="7",cause="turn_failed"} 1"#,
            r#"orbit_task_attention_baseline_timestamp_seconds{epoch="e1",project_id="7",cause="turn_failed",baseline="missing"} 1800000000.5"#,
            "# TYPE orbit_task_delivery_duration_seconds histogram",
            r#"orbit_task_delivery_duration_seconds_bucket{epoch="e1",project_id="7",until="merge",le="300"} 1"#,
            r#"orbit_task_delivery_duration_seconds_bucket{epoch="e1",project_id="7",until="merge",le="604800"} 3"#,
            r#"orbit_task_delivery_duration_seconds_bucket{epoch="e1",project_id="7",until="merge",le="+Inf"} 3"#,
            r#"orbit_task_delivery_duration_seconds_sum{epoch="e1",project_id="7",until="merge"} 90.5"#,
            r#"orbit_task_delivery_duration_seconds_count{epoch="e1",project_id="7",until="merge"} 3"#,
            r#"orbit_task_delivery_duration_baseline_timestamp_seconds{epoch="e1",project_id="7",until="merge",baseline="zero"} 1800000000.5"#,
        ] {
            assert!(shown.lines().any(|shown| shown == line), "{line}\n{shown}");
        }
        for rolling in [
            "throughput",
            "cycle_time",
            "review_rounds",
            "failures_by_cause",
        ] {
            assert!(
                !shown.contains(&format!("orbit_task_{rolling}")),
                "{rolling}"
            );
        }
        let hidden = exposition(&counters, Tasks::Hidden);
        assert!(!hidden.contains("orbit_task_"), "{hidden}");
        assert!(!hidden.contains("orbit_merge_"), "{hidden}");
        assert!(shown.starts_with(&hidden));
    }

    /// `counters.prom` is the exposition of [`counters`] from before commands and schedules were counted.
    #[test]
    fn commands_and_schedules_change_no_line_of_the_other_counters() {
        let before = include_str!("counters.prom");
        assert_eq!(exposition(&counters(), Tasks::Shown), before);
        let added = |line: &&str| {
            let name = line
                .trim_start_matches("# HELP ")
                .trim_start_matches("# TYPE ");
            name.starts_with("orbit_command") || name.starts_with("orbit_schedule_")
        };
        let shown = exposition(&with_commands_and_schedules(), Tasks::Shown);
        let rest: Vec<_> = shown.lines().filter(|line| !added(line)).collect();
        assert_eq!(rest, before.lines().collect::<Vec<_>>());
    }

    #[test]
    fn commands_and_schedules_have_their_labels_steps_epoch_and_baselines() {
        let counters = with_commands_and_schedules();
        // They belong to the Hub, so the Tasks switch leaves them.
        for tasks in [Tasks::Shown, Tasks::Hidden] {
            let shown = exposition(&counters, tasks);
            for line in [
                "# TYPE orbit_commands_total counter",
                r#"orbit_commands_total{epoch="e1",command="node:update",caller="web-1",status="failed"} 2"#,
                r#"orbit_commands_baseline_timestamp_seconds{epoch="e1",command="node:update",caller="web-1",status="failed",baseline="missing"} 1800000000.5"#,
                "# TYPE orbit_command_errors_total counter",
                r#"orbit_command_errors_total{epoch="e1",command="node:update",code="node.unreachable"} 2"#,
                r#"orbit_command_errors_baseline_timestamp_seconds{epoch="e1",command="node:update",code="node.unreachable",baseline="missing"} 1800000000.5"#,
                "# TYPE orbit_command_duration_seconds histogram",
                r#"orbit_command_duration_seconds_bucket{epoch="e1",command="node:update",le="0.001"} 1"#,
                r#"orbit_command_duration_seconds_bucket{epoch="e1",command="node:update",le="0.005"} 2"#,
                r#"orbit_command_duration_seconds_bucket{epoch="e1",command="node:update",le="60"} 2"#,
                r#"orbit_command_duration_seconds_bucket{epoch="e1",command="node:update",le="+Inf"} 2"#,
                r#"orbit_command_duration_seconds_sum{epoch="e1",command="node:update"} 0.003"#,
                r#"orbit_command_duration_seconds_count{epoch="e1",command="node:update"} 2"#,
                r#"orbit_command_duration_baseline_timestamp_seconds{epoch="e1",command="node:update",baseline="missing"} 1800000000.5"#,
                "# TYPE orbit_schedule_runs_total counter",
                r#"orbit_schedule_runs_total{epoch="e1",schedule="s1",status="succeeded"} 2"#,
                r#"orbit_schedule_runs_baseline_timestamp_seconds{epoch="e1",schedule="s1",status="succeeded",baseline="zero"} 1800000000.5"#,
                "# TYPE orbit_schedule_run_duration_seconds histogram",
                r#"orbit_schedule_run_duration_seconds_bucket{epoch="e1",schedule="s1",le="1"} 1"#,
                r#"orbit_schedule_run_duration_seconds_bucket{epoch="e1",schedule="s1",le="21600"} 2"#,
                r#"orbit_schedule_run_duration_seconds_sum{epoch="e1",schedule="s1"} 6.5"#,
                r#"orbit_schedule_run_duration_seconds_count{epoch="e1",schedule="s1"} 2"#,
                r#"orbit_schedule_run_duration_baseline_timestamp_seconds{epoch="e1",schedule="s1",baseline="missing"} 1800000000.5"#,
            ] {
                assert!(shown.lines().any(|shown| shown == line), "{line}\n{shown}");
            }
        }
    }

    /// `ORBIT_TEST_PROMTOOL` names the promtool of a Prometheus release.
    #[test]
    #[ignore = "needs ORBIT_TEST_PROMTOOL"]
    fn promtool_reads_the_exposition() {
        use std::io::Write as _;
        let promtool = std::env::var("ORBIT_TEST_PROMTOOL").expect("ORBIT_TEST_PROMTOOL");
        let shown = exposition(&with_commands_and_schedules(), Tasks::Shown);
        for (text, accepted) in [(shown.clone(), true), (shown.replacen('"', "", 1), false)] {
            let mut check = std::process::Command::new(&promtool)
                .args(["check", "metrics"])
                .stdin(std::process::Stdio::piped())
                .stderr(std::process::Stdio::piped())
                .spawn()
                .unwrap();
            let mut stdin = check.stdin.take().unwrap();
            stdin.write_all(text.as_bytes()).unwrap();
            drop(stdin);
            let check = check.wait_with_output().unwrap();
            assert_eq!(check.status.success(), accepted, "{check:?}");
        }
    }
}
