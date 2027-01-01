use std::fs;
use std::os::unix::fs::PermissionsExt as _;

use orbit_docker::ContainerRun;
use serde_json::json;

use super::*;
use crate::executor::roles::{instances, runtime::Flavor, tests::settings};

const NOW: i64 = 1_798_600_000;

fn at(seconds: i64) -> DateTime<Utc> {
    DateTime::from_timestamp(NOW + seconds, 0).unwrap()
}

/// What systemd says of a unit: its states, restarts, and how its main process ended (`ExecMainCode`, `ExecMainStatus`).
fn unit(id: u64, (active, sub): (&str, &str), restarts: u64, (code, status): (u8, u8)) -> String {
    format!(
        "\nId=orbit-process-{id}-web.service\nLoadState=loaded\nActiveState={active}\nSubState={sub}\nStateChangeTimestamp=@{}\n\
         ActiveEnterTimestamp=@{}\nNRestarts={restarts}\nExecMainCode={code}\nExecMainStatus={status}\n",
        NOW + 5,
        NOW + 2,
    )
}

fn observed(process: u64, state: State, restarts: u64) -> Observed {
    Observed {
        process,
        instance: None,
        state,
        since: None,
        restarts,
        exit_code: None,
        cpu_millis: None,
        memory_bytes: None,
    }
}

fn saw(seconds: i64, life: &str, seen: &[Observed]) -> Look {
    let seen = seen.iter().map(|one| {
        let life = life.to_owned();
        let observed = one.clone();
        (one.key(), Seen { observed, life })
    });
    Look {
        at: at(seconds),
        seen: seen.collect(),
    }
}

#[test]
fn a_unit_runs_crashed_restarts_in_a_loop_or_was_stopped_by_orbit() {
    let text = [
        "Enabled=orbit-process-1-web.service\nEnabled=orbit-process-2-web.service\nEnabled=orbit-process-3-web.service\n\
         Enabled=orbit-process-5-web.service\nEnabled=orbit-process-6-web.service\nEnabled=orbit-process-7-web.service\n",
        &unit(1, ("active", "running"), 2, (0, 0)),
        &unit(2, ("failed", "failed"), 0, (2, 9)),
        &unit(3, ("activating", "auto-restart"), 41, (1, 3)),
        // Orbit stopped it, and it ended with an error.
        &unit(4, ("failed", "failed"), 0, (1, 1)),
        &unit(5, ("activating", "start"), 0, (0, 0)),
        // `process:restart` waits for its end.
        &unit(6, ("deactivating", "stop-sigterm"), 0, (0, 0)),
        &unit(7, ("inactive", "dead"), 0, (1, 0)),
        &unit(8, ("maintenance", "x"), 0, (0, 0)),
        // No Process of this Orbit, one that is not there, and what is no answer.
        "\nId=other-process-9-web.service\nLoadState=loaded\nActiveState=active\nNRestarts=0\n",
        "\nId=orbit-process-10-web.service\nLoadState=not-found\nActiveState=inactive\nNRestarts=0\n",
        "\nId=orbit-process-11-web.service\nLoadState=loaded\nActiveState=active\nNRestarts=x\n",
        "\n\n\n=\n",
    ]
    .concat();
    let read: Vec<_> = units::read("orbit", Some(7), "boot", &text)
        .map(|seen| {
            let one = seen.observed;
            assert_eq!((one.instance, seen.life.as_str()), (Some(7), "boot"));
            let since = one.since.unwrap().timestamp() - NOW;
            (one.process, one.state, since, one.restarts, one.exit_code)
        })
        .collect();
    assert_eq!(
        read,
        [
            (1, State::Running, 2, 2, None),
            (2, State::Failed, 5, 0, Some(137)),
            (3, State::Restarting, 5, 41, Some(3)),
            (4, State::Stopped, 5, 0, Some(1)),
            (5, State::Starting, 5, 0, None),
            (6, State::Restarting, 5, 0, None),
            (7, State::Stopped, 5, 0, Some(0)),
        ]
    );
    assert_eq!(units::read("orbit", None, "boot", "").count(), 0);
}

