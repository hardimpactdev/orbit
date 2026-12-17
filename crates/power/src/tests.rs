use super::*;
use std::io::{BufRead as _, BufReader};
use std::os::unix::net::UnixListener;
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicUsize, Ordering},
};

/// An Instance project other than the fixture's, so a request that drops the project is seen.
const OTHER_PROJECT: &str = "orbit-instances-dev";
const OTHER_UUID: &str = "1c351747-ca8e-4e78-b477-fdea3771dfbf";

struct Fake {
    instance: Mutex<Instance>,
    root: PathBuf,
    actions: Mutex<Vec<String>>,
}
impl Api for Fake {
    fn instance(&self, _: &str) -> io::Result<Option<Instance>> {
        Ok(Some(self.instance.lock().expect("instance").clone()))
    }
    fn change(&self, _: &Instance, action: &str) -> io::Result<()> {
        self.actions
            .lock()
            .expect("actions")
            .push(action.to_owned());
        let frozen = action == "freeze";
        fs::write(
            self.root.join("cgroup.freeze"),
            if frozen { "1" } else { "0" },
        )?;
        fs::write(
            self.root.join("cgroup.events"),
            if frozen { "frozen 1" } else { "frozen 0" },
        )?;
        self.instance.lock().expect("instance").status = match action {
            "freeze" => "frozen",
            "stop" => "stopped",
            _ => "running",
        }
        .to_owned();
        Ok(())
    }
}
static POOL: std::sync::OnceLock<pool::Pool> = std::sync::OnceLock::new();

fn fixture() -> (tempfile::TempDir, Power, Fake) {
    let dir = tempfile::tempdir().expect("tempdir");
    let power = Power {
        state: dir.path().join("state"),
        cgroups: dir.path().join("cgroups"),
        proc: dir.path().join("proc"),
        incus: Incus {
            socket: dir.path().join("socket"),
            projects: vec!["orbit-instances".to_owned()],
        },
        // One pool for every fixture, as on a Node: a pool per test would exhaust the test host's threads.
        pool: POOL
            .get_or_init(|| pool::Pool::new(pool::MIN_THREADS))
            .clone(),
        restore_bound: Duration::from_secs(2),
        web_port: 0,
        ready_bound: Duration::from_millis(1500),
        readers: std::sync::Mutex::default(),
        reader_bound: Duration::from_secs(10),
        reader: resume::restore,
        targets: std::sync::Mutex::default(),
    };
    let root = power.cgroups.join("lxc.payload.orbit-instances_instance-2");
    fs::create_dir_all(root.join("child")).expect("cgroup");
    fs::create_dir_all(power.proc.join("sys/kernel/random")).expect("boot dir");
    fs::write(power.proc.join("sys/kernel/random/boot_id"), "boot-1").expect("boot");
    for path in [&root, &root.join("child")] {
        for (name, value) in [("cgroup.procs", ""), ("memory.swap.max", "0")] {
            fs::write(path.join(name), value).expect("file");
        }
    }
    for (name, value) in [
        ("cgroup.freeze", "0"),
        ("cgroup.events", "frozen 0"),
        ("memory.current", "1024"),
        ("memory.swap.current", "4096"),
        ("memory.max", "max"),
        ("memory.stat", "anon 0\nfile 0\n"),
        ("memory.reclaim", ""),
    ] {
        fs::write(root.join(name), value).expect("file");
    }
    fs::create_dir_all(power.proc.join("1")).expect("pid");
    let stat = format!("1 (init with spaces) S {} 99", vec!["0"; 18].join(" "));
    fs::write(power.proc.join("1/stat"), stat).expect("stat");
    let api = Fake {
        instance: Mutex::new(Instance {
            project: "orbit-instances".to_owned(),
            name: "instance-2".to_owned(),
            status: "running".to_owned(),
            incarnation: "uuid-1".to_owned(),
            pid: 1,
            address: None,
            pinned_address: None,
        }),
        root,
        actions: Mutex::new(Vec::new()),
    };
    (dir, power, api)
}

#[test]
fn limits_record_includes_every_non_max_value_before_open_and_restores_exactly() {
    let (_dir, power, api) = fixture();
    fs::write(api.root.join("child/memory.swap.max"), "123456").expect("finite limit");
    let identity = power
        .identity(&api.instance.lock().expect("instance"))
        .expect("identity");
    let base = power.state.join("2");
    private_dir(&base).expect("state");
    power.open_limits(&base, &identity).expect("open");
    let record: Limits = load(&base.join("limits.json")).expect("durable record");
    assert_eq!(record.opened.len(), 2);
    assert_eq!(
        read(&api.root.join("child/memory.swap.max")).expect("read"),
        "max"
    );
    power
        .open_limits(&base, &identity)
        .expect("recovery preserves original record");
    power.close_limits(&base, &identity).expect("close");
    assert_eq!(read(&api.root.join("memory.swap.max")).expect("read"), "0");
    assert_eq!(
        read(&api.root.join("child/memory.swap.max")).expect("read"),
        "123456"
    );
}
#[test]
fn atomic_publish_replaces_abandoned_stage_and_keeps_complete_json() {
    let dir = tempfile::tempdir().expect("temp");
    let path = dir.path().join("plan.json");
    fs::write(path.with_extension("tmp"), "incomplete").expect("crash stage");
    publish(&path, &vec![1, 2, 3]).expect("publish");
    assert_eq!(load::<Vec<u32>>(&path).expect("complete"), vec![1, 2, 3]);
    assert!(!path.with_extension("tmp").exists());
    assert_eq!(
        fs::metadata(&path).expect("meta").permissions().mode() & 0o777,
        0o600
    );
}
#[test]
fn frozen_recovery_keeps_the_existing_plan_and_does_not_freeze_twice() {
    let (_dir, power, api) = fixture();
    let first = power.sleep_with(&api, "2", "op1").expect("sleep");
    assert_eq!(first.plan, "ready");
    let path = power.state.join("2/plan.json");
    let before = fs::read(&path).expect("plan");
    let again = power.sleep_with(&api, "2", "op1").expect("recovery");
    assert_eq!(again.sleep, "frozen");
    assert_eq!(fs::read(&path).expect("kept plan"), before);
    assert_eq!(*api.actions.lock().expect("actions"), vec!["freeze"]);
}
#[test]
fn recovery_after_freeze_before_plan_finishes_the_capture() {
    let (_dir, power, api) = fixture();
    let instance = api.instance.lock().expect("instance").clone();
    let identity = power.identity(&instance).expect("identity");
    let base = power.state.join("2");
    private_dir(&base).expect("state");
    power.open_limits(&base, &identity).expect("limits");
    api.change(&instance, "freeze").expect("freeze");
    assert_eq!(
        power.sleep_with(&api, "2", "op1").expect("recovery").plan,
        "ready"
    );
}
#[test]
fn lost_incus_freeze_is_refused_without_changing_limits_or_plan() {
    let (_dir, power, api) = fixture();
    fs::write(api.root.join("cgroup.freeze"), "1").expect("freeze");
    assert_eq!(
        power
            .sleep_with(&api, "2", "op1")
            .expect_err("refuse")
            .to_string(),
        UNMANAGED
    );
    assert_eq!(read(&api.root.join("memory.swap.max")).expect("limit"), "0");
    assert!(api.actions.lock().expect("actions").is_empty());
}
#[test]
fn exactly_32_mib_anonymous_is_allowed_but_more_stops_without_a_plan() {
    for (anon, expected) in [(RESIDUAL_ANON, "frozen"), (RESIDUAL_ANON + 1, "stopped")] {
        let (_dir, power, api) = fixture();
        fs::write(
            api.root.join("memory.stat"),
            format!("anon {anon}\nfile 0\n"),
        )
        .expect("anon");
        let receipt = power.sleep_with(&api, "2", "op1").expect("sleep");
        assert_eq!(receipt.sleep, expected);
        if expected == "stopped" {
            assert!(!power.state.join("2/plan.json").exists());
            assert!(!power.state.join("2/limits.json").exists());
            assert_eq!(
                *api.actions.lock().expect("actions"),
                vec!["freeze", "unfreeze", "stop"]
            );
        }
    }
}
#[test]
fn a_freeze_only_sleep_freezes_what_fits_and_thaws_and_refuses_what_would_stop() {
    let (_dir, power, api) = fixture();
    fs::write(
        api.root.join("memory.stat"),
        format!("anon {RESIDUAL_ANON}\nfile 0\n"),
    )
    .expect("anon");
    let receipt = power.sleep_frozen_with(&api, "2", "op1").expect("sleep");
    assert_eq!(receipt.sleep, "frozen");

    let (_dir, power, api) = fixture();
    fs::write(
        api.root.join("memory.stat"),
        format!("anon {}\nfile 0\n", RESIDUAL_ANON + 1),
    )
    .expect("anon");
    let refused = power
        .sleep_frozen_with(&api, "2", "op1")
        .expect_err("would stop");
    assert_eq!(refused.to_string(), SLEEP_WOULD_STOP);
    // Thawed and never stopped: the container runs with its limits back, and no recovery state is left.
    assert_eq!(
        *api.actions.lock().expect("actions"),
        vec!["freeze", "unfreeze"]
    );
    assert_eq!(api.instance.lock().expect("instance").status, "running");
    assert!(!Power::kernel_frozen(&api.root).expect("frozen"));
    assert_eq!(read(&api.root.join("memory.swap.max")).expect("limit"), "0");
    assert!(!power.state.join("2/limits.json").exists());
    assert!(!power.state.join("2/plan.json").exists());
}
#[test]
fn a_freeze_only_sleep_refuses_a_stopped_container() {
    let (_dir, power, api) = fixture();
    api.instance.lock().expect("instance").status = "stopped".to_owned();
    assert_eq!(
        power
            .sleep_frozen_with(&api, "2", "op1")
            .expect_err("inactive")
            .to_string(),
        "instance.container_inactive"
    );
    assert!(api.actions.lock().expect("actions").is_empty());
}
#[test]
fn discard_is_idempotent_and_does_not_change_live_limits() {
    let (_dir, power, api) = fixture();
    power.sleep_with(&api, "2", "op1").expect("sleep");
    power.discard("2").expect("discard");
    power.discard("2").expect("repeat");
    assert!(!power.state.join("2/plan.json").exists());
    assert!(!power.state.join("2/limits.json").exists());
    assert_eq!(
        read(&api.root.join("memory.swap.max")).expect("limit"),
        "max"
    );
    assert!(power.discard("../2").is_err());
}

