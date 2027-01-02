use super::super::{
    CONN_READY_SCRIPT, GUEST_INSTANCE_FILE, NOT_SIGNED_APP, Templates, vm_templates,
};
use super::*;
use crate::macos::vmpal::Ports;
use crate::macos::vmpal::fake::{exit_error, ok};
use crate::macos::vmpal::system::{SystemHost, agent_app};
use orbit_proto::provider_template::{Install, Target as Template};
use serde_json::Value;
use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, HashMap};
use std::os::unix::fs::PermissionsExt as _;
use std::path::PathBuf;

#[derive(Clone, Default)]
struct Disk {
    id: Uuid,
    running: bool,
    shared: bool,
    /// The digest of the set its CLIs come from.
    installed: Option<String>,
    scrubbed: bool,
}

struct Mac {
    dir: tempfile::TempDir,
    /// The host's agent folder, and the executable the agent runs from.
    host: tempfile::TempDir,
    exe: PathBuf,
    disks: RefCell<HashMap<String, Disk>>,
    events: RefCell<Vec<String>>,
    /// What the Hub approves now.
    approved: RefCell<ApprovedSet>,
    fault: Cell<&'static str>,
    /// How often VMPal's list was read.
    lists: Cell<u32>,
    cancel: AtomicBool,
}

const GOLD: &str = "nick-vm";
const TASK: &str = "orbit-task-42";

/// What the Hub approves here. It is not the compiled recipe, which no refresh may install.
fn approved() -> ApprovedSet {
    let mut set = ApprovedSet::core();
    set.grok.version = "0.0.1".into();
    set
}

/// A synthetic signed app: a nested file, the signature and an executable with its mode.
fn signed_app(dir: &Path) -> PathBuf {
    let exe = dir.join(APP_BUNDLE_AGENT);
    let contents = dir.join(APP_BUNDLE_NAME).join("Contents");
    for (file, text, mode) in [
        ("Info.plist", "identity", 0o644),
        ("MacOS/orbit-agent", "agent", 0o755),
        ("Resources/Orbit.icns", "icon", 0o644),
        ("_CodeSignature/CodeResources", "seal", 0o644),
    ] {
        let path = contents.join(file);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, text).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(mode)).unwrap();
    }
    exe
}

/// The fault that ends the host agent while the guest agent runs `phase`.
fn phase_crash(phase: &str) -> &'static str {
    if phase == "install" {
        "crash-install"
    } else {
        "crash-verify"
    }
}

/// Every file below `dir` with its mode and bytes.
fn tree(dir: &Path) -> BTreeMap<PathBuf, (u32, Vec<u8>)> {
    let mut files = BTreeMap::new();
    let mut folders = vec![dir.to_owned()];
    while let Some(folder) = folders.pop() {
        for entry in fs::read_dir(folder).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                folders.push(path);
            } else {
                let mode = path.metadata().unwrap().permissions().mode() & 0o777;
                files.insert(
                    path.strip_prefix(dir).unwrap().to_owned(),
                    (mode, fs::read(&path).unwrap()),
                );
            }
        }
    }
    files
}
impl Mac {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path();
        for path in [
            "Library/LaunchAgents",
            ".config/orbit",
            ".codex",
            ".orbit/remote-control",
        ] {
            fs::create_dir_all(home.join(path)).unwrap();
        }
        for file in [
            "Library/LaunchAgents/dev.hardimpact.conn.server.plist",
            GUEST_INSTANCE_FILE,
            GUEST_MODEL_ENV,
            ".codex/config.toml",
            ".orbit/remote-control/hub.pub",
            ".orbit/remote-control/instance.json",
            ".orbit/remote-control/config.json",
        ] {
            fs::write(home.join(file), "synthetic-private").unwrap();
        }
        let host = tempfile::tempdir().unwrap();
        let exe = signed_app(host.path());
        Self {
            dir,
            host,
            exe,
            disks: RefCell::new(HashMap::from([(
                GOLD.into(),
                Disk {
                    id: Uuid::new_v4(),
                    ..Default::default()
                },
            )])),
            events: RefCell::default(),
            approved: RefCell::new(approved()),
            fault: Cell::new(""),
            lists: Cell::new(0),
            cancel: AtomicBool::new(false),
        }
    }
    /// What the guest's home still holds of a delivery.
    fn delivered(&self) -> Vec<String> {
        fs::read_dir(self.dir.path())
            .unwrap()
            .map(|entry| entry.unwrap().file_name().into_string().unwrap())
            .filter(|name| name.starts_with("orbit-provider-"))
            .collect()
    }
    fn worker<'a>(&'a self, order: &'a str) -> Worker<'a> {
        Worker {
            host: self,
            owner: 501,
            state: self.dir.path(),
            node: "nick",
            order,
            expires_at: Utc::now() + chrono::Duration::minutes(10),
            cancel: &self.cancel,
        }
    }
    fn templates(&self) -> Templates {
        vm_templates(self, self.dir.path()).unwrap()
    }
    /// The digest of the set the template is verified for.
    fn verified(&self) -> Option<String> {
        self.templates().verified.remove(GOLD)
    }
    fn request(&self) -> Inspect {
        Inspect {
            operation_id: Uuid::new_v4(),
            target: Template {
                node: "nick".into(),
                name: GOLD.into(),
                install: Install::ProviderClis(Box::new(self.approved.borrow().clone())),
                recipe_revision: "current".into(),
                max_concurrent_vms: 2,
            },
        }
    }
    fn send(&self, kind: &str, request: &Inspect, params: Value) -> ActionResult {
        let step = match kind {
            action::PROVIDER_TEMPLATE_INSPECT => "0".into(),
            action::PROVIDER_TEMPLATE_REFRESH => "refresh".into(),
            _ => Uuid::new_v4().simple().to_string(),
        };
        let order = format!("{}.{kind}.{step}", request.operation_id).replace('_', "-");
        assert!(orbit_proto::is_order_id(&order));
        let result = self.worker(&order).dispatch(
            ActionRequest {
                id: Uuid::new_v4(),
                kind: kind.into(),
                params,
            },
            false,
        );
        if kind == action::PROVIDER_TEMPLATE_INSPECT {
            Journal::open(&self.dir.path().join("journal"))
                .unwrap()
                .put(&order, kind, &result)
                .unwrap();
        }
        assert!(!format!("{result:?}").contains("synthetic-private"));
        result
    }
    fn admit(&self) -> Refresh {
        let request = self.request();
        let inspection = self.send(action::PROVIDER_TEMPLATE_INSPECT, &request, json!(request));
        assert!(inspection.ok, "{inspection:?}");
        serde_json::from_value::<Inspection>(inspection.output)
            .unwrap()
            .refresh
    }
    fn refresh(&self, r: &Refresh) -> ActionResult {
        self.send(action::PROVIDER_TEMPLATE_REFRESH, &r.request, json!(r))
    }
    fn reconcile(&self, r: &Refresh) -> ActionResult {
        self.send(action::PROVIDER_TEMPLATE_RECONCILE, &r.request, json!(r))
    }
}

