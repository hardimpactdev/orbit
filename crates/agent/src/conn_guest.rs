//! Conn guest sessions, shared by the Linux and macOS agents.
//!
//! A task Instance runs its own Conn Server. The host agent reaches it only through a published address and the
//! server's own CLI, which the platform runs inside the guest ([`Guest`]). The rules for the sessions the agent issues
//! live here once: their subjects, scopes and lifetimes, how an answer is read, and how a token is sealed. No token
//! enters a command line, a log or an error.

use std::io::{Read, Write as _};
use std::net::{SocketAddrV4, TcpStream};
use std::sync::Arc;
use std::time::Duration;

use orbit_proto::conn::ReceiptFile;
use serde::Deserialize;
use serde_json::{Value, json};
use zeroize::Zeroizing;

use crate::conn_relay::{Access, Instances, Session};

/// Runs the server's CLI in the guest with the given arguments and answers its standard output.
pub type Cli<'a> = &'a dyn Fn(&[&str]) -> Result<Zeroizing<String>, String>;

/// The server's port inside the guest.
pub const PORT: u16 = 3773;
/// The server's environment document, which names its environment id.
pub const ENVIRONMENT_PATH: &str = "/.well-known/t3/environment";
/// The longest answer read from the server.
pub const MAX_ANSWER: u64 = 1024 * 1024;

/// What the server's environment document names.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Environment {
    /// The server's environment id.
    pub id: String,
    /// The server's version, when the document names one.
    pub version: Option<String>,
}

/// Reads the server's environment document at `at`, once.
///
/// # Errors
/// `conn.unready` when the server cannot be reached, answers another status, or names no environment.
pub fn environment(at: SocketAddrV4) -> Result<Environment, String> {
    let (status, body) =
        http(at, "GET", ENVIRONMENT_PATH, None, None).map_err(|e| format!("conn.unready: {e}"))?;
    parse_environment(status, &body)
}

/// The environment an answer of [`ENVIRONMENT_PATH`] names.
///
/// # Errors
/// `conn.unready` for a status other than 200, a body that is not JSON, or no environment id.
pub fn parse_environment(status: u16, body: &str) -> Result<Environment, String> {
    if status != 200 {
        return Err(format!("conn.unready: the server answered {status}"));
    }
    let doc: Value = serde_json::from_str(body).map_err(|e| format!("conn.unready: {e}"))?;
    let short = |value: &Value| {
        value
            .as_str()
            .filter(|t| !t.is_empty() && t.len() <= 128 && !t.chars().any(char::is_control))
            .map(str::to_owned)
    };
    let id = short(&doc["environmentId"])
        .ok_or_else(|| "conn.unready: the server named no environment".to_owned())?;
    Ok(Environment {
        id,
        version: short(&doc["version"]),
    })
}

/// One HTTP/1.0 request to the server at `at`; answers the status and the body. A bearer goes only into the request's
/// header.
///
/// # Errors
/// The server could not be reached or its answer could not be read.
pub fn http(
    at: SocketAddrV4,
    method: &str,
    path: &str,
    bearer: Option<&str>,
    body: Option<&str>,
) -> Result<(u16, String), String> {
    let mut stream = TcpStream::connect_timeout(&at.into(), Duration::from_secs(5))
        .map_err(|e| format!("connect {at}: {e}"))?;
    stream
        .set_read_timeout(Some(Duration::from_secs(15)))
        .and_then(|()| stream.set_write_timeout(Some(Duration::from_secs(15))))
        .map_err(|e| e.to_string())?;
    let mut request = Zeroizing::new(format!(
        "{method} {path} HTTP/1.0\r\nHost: {at}\r\nAccept: application/json\r\n"
    ));
    if let Some(token) = bearer {
        request.push_str(&format!("Authorization: Bearer {token}\r\n"));
    }
    let body = body.unwrap_or("");
    if !body.is_empty() || method == "POST" {
        request.push_str(&format!(
            "Content-Type: application/json\r\nContent-Length: {}\r\n",
            body.len()
        ));
    }
    request.push_str("\r\n");
    request.push_str(body);
    stream
        .write_all(request.as_bytes())
        .map_err(|e| format!("send to {at}: {e}"))?;
    let mut raw = Vec::new();
    stream
        .take(MAX_ANSWER)
        .read_to_end(&mut raw)
        .map_err(|e| format!("read from {at}: {e}"))?;
    parse_answer(&raw)
}

