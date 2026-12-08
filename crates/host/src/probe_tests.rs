//! `http.probe` against a scripted system: curl's answers come from a queue whose last entry repeats, every command is
//! kept, and the clock moves only when the probe sleeps.

use std::cell::{Cell, RefCell};
use std::collections::VecDeque;
use std::path::Path;
use std::time::{Duration, Instant};

use serde_json::{json, Value};

use super::*;

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct Fixture {
    url: String,
    budget_ms: u64,
    #[serde(default)]
    headers: Vec<ProbeHeader>,
    ca: Option<String>,
    resolve: Option<String>,
    status: Option<Value>,
}

fn request(input: &Value) -> Result<ProbeRequest, Failure> {
    let bad = || invalid("invalid probe fixture");
    if !input.is_object()
        || ["ca", "resolve", "status"]
            .into_iter()
            .any(|key| input.get(key).is_some_and(Value::is_null))
        || input
            .get("headers")
            .and_then(Value::as_array)
            .is_some_and(|headers| headers.iter().any(|header| !header.is_object()))
    {
        return Err(bad());
    }
    let Fixture {
        url,
        budget_ms,
        headers,
        ca,
        resolve,
        status,
    } = parse(input)?;
    let status = match status {
        None => ProbeStatus::Success,
        Some(Value::String(status)) if status == "any" => ProbeStatus::Any,
        Some(Value::Number(status)) => ProbeStatus::Exact(
            status
                .as_u64()
                .and_then(|code| u16::try_from(code).ok())
                .ok_or_else(bad)?,
        ),
        _ => return Err(bad()),
    };
    Ok(ProbeRequest {
        url,
        budget_ms,
        headers,
        status,
        ca,
        resolve,
    })
}

pub(super) fn probe_fixture(system: &impl System, input: &Value) -> Result<(), Failure> {
    super::probe(system, &request(input)?).map(drop)
}

pub(super) fn probe_status_fixture(system: &impl System, input: &Value) -> Result<u16, Failure> {
    super::probe_status(system, &request(input)?).map(|response| response.status)
}

use self::{probe_fixture as probe, probe_status_fixture as probe_status};

/// What curl answers: its exit code and its standard output's bytes.
type Reply = Result<(Option<i32>, Vec<u8>), String>;

struct Script {
    root: tempfile::TempDir,
    curl: RefCell<VecDeque<Reply>>,
    ran: RefCell<Vec<Vec<String>>>,
    clock: Cell<Instant>,
}

#[expect(clippy::unnecessary_wraps, reason = "a reply in the queue's type")]
/// A successful answer of a request: the final status that `--write-out` writes; the body went to `/dev/null`.
fn answered(status: &str) -> Reply {
    Ok((Some(0), status.as_bytes().to_vec()))
}

fn ok() -> Reply {
    answered("200")
}

#[expect(clippy::unnecessary_wraps, reason = "a reply in the queue's type")]
/// curl's exit 22 for a status of 400 or above under `--fail`.
fn failed() -> Reply {
    Ok((Some(22), Vec::new()))
}

impl Script {
    fn new(curl: Vec<Reply>) -> Self {
        Self {
            root: tempfile::tempdir().expect("a scratch root"),
            curl: RefCell::new(curl.into()),
            ran: RefCell::default(),
            clock: Cell::new(Instant::now()),
        }
    }

    fn next<T: Clone>(queue: &RefCell<VecDeque<T>>) -> Option<T> {
        let mut queue = queue.borrow_mut();
        if queue.len() > 1 {
            queue.pop_front()
        } else {
            queue.front().cloned()
        }
    }

    fn curls(&self) -> Vec<Vec<String>> {
        self.ran.borrow().clone()
    }

    fn reply(&self, argv: &[String]) -> Reply {
        self.ran.borrow_mut().push(argv.to_vec());
        Self::next(&self.curl).unwrap_or_else(|| Err("nothing scripted".to_owned()))
    }
}

impl System for Script {
    fn root(&self) -> &Path {
        self.root.path()
    }

    fn run(&self, _seconds: u32, _argv: &[String]) -> Result<String, String> {
        Err("a probe runs curl with a clean environment".to_owned())
    }

    fn status_input(
        &self,
        _seconds: u32,
        argv: &[String],
        stdin: Option<&[u8]>,
    ) -> Result<(Option<i32>, Vec<u8>), String> {
        if stdin.is_some() {
            return Err("a probe sends no body".to_owned());
        }
        self.reply(argv)
    }

    fn change(&self, _seconds: u32, _argv: &[String]) -> Result<String, String> {
        Err("a probe changes nothing".to_owned())
    }

    fn run_clean(&self, _limit: Duration, _argv: &[String]) -> Result<String, String> {
        Err("not scripted".to_owned())
    }

    fn blob(&self, _sha256: &str) -> Result<Vec<u8>, String> {
        Err("no blobs".to_owned())
    }

    fn now(&self) -> Instant {
        self.clock.get()
    }

    fn sleep(&self, duration: Duration) {
        self.clock.set(self.clock.get() + duration);
    }
}