#[test]
fn a_container_runs_crashed_restarts_or_is_changed_by_orbit() {
    let run = |status: &str, exit_code: i64| ContainerRun {
        id: "c0".into(),
        name: "orbit-process-12-cache".into(),
        status: status.into(),
        started_at: "2026-12-31T10:00:00.5Z".into(),
        finished_at: "2026-12-31T11:00:00Z".into(),
        exit_code,
        restarts: 3,
    };
    let of = |run: &ContainerRun, changing: &[u64]| {
        let seen = container("orbit", run, changing)?;
        assert_eq!((seen.life.as_str(), seen.observed.restarts), ("c0", 3));
        let since = seen.observed.since.map(|at| at.format("%H").to_string());
        Some((seen.observed.state, since, seen.observed.exit_code))
    };
    let (began, ended) = (Some("10".to_owned()), Some("11".to_owned()));
    for (status, code, changing, expected) in [
        ("running", 0, &[][..], (State::Running, began, None)),
        ("exited", 1, &[], (State::Failed, ended.clone(), Some(1))),
        ("exited", 0, &[], (State::Stopped, ended.clone(), Some(0))),
        // Between the two halves of `process:restart`.
        (
            "exited",
            137,
            &[12],
            (State::Stopped, ended.clone(), Some(137)),
        ),
        ("restarting", 1, &[], (State::Restarting, ended, Some(1))),
    ] {
        assert_eq!(of(&run(status, code), changing), Some(expected), "{status}");
    }
    assert_eq!(of(&run("paused", 0), &[]), None);
    let never = ContainerRun {
        finished_at: "0001-01-01T00:00:00Z".into(),
        ..run("created", 0)
    };
    assert_eq!(of(&never, &[]), Some((State::Stopped, None, None)));
    // A container that an update parked beside its successor is not the Process.
    let parked = ContainerRun {
        name: "orbit-process-12-cache.previous".into(),
        ..run("exited", 1)
    };
    assert_eq!(of(&parked, &[]), None);
}

/// systemd (PID 1) listens for a stopped daemon, and a connection would start it with its containers.
#[test]
fn a_look_never_connects_to_the_socket_of_a_stopped_docker() {
    let proc = tempfile::tempdir().unwrap();
    let hold = |pid: &str| {
        let fd = proc.path().join(pid).join("fd");
        fs::create_dir_all(&fd).unwrap();
        std::os::unix::fs::symlink("socket:[70]", fd.join("3")).unwrap();
    };
    fs::create_dir(proc.path().join("net")).unwrap();
    let listening = "Num RefCount Protocol Flags Type St Inode Path\n\
                     0: 00000002 00000000 00010000 0001 01 70 /run/docker.sock\n";
    fs::write(proc.path().join("net/unix"), listening).unwrap();
    let ask = |found: Option<ContainerRun>| {
        let serves = || firewall::docker_serves(proc.path(), Instant::now() + PLACE);
        ask_docker(serves, || {
            Ok(vec![found.expect("a connection would start Docker")])
        })
    };
    hold("1");
    assert_eq!(ask(None), Ok(Vec::new()));
    // The daemon that systemd started holds the same socket.
    hold("60");
    assert_eq!(ask(Some(ContainerRun::default())).unwrap().len(), 1);
}

/// Nothing is enabled where Orbit stopped the only Process, or all of them.
#[test]
fn a_place_where_every_process_is_stopped_keeps_them_all() {
    // The script's own first part is an empty line then, which each of these begins with.
    let unit = |id| unit(id, ("inactive", "dead"), 0, (1, 0));
    let text = unit(1) + &unit(2);
    let look = |text: &str, seconds: i64| {
        let mut seen = BTreeMap::new();
        add(&mut seen, units::read("orbit", None, "boot", text));
        Look {
            at: at(seconds),
            seen,
        }
    };
    let mut ledger = Ledger::default();
    for (seconds, restarts) in [(0, 0), (200, 3)] {
        let before = saw(seconds, "boot", &[observed(1, State::Running, restarts)]);
        ledger.count(&before, NOW + seconds);
    }
    let stopped = look(&text, 260);
    ledger.count(&stopped, NOW + 260);
    let report = Told::new().report(&stopped);
    let states = report.changed.iter().map(|one| (one.process, one.state));
    assert_eq!(
        states.collect::<Vec<_>>(),
        [(1, State::Stopped), (2, State::Stopped)]
    );
    let shown = ledger.render(&stopped, NOW + 260);
    assert!(
        shown.contains("orbit_process_up{process=\"1\"} 0\n"),
        "{shown}"
    );
    assert!(
        shown.contains("orbit_process_restarts_total{process=\"1\"} 3\n"),
        "{shown}"
    );
    let removed = look(&unit(2), 320);
    assert!(!ledger.render(&removed, NOW + 320).contains("process=\"1\""));
}