/// The status and body of a raw HTTP answer; a chunked body is joined.
///
/// # Errors
/// The answer has no header end, no status, or a malformed chunk.
pub fn parse_answer(raw: &[u8]) -> Result<(u16, String), String> {
    let text = String::from_utf8_lossy(raw);
    let (head, body) = text
        .split_once("\r\n\r\n")
        .ok_or("the server's answer has no header end")?;
    let status = head
        .split_whitespace()
        .nth(1)
        .and_then(|s| s.parse::<u16>().ok())
        .ok_or("the server's answer has no status")?;
    let chunked = head.lines().any(|l| {
        l.to_ascii_lowercase().starts_with("transfer-encoding:")
            && l.to_ascii_lowercase().contains("chunked")
    });
    if !chunked {
        return Ok((status, body.to_owned()));
    }
    let mut out = String::new();
    let mut rest = body;
    loop {
        let (size, after) = rest.split_once("\r\n").ok_or("a chunk has no size line")?;
        let size = usize::from_str_radix(size.split(';').next().unwrap_or("").trim(), 16)
            .map_err(|_| "a chunk size is not hex")?;
        if size == 0 {
            return Ok((status, out));
        }
        let chunk = after
            .get(..size)
            .ok_or("a chunk is shorter than its size")?;
        out.push_str(chunk);
        rest = after.get(size..).unwrap_or("").trim_start_matches("\r\n");
    }
}

/// A short text the server's CLI takes as one value: no control character and no leading `-`.
#[must_use]
pub fn text(t: &str) -> bool {
    (1..=200).contains(&t.len()) && !t.starts_with('-') && !t.chars().any(char::is_control)
}

/// A session id the server gives: a UUID.
#[must_use]
pub fn session_id(id: &str) -> bool {
    id.len() == 36 && id.bytes().all(|c| c.is_ascii_hexdigit() || c == b'-')
}

/// A session subject the Gateway gives: lowercase letters, digits and inner hyphens.
#[must_use]
pub fn subject(s: &str) -> bool {
    (1..=80).contains(&s.len())
        && !s.starts_with('-')
        && s.bytes()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == b'-')
}

/// A session the server issued: its id and token.
pub struct Issued {
    pub id: String,
    pub token: Zeroizing<String>,
}

/// Issues a session with the given CLI arguments.
///
/// # Errors
/// `conn.session_failed` when the CLI fails or answers no session.
pub fn issue(cli: Cli<'_>, args: &[&str]) -> Result<Issued, String> {
    let mut argv = vec!["auth", "session", "issue"];
    argv.extend_from_slice(args);
    argv.push("--json");
    let answer = cli(&argv)?;
    let doc: Value = serde_json::from_str(&answer)
        .map_err(|_| "conn.session_failed: the server's answer is not JSON")?;
    let sid = doc["sessionId"].as_str().filter(|i| session_id(i));
    let token = doc["token"]
        .as_str()
        .filter(|t| !t.is_empty() && t.len() <= 4096 && !t.chars().any(char::is_control));
    match (sid, token) {
        (Some(sid), Some(token)) => Ok(Issued {
            id: sid.to_owned(),
            token: Zeroizing::new(token.to_owned()),
        }),
        _ => Err("conn.session_failed: the server answered no session".into()),
    }
}