impl Host for Mac {
    fn agent_archive(&self) -> Result<Vec<u8>, &'static str> {
        let app = agent_app(&self.exe).ok_or(NOT_SIGNED_APP)?;
        let mut archive = tar::Builder::new(Vec::new());
        archive.append_dir_all(APP_BUNDLE_NAME, app).unwrap();
        Ok(archive.into_inner().unwrap())
    }
    fn run(&self, cmd: &VmpalCommand) -> Result<CmdOutput, String> {
        use VmpalCommand::*;
        let mut vms = self.disks.borrow_mut();
        let fail = || exit_error("synthetic-private");
        let fault = self.fault.get();
        let event = |s: &str| self.events.borrow_mut().push(s.into());
        match cmd {
            List => {
                self.lists.set(self.lists.get() + 1);
                if self.lists.get() == 3 {
                    match fault {
                        "settle" => {
                            vms.remove(TASK);
                            Ports::new(self.dir.path()).release(42).unwrap();
                        }
                        "cancel-wait" => self.cancel.store(true, Ordering::Release),
                        _ => {}
                    }
                }
                let vms = vms
                    .iter()
                    .map(|(name, d)| {
                        let state = if d.running { "running" } else { "stopped" };
                        json!({"name":name,"id":d.id,"state":state})
                    })
                    .collect::<Vec<_>>();
                return ok(&json!({"vms":vms}).to_string());
            }
            Clone { template, clone } => {
                assert!(allow_task(self.dir.path()).is_err());
                assert!(vms.values().all(|d| !d.running));
                let mut disk = vms[template].clone();
                if template != GOLD {
                    assert!(disk.scrubbed && disk.installed.is_some());
                    event("inherit");
                }
                disk.id = Uuid::new_v4();
                disk.shared = true;
                assert!(vms.insert(clone.clone(), disk).is_none());
            }
            Isolate { name } => {
                assert!(!vms[name].running);
                assert!(cmd.args().ends_with(&[
                    "--clipboard".into(),
                    "off".into(),
                    "--drag-and-drop".into(),
                    "off".into()
                ]));
            }
            Info { name } => {
                let folders = if vms[name].shared {
                    vec!["private"]
                } else {
                    vec![]
                };
                let settings = json!({"clipboard":fault=="posture","dragAndDrop":false,"sharedFolders":folders});
                return ok(&json!({"settings":settings}).to_string());
            }
            Unshare { name, folder } => {
                assert_eq!(folder, "private");
                vms.get_mut(name).unwrap().shared = false;
                if fault == "race" {
                    vms.get_mut(GOLD).unwrap().running = true;
                }
            }
            Start { name } => {
                assert!(vms.values().all(|d| !d.running));
                assert!(name.starts_with(PROVIDER_PREFIX) && !vms[name].shared);
                vms.get_mut(name).unwrap().running = true;
                event("boot");
            }
            Exec { name, command, .. } => {
                let disk = vms.get_mut(name).unwrap();
                assert!(disk.running);
                let home = self.dir.path();
                match command[0].as_str() {
                    "/usr/bin/ditto" => {
                        assert_eq!(command[1..3], ["-x", "-k"]);
                        if fault == "unpack" {
                            return fail();
                        }
                        tar::Archive::new(fs::File::open(home.join(&command[3])).unwrap())
                            .unpack(home.join(&command[4]))
                            .unwrap();
                        event("unpack");
                    }
                    "/usr/bin/codesign" => {
                        assert_eq!(command[1..4], ["--verify", "--deep", "--strict"]);
                        let app = home.join(&command[4]);
                        assert_eq!(tree(&app), tree(&self.host.path().join(APP_BUNDLE_NAME)));
                        event("codesign");
                        if fault == "signature" {
                            return fail();
                        }
                    }
                    "/usr/bin/env" => {
                        assert!(command.iter().any(|a| a.starts_with("HTTPS_PROXY=http://")));
                        let set = command
                            .iter()
                            .find_map(|arg| arg.strip_prefix(PROVIDER_CLIS)?.strip_prefix('='))
                            .expect("the approved provider CLIs");
                        let set: ApprovedSet = serde_json::from_str(set).unwrap();
                        assert_eq!(set, *self.approved.borrow());
                        let digest = Some(set.digest());
                        let [.., agent, mode, phase] = command.as_slice() else {
                            panic!("no guest agent");
                        };
                        assert_eq!(mode, "--provider-template-guest");
                        assert!(Path::new(agent).ends_with(APP_BUNDLE_AGENT));
                        assert!(home.join(agent).is_file());
                        let exit = |code| {
                            Ok(CmdOutput {
                                code: Some(code),
                                stdout: "synthetic-private".into(),
                                stderr: "synthetic-private".into(),
                                ..Default::default()
                            })
                        };
                        event(phase);
                        assert_ne!(fault, phase_crash(phase), "host agent restart");
                        if phase == "install" {
                            match fault {
                                "install" | "cleanup" => {
                                    return exit(ProviderFailure::Install.code().into());
                                }
                                "conn" => return exit(ProviderFailure::ConnServer.code().into()),
                                "killed" => return exit(137),
                                "timeout" => return Err("timed out".into()),
                                "panic" => return exit(101),
                                "cancel" => self.cancel.store(true, Ordering::Release),
                                _ => {}
                            }
                            let changed = disk.installed != digest;
                            disk.installed = digest;
                            return ok(if changed { "updated" } else { "verified" });
                        }
                        assert!(disk.installed == digest && disk.scrubbed);
                        return if fault == "version" {
                            exit(ProviderFailure::Version.code().into())
                        } else {
                            ok("verified")
                        };
                    }
                    "/bin/bash" if command[2] == CONN_READY_SCRIPT => {
                        if fault == "readiness" && name.contains("verify") {
                            return fail();
                        }
                        let id = if fault == "identity" {
                            "stale"
                        } else {
                            name.as_str()
                        };
                        return ok(&json!({"environmentId":id}).to_string());
                    }
                    "/bin/sh" => {
                        let mut args = command[1..].to_vec();
                        let scrub = command.last().unwrap() == "scrub";
                        if command[2] == INSTALL_FILES {
                            args[1] = args[1].replace("/bin/launchctl setenv", "echo >> proxy.log");
                        } else {
                            assert_eq!(command[2], CONN_RESTART_SCRIPT);
                            args[1] = args[1].replace("/bin/launchctl", "fake_launchctl");
                            args[1] =
                                format!("fake_launchctl() {{ [ \"$1\" != print ]; }}\n{}", args[1]);
                            assert_eq!(args[4], GUEST_CONN_STATE);
                            args[4] = home.join("state").display().to_string();
                        }
                        let status = std::process::Command::new("/bin/sh")
                            .args(args)
                            .env_clear()
                            .env("HOME", home)
                            .current_dir(home)
                            .status()
                            .unwrap();
                        assert!(status.success());
                        if scrub {
                            for file in [
                                "state",
                                GUEST_MODEL_ENV,
                                GUEST_INSTANCE_FILE,
                                ".codex/config.toml",
                                ".orbit/remote-control/hub.pub",
                                ".orbit/remote-control/instance.json",
                            ] {
                                assert!(!home.join(file).exists());
                            }
                            // The template's own switch is no Instance's identity.
                            assert!(home.join(".orbit/remote-control/config.json").exists());
                            let profile = fs::read_to_string(home.join(".zshenv"));
                            assert!(!profile.is_ok_and(|p| p.is_empty() || p.contains("PROXY")));
                            event("scrub");
                            disk.scrubbed = true;
                        } else if command[2] == CONN_RESTART_SCRIPT {
                            fs::write(home.join("state/environment-id"), "synthetic-private")
                                .unwrap();
                        }
                    }
                    "/bin/rm" => {
                        assert_eq!(command[1..3], ["-rf", "--"]);
                        if fault == "remove" {
                            return fail();
                        }
                        if fault == "remove-once" {
                            self.fault.set("");
                            return fail();
                        }
                        for path in &command[3..] {
                            let path = home.join(path);
                            if path.is_dir() {
                                fs::remove_dir_all(path).unwrap();
                            } else if path.exists() {
                                fs::remove_file(path).unwrap();
                            }
                        }
                        event("remove");
                    }
                    _ => panic!("unexpected guest command"),
                }
            }
            Stop { name, force } => {
                assert_ne!(name, GOLD);
                assert!(self.delivered().is_empty());
                if fault == "cleanup" {
                    return fail();
                }
                if fault == "still-running" && !force {
                    return ok("");
                }
                vms.get_mut(name).unwrap().running = false;
                event("stop");
            }
            DeleteStopped { name } => {
                assert!(name.starts_with(PROVIDER_PREFIX) && !vms[name].running);
                if fault == "delete" {
                    return fail();
                }
                vms.remove(name).unwrap();
                event("delete");
            }
            Rename { name, to } => {
                assert!(vms.values().all(|d| !d.running));
                assert!(allow_task(self.dir.path()).is_err());
                if fault == "rename" && name.contains("work") {
                    return fail();
                }
                let disk = vms.remove(name).unwrap();
                assert!(vms.insert(to.clone(), disk).is_none());
                event("rename");
            }
            _ => panic!("unexpected command"),
        }
        ok("")
    }
    fn run_until(&self, cmd: &VmpalCommand, deadline: Instant) -> Result<CmdOutput, String> {
        // From the second list on, VMPal hangs until the deadline or the cancel ends it.
        if self.fault.get() == "stall" && self.lists.get() > 0 {
            assert!(matches!(cmd, VmpalCommand::List));
            self.lists.set(self.lists.get() + 1);
            while Instant::now() < deadline && !self.cancel.load(Ordering::Acquire) {
                std::thread::sleep(Duration::from_millis(5));
            }
            return Err("timed out".into());
        }
        if Instant::now() >= deadline {
            return Err("timed out".into());
        }
        self.run(cmd)
    }
    fn copy_in(&self, name: &str, path: &str, bytes: &[u8]) -> Result<CmdOutput, String> {
        assert!(self.disks.borrow()[name].running);
        if path.starts_with("orbit-proxy-") {
            assert_eq!(bytes, proxy_environment().as_bytes());
            fs::write(self.dir.path().join(path), bytes).unwrap();
        } else {
            assert!(path.starts_with("orbit-provider-"));
            // A failed copy can leave a part of the archive behind.
            fs::write(self.dir.path().join(path), bytes).unwrap();
            assert_ne!(self.fault.get(), "crash-copy", "host agent restart");
            if self.fault.get() == "copy" {
                return exit_error("synthetic-private");
            }
        }
        ok("")
    }
}

