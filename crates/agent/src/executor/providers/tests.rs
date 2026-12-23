use super::*;
use crate::executor::{converge::converge_with_hooks, tests::ctx};
use host::{Account, Descriptor};
use orbit_proto::station::{HostStationPending, StationIdentity, StationPin};
use runtime::tests::native_stub;
use serde_json::{Value, json};
use std::os::unix::fs::symlink;
use std::{
    cell::{Cell, RefCell},
    io::{BufRead as _, BufReader, Read as _, Write as _},
    net::{TcpListener, TcpStream},
    os::unix::fs::PermissionsExt as _,
    process::Command,
};

fn fixtures(dir: &Path) -> [Pin; 4] {
    let cache = dir.join("cache");
    fs::create_dir_all(&cache).unwrap();
    Target::LinuxX64.pins().map(|mut pin| {
        let src = dir.join(pin.cli.folder());
        let archive = dir.join("archive");
        let v = pin.version;
        match pin.cli {
            provider_cli::AgentCli::Claude => {
                native_stub(
                    &src.join("package/claude"),
                    &format!("echo '{v} (Claude Code)'"),
                );
                let manifest = json!({
                    "version":v, "name":"@anthropic-ai/claude-code-linux-x64",
                    "os":["linux"], "cpu":["x64"]
                });
                fs::write(src.join("package/package.json"), manifest.to_string()).unwrap();
            }
            provider_cli::AgentCli::Codex => {
                let target = "x86_64-unknown-linux-musl";
                native_stub(&src.join("bin/codex"), &format!("echo 'codex-cli {v}'"));
                for file in [
                    "bin/codex-exec-server",
                    "bin/codex-code-mode-host",
                    "codex-path/rg",
                    "codex-resources/bwrap",
                    "codex-resources/voice/bin/codex-voice-host",
                ] {
                    let path = src.join(file);
                    fs::create_dir_all(path.parent().unwrap()).unwrap();
                    fs::copy("/bin/true", path).unwrap();
                }
                let manifest = json!({
                    "version":v, "target":target, "entrypoint":"bin/codex",
                    "execServer":"bin/codex-exec-server", "pathDir":"codex-path",
                    "resourcesDir":"codex-resources"
                });
                fs::write(src.join("codex-package.json"), manifest.to_string()).unwrap();
                let voice = json!({"appVersion":v,"appTarget":target});
                fs::write(
                    src.join("codex-resources/voice/manifest.json"),
                    voice.to_string(),
                )
                .unwrap();
            }
            provider_cli::AgentCli::Agy => {
                native_stub(&src.join("antigravity"), &format!("echo {v}"))
            }
            provider_cli::AgentCli::Grok => native_stub(&archive, &format!("echo grok {v}")),
        }
        if pin.cli != provider_cli::AgentCli::Grok {
            assert!(
                Command::new("tar")
                    .arg("-czf")
                    .arg(&archive)
                    .arg("-C")
                    .arg(&src)
                    .arg(".")
                    .status()
                    .unwrap()
                    .success()
            )
        }
        let hash = orbit_agent_tools::agent_install::runtime::sha256_file(&archive).unwrap();
        fs::rename(archive, cache.join(&hash)).unwrap();
        pin.artifact.sha256 = hash.leak();
        pin
    })
}

pub(super) struct Absent;
impl HostSystem for Absent {
    fn descriptors(&self) -> Vec<Result<Descriptor, String>> {
        Vec::new()
    }
    fn account(&self, _: &str) -> Result<Account, String> {
        unreachable!()
    }
    fn executable(&self, _: &Path) -> bool {
        unreachable!()
    }
    fn environment_id(&self, _: &Path) -> Result<Option<String>, String> {
        unreachable!()
    }
}

struct Fixture {
    dir: tempfile::TempDir,
    units: RefCell<Vec<Descriptor>>,
    process: RefCell<Process>,
    restarts: Cell<usize>,
    reloads: Cell<usize>,
    failure: Cell<&'static str>,
    recovery: Cell<usize>,
    account: Account,
    pins: [Pin; 4],
    listener: TcpListener,
    process_args: Option<String>,
}

impl HostSystem for Fixture {
    fn descriptors(&self) -> Vec<Result<Descriptor, String>> {
        self.units.borrow().iter().cloned().map(Ok).collect()
    }
    fn account(&self, _: &str) -> Result<Account, String> {
        Ok(self.account.clone())
    }
    fn executable(&self, path: &Path) -> bool {
        path.is_file()
    }
    fn environment_id(&self, _: &Path) -> Result<Option<String>, String> {
        Ok(Some("fixture".into()))
    }
}