fn strings(parts: &[&str]) -> Vec<String> {
    parts.iter().map(|part| (*part).to_owned()).collect()
}

const URL: &str = "https://orbit.test/api/v1/doctor";

/// A request's command line without options of its own.
fn request_argv(seconds: &str) -> Vec<String> {
    strings(&[
        "/usr/bin/curl",
        "-q",
        "--proto",
        "=http,https",
        "--proto-redir",
        "=http,https",
        "--globoff",
        "--silent",
        "--show-error",
        "--fail",
        "--max-redirs",
        "0",
        "--output",
        "/dev/null",
        "--write-out",
        "%{http_code}",
        "--max-time",
        seconds,
        "--",
        URL,
    ])
}

#[test]
fn a_request_reads_the_final_status_with_a_fixed_write_out_and_one_deadline() {
    let script = Script::new(vec![ok()]);
    assert_eq!(
        probe(&script, &json!({"url": URL, "budget_ms": 600})),
        Ok(())
    );
    assert_eq!(script.curls(), vec![request_argv("0.600")]);
    // The second read gets only the 350 ms left.
    let script = Script::new(vec![failed(), ok()]);
    assert_eq!(
        probe(&script, &json!({"url": URL, "budget_ms": 600})),
        Ok(())
    );
    assert_eq!(
        script.curls(),
        vec![request_argv("0.600"), request_argv("0.350")]
    );
    // Unmet until the budget ends: reads at 0 ms, 250 ms and 500 ms.
    let script = Script::new(vec![failed()]);
    assert_eq!(
        probe(&script, &json!({"url": URL, "budget_ms": 600}))
            .expect_err("unmet")
            .code,
        "http.probe_unmet"
    );
    assert_eq!(script.curls().len(), 3);
}

#[test]
fn a_request_needs_a_2xx_final_status() {
    for status in ["301", "302", "304", "000", "100"] {
        let script = Script::new(vec![answered(status)]);
        assert_eq!(
            probe(&script, &json!({"url": URL, "budget_ms": 600}))
                .expect_err("miss")
                .code,
            "http.probe_unmet",
            "{status}"
        );
    }
    // An output that is not exactly the status is no answer.
    for out in [&b"20"[..], b"x200", b"2000"] {
        let script = Script::new(vec![Ok((Some(0), out.to_vec()))]);
        assert_eq!(
            probe(&script, &json!({"url": URL, "budget_ms": 600}))
                .expect_err("short")
                .code,
            "http.probe_unmet"
        );
    }
}

#[test]
fn a_request_refuses_inputs_outside_their_one_shape() {
    let header = |name: &str, value: &str| json!({"url": URL, "budget_ms": 600, "headers": [{"name": name, "value": value}]});
    let nine: Vec<Value> = (0..9)
        .map(|n| json!({"name": format!("X-{n}"), "value": "v"}))
        .collect();
    let refused = [
        // An object in its one shape.
        json!([URL, 600]),
        json!(null),
        json!("x"),
        json!({"url": URL}),
        json!({"url": "file:///etc/shadow", "budget_ms": 600}),
        json!({"url": URL, "budget_ms": 0}),
        json!({"url": URL, "budget_ms": 60_001}),
        json!({"url": URL, "budget_ms": 600, "headers": [["X-A", "v"]]}),
        json!({"url": URL, "budget_ms": 600, "headers": {"name": "X-A", "value": "v"}}),
        json!({"url": URL, "budget_ms": 600, "headers": null}),
        json!({"url": URL, "budget_ms": 600, "status": null}),
        json!({"url": URL, "budget_ms": 600, "status": 99}),
        json!({"url": URL, "budget_ms": 600, "status": "2xx"}),
        json!({"url": URL, "budget_ms": 600, "status": "non5xx"}),
        json!({"url": URL, "budget_ms": 600, "ca": "ca.pem"}),
        // Options the probe does not have.
        json!({"url": URL, "budget_ms": 600, "contains": ["ok"]}),
        json!({"url": URL, "budget_ms": 600, "prefix": "ok"}),
        json!({"url": URL, "budget_ms": 600, "answer": "body"}),
        json!({"url": URL, "budget_ms": 600, "method": "POST", "body": "x"}),
        json!({"url": URL, "budget_ms": 600, "insecure": true}),
        json!({"url": URL, "budget_ms": 600, "at": {"instance": {"project": "default", "name": "copy-1"}}}),
        json!({"url": URL, "budget_ms": 600, "command": ["/bin/sh"]}),
        // Headers.
        json!({"url": URL, "budget_ms": 600, "headers": nine}),
        header("Content-Length", "1"),
        header("transfer-encoding", "chunked"),
        header("CONNECTION", "close"),
        header("Bad Name", "v"),
        header("Bad:Name", "v"),
        header("", "v"),
        header("X-A", ""),
        header("X-A", " v"),
        header("X-A", "v "),
        header("X-A", "a\rb"),
        header("X-A", "a\nb"),
        header("X-A", "a\0b"),
        header("X-A", "a\u{7f}b"),
        header("X-A", "a\tb"),
        json!({"url": URL, "budget_ms": 600, "headers": [{"name": "X-A", "value": "v", "extra": 1}]}),
    ];
    for input in refused {
        let script = Script::new(vec![ok()]);
        assert_eq!(
            probe(&script, &input).expect_err("refused").code,
            "host.input_invalid",
            "{input}"
        );
        assert!(script.curls().is_empty(), "{input} ran a command");
    }
    // The bounds themselves are admitted: 8 headers, any RFC 9110 token name, inner white space.
    let eight: Vec<Value> = (0..8)
        .map(|n| json!({"name": format!("X-{n}!#$%&'*+.^_`|~"), "value": "v w"}))
        .collect();
    let script = Script::new(vec![ok()]);
    assert_eq!(
        probe(
            &script,
            &json!({"url": URL, "budget_ms": 600, "headers": eight})
        ),
        Ok(())
    );
}