#[test]
fn mac_provider_template_admission_is_exact_and_fenced() {
    let mac = Mac::new();
    let mut r = mac.admit();
    let original = r.clone();
    r.request.target.recipe_revision = "stale".into();
    assert!(!mac.refresh(&r).ok);
    r = original.clone();
    r.request.operation_id = Uuid::new_v4();
    assert!(!mac.refresh(&r).ok);
    let id = original.request.operation_id;
    let order = format!("{id}.provider-template.refresh.refresh");
    let mut worker = mac.worker(&order);
    worker.expires_at = Utc::now() - chrono::Duration::seconds(1);
    assert!(
        !worker
            .dispatch(
                ActionRequest {
                    id,
                    kind: action::PROVIDER_TEMPLATE_REFRESH.into(),
                    params: json!(original)
                },
                false
            )
            .ok
    );
    let wrong = mac.worker("unrelated");
    assert!(
        !wrong
            .dispatch(
                ActionRequest {
                    id,
                    kind: action::PROVIDER_TEMPLATE_REFRESH.into(),
                    params: json!(original)
                },
                false
            )
            .ok
    );
    assert!(mac.reconcile(&original).ok);
    assert!(!mac.refresh(&original).ok);
    for field in ["node", "provider_clis", "name"] {
        let req = mac.request();
        let mut params = json!(req);
        params["target"][field] = json!("other");
        assert!(!mac.send(action::PROVIDER_TEMPLATE_INSPECT, &req, params).ok);
    }
    // The approved set names only vendor downloads.
    let req = mac.request();
    let mut params = json!(req);
    params["target"]["provider_clis"]["grok"]["darwin_arm64"]["url"] =
        json!("https://downloads.example/agent-host");
    assert!(!mac.send(action::PROVIDER_TEMPLATE_INSPECT, &req, params).ok);
    let r = mac.admit();
    mac.disks.borrow_mut().get_mut(GOLD).unwrap().running = true;
    assert!(!mac.refresh(&r).ok);
    mac.disks.borrow_mut().get_mut(GOLD).unwrap().running = false;
    mac.disks.borrow_mut().insert(TASK.into(), Disk::default());
    assert!(!mac.refresh(&r).ok);
    mac.disks.borrow_mut().remove(TASK);
    let ports = Ports::new(mac.dir.path());
    ports.begin_teardown(42).unwrap();
    assert!(!mac.refresh(&r).ok);
    ports.release(42).unwrap();
    mac.disks.borrow_mut().get_mut(GOLD).unwrap().id = Uuid::new_v4();
    assert!(!mac.refresh(&r).ok);
    assert!(mac.events.borrow().is_empty());
}

