//! Scheduling for a first app-dev install. The plan itself (including its digest) stays in one order.

use super::{ActionError, Duration, HashSet, Instant, Run, Step, Value, fs, measured};
use crate::executor::roles::{
    instances::Host,
    runtime::{self, Flavor},
};

/// Only stage version directories concurrently. The builder mounts the runtime read-only and writes
/// guest links to `current`, which stays absent until it exits. No host package, link, service, or
/// prune can run in a worker. Provider state belongs to the original run, even on a soft failure.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Work {
    Tools,
    Releases,
    Serial,
}

fn work(step: &Step) -> Work {
    match step {
        Step::RuntimeTool(_) => Work::Tools,
        Step::RuntimeAgentCli { .. } | Step::RuntimeRelease { .. } => Work::Releases,
        _ => Work::Serial,
    }
}

/// The two host workers own different version directories but share a digest-keyed cache.
fn independent(runtime: &[Step]) -> bool {
    let tools: HashSet<_> = runtime
        .iter()
        .filter_map(|step| match step {
            Step::RuntimeTool(tool) => Some(&tool.input().1.dest),
            _ => None,
        })
        .collect();
    runtime.iter().all(|step| match step {
        Step::RuntimeAgentCli { archive, .. } => !tools.contains(&archive.dest),
        Step::RuntimeRelease { archive, .. } => archive
            .as_ref()
            .is_none_or(|archive| !tools.contains(&archive.dest)),
        _ => true,
    })
}

fn new_projects(host: &Host) -> bool {
    let local = orbit_incus::Local::default();
    let deadline = Instant::now() + Duration::from_secs(5);
    std::iter::once(&host.project)
        .chain(&host.nested_project)
        .all(|project| {
            matches!(
                local.query_optional::<Value>(&format!("/1.0/projects/{project}"), deadline),
                Ok(None)
            )
        })
}

pub(super) fn execute(run: &mut Run, steps: &[Step]) -> Result<Vec<Value>, ActionError> {
    let mut changed_paths = HashSet::new();
    let mut fresh_node = None;
    let result = schedule(
        steps,
        |host| fs::read_dir(&host.runtime).is_ok_and(|mut entries| entries.next().is_none()),
        new_projects,
        |step| run.step(step),
        |step| {
            let Step::RuntimeTool(tool) = step else {
                unreachable!()
            };
            let changed = runtime::install_in_batch(tool, &mut fresh_node)?;
            if changed {
                let (root, archive) = tool.input();
                changed_paths.insert(root.to_owned());
                changed_paths.insert(archive.dest.clone());
            }
            Ok(changed)
        },
        |step| Run::default().step(step),
    );
    for path in changed_paths {
        run.mark(&path, true);
    }
    result
}

type Apply<'a> = dyn FnMut(&Step) -> Result<bool, ActionError> + 'a;

fn serial(steps: &[Step], apply: &mut Apply<'_>) -> Result<Vec<Value>, ActionError> {
    steps
        .iter()
        .map(|step| measured(step, || apply(step)))
        .collect()
}

