use std::cell::RefCell;
use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::net::TcpListener;

use super::*;
use crate::conn_guest::host::{self, Account, Descriptor, HostSystem, RunAs};

const SID: &str = "0b6f1f0e-3c2a-4b8e-9d4f-2a1b3c4d5e6f";
const ENV: &str = "8d2c7a51-6f0e-4c1b-a9e3-5b7d1f2e4c60";
const TOKEN: &str = "admin-secret-token-7f3a";
const BIN: &str = "/usr/local/bin/conn-server";
const STATE: &str = "/home/nick/.conn/userdata";
const WG: Ipv4Addr = Ipv4Addr::new(10, 44, 0, 9);

#[derive(Default)]
struct FakeHost {
    descriptors: Vec<Result<Descriptor, String>>,
    environments: BTreeMap<PathBuf, String>,
}

impl ConnServerSource for FakeHost {
    fn conn_server(&self, _: Ipv4Addr) -> Result<Option<HostConnServer>, String> {
        host::discover(self)
    }
}

impl HostSystem for FakeHost {
    fn descriptors(&self) -> Vec<Result<Descriptor, String>> {
        self.descriptors.clone()
    }
    fn account(&self, name: &str) -> Result<Account, String> {
        Err(format!("no account {name:?}"))
    }
    fn executable(&self, path: &Path) -> bool {
        path == Path::new(BIN)
    }
    fn environment_id(&self, state_dir: &Path) -> Result<Option<String>, String> {
        Ok(self.environments.get(state_dir).cloned())
    }
}

fn conn_server_host(args: &[&str]) -> FakeHost {
    let mut program = vec![BIN.to_owned()];
    program.extend(args.iter().map(|a| (*a).to_owned()));
    FakeHost {
        descriptors: vec![Ok(Descriptor {
            source: "/home/nick/.config/systemd/user/conn-server.service".into(),
            program,
            environment: vec![],
            user: RunAs::Owner(Account {
                name: "nick".into(),
                uid: 1000,
                gid: 1000,
                home: "/home/nick".into(),
            }),
        })],
        environments: [(STATE.into(), ENV.to_owned())].into(),
    }
}

/// The Conn Server's environment document, served wherever it is asked for; records the addresses asked.
struct Documents {
    asked: RefCell<Vec<SocketAddrV4>>,
    id: String,
    label: Option<String>,
}

impl Documents {
    fn new(id: &str, label: Option<&str>) -> Self {
        Self {
            asked: RefCell::default(),
            id: id.into(),
            label: label.map(str::to_owned),
        }
    }
    fn fetch(&self, at: SocketAddrV4) -> Result<Environment, String> {
        self.asked.borrow_mut().push(at);
        Ok(Environment {
            id: self.id.clone(),
            version: None,
            label: self.label.clone(),
        })
    }
}

/// Records the Conn Server CLI calls and answers like `conn-server`.
#[derive(Default)]
struct Script {
    calls: RefCell<Vec<Vec<String>>>,
    fail_revoke: bool,
}

impl Script {
    fn run(
        &self,
        conn_server: &HostConnServer,
        args: &[&str],
    ) -> Result<Zeroizing<String>, String> {
        assert_eq!(conn_server.state_dir, Path::new(STATE));
        self.calls
            .borrow_mut()
            .push(args.iter().map(|a| (*a).to_owned()).collect());
        match args {
            ["auth", "session", "issue", ..] => Ok(Zeroizing::new(format!(
                r#"{{"sessionId":"{SID}","token":"{TOKEN}"}}"#
            ))),
            ["auth", "session", "revoke", ..] if self.fail_revoke => {
                Err(format!("revoke failed near {TOKEN}"))
            }
            _ => Ok(Zeroizing::new(String::new())),
        }
    }
    fn revoked(&self) -> bool {
        self.calls
            .borrow()
            .iter()
            .any(|c| c[..3] == ["auth", "session", "revoke"] && c[3] == SID)
    }
    fn issued(&self) -> usize {
        self.calls
            .borrow()
            .iter()
            .filter(|c| c[..3] == ["auth", "session", "issue"])
            .count()
    }
}

/// How the fake Hub answers.
#[derive(Clone)]
enum Reply {
    Answer(u16, String),
    Hang,
}