#[test]
fn mac_provider_template_inspection_waits_for_a_deleted_task_vm() {
    for listed in [true, false] {
        let mac = Mac::new();
        if listed {
            mac.disks.borrow_mut().insert(TASK.into(), Disk::default());
        } else {
            Ports::new(mac.dir.path()).begin_teardown(42).unwrap();
        }
        mac.fault.set("settle");
        let refresh = mac.admit();
        assert_eq!(refresh.template_id, mac.disks.borrow()[GOLD].id);
        assert_eq!(mac.lists.get(), 3);
    }
}

/// Room for the wait's 250 ms pause and a second list. macOS ends a sleep over 100 ms late in a process that launchd
/// started, as it starts a task check.
const SECOND_LIST: Duration = Duration::from_secs(1);

#[test]
fn linux_guest_can_run_during_refresh_without_hiding_reservations() {
    let mac = Mac::new();
    let worker = mac.worker("inspect");
    for (name, guest, allowed) in [
        ("web", "Linux", true),
        ("other", "macOS", false),
        ("unknown", "", false),
        (TASK, "Linux", false),
    ] {
        let listed = parse_list(
            &serde_json::json!({"vms":[{"name": name, "guest":guest, "state":"running"}]})
                .to_string(),
        )
        .unwrap();
        assert_eq!(worker.vacant(listed).is_ok(), allowed, "{name}");
    }
}