#[test]
fn whole_subtree_capture_records_every_process_without_name_selection() {
    let (_dir, power, api) = fixture();
    for (pid, group) in [(1, ""), (2, "child")] {
        let base = power.proc.join(pid.to_string());
        fs::create_dir_all(&base).expect("proc");
        fs::write(
            base.join("stat"),
            format!("{pid} (any process) S {} 99", vec!["0"; 18].join(" ")),
        )
        .expect("stat");
        fs::write(
            base.join("maps"),
            "00000000-00001000 r--p 00000000 00:00 0 arbitrary
",
        )
        .expect("maps");
        fs::write(base.join("pagemap"), (1_u64 << 62).to_le_bytes()).expect("swapped");
        fs::write(api.root.join(group).join("cgroup.procs"), pid.to_string()).expect("cgroup pid");
    }
    let receipt = power.sleep_with(&api, "2", "op1").expect("capture");
    assert_eq!(receipt.processes, 2);
    assert_eq!(receipt.mapping_bytes, 8192);
    let plan: Plan = load(&power.state.join("2/plan.json")).expect("plan");
    assert_eq!(
        plan.processes.iter().map(|p| p.pid).collect::<Vec<_>>(),
        vec![1, 2]
    );
}

#[test]
fn recovery_after_the_swap_full_stop_finishes_successfully() {
    let (_dir, power, api) = fixture();
    api.instance.lock().expect("instance").status = "stopped".to_owned();
    let receipt = power
        .sleep_with(&api, "2", "op1")
        .expect("finish stopped sleep");
    assert_eq!(receipt.sleep, "stopped");
    assert_eq!(receipt.ram_bytes, 0);
}

#[test]
fn swap_pressure_thaws_the_live_release_and_restores_its_limits() {
    let (_dir, power, api) = fixture();
    fs::write(
        api.root.join("memory.stat"),
        format!("anon {}\nfile 0\n", RESIDUAL_ANON + 1),
    )
    .expect("anon");
    let error = power
        .sleep_with(&api, "2-012345abcdef", "op1")
        .expect_err("swap cannot fit a live release");
    assert_eq!(error.to_string(), "instance.container_freeze_failed");
    assert_eq!(*api.actions.lock().unwrap(), ["freeze", "unfreeze"]);
    assert_eq!(read(&api.root.join("memory.swap.max")).unwrap(), "0");
    assert_eq!(api.instance.lock().unwrap().status, "running");
}

#[test]
fn threaded_subgroups_without_a_memory_controller_do_not_block_sleep() {
    let (_dir, power, api) = fixture();
    fs::remove_file(api.root.join("child/memory.swap.max")).expect("threaded controller");
    assert_eq!(
        power.sleep_with(&api, "2", "op1").expect("sleep").sleep,
        "frozen"
    );
    let limits: Limits = load(&power.state.join("2/limits.json")).expect("record");
    assert_eq!(limits.opened.len(), 1);
}

#[test]
fn a_capture_failure_after_freeze_reports_incomplete_sleep() {
    let (_dir, power, api) = fixture();
    fs::remove_file(api.root.join("memory.stat")).expect("remove stats to interrupt capture");

    let error = power
        .sleep_with(&api, "2", "op1")
        .expect_err("incomplete sleep");
    assert_eq!(error.to_string(), "instance.container_sleep_incomplete");
    assert_eq!(api.instance.lock().expect("instance").status, "frozen");
    assert!(power.state.join("2/limits.json").exists());
}

/// Incus answers each change. A freeze reaches the kernel only when `freezes`; a stop leaves the container with the
/// status and incarnation in `stopped`.
struct Unfinished<'a> {
    api: &'a Fake,
    freezes: bool,
    stopped: (&'a str, &'a str),
}
impl Api for Unfinished<'_> {
    fn instance(&self, id: &str) -> io::Result<Option<Instance>> {
        self.api.instance(id)
    }
    fn change(&self, instance: &Instance, action: &str) -> io::Result<()> {
        if action != "freeze" || self.freezes {
            self.api.change(instance, action)?;
        } else {
            self.api
                .actions
                .lock()
                .expect("actions")
                .push(action.to_owned());
        }
        if action == "stop" {
            let mut live = self.api.instance.lock().expect("instance");
            live.status = self.stopped.0.to_owned();
            live.incarnation = self.stopped.1.to_owned();
        }
        Ok(())
    }
}

#[test]
fn a_freeze_that_never_reaches_the_kernel_is_not_an_incomplete_sleep() {
    let (_dir, power, api) = fixture();
    let unfinished = Unfinished {
        api: &api,
        freezes: false,
        stopped: ("stopped", "uuid-1"),
    };
    let error = power
        .sleep_with(&unfinished, "2", "op1")
        .expect_err("freeze failed");
    assert_eq!(error.to_string(), "instance.container_freeze_failed");
    assert_eq!(*api.actions.lock().expect("actions"), vec!["freeze"]);
    assert_eq!(
        read(&api.root.join("cgroup.freeze")).expect("freeze flag"),
        "0"
    );
}

#[test]
fn a_swap_full_stop_that_leaves_the_guest_live_keeps_its_state() {
    for (status, incarnation) in [("running", "uuid-1"), ("stopped", "uuid-2")] {
        let (_dir, power, api) = fixture();
        fs::write(
            api.root.join("memory.stat"),
            format!("anon {}\nfile 0\n", RESIDUAL_ANON + 1),
        )
        .expect("anon");
        let unfinished = Unfinished {
            api: &api,
            freezes: true,
            stopped: (status, incarnation),
        };
        let error = power
            .sleep_with(&unfinished, "2", "op1")
            .expect_err("the stop did not stop this guest");
        assert_eq!(
            error.to_string(),
            "instance.container_freeze_failed",
            "{status} {incarnation}"
        );
        assert_eq!(
            *api.actions.lock().expect("actions"),
            vec!["freeze", "unfreeze", "stop"]
        );
        assert!(!power.state.join("2/receipt.json").exists());
    }
}

#[test]
fn a_refused_incus_freeze_restores_all_original_swap_limits() {
    struct RefuseFreeze<'a>(&'a Fake);
    impl Api for RefuseFreeze<'_> {
        fn instance(&self, id: &str) -> io::Result<Option<Instance>> {
            self.0.instance(id)
        }
        fn change(&self, _: &Instance, _: &str) -> io::Result<()> {
            Err(invalid("freeze refused"))
        }
    }
    let (_dir, power, api) = fixture();
    fs::write(api.root.join("child/memory.swap.max"), "1234").expect("finite limit");
    assert!(power.sleep_with(&RefuseFreeze(&api), "2", "op1").is_err());
    assert_eq!(
        read(&api.root.join("memory.swap.max")).expect("root limit"),
        "0"
    );
    assert_eq!(
        read(&api.root.join("child/memory.swap.max")).expect("child limit"),
        "1234"
    );
    assert!(!power.state.join("2/limits.json").exists());
}