/// Revokes, by the CLI, a session an earlier run issued under `subject` and never handed out.
///
/// # Errors
/// The CLI failed or listed a session without an id.
pub fn drop_subject(cli: Cli<'_>, subject: &str) -> Result<(), String> {
    let list = cli(&["auth", "session", "list", "--json"])?;
    let sessions: Vec<Value> =
        serde_json::from_str(&list).map_err(|e| format!("conn.session_failed: list: {e}"))?;
    for s in sessions
        .iter()
        .filter(|s| s["subject"].as_str() == Some(subject))
    {
        let sid = s["sessionId"]
            .as_str()
            .filter(|i| session_id(i))
            .ok_or("conn.session_failed: a listed session has no id")?;
        cli(&["auth", "session", "revoke", sid])?;
    }
    Ok(())
}

/// The CLI arguments of the relay's own session: read-only to observe, plus operate to send a prompt.
#[must_use]
pub fn relay_args(access: Access) -> Vec<&'static str> {
    let (subject, ttl) = match access {
        Access::Observe => ("orbit-agent-conn-observe", "1h"),
        Access::Prompt => ("orbit-agent-conn-prompt", "2m"),
    };
    let mut args = vec![
        "--subject",
        subject,
        "--label",
        "Orbit agent",
        "--ttl",
        ttl,
        "--scope",
        "orchestration:read",
    ];
    if matches!(access, Access::Prompt) {
        args.extend(["--scope", "orchestration:operate"]);
    }
    args
}

/// Issues a short-lived session for the relay, with scopes for this one purpose, on the server at `origin`.
///
/// # Errors
/// The session could not be issued.
pub fn relay_session(cli: Cli<'_>, origin: String, access: Access) -> Result<Session, String> {
    let Issued { token, .. } = issue(cli, &relay_args(access))?;
    Ok(Session::new(origin, token))
}

/// The params of `conn.session_issue`.
#[derive(Debug, Deserialize)]
pub struct IssueParams {
    pub instance_id: u64,
    /// The session's subject, one per held session, so a resent order never leaves two.
    pub subject: String,
    /// The client label the server shows, such as `mac via Orbit`.
    pub label: String,
    /// The X25519 key the token is sealed to.
    pub seal_to: String,
}

impl IssueParams {
    /// # Errors
    /// The subject, label or key is not valid.
    pub fn check(&self) -> Result<(), String> {
        if subject(&self.subject)
            && text(&self.label)
            && orbit_proto::seal::contributory(&self.seal_to)
        {
            Ok(())
        } else {
            Err("params: subject, label or seal_to is not valid".into())
        }
    }
}

/// `conn.session_issue`: a session that lasts until revoked, with the server's default scopes. A session an earlier run
/// left under the same subject goes first. Answers `{session_id, sealed}`, `sealed` holding `{"token"}`.
///
/// # Errors
/// The CLI failed or the token could not be sealed.
pub fn session_issue(cli: Cli<'_>, p: &IssueParams) -> Result<Value, String> {
    drop_subject(cli, &p.subject)?;
    let issued = issue(
        cli,
        &[
            "--label",
            &p.label,
            "--subject",
            &p.subject,
            "--ttl",
            "until-revoked",
        ],
    )?;
    let plain = Zeroizing::new(json!({"token": issued.token.as_str()}).to_string());
    let sealed = orbit_proto::seal::seal(&p.seal_to, plain.as_bytes())
        .map_err(|e| format!("conn.session_failed: seal: {e}"))?;
    Ok(json!({"session_id": issued.id, "sealed": sealed}))
}

/// One guest as the host agent reaches it. Every method blocks.
pub trait Guest: Send + Sync + 'static {
    /// The base URL the host reaches the guest's server at.
    ///
    /// # Errors
    /// `conn.environment_missing` when the Instance publishes no server.
    fn origin(&self, instance: u64) -> Result<String, String>;
    /// Runs the server's CLI in the guest on the Instance's own state.
    ///
    /// # Errors
    /// The guest could not run it or it failed.
    fn cli(&self, instance: u64, args: &[&str]) -> Result<Zeroizing<String>, String>;
    /// Reads the turn receipt `run_id` left in the guest's checkout.
    fn receipt(&self, instance: u64, run_id: &str) -> ReceiptFile;
}