#[test]
fn mac_provider_template_inspection_still_refuses_a_busy_mac() {
    let mac = Mac::new();
    let task = Disk {
        id: Uuid::new_v4(),
        running: true,
        ..Default::default()
    };
    mac.disks.borrow_mut().insert(TASK.into(), task);
    let wait = SECOND_LIST;
    let inspect = |wait| mac.worker("inspect").inspect(mac.request(), wait).err();
    assert_eq!(inspect(wait), Some("Mac is busy"));
    assert!(mac.lists.get() > 1);
    // The refresh repeats the inspection without a wait.
    mac.lists.set(0);
    assert_eq!(inspect(Duration::ZERO), Some("Mac is busy"));
    assert_eq!(mac.lists.get(), 1);
    assert!(mac.disks.borrow()[TASK].running);

    mac.disks.borrow_mut().remove(TASK);
    Ports::new(mac.dir.path()).begin_teardown(42).unwrap();
    assert_eq!(inspect(wait), Some("Mac has reserved task VMs"));
    assert!(!Ports::new(mac.dir.path()).is_empty().unwrap());
    assert!(mac.events.borrow().is_empty());
    assert!(allow_task(mac.dir.path()).is_ok());
}

#[test]
fn mac_provider_template_inspection_wait_ends_with_its_order() {
    for expires in [false, true] {
        let mac = Mac::new();
        mac.disks.borrow_mut().insert(TASK.into(), Disk::default());
        let mut worker = mac.worker("inspect");
        if expires {
            worker.expires_at = Utc::now() + chrono::Duration::milliseconds(300);
        } else {
            mac.fault.set("cancel-wait");
        }
        assert_eq!(
            worker.inspect(mac.request(), INSPECT_WAIT).err(),
            Some("template order cancelled or expired")
        );
        assert!(mac.events.borrow().is_empty());
    }
}

#[test]
fn mac_provider_template_inspection_bounds_a_stalled_second_list() {
    let ended = Some("template order cancelled or expired");
    for (end, wait, reason) in [
        ("limit", SECOND_LIST, Some("Mac is busy")),
        ("cancel", Duration::from_mins(1), ended),
        ("expiry", Duration::from_mins(1), ended),
    ] {
        let mac = Mac::new();
        mac.disks.borrow_mut().insert(TASK.into(), Disk::default());
        mac.fault.set("stall");
        let mut worker = mac.worker("inspect");
        if end == "expiry" {
            worker.expires_at = Utc::now() + SECOND_LIST;
        }
        let started = Instant::now();
        std::thread::scope(|scope| {
            if end == "cancel" {
                let cancel = &mac.cancel;
                scope.spawn(move || {
                    std::thread::sleep(SECOND_LIST);
                    cancel.store(true, Ordering::Release);
                });
            }
            assert_eq!(worker.inspect(mac.request(), wait).err(), reason, "{end}");
        });
        assert!(started.elapsed() < Duration::from_secs(30), "{end}");
        assert_eq!(mac.lists.get(), 2, "{end}");
        assert!(mac.events.borrow().is_empty());
    }
}

