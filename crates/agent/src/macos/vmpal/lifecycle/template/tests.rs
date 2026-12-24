use super::super::{CONN_READY_SCRIPT, GUEST_INSTANCE_FILE, Templates, vm_templates};
use super::*;
use crate::macos::vmpal::fake::{exit_error, ok};
use orbit_proto::provider_template::{Install, Target as Template};
use serde_json::Value;
use std::cell::{Cell, RefCell};
use std::collections::HashMap;

#[derive(Clone, Default)]
struct Disk {
    id: Uuid,
    running: bool,
    shared: bool,
    installed: bool,
    scrubbed: bool,
}

struct Mac {
    dir: tempfile::TempDir,
    disks: RefCell<HashMap<String, Disk>>,
    events: RefCell<Vec<String>>,
    fault: Cell<&'static str>,
    cancel: AtomicBool,
}

const GOLD: &str = "nick-vm";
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
            "Library/LaunchAgents/com.nckrtl.conn-server.plist",
            GUEST_INSTANCE_FILE,
            GUEST_MODEL_ENV,
            ".codex/config.toml",
            ".orbit/remote-control/instance.json",
        ] {
            fs::write(home.join(file), "synthetic-private").unwrap();
        }
        Self {
            dir,
            disks: RefCell::new(HashMap::from([(
                GOLD.into(),
                Disk {
                    id: Uuid::new_v4(),
                    ..Default::default()
                },
            )])),
            events: RefCell::default(),
            fault: Cell::new(""),
            cancel: AtomicBool::new(false),
        }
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
                install: Install::ProviderClis(Box::new(
                    orbit_proto::provider_cli::ApprovedSet::core(),
                )),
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
    fn run(&self, cmd: &VmpalCommand) -> Result<CmdOutput, String> {
        use VmpalCommand::*;
        let mut vms = self.disks.borrow_mut();
        let fail = || exit_error("synthetic-private");
        let fault = self.fault.get();
        let event = |s: &str| self.events.borrow_mut().push(s.into());
        match cmd {
            List => {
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
                    assert!(disk.scrubbed && disk.installed);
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
                    "/usr/bin/env" => {
                        assert!(command.iter().any(|a| a.starts_with("HTTPS_PROXY=http://")));
                        if command.last().unwrap() == "install" {
                            event("install");
                            if fault == "install" || fault == "cleanup" {
                                return fail();
                            }
                            if fault == "cancel" {
                                self.cancel.store(true, Ordering::Release);
                            }
                            let changed = !disk.installed;
                            disk.installed = true;
                            return ok(if changed { "updated" } else { "verified" });
                        }
                        event("verify");
                        assert!(disk.installed && disk.scrubbed);
                        return if fault == "version" {
                            fail()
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
                                ".orbit/remote-control",
                            ] {
                                assert!(!home.join(file).exists());
                            }
                            event("scrub");
                            disk.scrubbed = true;
                        } else if command[2] == CONN_RESTART_SCRIPT {
                            fs::write(home.join("state/environment-id"), "synthetic-private")
                                .unwrap();
                        }
                    }
                    "/bin/chmod" | "/bin/rm" => {}
                    _ => panic!("unexpected guest command"),
                }
            }
            Stop { name, force } => {
                assert_ne!(name, GOLD);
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
    fn copy_in(&self, name: &str, path: &str, bytes: &[u8]) -> Result<CmdOutput, String> {
        assert!(self.disks.borrow()[name].running);
        if path.starts_with("orbit-proxy-") {
            assert_eq!(bytes, proxy_environment().as_bytes());
            fs::write(self.dir.path().join(path), bytes).unwrap();
        } else {
            assert!(path.starts_with("orbit-provider-"));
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
    mac.disks
        .borrow_mut()
        .insert("orbit-task-42".into(), Disk::default());
    assert!(!mac.refresh(&r).ok);
    mac.disks.borrow_mut().remove("orbit-task-42");
    let ports = crate::macos::vmpal::Ports::new(mac.dir.path());
    ports.begin_teardown(42).unwrap();
    assert!(!mac.refresh(&r).ok);
    ports.release(42).unwrap();
    mac.disks.borrow_mut().get_mut(GOLD).unwrap().id = Uuid::new_v4();
    assert!(!mac.refresh(&r).ok);
    assert!(mac.events.borrow().is_empty());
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
    assert_eq!(mac.verified(), None);
    let r = mac.admit();
    let result = mac.refresh(&r);
    assert!(result.ok, "{result:?}");
    assert_eq!(result.output["verified_and_promoted"], true);
    let approved = orbit_proto::provider_cli::ApprovedSet::core().digest();
    assert_eq!(mac.verified(), Some(approved.clone()));
    assert_eq!(result.output["cleanup_confirmed"], true);
    assert_eq!(
        mac.events.take(),
        [
            "boot", "install", "scrub", "stop", "inherit", "boot", "verify", "stop", "delete",
            "rename", "rename"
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
    let profile = fs::read_to_string(mac.dir.path().join(".zshenv")).unwrap();
    assert!(profile.contains("export HTTP_PROXY=") && profile.contains("export NO_PROXY="));
    assert!(mac.refresh(&mac.admit()).ok);
    assert_eq!(mac.disks.borrow()[GOLD].id, active);
    assert_eq!(mac.disks.borrow().len(), 2);
    assert_eq!(
        fs::read_to_string(mac.dir.path().join(".zshenv")).unwrap(),
        profile
    );
    assert!(!mac.events.borrow().iter().any(|s| s == "rename"));
    assert_eq!(mac.verified(), Some(approved.clone()));

    // The Hub goes back to an earlier set. A failed refresh proves nothing for it, a verified one does.
    let mut request = mac.request();
    let mut earlier = orbit_proto::provider_cli::ApprovedSet::core();
    earlier.claude.version = "0.0.1".into();
    request.target.install = Install::ProviderClis(Box::new(earlier.clone()));
    let back = |request: &Inspect| {
        let inspection = mac.send(action::PROVIDER_TEMPLATE_INSPECT, request, json!(request));
        assert!(inspection.ok, "{inspection:?}");
        let inspection: Inspection = serde_json::from_value(inspection.output).unwrap();
        mac.refresh(&inspection.refresh)
    };
    mac.fault.set("install");
    assert!(!back(&request).ok);
    assert_eq!(mac.verified(), Some(approved));
    mac.fault.set("");
    request.operation_id = Uuid::new_v4();
    assert!(back(&request).ok);
    assert_eq!(mac.verified(), Some(earlier.digest()));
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