/// The relay's access to guests that [`Guest`] describes.
pub struct GuestInstances<G>(Arc<G>);

impl<G: Guest> GuestInstances<G> {
    #[must_use]
    pub fn new(guest: G) -> Self {
        Self(Arc::new(guest))
    }
}

impl<G: Guest> Instances for GuestInstances<G> {
    async fn session(&self, id: u64, access: Access) -> Result<Session, String> {
        let guest = Arc::clone(&self.0);
        tokio::task::spawn_blocking(move || {
            let origin = guest.origin(id)?;
            relay_session(&|args| guest.cli(id, args), origin, access)
        })
        .await
        .map_err(|_| "conn.session_failed: the session worker stopped")?
    }

    async fn receipt(&self, id: u64, run_id: &str) -> ReceiptFile {
        let guest = Arc::clone(&self.0);
        let run_id = run_id.to_owned();
        tokio::task::spawn_blocking(move || guest.receipt(id, &run_id))
            .await
            .unwrap_or(ReceiptFile::Unreadable)
    }
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;
    use std::io::{Read, Write};

    use super::*;

    const SID: &str = "0b9a4a9e-0c6a-4a5c-8a67-6d0f4f3a1c11";

    /// A CLI that records every call and answers by subcommand.
    struct Script {
        calls: RefCell<Vec<Vec<String>>>,
        listed: String,
    }

    impl Script {
        fn new(listed: &str) -> Self {
            Self {
                calls: RefCell::default(),
                listed: listed.into(),
            }
        }

        fn run(&self, args: &[&str]) -> Result<Zeroizing<String>, String> {
            self.calls
                .borrow_mut()
                .push(args.iter().map(|a| (*a).to_owned()).collect());
            Ok(Zeroizing::new(match args[..3] {
                ["auth", "session", "list"] => self.listed.clone(),
                ["auth", "session", "issue"] => {
                    format!(r#"{{"sessionId":"{SID}","token":"secret-token"}}"#)
                }
                _ => String::new(),
            }))
        }
    }

    #[test]
    fn the_relay_observes_read_only_and_prompts_with_operate() {
        let observe = relay_args(Access::Observe);
        assert!(observe.contains(&"orbit-agent-conn-observe") && observe.contains(&"1h"));
        assert!(!observe.contains(&"orchestration:operate"));
        let prompt = relay_args(Access::Prompt);
        assert!(prompt.contains(&"orbit-agent-conn-prompt") && prompt.contains(&"2m"));
        assert_eq!(
            prompt
                .windows(2)
                .filter(|w| w[0] == "--scope")
                .map(|w| w[1])
                .collect::<Vec<_>>(),
            ["orchestration:read", "orchestration:operate"]
        );
    }