/// The agent was updated while a refresh of its predecessor was open.
#[test]
fn mac_provider_template_only_cleans_up_a_refresh_recorded_before_the_approved_set() {
    let mac = Mac::new();
    let mut r = mac.admit();
    r.request.target.install = Install::RecipeSha256("ab".repeat(32));
    assert!(!mac.refresh(&r).ok);
    let mut request = mac.request();
    request.target.install = r.request.target.install.clone();
    let params = json!(request);
    assert!(
        !mac.send(action::PROVIDER_TEMPLATE_INSPECT, &request, params)
            .ok
    );

    let work = Uuid::new_v4();
    let run = Run {
        refresh: r.clone(),
        work: Some(work),
        verify: None,
        delivery: None,
        owner: 501,
        stage: Stage::Preparing,
    };
    let name = run.name("work");
    mac.disks.borrow_mut().insert(
        name.clone(),
        Disk {
            id: work,
            ..Default::default()
        },
    );
    run.save(mac.dir.path()).unwrap();
    let cleaned = mac.reconcile(&r);
    assert!(cleaned.ok, "{cleaned:?}");
    assert_eq!(cleaned.output["refresh"], json!(r));
    assert_eq!(cleaned.output["cleanup_confirmed"], true);
    assert_eq!(cleaned.output["verified_and_promoted"], false);
    assert!(allow_task(mac.dir.path()).is_ok());
    assert!(!mac.disks.borrow().contains_key(&name));
    assert!(mac.disks.borrow().contains_key(GOLD));
    assert!(!mac.events.borrow().contains(&"boot".to_owned()));
}

#[test]
fn mac_provider_template_promotes_after_clean_fresh_boot_and_repeat_is_unchanged() {
    let mac = Mac::new();
    let profile = mac.dir.path().join(".zshenv");
    fs::write(&profile, "export OWN=1\n").unwrap();
    assert_eq!(mac.verified(), None);
    let r = mac.admit();
    let result = mac.refresh(&r);
    assert!(result.ok, "{result:?}");
    assert_eq!(result.output["verified_and_promoted"], true);
    let approved = approved().digest();
    assert_eq!(mac.verified(), Some(approved.clone()));
    assert_eq!(result.output["cleanup_confirmed"], true);
    assert_eq!(
        mac.events.take(),
        [
            "boot", "unpack", "codesign", "install", "remove", "scrub", "stop", "inherit", "boot",
            "unpack", "codesign", "verify", "remove", "stop", "delete", "rename", "rename"
        ]
    );
    assert_eq!(mac.templates().names, [GOLD]);
    let replay = mac.reconcile(&r);
    assert!(replay.ok);
    assert_eq!(replay.output, result.output);
    let active = mac.disks.borrow()[GOLD].id;
    assert_ne!(active, r.template_id);
    assert!(
        mac.disks
            .borrow()
            .values()
            .any(|d| d.id == r.template_id && !d.running)
    );
    assert_eq!(fs::read_to_string(&profile).unwrap(), "export OWN=1\n");
    assert!(mac.refresh(&mac.admit()).ok);
    assert_eq!(mac.disks.borrow()[GOLD].id, active);
    assert_eq!(mac.disks.borrow().len(), 2);
    assert_eq!(fs::read_to_string(&profile).unwrap(), "export OWN=1\n");
    assert!(!mac.events.borrow().iter().any(|s| s == "rename"));
    assert_eq!(mac.verified(), Some(approved.clone()));

    // The Hub goes back to an earlier set. A failed refresh proves nothing for it, a verified one does.
    let mut earlier = ApprovedSet::core();
    earlier.claude.version = "0.0.1".into();
    mac.approved.replace(earlier.clone());
    mac.fault.set("install");
    assert!(!mac.refresh(&mac.admit()).ok);
    assert_eq!(mac.verified(), Some(approved));
    assert_eq!(mac.disks.borrow()[GOLD].id, active);
    mac.fault.set("");
    let result = mac.refresh(&mac.admit());
    assert!(result.ok, "{result:?}");
    assert_eq!(mac.verified(), Some(earlier.digest()));
    let disks = mac.disks.borrow();
    assert_ne!(disks[GOLD].id, active);
    assert_eq!(disks[GOLD].installed, Some(earlier.digest()));
}