impl Manager for Fixture {
    fn startup_timeout(&self) -> Duration {
        Duration::ZERO
    }
    fn inspect(&self, service: &Station) -> Result<Option<Running>, &'static str> {
        if fs::remove_file(self.dir.path().join("replaced")).is_ok() {
            self.process.borrow_mut().pid += 1;
        }
        let p = self.process.borrow();
        if p.pid == 0 {
            return Ok(None);
        }
        if service.station.binary.ends_with("current/conn-server") {
            let dir = self.dir.path().join("proc").join(p.pid.to_string());
            fs::create_dir_all(&dir).unwrap();
            let exe = dir.join("exe");
            if exe.is_symlink() {
                fs::remove_file(&exe).unwrap();
            }
            symlink(&p.binary, exe).unwrap();
            let args = self
                .process_args
                .clone()
                .unwrap_or_else(|| format!("--port\0{}", p.bind.1));
            fs::write(dir.join("cmdline"), format!("conn-server\0serve\0{args}\0")).unwrap();
            fs::write(
                dir.join("environ"),
                format!(
                    "T3CODE_HOST={}\0T3CODE_PORT={}\0PATH={}\0SHELL={}\0ORBIT_CONN_SHELL={}\0",
                    p.bind.0.unwrap(),
                    p.bind.1,
                    p.path,
                    p.shell,
                    p.original_shell.as_deref().unwrap_or("/bin/bash")
                ),
            )
            .unwrap();
            if self.failure.get() == "environ" {
                fs::remove_file(dir.join("environ")).unwrap();
            }
            if self.failure.get() == "exe" {
                fs::remove_file(dir.join("exe")).unwrap();
            }
            return read_process(service, p.pid, &dir, false).map(Some);
        }
        Ok(Some(Running {
            binary: p.binary.clone(),
            checked: Ok(p.clone()),
        }))
    }
    fn control(&self, s: &Station, args: &[&str]) -> Result<String, &'static str> {
        match args {
            ["daemon-reload"] => self.reloads.set(self.reloads.get() + 1),
            [action @ ("try-restart" | "restart"), SYSTEMD_UNIT]
                if s.station.binary.ends_with("current/conn-server") =>
            {
                let mut p = self.process.borrow_mut();
                let previous = p.pid;
                p.pid = 100 + self.restarts.get() as u32;
                p.binary = s.station.binary.canonicalize().unwrap();
                if *action == "restart" {
                    self.recovery.set(self.recovery.get() + 1);
                    assert!(p.binary.ends_with(format!("{LEGACY}/conn-server")));
                    if self.failure.get() == "rollback" {
                        p.pid = 0;
                        return Err(UNAVAILABLE);
                    }
                } else {
                    self.restarts.set(self.restarts.get() + 1);
                    match self.failure.get() {
                        "restart" | "rollback" => {
                            p.pid = 0;
                            return Err(UNAVAILABLE);
                        }
                        "startup" => p.pid = 0,
                        "identity" => p.binary = "/wrong/conn-server".into(),
                        "pid" => p.pid = previous,
                        _ => {}
                    }
                }
            }
            ["try-restart", SYSTEMD_UNIT] => {
                self.restarts.set(self.restarts.get() + 1);
                let scope = if s.user { "user" } else { "system" };
                let folder = self.dir.path().join(scope).join("conn-server.service.d");
                let config = fs::read_to_string(folder.join("99-orbit-provider.conf"))
                    .unwrap()
                    .replace("%U", &self.account.uid.to_string());
                let d = host::parse_systemd_unit(
                    &s.station.source,
                    &format!("[Service]\nExecStart=/bin/true\n{config}"),
                    None,
                    &|path| fs::read_to_string(path).ok(),
                )
                .unwrap();
                let mut p = self.process.borrow_mut();
                for (key, value) in d.environment {
                    match key.as_str() {
                        "PATH" => p.path = value,
                        "SHELL" => p.shell = value,
                        "ORBIT_CONN_SHELL" => p.original_shell = Some(value),
                        _ => panic!("unexpected setting"),
                    }
                }
                p.pid += 1;
            }
            _ => panic!("unexpected service change"),
        }
        Ok(String::new())
    }
}

impl Fixture {
    fn new(user: bool) -> Self {
        // The host installer refuses group-writable cache and runtime directories.
        crate::standard_test_umask();
        let dir = tempfile::tempdir().unwrap();
        let base = dir.path();
        fs::create_dir(base.join("proc")).unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let bind = (
            Some(Ipv4Addr::LOCALHOST),
            listener.local_addr().unwrap().port(),
        );
        let account = Account {
            name: "fixture".into(),
            home: base.into(),
            uid: rustix::process::geteuid().as_raw(),
            gid: rustix::process::getegid().as_raw(),
        };
        let cli = base.join("fixture-cli");
        fs::write(
            &cli,
            r#"#!/bin/sh
if [ "$1" = --version ]; then echo station; exit 0; fi
[ "$3" = issue ] || exit 1
if [ -f "$HOME/replace" ]; then mv "$HOME/replace" "$HOME/replaced"; fi
if [ -f "$HOME/refuse" ]; then echo synthetic-private >&2; exit 1; fi
echo '{"sessionId":"00000000-0000-0000-0000-000000000001","token":"synthetic-private"}'
"#,
        )
        .unwrap();
        fs::set_permissions(&cli, fs::Permissions::from_mode(0o755)).unwrap();
        let shadow = base.join(".vite-plus/bin");
        native_stub(&shadow.join("codex"), "echo shadow");
        let path = format!("{}:/user/shims:/usr/bin:/bin", shadow.display());
        let shell = base.join("fixture-shell");
        fs::write(
            &shell,
            format!(
                r#"#!/bin/sh
[ "$1" = -ilc ] || exit 1
export PATH={path}
exec /bin/sh -c "$2"
"#
            ),
        )
        .unwrap();
        fs::set_permissions(&shell, fs::Permissions::from_mode(0o755)).unwrap();
        let unit = host::parse_systemd_unit(
            &base.join(SYSTEMD_UNIT),
            &format!(
                "[Service]\nEnvironment=PATH={path}\nExecStart={} serve --port {}\n",
                cli.display(),
                listener.local_addr().unwrap().port()
            ),
            user.then_some(&account),
            &|_| None,
        )
        .unwrap();
        let pins = fixtures(base);
        Self {
            dir,
            listener,
            process_args: None,
            account,
            units: RefCell::new(vec![unit]),
            process: RefCell::new(Process {
                pid: 42,
                binary: cli,
                bind,
                path,
                shell: shell.display().to_string(),
                original_shell: None,
                needs_reload: false,
            }),
            pins,
            restarts: Cell::new(0),
            reloads: Cell::new(0),
            failure: Cell::new(""),
            recovery: Cell::new(0),
        }
    }
    fn host(&self) -> Host<'_> {
        let dir = self.dir.path();
        Host {
            opt: dir,
            wireguard: Box::new(|| None),
            root: dir.join("runtime").display().to_string(),
            cache: dir.join("cache").display().to_string(),
            pending: dir.join("pending"),
            systemd: dir.into(),
            host: self,
            manager: self,
            pins: self.pins,
            inspect: runtime::Inspect {
                proc_root: dir.join("proc"),
                incus_dir: dir.join("incus"),
                incus_socket: dir.join("socket"),
            },
        }
    }
    fn converge(&self, roles: &[&str], expected: &[&str]) -> (Value, Vec<bool>) {
        self.order(roles, expected, None)
    }
    fn order(
        &self,
        roles: &[&str],
        expected: &[&str],
        pin: Option<&StationPin>,
    ) -> (Value, Vec<bool>) {
        self.serve(expected, || {
            let mut ctx = ctx();
            ctx.roles.state = self.dir.path().join("state").display().to_string();
            let host = self.host();
            let mut guests = Vec::new();
            let out = converge_with_hooks(
                &host,
                &ctx,
                &json!({"roles":roles,"provider_cli":host.needs_work(),"station":pin,"host_station":pin.is_some()}),
                || Ok(()),
                |_, _| unreachable!(),
                |_, _| Ok(()),
                |_, _, _, run| {
                    run.providers(&host.root, &host.cache, host.pins)?;
                    Ok(vec![])
                },
                |settings,node,key| {
                    let mut state=crate::observer::state::observe(settings,node,key);
                    if pin.is_some() {
                        let observation = state.station_observation.as_mut().unwrap();
                        observation.host = host.observe_station().unwrap();
                        observation.host_absent = observation.host.is_none();
                    }
                    state
                },
                |_, _, changed, _| {
                    guests.push(
                        changed
                            != crate::executor::instance::RuntimeChange::AppDev {
                                cli_changed: false,
                            },
                    );
                    Ok(Default::default())
                },
            )
            .unwrap();
            assert!(!out.to_string().contains("synthetic-private"));
            (out, guests)
        })
    }

    fn serve<T>(&self, expected: &[&str], action: impl FnOnce() -> T) -> T {
        let listener = self.listener.try_clone().unwrap();
        let done = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let finished = done.clone();
        let expected = expected.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        let server = std::thread::spawn(move || {
            let mut steps = expected.into_iter();
            loop {
                let (stream, _) = listener.accept().unwrap();
                if finished.load(std::sync::atomic::Ordering::Acquire) {
                    assert_eq!(steps.next(), None);
                    break;
                }
                respond(stream, &steps.next().expect("unexpected request"));
            }
        });
        let result = action();
        // An early return must fail the outstanding expectation instead of
        // leaving the test blocked in accept.
        done.store(true, std::sync::atomic::Ordering::Release);
        drop(TcpStream::connect(self.listener.local_addr().unwrap()).unwrap());
        server.join().unwrap();
        result
    }
}

