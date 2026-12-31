//! The rolling 30-day gauges of task delivery. The Metrics node computes them from its copy of the task facts, and this only
//! renders its answer. Without a current answer the scrape fails, so that Prometheus has a gap and no false zero.

use std::fmt::Write as _;

use chrono::Utc;
use orbit_extension::{
    Host, HostResult,
    task_insights::{ProjectTaskInsights, TaskInsights},
};

pub(super) async fn scrape(host: &dyn Host, insights: &dyn TaskInsights) -> HostResult<String> {
    if !host.extension_enabled("tasks").await? {
        return Ok(String::new());
    }

    match insights.rolling(host, Utc::now()).await {
        Ok(projects) => Ok(exposition(&projects)),
        Err(error) if error.status == 409 && error.code == "extension.disabled" => {
            Ok(String::new())
        }
        Err(error) => Err(error),
    }
}

fn exposition(projects: &[ProjectTaskInsights]) -> String {
    let mut text = String::new();
    if projects.is_empty() {
        return text;
    }

    let metric = "orbit_task_throughput";
    gauge(
        &mut text,
        metric,
        "Task outcomes recorded in the last 30 days.",
    );
    for project in projects {
        let id = project.project_id;
        let counts = project.throughput;
        for (outcome, count) in [
            ("completed", counts.completed),
            ("failed", counts.failed),
            ("merged", counts.merged),
        ] {
            writeln!(
                text,
                "{metric}{{project_id=\"{id}\",outcome=\"{outcome}\"}} {count}"
            )
            .expect("writing to a String cannot fail");
        }
    }

    let metric = "orbit_task_cycle_time_seconds";
    gauge(
        &mut text,
        metric,
        "Task delivery time quantiles in the last 30 days.",
    );
    for project in projects {
        let id = project.project_id;
        let time = project.cycle_time_seconds;
        for (quantile, seconds) in [("0.5", time.p50), ("0.9", time.p90), ("0.95", time.p95)] {
            if let Some(seconds) = seconds {
                writeln!(
                    text,
                    "{metric}{{project_id=\"{id}\",quantile=\"{quantile}\"}} {seconds}"
                )
                .expect("writing to a String cannot fail");
            }
        }
    }

    let metric = "orbit_task_cycle_time_samples";
    gauge(
        &mut text,
        metric,
        "Tasks with a recorded delivery time in the last 30 days.",
    );
    for project in projects {
        let id = project.project_id;
        let count = project.cycle_time_seconds.samples;
        writeln!(text, "{metric}{{project_id=\"{id}\"}} {count}")
            .expect("writing to a String cannot fail");
    }

    let metric = "orbit_task_review_rounds";
    gauge(
        &mut text,
        metric,
        "Review rounds for tasks completed, failed, or merged in the last 30 days.",
    );
    for project in projects {
        let id = project.project_id;
        let count = project.review_rounds;
        writeln!(text, "{metric}{{project_id=\"{id}\"}} {count}")
            .expect("writing to a String cannot fail");
    }

    let metric = "orbit_task_failures_by_cause";
    gauge(
        &mut text,
        metric,
        "Task attention flags raised in the last 30 days, by reason.",
    );
    for project in projects {
        let id = project.project_id;
        for (cause, count) in &project.failure_causes {
            let cause = cause
                .replace('\\', "\\\\")
                .replace('"', "\\\"")
                .replace('\n', "\\n");
            writeln!(
                text,
                "{metric}{{project_id=\"{id}\",cause=\"{cause}\"}} {count}"
            )
            .expect("writing to a String cannot fail");
        }
    }

    text
}

fn gauge(text: &mut String, metric: &str, help: &str) {
    writeln!(text, "# HELP {metric} {help}\n# TYPE {metric} gauge")
        .expect("writing to a String cannot fail");
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use orbit_extension::task_insights::{ProjectTaskInsights, TaskCycleTime, TaskThroughput};

    use super::exposition;

    const NONE: TaskCycleTime = TaskCycleTime {
        samples: 0,
        p50: None,
        p90: None,
        p95: None,
    };

    #[test]
    fn groups_samples_and_escapes_failure_labels() {
        let text = exposition(&[
            ProjectTaskInsights {
                project_id: 1,
                throughput: TaskThroughput {
                    completed: 1,
                    failed: 1,
                    merged: 1,
                },
                cycle_time_seconds: TaskCycleTime {
                    samples: 1,
                    p50: Some(12.5),
                    p90: Some(12.5),
                    p95: Some(12.5),
                },
                unblocked_queue_wait_seconds: NONE,
                blocked_by_wait_seconds: NONE,
                review_rounds: 2,
                failure_causes: BTreeMap::from([("check\\\"failed\nretry".into(), 1)]),
            },
            ProjectTaskInsights {
                project_id: 2,
                throughput: TaskThroughput {
                    completed: 0,
                    failed: 1,
                    merged: 0,
                },
                cycle_time_seconds: NONE,
                unblocked_queue_wait_seconds: NONE,
                blocked_by_wait_seconds: NONE,
                review_rounds: 0,
                failure_causes: BTreeMap::from([("unknown".into(), 1)]),
            },
        ]);
        let samples: Vec<_> = text.lines().filter(|line| !line.starts_with('#')).collect();
        assert_eq!(
            samples,
            [
                r#"orbit_task_throughput{project_id="1",outcome="completed"} 1"#,
                r#"orbit_task_throughput{project_id="1",outcome="failed"} 1"#,
                r#"orbit_task_throughput{project_id="1",outcome="merged"} 1"#,
                r#"orbit_task_throughput{project_id="2",outcome="completed"} 0"#,
                r#"orbit_task_throughput{project_id="2",outcome="failed"} 1"#,
                r#"orbit_task_throughput{project_id="2",outcome="merged"} 0"#,
                r#"orbit_task_cycle_time_seconds{project_id="1",quantile="0.5"} 12.5"#,
                r#"orbit_task_cycle_time_seconds{project_id="1",quantile="0.9"} 12.5"#,
                r#"orbit_task_cycle_time_seconds{project_id="1",quantile="0.95"} 12.5"#,
                r#"orbit_task_cycle_time_samples{project_id="1"} 1"#,
                r#"orbit_task_cycle_time_samples{project_id="2"} 0"#,
                r#"orbit_task_review_rounds{project_id="1"} 2"#,
                r#"orbit_task_review_rounds{project_id="2"} 0"#,
                r#"orbit_task_failures_by_cause{project_id="1",cause="check\\\"failed\nretry"} 1"#,
                r#"orbit_task_failures_by_cause{project_id="2",cause="unknown"} 1"#,
            ]
        );
        assert!(text.ends_with('\n'));

        // Without a sample there is no percentile, and without a Project there is nothing at all.
        assert!(!text.contains(r#"quantile="0.5"} 0"#));
        assert!(!text.contains(r#"cycle_time_seconds{project_id="2""#));
        assert_eq!(exposition(&[]), "");
        // Every family is a gauge of its own. The event counters have none of these names, so no signal is scraped twice.
        let families: Vec<_> = text
            .lines()
            .filter_map(|l| l.strip_prefix("# TYPE "))
            .collect();
        assert_eq!(
            families,
            [
                "orbit_task_throughput gauge",
                "orbit_task_cycle_time_seconds gauge",
                "orbit_task_cycle_time_samples gauge",
                "orbit_task_review_rounds gauge",
                "orbit_task_failures_by_cause gauge",
            ]
        );
    }
}
