use std::cell::RefCell;
use std::collections::BTreeMap;

use serde_json::json;

use super::*;

const SID: &str = "0b6f1f0e-3c2a-4b8e-9d4f-2a1b3c4d5e6f";
const ENV: &str = "8d2c7a51-6f0e-4c1b-a9e3-5b7d1f2e4c60";
const OTHER_ENV: &str = "11111111-2222-4333-8444-555555555555";
const SUBJECT: &str = "orbit-held-0123456789abcdef0123456789abcdef";

fn nick() -> Account {
    Account {
        name: "nick".into(),
        uid: 501,
        gid: 20,
        home: "/Users/nick".into(),
    }
}

/// A host with fixed descriptors, accounts, executables and state folders.
#[derive(Default)]
struct FakeHost {
    descriptors: Vec<Result<Descriptor, String>>,
    accounts: BTreeMap<String, Account>,
    executables: Vec<PathBuf>,
    environments: BTreeMap<PathBuf, String>,
}

impl HostSystem for FakeHost {
    fn descriptors(&self) -> Vec<Result<Descriptor, String>> {
        self.descriptors.clone()
    }
    fn account(&self, name: &str) -> Result<Account, String> {
        self.accounts
            .get(name)
            .cloned()
            .ok_or_else(|| format!("no account {name:?}"))
    }
    fn executable(&self, path: &Path) -> bool {
        self.executables.iter().any(|p| p == path)
    }
    fn environment_id(&self, state_dir: &Path) -> Result<Option<String>, String> {
        Ok(self.environments.get(state_dir).cloned())
    }
}

fn launch_agent(program: &[&str], env: &[(&str, &str)]) -> Descriptor {
    Descriptor {
        source: "/Users/nick/Library/LaunchAgents/com.nckrtl.conn-server.plist".into(),
        program: program.iter().map(|s| (*s).to_owned()).collect(),
        environment: env
            .iter()
            .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
            .collect(),
        user: RunAs::Owner(nick()),
    }
}

fn mac_host() -> FakeHost {
    FakeHost {
        descriptors: vec![Ok(launch_agent(
            &[
                "/Applications/Conn Server.app/Contents/MacOS/conn-server",
                "serve",
            ],
            &[],
        ))],
        executables: vec!["/Applications/Conn Server.app/Contents/MacOS/conn-server".into()],
        environments: [("/Users/nick/.t3/userdata".into(), ENV.to_owned())].into(),
        ..FakeHost::default()
    }
}

/// Records the CLI calls made against the located Conn Server and answers like `conn-server`.
struct Script {
    calls: RefCell<Vec<(PathBuf, Vec<String>)>>,
    listed: String,
}

impl Script {
    fn new(listed: &str) -> Self {
        Self {
            calls: RefCell::default(),
            listed: listed.into(),
        }
    }

