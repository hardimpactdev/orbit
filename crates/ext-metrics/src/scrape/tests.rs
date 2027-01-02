use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    process::Command,
};

use regex::Regex;

use super::{CGROUP_METRICS, MACHINE_METRICS, PROCESS_CPU, PROCESS_MEMORY, config, kept};

const SAMPLE: &str = include_str!("cadvisor.prom");
const DOCS: &str = include_str!("../../../../docs/concepts/metrics.mdx");
/// How the docs read an Instance's ID off its `id` label.
const INSTANCE: &str = "/lxc\\.payload\\.[^/_]+_instance-([0-9]+)(?:-[0-9a-f]+)?";

type Labels = BTreeMap<String, String>;

/// The samples of a scrape as Prometheus sees them: the metric's name is a label, and those of the target are there.
fn scraped(text: &str, job: &str, node: &str) -> Vec<Labels> {
    let label = Regex::new(r#"([a-z_]+)="([^"]*)""#).unwrap();
    text.lines()
        .filter(|line| !line.starts_with('#'))
        .map(|line| {
            let end = line.find(['{', ' ']).unwrap();
            let mut labels = Labels::from([
                ("__name__".to_owned(), line[..end].to_owned()),
                ("job".to_owned(), job.to_owned()),
                ("node".to_owned(), node.to_owned()),
            ]);
            let read = label.captures_iter(&line[end..]);
            labels.extend(read.map(|found| (found[1].to_owned(), found[2].to_owned())));
            labels
        })
        .collect()
}

/// What Prometheus stores of the `samples` of an exporter that reads Instances. An expression matches whole values.
fn stored(samples: Vec<Labels>) -> Vec<Labels> {
    let whole = Regex::new(&format!("^(?s:{})$", kept())).unwrap();
    let keep = |labels: &Labels| {
        let value = |name: &str| labels.get(name).cloned().unwrap_or_default();
        whole.is_match(&["__name__", "id", "name"].map(value).join(";"))
    };
    samples.into_iter().filter(keep).collect()
}

fn values<'a>(samples: &'a [Labels], label: &str) -> BTreeSet<&'a str> {
    let found = samples.iter().filter_map(|labels| labels.get(label));
    found.map(String::as_str).collect()
}

#[test]
fn only_whole_instances_docker_containers_and_the_node_are_kept() {
    let before = scraped(SAMPLE, "cadvisor", "app-dev");
    let after = stored(before.clone());
    let docker = [
        format!("/docker/{}", "c3".repeat(32)),
        format!("/system.slice/docker-{}.scope", "b2".repeat(32)),
    ];
    let kept = [
        "/",
        docker[0].as_str(),
        // Two Instances, one of them a production release.
        "/lxc.payload.orbit-instances_instance-42",
        "/lxc.payload.orbit-releases_instance-57-0a1b2c3",
        // Incus takes this project and this name, and it is no Docker container.
        "/lxc.payload.team.a;b_docker-lxc-payload-X",
        docker[1].as_str(),
    ];
    assert_eq!(values(&after, "id"), BTreeSet::from(kept));

    let mut metrics = BTreeSet::from(CGROUP_METRICS);
    metrics.extend(MACHINE_METRICS);
    assert_eq!(values(&after, "__name__"), metrics);
    assert_eq!(
        after.len(),
        kept.len() * CGROUP_METRICS.len() + MACHINE_METRICS.len()
    );
    // Every sample is one that cAdvisor sent, with all of its labels and no other.
    assert!(after.iter().all(|labels| before.contains(labels)));
    let instance = |labels: &&Labels| labels.get("id").is_some_and(|id| id == kept[2]);
    let names = |labels: &Labels| labels.keys().cloned().collect::<Vec<_>>().join(" ");
    assert_eq!(
        after
            .iter()
            .filter(instance)
            .map(names)
            .collect::<BTreeSet<_>>(),
        BTreeSet::from([
            "__name__ cpu id job node".to_owned(),
            "__name__ id job node".to_owned()
        ])
    );
}

/// Of all that is inside Instances only Orbit's own Processes stay, each with two series.
#[test]
fn a_process_inside_an_instance_keeps_its_cpu_and_memory_and_nothing_else_does() {
    let instance = "/lxc.payload.orbit-instances_instance-42";
    let release = "/lxc.payload.orbit-releases_instance-57-0a1b2c3";
    let processes = [
        format!("{instance}/system.slice/orbit-process-3-queue.service"),
        format!("{instance}/system.slice/orbit-process-31-vite-2.service"),
        format!("{release}/system.slice/orbit-process-8-queue.service"),
    ];
    let others = [
        // Another service, what is inside a Process, and what only looks like one.
        format!("{instance}/system.slice/orbit-agent.service"),
        format!("{instance}/system.slice/orbit-process-3-queue.service/worker"),
        format!("{instance}/system.slice/orbit-process-queue.service"),
        format!("{instance}/system.slice/orbit-process-3-queue.scope"),
        format!("{instance}/system.slice/orbit-process-3-a;b.service"),
        format!("{instance}/user.slice/orbit-process-3-queue.service"),
        format!("{instance}{instance}/system.slice/orbit-process-3-queue.service"),
        // One of the node itself.
        "/system.slice/orbit-process-5-worker.service".into(),
    ];
    let metrics = [
        &CGROUP_METRICS[..],
        &["container_last_seen", "container_memory_rss"],
    ]
    .concat();
    let lines = metrics.iter().flat_map(|metric| {
        let groups = processes.iter().chain(&others);
        groups.map(move |group| format!("{metric}{{id=\"{group}\"}} 1\n"))
    });
    let after = stored(scraped(&lines.collect::<String>(), "cadvisor", "app-dev"));
    assert_eq!(
        values(&after, "id"),
        processes.iter().map(String::as_str).collect()
    );
    assert_eq!(
        values(&after, "__name__"),
        BTreeSet::from([PROCESS_CPU, PROCESS_MEMORY])
    );
    assert_eq!(after.len(), 2 * processes.len());
}