#[test]
fn mac_provider_template_failed_phases_restore_previous_and_never_overlap() {
    for fault in [
        "race",
        "posture",
        "install",
        "still-running",
        "version",
        "readiness",
        "identity",
        "rename",
        "cancel",
    ] {
        let mac = Mac::new();
        let r = mac.admit();
        mac.fault.set(fault);
        let result = mac.refresh(&r);
        assert!(!result.ok, "{fault}");
        assert_eq!(
            result.output["cleanup_confirmed"], true,
            "{fault}: {result:?}"
        );
        assert_eq!(mac.disks.borrow().len(), 1);
        assert_eq!(mac.disks.borrow()[GOLD].id, r.template_id);
        let boots = mac.events.borrow().iter().filter(|s| *s == "boot").count();
        assert_eq!(
            boots,
            match fault {
                "race" | "posture" => 0,
                "install" | "still-running" | "cancel" => 1,
                _ => 2,
            },
            "{fault}"
        );
    }
}

#[test]
fn mac_provider_template_names_the_failing_step_and_leaves_no_delivery() {
    let mut reasons = std::collections::BTreeSet::new();
    for (fault, reason) in [
        ("copy", "cannot copy the agent app to the guest"),
        ("unpack", "cannot unpack the agent app in the guest"),
        (
            "signature",
            "the agent app failed its signature check in the guest",
        ),
        ("killed", "the agent was killed in the guest"),
        ("timeout", "the agent did not finish in the guest"),
        ("panic", "the agent failed in the guest"),
        ("install", ProviderFailure::Install.reason()),
        ("conn", ProviderFailure::ConnServer.reason()),
        ("version", ProviderFailure::Version.reason()),
    ] {
        let mac = Mac::new();
        let r = mac.admit();
        mac.fault.set(fault);
        let result = mac.refresh(&r);
        let error = result.error.as_ref().unwrap();
        assert_eq!(
            result.error_code.as_deref(),
            Some("provider_template.failed")
        );
        assert!(error.ends_with(reason), "{fault}: {error}");
        assert!(reasons.insert(reason));
        assert_eq!(result.output["cleanup_confirmed"], true, "{fault}");
        assert_eq!(mac.disks.borrow().len(), 1);
        assert_eq!(mac.disks.borrow()[GOLD].id, r.template_id);
        let events = mac.events.borrow();
        let removed = events.iter().rposition(|e| e == "remove");
        assert!(removed.is_some() && removed < events.iter().rposition(|e| e == "stop"));
        if fault == "signature" {
            assert!(!events.iter().any(|e| e == "install"));
        }
    }
}

#[test]
fn mac_provider_template_survives_one_failed_removal() {
    let mac = Mac::new();
    let r = mac.admit();
    mac.fault.set("remove-once");
    let result = mac.refresh(&r);
    assert!(result.ok, "{result:?}");
    assert!(mac.delivered().is_empty());
}

#[test]
fn mac_provider_template_never_stops_a_clone_that_still_holds_the_app() {
    let mac = Mac::new();
    let r = mac.admit();
    mac.fault.set("remove");
    let held = |result: ActionResult| {
        assert!(!result.ok);
        assert_eq!(result.output["cleanup_confirmed"], false);
        assert_eq!(result.output["running_clones"], 1);
        assert_eq!(mac.delivered().len(), 2);
        assert!(!mac.events.borrow().iter().any(|e| e == "stop"));
        assert!(allow_task(mac.dir.path()).is_err());
    };
    held(mac.refresh(&r));
    held(mac.reconcile(&r));
    // The next readback clears the clone first, now that VMPal answers again.
    mac.fault.set("");
    mac.events.take();
    let result = mac.reconcile(&r);
    assert!(result.ok, "{result:?}");
    assert_eq!(result.output["verified_and_promoted"], false);
    assert_eq!(mac.events.take(), ["remove", "stop", "delete"]);
    assert_eq!(mac.disks.borrow().len(), 1);
    assert_eq!(mac.disks.borrow()[GOLD].id, r.template_id);
}

#[test]
fn mac_provider_template_restart_clears_an_interrupted_delivery_before_the_stop() {
    for (fault, left) in [("crash-copy", 1), ("crash-install", 2), ("crash-verify", 2)] {
        for resuming in [true, false] {
            let mac = Mac::new();
            let r = mac.admit();
            mac.fault.set(fault);
            // The unwind stands in for the host agent's exit: only what is on disk survives it.
            std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| mac.refresh(&r))).unwrap_err();
            assert_eq!(mac.delivered().len(), left, "{fault}");
            assert_eq!(mac.disks.borrow().values().filter(|d| d.running).count(), 1);
            mac.fault.set("");
            mac.events.take();
            let result = if resuming {
                let id = r.request.operation_id;
                let order = format!("{id}.provider-template.refresh.refresh");
                mac.worker(&order).dispatch(
                    ActionRequest {
                        id,
                        kind: action::PROVIDER_TEMPLATE_REFRESH.into(),
                        params: json!(r),
                    },
                    true,
                )
            } else {
                mac.reconcile(&r)
            };
            assert_eq!(result.output["cleanup_confirmed"], true, "{result:?}");
            assert_eq!(result.output["verified_and_promoted"], false);
            assert_eq!(mac.events.borrow()[..3], ["remove", "stop", "delete"]);
            assert!(mac.delivered().is_empty());
            assert_eq!(mac.disks.borrow().len(), 1);
            assert_eq!(mac.disks.borrow()[GOLD].id, r.template_id);
        }
    }
}