fn respond(stream: TcpStream, step: &str) {
    let mut reader = BufReader::new(stream);
    let mut request = String::new();
    while !request.ends_with("\r\n\r\n") {
        assert_ne!(reader.read_line(&mut request).unwrap(), 0)
    }
    if !matches!(step, "env" | "health" | "unhealthy" | "wrong-env") {
        assert!(request.contains("Authorization: Bearer synthetic-private"))
    }
    let body = match step {
        "health" | "unhealthy" => {
            assert!(request.starts_with("GET /health "));
            json!({"status":if step=="health" {"ok"} else {"error"},"server":"conn-server"})
        }
        "wrong-env" => json!({"environmentId":"other"}),
        "archived" => {
            json!({"snapshotSequence":7,"threads":[],"archivedThreads":[{"id":"one","status":"idle"}]})
        }
        "invalid" => json!({"snapshotSequence":7,"threads":"synthetic-private"}),
        "env" => {
            assert!(request.starts_with("GET /.well-known"));
            json!({"environmentId":"fixture"})
        }
        "logout" => {
            assert!(request.starts_with("POST /api/auth/logout"));
            json!({})
        }
        "active" | "shell" => {
            assert!(request.starts_with("GET /api/orchestration/shell "));
            let status = if step == "active" { "running" } else { "idle" };
            json!({
                "snapshotSequence":7,
                "threads":[{"id":"one","status":status}],
                "archivedThreads":[]
            })
        }
        "running" | "stopped" | "queued" => {
            assert!(request.starts_with("GET /api/orchestration/threads/one "));
            let (session, run) = if step == "queued" {
                ("stopped", "queued")
            } else {
                (step, "completed")
            };
            json!({"snapshotSequence":7,"projection":{
                "thread":{"id":"one"}, "providerSessions":[{"status":session}],
                "runs":[{"status":run}]
            }})
        }
        "refused" => {
            reader
                .get_mut()
                .write_all(b"HTTP/1.1 403 Forbidden\r\n\r\nsynthetic-private")
                .unwrap();
            return;
        }
        "ws" | "stale" => {
            assert!(request.starts_with("GET /ws?"));
            reader
                .get_mut()
                .write_all(b"HTTP/1.1 101 Switching Protocols\r\n\r\n")
                .unwrap();
            let mut tags = vec!["server.getConfig", "server.refreshProviders"];
            if step == "stale" {
                tags.push("server.refreshProviders");
            }
            let version = if step == "stale" {
                "0.0.0"
            } else {
                orbit_agent::pins::CODEX_VERSION
            };
            for tag in tags {
                let mut head = [0; 6];
                reader.read_exact(&mut head).unwrap();
                let mut data = vec![0; usize::from(head[1] & 127)];
                reader.read_exact(&mut data).unwrap();
                for (i, b) in data.iter_mut().enumerate() {
                    *b ^= head[2 + i % 4]
                }
                let req: Value = serde_json::from_slice(&data).unwrap();
                assert_eq!(req["tag"], tag);
                let providers = json!([{
                    "driver":"codex", "instanceId":"codex", "enabled":true,
                    "installed":true, "version":version
                }]);
                let reply = json!({
                    "_tag":"Exit", "requestId":req["id"],
                    "exit":{"_tag":"Success","value":{"providers":providers}}
                })
                .to_string();
                let mut buf = vec![0x81, 126];
                buf.extend_from_slice(&(reply.len() as u16).to_be_bytes());
                buf.extend_from_slice(reply.as_bytes());
                reader.get_mut().write_all(&buf).unwrap();
            }
            return;
        }
        _ => panic!("unexpected step"),
    };
    let body = body.to_string();
    write!(
        reader.get_mut(),
        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n{body}",
        body.len()
    )
    .unwrap();
}

const ADOPT: &[&str] = &[
    "env", "shell", "stopped", "shell", "logout", "env", "ws", "logout",
];