#[test]
fn an_order_marks_the_process_it_changes_while_it_runs() {
    let held = processes::Change::of("process.restart", &json!({"process_id": 900_001}));
    assert!(processes::changing().contains(&900_001));
    drop(held);
    assert!(!processes::changing().contains(&900_001));
    assert!(processes::Change::of("process.install", &json!({})).is_none());
    assert!(processes::Change::of("tool.update", &json!({"process_id": 1})).is_none());
}

/// The look asks only the guests that this finds, so one that sleeps is never touched.
#[test]
fn an_instance_that_sleeps_is_left_alone() {
    let s = settings("orbit");
    let cgroups = tempfile::tempdir().unwrap();
    let (dev, prod) = (
        instances::project(&s, Flavor::Development),
        instances::project(&s, Flavor::Production),
    );
    for (name, freeze, events) in [
        (format!("lxc.payload.{dev}_instance-1"), "0", "frozen 0"),
        (format!("lxc.payload.{dev}_instance-2"), "1", "frozen 1"),
        // Frozen with a group above it.
        (format!("lxc.payload.{dev}_instance-3"), "0", "frozen 1"),
        (
            format!("lxc.payload.{prod}_instance-4-abcdef012345"),
            "0",
            "frozen 0",
        ),
        (
            format!("lxc.payload.{prod}_prepare-instance-5"),
            "0",
            "frozen 0",
        ),
        ("lxc.payload.someone_else".into(), "0", "frozen 0"),
        ("system.slice".into(), "0", "frozen 0"),
    ] {
        let group = cgroups.path().join(name);
        fs::create_dir(&group).unwrap();
        fs::write(group.join("cgroup.freeze"), format!("{freeze}\n")).unwrap();
        fs::write(
            group.join("cgroup.events"),
            format!("populated 1\n{events}\n"),
        )
        .unwrap();
    }
    let mut found = awake(&s, cgroups.path(), "boot");
    found.sort_by_key(|guest| guest.caller.instance_id);
    let ids: Vec<_> = found.iter().map(|guest| guest.caller.instance_id).collect();
    assert_eq!(ids, [1, 4]);
    assert_eq!(found[0].caller.container, "instance-1");
    assert!(found[0].life.starts_with("boot/") && found[0].life != found[1].life);
    assert!(awake(&s, &cgroups.path().join("none"), "boot").is_empty());
}

#[test]
fn the_release_that_is_up_counts_while_two_hold_the_process() {
    let of = |state, life: &str| Seen {
        observed: observed(1, state, 0),
        life: life.into(),
    };
    for order in [["old", "new"], ["new", "old"]] {
        let mut seen = BTreeMap::new();
        for life in order {
            let state = if life == "new" {
                State::Running
            } else {
                State::Stopped
            };
            add(&mut seen, [of(state, life)]);
        }
        assert_eq!(seen[&(None, 1)].life, "new");
    }
}

#[test]
fn a_report_has_what_changed_and_everything_when_the_hub_does_not_follow() {
    let mut told = Told::new();
    let (one, two) = (
        observed(1, State::Running, 0),
        observed(2, State::Running, 0),
    );
    let first = saw(0, "boot", &[one.clone(), two.clone()]);
    let report = told.report(&first);
    assert_eq!((report.after, report.changed.len()), (None, 2));
    told.answered(&first, true);

    let crashed = observed(2, State::Failed, 0);
    let second = saw(60, "boot", &[one.clone(), crashed.clone()]);
    let report = told.report(&second);
    assert_eq!((report.seq, report.after), (2, Some(1)));
    assert_eq!(report.changed, std::slice::from_ref(&crashed));
    // Its answer got lost: the next report still continues the one that the Hub took for sure.
    let third = saw(120, "boot", &[crashed]);
    let report = told.report(&third);
    assert_eq!((report.seq, report.after), (3, Some(1)));
    assert_eq!((report.changed.len(), report.gone), (1, vec![(None, 1)]));
    told.answered(&third, false);
    let report = told.report(&third);
    assert_eq!((report.after, report.changed.len()), (None, 1));
    told.answered(&third, true);
    let quiet = told.report(&saw(180, "boot", &[observed(2, State::Failed, 0)]));
    assert!(quiet.changed.is_empty() && quiet.gone.is_empty());
}