#[test]
fn mac_provider_template_guest_failures_have_distinct_codes_and_reasons() {
    let mut reasons = std::collections::BTreeSet::new();
    for failure in ProviderFailure::ALL {
        let code = i32::from(failure.code());
        assert_eq!(ProviderFailure::from_code(code), Some(failure));
        assert!(reasons.insert(guest_failure(Some(code))));
    }
    assert_ne!(guest_failure(Some(255)), guest_failure(Some(137)));
    for code in [None, Some(1), Some(101), Some(124), Some(137)] {
        assert!(!reasons.contains(guest_failure(code)));
    }
}

#[test]
fn mac_provider_template_outside_a_signed_app_makes_no_clone() {
    let mut mac = Mac::new();
    mac.exe = mac.host.path().join("bin/orbit-agent");
    fs::create_dir(mac.host.path().join("bin")).unwrap();
    fs::write(&mac.exe, "agent").unwrap();
    let r = mac.admit();
    let result = mac.refresh(&r);
    assert!(result.error.as_ref().unwrap().ends_with(NOT_SIGNED_APP));
    assert_eq!(result.output["cleanup_confirmed"], true);
    assert!(mac.events.borrow().is_empty());
    assert_eq!(mac.disks.borrow().len(), 1);
    // This test binary is no signed app either, so the real host refuses it before it runs any tool.
    assert_eq!(SystemHost::new(None).agent_archive(), Err(NOT_SIGNED_APP));
}

#[test]
fn mac_provider_template_holds_capacity_until_uuid_checked_cleanup() {
    for fault in ["cleanup", "delete"] {
        let mac = Mac::new();
        let r = mac.admit();
        mac.fault.set(fault);
        let result = mac.refresh(&r);
        assert!(!result.ok);
        assert_eq!(result.output["cleanup_confirmed"], false);
        assert_eq!(
            result.output["running_clones"],
            u32::from(fault == "cleanup")
        );
        assert!(allow_task(mac.dir.path()).is_err());
        let name = mac
            .disks
            .borrow()
            .keys()
            .find(|n| *n != GOLD)
            .unwrap()
            .clone();
        let owned = mac.disks.borrow_mut().remove(&name).unwrap();
        mac.disks.borrow_mut().insert(
            name.clone(),
            Disk {
                id: Uuid::new_v4(),
                ..Default::default()
            },
        );
        mac.fault.set("");
        mac.events.take();
        assert!(!mac.reconcile(&r).ok);
        assert!(mac.disks.borrow().contains_key(&name));
        assert!(allow_task(mac.dir.path()).is_err());
        mac.disks.borrow_mut().insert(name, owned);
        assert!(mac.reconcile(&r).ok);
        assert!(allow_task(mac.dir.path()).is_ok());
        assert_eq!(mac.disks.borrow().len(), 1);
        assert!(!mac.events.borrow().iter().any(|s| s == "boot"));
        assert!(!mac.refresh(&r).ok);
    }
}

#[test]
fn mac_provider_template_recovers_both_rename_boundaries_without_boot() {
    for committed in [false, true] {
        let mac = Mac::new();
        let refresh = mac.admit();
        let work = Uuid::new_v4();
        let run = Run {
            refresh,
            work: Some(work),
            verify: Some(Uuid::new_v4()),
            delivery: None,
            stage: Stage::Promoting,
            owner: 501,
        };
        run.save(mac.dir.path()).unwrap();
        let old = mac.disks.borrow_mut().remove(GOLD).unwrap();
        mac.disks.borrow_mut().insert(run.name("previous"), old);
        mac.disks.borrow_mut().insert(
            if committed {
                GOLD.into()
            } else {
                run.name("work")
            },
            Disk {
                id: work,
                ..Default::default()
            },
        );
        let result = mac.reconcile(&run.refresh);
        assert!(result.ok);
        assert_eq!(result.output["verified_and_promoted"], committed);
        assert_eq!(
            mac.disks.borrow()[GOLD].id,
            if committed {
                work
            } else {
                run.refresh.template_id
            }
        );
        assert_eq!(mac.templates().names, [GOLD]);
        assert!(!mac.events.borrow().iter().any(|s| s == "boot"));
    }
}
