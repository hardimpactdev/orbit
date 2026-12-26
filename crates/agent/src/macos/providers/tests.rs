use super::*;
use host::{Account, Descriptor};
use orbit_agent::provider_cli::{self, AgentCli};
use orbit_agent_tools::agent_install::{self, launchd::Service, runtime::sha256_file};
use orbit_proto::provider_cli::{ApprovedSet, Report, Rollout};
use serde_json::{Value, json};
use std::{
    cell::{Cell, RefCell},
    io::{BufRead as _, BufReader, Write as _},
    net::{Ipv4Addr, TcpListener, TcpStream},
    os::unix::fs::PermissionsExt as _,
    path::PathBuf,
    process::{Child, Command, Stdio},
};

// A native arm64 executable with the four version formats and a disposable
// Conn Server CLI. The service blocks on its private stdin until bootout.
fn native(dir: &Path, version: &str) -> PathBuf {
    let source = dir.join("fixture.c");
    let output = dir.join("conn-server");
    let [claude, codex, agy, _] = Target::DarwinArm64.pins(&ApprovedSet::core());
    fs::write(&source, format!(r#"
#include <stdio.h>
#include <string.h>
#include <stdlib.h>
int main(int argc, char **argv) {{
    const char *name = strrchr(argv[0], '/');
    name = name ? name+1 : argv[0];
    if (!strcmp(argv[1],"serve") || !strcmp(argv[1],"hold")) {{
        if (!strcmp(argv[1],"hold") && !fopen(argv[2],"r")) return 1;
        puts("ready"); fflush(stdout); getchar(); return 0;
    }}
    if (!strcmp(argv[1],"auth")) {{
        if (!strcmp(argv[3],"revoke")) {{fclose(fopen("revoked","w"));return 0;}}
        if (fopen("refuse","r")) {{fputs("synthetic-private",stderr);return 1;}}
        puts("{{\"sessionId\":\"00000000-0000-0000-0000-000000000001\",\"token\":\"synthetic-private\"}}");return 0;
    }}
    if (!strcmp(name,"codex")) puts("codex-cli {}");
    else if (!strcmp(name,"claude")) puts("{} (Claude Code)");
    else if (!strcmp(name,"agy")) puts("{}");
    else puts("grok {}");
    return 0;
}}
"#, codex.version, claude.version, agy.version, version)).unwrap();
    assert!(
        Command::new("/usr/bin/cc")
            .arg(&source)
            .arg("-o")
            .arg(&output)
            .status()
            .unwrap()
            .success()
    );
    output
}

fn archive(dir: &Path, source: &Path, mut pin: Pin) -> Pin {
    let file = dir.join("archive");
    let tree = dir.join("package-tree");
    if pin.cli == AgentCli::Grok {
        fs::copy(source, &file).unwrap();
    } else {
        let mut files = vec![match pin.cli {
            AgentCli::Claude => "package/claude",
            AgentCli::Agy => "antigravity",
            _ => "bin/codex",
        }];
        if pin.cli == AgentCli::Codex {
            files.extend([
                "bin/codex-exec-server",
                "bin/codex-code-mode-host",
                "codex-path/rg",
                "codex-resources/voice/bin/codex-voice-host",
            ]);
        }
        for rel in files {
            let path = tree.join(rel);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::copy(source, path).unwrap();
        }
        let v = pin.version.clone();
        if pin.cli == AgentCli::Claude {
            fs::write(tree.join("package/package.json"),json!({"version":v,"name":"@anthropic-ai/claude-code-darwin-arm64","os":["darwin"],"cpu":["arm64"]}).to_string()).unwrap();
        }
        if pin.cli == AgentCli::Codex {
            let target = "aarch64-apple-darwin";
            fs::write(tree.join("codex-package.json"),json!({"version":v,"target":target,"entrypoint":"bin/codex","execServer":"bin/codex-exec-server","pathDir":"codex-path","resourcesDir":"codex-resources"}).to_string()).unwrap();
            fs::write(
                tree.join("codex-resources/voice/manifest.json"),
                json!({"appVersion":v,"appTarget":target}).to_string(),
            )
            .unwrap();
        }
        let mut tar = tar::Builder::new(flate2::write::GzEncoder::new(
            fs::File::create(&file).unwrap(),
            flate2::Compression::fast(),
        ));
        tar.append_dir_all(".", &tree).unwrap();
        tar.into_inner().unwrap().finish().unwrap();
        fs::remove_dir_all(tree).unwrap();
    }
    pin.artifact.sha256 = sha256_file(&file).unwrap();
    let path = dir.join(pin.cli.folder());
    fs::rename(file, &path).unwrap();
    pin.artifact.url = path.to_str().unwrap().to_owned();
    pin
}

struct Fixture {
    _dir: tempfile::TempDir,
    account: Account,
    source: PathBuf,
    user: bool,
    listener: TcpListener,
    pins: [Pin; 4],
    process: RefCell<Option<Child>>,
    restarts: Cell<usize>,
    ambiguous: Cell<bool>,
    enabled: Cell<bool>,
    foreign: Cell<bool>,
    fail_bootstrap: Cell<usize>,
    fail_bootout: Cell<bool>,
    drain: Cell<usize>,
}

impl Fixture {
    fn new(user: bool) -> Self {
        Self::with(user, Ipv4Addr::LOCALHOST, |_| {})
    }

    /// A Conn Server bound to `ip` only, with an edited launchd definition.
    fn with(user: bool, ip: Ipv4Addr, edit: impl FnOnce(&mut Value)) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let base = dir.path().canonicalize().unwrap();
        let account = Account {
            home: base.clone(),
            name: "fixture".into(),
            uid: crate::macos::host::effective_uid(),
            gid: rustix::process::getegid().as_raw(),
        };
        let listener = TcpListener::bind((ip, 0)).unwrap();
        let set = ApprovedSet::core();
        let binary = native(&base, &Target::DarwinArm64.pins(&set)[3].version);
        let pins = Target::DarwinArm64
            .pins(&set)
            .map(|pin| archive(&base, &binary, pin));
        let label = host::LAUNCHD_LABELS[usize::from(!user)];
        let folder = if user {
            "Library/LaunchAgents"
        } else {
            "Library/LaunchDaemons"
        };
        let source = base.join(folder).join(format!("{label}.plist"));
        fs::create_dir_all(source.parent().unwrap()).unwrap();
        let shadow = base.join(".vite-plus/bin");
        fs::create_dir_all(&shadow).unwrap();
        fs::copy("/usr/bin/false", shadow.join("codex")).unwrap();
        let path = format!(
            "{}:/user/bin:/opt/homebrew/bin:/bin:/usr/bin",
            shadow.display()
        );
        let shell = base.join("login-shell");
        fs::write(
            &shell,
            format!("#!/bin/sh\nexport PATH='{path}'\nexec /bin/sh -c \"$2\"\n"),
        )
        .unwrap();
        fs::set_permissions(&shell, fs::Permissions::from_mode(0o755)).unwrap();
        let mut plist = json!({"Label":label,"KeepAlive":true,"ProgramArguments":[binary,"serve","--port",listener.local_addr().unwrap().port().to_string()],
            "EnvironmentVariables":{"PATH":path,"SHELL":shell,"ROUTER":"synthetic-private"}});
        if !user {
            plist["UserName"] = json!("fixture");
            let args = plist["ProgramArguments"].as_array_mut().unwrap();
            args.insert(0, json!(format!("PATH={path}")));
            args.insert(0, json!("/usr/bin/env"));
        }
        edit(&mut plist);
        plist::to_file_xml(&source, &plist).unwrap();
        let f = Self {
            _dir: dir,
            account,
            source,
            user,
            listener,
            pins,
            process: RefCell::new(None),
            restarts: Cell::new(0),
            ambiguous: Cell::new(false),
            enabled: Cell::new(true),
            foreign: Cell::new(false),
            fail_bootstrap: Cell::new(0),
            fail_bootout: Cell::new(false),
            drain: Cell::new(0),
        };
        f.start();
        f
    }

    fn start(&self) {
        let job = self.descriptors().pop().unwrap().unwrap();
        let proc = Self::start_ready(
            Command::new(&job.program[0])
                .args(&job.program[1..])
                .env_clear()
                .envs(job.environment),
        );
        self.process.replace(Some(proc));
    }

    fn start_ready(command: &mut Command) -> Child {
        let mut proc = command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let mut ready = String::new();
        BufReader::new(proc.stdout.take().unwrap())
            .read_line(&mut ready)
            .unwrap();
        assert_eq!(ready, "ready\n");
        proc
    }
    fn stop(&self) {
        if let Some(mut child) = self.process.take() {
            drop(child.stdin.take());
            child.wait().unwrap();
        }
    }
    fn edit(&self, edit: impl FnOnce(&mut Value)) {
        let mut plist: Value = plist::from_file(&self.source).unwrap();
        edit(&mut plist);
        plist::to_file_xml(&self.source, &plist).unwrap();
    }
    fn root(&self) -> PathBuf {
        self.account.home.join("runtime")
    }
    fn report(&self) -> Report {
        report_from(self, self, &self.root(), &self.account.home.join("pending")).unwrap()
    }
    fn run_without_a_set(&self) -> Outcome<()> {
        self.with_conn_server(&[], || {
            reconcile(
                self,
                self,
                &self.root(),
                &self.account.home.join("pending"),
                &[],
                |_, _| panic!("no approved set, no download"),
            )
        })
    }
    fn run(&self, expected: &[&str]) -> Outcome<()> {
        self.with_conn_server(expected, || {
            reconcile(
                self,
                self,
                &self.root(),
                &self.account.home.join("pending"),
                &self.pins,
                |pin, path| {
                    fs::copy(&pin.artifact.url, path).map_err(|_| INSTALL)?;
                    Ok(())
                },
            )
        })
    }

    fn with_conn_server<T: std::fmt::Debug>(
        &self,
        expected: &[&str],
        execute: impl FnOnce() -> T,
    ) -> T {
        let listener = self.listener.try_clone().unwrap();
        listener.set_nonblocking(true).unwrap();
        let done = std::sync::atomic::AtomicBool::new(false);
        std::thread::scope(|scope| {
            let server = scope.spawn(|| {
                let mut steps = expected.iter();
                loop {
                    match listener.accept() {
                        Ok((stream, _)) => {
                            stream.set_nonblocking(false).unwrap();
                            if done.load(std::sync::atomic::Ordering::Acquire) {
                                break steps.next();
                            }
                            respond(stream, steps.next().expect("unexpected request"));
                        }
                        Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                            if done.load(std::sync::atomic::Ordering::Acquire) {
                                break steps.next();
                            }
                            std::thread::sleep(Duration::from_millis(5));
                        }
                        Err(err) => panic!("accept failed: {err}"),
                    }
                }
            });
            let result = execute();
            done.store(true, std::sync::atomic::Ordering::Release);
            assert_eq!(
                server.join().unwrap(),
                None,
                "steps {expected:?}, result {result:?}"
            );
            result
        })
    }
}
impl Drop for Fixture {
    fn drop(&mut self) {
        self.stop()
    }
}
impl HostSystem for Fixture {
    fn descriptors(&self) -> Vec<Result<Descriptor, String>> {
        if !self.source.exists() {
            return vec![];
        }
        let doc = plist::from_file(&self.source).unwrap();
        let job = host::parse_launchd_job(&self.source, &doc, self.user.then_some(&self.account));
        if self.ambiguous.get() {
            vec![job, Err("synthetic-private".into())]
        } else {
            vec![job]
        }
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
    fn registration(&self, _: &Job) -> Outcome<Option<Service>> {
        if let Some(child) = self.process.borrow().as_ref() {
            return Ok(Some(Service {
                state: Some("running".into()),
                pid: Some(child.id()),
            }));
        }
        Ok((self.drain.get() > 0).then(|| Service {
            state: Some("SIGTERMed".into()),
            pid: None,
        }))
    }
    fn wait_for_drain(&self) {
        self.drain.set(self.drain.get() - 1);
    }
    fn enabled(&self, _: &Job) -> Outcome<()> {
        self.enabled.get().then_some(()).ok_or(DISABLED)
    }
    fn holds_address(&self, ip: Ipv4Addr) -> Outcome<bool> {
        Ok(!self.foreign.get() && crate::macos::host::holds_address(ip).unwrap())
    }
    fn bootout(&self, target: &str) -> Outcome<()> {
        let expected = if self.user {
            format!("gui/{}/{}", self.account.uid, host::LAUNCHD_LABELS[0])
        } else {
            format!("system/{}", host::LAUNCHD_LABELS[1])
        };
        assert_eq!(target, expected);
        self.stop();
        if self.fail_bootout.get() {
            return Err(UNAVAILABLE);
        }
        Ok(())
    }
    fn bootstrap(&self, domain: &str, path: &Path) -> Outcome<()> {
        assert_eq!(domain.starts_with("gui/"), self.user);
        assert_eq!(path, self.source);
        assert_eq!(self.drain.get(), 0);
        assert!(self.process.borrow().is_none());
        if self.fail_bootstrap.get() > 0 {
            self.fail_bootstrap.set(self.fail_bootstrap.get() - 1);
            return Err(UNAVAILABLE);
        }
        self.start();
        self.restarts.set(self.restarts.get() + 1);
        Ok(())
    }
}
/// The text of a client's next frame, unmasked.
fn read_frame(reader: &mut impl std::io::Read) -> Value {
    let mut head = [0; 2];
    reader.read_exact(&mut head).unwrap();
    let mut len = usize::from(head[1] & 127);
    if len == 126 {
        let mut long = [0; 2];
        reader.read_exact(&mut long).unwrap();
        len = usize::from(u16::from_be_bytes(long));
    }
    let mut mask = [0; 4];
    reader.read_exact(&mut mask).unwrap();
    let mut data = vec![0; len];
    reader.read_exact(&mut data).unwrap();
    for (i, b) in data.iter_mut().enumerate() {
        *b ^= mask[i % 4];
    }
    serde_json::from_slice(&data).unwrap()
}

fn send_frame(stream: &mut impl std::io::Write, text: &str) {
    let mut frame = vec![0x81, 126];
    frame.extend_from_slice(&u16::try_from(text.len()).unwrap().to_be_bytes());
    frame.extend_from_slice(text.as_bytes());
    stream.write_all(&frame).unwrap();
}

/// What the idle check's `call` gets at `step`.
fn activity(step: &str, sequence: u64, call: &Value) -> Value {
    if step == "unreadable" {
        return json!({"kind":"snapshot","note":"synthetic-private"});
    }
    if matches!(step, "active" | "shell") {
        assert_eq!(call["tag"], "orchestration.subscribeShell");
        let status = if step == "active" { "running" } else { "idle" };
        return json!({"kind":"snapshot","snapshot":{
            "snapshotSequence":sequence,
            "threads":[{"id":"mcp:launch:one","status":status}],
            "archivedThreads":[]
        }});
    }
    assert_eq!(call["tag"], "orchestration.subscribeThread");
    assert_eq!(call["payload"]["threadId"], "mcp:launch:one");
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
    json!({"kind":"snapshot","snapshotSequence":sequence,"projection":{
        "thread":{"id":"mcp:launch:one","activeProviderThreadId":"native"},
        "providerThreads":[{"id":"native","providerSessionId":"current"}],
        "providerSessions":[
            {"id":"replaced","status":"ready","createdAt":"2020-01-01T00:00:00.000Z",
             "updatedAt":written(step == "detached")},
            {"id":"current","status":session,"createdAt":"2020-01-02T00:00:00.000Z",
             "updatedAt":written(step != "restarted")}
        ],
        "runs":[{"status":run}],
        "subagents":[]
    }})
}

fn respond(stream: TcpStream, step: &str) {
    // The same answer after an unrelated change moved the server's sequence.
    let (step, sequence) = match step.strip_suffix("-later") {
        Some(step) => (step, 8),
        None => (step, 7),
    };
    let mut reader = BufReader::new(stream);
    let mut request = String::new();
    while !request.ends_with("\r\n\r\n") {
        assert_ne!(reader.read_line(&mut request).unwrap(), 0)
    }
    if !step.ends_with("env") {
        assert!(request.contains("Authorization: Bearer synthetic-private"))
    }
    let body = match step {
        "env" | "other-env" => {
            assert!(request.starts_with("GET /.well-known"));
            assert!(!request.contains("Authorization"));
            json!({"environmentId":if step == "env" { "fixture" } else { "other" }})
        }
        "logout" => {
            assert!(request.starts_with("POST /api/auth/logout"));
            json!({})
        }
        "refused" => {
            reader
                .get_mut()
                .write_all(b"HTTP/1.1 403 Forbidden\r\n\r\nsynthetic-private")
                .unwrap();
            return;
        }
        "active" | "shell" | "running" | "stopped" | "queued" | "detached" | "restarted"
        | "unreadable" => {
            // The idle check only calls over the WebSocket, whose names no release changes.
            assert!(request.starts_with("GET /ws?orchestrationProtocol=2 "));
            assert!(!request.contains("Orchestration-Protocol"));
            reader
                .get_mut()
                .write_all(b"HTTP/1.1 101 Switching Protocols\r\n\r\n")
                .unwrap();
            let call = read_frame(&mut reader);
            let item = activity(step, sequence, &call);
            let chunk = json!({"_tag":"Chunk","requestId":call["id"],"values":[item]});
            send_frame(reader.get_mut(), &chunk.to_string());
            return;
        }
        "ws" | "stale" | "template" | "template-stale" => {
            assert!(request.starts_with("GET /ws?"));
            reader
                .get_mut()
                .write_all(b"HTTP/1.1 101 Switching Protocols\r\n\r\n")
                .unwrap();
            let mut tags = vec!["server.getConfig", "server.refreshProviders"];
            if step.ends_with("stale") {
                tags.push("server.refreshProviders");
            }
            let version = if step.ends_with("stale") {
                "0.0.0"
            } else {
                orbit_agent::pins::CODEX_VERSION
            };
            for tag in tags {
                let req = read_frame(&mut reader);
                assert_eq!(req["tag"], tag);
                let mut providers = json!([{
                    "driver":"codex", "instanceId":"codex", "enabled":true,
                    "installed":true, "version":version
                },{"driver":"grok","instanceId":"off","enabled":false,"installed":false},
                   {"driver":"claudeAgent","instanceId":"custom","enabled":true,"installed":true,"version":"private"}]);
                if step.starts_with("template") {
                    providers.as_array_mut().unwrap().push(json!({"driver":"antigravity","instanceId":"agy","enabled":true,"installed":true,"version":orbit_agent::pins::AGY_VERSION}));
                }
                let reply = json!({
                    "_tag":"Exit", "requestId":req["id"],
                    "exit":{"_tag":"Success","value":{"providers":providers,"settings":{"providerInstances":{"custom":{"config":{"binaryPath":"/private/claude"}}}}}}
                })
                .to_string();
                send_frame(reader.get_mut(), &reply);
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

/// [`ADOPT`] with a completed thread whose only live session predates the server's restart.
const ADOPT_AFTER_RESTART: &[&str] = &[
    "env",
    "shell",
    "restarted",
    "shell",
    "logout",
    "env",
    "ws",
    "logout",
];

const REFRESH: &[&str] = &["env", "ws", "logout"];

#[test]
fn mac_provider_host_busy_and_unreadable_then_idle_login_path() {
    let f = Fixture::new(true);
    let original = fs::read(&f.source).unwrap();
    let approved = ApprovedSet::core();
    provider_cli::save_approved(&f.account.home, &approved).unwrap();
    for (steps, problem) in [
        (&["env", "active", "logout"][..], BUSY),
        (&["env", "shell", "running", "logout"], BUSY),
        (&["env", "shell", "detached", "logout"], BUSY),
        (&["env", "shell", "running-later", "logout"], BUSY),
        (&["env", "shell", "stopped", "active-later", "logout"], BUSY),
        (&["env", "shell", "stopped-later", "logout"], INCONCLUSIVE),
        (
            &["env", "shell", "stopped", "shell-later", "logout"],
            INCONCLUSIVE,
        ),
        (&["env", "refused", "logout"], CHECK_FAILED),
        (&["env", "unreadable", "logout"], CHECK_FAILED),
        (&["env", "shell", "unreadable", "logout"], CHECK_FAILED),
    ] {
        assert_eq!(f.run(steps), Err(problem));
        assert_eq!(fs::read(&f.source).unwrap(), original);
        assert_eq!(f.restarts.get(), 0);
        // Every release is published, but the serving process still resolves its earlier path.
        assert!(f.pins.iter().all(|pin| releases::ready(&f.root(), pin)));
        let report = f.report();
        assert_eq!(report.host, Some(HostUse::Pending));
        assert!(report.active.is_empty() && report.failed.is_none());
        assert_eq!(report.rollout(&approved), Rollout::Pending);
    }
    assert_eq!(f.run(ADOPT), Ok(()));
    let report = f.report();
    assert_eq!(report.active, approved.versions());
    assert_eq!(report.rollout(&approved), Rollout::Current);
    let job = f.descriptors().pop().unwrap().unwrap();
    let env = job
        .environment
        .into_iter()
        .collect::<std::collections::BTreeMap<_, _>>();
    assert_eq!(env["ROUTER"], "synthetic-private");
    assert_eq!(
        env["PATH"],
        format!(
            "{}/bin:{}/.vite-plus/bin:/user/bin:/opt/homebrew/bin:/bin:/usr/bin",
            f.root().display(),
            f.account.home.display()
        )
    );
    let output = Command::new(&env["SHELL"])
        .args(["-ilc", "codex --version"])
        .env_clear()
        .envs(&env)
        .output()
        .unwrap();
    assert!(output.status.success());
    assert_eq!(
        String::from_utf8_lossy(&output.stdout).trim(),
        format!("codex-cli {}", f.pins[1].version)
    );
    assert_eq!(f.run(&[]), Ok(()));
    assert_eq!(f.restarts.get(), 1);
}

/// True when an unsigned test binary can both connect to and accept on `ip` (macOS Application Firewall blocks
/// incoming connections to unsigned binaries on non-loopback interfaces).
fn can_self_accept(ip: Ipv4Addr) -> bool {
    let Ok(listener) = TcpListener::bind((ip, 0)) else {
        return false;
    };
    let Ok(addr) = listener.local_addr() else {
        return false;
    };
    if listener.set_nonblocking(true).is_err() {
        return false;
    }
    let Ok(_client) = TcpStream::connect_timeout(&addr, Duration::from_millis(200)) else {
        return false;
    };
    let deadline = std::time::Instant::now() + Duration::from_millis(200);
    while std::time::Instant::now() < deadline {
        match listener.accept() {
            Ok(_) => return true,
            Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                std::thread::sleep(Duration::from_millis(5));
            }
            Err(_) => return false,
        }
    }
    false
}

#[test]
fn mac_provider_host_uses_only_its_own_listen_address() {
    // CI Macs have a network, so one interface holds an address besides loopback.
    let non_loopback: Vec<Ipv4Addr> = crate::macos::vmpal::tunnel::host_interfaces()
        .unwrap()
        .into_iter()
        .filter(|i| i.up && !i.addr.is_loopback())
        .map(|i| i.addr)
        .collect();
    assert!(!non_loopback.is_empty(), "a non-loopback IPv4 address");
    let reachable_non_loopback = non_loopback.iter().copied().find(|&ip| can_self_accept(ip));
    let foreign_ip = reachable_non_loopback.unwrap_or(non_loopback[0]);
    assert!(crate::macos::host::holds_address(foreign_ip).unwrap());

    let f = Fixture::with(true, foreign_ip, |plist| {
        let args = plist["ProgramArguments"].as_array_mut().unwrap();
        args.push(json!(format!("--host={foreign_ip}")));
    });
    let original = fs::read(&f.source).unwrap();
    // The server still listens there, so any request would reach it.
    f.foreign.set(true);
    assert_eq!(f.run(&[]), Err(ADDRESS));
    assert_eq!(fs::read(&f.source).unwrap(), original);
    assert_eq!(f.restarts.get(), 0);

    if let Some(_ip) = reachable_non_loopback {
        f.foreign.set(false);
        assert_eq!(f.run(ADOPT), Ok(()));
        assert_eq!(f.run(&[]), Ok(()));
        assert_eq!(f.restarts.get(), 1);
    } else {
        // When macOS Application Firewall blocks unsigned non-loopback accepts, exercise the explicit `--host`
        // adoption path on loopback so the test stays deterministic without hanging.
        let local = Fixture::with(true, Ipv4Addr::LOCALHOST, |plist| {
            let args = plist["ProgramArguments"].as_array_mut().unwrap();
            args.push(json!("--host=127.0.0.1"));
        });
        assert_eq!(local.run(ADOPT), Ok(()));
        assert_eq!(local.run(&[]), Ok(()));
        assert_eq!(local.restarts.get(), 1);
    }
}

#[test]
fn mac_provider_host_path_state_job_switches_only_while_its_condition_holds() {
    let f = Fixture::with(false, Ipv4Addr::LOCALHOST, |plist| {
        plist["RunAtLoad"] = json!(false);
    });
    let (present, absent) = (f.account.home.join("ready"), f.account.home.join("paused"));
    let keep_alive = |value: Value| f.edit(|plist| plist["KeepAlive"] = value);
    let paths = json!({present.to_str().unwrap(): true, absent.to_str().unwrap(): false});
    for (value, problem) in [
        (json!({"SuccessfulExit":false}), UNSUPPORTED),
        (json!({"PathState":paths}), CONDITION),
    ] {
        // Conditions count next to RunAtLoad too.
        f.edit(|plist| plist["RunAtLoad"] = json!(true));
        keep_alive(value);
        let original = fs::read(&f.source).unwrap();
        assert_eq!(f.run(&[]), Err(problem));
        assert_eq!(fs::read(&f.source).unwrap(), original);
    }
    f.edit(|plist| plist["RunAtLoad"] = json!(false));
    for (value, problem) in [
        (json!(false), UNSUPPORTED),
        (json!({}), UNSUPPORTED),
        (json!({"PathState":{}}), UNSUPPORTED),
        (json!({"SuccessfulExit":false}), UNSUPPORTED),
        (json!({"PathState":paths,"Crashed":true}), UNSUPPORTED),
        (json!({"PathState":paths}), CONDITION),
    ] {
        keep_alive(value);
        let original = fs::read(&f.source).unwrap();
        assert_eq!(f.run(&[]), Err(problem));
        assert_eq!(fs::read(&f.source).unwrap(), original);
    }
    fs::write(&present, "").unwrap();
    fs::write(&absent, "").unwrap();
    assert_eq!(f.run(&[]), Err(CONDITION));
    fs::remove_file(&absent).unwrap();
    f.edit(|plist| plist["Disabled"] = json!(true));
    assert_eq!(f.run(&[]), Err(DISABLED));
    assert!(!f.root().exists());
    assert_eq!(f.restarts.get(), 0);

    f.edit(|plist| plist["Disabled"] = json!(false));
    assert_eq!(f.run(ADOPT), Ok(()));
    assert_eq!(f.run(&[]), Ok(()));
    assert_eq!(f.restarts.get(), 1);
}

#[test]
fn mac_provider_host_reports_each_cause_with_its_own_code() {
    let f = Fixture::new(true);
    assert_eq!(f.run(&["other-env"]), Err(IDENTITY));
    assert_eq!(f.run(&["env", "active", "logout"]), Err(BUSY));
    assert_eq!(f.restarts.get(), 0);
    // After the switch another server's answer does not count either.
    let mut steps = ADOPT.to_vec();
    steps.insert(5, "other-env");
    assert_eq!(f.run(&steps), Ok(()));
    assert_eq!(f.restarts.get(), 1);

    let closed = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = closed.local_addr().unwrap().port().to_string();
    drop(closed);
    let f = Fixture::with(true, Ipv4Addr::LOCALHOST, |plist| {
        plist["ProgramArguments"][3] = json!(port);
    });
    assert_eq!(f.run(&[]), Err(UNREACHABLE));
    f.edit(|plist| plist["KeepAlive"] = json!({"SuccessfulExit":false}));
    assert_eq!(f.run(&[]), Err(UNSUPPORTED));
    assert_eq!(f.restarts.get(), 0);
}

#[test]
fn mac_provider_host_daemon_stale_process_retries_refresh_and_revokes() {
    let f = Fixture::new(false);
    assert_eq!(f.run(ADOPT), Ok(()));
    let adopted = fs::read(&f.source).unwrap();
    // launchd still has a stale definition even though the file is correct.
    f.stop();
    let mut stale: Value = plist::from_file(&f.source).unwrap();
    stale["EnvironmentVariables"]["PATH"] = json!("/usr/bin:/bin");
    stale["ProgramArguments"][1] = json!("PATH=/usr/bin:/bin");
    plist::to_file_xml(&f.source, &stale).unwrap();
    f.start();
    fs::write(&f.source, adopted).unwrap();
    assert_eq!(f.run(&["env", "shell", "queued", "logout"]), Err(BUSY));
    assert_eq!(f.run(ADOPT), Ok(()));
    fs::remove_file(f.root().join("bin/agy")).unwrap();
    assert_eq!(f.run(&["env", "stale", "refused"]), Err(PENDING));
    assert!(f.account.home.join("revoked").exists());
    fs::write(f.account.home.join("refuse"), "").unwrap();
    assert_eq!(f.run(&["env"]), Err(PENDING));
    fs::remove_file(f.account.home.join("refuse")).unwrap();
    assert_eq!(f.run(REFRESH), Ok(()));
    assert_eq!(f.run(&[]), Ok(()));
    assert_eq!(f.restarts.get(), 2);
}

#[test]
fn mac_provider_host_absent_and_ambiguous_are_untouched() {
    let f = Fixture::new(true);
    f.ambiguous.set(true);
    assert_eq!(f.run(&[]), Err("conn.host_station_ambiguous"));
    fs::remove_file(&f.source).unwrap();
    assert_eq!(f.run(&[]), Ok(()));
    assert!(!f.root().exists());
    assert_eq!(f.restarts.get(), 0);
}

#[test]
fn mac_provider_host_partial_failure_retains_open_binary_and_refreshes() {
    let mut f = Fixture::new(false);
    assert_eq!(f.run(ADOPT), Ok(()));
    let bin = f.root().join("bin/grok");
    let original = sha256_file(&bin).unwrap();
    let handle = fs::File::open(&bin).unwrap();
    let pin = f.pins[3].clone();
    f.pins[3].version = "99.0.0".into();
    f.pins[3].artifact.sha256 = "bad".into();
    fs::remove_file(f.root().join("claude/current")).unwrap();
    assert_eq!(f.run(REFRESH), Err(INSTALL));
    assert_eq!(sha256_file(&bin).unwrap(), original);
    assert!(releases::ready(&f.root(), &f.pins[0]));
    f.pins[3].artifact.sha256 = pin.artifact.sha256;
    assert_eq!(f.run(&[]), Err(INSTALL)); // wrong reported version
    assert_eq!(sha256_file(&bin).unwrap(), original);
    assert_eq!(
        handle.metadata().unwrap().len(),
        fs::metadata(&bin).unwrap().len()
    );
    assert_eq!(f.restarts.get(), 1);
}

#[test]
fn mac_provider_host_reports_a_failed_install_while_the_server_is_busy() {
    let mut f = Fixture::new(true);
    let approved = ApprovedSet::core();
    provider_cli::save_approved(&f.account.home, &approved).unwrap();
    let good = std::mem::replace(&mut f.pins[3].artifact.sha256, "ab".repeat(32));
    assert_eq!(f.run(&["env", "active", "logout"]), Err(BUSY));
    assert_eq!(f.report().failed.as_deref(), Some(INSTALL));
    assert_eq!(f.report().rollout(&approved), Rollout::Failed);
    // The three that were published are taken up, whatever the fourth download does.
    assert_eq!(f.run(ADOPT), Err(INSTALL));
    let mut serving = approved.versions();
    serving.remove("grok");
    let report = f.report();
    assert_eq!(report.host, Some(HostUse::Managed));
    assert_eq!(report.active, serving);
    assert_eq!(report.rollout(&approved), Rollout::Failed);
    f.pins[3].artifact.sha256 = good;
    assert_eq!(f.run(REFRESH), Ok(()));
    assert_eq!(f.report().rollout(&approved), Rollout::Current);

    // An upgrade that cannot be downloaded leaves the versions that serve in the report.
    f.pins[3].version = "99.0.0".into();
    f.pins[3].artifact.sha256 = "ab".repeat(32);
    assert_eq!(f.run(&[]), Err(INSTALL));
    let report = f.report();
    assert_eq!(report.failed.as_deref(), Some(INSTALL));
    assert_eq!(report.host, Some(HostUse::Managed));
    assert_eq!(report.active, approved.versions());
}

#[test]
fn mac_provider_host_a_rolled_back_agent_activates_a_later_set() {
    let mut f = Fixture::new(true);
    assert_eq!(f.run(ADOPT), Ok(()));
    let dir = tempfile::tempdir().unwrap();
    let binary = native(dir.path(), "1.0.0");
    let mut pin = f.pins[3].clone();
    pin.version = "1.0.0".into();
    f.pins[3] = archive(dir.path(), &binary, pin);
    let state = &f.account.home;
    let grok = || provider_cli::active(&f.root(), AgentCli::Grok);
    let before = grok();
    // The swap still runs, or the version it gave up is asking: nothing changes.
    save_install_record(state, orbit_proto::InstallOutcome::Swapping);
    assert_eq!(converge_current(state, Some("old"), || f.run(&[])), Ok(()));
    save_install_record(state, orbit_proto::InstallOutcome::RolledBack);
    assert_eq!(converge_current(state, Some("new"), || f.run(&[])), Ok(()));
    assert_eq!(grok(), before);
    // The previous agent runs on and takes up the set it was ordered.
    assert_eq!(
        converge_current(state, Some("old"), || f.run(REFRESH)),
        Ok(())
    );
    assert_eq!(grok().as_deref(), Some("1.0.0"));
    assert_eq!(converge_current(state, Some("old"), || f.run(&[])), Ok(()));
}

/// An agent in Orbit.app has no version, and no agent Tool ever left an install record.
#[test]
fn mac_provider_host_an_agent_in_orbit_app_activates_and_goes_back_without_a_record() {
    let mut f = Fixture::new(true);
    let state = f.account.home.clone();
    let grok = |f: &Fixture| provider_cli::active(&f.root(), AgentCli::Grok);
    assert_eq!(converge_current(&state, None, || f.run(ADOPT)), Ok(()));
    let first = f.pins[3].clone();
    assert_eq!(grok(&f), Some(first.version.clone()));

    let dir = tempfile::tempdir().unwrap();
    let binary = native(dir.path(), "1.0.0");
    let mut pin = first.clone();
    pin.version = "1.0.0".into();
    f.pins[3] = archive(dir.path(), &binary, pin);
    assert_eq!(converge_current(&state, None, || f.run(REFRESH)), Ok(()));
    assert_eq!(grok(&f).as_deref(), Some("1.0.0"));

    f.pins[3] = first.clone();
    // A swap that moves this Mac to the agent Tool holds activation back.
    save_install_record(&state, orbit_proto::InstallOutcome::Swapping);
    assert_eq!(converge_current(&state, None, || f.run(&[])), Ok(()));
    assert_eq!(grok(&f).as_deref(), Some("1.0.0"));
    fs::remove_file(agent_install::record_path(&state)).unwrap();
    assert_eq!(converge_current(&state, None, || f.run(REFRESH)), Ok(()));
    assert_eq!(grok(&f), Some(first.version));
    // A record that cannot be read may belong to a running swap.
    fs::write(agent_install::record_path(&state), "{").unwrap();
    assert_eq!(converge_current(&state, None, || f.run(&[])), Err(PENDING));
}

/// The Hub goes back while a state tick still downloads the withdrawn release. Whether that download then fails or
/// succeeds, the earlier set is the one held, reported and active.
#[test]
fn mac_provider_host_going_back_during_a_download_wins_whatever_it_ends_with() {
    use std::sync::{
        Arc, Barrier,
        atomic::{AtomicBool, Ordering},
    };
    static STARTED: Barrier = Barrier::new(2);
    static FINISH: Barrier = Barrier::new(2);
    static ARRIVES: AtomicBool = AtomicBool::new(false);
    let f = Fixture::new(true);
    let state = f.account.home.clone();
    let approved = ApprovedSet::core();
    let mut withdrawn = approved.clone();
    withdrawn.grok.version = "1.0.0".into();
    let dir = tempfile::tempdir().unwrap();
    let binary = native(dir.path(), "1.0.0");
    let mut pins = f.pins.clone();
    pins[3].version = "1.0.0".into();
    pins[3] = archive(dir.path(), &binary, pins[3].clone());
    provider_cli::save_approved(&state, &approved).unwrap();
    assert_eq!(f.run(ADOPT), Ok(()));

    for (arrives, steps, outcome) in [(false, &[][..], Err(INSTALL)), (true, REFRESH, Ok(()))] {
        ARRIVES.store(arrives, Ordering::SeqCst);
        provider_cli::save_approved(&state, &withdrawn).unwrap();
        let mut ctx = crate::macos::nats::tests::ctx();
        ctx.state_dir = state.display().to_string();
        let ctx = Arc::new(ctx);
        let tick = ctx.sync.mutation_lock().try_lock_owned().unwrap();
        let order = std::thread::spawn({
            let (ctx, state) = (Arc::clone(&ctx), state.clone());
            let params = json!({"roles": [], "full": false, "provider_clis": approved});
            let withdrawn = withdrawn.clone();
            move || {
                STARTED.wait();
                let going_back = std::thread::spawn(move || {
                    crate::macos::nats::dispatch_order(
                        &ctx,
                        orbit_proto::action::NODE_CONVERGE,
                        &params,
                    )
                });
                std::thread::sleep(Duration::from_millis(200));
                assert!(!going_back.is_finished());
                assert_eq!(provider_cli::load_approved(&state), Some(withdrawn));
                FINISH.wait();
                going_back
            }
        });
        let ended = f.with_conn_server(steps, || {
            reconcile(
                &f,
                &f,
                &f.root(),
                &state.join("pending"),
                &pins,
                |pin, path| {
                    STARTED.wait();
                    FINISH.wait();
                    if !ARRIVES.load(Ordering::SeqCst) {
                        return Err(INSTALL);
                    }
                    fs::copy(&pin.artifact.url, path).map_err(|_| INSTALL)?;
                    Ok(())
                },
            )
        });
        assert_eq!(ended, outcome);
        drop(tick);
        assert!(order.join().unwrap().join().unwrap().ok);
        assert_eq!(provider_cli::load_approved(&state), Some(approved.clone()));
        assert_eq!(f.report().failed, None);
        // The next tick activates the earlier release from disk, when the download got in at all.
        assert_eq!(f.run(steps), Ok(()));
        assert_eq!(f.report().rollout(&approved), Rollout::Current);
    }
}

#[test]
fn mac_provider_host_rejects_wrong_arch_and_missing_helper() {
    let f = Fixture::new(true);
    let root = f.root();
    let mut bad = fs::read(&f.pins[3].artifact.url).unwrap();
    bad[4] = 7;
    let path = f.account.home.join("wrong");
    fs::write(&path, bad).unwrap();
    assert!(
        provider_cli::install(
            AgentCli::Grok,
            &root,
            "1",
            &sha256_file(&path).unwrap(),
            &path
        )
        .unwrap_err()
        .contains("wrong native target")
    );
    let archive = f.account.home.join("incomplete");
    let mut tar = tar::Builder::new(flate2::write::GzEncoder::new(
        fs::File::create(&archive).unwrap(),
        flate2::Compression::fast(),
    ));
    tar.append_path_with_name(&f.pins[3].artifact.url, "bin/codex")
        .unwrap();
    tar.into_inner().unwrap().finish().unwrap();
    assert!(
        provider_cli::install(
            AgentCli::Codex,
            &root,
            "1",
            &sha256_file(&archive).unwrap(),
            &archive
        )
        .unwrap_err()
        .contains("codex-code-mode-host")
    );
    assert!(!root.join("codex/1").exists());
}

#[test]
fn mac_provider_host_without_an_approved_set_keeps_its_clis() {
    let f = Fixture::new(true);
    assert_eq!(f.run(ADOPT), Ok(()));
    let active = |root: &Path| AgentCli::ALL.map(|cli| provider_cli::active(root, cli));
    let before = active(&f.root());
    assert!(before.iter().all(Option::is_some));
    assert_eq!(f.run_without_a_set(), Ok(()));
    assert_eq!(active(&f.root()), before);
}

/// The first tick of an agent in Orbit.app, on a Mac where an earlier agent published releases that the running
/// service does not use yet.
#[test]
fn mac_provider_host_waits_for_an_order_before_it_uses_published_releases() {
    let f = Fixture::new(true);
    let state = f.account.home.clone();
    let original = fs::read(&f.source).unwrap();
    releases::prepare(&f.root()).unwrap();
    for pin in &f.pins {
        releases::activate(
            &f.root(),
            pin,
            |pin, path| {
                fs::copy(&pin.artifact.url, path).map_err(|_| INSTALL)?;
                Ok(())
            },
            &mut false,
        )
        .unwrap();
    }
    let published = f
        .pins
        .each_ref()
        .map(|pin| (pin.cli.folder().to_owned(), pin.version.clone()));
    for marked in [false, true] {
        if marked {
            fs::write(state.join("pending"), "pending\n").unwrap();
        }
        assert_eq!(
            converge_current(&state, None, || f.run_without_a_set()),
            Ok(())
        );
        assert_eq!(fs::read(&f.source).unwrap(), original);
        assert!(!f.root().join("conn-login").exists());
        assert_eq!(state.join("pending").exists(), marked);
        assert_eq!(f.restarts.get(), 0);
        let report = f.report();
        assert_eq!(report.host, Some(HostUse::Pending));
        // The Hub reads its baseline from them.
        assert!(report.approved.is_none());
        assert_eq!(report.active, published.clone().into());
    }
    let approved = ApprovedSet::core();
    provider_cli::save_approved(&state, &approved).unwrap();
    assert_eq!(
        converge_current(&state, None, || f.run(ADOPT_AFTER_RESTART)),
        Ok(())
    );
    assert_eq!(f.restarts.get(), 1);
    assert_eq!(f.report().rollout(&approved), Rollout::Current);
}

#[test]
fn mac_provider_host_finishes_an_interrupted_restart_without_a_set() {
    let f = Fixture::new(true);
    f.drain.set(26);
    assert_eq!(f.run(&ADOPT[..5]), Err(RESTART));
    assert_eq!(f.restarts.get(), 0);
    f.drain.set(0);
    assert_eq!(f.run_without_a_set(), Ok(()));
    assert_eq!(f.restarts.get(), 1);
    assert_eq!(f.run_without_a_set(), Ok(()));
    assert_eq!(f.restarts.get(), 1);
}

#[test]
fn mac_provider_going_back_activates_the_release_on_disk_without_a_download() {
    let f = Fixture::new(true);
    let root = f.root();
    releases::prepare(&root).unwrap();
    let mut approved = Vec::new();
    for version in ["1.0.0", "1.1.0"] {
        let dir = tempfile::tempdir().unwrap();
        let binary = native(dir.path(), version);
        let mut pin = f.pins[3].clone();
        pin.version = version.into();
        let release = archive(dir.path(), &binary, pin);
        releases::activate(
            &root,
            &release,
            |pin, path| {
                fs::copy(&pin.artifact.url, path).map_err(|_| INSTALL)?;
                Ok(())
            },
            &mut false,
        )
        .unwrap();
        // The download goes away with its folder.
        approved.push(release);
    }
    assert_eq!(
        provider_cli::active(&root, AgentCli::Grok).as_deref(),
        Some("1.1.0")
    );
    for expect_change in [true, false, false] {
        let mut changed = false;
        releases::activate(
            &root,
            &approved[0],
            |_, _| panic!("the previous release is still on disk"),
            &mut changed,
        )
        .unwrap();
        assert_eq!(changed, expect_change);
        assert!(releases::ready(&root, &approved[0]));
        assert_eq!(
            provider_cli::active(&root, AgentCli::Grok).as_deref(),
            Some("1.0.0")
        );
    }
    assert_eq!(
        fs::read_link(root.join("grok/previous")).unwrap(),
        Path::new("1.1.0")
    );
    releases::prune(&root, std::slice::from_ref(&approved[0]));
    assert!(root.join("grok/1.1.0/grok").is_file());
}

#[test]
fn mac_provider_host_prune_retains_previous_and_in_use_releases() {
    let f = Fixture::new(true);
    let root = f.root();
    releases::prepare(&root).unwrap();
    let mut pin = f.pins[3].clone();
    for version in ["1.0.0", "1.1.0", "1.2.0"] {
        let dir = tempfile::tempdir().unwrap();
        let binary = native(dir.path(), version);
        pin.version = version.into();
        let release = archive(dir.path(), &binary, pin.clone());
        releases::activate(
            &root,
            &release,
            |pin, path| {
                fs::copy(&pin.artifact.url, path).unwrap();
                Ok(())
            },
            &mut false,
        )
        .unwrap();
    }
    let dir = root.join("grok");
    // Darwin's proc_listpidspath can miss an open file while other tests
    // churn the same process's descriptors. Give the reader its own process.
    let mut reader = Fixture::start_ready(
        Command::new(f.account.home.join("conn-server"))
            .arg("hold")
            .arg(dir.join("1.0.0/grok")),
    );
    assert_eq!(
        fs::read_link(dir.join("previous")).unwrap(),
        Path::new("1.1.0")
    );
    releases::prune(&root, std::slice::from_ref(&pin));
    assert!(dir.join("1.0.0/grok").is_file());
    assert!(reader.try_wait().unwrap().is_none());
    // wait closes the child's piped stdin, releasing the file before pruning again.
    assert!(reader.wait().unwrap().success());
    releases::prune(&root, std::slice::from_ref(&pin));
    assert!(!dir.join("1.0.0").exists());
    for name in ["previous", "current"] {
        assert!(dir.join(name).join("grok").is_file())
    }
}

#[test]
fn mac_provider_host_disabled_and_failed_bootstrap_preserve_definition() {
    let f = Fixture::new(true);
    let original = fs::read(&f.source).unwrap();
    f.enabled.set(false);
    assert_eq!(f.run(&[]), Err(DISABLED));
    // After a logout launchd has no process for the job, and its plist does
    // not say that it is disabled.
    f.stop();
    assert_eq!(f.run(&[]), Err(DISABLED));
    assert!(!f.root().exists());
    f.enabled.set(true);
    assert_eq!(f.run(&[]), Err(NOT_RUNNING));
    assert!(!f.root().exists());
    assert_eq!(fs::read(&f.source).unwrap(), original);
    assert_eq!(f.restarts.get(), 0);
    f.start();
    f.fail_bootstrap.set(1);
    assert_eq!(f.run(&ADOPT[..5]), Err(RESTART));
    assert_eq!(fs::read(&f.source).unwrap(), original);
    assert!(
        f.process
            .borrow_mut()
            .as_mut()
            .unwrap()
            .try_wait()
            .unwrap()
            .is_none()
    );
    assert_eq!(f.run(ADOPT), Ok(()));
    assert_eq!(f.run(&[]), Ok(()));
}

/// The record of a swap from `old` to `new`.
fn save_install_record(state: &Path, outcome: orbit_proto::InstallOutcome) {
    agent_install::write_json(
        &agent_install::record_path(state),
        &orbit_proto::InstallRecord {
            id: uuid::Uuid::nil(),
            version: "new".into(),
            previous: "old".into(),
            outcome,
            error: None,
            error_code: None,
            busy_reason: None,
            at: chrono::Utc::now(),
        },
    )
    .unwrap();
}

#[test]
fn mac_provider_host_non_full_after_swap_retries_busy_until_current() {
    let f = Fixture::new(true);
    let state = &f.account.home;
    let record = |outcome| save_install_record(state, outcome);
    let tick = |running, steps: &[&str]| converge_current(state, Some(running), || f.run(steps));
    record(orbit_proto::InstallOutcome::Swapping);
    assert_eq!(tick("new", &[]), Ok(()));
    record(orbit_proto::InstallOutcome::Installed);
    assert_eq!(tick("old", &[]), Ok(()));
    assert!(!f.root().exists());
    assert_eq!(tick("new", &["env", "active", "logout"]), Err(BUSY));
    assert!(state.join("pending").exists());
    assert_eq!(tick("new", ADOPT), Ok(()));
    assert!(!state.join("pending").exists());
    assert_eq!(tick("new", &[]), Ok(()));
    assert_eq!(f.restarts.get(), 1);
}

#[test]
fn mac_provider_host_failed_bootout_can_still_drain_and_unload() {
    let f = Fixture::new(false);
    f.fail_bootout.set(true);
    f.drain.set(18);
    assert_eq!(f.run(ADOPT), Ok(()));
    assert_eq!(f.run(&[]), Ok(()));
    assert_eq!(f.restarts.get(), 1);
}

#[test]
fn mac_provider_host_late_unload_recovers_only_our_job() {
    let f = Fixture::new(true);
    f.drain.set(26);
    assert_eq!(f.run(&ADOPT[..5]), Err(RESTART));
    assert_eq!(f.run(&[]), Err(NOT_RUNNING));
    f.drain.set(0);
    f.enabled.set(false);
    assert_eq!(f.run(&[]), Err(DISABLED));
    f.enabled.set(true);
    let edited = fs::read(&f.source).unwrap();
    let mut other = edited.clone();
    other.push(b'\n');
    fs::write(&f.source, other).unwrap();
    assert_eq!(f.run(&[]), Err(CHANGED));
    assert_eq!(f.restarts.get(), 0);
    fs::write(&f.source, edited).unwrap();
    assert_eq!(f.run(REFRESH), Ok(()));
    assert_eq!(f.restarts.get(), 1);
    f.stop();
    assert_eq!(f.run(&[]), Err(NOT_RUNNING));
    assert_eq!(f.restarts.get(), 1);
}

#[test]
fn mac_provider_host_double_bootstrap_failure_recovers_original_then_checks_idle() {
    let f = Fixture::new(false);
    let original = fs::read(&f.source).unwrap();
    f.fail_bootstrap.set(2);
    assert_eq!(f.run(&ADOPT[..5]), Err(RESTART));
    assert_eq!(fs::read(&f.source).unwrap(), original);
    assert!(f.process.borrow().is_none());
    assert_eq!(f.run(&["env", "active", "logout"]), Err(BUSY));
    assert_eq!(f.restarts.get(), 1);
    assert_eq!(f.run(ADOPT), Ok(()));
    assert_eq!(f.run(&[]), Ok(()));
    assert_eq!(f.restarts.get(), 2);
}

#[test]
fn mac_provider_host_launchctl_distinguishes_missing_draining_and_unreadable() {
    // Exercise the production command runner and parsers without using
    // either of the host's actual service labels in a live domain.
    let f = Fixture::new(false);
    let job = Job::discover(&f).unwrap().unwrap();
    let ctl = f.account.home.join("launchctl");
    let state = f.account.home.join("state");
    let pid = f.process.borrow().as_ref().unwrap().id();
    let label = host::LAUNCHD_LABELS[1];
    fs::write(
        &ctl,
        format!(
            r#"#!/bin/sh
set -eu
cd "${{0%/*}}"
state=$(cat state)
case "$1" in
    print)
        test "$2" = 'system/{label}'
        case "$state" in
            missing) echo 'Could not find service "{label}" in domain for system' >&2; exit 113 ;;
            unreadable) echo 'synthetic-private' >&2; exit 113 ;;
        esac
        printf '\tpath = %s\n\tstate = %s\n\tpid = {pid}\n' '{source}' "$state"
        ;;
    print-disabled)
        test "$2" = system
        printf 'disabled services = {{\n\t"{label}" => %s\n}}\n' "$state"
        ;;
    bootout)
        test "$2" = 'system/{label}'
        echo SIGTERMed > state
        exit 36
        ;;
    bootstrap)
        test "$2" = system && test "$3" = '{source}' || exit 1
        echo running > state
        ;;
    *) exit 1 ;;