/// The host step maintains existing guests using the finished runtime. Only move it ahead of
/// installation when both projects are known to be new. An uncertain read keeps maintenance serial.
fn schedule(
    steps: &[Step],
    empty: impl FnOnce(&Host) -> bool,
    new_projects: impl FnOnce(&Host) -> bool,
    mut host_step: impl FnMut(&Step) -> Result<bool, ActionError>,
    tools: impl FnMut(&Step) -> Result<bool, ActionError> + Send,
    build: impl FnOnce(&Step) -> Result<bool, ActionError> + Send,
) -> Result<Vec<Value>, ActionError> {
    let [
        before @ ..,
        Step::InstanceHost(host),
        Step::InstanceImage(image),
    ] = steps
    else {
        return serial(steps, &mut host_step);
    };
    if !host.isolated || image.flavor != Flavor::Development || image.project != host.project {
        return serial(steps, &mut host_step);
    }
    let Some(start) = before
        .iter()
        .position(|s| matches!(s, Step::RuntimeTool(_)))
    else {
        return serial(steps, &mut host_step);
    };
    let Some(end) = before
        .iter()
        .position(|s| matches!(s, Step::RuntimePrune { .. }))
    else {
        return serial(steps, &mut host_step);
    };
    let mut report = serial(&steps[..start], &mut host_step)?;
    if end <= start || !empty(host) || !independent(&steps[start..end]) {
        report.extend(serial(&steps[start..], &mut host_step)?);
        return Ok(report);
    }

    // PHP bridge, Incus packages and service, zstd and proxy user. No apt in the host workers.
    let setup = serial(&before[end + 1..], &mut host_step)?;
    let runtime = &steps[start..=end];
    if !new_projects(host) {
        report.extend(serial(runtime, &mut host_step)?);
        report.extend(setup);
        report.extend(serial(&steps[before.len()..], &mut host_step)?);
        return Ok(report);
    }
    let host_step_plan = &steps[before.len()];
    let host_report = measured(host_step_plan, || host_step(host_step_plan))?;
    let image = &steps[before.len() + 1];
    let staged = parallel(runtime, image, tools, &mut host_step, build)?;
    let mut staged = staged.into_iter();
    for step in runtime {
        report.push(if work(step) == Work::Serial {
            measured(step, || host_step(step))?
        } else {
            staged.next().expect("one report per staged version")
        });
    }
    report.extend(setup);
    report.push(host_report);
    report.extend(staged);
    Ok(report)
}