#[test]
fn provider_cli_host_standalone_adopts_only_after_authenticated_idle_then_repairs_without_restart()
{
    let f = Fixture::new(true);
    let host = f.host();
    for steps in [
        &["env", "active", "logout"][..],
        &["env", "refused", "logout"],
        &["env", "shell", "running", "logout"],
        &["env", "shell", "queued", "logout"],
        &["env", "shell", "stopped", "active", "logout"],
    ] {
        let (out, guests) = f.converge(&[], steps);
        assert!(guests.is_empty());
        assert_eq!(out["provider_cli_problem"], BUSY);
        assert_eq!(f.restarts.get(), 0);
        assert!(host.needs_work());
    }
    assert!(f.converge(&[], ADOPT).0["provider_cli_problem"].is_null());
    assert_eq!(f.restarts.get(), 1);
    assert!(!host.needs_work());
    let root = Path::new(&host.root);
    assert!(!root.join("php").exists());
    let p = f.process.borrow().clone();
    assert!(
        p.path
            .ends_with("/.vite-plus/bin:/user/shims:/usr/bin:/bin")
    );
    let output = Command::new(&p.shell)
        .env_clear()
        .env("PATH", &p.path)
        .env("ORBIT_CONN_SHELL", p.original_shell.as_ref().unwrap())
        .args(["-ilc", "codex --version"])
        .output()
        .unwrap();
    assert_eq!(
        String::from_utf8_lossy(&output.stdout).trim(),
        format!("codex-cli {}", orbit_agent::pins::CODEX_VERSION)
    );
    for pin in f.pins {
        let out = Command::new(pin.cli.folder())
            .env_clear()
            .env("PATH", &p.path)
            .arg("--version")
            .output()
            .unwrap();
        assert!(String::from_utf8_lossy(&out.stdout).contains(pin.version));
    }
    assert!(f.converge(&[], &[]).0["provider_cli_problem"].is_null());
    assert_eq!(f.reloads.get(), 1);
    fs::remove_file(root.join("bin/agy")).unwrap();
    assert!(host.needs_work());
    let out = f.converge(&[], &["env", "refused", "logout"]).0;
    assert_eq!(out["provider_cli_problem"], PENDING);
    assert!(host.needs_work());
    assert!(f.converge(&[], &["env", "ws", "logout"]).0["provider_cli_problem"].is_null());
    assert!(!host.needs_work());
    assert_eq!(f.restarts.get(), 1);
}

#[test]
fn provider_cli_host_system_colocation_partial_refresh_and_ambiguous_discovery() {
    let mut f = Fixture::new(false);
    let (out, guests) = f.converge(&["app-dev", "app-prod"], ADOPT);
    assert!(out["provider_cli_problem"].is_null());
    assert_eq!(guests, [true]);
    assert_eq!(f.restarts.get(), 1);
    let root = f.dir.path().join("runtime");
    fs::remove_file(root.join("codex/current/codex-path/rg")).unwrap();
    assert!(f.host().needs_work());
    assert_eq!(f.converge(&["app-dev"], &["env", "ws", "logout"]).1, [true]);
    assert!(root.join("codex/current/codex-path/rg").exists());
    fs::remove_file(root.join("bin/claude")).unwrap();
    let grok = &mut f.pins[3];
    let bad = f.dir.path().join("bad");
    fs::write(&bad, b"wrong target").unwrap();
    grok.artifact.sha256 = orbit_agent_tools::agent_install::runtime::sha256_file(&bad)
        .unwrap()
        .leak();
    fs::rename(bad, f.dir.path().join("cache").join(grok.artifact.sha256)).unwrap();
    let (out, guests) = f.converge(&["app-dev"], &["env", "ws", "logout"]);
    assert_eq!(out["roles"]["app-dev"]["status"], "failed");
    assert_eq!(guests, [true]);
    assert_eq!(f.restarts.get(), 1);
    let unit = f.units.borrow()[0].clone();
    f.units.borrow_mut().push(unit);
    assert_eq!(
        f.converge(&[], &[]).0["provider_cli_problem"],
        "conn.host_station_ambiguous"
    );
}

#[test]
fn provider_cli_host_unrelated_node_has_no_work() {
    let f = Fixture::new(false);
    f.units.borrow_mut().clear();
    assert!(!f.host().needs_work());
    let (out, guests) = f.converge(&[], &[]);
    assert!(out["provider_cli_problem"].is_null() && guests.is_empty());
    assert!(!Path::new(&f.host().root).exists());
}

#[test]
fn provider_cli_host_removal_retires_pending_work_without_claiming_refresh() {
    let f = Fixture::new(true);
    let host = f.host();
    assert_eq!(
        f.converge(&[], &["env", "active", "logout"]).0["provider_cli_problem"],
        BUSY
    );
    assert!(host.pending.is_file());
    f.units.borrow_mut().clear();
    assert_eq!(
        f.converge(&[], &[]).0["provider_cli_problem"],
        "conn.host_station_missing"
    );
    assert!(!host.pending.exists());
    assert!(!host.needs_work());
    assert!(f.converge(&[], &[]).0["provider_cli_problem"].is_null());
    assert_eq!(f.restarts.get(), 0);
    assert_eq!(f.reloads.get(), 1);
    assert!(host.installed());

    // A previously planned order arriving after removal cannot recreate the marker.
    assert_eq!(
        host.reconcile(&mut roles::Run::default(), true, false, false),
        Err("conn.host_station_missing")
    );
    assert!(!host.needs_work());
}

#[test]
fn provider_cli_host_repairs_service_path_and_retries_auth_or_stale_probes() {
    let f = Fixture::new(false);
    let host = f.host();
    assert!(f.converge(&[], ADOPT).0["provider_cli_problem"].is_null());
    let file = f
        .dir
        .path()
        .join("system/conn-server.service.d/orbit-provider.env");
    fs::write(&file, "PATH=/shims").unwrap();
    assert!(host.needs_work());
    let refusal = f.dir.path().join("refuse");
    fs::write(&refusal, "").unwrap();
    assert_eq!(f.converge(&[], &["env"]).0["provider_cli_problem"], PENDING);
    fs::remove_file(refusal).unwrap();
    fs::write(f.dir.path().join("replace"), "").unwrap();
    assert_eq!(
        f.converge(&[], &["env", "ws", "logout"]).0["provider_cli_problem"],
        PENDING
    );
    assert!(host.needs_work());
    assert!(
        fs::read_to_string(&file)
            .unwrap()
            .starts_with(&format!("PATH='{}/bin:", host.root))
    );
    assert_eq!(
        f.converge(&[], &["env", "stale", "logout"]).0["provider_cli_problem"],
        PENDING
    );
    assert!(host.needs_work());
    assert!(f.converge(&[], &["env", "ws", "logout"]).0["provider_cli_problem"].is_null());
    assert_eq!(f.restarts.get(), 1);
    f.process.borrow_mut().path.insert_str(0, "/extra/shim:");
    assert!(host.needs_work());
    assert!(f.converge(&[], ADOPT).0["provider_cli_problem"].is_null());
    assert!(
        f.process
            .borrow()
            .path
            .starts_with(&format!("{}/bin:/extra/shim:", host.root))
    );
    assert!(!host.needs_work());
    assert_eq!(f.restarts.get(), 2);

    let unit = f.units.borrow()[0].clone();
    f.units.borrow_mut().push(unit);
    assert_eq!(
        f.converge(&[], &[]).0["provider_cli_problem"],
        "conn.host_station_ambiguous"
    );
    let unit = f.units.borrow_mut().pop().unwrap();
    // The descriptor is still present but no longer resolves. Keep the
    // outstanding refresh until we can verify its service again.
    f.units.borrow_mut()[0].program[0] = f.dir.path().join("missing").display().to_string();
    assert_eq!(
        f.converge(&[], &[]).0["provider_cli_problem"],
        "conn.host_station_missing"
    );
    assert!(host.pending.is_file());
    assert!(host.needs_work());
    f.units.borrow_mut()[0] = unit;
    assert!(f.converge(&[], &["env", "ws", "logout"]).0["provider_cli_problem"].is_null());
    assert!(!host.needs_work());
}