esac
"#,
            source = f.source.display()
        ),
    )
    .unwrap();
    fs::set_permissions(&ctl, fs::Permissions::from_mode(0o755)).unwrap();
    let manager = launchd::Launchd(&ctl);
    fs::write(&state, "disabled").unwrap();
    assert_eq!(manager.enabled(&job), Err(DISABLED));
    fs::write(&state, "enabled").unwrap();
    assert_eq!(manager.enabled(&job), Ok(()));
    fs::write(&state, "unreadable").unwrap();
    assert_eq!(manager.registration(&job), Err(UNAVAILABLE));
    fs::write(&state, "missing").unwrap();
    assert_eq!(manager.registration(&job), Ok(None));
    manager.bootstrap("system", &f.source).unwrap();
    assert_eq!(manager.process(&job).unwrap().pid as u32, pid);
    assert_eq!(
        manager.bootout(&format!("system/{label}")),
        Err(UNAVAILABLE)
    );
    let service = manager.registration(&job).unwrap().unwrap();
    assert_eq!(service.state.as_deref(), Some("SIGTERMed"));
    assert!(matches!(manager.process(&job), Err(NOT_RUNNING)));
}

#[test]
fn mac_provider_template_native_publication_login_and_clean_boot() {
    use crate::cli::{
        ProviderFailure,
        ProviderPhase::{Install, Verify},
    };
    let f = Fixture::new(true);
    let run = |phase, steps: &[&str]| {
        let job = Job::discover(&f).unwrap().unwrap();
        f.with_conn_server(steps, || {
            template::maintain(&job, &f, phase, &f.root(), f.pins.clone(), |pin, path| {
                fs::copy(&pin.artifact.url, path).map_err(|_| INSTALL)?;
                Ok(())
            })
        })
    };
    // Only a boot loads the template, so conditions do not matter in a guest.
    f.edit(|plist| {
        plist["RunAtLoad"] = json!(true);
        plist["KeepAlive"] = json!({"SuccessfulExit":false});
    });
    assert_eq!(run(Install, &["env"]), Ok(true));
    assert_eq!(f.restarts.get(), 0);
    // The disk has changed, but this process still has the old environment.
    assert_eq!(run(Verify, &["env"]), Err(ProviderFailure::Startup));
    f.stop();
    f.start();
    for pin in &f.pins {
        fs::remove_file(&pin.artifact.url).unwrap();
    }
    assert_eq!(run(Verify, &["env", "template", "logout"]), Ok(false));
    assert_eq!(run(Install, &["env"]), Ok(false));
    let job = f.descriptors().pop().unwrap().unwrap();
    let env = job
        .environment
        .into_iter()
        .collect::<std::collections::BTreeMap<_, _>>();
    assert_eq!(env["ROUTER"], "synthetic-private");
    let login = Command::new(&env["SHELL"])
        .args(["-ilc", "command -v codex && codex --version"])
        .env_clear()
        .envs(&env)
        .output()
        .unwrap();
    assert!(login.status.success());
    assert_eq!(
        String::from_utf8_lossy(&login.stdout).trim(),
        format!(
            "{}/bin/codex\ncodex-cli {}",
            f.root().display(),
            f.pins[1].version
        )
    );
    assert_eq!(
        run(Verify, &["env", "template-stale", "logout"]),
        Err(ProviderFailure::Providers)
    );
    assert_eq!(
        run(Verify, &["env", "ws", "logout"]),
        Err(ProviderFailure::Providers)
    );
    assert_eq!(
        run(Verify, &["other-env"]),
        Err(ProviderFailure::ConnServer)
    );
    fs::remove_file(f.root().join("codex/current/bin/codex-exec-server")).unwrap();
    assert_eq!(run(Verify, &["env"]), Err(ProviderFailure::Version));
}

#[test]
fn mac_provider_template_refuses_bad_archive_and_missing_codex_helper() {
    let f = Fixture::new(true);
    let job = Job::discover(&f).unwrap().unwrap();
    let install = |pins: [Pin; 4]| {
        f.with_conn_server(&["env"], || {
            template::maintain(
                &job,
                &f,
                crate::cli::ProviderPhase::Install,
                &f.root(),
                pins,
                |pin, path| {
                    fs::copy(&pin.artifact.url, path).map_err(|_| INSTALL)?;
                    Ok(())
                },
            )
        })
    };
    let mut pins = f.pins.clone();
    pins[0].artifact.sha256 = "synthetic-wrong-digest".into();
    assert_eq!(install(pins), Err(crate::cli::ProviderFailure::Install));
    assert!(!f.root().join("bin/claude").exists());
    pins = f.pins.clone();
    pins[1].artifact = pins[0].artifact.clone();
    assert_eq!(install(pins), Err(crate::cli::ProviderFailure::Install));
    assert!(!f.root().join("bin/codex").exists());
    assert_eq!(f.restarts.get(), 0);
}