/// A connection that came back gets everything at once, and so does a Hub that started anew and holds nothing.
#[tokio::test]
async fn the_hub_gets_everything_after_a_reconnect_or_its_own_restart() {
    let mut line = crate::test_bus::Line::start().await;
    let (got, reports) = tokio::sync::mpsc::unbounded_channel();
    let first = std::sync::atomic::AtomicBool::new(true);
    let answer = move |report: &[u8]| {
        let report: Report = serde_json::from_slice(report).unwrap();
        got.send((report.after, report.changed.len())).unwrap();
        // This Hub wants the first one again.
        let ok = !first.swap(false, Ordering::Relaxed);
        Ok(serde_json::to_vec(&Reply { ok }).unwrap())
    };
    line.answer(ask::PROCESS_STATES, answer).await;
    let mut reports = reports;
    let mut next = async || {
        let report = tokio::time::timeout(Duration::from_secs(10), reports.recv()).await;
        report.expect("a report").unwrap()
    };
    let dir = tempfile::tempdir().unwrap();
    let files = Files {
        ledger: dir.path().join("process-restarts.json"),
        shown: dir.path().join("orbit-processes.prom"),
    };
    let shown = files.shown.clone();
    let (connection, connected) = watch::channel((1, true));
    let look = || saw(0, "boot", &[observed(1, State::Running, 0)]);
    let run = tokio::spawn(run_with(line.uplink(), files, connected, look));
    assert_eq!(next().await, (None, 1));
    assert_eq!(next().await, (None, 1));
    assert!(shown.exists());
    connection.send((1, false)).unwrap();
    connection.send((2, true)).unwrap();
    assert_eq!(next().await, (None, 1), "without waiting for the next look");
    run.abort();
}

/// The agent moves from NATS to the bus while it runs. The Hub gets everything there at once, and NATS may go: nothing of this needs
/// it any more.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires ORBIT_TEST_NATS_SERVER"]
async fn live_nats_the_hub_gets_everything_over_the_bus_once_the_agent_is_there() {
    use crate::test_bus::{Line as Bus, NODE};
    use futures::StreamExt as _;
    use orbit_agent::transport::{Line, Way};

    let nats = crate::test_nats::Nats::start().await;
    let hub = async_nats::connect(&nats.url).await.unwrap();
    let subject = orbit_proto::process_states::subject("orbit", NODE);
    let mut asks = hub.subscribe(subject).await.unwrap();
    hub.flush().await.unwrap();
    let (got, mut reports) = tokio::sync::mpsc::unbounded_channel();
    let (over_nats, over_bus) = (got.clone(), got);
    let took = |report: &[u8]| -> Report { serde_json::from_slice(report).unwrap() };
    tokio::spawn(async move {
        while let Some(request) = asks.next().await {
            over_nats.send(("nats", took(&request.payload))).unwrap();
            let reply = serde_json::to_vec(&Reply { ok: true }).unwrap();
            hub.publish(request.reply.unwrap(), reply.into())
                .await
                .unwrap();
        }
    });
    let mut bus = Bus::start().await;
    let answer = move |report: &[u8]| {
        over_bus.send(("bus", took(report))).unwrap();
        Ok(serde_json::to_vec(&Reply { ok: true }).unwrap())
    };
    bus.answer(ask::PROCESS_STATES, answer).await;
    let mut next = async || {
        let report = tokio::time::timeout(Duration::from_secs(10), reports.recv()).await;
        let (over, report) = report.expect("a report").unwrap();
        (over, report.after, report.changed.len())
    };

    let client = async_nats::connect(&nats.url).await.unwrap();
    let (_connection, connected) = watch::channel((1, true));
    let uplink = Uplink::over_nats(client.clone(), "orbit", NODE);
    let line = Line::new(Way::nats(uplink, connected));
    let dir = tempfile::tempdir().unwrap();
    let files = Files {
        ledger: dir.path().join("process-restarts.json"),
        shown: dir.path().join("orbit-processes.prom"),
    };
    let look = || saw(0, "boot", &[observed(1, State::Running, 0)]);
    let run = tokio::spawn(run_with(line.uplink(), files, line.reach(), look));
    assert_eq!(next().await, ("nats", None, 1));

    line.go(Way::bus(&bus.node, NODE, |_| {}));
    client.drain().await.unwrap();
    drop(nats);
    assert_eq!(
        next().await,
        ("bus", None, 1),
        "without waiting for the next look"
    );
    bus.cut().await;
    bus.mend().await;
    assert_eq!(
        next().await,
        ("bus", None, 1),
        "its connection is the bus's now"
    );
    assert!(!run.is_finished());
    run.abort();
}