#[test]
fn provider_cli_host_every_install_and_link_triggers_refresh() {
    let s = roles::tests::settings("orbit");
    for pin in Target::LinuxX64.pins() {
        let cli = pin.cli.folder();
        for change in [
            format!("runtime {cli} {}", pin.version),
            format!("link /opt/orbit-runtime/{cli}/current -> {}", pin.version),
            format!(
                "link /opt/orbit-runtime/bin/{cli} -> {}",
                pin.cli.bin_target()
            ),
        ] {
            assert!(runtime::agent_cli_step_changed(&s, &[&change]));
        }
    }
    assert!(runtime::agent_cli_step_changed(
        &s,
        &["file /opt/orbit-runtime/conn-login"]
    ));
}

const LEGACY: &str = "0.7.7-station-4ca9442a0171";
const IDLE: &[&str] = &["env", "health", "shell", "stopped", "shell", "logout"];
const READY: &[&str] = &["env", "health"];

impl Fixture {
    fn standalone(&self, smoke: bool) -> StationPin {
        let dir = self.dir.path();
        let host = dir.join("conn-server");
        let prior = host.join("releases").join(LEGACY);
        fs::create_dir_all(&prior).unwrap();
        let binary = prior.join("conn-server");
        fs::copy(dir.join("fixture-cli"), &binary).unwrap();
        self.process.borrow_mut().binary = binary;
        symlink(&prior, host.join("current")).unwrap();
        self.units.borrow_mut()[0].program[0] =
            host.join("current/conn-server").display().to_string();
        self.candidate(smoke, "first")
    }

    fn candidate(&self, smoke: bool, revision: &str) -> StationPin {
        let dir = self.dir.path();
        let build = dir.join("build");
        for file in [
            "chrome.json",
            "sdk-host/index.mjs",
            "sdk-host/drivers/claude.mjs",
            "sdk-host/node_modules/@anthropic-ai/claude-agent-sdk/package.json",
        ] {
            let path = build.join(file);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, "{}").unwrap();
        }
        fs::write(build.join("revision"), revision).unwrap();
        let binary = build.join("conn-server");
        if smoke {
            // This binary must issue the scoped session for the next upgrade.
            fs::copy(dir.join("fixture-cli"), &binary).unwrap();
        } else {
            fs::write(&binary, "#!/bin/sh\nexit 1\n").unwrap();
        }
        fs::set_permissions(binary, fs::Permissions::from_mode(0o755)).unwrap();
        let archive = dir.join("candidate.tar.gz");
        let gz = flate2::write::GzEncoder::new(
            fs::File::create(&archive).unwrap(),
            flate2::Compression::fast(),
        );
        let mut tar = tar::Builder::new(gz);
        tar.append_dir_all("station", &build).unwrap();
        tar.into_inner().unwrap().finish().unwrap();
        let sha256 = orbit_agent_tools::agent_install::runtime::sha256_file(&archive).unwrap();
        let bytes = fs::metadata(&archive).unwrap().len();
        fs::rename(archive, dir.join("host-station.tar.gz")).unwrap();
        StationPin {
            identity: StationIdentity {
                commit: "b".repeat(40),
                sha256,
                bytes,
            },
            url: "https://objects.example/station?sig=synthetic-private".into(),
        }
    }

    fn adopt(&self, pin: &StationPin, steps: &[&str]) -> Result<(), &'static str> {
        self.serve(steps, || self.host().adopt_station(pin))
    }
}

#[test]
fn host_station_cutover_verified_atomic_independent_and_quiet() {
    let f = Fixture::new(false);
    let pin = f.standalone(true);
    let base = f.dir.path();
    let runtime = base.join("runtime/conn-server");
    fs::create_dir_all(&runtime).unwrap();
    symlink("untouched", runtime.join("current")).unwrap();
    let root = base.join("conn-server");
    let dropin = base.join("system/conn-server.service.d");
    fs::create_dir_all(&dropin).unwrap();
    for file in ["99-orbit-provider.conf", "orbit-provider.env"] {
        fs::write(dropin.join(file), "preserve").unwrap();
    }
    let old = "c".repeat(64);
    let live = "d".repeat(64);
    for id in [&old, &live] {
        runtime::station::install_into(
            &base.join("runtime"),
            &root,
            id,
            &base.join("host-station.tar.gz"),
        )
        .unwrap();
    }
    fs::create_dir_all(base.join("proc/888")).unwrap();
    symlink(
        root.join(&live).join("conn-server"),
        base.join("proc/888/exe"),
    )
    .unwrap();
    let before = f
        .serve(READY, || f.host().observe_station().unwrap())
        .unwrap();
    assert_eq!(before.active.as_deref(), Some(LEGACY));
    assert!(before.healthy);
    f.adopt(&pin, &[IDLE, READY].concat()).unwrap();
    assert_eq!(
        fs::read_link(root.join("current")).unwrap(),
        Path::new(&pin.identity.sha256)
    );
    assert!(root.join("releases").join(LEGACY).exists());
    assert!(!root.join(old).exists());
    assert!(root.join(live).exists());
    assert_eq!(
        fs::read_link(runtime.join("current")).unwrap(),
        Path::new("untouched")
    );
    for file in ["99-orbit-provider.conf", "orbit-provider.env"] {
        assert_eq!(fs::read_to_string(dropin.join(file)).unwrap(), "preserve");
    }
    f.adopt(&pin, READY).unwrap();
    let observed = f
        .serve(READY, || f.host().observe_station().unwrap())
        .unwrap();
    assert_eq!(observed.active, Some(pin.identity.sha256));
    assert!(observed.healthy && observed.pending.is_none());
    assert_eq!(f.restarts.get(), 1);
}