    #[test]
    fn an_issue_reads_the_session_and_refuses_a_bad_answer() {
        let script = Script::new("[]");
        let issued = issue(&|a| script.run(a), &["--subject", "s"]).unwrap();
        assert_eq!(
            (issued.id.as_str(), issued.token.as_str()),
            (SID, "secret-token")
        );
        assert_eq!(
            script.calls.borrow()[0],
            ["auth", "session", "issue", "--subject", "s", "--json"]
        );
        let bad = |_: &[&str]| Ok(Zeroizing::new(r#"{"sessionId":"x","token":"t"}"#.into()));
        // `Issued` has no `Debug`: its token never reaches a log or a panic message.
        let error = issue(&bad, &[])
            .err()
            .expect("a malformed session id is refused");
        assert!(error.starts_with("conn.session_failed"));
    }

    #[test]
    fn a_held_session_under_the_subject_is_revoked_before_the_new_one() {
        let listed = format!(
            r#"[{{"subject":"mine","sessionId":"{SID}"}},{{"subject":"other","sessionId":"{SID}"}}]"#
        );
        let script = Script::new(&listed);
        let seal = orbit_proto::seal::SealKey::generate();
        let p = IssueParams {
            instance_id: 7,
            subject: "mine".into(),
            label: "mac via Orbit".into(),
            seal_to: seal.public(),
        };
        p.check().unwrap();
        let answer = session_issue(&|a| script.run(a), &p).unwrap();
        let words: Vec<String> = script
            .calls
            .borrow()
            .iter()
            .map(|c| c[..3].join(" "))
            .collect();
        assert_eq!(
            words,
            [
                "auth session list",
                "auth session revoke",
                "auth session issue"
            ]
        );
        assert_eq!(answer["session_id"], SID);
        // The token leaves only sealed, and only the holder of the key reads it.
        let text = answer.to_string();
        assert!(!text.contains("secret-token"));
        let plain = seal
            .open_sealed(answer["sealed"].as_str().unwrap())
            .unwrap();
        assert_eq!(
            serde_json::from_slice::<Value>(&plain).unwrap(),
            json!({"token": "secret-token"})
        );
    }

    #[test]
    fn answers_parse_plain_and_chunked_bodies() {
        let plain = b"HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: 16\r\n\r\n{\"revoked\":true}";
        assert_eq!(parse_answer(plain), Ok((200, "{\"revoked\":true}".into())));
        let chunked = b"HTTP/1.1 403 Forbidden\r\nTransfer-Encoding: chunked\r\n\r\n4\r\n{\"a\"\r\n3\r\n:1}\r\n0\r\n\r\n";
        assert_eq!(parse_answer(chunked), Ok((403, "{\"a\":1}".into())));
        assert!(parse_answer(b"garbage").is_err());
    }

    #[test]
    fn the_environment_document_names_the_id_and_the_version_when_present() {
        assert_eq!(
            parse_environment(200, r#"{"environmentId":"env-1","a":true}"#),
            Ok(Environment {
                id: "env-1".into(),
                version: None
            })
        );
        assert_eq!(
            parse_environment(200, r#"{"environmentId":"env-1","version":"0.9.1"}"#),
            Ok(Environment {
                id: "env-1".into(),
                version: Some("0.9.1".into())
            })
        );
        for (status, body) in [
            (503, r#"{"environmentId":"env-1"}"#),
            (200, "not json"),
            (200, r#"{"environmentId":""}"#),
            (200, r#"{"environmentId":7}"#),
            (200, "{}"),
        ] {
            let error = parse_environment(status, body).unwrap_err();
            assert!(
                error.starts_with("conn.unready"),
                "{status} {body}: {error}"
            );
        }
    }

    #[test]
    fn the_environment_is_read_with_one_plain_get() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let std::net::SocketAddr::V4(at) = listener.local_addr().unwrap() else {
            unreachable!()
        };
        let served = std::thread::spawn(move || {
            let (mut s, _) = listener.accept().unwrap();
            let mut buf = vec![0; 4096];
            let n = s.read(&mut buf).unwrap();
            s.write_all(
                b"HTTP/1.1 200 OK\r\ncontent-length: 25\r\n\r\n{\"environmentId\":\"env-1\"}",
            )
            .unwrap();
            String::from_utf8_lossy(&buf[..n]).into_owned()
        });
        assert_eq!(environment(at).unwrap().id, "env-1");
        let request = served.join().unwrap();
        assert!(request.starts_with("GET /.well-known/t3/environment HTTP/1.0\r\n"));
        assert!(!request.contains("Authorization"));
    }

    #[test]
    fn issue_params_refuse_what_the_cli_would_read_as_a_flag() {
        let seal = orbit_proto::seal::SealKey::generate().public();
        let p = |subject: &str, label: &str, key: &str| IssueParams {
            instance_id: 1,
            subject: subject.into(),
            label: label.into(),
            seal_to: key.into(),
        };
        assert!(p("ok-1", "mac", &seal).check().is_ok());
        assert!(p("-bad", "mac", &seal).check().is_err());
        assert!(p("Upper", "mac", &seal).check().is_err());
        assert!(p("ok", "--flag", &seal).check().is_err());
        assert!(p("ok", "mac", "not-a-key").check().is_err());
    }
}