#[test]
fn restarts_by_themselves_add_up_over_starts_by_orbit_a_reboot_and_a_new_agent() {
    let dir = tempfile::tempdir().unwrap();
    let files = Files {
        ledger: dir.path().join("process-restarts.json"),
        shown: dir.path().join("orbit-processes.prom"),
    };
    let record = |seconds: i64, life: &str, seen: &[Observed]| {
        // Each time as an agent that just started.
        let mut ledger = Ledger::stored(&files.ledger);
        let look = saw(seconds, life, seen);
        files.record(&mut ledger, &look).unwrap();
        fs::read_to_string(&files.shown).unwrap_or_default()
    };
    let shows = |text: &str, process: u64, up: u8, restarts: u64| {
        let line = format!("orbit_process_up{{process=\"{process}\"}} {up}\n");
        assert!(text.contains(&line), "{text}");
        let line = format!("orbit_process_restarts_total{{process=\"{process}\"}} {restarts}\n");
        assert!(text.contains(&line), "{text}");
    };
    let (up, down) = (State::Running, State::Failed);
    // Nobody knows when the seven before the first look were.
    let text = record(0, "a", &[observed(1, up, 7), observed(2, up, 0)]);
    assert_eq!(text.matches("# TYPE").count(), 2);
    shows(&text, 1, 1, 0);
    let text = record(
        180,
        "a",
        &[observed(1, State::Restarting, 9), observed(2, down, 0)],
    );
    shows(&text, 1, 0, 2);
    shows(&text, 2, 0, 0);
    // `process:restart` begins the count of systemd anew.
    shows(&record(240, "a", &[observed(1, up, 0)]), 1, 1, 2);
    shows(&record(300, "a", &[observed(1, up, 1)]), 1, 1, 3);
    // Another boot, where it crashed twice before the first look.
    let text = record(360, "b", &[observed(1, up, 2)]);
    shows(&text, 1, 1, 5);
    assert!(!text.contains("process=\"2\""), "a removed Process is gone");
    // A new Process begins at zero, so that Prometheus sees its first restarts.
    shows(&record(420, "b", &[observed(3, up, 4)]), 3, 1, 0);
    let text = record(600, "b", &[observed(1, up, 2), observed(3, up, 4)]);
    shows(&text, 3, 1, 4);
    // Back after its Instance slept.
    shows(&text, 1, 1, 5);
    let mode = fs::metadata(&files.shown).unwrap().permissions().mode();
    assert_eq!(mode & 0o777, 0o644, "the exporter reads it");

    assert_eq!(record(660, "b", &[]), "");
    assert!(!files.shown.exists());
    shows(&record(720, "b", &[observed(1, up, 3)]), 1, 1, 6);
    // Without an exporter it counts on and shows nothing.
    let hidden = Files {
        shown: dir.path().join("none/orbit-processes.prom"),
        ..files.clone()
    };
    let mut ledger = Ledger::stored(&files.ledger);
    let look = saw(780, "b", &[observed(1, up, 4)]);
    hidden.record(&mut ledger, &look).unwrap();
    assert!(!dir.path().join("none").exists());
    shows(&record(840, "b", &[observed(1, up, 4)]), 1, 1, 7);
}