    fn run(
        &self,
        conn_server: &HostConnServer,
        args: &[&str],
    ) -> Result<Zeroizing<String>, String> {
        self.calls.borrow_mut().push((
            conn_server.state_dir.clone(),
            args.iter().map(|a| (*a).to_owned()).collect(),
        ));
        Ok(Zeroizing::new(match args[..3] {
            ["auth", "session", "list"] => self.listed.clone(),
            ["auth", "session", "issue"] => {
                format!(r#"{{"sessionId":"{SID}","token":"host-secret-token"}}"#)
            }
            _ => String::new(),
        }))
    }
}

fn params(seal: &orbit_proto::seal::SealKey, environment: &str) -> HostIssueParams {
    HostIssueParams {
        environment_id: environment.into(),
        subject: SUBJECT.into(),
        label: "mac via Orbit".into(),
        seal_to: seal.public(),
    }
}

#[test]
fn host_issue_seals_an_until_revoked_session_of_the_conn_server_serving_the_environment() {
    let host = mac_host();
    let listed = format!(r#"[{{"subject":"{SUBJECT}","sessionId":"{SID}"}}]"#);
    let script = Script::new(&listed);
    let seal = orbit_proto::seal::SealKey::generate();
    let answer = session_issue(&host, &|s, a| script.run(s, a), &params(&seal, ENV)).unwrap();

    let calls = script.calls.borrow();
    // Every call targets the located Conn Server's state folder; an earlier session under the subject goes first.
    assert!(
        calls
            .iter()
            .all(|(dir, _)| dir == Path::new("/Users/nick/.t3/userdata"))
    );
    let words: Vec<String> = calls.iter().map(|(_, c)| c[..3].join(" ")).collect();
    assert_eq!(
        words,
        [
            "auth session list",
            "auth session revoke",
            "auth session issue"
        ]
    );
    assert_eq!(
        calls[2].1,
        [
            "auth",
            "session",
            "issue",
            "--label",
            "mac via Orbit",
            "--subject",
            SUBJECT,
            "--ttl",
            "until-revoked",
            "--json"
        ]
    );
    // No call carries a token in its arguments.
    assert!(
        calls
            .iter()
            .all(|(_, c)| !c.iter().any(|a| a.contains("secret")))
    );

    assert_eq!(answer["session_id"], SID);
    let text = answer.to_string();
    assert!(!text.contains("host-secret-token"));
    let plain = Zeroizing::new(
        seal.open_sealed(answer["sealed"].as_str().unwrap())
            .unwrap(),
    );
    let opened: Value = serde_json::from_slice(&plain).unwrap();
    assert_eq!(opened, json!({"token": "host-secret-token"}));
}

#[test]
fn host_issue_refuses_a_conn_server_serving_another_environment_before_any_cli_call() {
    let host = mac_host();
    let script = Script::new("[]");
    let seal = orbit_proto::seal::SealKey::generate();
    let error =
        session_issue(&host, &|s, a| script.run(s, a), &params(&seal, OTHER_ENV)).unwrap_err();
    assert!(error.starts_with("conn.environment_mismatch:"), "{error}");
    assert!(error.contains(ENV) && error.contains(OTHER_ENV));
    assert!(script.calls.borrow().is_empty());
    assert_eq!(action_error(error).code(), "conn.environment_mismatch");
}

#[test]
fn host_issue_refuses_when_no_host_conn_server_is_installed_or_usable() {
    let script = Script::new("[]");
    let seal = orbit_proto::seal::SealKey::generate();
    let none = FakeHost::default();
    let error = session_issue(&none, &|s, a| script.run(s, a), &params(&seal, ENV)).unwrap_err();
    assert!(error.starts_with("conn.host_station_missing:"), "{error}");
    assert_eq!(action_error(error).code(), "conn.host_station_missing");

    // A descriptor whose binary was pruned, one that could not be read, and one whose state folder names no
    // environment yet: none can serve.
    let mut broken = mac_host();
    broken.executables.clear();
    broken
        .descriptors
        .push(Err("/etc/x.plist: plutil: bad".into()));
    broken.descriptors.push(Ok(launch_agent(
        &["/Applications/Conn Server.app/Contents/MacOS/conn-server"],
        &[("T3CODE_HOME", "/srv/empty")],
    )));
    let error = session_issue(&broken, &|s, a| script.run(s, a), &params(&seal, ENV)).unwrap_err();
    assert!(error.starts_with("conn.host_station_missing:"), "{error}");
    assert!(error.contains("not an executable file") && error.contains("plutil: bad"));
    assert!(script.calls.borrow().is_empty());
}

#[test]
fn host_issue_refuses_two_conn_servers_serving_one_environment() {
    let mut host = mac_host();
    host.descriptors.push(Ok(launch_agent(
        &["/Applications/Conn Server.app/Contents/MacOS/conn-server"],
        &[("T3CODE_HOME", "/srv/copy")],
    )));
    host.environments
        .insert("/srv/copy/userdata".into(), ENV.to_owned());
    let error = locate(&host, ENV).unwrap_err();
    assert!(error.starts_with("conn.host_station_ambiguous:"), "{error}");
}

#[test]
fn host_issue_params_refuse_a_non_held_subject_and_unknown_fields() {
    let seal = orbit_proto::seal::SealKey::generate();
    let mut p = params(&seal, ENV);
    p.check().unwrap();
    for subject in [
        "orbit-held-session",
        "orbit-held-0123456789ABCDEF0123456789abcdef",
        "orbit-held-0123456789abcdef0123456789abcde",
        "mine",
    ] {
        p.subject = subject.into();
        assert!(p.check().is_err(), "{subject}");
    }
    let mut p = params(&seal, "--state-dir");
    assert!(p.check().is_err());
    p.environment_id = ENV.into();
    p.seal_to = "not-a-key".into();
    assert!(p.check().is_err());
    // A sentinel Instance can never ride along: the host order has no `instance_id`.
    let error = serde_json::from_value::<HostIssueParams>(json!({
        "environment_id": ENV, "subject": SUBJECT, "label": "x", "seal_to": seal.public(), "instance_id": 0
    }))
    .unwrap_err();
    assert!(error.to_string().contains("instance_id"));
}

#[test]
fn issued_tokens_stay_in_zeroizing_buffers() {
    // `issue` hands the token back as `Zeroizing<String>`, so it is wiped when dropped; `Issued` has no `Debug`.
    let script = Script::new("[]");
    let conn_server = locate(&mac_host(), ENV).unwrap();
    let cli: Cli<'_> = &|a| script.run(&conn_server, a);
    let issued = super::super::issue(cli, &["--subject", SUBJECT]).unwrap();
    let token: &Zeroizing<String> = &issued.token;
    assert_eq!(token.as_str(), "host-secret-token");
    // A failed issue never carries the CLI's answer into its error.
    let leaky = |_: &HostConnServer, _: &[&str]| {
        Ok(Zeroizing::new(
            r#"{"token":"host-secret-token"}"#.to_owned(),
        ))
    };
    let seal = orbit_proto::seal::SealKey::generate();
    let host = FakeHost {
        descriptors: mac_host().descriptors,
        executables: mac_host().executables,
        environments: mac_host().environments,
        ..FakeHost::default()
    };
    let error = session_issue(&host, &leaky, &params(&seal, ENV)).unwrap_err();
    assert!(!error.contains("host-secret-token"), "{error}");
}

#[test]
fn the_state_folder_follows_the_servers_own_precedence() {
    let host = |program: &[&str], env: &[(&str, &str)]| {
        let d = launch_agent(program, env);
        let (program, args, wrapper) = unwrap_env(&d.program);
        let all: Vec<(String, String)> = wrapper.into_iter().chain(d.environment).collect();
        let env = |k: &str| {
            all.iter()
                .rev()
                .find(|(n, _)| n == k)
                .map(|(_, v)| v.clone())
        };
        (
            program.map(str::to_owned),
            state_dirs(args, &env, Path::new("/Users/nick")),
        )
    };
    let bin = "/opt/conn-server";
    let one = |dir: &str| Some(vec![PathBuf::from(dir)]);
    // Nothing names a folder: the Conn default, then the upstream one a Conn Server from before the rename runs on.
    assert_eq!(
        host(&[bin, "serve"], &[]).1,
        Some(vec![
            "/Users/nick/.conn/userdata".into(),
            "/Users/nick/.t3/userdata".into()
        ])
    );
    assert_eq!(
        host(&[bin], &[("HOME", "/h")]).1,
        Some(vec!["/h/.conn/userdata".into(), "/h/.t3/userdata".into()])
    );
    for (args, env, expected) in [
        (
            &["serve", "--state-dir", "/srv/s/../state"][..],
            &[("CONN_HOME", "/x")][..],
            "/srv/state",
        ),
        (
            &["--base-dir=~/t3"],
            &[("CONN_HOME", "/x")],
            "/Users/nick/t3/userdata",
        ),
        (&[], &[("T3CODE_HOME", "/x")], "/x/userdata"),
        (
            &[],
            &[("CONN_HOME", "/c"), ("T3CODE_HOME", "/x")],
            "/c/userdata",
        ),
        // The spike's variable no longer names a folder.
        (
            &[],
            &[("CONN_SERVER_HOME", "/s"), ("CONN_HOME", "~/c")],
            "/Users/nick/c/userdata",
        ),
    ] {
        let program: Vec<&str> = std::iter::once(bin).chain(args.iter().copied()).collect();
        assert_eq!(host(&program, env).1, one(expected), "{args:?} {env:?}");
    }
    assert_eq!(host(&[bin, "--state-dir", "relative"], &[]).1, None);
    // An `env` wrapper's assignments count and its program is the binary.
    let (program, dir) = host(&["/usr/bin/env", "CONN_HOME=/w", bin, "serve"], &[]);
    assert_eq!(program.as_deref(), Some(bin));
    assert_eq!(dir, one("/w/userdata"));
}

#[test]
fn a_service_without_a_named_folder_prefers_the_conn_default_over_the_upstream_one() {
    let mut host = mac_host();
    let found = |host: &FakeHost| discover(host).unwrap().unwrap();
    assert_eq!(
        found(&host).state_dir,
        Path::new("/Users/nick/.t3/userdata")
    );
    host.environments
        .insert("/Users/nick/.conn/userdata".into(), OTHER_ENV.to_owned());
    let server = found(&host);
    assert_eq!(server.state_dir, Path::new("/Users/nick/.conn/userdata"));
    assert_eq!(server.environment_id, OTHER_ENV);
}

#[test]
fn a_systemd_unit_names_the_program_account_and_environment() {
    let owner = Account {
        name: "agent".into(),
        uid: 1000,
        gid: 1000,
        home: "/home/agent".into(),
    };
    let unit = "[Unit]\nDescription=Conn\n[Service]\nExecStart=/bin/false\nExecStart=\n\
        ExecStart=-%h/.local/bin/conn-server serve \\\n  --port 3773\n\
        Environment=\"T3CODE_HOME=%h/t3 home\" OTHER=1\nEnvironmentFile=-%h/.config/missing.env\n\
        EnvironmentFile=%h/.config/conn.env\n[Install]\nExecStart=/nope\n";
    let read = |p: &Path| {
        (p == Path::new("/home/agent/.config/conn.env"))
            .then(|| "# c\nexport CONN_SERVER_HOME='/srv/c'\n".to_owned())
    };
    let d = parse_systemd_unit(
        Path::new("/home/agent/.config/systemd/user/conn-server.service"),
        unit,
        Some(&owner),
        &read,
    )
    .unwrap();
    assert_eq!(
        d.program,
        [
            "/home/agent/.local/bin/conn-server",
            "serve",
            "--port",
            "3773"
        ]
    );
    assert_eq!(
        d.environment,
        [
            ("T3CODE_HOME".to_owned(), "/home/agent/t3 home".to_owned()),
            ("OTHER".to_owned(), "1".to_owned()),
            ("CONN_SERVER_HOME".to_owned(), "/srv/c".to_owned()),
        ]
    );
    assert_eq!(d.user, RunAs::Owner(owner.clone()));

    let system = parse_systemd_unit(
        Path::new("/etc/systemd/system/conn-server.service"),
        "[Service]\nUser=agent\nExecStart=/usr/local/bin/conn-server\n",
        None,
        &read,
    )
    .unwrap();
    assert_eq!(system.user, RunAs::Named(Some("agent".into())));
    let required = parse_systemd_unit(
        Path::new("/u"),
        "[Service]\nExecStart=/x\nEnvironmentFile=/gone\n",
        None,
        &read,
    );
    assert!(required.unwrap_err().contains("/gone"));
    assert!(parse_systemd_unit(Path::new("/u"), "[Service]\nUser=a\n", None, &read).is_err());

    // A system unit resolves its account by name.
    let host = FakeHost {
        descriptors: vec![Ok(system)],
        accounts: [("agent".to_owned(), owner)].into(),
        executables: vec!["/usr/local/bin/conn-server".into()],
        environments: [("/home/agent/.t3/userdata".into(), ENV.to_owned())].into(),
    };
    let conn_server = locate(&host, ENV).unwrap();
    assert_eq!(conn_server.account.name, "agent");
    assert_eq!(conn_server.binary, Path::new("/usr/local/bin/conn-server"));
}

#[test]
fn host_discovery_reads_the_current_and_every_earlier_launchd_label() {
    for label in [
        "dev.hardimpact.conn.server",
        "com.nckrtl.conn-server",
        "com.t3tools.t3code.service",
    ] {
        let dir = tempfile::tempdir().unwrap();
        for name in [label, "dev.hardimpact.conn.server-reload", "com.example"] {
            std::fs::write(dir.path().join(format!("{name}.plist")), "").unwrap();
        }
        assert_eq!(
            launchd_plists(dir.path()).collect::<Vec<_>>(),
            [dir.path().join(format!("{label}.plist"))]
        );
    }
}

#[test]
fn a_launchd_job_names_the_program_and_environment() {
    let job = json!({
        "Label": "com.nckrtl.conn-server",
        "ProgramArguments": ["/Applications/Conn Server.app/Contents/MacOS/conn-server", "serve"],
        "EnvironmentVariables": {"T3CODE_HOME": "/Users/nick/.conn"}
    });
    let d = parse_launchd_job(Path::new("/p.plist"), &job, Some(&nick())).unwrap();
    assert_eq!(
        d.program[0],
        "/Applications/Conn Server.app/Contents/MacOS/conn-server"
    );
    assert_eq!(
        d.environment,
        [("T3CODE_HOME".to_owned(), "/Users/nick/.conn".to_owned())]
    );
    let daemon = parse_launchd_job(
        Path::new("/d.plist"),
        &json!({"Program": "/usr/local/bin/conn-server", "UserName": "nick"}),
        None,
    )
    .unwrap();
    assert_eq!(daemon.program, ["/usr/local/bin/conn-server"]);
    assert_eq!(daemon.user, RunAs::Named(Some("nick".into())));
    assert!(parse_launchd_job(Path::new("/e.plist"), &json!({}), None).is_err());
}

#[test]
fn the_live_host_reads_an_environment_id_and_runs_the_cli_as_its_own_account() {
    let dir = tempfile::tempdir().unwrap();
    assert_eq!(
        LiveHost::default().environment_id(dir.path()).unwrap(),
        None
    );
    std::fs::write(dir.path().join(ENVIRONMENT_ID_FILE), format!("{ENV}\n")).unwrap();
    assert_eq!(
        LiveHost::default()
            .environment_id(dir.path())
            .unwrap()
            .as_deref(),
        Some(ENV)
    );

    // A stand-in CLI echoes its arguments, so the state folder comes last and nothing else is added.
    let bin = dir.path().join("conn-server");
    std::fs::write(&bin, "#!/bin/sh\necho \"$@\" \"$HOME\"\n").unwrap();
    {
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    // SAFETY: `geteuid` only reads the process's effective user id.
    let uid = unsafe { libc::geteuid() };
    let me = account_by_uid(uid).unwrap();
    assert_eq!(account_by_name(&me.name).unwrap(), me);
    let conn_server = HostConnServer {
        source: dir.path().join("unit"),
        binary: bin.clone(),
        account: Account {
            home: dir.path().to_owned(),
            ..me.clone()
        },
        state_dir: dir.path().join("state"),
        environment_id: ENV.into(),
        port: 3773,
        listen_host: None,
    };
    let out = conn_server
        .cli(&["auth", "session", "list", "--json"])
        .unwrap();
    assert_eq!(
        out.trim(),
        format!(
            "auth session list --json --state-dir {} {}",
            dir.path().join("state").display(),
            dir.path().display()
        )
    );
    if uid != 0 {
        let other = HostConnServer {
            account: Account {
                uid: uid + 1,
                ..conn_server.account.clone()
            },
            ..conn_server
        };
        let error = other.cli(&["auth"]).unwrap_err();
        assert!(
            error.starts_with("conn.host_station_unavailable:"),
            "{error}"
        );
    }
}

#[test]
fn the_listening_port_follows_the_servers_own_precedence() {
    let port = |program: &[&str], env: &[(&str, &str)]| {
        let d = launch_agent(program, env);
        let (_, args, _) = unwrap_env(&d.program);
        let env = |k: &str| {
            d.environment
                .iter()
                .rev()
                .find(|(n, _)| n == k)
                .map(|(_, v)| v.clone())
        };
        listen_port(args, &env)
    };
    let bin = "/opt/conn-server";
    assert_eq!(port(&[bin, "serve"], &[]), Some(3773));
    assert_eq!(
        port(&[bin, "serve"], &[("T3CODE_PORT", "4100")]),
        Some(4100)
    );
    assert_eq!(
        port(
            &[bin, "serve"],
            &[("CONN_PORT", "4150"), ("T3CODE_PORT", "4100")]
        ),
        Some(4150)
    );
    assert_eq!(
        port(&[bin, "--port", "4200"], &[("CONN_PORT", "4100")]),
        Some(4200)
    );
    assert_eq!(
        port(&[bin, "--listen=0.0.0.0:4300", "--port", "4200"], &[]),
        Some(4300)
    );
    assert_eq!(port(&[bin, "--port", "0"], &[]), None);
    assert_eq!(port(&[bin, "--port", "high"], &[]), None);
}

#[test]
fn the_dialled_address_is_the_one_the_service_listens_on() {
    let address = |args: &[&str], env: &[(&str, &str)]| {
        let mut host = mac_host();
        let mut program = vec!["/Applications/Conn Server.app/Contents/MacOS/conn-server"];
        program.extend(args);
        host.descriptors = vec![Ok(launch_agent(&program, env))];
        let conn_server = discover(&host).unwrap().unwrap();
        conn_server.address().map(|at| at.to_string())
    };
    let env = [("T3CODE_HOST", "192.0.2.4")];
    for (args, env, expected) in [
        (&["serve"][..], &[][..], Some("127.0.0.1:3773")),
        (&["serve", "--host=192.0.2.7"], &env, Some("192.0.2.7:3773")),
        (
            &["serve", "--host", "192.0.2.7", "--port", "4200"],
            &[],
            Some("192.0.2.7:4200"),
        ),
        (&["serve"], &env, Some("192.0.2.4:3773")),
        (
            &["serve"],
            &[("CONN_HOST", "192.0.2.5"), ("T3CODE_HOST", "192.0.2.4")],
            Some("192.0.2.5:3773"),
        ),
        (
            &["serve", "--listen=192.0.2.9:4300", "--host=192.0.2.7"],
            &env,
            Some("192.0.2.9:4300"),
        ),
        (&["serve", "--host=localhost"], &[], Some("127.0.0.1:3773")),
        (&["serve", "--host=0.0.0.0"], &[], Some("127.0.0.1:3773")),
        (
            &["serve", "--listen=[::]:4300"],
            &[],
            Some("127.0.0.1:4300"),
        ),
        // Still discovered: Linux never dials the descriptor's host.
        (&["serve", "--host=::1"], &[], None),
        (&["serve", "--host=mac.example"], &[], None),
    ] {
        assert_eq!(address(args, env).as_deref(), expected, "{args:?}");
    }
}

#[test]
fn discovery_finds_the_one_host_conn_server_whatever_it_serves() {
    let conn_server = discover(&mac_host()).unwrap().unwrap();
    assert_eq!(conn_server.environment_id, ENV);
    assert_eq!(conn_server.port, 3773);
    assert_eq!(conn_server.state_dir, Path::new("/Users/nick/.t3/userdata"));
}

#[test]
fn discovery_answers_none_when_no_host_conn_server_is_installed() {
    assert_eq!(discover(&FakeHost::default()), Ok(None));
}

#[test]
fn discovery_refuses_unusable_or_ambiguous_conn_servers() {
    let mut broken = mac_host();
    broken.environments.clear();
    let error = discover(&broken).unwrap_err();
    assert!(error.starts_with("conn.host_station_missing"), "{error}");

    let mut two = mac_host();
    two.descriptors.push(Ok(launch_agent(
        &[
            "/Applications/Conn Server.app/Contents/MacOS/conn-server",
            "--state-dir",
            "/Users/nick/other",
        ],
        &[],
    )));
    two.environments
        .insert("/Users/nick/other".into(), OTHER_ENV.to_owned());
    let error = discover(&two).unwrap_err();
    assert!(error.starts_with("conn.host_station_ambiguous"), "{error}");
}

#[test]
fn live_host_home_roots_skip_macos_autofs_home() {
    if cfg!(target_os = "macos") {
        assert_eq!(LiveHost::home_roots(), &["/Users"]);
    } else {
        assert_eq!(LiveHost::home_roots(), &["/home"]);
    }
}