/// Each worker stops at its first error. Always join both scoped threads (including image cleanup)
/// before choosing the earliest failing plan index or publishing any live links.
fn parallel(
    runtime: &[Step],
    image: &Step,
    mut tools: impl FnMut(&Step) -> Result<bool, ActionError> + Send,
    releases: &mut Apply<'_>,
    build: impl FnOnce(&Step) -> Result<bool, ActionError> + Send,
) -> Result<Vec<Value>, ActionError> {
    let stage = |kind, apply: &mut Apply<'_>| {
        let mut results = Vec::new();
        for (index, step) in runtime.iter().enumerate().filter(|(_, s)| work(s) == kind) {
            let result = measured(step, || apply(step));
            let failed = result.is_err();
            results.push((index, result));
            if failed {
                break;
            }
        }
        results
    };
    std::thread::scope(|scope| {
        let image = scope.spawn(move || measured(image, || build(image)));
        let tools = scope.spawn(move || stage(Work::Tools, &mut tools));
        let mut results = stage(Work::Releases, releases);
        results.extend(tools.join().expect("runtime worker panicked"));
        results.sort_unstable_by_key(|(index, _)| *index);
        results
            .into_iter()
            .map(|(_, result)| result)
            .chain([image.join().expect("image worker panicked")])
            .collect()
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::executor::roles::{check, install, runner::describe, tests::settings};
    use std::sync::{
        Barrier,
        atomic::{AtomicBool, Ordering},
    };

    fn plan() -> Vec<Step> {
        let mut s = settings("orbit");
        s.provider_clis = Some(orbit_proto::provider_cli::ApprovedSet::core());
        install("app-dev", &s)
    }

    #[test]
    fn cold_install_overlaps_only_after_host_setup_and_reports_in_plan_order() {
        let steps = plan();
        let digest = check::plan_digest(&steps);
        let ready = AtomicBool::new(false);
        let built = AtomicBool::new(false);
        let start = Barrier::new(3);
        let mut first_tool = true;
        let mut first_release = true;
        let mut zstd = false;
        let report = schedule(
            &steps,
            |_| true,
            |_| true,
            |step| {
                match step {
                    Step::Packages(packages) => {
                        assert!(!ready.load(Ordering::SeqCst));
                        zstd |= packages.iter().any(|name| name == "zstd");
                    }
                    Step::InstanceHost(_) => {
                        assert!(zstd);
                        ready.store(true, Ordering::SeqCst);
                    }
                    Step::RuntimeAgentCli { .. } | Step::RuntimeRelease { .. } => {
                        if first_release {
                            first_release = false;
                            start.wait();
                        }
                    }
                    Step::Link { .. } | Step::RuntimePrune { .. }
                        if ready.load(Ordering::SeqCst) =>
                    {
                        assert!(built.load(Ordering::SeqCst));
                    }
                    Step::RuntimeTool(_) | Step::InstanceImage(_) => {
                        panic!("expected parallel work")
                    }
                    _ => {}
                }
                Ok(false)
            },
            |step| {
                assert!(matches!(step, Step::RuntimeTool(_)));
                if first_tool {
                    first_tool = false;
                    start.wait();
                }
                Ok(true)
            },
            |step| {
                assert!(matches!(step, Step::InstanceImage(_)));
                start.wait();
                assert!(ready.load(Ordering::SeqCst));
                built.store(true, Ordering::SeqCst);
                Ok(true)
            },
        )
        .unwrap();
        assert_eq!(report.len(), steps.len());
        for (row, step) in report.iter().zip(&steps) {
            assert_eq!(row["step"], describe(step));
            assert_eq!(
                row["changed"],
                matches!(step, Step::RuntimeTool(_) | Step::InstanceImage(_))
            );
        }
        assert_eq!(digest, check::plan_digest(&plan()));
    }

    #[test]
    fn failures_join_all_workers_and_keep_the_first_plan_phase_and_code() {
        let steps = plan();
        let finished = AtomicBool::new(false);
        for fail_tool in [true, false] {
            finished.store(false, Ordering::SeqCst);
            let failure = schedule(
                &steps,
                |_| true,
                |_| true,
                |step| {
                    assert!(!matches!(step, Step::RuntimePrune { .. }));
                    Ok(false)
                },
                |_| {
                    if fail_tool {
                        Err(ActionError::coded("tool.failed", "failed"))
                    } else {
                        Ok(false)
                    }
                },
                |_| {
                    finished.store(true, Ordering::SeqCst);
                    Err(ActionError::coded("image.failed", "failed"))
                },
            )
            .unwrap_err();
            assert!(finished.load(Ordering::SeqCst));
            let expected = if fail_tool {
                steps
                    .iter()
                    .find(|step| matches!(step, Step::RuntimeTool(_)))
                    .unwrap()
            } else {
                steps.last().unwrap()
            };
            assert_eq!(failure.phase(), Some(describe(expected).as_str()));
            assert_eq!(
                failure.code(),
                if fail_tool {
                    "tool.failed"
                } else {
                    "image.failed"
                }
            );
        }
    }

    #[test]
    fn live_runtimes_existing_projects_and_cache_collisions_keep_installs_serial() {
        let mut steps = plan();
        for (empty, new) in [(false, true), (true, false), (true, true)] {
            if empty && new {
                let dest = steps
                    .iter()
                    .find_map(|s| match s {
                        Step::RuntimeTool(tool) => Some(tool.input().1.dest.clone()),
                        _ => None,
                    })
                    .unwrap();
                for step in &mut steps {
                    if let Step::RuntimeAgentCli { archive, .. } = step {
                        archive.dest.clone_from(&dest);
                    }
                }
            }
            let mut pruned = false;
            let report = schedule(
                &steps,
                |_| empty,
                |_| new,
                |step| {
                    if matches!(step, Step::RuntimePrune { .. }) {
                        pruned = true;
                    }
                    if matches!(step, Step::InstanceHost(_)) {
                        assert!(pruned);
                    }
                    Ok(false)
                },
                |_| panic!("concurrent tool"),
                |_| panic!("concurrent image"),
            )
            .unwrap();
            assert_eq!(report.len(), steps.len());
            assert!(report.iter().all(|row| row["changed"] == false));
        }
    }
}