/// What a Process uses is read from its own cgroup, wherever that is. Without one, or a look before, nothing says zero.
#[test]
fn a_process_uses_what_its_own_cgroup_says() {
    let root = tempfile::tempdir().unwrap();
    let group = |path: &str, usec: u64, memory: u64| {
        let path = root.path().join(path);
        fs::create_dir_all(&path).unwrap();
        let cpu = format!("usage_usec {usec}\nuser_usec 1\n");
        fs::write(path.join("cpu.stat"), cpu).unwrap();
        fs::write(path.join("memory.current"), format!("{memory}\n")).unwrap();
        fs::write(path.join("memory.stat"), "anon 5\ninactive_file 1000\n").unwrap();
    };
    let guest = |release: &str, life: &str| Guest {
        caller: runs::caller(&settings("orbit"), release).unwrap(),
        life: life.into(),
        group: root.path().join(release),
    };
    let production = instances::project(&settings("orbit"), Flavor::Production);
    let release = |hash: &str| format!("lxc.payload.{production}_instance-7-{hash}");
    let (old, new) = (release("aaaaaaaaaaaa"), release("bbbbbbbbbbbb"));
    let guests = [guest(&old, "boot/1"), guest(&new, "boot/2")];
    let unit = |id: u64| format!("system.slice/orbit-process-{id}-web.service");
    let (scope, plain) = ("system.slice/docker-c3.scope", "docker/d4");
    let write = |usec: u64| {
        group(&unit(1), usec, 5000);
        // Both releases have it while a deploy changes over. The new one is up.
        group(&format!("{old}/{}", unit(2)), 9 * usec, 90_000);
        group(&format!("{new}/{}", unit(2)), 2 * usec, 7000);
        group(scope, usec / 2, 3000);
        group(plain, 0, 1000);
    };
    let seen = |process, instance, life: &str| {
        let observed = Observed {
            instance,
            ..observed(process, State::Running, 0)
        };
        let life = life.to_owned();
        (observed.key(), Seen { observed, life })
    };
    let now = Instant::now();
    let mut usage = Usage::default();
    let mut look = |seconds: u64| {
        let mut look = saw(0, "", &[]);
        look.seen.extend([
            seen(1, None, "boot"),
            seen(2, Some(7), "boot/2"),
            seen(3, None, "c3"),
            seen(4, None, "d4"),
            // It does not run, and so has no group.
            seen(5, None, "boot"),
        ]);
        let now = now + Duration::from_secs(seconds);
        usage.add(root.path(), "orbit", &guests, &mut look, now);
        let used = look.seen.into_values().map(|one| one.observed);
        let mut used: Vec<_> = used
            .map(|one| (one.process, one.cpu_millis, one.memory_bytes))
            .collect();
        used.sort_unstable();
        used
    };
    write(1_000_000);
    let memory = [Some(4000), Some(6000), Some(2000), Some(0), None];
    let expect = |cpu: [Option<u64>; 5]| -> Vec<_> {
        let all = (1..).zip(cpu).zip(memory);
        all.map(|((id, cpu), memory)| (id, cpu, memory)).collect()
    };
    assert_eq!(look(0), expect([None; 5]));
    write(31_000_000);
    let second = look(60);
    assert_eq!(
        second,
        expect([Some(500), Some(1000), Some(250), Some(0), None])
    );
    // systemd made the group of a new run anew.
    fs::rename(root.path().join(unit(1)), root.path().join("ended")).unwrap();
    write(91_000_000);
    assert_eq!(
        look(120),
        expect([None, Some(2000), Some(500), Some(0), None])
    );
}

/// Two series with the same labels make the exporter refuse the whole file.
#[test]
fn an_instance_cannot_speak_for_a_process_that_is_not_its_own() {
    let mut ledger = Ledger::default();
    let own = observed(1, State::Running, 0);
    let foreign = Observed {
        instance: Some(7),
        ..observed(1, State::Failed, 99)
    };
    ledger.count(&saw(0, "a", std::slice::from_ref(&own)), NOW);
    let both = saw(200, "a", &[foreign, own]);
    ledger.count(&both, NOW + 200);
    assert_eq!(
        ledger.render(&both, NOW + 200),
        "# TYPE orbit_process_up gauge\norbit_process_up{process=\"1\"} 1\n\
         # TYPE orbit_process_restarts_total counter\norbit_process_restarts_total{process=\"1\"} 0\n"
    );
}