#[test]
fn host_station_cutover_roleless_pins_leave_shared_archives_alone() {
    let f = Fixture::new(false);
    assert!(f.converge(&[], ADOPT).0["provider_cli_problem"].is_null());
    let base = f.dir.path();
    let cache = base.join("cache");
    let mut pin = f.standalone(true);
    // The same Station may be cached for an Instance. Only the standalone
    // staging file belongs to this order.
    let shared = cache.join(&pin.identity.sha256);
    fs::copy(base.join("host-station.tar.gz"), &shared).unwrap();
    let snapshot = || {
        fs::read_dir(&cache)
            .unwrap()
            .map(|entry| {
                let entry = entry.unwrap();
                (entry.file_name(), fs::read(entry.path()).unwrap())
            })
            .collect::<std::collections::BTreeMap<_, _>>()
    };
    let before = snapshot();
    assert!(before.len() > 1);
    for revision in ["first", "second", "third"] {
        if revision != "first" {
            let next = f.candidate(true, revision);
            assert_ne!(next.identity.sha256, pin.identity.sha256);
            pin = next;
        }
        let (receipt, guests) = f.order(&[], &[READY, IDLE, READY, READY].concat(), Some(&pin));
        assert!(guests.is_empty());
        assert_eq!(
            receipt["state"]["station_observation"]["host"]["active"],
            pin.identity.sha256
        );
        assert!(!base.join("host-station.tar.gz").exists());
        assert_eq!(snapshot(), before);
    }
    assert_eq!(f.restarts.get(), 4);
}

#[test]
fn host_station_cutover_rejects_bad_smoke_before_switch() {
    let f = Fixture::new(false);
    let pin = f.standalone(false);
    let current = f.dir.path().join("conn-server/current");
    let old = fs::read_link(&current).unwrap();
    assert_eq!(f.adopt(&pin, READY), Err("conn.host_station_stage_failed"));
    assert_eq!(fs::read_link(current).unwrap(), old);
    assert_eq!(f.restarts.get(), 0);

    let f = Fixture::new(false);
    let pin = f.standalone(true);
    let node = f.dir.path().join("runtime/bin/node");
    fs::create_dir_all(node.parent().unwrap()).unwrap();
    fs::write(&node, "#!/bin/sh\nexit 1\n").unwrap();
    fs::set_permissions(node, fs::Permissions::from_mode(0o755)).unwrap();
    assert_eq!(f.adopt(&pin, READY), Err("conn.host_station_stage_failed"));
    assert_eq!(f.restarts.get(), 0);
}

#[test]
fn host_station_cutover_restores_exact_link_restarts_and_verifies_recovery() {
    for (failure, code) in [
        ("restart", "conn.host_station_restart_failed"),
        ("startup", "conn.host_station_start_failed"),
        ("pid", "conn.host_station_identity_failed"),
        ("identity", "conn.host_station_identity_failed"),
        ("health", "conn.host_station_health_failed"),
        ("rollback", "conn.host_station_rollback_failed"),
    ] {
        let f = Fixture::new(false);
        let pin = f.standalone(true);
        f.failure.set(failure);
        let current = f.dir.path().join("conn-server/current");
        let old = fs::read_link(&current).unwrap();
        let mut steps = IDLE.to_vec();
        if failure == "health" {
            steps.extend(["env", "unhealthy"]);
        }
        if failure != "rollback" {
            steps.extend_from_slice(READY);
        }
        assert_eq!(f.adopt(&pin, &steps), Err(code), "{failure}");
        assert_eq!(fs::read_link(current).unwrap(), old);
        assert_eq!((f.restarts.get(), f.recovery.get()), (1, 1));
        let recovered = failure != "rollback";
        let report = f
            .serve(if recovered { READY } else { &[] }, || {
                f.host().observe_station().unwrap()
            })
            .unwrap();
        assert_eq!(report.active.as_deref(), recovered.then_some(LEGACY));
        assert_eq!(report.healthy, recovered);
        assert_eq!(report.pending, Some(HostStationPending::Failed));
    }
}

#[test]
fn host_station_safety_defers_both_paths_until_scoped_session_is_idle() {
    let providers = Fixture::new(false);
    let f = Fixture::new(false);
    let pin = f.standalone(true);
    let current = f.dir.path().join("conn-server/current");
    let old = fs::read_link(&current).unwrap();
    for activity in [
        &["archived", "running"][..],
        &["active"],
        &["invalid"],
        &["refused"],
    ] {
        let steps = [READY, activity, &["logout"]].concat();
        assert!(f.adopt(&pin, &steps).is_err());
        let out = providers
            .converge(&[], &[&["env"][..], activity, &["logout"]].concat())
            .0;
        assert_eq!(out["provider_cli_problem"], BUSY);
        assert_eq!(fs::read_link(&current).unwrap(), old);
        assert_eq!((providers.restarts.get(), f.restarts.get()), (0, 0));
    }
    for fixture in [&f, &providers] {
        fs::write(fixture.dir.path().join("replace"), "").unwrap();
    }
    assert!(f.adopt(&pin, IDLE).is_err());
    assert_eq!(
        providers
            .converge(&[], &["env", "shell", "stopped", "shell", "logout"])
            .0["provider_cli_problem"],
        BUSY
    );
    assert_eq!(fs::read_link(&current).unwrap(), old);
    assert_eq!((providers.restarts.get(), f.restarts.get()), (0, 0));
    assert!(providers.converge(&[], ADOPT).0["provider_cli_problem"].is_null());
    f.adopt(&pin, &[IDLE, READY].concat()).unwrap();
    assert_eq!((providers.restarts.get(), f.restarts.get()), (1, 1));
}

