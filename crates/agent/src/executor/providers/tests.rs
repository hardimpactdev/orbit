use super::*;
use crate::executor::{converge::converge_with_hooks, tests::ctx};
use host::{Account, Descriptor};
use orbit_proto::provider_cli::{ApprovedSet, Rollout};
use runtime::tests::native_stub;
use serde_json::{Value, json};
use std::{
    cell::{Cell, RefCell},
    io::{BufRead as _, BufReader, Write as _},
    net::{TcpListener, TcpStream},
    os::unix::fs::PermissionsExt as _,
    process::Command,
};

fn fixtures(dir: &Path) -> [Pin; 4] {
    let cache = dir.join("cache");
    fs::create_dir_all(&cache).unwrap();
    Target::LinuxX64.pins(&ApprovedSet::core()).map(|mut pin| {
        let src = dir.join(pin.cli.folder());
        let archive = dir.join("archive");
        let v = pin.version.clone();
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
        pin.artifact.url = "http://offline.invalid".into();
        pin.artifact.sha256 = hash;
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

/// Gives the process `pid` the listening socket on loopback `port`.
fn holds_port(dir: &Path, pid: u32, port: u16) {
    let proc = dir.join("proc").join(pid.to_string());
    fs::create_dir_all(proc.join("fd")).unwrap();
    fs::create_dir(proc.join("net")).unwrap();
    std::os::unix::fs::symlink("socket:[101]", proc.join("fd/4")).unwrap();
    fs::write(
        proc.join("net/tcp"),
        format!("header\n0: 0100007F:{port:04X} 00000000:0000 0A 0 0 0 0 0 101\n"),
    )
    .unwrap();
}

struct Fixture {
    dir: tempfile::TempDir,
    units: RefCell<Vec<Descriptor>>,
    process: RefCell<Process>,
    restarts: Cell<usize>,
    reloads: Cell<usize>,
    account: Account,
    pins: [Pin; 4],
    listener: TcpListener,
}

impl HostSystem for Fixture {
    fn descriptors(&self) -> Vec<Result<Descriptor, String>> {
        if self.dir.path().join("unreadable").exists() {
            return vec![Err("unreadable synthetic-private".into())];
        }
        self.units.borrow().iter().cloned().map(Ok).collect()
    }
    fn account(&self, _: &str) -> Result<Account, String> {
        Ok(self.account.clone())
    }
    fn executable(&self, path: &Path) -> bool {
        path.is_file()
    }
    fn environment_id(&self, path: &Path) -> Result<Option<String>, String> {
        Ok(Some(
            if path.ends_with("second-state") {
                "second"
            } else {
                "fixture"
            }
            .into(),
        ))
    }
}

impl Manager for Fixture {
    fn process(&self, service: &ConnServer) -> Result<Option<Process>, Unready> {
        if fs::remove_file(self.dir.path().join("replaced")).is_ok() {
            let mut process = self.process.borrow_mut();
            process.pid += 1;
            let port = self.listener.local_addr().unwrap().port();
            holds_port(self.dir.path(), process.pid, port);
        }
        let mut current = self.process.borrow().clone();
        current.executable = service
            .conn_server
            .binary
            .canonicalize()
            .map_err(|_| Unready::unavailable("program"))?;
        let units = self.units.borrow();
        let unit = &units[0];
        let env = |name: &str| {
            unit.environment
                .iter()
                .rev()
                .find(|(k, _)| k == name)
                .map(|(_, v)| v.as_str())
        };
        current.listener = Listener::parse(
            &unit.program.iter().map(String::as_str).collect::<Vec<_>>(),
            env("CONN_HOST"),
            env("CONN_PORT"),
        )
        .map_err(|_| Unready::unavailable("listener"))?;
        Ok(Some(current))
    }
    fn control(&self, s: &ConnServer, args: &[&str]) -> Result<String, &'static str> {
        match args {
            ["daemon-reload"] => self.reloads.set(self.reloads.get() + 1),
            ["try-restart", SYSTEMD_UNIT] => {
                self.restarts.set(self.restarts.get() + 1);
                let scope = if s.user { "user" } else { "system" };
                let folder = self.dir.path().join(scope).join("conn-server.service.d");
                let config = fs::read_to_string(folder.join("99-orbit-provider.conf"))
                    .unwrap()
                    .replace("%U", &self.account.uid.to_string());
                let d = host::parse_systemd_unit(
                    &s.conn_server.source,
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
                let port = self.listener.local_addr().unwrap().port();
                holds_port(self.dir.path(), p.pid, port);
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
        let account = Account {
            name: "fixture".into(),
            home: base.into(),
            uid: rustix::process::geteuid().as_raw(),
            gid: rustix::process::getegid().as_raw(),
        };
        let cli = base.join("conn-server");
        fs::write(
            &cli,
            r#"#!/bin/sh
if [ "$1" = --version ]; then echo fixture; exit 0; fi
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
                "[Service]\nEnvironment=PATH={path}\nExecStart={} serve --host 127.0.0.1 --port {}\n",
                cli.display(),
                listener.local_addr().unwrap().port()
            ),
            user.then_some(&account),
            &|_| None,
        )
        .unwrap();
        let pins = fixtures(base);
        holds_port(base, 42, listener.local_addr().unwrap().port());
        Self {
            dir,
            listener,
            account,
            units: RefCell::new(vec![unit]),
            process: RefCell::new(Process {
                pid: 42,
                started: Utc::now(),
                executable: cli,
                listener: Listener {
                    bind: None,
                    port: Some(conn_guest::PORT),
                },
                path,
                shell: shell.display().to_string(),
                original_shell: None,
                needs_reload: false,
            }),
            pins,
            restarts: Cell::new(0),
            reloads: Cell::new(0),
        }
    }
    fn host(&self) -> Host<'_> {
        let dir = self.dir.path();
        Host {
            opt: dir.join("opt"),
            startup_timeout: Duration::ZERO,
            vpn: orbit_agent_vpn::Host::system("fixture", "fixture"),
            root: dir.join("runtime").display().to_string(),
            cache: dir.join("cache").display().to_string(),
            target: Target::LinuxX64,
            conn_server: None,
            pending: dir.join("pending"),
            systemd: dir.into(),
            host: self,
            manager: self,
            pins: Some(self.pins.clone()),
            inspect: runtime::Inspect {
                proc_root: dir.join("proc"),
                incus_dir: dir.join("incus"),
                incus_socket: dir.join("socket"),
            },
        }
    }
    fn serve<T>(&self, expected: &[&str], run: impl FnOnce() -> T) -> T {
        let listener = self.listener.try_clone().unwrap();
        let done = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let finished = done.clone();
        let expected = expected.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        let server = std::thread::spawn(move || {
            let mut steps = expected.iter().flat_map(|step| requests(step));
            loop {
                let (stream, _) = listener.accept().unwrap();
                if finished.load(std::sync::atomic::Ordering::Acquire) {
                    assert_eq!(steps.next(), None);
                    break;
                }
                let step = steps.next().expect("unexpected request");
                respond(stream, step);
            }
        });
        let result = run();
        // An early return must fail the outstanding expectation instead of
        // leaving the test blocked in accept.
        done.store(true, std::sync::atomic::Ordering::Release);
        drop(TcpStream::connect(self.listener.local_addr().unwrap()).unwrap());
        server.join().unwrap();
        result
    }
    fn converge(&self, roles: &[&str], expected: &[&str]) -> (Value, Vec<bool>) {
        let (out, guests) = self.serve(expected, || {
            let mut ctx = ctx();
            ctx.roles.state = self.dir.path().join("state").display().to_string();
            let host = self.host();
            let mut guests = Vec::new();
            let out = converge_with_hooks(
                &host,
                &ctx,
                &json!({"roles":roles,"provider_cli":host.needs_work()}),
                || Ok(()),
                |_, _| unreachable!(),
                |_, _| Ok(()),
                |_, _, _, run| {
                    run.providers(&host.root, &host.cache, host.pins.as_ref().unwrap())?;
                    Ok(vec![])
                },
                crate::observer::state::observe,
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
            (out, guests)
        });
        assert!(!out.to_string().contains("synthetic-private"));
        (out, guests)
    }
}

/// The requests of one expected step, each named for [`respond`].
fn requests(step: &str) -> Vec<&str> {
    match step {
        // The identity check signs out of the session it asked with.
        "env" | "foreign" => vec![step, "logout"],
        "old-env" | "old-foreign" => vec!["no-config", "session", step, "logout"],
        "wrong-session" => vec!["no-config", step, "logout"],
        "refresh" => vec!["config", "refresh"],
        "stale" => vec!["config", "stale", "stale"],
        _ => vec![step],
    }
}

fn respond(stream: TcpStream, step: &str) {
    let mut reader = BufReader::new(stream);
    let mut request = String::new();
    while !request.ends_with("\r\n\r\n") {
        assert_ne!(reader.read_line(&mut request).unwrap(), 0)
    }
    if step == "refused" {
        reader
            .get_mut()
            .write_all(b"HTTP/1.1 403 Forbidden\r\n\r\nsynthetic-private")
            .unwrap();
        return;
    }
    let shell = |status: &str, key: &str| {
        let mut shell = json!({"snapshotSequence":7,"threads":[],"archivedThreads":[]});
        shell[key] = json!([{"id":"one","status":status}]);
        shell
    };
    let providers = |version: &str| {
        json!([{
            "driver":"codex", "instanceId":"codex", "enabled":true,
            "installed":true, "version":version
        }])
    };
    let (route, body) = match step {
        "health" | "unhealthy" => (
            "GET /health",
            json!({"status":if step == "health" {"ok"} else {"failed"},"server":"conn-server"}),
        ),
        "logout" => ("POST /api/auth/logout", json!({})),
        "no-config" => ("GET /api/orbit/config", json!({})),
        "session" | "wrong-session" => (
            "GET /api/auth/session",
            json!({"authenticated":step == "session","detail":"synthetic-private"}),
        ),
        "old-env" | "old-foreign" => (
            "GET /.well-known/conn/environment",
            json!({"environmentId":if step == "old-env" {"fixture"} else {"another"}}),
        ),
        "env" | "foreign" => {
            let id = if step == "env" { "fixture" } else { "another" };
            (
                "GET /api/orbit/config",
                json!({"environment":{"environmentId":id},"providers":[]}),
            )
        }
        "config" => (
            "GET /api/orbit/config",
            json!({"providers":providers("0.0.0"),"settings":{}}),
        ),
        "refresh" => (
            "POST /api/orbit/providers/refresh",
            json!({"providers":providers(orbit_agent::pins::CODEX_VERSION)}),
        ),
        "stale" => (
            "POST /api/orbit/providers/refresh",
            json!({"providers":providers("0.0.0")}),
        ),
        "archived" => (SHELL, shell("idle", "archivedThreads")),
        "active" => (SHELL, shell("running", "threads")),
        "shell" => (SHELL, shell("idle", "threads")),
        "invalid" => (SHELL, json!({"threads":[]})),
        "unreadable" => (THREAD, json!({"note":"synthetic-private"})),
        "running" | "stopped" | "queued" | "detached" | "restarted" => {
            let (session, run) = match step {
                "queued" => ("stopped", "queued"),
                "detached" => ("stopped", "completed"),
                // The turn completed, and the server restarted before its session expired.
                "restarted" => ("ready", "completed"),
                step => (step, "completed"),
            };
            // An earlier server process wrote the row, or this one did.
            let written = |own: bool| {
                let year = if own { "2100" } else { "2020" };
                format!("{year}-01-01T00:00:00.000Z")
            };
            let window = json!({"kind":"snapshot","snapshotSequence":7,"projection":{
                "thread":{"id":"one","activeProviderThreadId":"native"},
                "providerThreads":[{"id":"native","providerSessionId":"current"}],
                "providerSessions":[
                    {"id":"replaced","status":"ready","createdAt":"2020-01-01T00:00:00.000Z",
                     "updatedAt":written(step == "detached")},
                    {"id":"current","status":session,"createdAt":"2020-01-02T00:00:00.000Z",
                     "updatedAt":written(step != "restarted")}
                ],
                "runs":[{"status":run}],
                "subagents":[]
            }});
            (THREAD, window)
        }
        _ => panic!("unexpected step"),
    };
    assert!(
        request.starts_with(&format!("{route} HTTP/1.0\r\n")),
        "{step}"
    );
    assert_eq!(
        request.contains("\r\nAuthorization: Bearer synthetic-private\r\n"),
        !matches!(route, "GET /health" | "GET /.well-known/conn/environment")
    );
    assert_eq!(
        request.contains("\r\nX-Conn-Orchestration-Protocol: 2\r\n"),
        matches!(route, SHELL | THREAD)
    );
    let body = body.to_string();
    let status = if step == "no-config" { 404 } else { 200 };
    write!(
        reader.get_mut(),
        "HTTP/1.1 {status} X\r\nContent-Length: {}\r\n\r\n{body}",
        body.len()
    )
    .unwrap();
}

const SHELL: &str = "GET /api/orchestration/shell";
const THREAD: &str = "GET /api/orchestration/threads/one?bounded=1";

const ADOPT: &[&str] = &[
    "env", "shell", "stopped", "shell", "logout", "env", "refresh", "logout",
];

/// [`ADOPT`] with a completed thread whose only live session predates the server's restart.
const ADOPT_AFTER_RESTART: &[&str] = &[
    "env",
    "shell",
    "restarted",
    "shell",
    "logout",
    "env",
    "refresh",
    "logout",
];

#[test]
fn warm_host_reclaims_four_downloads_and_repairs_links_offline() {
    let f = Fixture::new(false);
    let host = f.host();
    let cache = Path::new(&host.cache);
    assert!(f.converge(&[], ADOPT).0["provider_cli_problem"].is_null());
    assert_eq!(fs::read_dir(cache).unwrap().count(), 0);
    for pin in &f.pins {
        fs::write(cache.join(&pin.artifact.sha256), "old download").unwrap();
    }
    assert!(host.needs_work());
    assert!(f.converge(&[], &[]).0["provider_cli_problem"].is_null());
    assert_eq!(fs::read_dir(cache).unwrap().count(), 0);
    assert!(!host.needs_work());
    assert!(f.converge(&[], &[]).0["provider_cli_problem"].is_null());
    fs::remove_file(Path::new(&host.root).join("bin/agy")).unwrap();
    assert!(f.converge(&[], &["env", "refresh", "logout"]).0["provider_cli_problem"].is_null());
    assert!(host.installed());
    assert_eq!(fs::read_dir(cache).unwrap().count(), 0);
    assert_eq!(f.restarts.get(), 1);
}

#[test]
fn standalone_upgrade_retains_retry_inputs_then_reclaims_both_generations() {
    let mut f = Fixture::new(false);
    let cache = f.dir.path().join("cache");
    let old = f.pins[3].clone();
    let stale = cache.join(&old.artifact.sha256);
    let original = fs::read(&stale).unwrap();
    assert!(f.converge(&[], ADOPT).0["provider_cli_problem"].is_null());
    fs::write(&stale, original).unwrap();
    let interrupted = cache.join(format!(".download-{}", uuid::Uuid::new_v4()));
    fs::write(&interrupted, b"partial").unwrap();
    let source = f.dir.path().join("next");
    native_stub(&source, "echo grok 9.0.0");
    let hash = orbit_agent_tools::agent_install::runtime::sha256_file(&source).unwrap();
    let part = cache.join(&hash);
    f.pins[3].version = "9.0.0".into();
    f.pins[3].artifact.sha256 = hash;
    let serving = ApprovedSet::core().versions();
    let mut approved = ApprovedSet::core();
    approved.grok.version = "9.0.0".into();
    let state = f.dir.path().join("state");
    provider_cli::save_approved(&state, &approved).unwrap();

    fs::write(&part, b"corrupt").unwrap();
    for _ in 0..2 {
        assert_eq!(
            f.converge(&[], &[]).0["provider_cli_problem"],
            "conn.provider_install_failed"
        );
        // The failure is reported beside the versions that still serve, and is tried again.
        let report = f.host().report_clis(&state, false).unwrap();
        assert_eq!(report.rollout(&approved), Rollout::Failed);
        assert_eq!(report.host, Some(HostUse::Managed));
        assert_eq!(report.active, serving);
        assert!(f.host().needs_work());
    }
    let grok = f.dir.path().join("runtime/grok");
    assert_eq!(
        fs::read_link(grok.join("current")).unwrap(),
        Path::new(&old.version)
    );
    assert!(stale.is_file() && interrupted.is_file() && part.is_file());
    fs::rename(source, &part).unwrap();
    assert!(f.converge(&[], &["env", "refresh", "logout"]).0["provider_cli_problem"].is_null());
    assert_eq!(fs::read_dir(&cache).unwrap().count(), 0);
    assert_eq!(
        fs::read_link(grok.join("previous")).unwrap(),
        Path::new(&old.version)
    );
    assert!(grok.join("previous/grok").is_file() && f.host().installed());
    let report = f.host().report_clis(&state, false).unwrap();
    assert_eq!(report.rollout(&approved), Rollout::Current);
    assert!(f.converge(&[], &[]).0["provider_cli_problem"].is_null());
    assert!(!f.host().needs_work());
}

#[test]
fn provider_cli_host_standalone_adopts_only_after_authenticated_idle_then_repairs_without_restart()
{
    let f = Fixture::new(true);
    let host = f.host();
    let approved = ApprovedSet::core();
    let state = f.dir.path().join("state");
    provider_cli::save_approved(&state, &approved).unwrap();
    for (steps, problem) in [
        (&["env", "active", "logout"][..], BUSY),
        (&["env", "refused", "logout"], CHECK_FAILED),
        (&["env", "shell", "running", "logout"], BUSY),
        (&["env", "shell", "queued", "logout"], BUSY),
        (&["env", "shell", "detached", "logout"], BUSY),
        (&["env", "shell", "stopped", "active", "logout"], BUSY),
    ] {
        let (out, guests) = f.converge(&[], steps);
        assert!(guests.is_empty());
        assert_eq!(out["provider_cli_problem"], problem);
        assert_eq!(fs::read_dir(&host.cache).unwrap().count(), 4);
        assert_eq!(f.restarts.get(), 0);
        assert!(host.needs_work());
        // The releases are published, but the busy server still resolves its earlier path.
        assert!(host.installed());
        let report = host.report_clis(&state, false).unwrap();
        assert_eq!(report.host, Some(HostUse::Pending));
        assert!(report.active.is_empty() && report.failed.is_none());
        assert_eq!(report.rollout(&approved), Rollout::Pending);
    }
    assert!(f.converge(&[], ADOPT).0["provider_cli_problem"].is_null());
    assert_eq!(f.restarts.get(), 1);
    assert!(!host.needs_work());
    let report = host.report_clis(&state, false).unwrap();
    assert_eq!(report.active, approved.versions());
    assert_eq!(report.rollout(&approved), Rollout::Current);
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
    for pin in &f.pins {
        let out = Command::new(pin.cli.folder())
            .env_clear()
            .env("PATH", &p.path)
            .arg("--version")
            .output()
            .unwrap();
        assert!(String::from_utf8_lossy(&out.stdout).contains(pin.version.as_str()));
    }
    assert!(f.converge(&[], &[]).0["provider_cli_problem"].is_null());
    assert_eq!(f.reloads.get(), 1);
    fs::remove_file(root.join("bin/agy")).unwrap();
    assert!(host.needs_work());
    let out = f.converge(&[], &["env", "refused", "logout"]).0;
    assert_eq!(out["provider_cli_problem"], PENDING);
    assert!(host.needs_work());
    assert!(f.converge(&[], &["env", "refresh", "logout"]).0["provider_cli_problem"].is_null());
    assert!(!host.needs_work());
    assert_eq!(f.restarts.get(), 1);
}

#[test]
fn provider_cli_host_system_colocation_partial_refresh_and_ambiguous_discovery() {
    let mut f = Fixture::new(false);
    let codex = f.pins[1].artifact.sha256.clone();
    let archive = f.dir.path().join("cache").join(codex);
    let repair = fs::read(&archive).unwrap();
    let (out, guests) = f.converge(&["app-dev", "app-prod"], ADOPT);
    assert!(out["provider_cli_problem"].is_null());
    assert_eq!(guests, [true]);
    assert_eq!(f.restarts.get(), 1);
    let root = f.dir.path().join("runtime");
    assert!(!archive.exists());
    fs::remove_file(root.join("codex/current/codex-path/rg")).unwrap();
    // Only the damaged provider needs its input again.
    fs::write(&archive, repair).unwrap();
    assert!(f.host().needs_work());
    assert_eq!(
        f.converge(&["app-dev"], &["env", "refresh", "logout"]).1,
        [true]
    );
    assert!(root.join("codex/current/codex-path/rg").exists());
    assert!(!archive.exists());
    fs::remove_file(root.join("bin/claude")).unwrap();
    let grok = &mut f.pins[3];
    let bad = f.dir.path().join("bad");
    fs::write(&bad, b"wrong target").unwrap();
    grok.artifact.sha256 = orbit_agent_tools::agent_install::runtime::sha256_file(&bad).unwrap();
    fs::rename(bad, f.dir.path().join("cache").join(&grok.artifact.sha256)).unwrap();
    let failed_input = f.dir.path().join("cache").join(&grok.artifact.sha256);
    let (out, guests) = f.converge(&["app-dev"], &["env", "refresh", "logout"]);
    assert!(failed_input.is_file());
    assert_eq!(out["roles"]["app-dev"]["status"], "failed");
    assert_eq!(guests, [true]);
    assert_eq!(f.restarts.get(), 1);
    let unit = f.units.borrow()[0].clone();
    f.units.borrow_mut().push(unit);
    assert_eq!(
        f.converge(&[], &[]).0["provider_cli_problem"],
        "conn.host_conn_server_ambiguous"
    );
}

#[test]
fn provider_cli_host_reports_a_service_outside_the_conn_server_release_tree() {
    for user in [true, false] {
        let f = Fixture::new(user);
        let host = f.host();
        let state = f.dir.path().join("state");
        // The Hub cannot replace this Conn Server, yet the service runs the CLIs.
        assert!(host.observe_conn_server().is_none());
        assert!(f.converge(&[], ADOPT).0["provider_cli_problem"].is_null());
        let report = host.report_clis(&state, false).unwrap();
        assert_eq!(report.host, Some(HostUse::Managed));
        assert_eq!(report.active, ApprovedSet::core().versions());
        assert_eq!(report.approved, None);

        f.units.borrow_mut().clear();
        assert!(host.report_clis(&state, false).is_none());
        assert_eq!(host.report_clis(&state, true).unwrap().host, None);
    }
}

#[test]
fn provider_cli_host_reports_a_failed_install_while_the_service_is_busy() {
    let mut f = Fixture::new(true);
    let approved = ApprovedSet::core();
    let state = f.dir.path().join("state");
    provider_cli::save_approved(&state, &approved).unwrap();
    let good = std::mem::replace(&mut f.pins[3].artifact.sha256, "ab".repeat(32));
    let (out, _) = f.converge(&[], &["env", "active", "logout"]);
    assert_eq!(out["provider_cli_problem"], BUSY);
    let report = f.host().report_clis(&state, false).unwrap();
    assert_eq!(
        report.failed.as_deref(),
        Some("conn.provider_install_failed")
    );
    assert_eq!(report.rollout(&approved), Rollout::Failed);

    // The three that were published still have to be taken up, whatever the fourth download does.
    let out = f.converge(&[], ADOPT).0;
    assert_eq!(out["provider_cli_problem"], "conn.provider_install_failed");
    assert_eq!(f.restarts.get(), 1);
    let report = f.host().report_clis(&state, false).unwrap();
    assert_eq!(report.rollout(&approved), Rollout::Failed);
    assert_eq!(report.host, Some(HostUse::Managed));
    let mut serving = approved.versions();
    serving.remove("grok");
    assert_eq!(report.active, serving);

    f.pins[3].artifact.sha256 = good;
    assert!(f.converge(&[], &["env", "refresh", "logout"]).0["provider_cli_problem"].is_null());
    assert_eq!(f.restarts.get(), 1);
    let report = f.host().report_clis(&state, false).unwrap();
    assert_eq!(report.rollout(&approved), Rollout::Current);
}

#[test]
fn provider_cli_host_waits_for_an_order_before_it_uses_published_releases() {
    let f = Fixture::new(true);
    let state = f.dir.path().join("state");
    let mut host = f.host();
    // An earlier agent published its own releases while the service was busy.
    roles::Run::default()
        .providers(&host.root, &host.cache, host.pins.as_ref().unwrap())
        .unwrap();
    let published = host
        .pins
        .take()
        .unwrap()
        .map(|pin| (pin.cli.folder().to_owned(), pin.version));
    for marked in [false, true] {
        if marked {
            fs::write(&host.pending, "pending\n").unwrap();
        }
        assert!(!host.needs_work());
        for requested in [false, true] {
            let prepared = host.prepare(&mut roles::Run::default(), requested, true, false);
            assert!(matches!(prepared, Ok(None)));
        }
        let report = host.report_clis(&state, false).unwrap();
        assert_eq!(report.host, Some(HostUse::Pending));
        // The Hub reads its baseline from them.
        assert!(report.approved.is_none());
        assert_eq!(report.active, published.clone().into());
    }
    assert!(!f.dir.path().join("system").exists() && !f.dir.path().join("user").exists());
    assert_eq!((f.restarts.get(), f.reloads.get()), (0, 0));

    assert!(f.converge(&[], ADOPT_AFTER_RESTART).0["provider_cli_problem"].is_null());
    assert_eq!(f.restarts.get(), 1);
    assert_eq!(
        host.report_clis(&state, false).unwrap().host,
        Some(HostUse::Managed)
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
        "conn.host_conn_server_missing"
    );
    assert!(!host.pending.exists());
    assert!(!host.needs_work());
    assert!(f.converge(&[], &[]).0["provider_cli_problem"].is_null());
    assert_eq!(f.restarts.get(), 0);
    assert_eq!(f.reloads.get(), 1);
    assert!(host.installed());

    // A previously planned order arriving after removal cannot recreate the marker.
    assert_eq!(
        host.prepare(&mut roles::Run::default(), true, false, false)
            .map(|_| ()),
        Err("conn.host_conn_server_missing")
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
    assert_eq!(f.converge(&[], &[]).0["provider_cli_problem"], UNAVAILABLE);
    fs::remove_file(refusal).unwrap();
    fs::write(f.dir.path().join("replace"), "").unwrap();
    assert_eq!(
        f.converge(&[], &["env", "refresh", "logout"]).0["provider_cli_problem"],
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
    assert!(f.converge(&[], &["env", "refresh", "logout"]).0["provider_cli_problem"].is_null());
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
        "conn.host_conn_server_ambiguous"
    );
    let unit = f.units.borrow_mut().pop().unwrap();
    // The descriptor is still present but no longer resolves. Keep the
    // outstanding refresh until we can verify its service again.
    f.units.borrow_mut()[0].program[0] = f.dir.path().join("missing").display().to_string();
    assert_eq!(
        f.converge(&[], &[]).0["provider_cli_problem"],
        "conn.host_conn_server_missing"
    );
    assert!(host.pending.is_file());
    assert!(host.needs_work());
    f.units.borrow_mut()[0] = unit;
    assert!(f.converge(&[], &["env", "refresh", "logout"]).0["provider_cli_problem"].is_null());
    assert!(!host.needs_work());
}

#[test]
fn provider_cli_host_every_install_and_link_triggers_refresh() {
    let s = roles::tests::settings("orbit");
    for pin in Target::LinuxX64.pins(&ApprovedSet::core()) {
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

#[test]
fn conn_login_ensures_runtime_bin_on_path_for_login_and_non_login_shells() {
    use std::os::unix::fs::PermissionsExt as _;

    let dir = tempfile::tempdir().unwrap();
    let runtime = dir.path().join("runtime");
    let bin = runtime.join("bin");
    fs::create_dir_all(&bin).unwrap();
    let login = runtime.join("conn-login");
    fs::write(&login, LOGIN).unwrap();
    fs::set_permissions(&login, fs::Permissions::from_mode(0o755)).unwrap();

    // Fake account shell: for login command shells (`-ilc` / `-lc`), sets PATH to TEST_PROFILE_PATH
    // (simulating /etc/profile + ~/.profile) and runs `$2` via `/bin/sh -c` forwarding positional args.
    // For non-login invocations, prints the received arguments, PATH, and SHELL.
    let fake_shell = dir.path().join("fake-shell");
    fs::write(
        &fake_shell,
        r#"#!/bin/sh
if [ "$#" -ge 2 ] && { [ "$1" = -ilc ] || [ "$1" = -lc ]; }; then
    cmd=$2
    shift 2
    if [ -n "${TEST_PROFILE_PATH+x}" ]; then
        PATH=$TEST_PROFILE_PATH
        export PATH
    fi
    exec /bin/sh -c "$cmd" "$@"
fi
printf 'args=%s|path=%s|shell=%s\n' "$*" "$PATH" "$SHELL"
"#,
    )
    .unwrap();
    fs::set_permissions(&fake_shell, fs::Permissions::from_mode(0o755)).unwrap();

    let run = |path: &str, profile_path: Option<&str>, args: &[&str]| {
        let mut cmd = std::process::Command::new(&login);
        cmd.args(args)
            .env_clear()
            .env("PATH", path)
            .env("ORBIT_CONN_SHELL", &fake_shell);
        if let Some(p) = profile_path {
            cmd.env("TEST_PROFILE_PATH", p);
        }
        let out = cmd.output().unwrap();
        assert!(
            out.status.success(),
            "args={args:?} stderr={}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8(out.stdout).unwrap()
    };

    let root_str = runtime.display().to_string();
    let bin_str = bin.display().to_string();
    let php_bin = format!("{root_str}/php/8.5/bin");
    let bun_bin = format!("{root_str}/bun/1.3/bin");

    for flag in ["-ilc", "-lc"] {
        // 1. Profile already placed per-container runtime tools ahead of $bin: keep order, zero duplicates.
        let runtime_ordered = format!("{php_bin}:{bun_bin}:{bin_str}:/usr/bin:/bin");
        let got = run(
            "/usr/bin:/bin",
            Some(&runtime_ordered),
            &[flag, "printf '%s' \"$PATH\""],
        );
        assert_eq!(
            got, runtime_ordered,
            "{flag} must keep runtime php/bun ahead of bin without duplicating bin"
        );

        // 2. Profile prepended a shadow before $bin: move $bin to front with zero duplicates.
        let shadowed = format!("/shadow:{bin_str}:/usr/bin:/bin");
        let got = run(
            "/usr/bin:/bin",
            Some(&shadowed),
            &[flag, "printf '%s' \"$PATH\""],
        );
        assert_eq!(
            got,
            format!("{bin_str}:/shadow:/usr/bin:/bin"),
            "{flag} must defeat non-runtime shadows without duplicating bin"
        );

        // 3. Profile dropped $bin completely: prepend $bin once.
        let dropped = "/shadow:/usr/bin:/bin";
        let got = run(
            "/usr/bin:/bin",
            Some(dropped),
            &[flag, "printf '%s' \"$PATH\""],
        );
        assert_eq!(
            got,
            format!("{bin_str}:/shadow:/usr/bin:/bin"),
            "{flag} must restore dropped runtime bin at the front"
        );

        // 3b. Profile duplicated $bin: collapse to a single leading $bin.
        let duplicated = format!("{php_bin}:{bin_str}:/usr/bin:{bin_str}:/bin");
        let got = run(
            "/usr/bin:/bin",
            Some(&duplicated),
            &[flag, "printf '%s' \"$PATH\""],
        );
        assert_eq!(
            got,
            format!("{bin_str}:{php_bin}:/usr/bin:/bin"),
            "{flag} must remove duplicate runtime bin entries"
        );

        // 3c. Empty PATH entries (trailing/leading colons = POSIX CWD) are preserved verbatim.
        for (input, expected) in [
            ("/usr/bin:", format!("{bin_str}:/usr/bin:")),
            (":/usr/bin", format!("{bin_str}::/usr/bin")),
            (
                &format!("/shadow:{bin_str}:/usr/bin:"),
                format!("{bin_str}:/shadow:/usr/bin:"),
            ),
            ("", bin_str.clone()),
        ] {
            let got = run(
                "/usr/bin:/bin",
                Some(input),
                &[flag, "printf '%s' \"$PATH\""],
            );
            assert_eq!(
                got, expected,
                "{flag} must preserve empty PATH entries for input {input:?}"
            );
        }

        // 4. Positional arguments ($0, $1) and leading comments work identically to 2-arg form.
        let got = run(
            "/usr/bin:/bin",
            Some(&runtime_ordered),
            &[
                flag,
                "# comment before command\nprintf '%s|%s|%s' \"$0\" \"$1\" \"$PATH\"",
                "arg0",
                "arg1",
            ],
        );
        assert_eq!(
            got,
            format!("arg0|arg1|{runtime_ordered}"),
            "{flag} must forward positional arguments and keep PATH intact"
        );
        let got = run(
            "/usr/bin:/bin",
            Some(&shadowed),
            &[
                flag,
                "printf '%s|%s|%s' \"$0\" \"$1\" \"$PATH\"",
                "arg0",
                "arg1",
            ],
        );
        assert_eq!(
            got,
            format!("arg0|arg1|{bin_str}:/shadow:/usr/bin:/bin"),
            "{flag} with positional args must still defeat shadows without duplicating bin"
        );
    }

    // 5. Non-login invocations ensure $bin is on PATH without duplication.
    for args in [&["-c", "echo hi"][..], &["-ic", "echo hi"][..], &[][..]] {
        let got = run("/usr/bin:/bin", None, args);
        assert!(
            got.contains(&format!("|path={bin_str}:/usr/bin:/bin|")),
            "non-login invocation {args:?} must add runtime bin: {got}"
        );
        assert!(
            got.trim_end()
                .ends_with(&format!("|shell={}", fake_shell.display())),
            "SHELL must resolve to account shell: {got}"
        );
    }

    let existing = format!("{php_bin}:{bin_str}:/usr/bin:/bin");
    let got = run(&existing, None, &["-c", "echo hi"]);
    assert!(
        got.contains(&format!("|path={existing}|")),
        "existing runtime bin must stay deduplicated and in place: {got}"
    );
}

mod rollout;