/// Against the systemd of this machine, as root: `ORBIT_TEST_PROCESS_LOOK=<units>`. Prints what the look costs, and what it
/// sees of Docker Processes `orbit-looktest-process-<id>-<name>` beside them.
#[test]
#[ignore = "makes units on this machine"]
fn a_look_at_the_units_of_this_machine() {
    let Some(count) = std::env::var("ORBIT_TEST_PROCESS_LOOK").ok() else {
        return;
    };
    let count: u64 = count.parse().unwrap();
    let s = settings("orbit-looktest");
    let name = |id: u64| format!("orbit-looktest-process-{id}-web.service");
    let path = |id: u64| Path::new(processes::UNITS).join(name(id));
    let systemctl = |args: &[&str]| {
        let done = std::process::Command::new("systemctl").args(args).status();
        done.unwrap().success()
    };
    let (crashed, loops, stopped, killed) = (1, 2, 3, 4);
    for id in 1..=count {
        let (command, restart) = match id {
            1 => ("/bin/sh -c 'exit 3'", "no"),
            2 => ("/bin/sh -c 'exit 4'", "always"),
            3 => (
                "/bin/sh -c 'trap \"exit 5\" TERM; while :; do sleep 0.1; done'",
                "always",
            ),
            _ => ("/bin/sleep infinity", "always"),
        };
        let unit = format!(
            "[Service]\nExecStart={command}\nRestart={restart}\nRestartSec=2\n[Install]\nWantedBy=multi-user.target\n"
        );
        fs::write(path(id), unit).unwrap();
    }
    let all: Vec<String> = (1..=count).map(name).collect();
    let all: Vec<&str> = all.iter().map(String::as_str).collect();
    systemctl(&["daemon-reload"]);
    systemctl(&[&["enable", "--now"][..], &all].concat());
    std::thread::sleep(Duration::from_secs(1));
    systemctl(&["kill", "--signal=KILL", &name(killed)]);
    systemctl(&["disable", "--now", &name(stopped)]);
    std::thread::sleep(Duration::from_secs(4));

    let spent = || {
        // SAFETY: getrusage fills the zeroed struct that it gets.
        let used = unsafe {
            let mut used: libc::rusage = std::mem::zeroed();
            libc::getrusage(libc::RUSAGE_CHILDREN, &raw mut used);
            used
        };
        let micros = |time: libc::timeval| time.tv_sec * 1_000_000 + time.tv_usec;
        micros(used.ru_utime) + micros(used.ru_stime)
    };
    let (began, used) = (Instant::now(), spent());
    let mut usage = Usage::default();
    let found = look(&s, &mut usage);
    let (took, used) = (began.elapsed(), spent() - used);
    systemctl(&[&["disable", "--now"][..], &all].concat());
    let none_enabled = look(&s, &mut usage);
    for id in 1..=count {
        fs::remove_file(path(id)).unwrap();
    }
    systemctl(&["daemon-reload"]);
    systemctl(&["reset-failed"]);

    println!("one look at {count} units: {took:?}, {used} us of processor time in children");
    for (_, seen) in found.seen.iter().filter(|((_, id), _)| *id > count) {
        println!("{:?}", seen.observed);
    }
    let one = |id: u64| {
        let seen = &found.seen[&(None, id)].observed;
        (seen.state, seen.exit_code)
    };
    assert!((1..=count).all(|id| found.seen.contains_key(&(None, id))));
    assert_eq!(one(crashed), (State::Failed, Some(3)));
    assert!(found.seen[&(None, loops)].observed.restarts >= 1);
    assert_ne!(one(loops).0, State::Failed);
    assert_eq!(one(stopped), (State::Stopped, Some(5)));
    let back = &found.seen[&(None, killed)].observed;
    assert_eq!((back.state, back.restarts), (State::Running, 1));
    assert!(back.since.is_some());
    let stopped = |id: u64| none_enabled.seen[&(None, id)].observed.state == State::Stopped;
    assert!((1..=count).all(stopped));
}