#[test]
fn host_station_safety_identifies_running_release_even_when_cutover_is_unsafe() {
    let f = Fixture::new(false);
    let pin = f.standalone(true);
    let current = f.dir.path().join("conn-server/current");
    let previous = fs::read_link(&current).unwrap();
    let other = f.dir.path().join("conn-server").join("b".repeat(64));
    fs::create_dir(&other).unwrap();
    fs::copy(previous.join("conn-server"), other.join("conn-server")).unwrap();
    for failure in ["link", "environ", "exe"] {
        f.failure.set(failure);
        let target = if failure == "link" { &other } else { &previous };
        fs::remove_file(&current).unwrap();
        symlink(target, &current).unwrap();
        let host = f.host();
        let report = host.observe_station().unwrap().unwrap();
        assert_eq!(
            report.active.as_deref(),
            (failure != "exe").then_some(LEGACY)
        );
        assert!(!report.healthy);
        assert_eq!(host.adopt_station(&pin), Err(UNAVAILABLE));
        assert_eq!(fs::read_link(&current).unwrap(), *target);
        assert_eq!(f.restarts.get(), 0);
    }
    fs::remove_file(current).unwrap();
    assert!(f.host().observe_station().is_err());
    f.units.borrow_mut().clear();
    assert_eq!(f.host().observe_station(), Ok(None));
}

#[tokio::test]
async fn host_station_replay_uses_the_running_listener_for_authenticated_catalog_delivery() {
    use axum::{
        Json, Router,
        http::HeaderMap,
        routing::{get, post},
    };
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    };

    let mut f = Fixture::new(false);
    f.standalone(true);
    f.units.borrow_mut()[0].program.truncate(2);
    // A user drop-in can specify the tunnel address and port in the process
    // environment even though neither is in the base descriptor.
    f.process_args = Some(String::new());
    let tunnel = Ipv4Addr::new(192, 0, 2, 10);
    f.process.borrow_mut().bind = (Some(tunnel), 47001);
    {
        let mut host = f.host();
        assert_eq!(host.prompt_target("fixture").unwrap_err(), UNAVAILABLE);
        host.wireguard = Box::new(move || Some(tunnel));
        assert_eq!(
            host.prompt_target("fixture").unwrap().1,
            SocketAddrV4::new(tunnel, 47001)
        );
    }
    // --listen overrides both environment values for the actual HTTP delivery.
    let listener = tokio::net::TcpListener::bind("127.0.0.2:0").await.unwrap();
    f.process_args = Some(format!("--listen\0{}", listener.local_addr().unwrap()));
    assert_eq!(
        discover(&f).unwrap().unwrap().station.port,
        conn_guest::PORT
    );
    assert!(
        f.host()
            .host_prompt("unrelated")
            .err()
            .unwrap()
            .starts_with("conn.environment_mismatch:")
    );
    let posts = Arc::new(AtomicUsize::new(0));
    let count = posts.clone();
    let router = Router::new()
        .route(
            "/.well-known/t3/environment",
            get(|headers: HeaderMap| async move {
                assert!(!headers.contains_key("authorization"));
                Json(json!({"environmentId":"fixture"}))
            }),
        )
        .route(
            "/api/orbit/model-catalog",
            post(
                move |headers: HeaderMap, Json(request): Json<Value>| async move {
                    assert!(headers["authorization"] == "Bearer synthetic-private");
                    assert_eq!(request["environmentId"], "fixture");
                    assert_eq!(request["revision"], 7);
                    count.fetch_add(1, Ordering::SeqCst);
                    Json(json!({"revision":7,"applied":true}))
                },
            ),
        );
    let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    let relay = orbit_agent::conn_relay::Relay::new(
        crate::observer::conn::Guests(ctx().roles),
        "/srv/workspace",
    )
    .unwrap();
    let fixture: Value = serde_json::from_str(include_str!(
        "../../../../../contracts/ai-router-models.json"
    ))
    .unwrap();
    let call = orbit_proto::rpc::ModelCatalogDeliver {
        instance_id: None,
        environment_id: "fixture".into(),
        catalog: serde_json::from_value(fixture["list"]["answer"]["catalog"].clone()).unwrap(),
    };
    let ack = relay
        .model_catalog_deliver(call, move |environment| f.host().host_prompt(environment))
        .await
        .unwrap();
    assert_eq!(ack.revision, 7);
    assert!(ack.applied);
    assert_eq!(posts.load(Ordering::SeqCst), 1);
    server.abort();
}

#[test]
fn host_station_address_reads_the_running_process_and_rejects_stale_identity() {
    let f = Fixture::new(false);
    f.standalone(true);
    let mut service = discover(&f).unwrap().unwrap();
    let binary = &service.station.binary;
    fs::copy("/bin/sh", binary).unwrap();
    let mut child = Command::new(binary)
        .args([
            "-c",
            "echo ready; read line",
            "serve",
            "--host",
            "192.0.2.10",
        ])
        .env_clear()
        .env("PATH", "/opt/orbit-runtime/bin:/usr/bin:/bin")
        .env("T3CODE_HOST", "127.0.0.1")
        .env("T3CODE_PORT", "47001")
        .env("PRIVATE", "synthetic-private")
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    // Linux can expose the new executable before /proc has its environment.
    // Wait for the shell to start, then keep it blocked on stdin until wait().
    let mut ready = [0; 6];
    child.stdout.take().unwrap().read_exact(&mut ready).unwrap();
    assert_eq!(&ready, b"ready\n");
    let pid = child.id();
    let dir = PathBuf::from(format!("/proc/{pid}"));
    let process = read_process(&service, pid, &dir, false)
        .unwrap()
        .checked
        .unwrap();
    let mut host = f.host();
    host.wireguard = Box::new(|| Some(Ipv4Addr::new(192, 0, 2, 10)));
    assert_eq!(
        host.endpoint(&process).unwrap().to_string(),
        "192.0.2.10:47001"
    );
    assert_eq!(process.binary, binary.canonicalize().unwrap());
    service.station.account.uid ^= 1;
    assert_eq!(
        read_process(&service, pid, &dir, false).err(),
        Some(UNAVAILABLE)
    );
    service.station.account.uid ^= 1;
    child.wait().unwrap();
    assert_eq!(
        read_process(&service, pid, &dir, false).err(),
        Some(UNAVAILABLE)
    );
}