#[test]
fn a_resume_without_the_web_probe_does_not_need_the_app() {
    let (_dir, power, api) = fixture();
    power.sleep_with(&api, "2", "op1").expect("freeze");
    assert!(api.instance.lock().expect("instance").address.is_none());
    power
        .wake_checked(&api, "2", WebProbe::NotConfigured, None)
        .expect("resume without the app");
    assert_eq!(api.instance.lock().expect("instance").status, "running");
    assert_eq!(
        read(&api.root.join("memory.swap.max")).expect("restored swap limit"),
        "0"
    );
}

#[test]
fn signed_discard_cannot_delete_the_state_of_a_frozen_target() {
    let (_dir, power, api) = fixture();
    power.sleep_with(&api, "2", "op1").expect("freeze");
    assert!(power.discard_stopped_with(&api, "2").is_err());
    assert!(power.state.join("2/limits.json").exists());
    api.instance.lock().expect("instance").status = "stopped".to_owned();
    power
        .discard_stopped_with(&api, "2")
        .expect("discard after stop");
    assert!(!power.state.join("2/limits.json").exists());
}

/// Answer one request on a stand-in Incus socket and return its request line and body.
fn incus_exchange(listener: &UnixListener, status: u16, answer: &str) -> (String, String) {
    let (stream, _) = listener.accept().expect("accept");
    let mut reader = BufReader::new(stream);
    let mut line = String::new();
    reader.read_line(&mut line).expect("request line");
    let mut length = 0;
    loop {
        let mut header = String::new();
        assert_ne!(reader.read_line(&mut header).expect("header"), 0);
        if header == "\r\n" {
            break;
        }
        if let Some(value) = header.to_ascii_lowercase().strip_prefix("content-length:") {
            length = value.trim().parse().expect("length");
        }
    }
    let mut body = vec![0; length];
    reader.read_exact(&mut body).expect("body");
    write!(
        reader.get_mut(),
        "HTTP/1.1 {status} Incus\r\nContent-Length: {}\r\n\r\n{answer}",
        answer.len()
    )
    .expect("answer");
    (
        line.trim_end().to_owned(),
        String::from_utf8(body).expect("body UTF-8"),
    )
}