#[test]
fn an_expected_status_with_a_trusted_ca_and_a_resolved_address_reaches_curl() {
    let order = json!({
        "url": URL,
        "budget_ms": 600,
        "status": 403,
        "ca": "/etc/ssl/certs/ca.pem",
        "resolve": "orbit.test:443:192.0.2.10",
        "headers": [{"name": "Host", "value": "app.test"}],
    });
    let script = Script::new(vec![answered("403")]);
    assert_eq!(probe(&script, &order), Ok(()));
    let argv = script.curls()[0].clone();
    let holds = |flag: &str, value: &str| {
        argv.windows(2)
            .any(|pair| pair[0] == flag && pair[1] == value)
    };
    assert!(holds("--cacert", "/etc/ssl/certs/ca.pem"));
    assert!(holds("--resolve", "orbit.test:443:192.0.2.10"));
    assert!(holds("--header", "Host: app.test"));
    assert!(!argv
        .iter()
        .any(|part| part == "--fail" || part == "--insecure"));
    // 404 is not the expected 403.
    let script = Script::new(vec![answered("404")]);
    assert_eq!(
        probe(&script, &order).expect_err("wrong status").code,
        "http.probe_unmet"
    );
}

#[test]
fn a_resolve_pin_runs_only_when_its_host_and_port_match_the_url() {
    let runs = |url: &str, pin: &str| {
        let script = Script::new(vec![ok()]);
        assert_eq!(
            probe(
                &script,
                &json!({"url": url, "budget_ms": 600, "resolve": pin})
            ),
            Ok(()),
            "{url} {pin}"
        );
        assert!(
            script.curls()[0]
                .windows(2)
                .any(|pair| pair[0] == "--resolve" && pair[1] == pin),
            "{url} {pin}"
        );
    };
    runs(URL, "orbit.test:443:192.0.2.10");
    runs(
        "https://orbit.test:8443/health",
        "orbit.test:8443:192.0.2.10",
    );
    runs("http://example.test/health", "example.test:80:192.0.2.10");
    runs("https://Example.Test/health", "example.test:443:192.0.2.10");
    runs(URL, "orbit.test:443:[2001:db8::1]");

    let refuses = |url: &str, pin: &str| {
        let script = Script::new(vec![ok()]);
        assert_eq!(
            probe(
                &script,
                &json!({"url": url, "budget_ms": 600, "resolve": pin})
            )
            .expect_err("refused")
            .code,
            "host.input_invalid",
            "{url} {pin}"
        );
        assert!(script.curls().is_empty(), "{url} {pin}");
    };
    refuses(URL, "example.test:443:192.0.2.10");
    refuses(URL, "orbit.test:80:192.0.2.10");
    refuses(
        "https://orbit.test:8443/health",
        "orbit.test:443:192.0.2.10",
    );
    refuses(URL, "orbit.test:443:not-an-address");
    refuses(URL, "orbit.test:443:[2001:db8::1::2]");
    // Only a plain DNS host takes a pin: no address literal, user part or percent-encoding.
    refuses("http://10.0.0.2/health", "10.0.0.2:80:192.0.2.10");
    refuses(
        "http://user@example.test/health",
        "example.test:80:192.0.2.10",
    );
    refuses("http://ex%61mple.test/health", "example.test:80:192.0.2.10");
    refuses("https://[2001:db8::1]/health", "2001:db8::1:443:192.0.2.10");
}

#[test]
fn status_modes_and_probe_status_match() {
    let script = Script::new(vec![answered("503")]);
    assert_eq!(
        probe_status(
            &script,
            &json!({"url": URL, "budget_ms": 600, "status": "any"})
        ),
        Ok(503)
    );
    // Transport failure `000` never matches `any`.
    let script = Script::new(vec![answered("000")]);
    assert_eq!(
        probe_status(
            &script,
            &json!({"url": URL, "budget_ms": 600, "status": "any"})
        )
        .expect_err("000")
        .code,
        "http.probe_unmet"
    );
    let script = Script::new(vec![answered("204")]);
    assert_eq!(
        probe_status(&script, &json!({"url": URL, "budget_ms": 600})),
        Ok(204)
    );
}