/// A fake Hub on loopback: answers every request with `reply` and records each request.
struct FakeHub {
    base: String,
    requests: Arc<Mutex<Vec<String>>>,
}

async fn fake_hub(reply: Reply) -> FakeHub {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let requests = Arc::new(Mutex::new(Vec::new()));
    let seen = Arc::clone(&requests);
    tokio::spawn(async move {
        loop {
            let Ok((mut stream, _)) = listener.accept().await else {
                return;
            };
            let (reply, seen) = (reply.clone(), Arc::clone(&seen));
            tokio::spawn(async move {
                let mut raw = Vec::new();
                let mut buf = [0u8; 4096];
                loop {
                    let n = stream.read(&mut buf).await.unwrap_or(0);
                    if n == 0 {
                        break;
                    }
                    raw.extend_from_slice(&buf[..n]);
                    let text = String::from_utf8_lossy(&raw).to_string();
                    if let Some((head, body)) = text.split_once("\r\n\r\n") {
                        let length = head
                            .lines()
                            .find_map(|l| {
                                l.to_ascii_lowercase()
                                    .strip_prefix("content-length:")
                                    .map(|v| v.trim().parse::<usize>().unwrap())
                            })
                            .unwrap_or(0);
                        if body.len() >= length {
                            break;
                        }
                    }
                }
                seen.lock()
                    .unwrap()
                    .push(String::from_utf8_lossy(&raw).to_string());
                match reply {
                    Reply::Answer(status, body) => {
                        let answer = format!(
                            "HTTP/1.1 {status} X\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                            body.len()
                        );
                        let _ = stream.write_all(answer.as_bytes()).await;
                    }
                    Reply::Hang => std::future::pending::<()>().await,
                }
            });
        }
    });
    FakeHub { base, requests }
}

fn hub_client(base: &str) -> Hub {
    hub_client_within(base, Duration::from_secs(10))
}

/// A Hub client on loopback giving up after `timeout`; a generous one keeps loaded test hosts from timing out.
fn hub_client_within(base: &str, timeout: Duration) -> Hub {
    Hub::new(base, None, Some(IpAddr::V4(Ipv4Addr::LOCALHOST)), timeout).unwrap()
}

fn now() -> DateTime<Utc> {
    DateTime::parse_from_rfc3339("2026-12-19T12:00:00Z")
        .unwrap()
        .with_timezone(&Utc)
}

fn registered_answer(expires: &str) -> Reply {
    Reply::Answer(
        200,
        json!({"data": {"node": "nick", "environment_id": ENV, "label": "nick", "url": "http://10.44.0.9:4100",
            "is_primary_agent": true, "admin_session_expires_at": expires}})
        .to_string(),
    )
}

async fn run(
    host: &FakeHost,
    script: &Script,
    documents: &Documents,
    hub: &Hub,
    last: Option<&Registration>,
) -> Result<Outcome, String> {
    register(
        host,
        &|s, a| script.run(s, a),
        &|at| documents.fetch(at),
        hub,
        WG,
        last,
        now(),
    )
    .await
}

#[tokio::test]
async fn a_registration_posts_the_conn_server_and_records_when_its_session_ends() {
    let fake = fake_hub(registered_answer("2027-01-18T12:00:00Z")).await;
    let host = conn_server_host(&["serve", "--port", "4100"]);
    let script = Script::default();
    let documents = Documents::new(ENV, Some("nick"));
    let outcome = run(&host, &script, &documents, &hub_client(&fake.base), None)
        .await
        .unwrap();

    let expected = Registration {
        environment_id: ENV.into(),
        server_version: None,
        label: "nick".into(),
        url: "http://10.44.0.9:4100".into(),
        admin_session_expires_at: Some(
            DateTime::parse_from_rfc3339("2027-01-18T12:00:00Z")
                .unwrap()
                .with_timezone(&Utc),
        ),
        registered_at: now(),
    };
    assert_eq!(outcome, Outcome::Registered(expected));
    // The document is read at the WireGuard address and the Conn Server's own port, never loopback.
    assert_eq!(*documents.asked.borrow(), [SocketAddrV4::new(WG, 4100)]);
    assert_eq!(
        *script.calls.borrow(),
        [vec![
            "auth",
            "session",
            "issue",
            "--label",
            "Orbit Hub",
            "--json"
        ]]
    );
    let requests = fake.requests.lock().unwrap();
    assert_eq!(requests.len(), 1);
    let (head, body) = requests[0].split_once("\r\n\r\n").unwrap();
    assert!(
        head.starts_with("POST /api/v1/conn/environments HTTP/1.1"),
        "{head}"
    );
    assert!(!head.contains(TOKEN), "the token goes only into the body");
    let body: Value = serde_json::from_str(body).unwrap();
    assert_eq!(
        body,
        json!({"environment_id": ENV, "label": "nick", "url": "http://10.44.0.9:4100", "admin_session": TOKEN})
    );
    assert!(
        body.get("is_primary_agent").is_none(),
        "Hub keeps the primary agent as it is"
    );
}