/// Runs one state change against a stand-in Incus socket and returns the request lines and bodies it saw.
fn incus_requests(action: &str) -> Vec<String> {
    let dir = tempfile::tempdir().expect("tempdir");
    let socket = dir.path().join("incus.socket");
    let listener = UnixListener::bind(&socket).expect("bind the stand-in socket");
    let server = std::thread::spawn(move || {
        let mut seen = Vec::new();
        for (status, answer) in [
            (202, r#"{"operation":"/1.0/operations/1"}"#),
            (200, r#"{"metadata":{"status_code":200}}"#),
        ] {
            let (line, body) = incus_exchange(&listener, status, answer);
            seen.push(line);
            if !body.is_empty() {
                seen.push(body);
            }
        }
        seen
    });
    let instance = Instance {
        project: "orbit-instances".to_owned(),
        name: "instance-2".to_owned(),
        status: "running".to_owned(),
        incarnation: "u".to_owned(),
        pid: 1,
        address: None,
        pinned_address: None,
    };
    incus::Incus {
        socket,
        projects: vec!["orbit-instances".to_owned()],
    }
    .change(&instance, action)
    .expect("Incus action");
    server.join().expect("stand-in socket")
}

/// The fixture's Instance in [`OTHER_PROJECT`], which the power family reads over its Incus socket.
fn other_project_fixture() -> (tempfile::TempDir, Power, Fake) {
    let (dir, mut power, mut api) = fixture();
    let cgroup = power
        .cgroups
        .join(format!("lxc.payload.{OTHER_PROJECT}_instance-2"));
    fs::rename(&api.root, &cgroup).expect("cgroup of the other project");
    api.root = cgroup;
    let instance = api.instance.get_mut().expect("instance");
    instance.project = OTHER_PROJECT.to_owned();
    instance.incarnation = OTHER_UUID.to_owned();
    power.incus.projects = vec![OTHER_PROJECT.to_owned()];
    (dir, power, api)
}

#[test]
fn a_sleep_over_the_incus_socket_freezes_its_guest_and_waits_in_the_guest_project() {
    let (_dir, power, api) = other_project_fixture();
    let listener = UnixListener::bind(&power.incus.socket).expect("Incus socket");
    let instance = api.instance("2").expect("read").expect("instance");
    let identity = power.identity(&instance).expect("identity before sleep");
    let server = std::thread::spawn(move || {
        let answer = serde_json::json!({"metadata": {"status": "Running", "state": {"pid": 1},
            "config": {"volatile.uuid": OTHER_UUID}}});
        let (line, body) = incus_exchange(&listener, 200, &answer.to_string());
        assert_eq!(
            line,
            "GET /1.0/instances/instance-2?project=orbit-instances-dev&recursion=1 HTTP/1.1"
        );
        assert_eq!(body, "");
        let (line, body) = incus_exchange(&listener, 202, r#"{"operation":"/1.0/operations/1"}"#);
        assert_eq!(
            line,
            "PUT /1.0/instances/instance-2/state?project=orbit-instances-dev HTTP/1.1"
        );
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&body).expect("action"),
            serde_json::json!({"action": "freeze", "timeout": 5})
        );
        api.change(&instance, "freeze")
            .expect("simulate the frozen kernel state");
        let (line, _) = incus_exchange(&listener, 200, r#"{"metadata":{"status_code":200}}"#);
        assert_eq!(
            line,
            "GET /1.0/operations/1/wait?project=orbit-instances-dev&timeout=5 HTTP/1.1"
        );
        (api, instance.pid)
    });
    let receipt = power.sleep("2", "42:sleep").expect("sleep");
    assert_eq!(
        (
            receipt.sleep.as_str(),
            receipt.plan.as_str(),
            receipt.swap_subtree
        ),
        ("frozen", "ready", 1)
    );
    let (api, pid) = server.join().expect("Incus exchanges");
    let plan: Plan = load(&power.state.join("2/plan.json")).expect("plan");
    assert_eq!(plan.identity, identity);
    assert_eq!(plan.operation, "42:sleep");
    assert_eq!((plan.init_pid, plan.init_start_ticks), (pid, 99));
    assert_eq!(*api.actions.lock().expect("actions"), vec!["freeze"]);
    assert_eq!(
        read(&api.root.join("cgroup.freeze")).expect("freeze flag"),
        "1"
    );
}

#[test]
fn an_operation_wait_keeps_the_project_its_path_names() {
    assert_eq!(
        incus::wait_path("/1.0/operations/1", "orbit-instances", 5),
        "/1.0/operations/1/wait?project=orbit-instances&timeout=5"
    );
    assert_eq!(
        incus::wait_path("/1.0/operations/1?project=other", "orbit-instances", 35),
        "/1.0/operations/1/wait?project=other&timeout=35"
    );
}

#[test]
fn a_stop_keeps_the_thirty_second_clean_stop_allowance() {
    assert_eq!(
        incus::bounds("stop"),
        incus::Bounds {
            action: 30,
            wait: 35,
            read: 40
        }
    );
    let seen = incus_requests("stop");
    assert!(seen[1].contains(r#""timeout":30"#), "{seen:?}");
    assert_eq!(
        seen[2],
        "GET /1.0/operations/1/wait?project=orbit-instances&timeout=35 HTTP/1.1"
    );
}

#[test]
fn freeze_and_unfreeze_stay_short() {
    for action in ["freeze", "unfreeze"] {
        assert_eq!(
            incus::bounds(action),
            incus::Bounds {
                action: 5,
                wait: 5,
                read: 6
            }
        );
        let seen = incus_requests(action);
        assert!(seen[1].contains(r#""timeout":5"#), "{seen:?}");
        assert_eq!(
            seen[2],
            "GET /1.0/operations/1/wait?project=orbit-instances&timeout=5 HTTP/1.1"
        );
    }
}

/// A web port that answers every request with `status`, as the container's web server would.
fn web(status: u16) -> u16 {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("listener");
    let port = listener.local_addr().expect("address").port();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { continue };
            let mut request = [0; 256];
            // HTTP headers can arrive in several TCP reads. Closing with unread request bytes resets the connection,
            // which can discard our response and make otherwise unrelated wake tests fail under parallel scheduling.
            let mut received = 0;
            while received < request.len() && !request[..received].ends_with(b"\r\n\r\n") {
                match std::io::Read::read(&mut stream, &mut request[received..]) {
                    Ok(0) | Err(_) => break,
                    Ok(bytes) => received += bytes,
                }
            }
            if !request[..received].ends_with(b"\r\n\r\n") {
                continue;
            }
            let _ = write!(stream, "HTTP/1.1 {status} X\r\nContent-Length: 0\r\n\r\n");
        }
    });
    port
}
/// A slept fixture whose readiness check answers `status`.
fn asleep(status: u16) -> (tempfile::TempDir, Power, Fake) {
    let (dir, mut power, api) = fixture();
    power.web_port = web(status);
    api.instance.lock().expect("instance").address = Some([127, 0, 0, 1].into());
    power.sleep_with(&api, "2", "op1").expect("sleep");
    (dir, power, api)
}
fn swap_limits(api: &Fake) -> Vec<String> {
    [api.root.clone(), api.root.join("child")]
        .iter()
        .map(|p| read(&p.join("memory.swap.max")).expect("limit"))
        .collect()
}

#[test]
fn wake_unfreezes_through_incus_and_closes_exactly_the_recorded_limits() {
    let (_dir, power, api) = asleep(200);
    assert_eq!(swap_limits(&api), ["max", "max"]);
    fs::write(api.root.join("memory.swap.max"), "max").expect("an unrecorded limit");
    let receipt = power.wake_with(&api, "2").expect("wake");
    assert_eq!(receipt.restore, "complete");
    assert_eq!(
        *api.actions.lock().expect("actions"),
        ["freeze", "unfreeze"]
    );
    assert_eq!(swap_limits(&api), ["0", "0"]);
    for gone in [
        power.state.join("2/plan.json"),
        power.state.join("2/limits.json"),
    ] {
        assert!(!gone.exists(), "{gone:?}");
    }
}

/// Plant this test process as the container's only process, with `pages` swapped pages of a real buffer in its plan.
fn plant_self(power: &Power, api: &Fake, buffer: &[u8], pages: u64) -> u64 {
    let page = 4096_u64;
    let start = u64::try_from(buffer.as_ptr().addr())
        .expect("address fits u64")
        .div_ceil(page)
        * page;
    let pid = std::process::id();
    let base = power.proc.join(pid.to_string());
    fs::create_dir_all(&base).expect("proc");
    fs::write(
        base.join("stat"),
        format!("{pid} (self) S {} 77", vec!["0"; 18].join(" ")),
    )
    .expect("stat");
    fs::write(
        base.join("maps"),
        format!(
            "{start:x}-{:x} rw-p 00000000 00:00 0\n",
            start + pages * page
        ),
    )
    .expect("maps");
    let pagemap = File::create(base.join("pagemap")).expect("pagemap");
    for index in 0..pages {
        std::os::unix::fs::FileExt::write_at(
            &pagemap,
            &(1_u64 << 62).to_le_bytes(),
            (start / page + index) * 8,
        )
        .expect("swapped entry");
    }
    fs::write(api.root.join("child/cgroup.procs"), pid.to_string()).expect("procs");
    start
}

#[test]
fn wake_reads_every_recorded_page_that_is_not_resident_through_the_pool() {
    let (_dir, mut power, api) = fixture();
    power.web_port = web(200);
    api.instance.lock().expect("instance").address = Some([127, 0, 0, 1].into());
    let buffer = vec![1_u8; 4096 * 9];
    plant_self(&power, &api, &buffer, 8);
    power.sleep_with(&api, "2", "op1").expect("sleep");
    let receipt = power.wake_with(&api, "2").expect("wake");
    assert_eq!(
        (
            receipt.restore.as_str(),
            receipt.processes,
            receipt.pages_read
        ),
        ("complete", 1, 8)
    );
}

#[test]
fn resident_pages_are_skipped() {
    let (_dir, mut power, api) = fixture();
    power.web_port = web(200);
    api.instance.lock().expect("instance").address = Some([127, 0, 0, 1].into());
    let buffer = vec![1_u8; 4096 * 9];
    let start = plant_self(&power, &api, &buffer, 8);
    power.sleep_with(&api, "2", "op1").expect("sleep");
    // Since the sleep every page came back into RAM.
    let pagemap = OpenOptions::new()
        .write(true)
        .open(
            power
                .proc
                .join(std::process::id().to_string())
                .join("pagemap"),
        )
        .expect("pagemap");
    for index in 0..8 {
        std::os::unix::fs::FileExt::write_at(
            &pagemap,
            &(1_u64 << 63).to_le_bytes(),
            (start / 4096 + index) * 8,
        )
        .expect("present entry");
    }
    let receipt = power.wake_with(&api, "2").expect("wake");
    assert_eq!(
        (receipt.restore.as_str(), receipt.pages_read),
        ("complete", 0)
    );
}

#[test]
fn a_restore_cut_at_the_bound_reports_partial_and_the_wake_goes_on() {
    let (_dir, mut power, api) = fixture();
    power.web_port = web(200);
    api.instance.lock().expect("instance").address = Some([127, 0, 0, 1].into());
    let buffer = vec![1_u8; 4096 * 9];
    plant_self(&power, &api, &buffer, 8);
    power.sleep_with(&api, "2", "op1").expect("sleep");
    power.restore_bound = Duration::ZERO;
    let receipt = power.wake_with(&api, "2").expect("wake");
    assert_eq!(
        (receipt.restore.as_str(), receipt.reason.as_deref()),
        ("partial", Some("deadline"))
    );
    assert_eq!(swap_limits(&api), ["0", "0"]);
}

#[test]
fn every_identity_mismatch_skips_the_restore_before_any_memory_syscall() {
    type Change = fn(&Power, &Fake);
    let changes: [(&str, Change); 4] = [
        ("boot id", |power, _| {
            fs::write(power.proc.join("sys/kernel/random/boot_id"), "boot-2").expect("boot");
        }),
        ("cgroup inode", |power, _| {
            let path = power.state.join("2/plan.json");
            let mut plan: serde_json::Value = load(&path).expect("plan");
            plan["identity"]["inode"] = 1.into();
            publish(&path, &plan).expect("plan");
        }),
        ("incarnation", |_, api| {
            "uuid-2".clone_into(&mut api.instance.lock().expect("instance").incarnation);
        }),
        ("process start time", |power, _| {
            let pid = std::process::id();
            fs::write(
                power.proc.join(pid.to_string()).join("stat"),
                format!("{pid} (self) S {} 78", vec!["0"; 18].join(" ")),
            )
            .expect("stat");
        }),
    ];
    for (name, change) in changes {
        let (_dir, mut power, api) = fixture();
        power.web_port = web(200);
        api.instance.lock().expect("instance").address = Some([127, 0, 0, 1].into());
        let buffer = vec![1_u8; 4096 * 9];
        plant_self(&power, &api, &buffer, 8);
        power.sleep_with(&api, "2", "op1").expect("sleep");
        change(&power, &api);
        let receipt = power.wake_with(&api, "2").expect(name);
        assert_eq!(
            (
                receipt.restore.as_str(),
                receipt.reason.as_deref(),
                receipt.pages_read
            ),
            ("skipped", Some("plan_stale"), 0),
            "{name}"
        );
        assert!(!power.state.join("2/plan.json").exists(), "{name}");
    }
}

#[test]
fn a_lost_incus_freeze_fails_the_wake_without_any_write() {
    let (_dir, power, api) = asleep(200);
    "running".clone_into(&mut api.instance.lock().expect("instance").status);
    assert_eq!(
        power
            .wake_with(&api, "2")
            .expect_err("lost freeze")
            .to_string(),
        UNMANAGED
    );
    assert_eq!(*api.actions.lock().expect("actions"), ["freeze"]);
    assert_eq!(swap_limits(&api), ["max", "max"]);
}

#[test]
fn an_unready_app_fails_the_wake() {
    let (_dir, power, api) = asleep(503);
    assert_eq!(
        power.wake_with(&api, "2").expect_err("unready").to_string(),
        "instance.web_unready"
    );
}

#[test]
fn a_headless_wake_needs_no_web_unit() {
    let (_dir, power, api) = asleep(503);
    power
        .wake_checked(&api, "2", WebProbe::NotConfigured, None)
        .expect("headless wake");
    assert_eq!(swap_limits(&api), ["0", "0"]);
}

#[test]
fn a_stopped_container_is_left_to_the_run_and_its_plan_dropped() {
    let (_dir, power, api) = asleep(200);
    "stopped".clone_into(&mut api.instance.lock().expect("instance").status);
    assert_eq!(
        power.wake_with(&api, "2").expect_err("stopped").to_string(),
        "instance.container_stopped"
    );
    assert!(!power.state.join("2/plan.json").exists());
}

#[test]
fn incus_reports_the_first_global_ipv4_address() {
    let addresses = serde_json::json!([
        {"family": "inet6", "address": "fd42::1", "scope": "global"},
        {"family": "inet", "address": "127.0.0.1", "scope": "local"},
        {"family": "inet", "address": "10.1.2.3", "scope": "global"}
    ]);
    assert_eq!(incus::address(&addresses), Some([10, 1, 2, 3].into()));
    assert_eq!(incus::address(&serde_json::Value::Null), None);
}

/// A crash after the unfreeze leaves a running container and open limits. The Gateway repeats the wake, which
/// finishes the steps after the unfreeze and freezes nothing again.
#[test]
fn a_repeated_wake_after_the_unfreeze_finishes_the_wake() {
    let (_dir, power, api) = asleep(200);
    let slept = api.instance.lock().expect("instance").clone();
    api.change(&slept, "unfreeze")
        .expect("unfreeze before the crash");
    let receipt = power.wake_with(&api, "2").expect("repeat");
    assert_eq!(receipt.restore, "not_needed");
    assert_eq!(swap_limits(&api), ["0", "0"]);
    assert_eq!(
        *api.actions.lock().expect("actions"),
        ["freeze", "unfreeze"]
    );
}

// Review 5767 reproductions, kept as regression tests.

#[test]
fn review_failed_pagemap_read_must_not_report_complete() {
    let (_dir, mut power, api) = fixture();
    power.web_port = web(200);
    api.instance.lock().expect("instance").address = Some([127, 0, 0, 1].into());
    let buffer = vec![1_u8; 4096 * 9];
    plant_self(&power, &api, &buffer, 8);
    power.sleep_with(&api, "2", "op1").expect("sleep");
    fs::write(
        power
            .proc
            .join(std::process::id().to_string())
            .join("pagemap"),
        "",
    )
    .expect("short pagemap");
    let receipt = power.wake_with(&api, "2").expect("wake should go on");
    assert_eq!(
        (receipt.restore.as_str(), receipt.reason.as_deref()),
        ("partial", Some("read_failed")),
        "no page was read, so reporting a complete restore is false"
    );
}

#[test]
fn review_failed_memory_read_must_not_report_complete() {
    let (_dir, mut power, api) = fixture();
    power.web_port = web(200);
    api.instance.lock().expect("instance").address = Some([127, 0, 0, 1].into());
    let buffer = vec![1_u8; 4096 * 9];
    plant_self(&power, &api, &buffer, 8);
    power.sleep_with(&api, "2", "op1").expect("sleep");
    let path = power.state.join("2/plan.json");
    let mut plan: serde_json::Value = load(&path).expect("plan");
    plan["processes"][0]["ranges"] = serde_json::json!([{"start": 0, "length": 4096}]);
    publish(&path, &plan).expect("plan");
    let receipt = power.wake_with(&api, "2").expect("wake should go on");
    assert_eq!(
        (receipt.restore.as_str(), receipt.reason.as_deref()),
        ("partial", Some("read_failed")),
        "process_vm_readv failed for an unmapped page"
    );
}

#[test]
fn capture_excludes_unreadable_mappings_and_guard_markers_but_keeps_their_readable_neighbors() {
    let (_dir, power, api) = fixture();
    let buffer = vec![1_u8; 4096 * 9];
    let start = plant_self(&power, &api, &buffer, 8);
    let base = power.proc.join(std::process::id().to_string());
    fs::write(
        base.join("maps"),
        format!(
            "{start:x}-{:x} ---p 00000000 00:00 0\n{:x}-{:x} --xp 00000000 00:00 0\n{:x}-{:x} rw-p 00000000 00:00 0\n",
            start + 4096, start + 4096, start + 8192, start + 8192, start + 8 * 4096,
        ),
    )
    .expect("mapping permissions");
    let pagemap = File::options()
        .write(true)
        .open(base.join("pagemap"))
        .expect("pagemap");
    // Linux 7.0 sets bit 62 as well as bit 58 on a lightweight guard inside a readable VMA.
    std::os::unix::fs::FileExt::write_at(
        &pagemap,
        &((1_u64 << 62) | (1 << 58)).to_le_bytes(),
        (start / 4096 + 3) * 8,
    )
    .expect("guard marker");
    power.sleep_with(&api, "2", "op1").expect("sleep");
    let plan: plan::Plan = load(&power.state.join("2/plan.json")).expect("plan");
    assert_eq!(
        plan.processes[0].ranges,
        vec![
            plan::Range {
                start: start + 8192,
                length: 4096
            },
            plan::Range {
                start: start + 4 * 4096,
                length: 4 * 4096
            },
        ]
    );
}

#[test]
fn restore_continues_after_each_unreadable_page_in_a_short_or_failed_batch() {
    let (_dir, mut power, api) = fixture();
    power.web_port = web(200);
    api.instance.lock().expect("instance").address = Some([127, 0, 0, 1].into());
    let buffer = vec![1_u8; 4096 * 9];
    let start = plant_self(&power, &api, &buffer, 8);
    power.sleep_with(&api, "2", "op1").expect("sleep");
    let path = power.state.join("2/plan.json");
    let mut plan: serde_json::Value = load(&path).expect("plan");
    // First fail at the batch's start, then after one valid page, then again with a readable tail.
    plan["processes"][0]["ranges"] = serde_json::json!([
        {"start":0,"length":4096}, {"start":start,"length":4096},
        {"start":0,"length":4096}, {"start":start + 4096,"length":4096},
        {"start":0,"length":4096}, {"start":start + 8192,"length":4096}
    ]);
    publish(&path, &plan).expect("plan");
    let receipt = power.wake_with(&api, "2").expect("wake continues");
    assert_eq!(
        (receipt.restore.as_str(), receipt.reason.as_deref()),
        ("partial", Some("read_failed"))
    );
    assert_eq!(
        receipt.pages_read, 3,
        "read every readable page after each failure"
    );
    assert_eq!(receipt.pages_failed, 3, "count only the failed pages");
}

#[test]
fn review_invalid_range_must_skip_plan_without_panicking() {
    let (_dir, mut power, api) = fixture();
    power.web_port = web(200);
    api.instance.lock().expect("instance").address = Some([127, 0, 0, 1].into());
    let buffer = vec![1_u8; 4096 * 9];
    plant_self(&power, &api, &buffer, 8);
    power.sleep_with(&api, "2", "op1").expect("sleep");
    let path = power.state.join("2/plan.json");
    let mut plan: serde_json::Value = load(&path).expect("plan");
    plan["processes"][0]["ranges"] =
        serde_json::json!([{"start": u64::MAX - 4095, "length": 8192}]);
    publish(&path, &plan).expect("plan");
    let receipt = power
        .wake_with(&api, "2")
        .expect("wake should skip invalid plan");
    assert_eq!(receipt.reason.as_deref(), Some("plan_invalid"));
}

#[test]
fn every_invalid_plan_bound_skips_the_restore() {
    let cases: [(&str, serde_json::Value); 5] = [
        ("zero page size", serde_json::json!({"page_size": 0})),
        ("other page size", serde_json::json!({"page_size": 4097})),
        (
            "unaligned start",
            serde_json::json!({"ranges": [{"start": 4097, "length": 4096}]}),
        ),
        (
            "empty range",
            serde_json::json!({"ranges": [{"start": 4096, "length": 0}]}),
        ),
        (
            "beyond user space",
            serde_json::json!({"ranges": [{"start": 1_u64 << 56, "length": 4096}]}),
        ),
    ];
    for (name, change) in cases {
        let (_dir, mut power, api) = fixture();
        power.web_port = web(200);
        api.instance.lock().expect("instance").address = Some([127, 0, 0, 1].into());
        let buffer = vec![1_u8; 4096 * 9];
        plant_self(&power, &api, &buffer, 8);
        power.sleep_with(&api, "2", "op1").expect("sleep");
        let path = power.state.join("2/plan.json");
        let mut plan: serde_json::Value = load(&path).expect("plan");
        if let Some(page) = change.get("page_size") {
            plan["page_size"] = page.clone();
        }
        if let Some(ranges) = change.get("ranges") {
            plan["processes"][0]["ranges"] = ranges.clone();
        }
        publish(&path, &plan).expect("plan");
        let receipt = power.wake_with(&api, "2").expect(name);
        assert_eq!(
            (
                receipt.restore.as_str(),
                receipt.reason.as_deref(),
                receipt.pages_read
            ),
            ("skipped", Some("plan_invalid"), 0),
            "{name}"
        );
    }
}

#[test]
fn review_readiness_must_obey_one_absolute_deadline() {
    use std::io::Read as _;
    use std::net::TcpListener;
    let listener = TcpListener::bind("127.0.0.1:0").expect("listener");
    let port = listener.local_addr().expect("address").port();
    let server = std::thread::spawn(move || {
        let (mut stream, _) = listener.accept().expect("accept");
        let mut request = [0; 256];
        let _ = stream.read(&mut request).expect("request");
        for byte in b"HTTP/1.1 200 " {
            if stream.write_all(&[*byte]).is_err() {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
    });
    let deadline = Instant::now() + Duration::from_millis(50);
    let accepted = resume::ready([127, 0, 0, 1].into(), port, Duration::from_millis(50));
    let exceeded = Instant::now() > deadline;
    server.join().expect("server");
    assert!(
        !accepted || !exceeded,
        "readiness accepted a response after its absolute deadline"
    );
    assert!(!accepted);
}

#[test]
fn review_stale_limits_are_dropped_without_writing() {
    let (_dir, power, api) = asleep(200);
    let path = power.state.join("2/limits.json");
    let mut record: serde_json::Value = load(&path).expect("record");
    record["identity"]["incarnation"] = "uuid-other".into();
    publish(&path, &record).expect("record");
    power.wake_with(&api, "2").expect("wake");
    assert_eq!(swap_limits(&api), ["max", "max"]);
    assert!(!path.exists());
}

#[test]
fn a_sleep_drops_limits_of_a_prior_incarnation_and_sleeps() {
    // A container that restarted outside a wake (an OOM kill, a reboot) leaves the prior incarnation's record behind.
    let (_dir, power, api) = fixture();
    let identity = power
        .identity(&api.instance.lock().expect("instance"))
        .expect("identity");
    let base = power.state.join("2");
    private_dir(&base).expect("state");
    power.open_limits(&base, &identity).expect("open");
    let path = base.join("limits.json");
    let mut record: serde_json::Value = load(&path).expect("record");
    record["identity"]["incarnation"] = "uuid-gone".into();
    publish(&path, &record).expect("record");
    fs::write(api.root.join("memory.swap.max"), "0").expect("fresh limit");
    fs::write(api.root.join("child/memory.swap.max"), "0").expect("fresh limit");

    let slept = power.sleep_with(&api, "2", "op1").expect("no stale_limits");
    assert_eq!(slept.sleep, "frozen");
    let fresh: serde_json::Value = load(&path).expect("a fresh record");
    let incarnation = api.instance.lock().expect("instance").incarnation.clone();
    assert_eq!(fresh["identity"]["incarnation"], incarnation.as_str());
}

#[test]
fn open_and_close_drop_a_stale_record_without_writing() {
    let (_dir, power, api) = fixture();
    let identity = power
        .identity(&api.instance.lock().expect("instance"))
        .expect("identity");
    let base = power.state.join("2");
    private_dir(&base).expect("state");
    power.open_limits(&base, &identity).expect("open");
    let path = base.join("limits.json");
    let mut record: serde_json::Value = load(&path).expect("record");
    record["identity"]["boot"] = "boot-gone".into();
    publish(&path, &record).expect("record");
    fs::write(api.root.join("memory.swap.max"), "7").expect("a limit");

    power
        .close_limits(&base, &identity)
        .expect("a stale record closes");
    assert!(!path.exists());
    assert_eq!(read(&api.root.join("memory.swap.max")).expect("read"), "7");

    publish(&path, &record).expect("record");
    power
        .open_limits(&base, &identity)
        .expect("a stale record reopens");
    let fresh: serde_json::Value = load(&path).expect("a fresh record");
    assert_eq!(fresh["identity"]["boot"], "boot-1");
    assert_eq!(
        read(&api.root.join("memory.swap.max")).expect("read"),
        "max"
    );
}

/// The gate a stalled reader waits on, as a page fault waits on a pager that never answers.
static STALL: (Mutex<bool>, std::sync::Condvar) = (Mutex::new(false), std::sync::Condvar::new());
fn stalled_reader(
    _: &resume::Target,
    _: &[plan::Range],
    _: Instant,
) -> (u64, Option<pool::Shortfall>) {
    let mut open = STALL.0.lock().expect("stall gate");
    while !*open {
        open = STALL.1.wait(open).expect("stall gate");
    }
    (1, None)
}

/// Re-review 5767: a restore item stuck in its syscall ends the wake as partial `stalled` within the deadline and the grace. The
/// wake unfreezes and returns, so the executor releases its target lock; another target restores; and a later sleep of the same
/// target waits for the stalled reader, or refuses after its bound.
#[test]
fn a_stalled_reader_ends_the_wake_partial_and_holds_back_the_next_sleep() {
    let (_dir, mut power, api) = fixture();
    power.web_port = web(200);
    api.instance.lock().expect("instance").address = Some([127, 0, 0, 1].into());
    let buffer = vec![1_u8; 4096 * 9];
    plant_self(&power, &api, &buffer, 8);
    power.sleep_with(&api, "2", "op1").expect("sleep");
    power.reader = stalled_reader;
    power.restore_bound = Duration::from_millis(50);
    let started = Instant::now();
    let receipt = power.wake_with(&api, "2").expect("the wake goes on");
    assert!(
        started.elapsed() < Duration::from_millis(50) + pool::STALL_GRACE + Duration::from_secs(2)
    );
    assert_eq!(
        (receipt.restore.as_str(), receipt.reason.as_deref()),
        ("partial", Some("stalled"))
    );
    assert_eq!(
        *api.actions.lock().expect("actions"),
        ["freeze", "unfreeze"]
    );
    assert_eq!(power.readers("2").active(), 1);
    // Another target restores while the stalled worker stays with its syscall.
    let other = power.pool.restore(
        vec![Box::new(|_| (1, None))],
        Instant::now() + Duration::from_secs(1),
        &power.pool.readers(),
    );
    assert_eq!((other.pages, other.shortfall), (1, None));
    // A sleep or discard of the same target refuses once its bound passes with the reader still there.
    power.reader_bound = Duration::from_millis(20);
    assert_eq!(
        power
            .sleep_with(&api, "2", "op2")
            .expect_err("busy")
            .to_string(),
        READERS_BUSY
    );
    assert_eq!(
        power.discard("2").expect_err("busy").to_string(),
        READERS_BUSY
    );
    // Within its bound, the sleep waits for the reader and then runs.
    power.reader_bound = Duration::from_secs(10);
    let (slept_tx, slept_rx) = std::sync::mpsc::channel();
    std::thread::scope(|scope| {
        scope.spawn(|| {
            let slept = power.sleep_with(&api, "2", "op3");
            slept_tx.send(slept.map(|r| r.sleep)).expect("slept");
        });
        assert!(
            slept_rx.recv_timeout(Duration::from_millis(100)).is_err(),
            "the sleep must not freeze or scan while a stalled reader remains"
        );
        *STALL.0.lock().expect("stall gate") = true;
        STALL.1.notify_all();
        assert_eq!(
            slept_rx
                .recv_timeout(Duration::from_secs(5))
                .expect("sleep after the reader")
                .expect("sleep"),
            "frozen"
        );
    });
}

/// A TCP socket bound to a free loopback port the kernel picks, which does not listen yet: it holds the port, and a
/// connection to it is refused, as to an app that is not up.
fn bound_port() -> (std::os::fd::OwnedFd, u16) {
    use std::os::fd::{AsRawFd as _, FromRawFd as _};
    // SAFETY: socket returns a new descriptor or -1, checked before it is owned.
    let fd = unsafe { libc::socket(libc::AF_INET, libc::SOCK_STREAM | libc::SOCK_CLOEXEC, 0) };
    assert!(fd >= 0, "socket: {}", std::io::Error::last_os_error());
    // SAFETY: fd is a fresh descriptor this function owns.
    let fd = unsafe { std::os::fd::OwnedFd::from_raw_fd(fd) };
    let mut address = libc::sockaddr_in {
        sin_family: libc::sa_family_t::try_from(libc::AF_INET).expect("family"),
        sin_port: 0,
        sin_addr: libc::in_addr {
            s_addr: u32::from(std::net::Ipv4Addr::LOCALHOST).to_be(),
        },
        sin_zero: [0; 8],
    };
    let mut length =
        libc::socklen_t::try_from(std::mem::size_of::<libc::sockaddr_in>()).expect("length");
    // SAFETY: address is a valid sockaddr_in of `length` bytes.
    let bound = unsafe { libc::bind(fd.as_raw_fd(), (&raw const address).cast(), length) };
    assert_eq!(bound, 0, "bind: {}", std::io::Error::last_os_error());
    // SAFETY: address is a writable sockaddr_in and `length` holds its size.
    let named =
        unsafe { libc::getsockname(fd.as_raw_fd(), (&raw mut address).cast(), &raw mut length) };
    assert_eq!(named, 0, "getsockname: {}", std::io::Error::last_os_error());
    (fd, u16::from_be(address.sin_port))
}

/// An app that listens only `start` after the call, then reads each full request and answers 200 after `answer`. Its
/// port stays bound from the call on, so no other test takes it before the app listens.
fn late_web(start: Duration, answer: Duration) -> u16 {
    use std::os::fd::AsRawFd as _;
    let (socket, port) = bound_port();
    std::thread::spawn(move || {
        std::thread::sleep(start);
        // SAFETY: socket is a bound TCP socket this thread owns.
        let listening = unsafe { libc::listen(socket.as_raw_fd(), 128) };
        assert_eq!(listening, 0, "listen: {}", std::io::Error::last_os_error());
        let listener = std::net::TcpListener::from(socket);
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { continue };
            let mut request = [0; 256];
            let mut received = 0;
            while received < request.len() && !request[..received].ends_with(b"\r\n\r\n") {
                match std::io::Read::read(&mut stream, &mut request[received..]) {
                    Ok(0) | Err(_) => break,
                    Ok(bytes) => received += bytes,
                }
            }
            std::thread::sleep(answer);
            let _ = write!(stream, "HTTP/1.1 200 X\r\nContent-Length: 0\r\n\r\n");
        }
    });
    port
}

#[test]
fn a_slow_web_start_wakes_once_the_app_answers() {
    let (_dir, mut power, api) = asleep(200);
    // FrankenPHP comes up about 2 s after the thaw: the port refuses connections until then.
    power.web_port = late_web(Duration::from_secs(2), Duration::ZERO);
    let started = Instant::now();
    power
        .wake_checked(&api, "2", WebProbe::Required, Some(Duration::from_secs(10)))
        .expect("a slow start wakes");
    assert!(started.elapsed() >= Duration::from_secs(2));
}

#[test]
fn an_app_that_answers_slowly_wakes_within_the_bound() {
    let (_dir, mut power, api) = asleep(200);
    // A healthy app that takes about 3 s per answer: longer than one connect attempt's bound.
    power.web_port = late_web(Duration::ZERO, Duration::from_secs(3));
    let started = Instant::now();
    power
        .wake_checked(&api, "2", WebProbe::Required, Some(Duration::from_secs(10)))
        .expect("a slow answer wakes");
    let waited = started.elapsed();
    assert!(
        waited >= Duration::from_secs(3) && waited < Duration::from_secs(5),
        "{waited:?}"
    );
}

#[test]
fn an_app_that_never_answers_fails_the_wake_at_its_bound() {
    let (_dir, power, api) = asleep(503);
    let started = Instant::now();
    assert_eq!(
        power
            .wake_checked(&api, "2", WebProbe::Required, Some(Duration::from_secs(2)))
            .expect_err("unready")
            .to_string(),
        "instance.web_unready"
    );
    let waited = started.elapsed();
    assert!(
        waited >= Duration::from_secs(2) && waited < Duration::from_secs(4),
        "{waited:?}"
    );
}

#[test]
fn a_missing_address_is_read_again_until_the_bound() {
    let (_dir, power, api) = asleep(200);
    api.instance.lock().expect("instance").address = None;
    std::thread::scope(|scope| {
        scope.spawn(|| {
            std::thread::sleep(Duration::from_millis(500));
            api.instance.lock().expect("instance").address = Some([127, 0, 0, 1].into());
        });
        power
            .wake_checked(&api, "2", WebProbe::Required, Some(Duration::from_secs(5)))
            .expect("the address appears within the bound");
    });
}

#[test]
fn preparation_targets_freeze_wake_and_fall_back_to_stopped_when_swap_is_full() {
    assert_eq!(container_name("prepare-58"), "prepare-instance-58");
    assert_eq!(container_name("58"), "instance-58");
    assert_eq!(
        container_name("58-012345abcdef"),
        "instance-58-012345abcdef"
    );
    assert!(valid_id("prepare-58"));
    assert!(!valid_id("prepare-0"));
    assert!(!valid_id("prepare-abc"));
    assert!(!valid_id("prepare-58-012345abcdef"));

    let (_dir, power, api) = fixture();
    let prep_root = power
        .cgroups
        .join("lxc.payload.orbit-instances_prepare-instance-2");
    fs::rename(&api.root, &prep_root).expect("rename cgroup for preparation");
    let api = Fake {
        instance: Mutex::new(Instance {
            project: "orbit-instances".to_owned(),
            name: "prepare-instance-2".to_owned(),
            status: "running".to_owned(),
            incarnation: "uuid-prep".to_owned(),
            pid: 1,
            address: None,
            pinned_address: None,
        }),
        root: prep_root,
        actions: Mutex::new(Vec::new()),
    };

    let slept = power
        .sleep_with(&api, "prepare-2", "instance.deploy")
        .expect("freeze preparation");
    assert_eq!(slept.sleep, "frozen");
    assert_eq!(api.instance.lock().expect("instance").status, "frozen");
    assert_eq!(
        read(&api.root.join("memory.swap.max")).expect("swap opened"),
        "max"
    );

    let woke = power
        .wake_checked(&api, "prepare-2", WebProbe::NotConfigured, None)
        .expect("wake preparation");
    assert_eq!(woke.restore, "complete");
    assert_eq!(api.instance.lock().expect("instance").status, "running");
    assert_eq!(
        read(&api.root.join("memory.swap.max")).expect("swap restored"),
        "0"
    );

    // Without enough swap, preparation stops cleanly rather than failing like a live release.
    fs::write(
        api.root.join("memory.stat"),
        format!("anon {}\nfile 0\n", RESIDUAL_ANON + 1),
    )
    .expect("anon");
    let stopped = power
        .sleep_with(&api, "prepare-2", "instance.deploy")
        .expect("swap-full preparation stops");
    assert_eq!(stopped.sleep, "stopped");
    assert_eq!(api.instance.lock().expect("instance").status, "stopped");
    assert!(!power.state.join("prepare-2/plan.json").exists());
}

#[test]
fn tcp_ready_probe_accepts_listening_port_without_http_request_and_rejects_closed_port() {
    let (_dir, mut power, api) = asleep(200);
    let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
    let port = listener.local_addr().expect("addr").port();
    let accepted = Arc::new(AtomicUsize::new(0));
    let saw_bytes = Arc::new(AtomicUsize::new(0));
    let accepted_bg = Arc::clone(&accepted);
    let saw_bg = Arc::clone(&saw_bytes);
    let server = std::thread::spawn(move || {
        let (mut stream, _) = listener.accept().expect("accept");
        accepted_bg.fetch_add(1, Ordering::SeqCst);
        stream
            .set_read_timeout(Some(Duration::from_millis(200)))
            .expect("timeout");
        let mut buf = [0_u8; 16];
        if let Ok(n) = std::io::Read::read(&mut stream, &mut buf) {
            saw_bg.fetch_add(n, Ordering::SeqCst);
        }
    });
    power.web_port = port;
    let outcome = power
        .wake_checked_outcome(&api, "2", WebProbe::TcpReady, Some(Duration::from_secs(2)))
        .expect("tcp ready wakes");
    server.join().expect("server");
    assert_eq!(accepted.load(Ordering::SeqCst), 1);
    assert_eq!(saw_bytes.load(Ordering::SeqCst), 0);
    assert_eq!(outcome.address, Some([127, 0, 0, 1].into()));

    // A closed port fails with instance.web_unready at the bound.
    let (_dir, mut power, api) = asleep(200);
    let closed = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
    power.web_port = closed.local_addr().expect("addr").port();
    drop(closed);
    assert_eq!(
        power
            .wake_checked(
                &api,
                "2",
                WebProbe::TcpReady,
                Some(Duration::from_millis(120))
            )
            .expect_err("closed port")
            .to_string(),
        "instance.web_unready"
    );
}

#[test]
fn frozen_unfreeze_issues_only_one_incus_instance_read_when_change_succeeds() {
    struct Counting<'a> {
        api: &'a Fake,
        reads: AtomicUsize,
    }
    impl Api for Counting<'_> {
        fn instance(&self, id: &str) -> io::Result<Option<Instance>> {
            self.reads.fetch_add(1, Ordering::SeqCst);
            self.api.instance(id)
        }
        fn change(&self, instance: &Instance, action: &str) -> io::Result<()> {
            self.api.change(instance, action)
        }
    }
    let (_dir, power, api) = asleep(200);
    let counting = Counting {
        api: &api,
        reads: AtomicUsize::new(0),
    };
    power
        .wake_checked(
            &counting,
            "2",
            WebProbe::TcpReady,
            Some(Duration::from_secs(2)),
        )
        .expect("wake");
    assert_eq!(counting.reads.load(Ordering::SeqCst), 1);
}

#[test]
fn production_targets_query_release_project_before_dev_project() {
    let dir = tempfile::tempdir().expect("tempdir");
    let socket = dir.path().join("incus.socket");
    let listener = std::os::unix::net::UnixListener::bind(&socket).expect("unix");
    let server = std::thread::spawn(move || {
        let (mut stream, _) = listener.accept().expect("accept");
        let mut reader = BufReader::new(stream.try_clone().expect("clone"));
        let mut line = String::new();
        reader.read_line(&mut line).expect("read");
        loop {
            let mut header = String::new();
            reader.read_line(&mut header).expect("header");
            if header == "\r\n" || header.is_empty() {
                break;
            }
        }
        let body = serde_json::json!({
            "metadata": {
                "status": "Frozen",
                "config": { "volatile.uuid": "uuid-rel" },
                "expanded_devices": { "eth0": { "ipv4.address": "10.0.4.5" } },
                "state": {
                    "pid": 42,
                    "network": {
                        "eth0": {
                            "addresses": [{ "family": "inet", "scope": "global", "address": "10.0.4.5" }]
                        }
                    }
                }
            }
        })
        .to_string();
        let _ = write!(
            stream,
            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        );
        line
    });
    let incus = incus::Incus {
        socket,
        projects: vec!["orbit-instances".to_owned(), "orbit-releases".to_owned()],
    };
    let inst = incus
        .instance("58-dc00d24fb10f")
        .expect("read")
        .expect("present");
    let request_line = server.join().expect("server");
    assert!(
        request_line.contains("/1.0/instances/instance-58-dc00d24fb10f?project=orbit-releases"),
        "{request_line}"
    );
    assert_eq!(inst.project, "orbit-releases");
    assert_eq!(inst.pinned_address.as_deref(), Some("10.0.4.5"));
}

#[test]
fn two_phase_wake_restores_priority_before_unfreeze_and_background_after() {
    let (_dir, mut power, api) = fixture();
    power.web_port = web(200);
    api.instance.lock().expect("instance").address = Some([127, 0, 0, 1].into());

    // Capture a plan with our own pid (as a web-priority `frankenphp` process), then append a second
    // non-priority entry pointing to the same live pid (distinct range) so both validate cleanly and
    // we can verify two-phase restore ordering.
    let buffer = vec![1_u8; 4096 * 9];
    plant_self(&power, &api, &buffer, 8);
    let pid = std::process::id();
    fs::write(
        power.proc.join(pid.to_string()).join("comm"),
        "frankenphp\n",
    )
    .expect("comm");
    let slept = power.sleep_with(&api, "2", "op1").expect("sleep");
    assert_eq!(slept.plan, "ready");

    // Verify capture marked `frankenphp` as priority, and add a non-priority process entry to the saved plan.
    let plan_path = power.state.join("2/plan.json");
    let mut plan: plan::Plan = load(&plan_path).expect("plan");
    assert_eq!(plan.processes.len(), 1);
    assert!(plan.processes[0].priority);
    let bg_proc = plan::Process {
        pid: plan.processes[0].pid,
        start_ticks: plan.processes[0].start_ticks,
        priority: false,
        ranges: vec![plan::Range {
            start: plan.processes[0].ranges[0].start,
            length: 4096,
        }],
    };
    plan.processes.push(bg_proc);
    publish(&plan_path, &plan).expect("plan");

    let woke = power
        .wake_checked(&api, "2", WebProbe::TcpReady, Some(Duration::from_secs(2)))
        .expect("two-phase wake");
    assert_eq!(woke.restore, "complete");
    assert_eq!(woke.processes, 2);
    // Background prefault finishes cleanly and lets a subsequent sleep proceed without error.
    assert!(power.readers("2").wait_idle(Duration::from_secs(2)));
    let slept_again = power.sleep_with(&api, "2", "op2").expect("second sleep");
    assert_eq!(slept_again.sleep, "frozen");
}

#[test]
fn reboot_after_frozen_preparation_clears_stale_limits_and_allows_re_sleep() {
    let (_dir, power, api) = fixture();
    let prep_root = power
        .cgroups
        .join("lxc.payload.orbit-instances_prepare-instance-2");
    fs::rename(&api.root, &prep_root).expect("rename cgroup for preparation");
    let api = Fake {
        instance: Mutex::new(Instance {
            project: "orbit-instances".to_owned(),
            name: "prepare-instance-2".to_owned(),
            status: "running".to_owned(),
            incarnation: "uuid-prep".to_owned(),
            pid: 1,
            address: None,
            pinned_address: None,
        }),
        root: prep_root,
        actions: Mutex::new(Vec::new()),
    };
    let slept = power
        .sleep_with(&api, "prepare-2", "instance.deploy")
        .expect("freeze preparation");
    assert_eq!(slept.sleep, "frozen");
    assert!(power.state.join("prepare-2/limits.json").exists());

    // Simulate host reboot: new boot_id and preparation container is now Stopped.
    fs::write(power.proc.join("sys/kernel/random/boot_id"), "boot-2").expect("boot");
    "stopped".clone_into(&mut api.instance.lock().expect("instance").status);

    // Calling wake on the stopped preparation target discards stale limits/plan and signals boot needed.
    assert_eq!(
        power
            .wake_checked(&api, "prepare-2", WebProbe::NotConfigured, None)
            .expect_err("stopped after reboot")
            .to_string(),
        "instance.container_stopped"
    );
    assert!(!power.state.join("prepare-2/limits.json").exists());
    assert!(!power.state.join("prepare-2/plan.json").exists());

    // After booting the preparation container, a subsequent park/sleep succeeds cleanly without `stale_limits`.
    "running".clone_into(&mut api.instance.lock().expect("instance").status);
    fs::write(api.root.join("cgroup.freeze"), "0").expect("unfrozen");
    fs::write(api.root.join("cgroup.events"), "frozen 0").expect("unfrozen");
    fs::write(api.root.join("memory.swap.max"), "0").expect("swap");
    let slept_after_reboot = power
        .sleep_with(&api, "prepare-2", "instance.deploy")
        .expect("re-freeze after reboot");
    assert_eq!(slept_after_reboot.sleep, "frozen");
}

#[test]
fn tcp_ready_upgrades_to_http_required_when_container_already_running() {
    // Container is already Running (e.g. after an interrupted boot wake) and its web port answers 503.
    let (_dir, power, api) = asleep(503);
    "running".clone_into(&mut api.instance.lock().expect("instance").status);
    fs::write(api.root.join("cgroup.freeze"), "0").expect("unfrozen");
    fs::write(api.root.join("cgroup.events"), "frozen 0").expect("unfrozen");
    assert_eq!(
        power
            .wake_checked(
                &api,
                "2",
                WebProbe::TcpReady,
                Some(Duration::from_millis(120))
            )
            .expect_err("already running container must pass full HTTP readiness")
            .to_string(),
        "instance.web_unready"
    );
}

#[test]
fn instance_light_omits_recursion_and_verifies_init_pid_via_cgroup() {
    struct LightApi<'a>(&'a Fake);
    impl Api for LightApi<'_> {
        fn instance(&self, id: &str) -> io::Result<Option<Instance>> {
            self.0.instance(id)
        }
        fn instance_light(&self, id: &str) -> io::Result<Option<Instance>> {
            Ok(self.0.instance(id)?.map(|mut i| {
                i.pid = 0;
                i
            }))
        }
        fn change(&self, instance: &Instance, action: &str) -> io::Result<()> {
            self.0.change(instance, action)
        }
    }
    let dir = tempfile::tempdir().expect("tempdir");
    let socket = dir.path().join("incus.socket");
    let listener = std::os::unix::net::UnixListener::bind(&socket).expect("unix");
    let server = std::thread::spawn(move || {
        let (mut stream, _) = listener.accept().expect("accept");
        let mut reader = BufReader::new(stream.try_clone().expect("clone"));
        let mut line = String::new();
        reader.read_line(&mut line).expect("read");
        loop {
            let mut header = String::new();
            reader.read_line(&mut header).expect("header");
            if header == "\r\n" || header.is_empty() {
                break;
            }
        }
        let body = serde_json::json!({
            "metadata": {
                "status": "Frozen",
                "config": { "volatile.uuid": "uuid-light" },
                "expanded_devices": { "eth0": { "ipv4.address": "10.253.0.5" } }
            }
        })
        .to_string();
        let _ = write!(
            stream,
            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        );
        line
    });
    let incus = incus::Incus {
        socket,
        projects: vec!["orbit-instances".to_owned(), "orbit-releases".to_owned()],
    };
    let inst = incus
        .instance_light("58-dc00d24fb10f")
        .expect("light read")
        .expect("present");
    let request_line = server.join().expect("server");
    assert!(
        request_line.contains("/1.0/instances/instance-58-dc00d24fb10f?project=orbit-releases "),
        "{request_line}"
    );
    assert!(!request_line.contains("recursion="), "{request_line}");
    assert_eq!(inst.pid, 0);
    assert_eq!(inst.address, Some("10.253.0.5".parse().unwrap()));
    assert_eq!(inst.pinned_address.as_deref(), Some("10.253.0.5"));

    // Verify light-read wake validates `plan.init_pid` against `identity.cgroup` in `/proc/<pid>/cgroup`.
    let (_dir, mut power, api) = fixture();
    power.web_port = web(200);
    let pid = std::process::id();
    api.instance.lock().expect("instance").pid = pid;
    api.instance.lock().expect("instance").address = Some([127, 0, 0, 1].into());
    let buffer = vec![1_u8; 4096 * 9];
    plant_self(&power, &api, &buffer, 8);
    fs::write(
        power.proc.join(pid.to_string()).join("cgroup"),
        "0::/lxc.payload.orbit-instances_instance-2/init.scope\n",
    )
    .expect("cgroup");
    power.sleep_with(&api, "2", "op1").expect("sleep");
    let woke = power
        .wake_checked(
            &LightApi(&api),
            "2",
            WebProbe::TcpReady,
            Some(Duration::from_secs(2)),
        )
        .expect("light wake");
    assert_eq!(woke.restore, "complete");
}