/// The connection goes while the Hub has yet to answer. The agent waits for no answer that cannot come: what it saw goes over the
/// next connection at once, all of it, as nobody knows whether the Hub took the first one.
#[tokio::test(flavor = "multi_thread")]
async fn an_answer_lost_with_its_connection_holds_up_no_report_over_the_next_one() {
    use orbit_bus_proto::{Refusal, fleet};

    let line = crate::test_bus::Line::start().await;
    let (got, mut reports) = tokio::sync::mpsc::unbounded_channel();
    let silent = std::sync::atomic::AtomicBool::new(true);
    let subject = fleet::to_hub(ask::PROCESS_STATES, crate::test_bus::NODE);
    let _answers = line
        .hub
        .serve_calls(&subject, move |request| {
            let report: Report = serde_json::from_slice(&request.payload).unwrap();
            got.send((report.seq, report.after, report.changed.len()))
                .unwrap();
            let first = silent.swap(false, Ordering::Relaxed);
            async move {
                if first {
                    std::future::pending::<()>().await;
                }
                let reply = serde_json::to_vec(&Reply { ok: true }).unwrap();
                Ok::<_, Refusal>(reply.into())
            }
        })
        .await
        .unwrap();
    let dir = tempfile::tempdir().unwrap();
    let files = Files {
        ledger: dir.path().join("process-restarts.json"),
        shown: dir.path().join("orbit-processes.prom"),
    };
    let (connection, connected) = watch::channel((1, true));
    let look = || saw(0, "boot", &[observed(1, State::Running, 0)]);
    let run = tokio::spawn(run_with(line.uplink(), files, connected, look));
    // Less than the agent would wait for an answer.
    let mut next = async || {
        let report = tokio::time::timeout(REPLY / 2, reports.recv()).await;
        report
            .expect("a report before the lost answer times out")
            .unwrap()
    };
    assert_eq!(next().await, (1, None, 1));
    connection.send((2, false)).unwrap();
    connection.send((3, true)).unwrap();
    assert_eq!(next().await, (2, None, 1));
    // Gone and not back yet: nothing goes out, and the next connection gets everything again.
    connection.send((4, false)).unwrap();
    connection.send((5, true)).unwrap();
    assert_eq!(next().await, (3, None, 1));
    run.abort();
}

/// The Hub is there and does not take the report yet, as while it starts. The same look goes out again soon, not a minute later with
/// the next one.
#[tokio::test(flavor = "multi_thread")]
async fn a_report_that_the_hub_did_not_take_goes_out_again_before_the_next_look() {
    use std::sync::atomic::AtomicUsize;

    let mut line = crate::test_bus::Line::start().await;
    let (got, mut reports) = tokio::sync::mpsc::unbounded_channel();
    let refuses = AtomicUsize::new(2);
    let answer = move |report: &[u8]| {
        let report: Report = serde_json::from_slice(report).unwrap();
        got.send((report.after, report.changed.len())).unwrap();
        let refused = refuses.try_update(Ordering::SeqCst, Ordering::SeqCst, |left| {
            left.checked_sub(1)
        });
        match refused {
            Ok(_) => Err(orbit_bus_proto::Refusal::new("hub.not_ready", "synthetic")),
            Err(_) => Ok(serde_json::to_vec(&Reply { ok: true }).unwrap()),
        }
    };
    line.answer(ask::PROCESS_STATES, answer).await;
    let dir = tempfile::tempdir().unwrap();
    let files = Files {
        ledger: dir.path().join("process-restarts.json"),
        shown: dir.path().join("orbit-processes.prom"),
    };
    let looks = std::sync::Arc::new(AtomicUsize::new(0));
    let looked = std::sync::Arc::clone(&looks);
    let look = move || {
        looked.fetch_add(1, Ordering::SeqCst);
        saw(0, "boot", &[observed(1, State::Running, 0)])
    };
    let run = tokio::spawn(run_with(line.uplink(), files, line.reach(), look));
    for _ in 0..3 {
        let report = tokio::time::timeout(Duration::from_secs(10), reports.recv()).await;
        assert_eq!(report.expect("the report again"), Some((None, 1)));
    }
    // It was taken, so nothing more goes out until the next look.
    let more = tokio::time::timeout(Duration::from_secs(5), reports.recv()).await;
    assert!(more.is_err(), "{more:?}");
    assert_eq!(looks.load(Ordering::SeqCst), 1);
    run.abort();
}