#[tokio::test]
async fn a_mac_registers_the_address_its_conn_server_listens_on() {
    const HOST: Ipv4Addr = Ipv4Addr::new(192, 0, 2, 7);
    let mac = |args: &[&str]| MacConnServers {
        host: conn_server_host(args),
        holds_address: |ip| Ok(ip == HOST || ip == WG),
    };
    let documents = Documents::new(ENV, Some("nick"));
    // The Conn Server answers on the address it is bound to only.
    let fetch = |bound: Option<Ipv4Addr>| {
        let documents = &documents;
        move |at: SocketAddrV4| match bound {
            Some(ip) if ip != *at.ip() => Err("conn.unready: connection refused".to_owned()),
            _ => documents.fetch(at),
        }
    };
    for (args, bound, expected) in [
        (&["serve", "--host=192.0.2.7"][..], Some(HOST), HOST),
        (&["serve", "--host=10.44.0.9"], Some(WG), WG),
        (&["serve", "--host=0.0.0.0"], None, WG),
    ] {
        let fake = fake_hub(registered_answer("2027-01-18T12:00:00Z")).await;
        let script = Script::default();
        let (mac, hub) = (mac(args), hub_client(&fake.base));
        let tick = async |last: Option<&Registration>| {
            let run: ConnServerCli<'_> = &|s, a| script.run(s, a);
            register(&mac, run, &fetch(bound), &hub, WG, last, now()).await
        };
        let Outcome::Registered(saved) = tick(None).await.unwrap() else {
            panic!("expected a registration for {args:?}")
        };
        assert_eq!(saved.url, format!("http://{expected}:3773"));
        let posted = fake.requests.lock().unwrap()[0].clone();
        assert!(
            posted.contains(&format!(r#""url":"{}""#, saved.url)),
            "{args:?}"
        );
        assert_eq!(tick(Some(&saved)).await, Ok(Outcome::Current));
        assert_eq!(script.issued(), 1);
    }

    // Loopback only, which Hub cannot reach, and an address of another machine: no session is issued.
    documents.asked.borrow_mut().clear();
    let fake = fake_hub(registered_answer("2027-01-18T12:00:00Z")).await;
    let script = Script::default();
    for (args, bound) in [
        (&["serve"][..], Some(Ipv4Addr::LOCALHOST)),
        (&["serve", "--host=192.0.2.8"], None),
    ] {
        let run: ConnServerCli<'_> = &|s, a| script.run(s, a);
        let hub = hub_client(&fake.base);
        let error = register(&mac(args), run, &fetch(bound), &hub, WG, None, now())
            .await
            .unwrap_err();
        assert!(error.starts_with("conn.unready:"), "{error}");
    }
    assert!(documents.asked.borrow().is_empty());
    assert_eq!(script.issued(), 0);
    assert!(fake.requests.lock().unwrap().is_empty());
}

#[tokio::test]
async fn an_absent_host_conn_server_is_skipped_without_any_call() {
    let fake = fake_hub(registered_answer("2027-01-18T12:00:00Z")).await;
    let script = Script::default();
    let documents = Documents::new(ENV, Some("nick"));
    let outcome = run(
        &FakeHost::default(),
        &script,
        &documents,
        &hub_client(&fake.base),
        None,
    )
    .await;
    assert_eq!(outcome, Ok(Outcome::Absent));
    assert!(documents.asked.borrow().is_empty());
    assert!(script.calls.borrow().is_empty());
    assert!(fake.requests.lock().unwrap().is_empty());
}

#[tokio::test]
async fn a_hub_refusal_of_the_url_revokes_the_new_session() {
    let fake = fake_hub(Reply::Answer(
        422,
        json!({"error": {"code": "validation", "message": format!("url host must match; got {TOKEN}")}})
            .to_string(),
    ))
    .await;
    let host = conn_server_host(&["serve"]);
    let script = Script::default();
    let documents = Documents::new(ENV, Some("nick"));
    let error = run(&host, &script, &documents, &hub_client(&fake.base), None)
        .await
        .unwrap_err();
    assert!(
        error.starts_with("conn.registration_refused: Hub answered 422 (validation)"),
        "{error}"
    );
    assert!(error.contains("revoked the new admin session"), "{error}");
    assert!(!error.contains(TOKEN), "{error}");
    assert!(script.revoked());
}

#[tokio::test]
async fn a_conflict_with_an_instance_environment_revokes_the_new_session() {
    let fake = fake_hub(Reply::Answer(
        409,
        json!({"error": {"code": "conn.environment_conflict"}}).to_string(),
    ))
    .await;
    let host = conn_server_host(&["serve"]);
    let script = Script::default();
    let documents = Documents::new(ENV, Some("nick"));
    let error = run(&host, &script, &documents, &hub_client(&fake.base), None)
        .await
        .unwrap_err();
    assert!(error.contains("409 (conn.environment_conflict)"), "{error}");
    assert!(script.revoked());
}

#[tokio::test]
async fn a_failed_revoke_is_reported_without_the_token() {
    let fake = fake_hub(Reply::Answer(403, "{}".into())).await;
    let host = conn_server_host(&["serve"]);
    let script = Script {
        fail_revoke: true,
        ..Script::default()
    };
    let documents = Documents::new(ENV, Some("nick"));
    let error = run(&host, &script, &documents, &hub_client(&fake.base), None)
        .await
        .unwrap_err();
    assert!(
        error.contains("could not revoke the new admin session"),
        "{error}"
    );
    assert!(!error.contains(TOKEN), "{error}");
}

#[tokio::test]
async fn a_hub_server_error_keeps_the_new_session() {
    for status in [500, 502, 503] {
        let fake = fake_hub(Reply::Answer(status, format!(r#"{{"echo":"{TOKEN}"}}"#))).await;
        let host = conn_server_host(&["serve"]);
        let script = Script::default();
        let documents = Documents::new(ENV, Some("nick"));
        let error = run(&host, &script, &documents, &hub_client(&fake.base), None)
            .await
            .unwrap_err();
        assert!(error.starts_with("conn.registration_unsure"), "{error}");
        assert!(error.contains("kept the new admin session"), "{error}");
        assert!(!error.contains(TOKEN), "{error}");
        assert!(!script.revoked(), "{status} must keep the session");
    }
}

#[tokio::test]
async fn a_hub_timeout_keeps_the_new_session() {
    // The fake Hub never answers, so the outcome is the same however slow the host is.
    let fake = fake_hub(Reply::Hang).await;
    let host = conn_server_host(&["serve"]);
    let script = Script::default();
    let documents = Documents::new(ENV, Some("nick"));
    let hub = hub_client_within(&fake.base, Duration::from_millis(200));
    let error = run(&host, &script, &documents, &hub, None)
        .await
        .unwrap_err();
    assert!(error.contains("Hub did not answer in time"), "{error}");
    assert!(error.contains("kept the new admin session"), "{error}");
    assert!(!script.revoked());
}

#[tokio::test]
async fn an_unreachable_hub_keeps_the_new_session() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    drop(listener);
    let host = conn_server_host(&["serve"]);
    let script = Script::default();
    let documents = Documents::new(ENV, Some("nick"));
    let error = run(&host, &script, &documents, &hub_client(&base), None)
        .await
        .unwrap_err();
    assert!(error.starts_with("conn.registration_unsure"), "{error}");
    assert!(!script.revoked());
}

#[tokio::test]
async fn a_loopback_address_is_refused_before_any_session_is_issued() {
    let fake = fake_hub(registered_answer("2027-01-18T12:00:00Z")).await;
    let host = conn_server_host(&["serve"]);
    let script = Script::default();
    let documents = Documents::new(ENV, Some("nick"));
    for ip in [Ipv4Addr::LOCALHOST, Ipv4Addr::UNSPECIFIED] {
        let error = register(
            &host,
            &|s, a| script.run(s, a),
            &|at| documents.fetch(at),
            &hub_client(&fake.base),
            ip,
            None,
            now(),
        )
        .await
        .unwrap_err();
        assert!(error.starts_with("conn.host_url_invalid"), "{error}");
    }
    assert_eq!(script.issued(), 0);
    assert!(fake.requests.lock().unwrap().is_empty());
}

#[tokio::test]
async fn a_server_serving_another_environment_is_never_registered() {
    let fake = fake_hub(registered_answer("2027-01-18T12:00:00Z")).await;
    let host = conn_server_host(&["serve"]);
    let script = Script::default();
    let documents = Documents::new("11111111-2222-4333-8444-555555555555", Some("vm"));
    let error = run(&host, &script, &documents, &hub_client(&fake.base), None)
        .await
        .unwrap_err();
    assert!(error.starts_with("conn.environment_mismatch"), "{error}");
    assert_eq!(script.issued(), 0);
    assert!(fake.requests.lock().unwrap().is_empty());
}

#[tokio::test]
async fn a_document_without_a_label_is_refused_before_any_session_is_issued() {
    let fake = fake_hub(registered_answer("2027-01-18T12:00:00Z")).await;
    let host = conn_server_host(&["serve"]);
    let script = Script::default();
    let documents = Documents::new(ENV, None);
    let error = run(&host, &script, &documents, &hub_client(&fake.base), None)
        .await
        .unwrap_err();
    assert!(error.starts_with("conn.unready"), "{error}");
    assert_eq!(script.issued(), 0);
}

fn last(expires: Option<&str>, registered: &str) -> Registration {
    let at = |t: &str| DateTime::parse_from_rfc3339(t).unwrap().with_timezone(&Utc);
    Registration {
        environment_id: ENV.into(),
        server_version: None,
        label: "nick".into(),
        url: "http://10.44.0.9:3773".into(),
        admin_session_expires_at: expires.map(at),
        registered_at: at(registered),
    }
}

#[test]
fn renewal_is_due_in_the_last_quarter_or_the_last_day() {
    // A 30-day session registered 2026-12-01: due from 2026-12-23T12:00 (the last quarter).
    let month = last(Some("2026-12-31T00:00:00Z"), "2026-12-01T00:00:00Z");
    assert!(!month.renewal_due(now()));
    let at = |t: &str| DateTime::parse_from_rfc3339(t).unwrap().with_timezone(&Utc);
    assert!(!month.renewal_due(at("2026-12-23T11:59:59Z")));
    assert!(month.renewal_due(at("2026-12-23T12:00:00Z")));
    // A 2-day session: the last 24 hours outweigh the last quarter.
    let short = last(Some("2026-12-21T00:00:00Z"), "2026-12-19T00:00:00Z");
    assert!(!short.renewal_due(at("2026-12-19T23:59:59Z")));
    assert!(short.renewal_due(at("2026-12-20T00:00:00Z")));
    // A session past its end is due.
    assert!(short.renewal_due(at("2026-12-22T00:00:00Z")));
    // A session with no named end is renewed weekly.
    let open = last(None, "2026-12-15T00:00:00Z");
    assert!(!open.renewal_due(now()));
    assert!(open.renewal_due(at("2026-12-22T00:00:00Z")));
}

#[tokio::test]
async fn a_current_registration_skips_issuing_a_session() {
    let fake = fake_hub(registered_answer("2027-01-18T12:00:00Z")).await;
    let host = conn_server_host(&["serve"]);
    let script = Script::default();
    let documents = Documents::new(ENV, Some("nick"));
    let current = last(Some("2027-01-18T12:00:00Z"), "2026-12-19T00:00:00Z");
    let outcome = run(
        &host,
        &script,
        &documents,
        &hub_client(&fake.base),
        Some(&current),
    )
    .await;
    assert_eq!(outcome, Ok(Outcome::Current));
    assert_eq!(script.issued(), 0);
    assert!(fake.requests.lock().unwrap().is_empty());
}

#[tokio::test]
async fn model_family_relay_host_registers_on_new_release_and_recovery_only_once() {
    let dir = tempfile::tempdir().unwrap();
    let host = conn_server_host(&["serve"]);
    let fake = fake_hub(registered_answer("2027-01-18T12:00:00Z")).await;
    let mut registrar = Registrar::new(state_path(dir.path()), WG, hub_client(&fake.base));
    let script = Script::default();
    for (version, issued) in [
        (Some("1"), 1),
        (Some("2"), 2),
        (Some("2"), 2),
        (None, 2),
        (Some("2"), 3),
        (Some("2"), 3),
    ] {
        let fetch = |_| {
            let version = version.ok_or("conn.unready: unavailable")?;
            super::super::parse_environment(
                200,
                &json!({
                    "environmentId":ENV, "label":"nick", "serverVersion": version
                })
                .to_string(),
            )
        };
        let (result, _) = registrar
            .tick(&host, &|s, a| script.run(s, a), &fetch, now())
            .await;
        assert_eq!(result.is_ok(), version.is_some());
        assert_eq!(script.issued(), issued);
    }
}

#[tokio::test]
async fn a_changed_conn_server_or_a_due_session_registers_again() {
    let host = conn_server_host(&["serve"]);
    let due = last(Some("2026-12-20T00:00:00Z"), "2026-11-20T00:00:00Z");
    let relabeled = Registration {
        label: "old".into(),
        ..last(Some("2027-01-18T12:00:00Z"), "2026-12-19T00:00:00Z")
    };
    let moved = Registration {
        url: "http://10.44.0.9:4100".into(),
        ..last(Some("2027-01-18T12:00:00Z"), "2026-12-19T00:00:00Z")
    };
    let other = Registration {
        environment_id: "11111111-2222-4333-8444-555555555555".into(),
        ..last(Some("2027-01-18T12:00:00Z"), "2026-12-19T00:00:00Z")
    };
    for previous in [due, relabeled, moved, other] {
        let fake = fake_hub(registered_answer("2027-01-18T12:00:00Z")).await;
        let script = Script::default();
        let documents = Documents::new(ENV, Some("nick"));
        let outcome = run(
            &host,
            &script,
            &documents,
            &hub_client(&fake.base),
            Some(&previous),
        )
        .await
        .unwrap();
        assert!(matches!(outcome, Outcome::Registered(_)), "{previous:?}");
        assert_eq!(script.issued(), 1);
    }
}

#[tokio::test]
async fn the_registrar_records_no_secret_and_backs_off_on_failure() {
    let dir = tempfile::tempdir().unwrap();
    let path = state_path(dir.path());
    let host = conn_server_host(&["serve"]);
    let documents = Documents::new(ENV, Some("nick"));

    let fake = fake_hub(registered_answer("2027-01-18T12:00:00Z")).await;
    let mut registrar = Registrar::new(path.clone(), WG, hub_client(&fake.base));
    let script = Script::default();
    let (result, delay) = registrar
        .tick(
            &host,
            &|s, a| script.run(s, a),
            &|at| documents.fetch(at),
            now(),
        )
        .await;
    assert!(matches!(result, Ok(Outcome::Registered(_))), "{result:?}");
    assert_eq!(delay, CHECK_INTERVAL);
    assert_eq!(script.issued(), 1);
    assert!(path.ends_with("host-conn-registration.json"));
    let text = std::fs::read_to_string(&path).unwrap();
    assert!(!text.contains(TOKEN), "{text}");
    assert!(!text.contains("admin_session\""), "{text}");
    let saved: Value = serde_json::from_str(&text).unwrap();
    assert_eq!(saved["environment_id"], ENV);
    assert_eq!(saved["admin_session_expires_at"], "2027-01-18T12:00:00Z");

    // The next tick finds the registration current and issues nothing.
    let (result, _) = registrar
        .tick(
            &host,
            &|s, a| script.run(s, a),
            &|at| documents.fetch(at),
            now(),
        )
        .await;
    assert_eq!(result, Ok(Outcome::Current));
    assert_eq!(script.issued(), 1);

    // Discovery failed while the previous registration was still current on disk.
    let denied = |_: Ipv4Addr| {
        Err(
            "conn.host_conn_server_missing: environment-id: Operation not permitted (os error 1)"
                .into(),
        )
    };
    let (result, delay) = registrar
        .tick(
            &denied,
            &|s, a| script.run(s, a),
            &|at| documents.fetch(at),
            now(),
        )
        .await;
    assert_eq!(
        registration_problem(&result, &path),
        Some(HostConnServerProblem::PermissionDenied)
    );
    assert_eq!(delay, FIRST_RETRY_DELAY);
    assert!(path.exists());
    for issued in [true, false] {
        let (result, _) = registrar
            .tick(
                &host,
                &|s, a| script.run(s, a),
                &|at| documents.fetch(at),
                now(),
            )
            .await;
        assert_eq!(registration_problem(&result, &path), None);
        assert_eq!(matches!(result, Ok(Outcome::Registered(_))), issued);
        assert_eq!(script.issued(), 2);
    }

    // Failures back off, doubling up to the bound; a success resets it.
    std::fs::remove_file(&path).unwrap();
    let failing = fake_hub(Reply::Answer(503, "{}".into())).await;
    registrar.hub = hub_client(&failing.base);
    let mut delays = Vec::new();
    for _ in 0..8 {
        let (result, delay) = registrar
            .tick(
                &host,
                &|s, a| script.run(s, a),
                &|at| documents.fetch(at),
                now(),
            )
            .await;
        assert!(result.is_err());
        delays.push(delay.as_secs());
    }
    assert_eq!(delays, [60, 120, 240, 300, 300, 300, 300, 300]);
    assert!(!path.exists(), "an unsure registration records nothing");
    registrar.hub = hub_client(&fake.base);
    let (result, delay) = registrar
        .tick(
            &host,
            &|s, a| script.run(s, a),
            &|at| documents.fetch(at),
            now(),
        )
        .await;
    assert!(result.is_ok());
    assert_eq!(delay, CHECK_INTERVAL);
}

#[test]
fn an_unreadable_state_file_counts_as_none() {
    let dir = tempfile::tempdir().unwrap();
    let path = state_path(dir.path());
    assert_eq!(Registration::load(&path), None);
    std::fs::write(&path, r#"{"environment_id":"x","admin_session":"leak"}"#).unwrap();
    assert_eq!(Registration::load(&path), None);
}

#[test]
fn the_fleet_root_ca_path_matches_node_setup() {
    assert_eq!(
        linux_fleet_root_ca("orbit"),
        Path::new("/usr/local/share/ca-certificates/orbit-fleet-root.crt")
    );
}

fn daemon(dir: &Path, ca: Option<PathBuf>, ip: Option<Ipv4Addr>) -> Daemon<FakeHost> {
    Daemon {
        state_path: state_path(dir),
        host: FakeHost::default(),
        fleet_root_ca: ca,
        wireguard_ip: Box::new(move || ip),
    }
}

#[tokio::test]
async fn the_daemon_waits_for_a_wireguard_address_without_any_call() {
    let dir = tempfile::tempdir().unwrap();
    let mut registrar = None;
    let delay =
        daemon(dir.path(), None, None).tick(&mut registrar, &tokio::runtime::Handle::current());
    assert_eq!(delay, NO_ADDRESS_DELAY);
    assert!(registrar.is_none());
    assert!(!state_path(dir.path()).exists());
}

#[tokio::test]
async fn the_daemon_backs_off_when_the_fleet_root_ca_cannot_be_used() {
    let dir = tempfile::tempdir().unwrap();
    // A folder in the certificate's place cannot be read.
    let ca = dir.path().join("orbit-fleet-root.crt");
    std::fs::create_dir(&ca).unwrap();
    let mut registrar = None;
    let delay = daemon(dir.path(), Some(ca), Some(WG))
        .tick(&mut registrar, &tokio::runtime::Handle::current());
    assert_eq!(delay, MAX_RETRY_DELAY);
    assert!(registrar.is_none());
    assert!(!state_path(dir.path()).exists());
}