/// The ID in the group's name is what an Instance keeps for life. The rule and the exporter know no Instance, so nothing has to
/// change or restart for one that comes or goes.
#[test]
fn instances_are_told_apart_by_their_id_through_their_whole_life() {
    let instance = Regex::new(&format!("^(?:{INSTANCE})$")).unwrap();
    let seen = |node: &str, groups: &[&str]| {
        let lines = groups
            .iter()
            .flat_map(|group| {
                ["", "/init.scope", "/system.slice/web.service"].map(|rest| (group, rest))
            })
            .map(|(group, rest)| {
                format!(
                    "container_memory_working_set_bytes{{id=\"/lxc.payload.{group}{rest}\"}} 1\n"
                )
            });
        let kept = stored(scraped(&lines.collect::<String>(), "cadvisor", node));
        kept.into_iter()
            .map(|labels| {
                let id = instance
                    .captures(&labels["id"])
                    .map(|found| found[1].to_owned());
                (labels["node"].clone(), id.expect("an Instance"))
            })
            .collect::<Vec<_>>()
    };
    let on = |node: &str, ids: &[&str]| -> Vec<_> {
        ids.iter()
            .map(|id| (node.to_owned(), (*id).to_owned()))
            .collect()
    };
    let one = "orbit-instances_instance-42";
    let two = "orbit-instances_instance-420";
    assert_eq!(seen("a", &[one]), on("a", &["42"]));
    // Created. A new name in Orbit, and a sleeping Instance's frozen container, leave the group as it is.
    assert_eq!(seen("a", &[one, two]), on("a", &["42", "420"]));
    // One that sleeps stopped has no group until it wakes.
    assert_eq!(seen("a", &[two]), on("a", &["420"]));
    assert_eq!(seen("a", &[one, two]), on("a", &["42", "420"]));
    // Moved to another node, and removed.
    assert_eq!(seen("b", &[one]), on("b", &["42"]));
    assert_eq!(seen("a", &[]), []);
    // The next deploy of a production Instance is another container of the same Instance.
    let releases = [
        "orbit-releases_instance-57-0a1b2c3",
        "orbit-releases_instance-57-9f8e7d6",
    ];
    assert_eq!(seen("p", &releases), on("p", &["57", "57"]));
}

#[test]
fn the_docs_list_what_is_kept_and_how_to_find_an_instance() {
    for metric in CGROUP_METRICS.iter().chain(&MACHINE_METRICS) {
        assert!(DOCS.contains(&format!("| `{metric}` |")), "{metric}");
    }
    // PromQL escapes the backslashes once more.
    assert!(DOCS.contains(&INSTANCE.replace('\\', "\\\\")));
}

/// Every target is in exactly one job. Only that of the exporters that read Instances has a rule on samples.
#[test]
fn the_configuration_keeps_the_rule_to_exporters_that_read_instances() {
    let job = |name: &str, action: &str| {
        format!(
            "  - job_name: {name}\n    http_sd_configs:\n      - url: http://10.44.0.7:8080/api/v1/metrics/discovery\n        refresh_interval: 30s\n    relabel_configs:\n      - source_labels: [__orbit_reads_instances]\n        regex: 'true'\n        action: {action}\n"
        )
    };
    let rule = kept();
    assert_eq!(
        config("10.44.0.7:8080".parse().unwrap()),
        format!(
            "global:\n  scrape_interval: 60s\nscrape_configs:\n{}{}    metric_relabel_configs:\n      - source_labels: [__name__, id, name]\n        regex: '{rule}'\n        action: keep\n",
            job("orbit", "drop"),
            job("orbit-instances", "keep"),
        )
    );
    // Single quotes keep YAML from reading anything in it.
    assert!(!rule.contains('\''));
}

/// `ORBIT_TEST_PROMTOOL` names the promtool of the Prometheus release that Orbit pins.
#[test]
#[ignore = "needs ORBIT_TEST_PROMTOOL"]
fn promtool_accepts_the_configuration_and_refuses_a_broken_one() {
    let promtool = std::env::var("ORBIT_TEST_PROMTOOL").expect("ORBIT_TEST_PROMTOOL");
    let path = std::env::temp_dir().join(format!("orbit-prometheus-{}.yml", uuid::Uuid::new_v4()));
    let config = config("10.44.0.7:8080".parse().unwrap());
    let broken = config.replacen("action: keep", "action: discard", 1);
    for (config, accepted) in [(&config, true), (&broken, false)] {
        fs::write(&path, config).unwrap();
        let check = Command::new(&promtool)
            .args(["check", "config"])
            .arg(&path)
            .output();
        let check = check.unwrap();
        assert_eq!(check.status.success(), accepted, "{check:?}");
    }
    fs::remove_file(path).unwrap();
}