#[test]
fn host_station_safety_preserves_environment_and_cli_failures_without_secrets() {
    let f = Fixture::new(false);
    let pin = f.standalone(true);
    let current = f.dir.path().join("conn-server/current");
    let old = fs::read_link(&current).unwrap();
    assert_eq!(
        f.adopt(&pin, &["wrong-env"]),
        Err("conn.host_station_probe_failed")
    );
    fs::write(f.dir.path().join("refuse"), "").unwrap();
    assert_eq!(f.adopt(&pin, READY), Err("conn.provider_auth_failed"));
    assert_eq!(fs::read_link(current).unwrap(), old);
    assert_eq!(f.restarts.get(), 0);
    let state = f
        .serve(READY, || f.host().observe_station().unwrap())
        .unwrap();
    assert_eq!(state.pending, Some(HostStationPending::Failed));
    assert!(
        !serde_json::to_string(&state)
            .unwrap()
            .contains("synthetic-private")
    );
}

#[test]
fn host_station_address_effective_bind_and_port_are_fail_closed() {
    let f = Fixture::new(false);
    let mut host = f.host();
    let resolve = |host: &Host<'_>, args: &str, ip: Option<&str>, port: Option<&str>| {
        let mut p = f.process.borrow().clone();
        p.bind = bind_address(
            args.split_whitespace(),
            ip.map(str::to_owned),
            port.map(str::to_owned),
        )?;
        host.endpoint(&p).map(|a| a.to_string())
    };
    for (args, ip, port, expected) in [
        ("--host 192.0.2.10", None, None, "192.0.2.10:3773"),
        (
            "--listen=192.0.2.11:4001 --port 4002",
            Some("192.0.2.12"),
            None,
            "192.0.2.11:4001",
        ),
        (
            "--host=127.0.0.1",
            Some("192.0.2.13"),
            Some("5001"),
            "127.0.0.1:5001",
        ),
        ("--listen 0.0.0.0:4002", None, None, "127.0.0.1:4002"),
        ("--port=6000", Some("192.0.2.14"), None, "192.0.2.14:6000"),
    ] {
        let address = expected.parse::<SocketAddrV4>().unwrap();
        host.wireguard = Box::new(move || Some(*address.ip()));
        assert_eq!(resolve(&host, args, ip, port).unwrap(), expected);
    }
    host.wireguard = Box::new(|| None);
    for args in [
        "",
        "--listen",
        "--host=bad",
        "--listen 192.0.2.10",
        "--port=0",
        "--host",
    ] {
        assert_eq!(resolve(&host, args, None, None), Err(UNAVAILABLE));
    }
    host.wireguard = Box::new(|| Some(Ipv4Addr::new(192, 0, 2, 10)));
    assert_eq!(resolve(&host, "", None, None).unwrap(), "192.0.2.10:3773");
    assert_eq!(
        resolve(&host, "--host=192.0.2.20", None, None),
        Err(UNAVAILABLE)
    );
}

#[test]
fn host_station_address_and_host_station_safety_never_fall_back_to_loopback() {
    for rollout in [false, true] {
        let mut f = Fixture::new(false);
        // Reserve both addresses. Another test can otherwise listen on the
        // same port on 127.0.0.1 and receive the deliberately misdirected probe.
        let (port, _refused) = loop {
            let listener = TcpListener::bind("127.0.0.2:0").unwrap();
            let port = listener.local_addr().unwrap().port();
            let refused = tokio::net::TcpSocket::new_v4().unwrap();
            match refused.bind((Ipv4Addr::LOCALHOST, port).into()) {
                Ok(()) => {
                    f.listener = listener;
                    break (port, refused);
                }
                Err(e) if e.kind() == std::io::ErrorKind::AddrInUse => continue,
                Err(e) => panic!("reserve loopback port: {e}"),
            }
        };
        f.process.borrow_mut().bind = (Some(Ipv4Addr::LOCALHOST), port);
        assert_eq!(
            TcpStream::connect((Ipv4Addr::LOCALHOST, port))
                .unwrap_err()
                .kind(),
            std::io::ErrorKind::ConnectionRefused
        );
        if rollout {
            let pin = f.standalone(true);
            assert_eq!(f.adopt(&pin, &[]), Err("conn.host_station_probe_failed"));
            assert_eq!(f.restarts.get(), 0);
            f.process.borrow_mut().bind.0 = Some(Ipv4Addr::new(127, 0, 0, 2));
            f.adopt(&pin, &[IDLE, READY].concat()).unwrap();
        } else {
            assert_eq!(f.converge(&[], &[]).0["provider_cli_problem"], UNAVAILABLE);
            assert_eq!(f.restarts.get(), 0);
            f.process.borrow_mut().bind.0 = Some(Ipv4Addr::new(127, 0, 0, 2));
            assert!(f.converge(&[], ADOPT).0["provider_cli_problem"].is_null());
        }
        assert_eq!(f.restarts.get(), 1);
    }
}

#[test]
fn host_station_cutover_roleless_order_reports_deferral_then_replacement() {
    let f = Fixture::new(false);
    assert!(f.converge(&[], ADOPT).0["provider_cli_problem"].is_null());
    let pin = f.standalone(true);
    let links = f.dir.path().join("system/conn-server.service.d");
    let dropin = fs::read(links.join("99-orbit-provider.conf")).unwrap();
    let env = fs::read(links.join("orbit-provider.env")).unwrap();
    let (busy, _) = f.order(
        &[],
        &[READY, READY, &["active", "logout"], READY].concat(),
        Some(&pin),
    );
    assert_eq!(busy["host_station_problem"], BUSY);
    assert_eq!(
        busy["state"]["station_observation"]["host"]["pending"],
        "busy"
    );
    let (ok, guests) = f.order(&[], &[READY, IDLE, READY, READY].concat(), Some(&pin));
    assert!(guests.is_empty());
    assert!(ok["host_station_error"].is_null());
    assert_eq!(
        ok["state"]["station_observation"]["host"],
        json!({"active":pin.identity.sha256,"healthy":true})
    );
    assert!(ok["state"]["station"].is_null());
    assert_eq!(
        fs::read(links.join("99-orbit-provider.conf")).unwrap(),
        dropin
    );
    assert_eq!(fs::read(links.join("orbit-provider.env")).unwrap(), env);
}
