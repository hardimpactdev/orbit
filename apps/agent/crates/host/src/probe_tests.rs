//! `http.probe` against a scripted system: curl's answers and the Incus states come from queues whose last entry repeats,
//! every command and its standard input are kept, and the clock moves only when the probe sleeps or a state read takes time.

use std::cell::{Cell, RefCell};
use std::collections::VecDeque;
use std::path::Path;
use std::time::{Duration, Instant};

use serde_json::{json, Value};

use super::*;

/// What curl answers: its exit code and its standard output's bytes.
type Reply = Result<(Option<i32>, Vec<u8>), String>;
/// One command line, with its standard input when it took one.
type Ran = (Vec<String>, Option<Vec<u8>>);

struct Script {
    root: tempfile::TempDir,
    curl: RefCell<VecDeque<Reply>>,
    /// Each state read: the time it takes and what Incus answers.
    states: RefCell<VecDeque<(Duration, Result<String, String>)>>,
    ran: RefCell<Vec<Ran>>,
    clock: Cell<Instant>,
}

#[expect(clippy::unnecessary_wraps, reason = "a reply in the queue's type")]
/// A successful answer of a request: the body, then the final status that `--write-out` appends.
fn answered(body: &[u8], status: &str) -> Reply {
    let mut out = body.to_vec();
    out.extend_from_slice(status.as_bytes());
    Ok((Some(0), out))
}

fn ok(body: &str) -> Reply {
    answered(body.as_bytes(), "200")
}

#[expect(clippy::unnecessary_wraps, reason = "a reply in the queue's type")]
/// curl's exit 22 for a status of 400 or above under `--fail`.
fn failed() -> Reply {
    Ok((Some(22), Vec::new()))
}

fn running(pid: u64) -> Value {
    json!({"status": "Running", "pid": pid})
}

impl Script {
    fn new(curl: Vec<Reply>) -> Self {
        Self {
            root: tempfile::tempdir().expect("a scratch root"),
            curl: RefCell::new(curl.into()),
            states: RefCell::default(),
            ran: RefCell::default(),
            clock: Cell::new(Instant::now()),
        }
    }

    fn states(self, states: &[Value]) -> Self {
        *self.states.borrow_mut() = states
            .iter()
            .map(|state| (Duration::ZERO, Ok(state.to_string())))
            .collect();
        self
    }

    fn timed_states(self, states: Vec<(Duration, Result<String, String>)>) -> Self {
        *self.states.borrow_mut() = states.into();
        self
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
        self.ran
            .borrow()
            .iter()
            .filter(|(argv, _)| argv.iter().any(|part| part == "/usr/bin/curl"))
            .map(|(argv, _)| argv.clone())
            .collect()
    }

    fn inputs(&self) -> Vec<Option<Vec<u8>>> {
        self.ran
            .borrow()
            .iter()
            .filter(|(argv, _)| argv.iter().any(|part| part == "/usr/bin/curl"))
            .map(|(_, input)| input.clone())
            .collect()
    }

    fn state_reads(&self) -> Vec<Vec<String>> {
        self.ran
            .borrow()
            .iter()
            .filter(|(argv, _)| argv[0] == "/usr/bin/incus")
            .map(|(argv, _)| argv.clone())
            .collect()
    }

    fn state(&self, argv: &[String]) -> Result<String, String> {
        self.ran.borrow_mut().push((argv.to_vec(), None));
        let (cost, answer) = Self::next(&self.states)
            .unwrap_or((Duration::ZERO, Err("nothing scripted".to_owned())));
        self.clock.set(self.clock.get() + cost);
        answer
    }

    fn reply(&self, argv: &[String], stdin: Option<&[u8]>) -> Reply {
        self.ran
            .borrow_mut()
            .push((argv.to_vec(), stdin.map(<[u8]>::to_vec)));
        Self::next(&self.curl).unwrap_or_else(|| Err("nothing scripted".to_owned()))
    }
}

impl System for Script {
    fn local_incus(&self) -> std::boxed::Box<dyn crate::LocalIncus + '_> {
        crate::test_incus::QueryAs::boxed(self, crate::test_incus::Via::Run)
    }

    fn root(&self) -> &Path {
        self.root.path()
    }

    fn run(&self, _seconds: u32, argv: &[String]) -> Result<String, String> {
        if argv[0] == "/usr/bin/incus" {
            return self.state(argv);
        }
        match self.reply(argv, None)? {
            (Some(0), out) => Ok(String::from_utf8_lossy(&out).into_owned()),
            _ => Err("curl: (22) The requested URL returned error".to_owned()),
        }
    }

    fn status_input(
        &self,
        _seconds: u32,
        argv: &[String],
        stdin: Option<&[u8]>,
    ) -> Result<(Option<i32>, Vec<u8>), String> {
        self.reply(argv, stdin)
    }

    fn status(&self, _seconds: u32, _argv: &[String]) -> Result<(Option<i32>, Vec<u8>), String> {
        Err("not scripted".to_owned())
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

const URL: &str = "https://10.0.0.2/api/v1/doctor";

/// Main's command line for one read with `--max-time <seconds>`.
fn main_argv(seconds: &str) -> Vec<String> {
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
        "--max-time",
        seconds,
        "--",
        URL,
    ])
}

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
        "--max-filesize",
        "61440",
        "--write-out",
        "%{http_code}",
        "--max-time",
        seconds,
        "--",
        URL,
    ])
}

fn at() -> Value {
    json!({"instance": {"project": "fleet:1", "name": "copy-1"}})
}

fn state_read() -> Vec<String> {
    strings(&[
        "/usr/bin/incus",
        "query",
        "--",
        "/1.0/instances/copy-1/state?project=fleet%3A1",
    ])
}

/// Main's answers, by main's code: met, unmet with its reads and their limits, and refused.
#[test]
fn main_shapes_run_mains_command_line_and_answers_byte_for_byte() {
    // The object and the three lengths of the positional array: url, budget, contains, lacks.
    for input in [
        json!({"url": URL, "budget_ms": 600, "contains": ["ok"]}),
        json!([URL, 600]),
        json!([URL, 600, ["ok"]]),
        json!([URL, 600, ["ok"], ["bad"]]),
    ] {
        let script = Script::new(vec![Ok((Some(0), b"ok".to_vec()))]);
        assert_eq!(
            probe(&script, &input),
            Ok(Probed { output: None }),
            "{input}"
        );
        assert_eq!(script.curls(), vec![main_argv("0.600")], "{input}");
        assert_eq!(script.inputs(), vec![None]);
        assert_eq!(script.state_reads(), Vec::<Vec<String>>::new());
    }
    // Unmet: main reads at 0 ms, 250 ms and 500 ms, with its 500 ms floor, and stops at the budget.
    for input in [
        json!([URL, 600, ["ok"], ["bad"]]),
        json!({"url": URL, "budget_ms": 600, "lacks": ["bad"]}),
    ] {
        let script = Script::new(vec![Ok((Some(0), b"ok bad".to_vec()))]);
        assert_eq!(
            probe(&script, &input).expect_err("unmet").code,
            "http.probe_unmet"
        );
        assert_eq!(
            script.curls(),
            vec![main_argv("0.600"), main_argv("0.500"), main_argv("0.500")]
        );
    }
    // A 3xx is a success in main's shape, as on main: it has no status check.
    let script = Script::new(vec![Ok((Some(0), b"moved".to_vec()))]);
    assert_eq!(
        probe(&script, &json!([URL, 600, ["moved"]])),
        Ok(Probed { output: None })
    );
    // Main's refusals: too long an array, a wrong type, an empty text, a bad scheme.
    for input in [
        json!([URL, 600, [], [], []]),
        json!([URL]),
        json!([URL, "600"]),
        json!([URL, 600, [""]]),
        json!(["file:///etc/shadow", 600]),
        json!(null),
        json!("x"),
    ] {
        let script = Script::new(vec![Ok((Some(0), b"ok".to_vec()))]);
        assert_eq!(
            probe(&script, &input).expect_err("refused").code,
            "host.input_invalid",
            "{input}"
        );
        assert_eq!(script.curls(), Vec::<Vec<String>>::new());
    }
}

#[test]
fn a_request_reads_the_final_status_with_a_fixed_write_out_and_one_deadline() {
    let script = Script::new(vec![ok("ok")]);
    assert_eq!(
        probe(
            &script,
            &json!({"url": URL, "budget_ms": 600, "prefix": "ok"})
        ),
        Ok(Probed { output: None })
    );
    assert_eq!(script.curls(), vec![request_argv("0.600")]);
    // No floor: the second read gets only the 350 ms left.
    let script = Script::new(vec![ok("no"), ok("ok")]);
    assert_eq!(
        probe(
            &script,
            &json!({"url": URL, "budget_ms": 600, "prefix": "ok"})
        ),
        Ok(Probed { output: None })
    );
    assert_eq!(
        script.curls(),
        vec![request_argv("0.600"), request_argv("0.350")]
    );
}

#[test]
fn a_request_needs_a_2xx_final_status() {
    for status in ["301", "302", "304", "000", "100"] {
        let script = Script::new(vec![answered(b"ok", status)]);
        assert_eq!(
            probe(
                &script,
                &json!({"url": URL, "budget_ms": 600, "prefix": "ok"})
            )
            .expect_err("miss")
            .code,
            "http.probe_unmet",
            "{status}"
        );
    }
    let script = Script::new(vec![failed()]);
    assert_eq!(
        probe(
            &script,
            &json!({"url": URL, "budget_ms": 600, "prefix": "ok"})
        )
        .expect_err("4xx")
        .code,
        "http.probe_unmet"
    );
    // The status is not part of the body: `{"a"}` then `204`.
    let script = Script::new(vec![answered(br#"{"a"}"#, "204")]);
    let probed = probe(
        &script,
        &json!({"url": URL, "budget_ms": 600, "prefix": "{", "answer": "body"}),
    )
    .expect("2xx");
    let output: Value = serde_json::from_str(&probed.output.expect("an output")).expect("JSON");
    assert_eq!(output, json!({"body": r#"{"a"}"#}));
    // An output shorter than the status is no answer.
    let script = Script::new(vec![Ok((Some(0), b"20".to_vec()))]);
    assert_eq!(
        probe(
            &script,
            &json!({"url": URL, "budget_ms": 600, "insecure": true})
        )
        .expect_err("short")
        .code,
        "http.probe_unmet"
    );
}

#[test]
fn at_reads_in_the_instance_network_namespace_without_a_proxy() {
    let script = Script::new(vec![ok("ok")]).states(&[running(4242)]);
    assert_eq!(
        probe(&script, &json!({"url": URL, "budget_ms": 600, "at": at()})),
        Ok(Probed { output: None })
    );
    let mut expected = strings(&["/usr/bin/nsenter", "--net=/proc/4242/ns/net", "--"]);
    expected.extend(strings(&[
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
        "--max-filesize",
        "61440",
        "--write-out",
        "%{http_code}",
        "--noproxy",
        "*",
        "--max-time",
        "0.600",
        "--",
        URL,
    ]));
    assert_eq!(script.curls(), vec![expected]);
    // The state of that one instance is read before and again after the read; the project is one query value.
    assert_eq!(script.state_reads(), vec![state_read(), state_read()]);
}

#[test]
fn at_counts_a_read_whose_instance_process_changed_or_ended_as_a_miss() {
    let script = Script::new(vec![ok("ok")]).states(&[running(100), running(200)]);
    let probed = probe(
        &script,
        &json!({"url": URL, "budget_ms": 2000, "at": at(), "answer": "body"}),
    )
    .expect("met");
    assert_eq!(
        serde_json::from_str::<Value>(&probed.output.expect("output")).expect("JSON"),
        json!({"body": "ok"})
    );
    let nets: Vec<String> = script.curls().iter().map(|argv| argv[1].clone()).collect();
    assert_eq!(
        nets,
        vec!["--net=/proc/100/ns/net", "--net=/proc/200/ns/net"]
    );
    // A second read that fails, or answers stopped, is a miss.
    for after in [
        Err("Error: connection refused".to_owned()),
        Ok(json!({"status": "Stopped", "pid": 0}).to_string()),
    ] {
        let script = Script::new(vec![ok("ok")]).timed_states(vec![
            (Duration::ZERO, Ok(running(100).to_string())),
            (Duration::ZERO, after.clone()),
        ]);
        assert_eq!(
            probe(&script, &json!({"url": URL, "budget_ms": 600, "at": at()}))
                .expect_err("miss")
                .code,
            "http.probe_unmet",
            "{after:?}"
        );
        assert_eq!(
            script.curls().len(),
            1,
            "after the second read, no curl runs: {after:?}"
        );
    }
}

#[test]
fn at_on_an_instance_without_a_pid_above_1_runs_no_curl() {
    let states = [
        json!({"status": "Stopped", "pid": 0}).to_string(),
        json!({"status": "Running", "pid": 0}).to_string(),
        json!({"status": "Running", "pid": 1}).to_string(),
        json!({"status": "Running", "pid": 4_294_967_296_u64}).to_string(),
        json!({"status": "Running", "pid": -5}).to_string(),
        json!({"status": "Running"}).to_string(),
        json!("no state").to_string(),
        "{\"status\": \"Running\", \"pid\": ".to_owned(),
        "not JSON".to_owned(),
    ];
    for state in states {
        let script =
            Script::new(vec![ok("ok")]).timed_states(vec![(Duration::ZERO, Ok(state.clone()))]);
        assert_eq!(
            probe(&script, &json!({"url": URL, "budget_ms": 600, "at": at()}))
                .expect_err("no pid")
                .code,
            "http.probe_unmet",
            "{state}"
        );
        assert_eq!(script.curls(), Vec::<Vec<String>>::new(), "{state}");
    }
    let script = Script::new(vec![ok("ok")]).timed_states(vec![(
        Duration::ZERO,
        Err("Error: Instance not found".to_owned()),
    )]);
    assert_eq!(
        probe(&script, &json!({"url": URL, "budget_ms": 600, "at": at()}))
            .expect_err("missing")
            .code,
        "http.probe_unmet"
    );
    assert_eq!(script.curls(), Vec::<Vec<String>>::new());
}

#[test]
fn a_slow_state_read_shares_the_budget_with_curl() {
    // The first read takes 400 ms of 600: curl gets the 200 ms left.
    let script = Script::new(vec![ok("ok")]).timed_states(vec![
        (Duration::from_millis(400), Ok(running(9).to_string())),
        (Duration::ZERO, Ok(running(9).to_string())),
    ]);
    assert_eq!(
        probe(&script, &json!({"url": URL, "budget_ms": 600, "at": at()})),
        Ok(Probed { output: None })
    );
    assert_eq!(script.curls()[0][script.curls()[0].len() - 3], "0.200");
    // The first read takes the whole budget: no curl runs.
    let script = Script::new(vec![ok("ok")]).timed_states(vec![(
        Duration::from_millis(600),
        Ok(running(9).to_string()),
    )]);
    assert_eq!(
        probe(&script, &json!({"url": URL, "budget_ms": 600, "at": at()}))
            .expect_err("no time")
            .code,
        "http.probe_unmet"
    );
    assert_eq!(script.curls(), Vec::<Vec<String>>::new());
    // The second read ends after the budget: the answer met the expectation and the pid held, yet it is no success.
    let script = Script::new(vec![ok("ok")]).timed_states(vec![
        (Duration::ZERO, Ok(running(9).to_string())),
        (Duration::from_millis(700), Ok(running(9).to_string())),
    ]);
    assert_eq!(
        probe(&script, &json!({"url": URL, "budget_ms": 600, "at": at()}))
            .expect_err("late")
            .code,
        "http.probe_unmet"
    );
    assert_eq!(script.curls().len(), 1);
}

#[test]
fn a_post_sends_its_body_and_headers_as_data() {
    let script = Script::new(vec![ok(r#"{"data":{"healthy":true}}"#)]);
    let input = json!({
        "url": URL, "budget_ms": 600, "method": "POST", "body": "{\"secret\":1}", "insecure": true,
        "headers": [{"name": "Host", "value": "gateway.test"}, {"name": "Content-Type", "value": "application/json"}],
        "prefix": r#"{"data":{"healthy":true"#,
    });
    assert_eq!(probe(&script, &input), Ok(Probed { output: None }));
    let expected = strings(&[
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
        "--max-filesize",
        "61440",
        "--write-out",
        "%{http_code}",
        "--insecure",
        "--header",
        "Host: gateway.test",
        "--header",
        "Content-Type: application/json",
        "--data-binary",
        "@-",
        "--max-time",
        "0.600",
        "--",
        URL,
    ]);
    assert_eq!(script.curls(), vec![expected]);
    assert_eq!(script.inputs(), vec![Some(b"{\"secret\":1}".to_vec())]);
    // A POST without a body sends an empty one; a GET sends none.
    let script = Script::new(vec![ok("ok")]);
    assert_eq!(
        probe(
            &script,
            &json!({"url": URL, "budget_ms": 600, "method": "POST"})
        ),
        Ok(Probed { output: None })
    );
    assert_eq!(script.inputs(), vec![Some(Vec::new())]);
    let script = Script::new(vec![ok("ok")]);
    assert_eq!(
        probe(
            &script,
            &json!({"url": URL, "budget_ms": 600, "method": "GET"})
        ),
        Ok(Probed { output: None })
    );
    assert_eq!(script.inputs(), vec![None]);
}

#[test]
fn the_expectation_reads_the_raw_bytes() {
    let script = Script::new(vec![
        ok(r#"{"data":{"healthy":false}}"#),
        ok(r#"x{"data":{"healthy":true}}"#),
        ok(r#"{"data":{"healthy":true}}"#),
    ]);
    let input = json!({"url": URL, "budget_ms": 2000, "prefix": r#"{"data":{"healthy":true"#, "answer": "body"});
    let output: Value =
        serde_json::from_str(&probe(&script, &input).expect("met").output.expect("output"))
            .expect("JSON");
    assert_eq!(output, json!({"body": r#"{"data":{"healthy":true}}"#}));
    assert_eq!(script.curls().len(), 3);
    // Bytes that are not UTF-8 meet `contains` and `lacks` as bytes, without `answer`.
    let script = Script::new(vec![answered(b"\xffok\xfe", "200")]);
    assert_eq!(
        probe(
            &script,
            &json!({"url": URL, "budget_ms": 600, "contains": ["ok"], "lacks": ["\u{fffd}"], "insecure": false})
        ),
        Ok(Probed { output: None })
    );
}

#[test]
fn answer_body_refuses_a_body_that_is_not_utf8_and_never_converts_it() {
    let script = Script::new(vec![answered(b"ok\xff", "200")]);
    assert_eq!(
        probe(
            &script,
            &json!({"url": URL, "budget_ms": 600, "prefix": "ok", "answer": "body"})
        )
        .expect_err("bytes")
        .code,
        "http.probe_body_invalid"
    );
    assert_eq!(script.curls().len(), 1, "the refusal ends the probe");
}

#[test]
fn answer_body_fits_the_output_that_dispatch_admits() {
    use orbit_executor_core::relay::MAX_OUTPUT_BYTES;
    // `"{\"body\":\"…\"}"`: 17 bytes around the body once the output is encoded as the reply's string.
    let fits = "a".repeat(MAX_OUTPUT_BYTES - 17);
    let script = Script::new(vec![ok(&fits)]);
    let output = probe(
        &script,
        &json!({"url": URL, "budget_ms": 600, "answer": "body"}),
    )
    .expect("fits")
    .output
    .expect("output");
    assert!(orbit_executor_core::relay::output_fits(&output));
    assert_eq!(
        serde_json::from_str::<Value>(&output).expect("JSON"),
        json!({"body": fits})
    );
    let over = "a".repeat(MAX_OUTPUT_BYTES - 16);
    let script = Script::new(vec![ok(&over)]);
    assert_eq!(
        probe(
            &script,
            &json!({"url": URL, "budget_ms": 600, "answer": "body"})
        )
        .expect_err("too large")
        .code,
        "http.probe_too_large"
    );
    // Without `answer`, the size does not matter.
    let script = Script::new(vec![ok(&over)]);
    assert_eq!(
        probe(
            &script,
            &json!({"url": URL, "budget_ms": 600, "insecure": true})
        ),
        Ok(Probed { output: None })
    );
}

#[test]
fn a_request_refuses_inputs_outside_their_one_shape() {
    let header = |name: &str, value: &str| json!({"url": URL, "budget_ms": 600, "headers": [{"name": name, "value": value}]});
    let nine: Vec<Value> = (0..9)
        .map(|n| json!({"name": format!("X-{n}"), "value": "v"}))
        .collect();
    let refused = [
        // Only an omitted `at` selects the Node; each member has its one shape.
        json!({"url": URL, "budget_ms": 600, "at": null}),
        json!({"url": URL, "budget_ms": 600, "at": [{"project": "default", "name": "copy-1"}]}),
        json!({"url": URL, "budget_ms": 600, "at": {"instance": ["default", "copy-1"]}}),
        json!({"url": URL, "budget_ms": 600, "headers": [["X-A", "v"]]}),
        json!({"url": URL, "budget_ms": 600, "headers": {"name": "X-A", "value": "v"}}),
        json!({"url": URL, "budget_ms": 600, "method": {"GET": null}}),
        json!({"url": URL, "budget_ms": 600, "answer": {"body": null}}),
        json!({"url": URL, "budget_ms": 600, "method": null}),
        json!({"url": URL, "budget_ms": 600, "method": "POST", "body": null}),
        json!({"url": URL, "budget_ms": 600, "prefix": null}),
        json!({"url": URL, "budget_ms": 600, "answer": null}),
        json!({"url": URL, "budget_ms": 600, "headers": null}),
        json!({"url": URL, "budget_ms": 600, "insecure": null}),
        json!({"url": URL, "budget_ms": 600, "insecure": "yes"}),
        json!({"url": URL, "budget_ms": 600, "ca": "/etc/ssl/certs/ca.pem", "insecure": true}),
        json!({"url": URL, "budget_ms": 600, "method": "PUT"}),
        json!({"url": URL, "budget_ms": 600, "method": "get"}),
        json!({"url": URL, "budget_ms": 600, "answer": "json"}),
        json!({"url": URL, "budget_ms": 600, "command": ["/bin/sh"]}),
        // Texts are not empty.
        json!({"url": URL, "budget_ms": 600, "prefix": ""}),
        json!({"url": URL, "budget_ms": 600, "insecure": true, "contains": [""]}),
        json!({"url": URL, "budget_ms": 600, "insecure": true, "lacks": [""]}),
        // The body.
        json!({"url": URL, "budget_ms": 600, "body": "x"}),
        json!({"url": URL, "budget_ms": 600, "method": "GET", "body": "x"}),
        json!({"url": URL, "budget_ms": 600, "method": "POST", "body": "a".repeat(1025)}),
        json!({"url": URL, "budget_ms": 600, "method": "POST", "body": "é".repeat(513)}),
        // Headers.
        json!({"url": URL, "budget_ms": 600, "headers": nine}),
        header("Content-Length", "1"),
        header("transfer-encoding", "chunked"),
        header("CONNECTION", "close"),
        header("Bad Name", "v"),
        header("Bad:Name", "v"),
        header("", "v"),
        header("@file", "v"),
        header("X-A", ""),
        header("X-A", " "),
        header("X-A", "\t"),
        header("X-A", " v"),
        header("X-A", "v "),
        header("X-A", "a\rb"),
        header("X-A", "a\nb"),
        header("X-A", "a\0b"),
        header("X-A", "a\u{1}b"),
        header("X-A", "a\u{7f}b"),
        header("X-A", "a\tb"),
        json!({"url": URL, "budget_ms": 600, "headers": [{"name": "X-A", "value": "v", "extra": 1}]}),
        // The instance.
        json!({"url": URL, "budget_ms": 600, "at": {"instance": {"project": "default", "name": "-bad"}}}),
        json!({"url": URL, "budget_ms": 600, "at": {"instance": {"project": "a/b", "name": "copy-1"}}}),
        json!({"url": URL, "budget_ms": 600, "at": {"instance": {"project": "a\0b", "name": "copy-1"}}}),
        json!({"url": URL, "budget_ms": 600, "at": {"instance": {"project": "default"}}}),
        json!({"url": URL, "budget_ms": 600, "at": {"instance": {"project": "default", "name": "copy-1", "pid": 1}}}),
        json!({"url": URL, "budget_ms": 600, "at": {"project": "default", "name": "copy-1"}}),
    ];
    for input in refused {
        let script = Script::new(vec![ok("ok")]).states(&[running(5)]);
        assert_eq!(
            probe(&script, &input).expect_err("refused").code,
            "host.input_invalid",
            "{input}"
        );
        assert_eq!(script.ran.borrow().len(), 0, "{input} ran a command");
    }
    // The bounds themselves are admitted: 1 KiB of body, 8 headers, any RFC 9110 token name, inner white space.
    let eight: Vec<Value> = (0..8)
        .map(|n| json!({"name": format!("X-{n}!#$%&'*+.^_`|~"), "value": "v w"}))
        .collect();
    let script = Script::new(vec![ok("ok")]);
    assert_eq!(
        probe(
            &script,
            &json!({"url": URL, "budget_ms": 600, "method": "POST", "body": "a".repeat(1024), "headers": eight})
        ),
        Ok(Probed { output: None })
    );
}

#[test]
fn a_body_past_max_filesize_ends_the_request_without_another_read() {
    // curl's exit 63, then a body that would meet the expectation: it is never read.
    for input in [
        json!({"url": URL, "budget_ms": 2000, "answer": "body"}),
        json!({"url": URL, "budget_ms": 2000, "prefix": "ok", "at": at()}),
    ] {
        let script = Script::new(vec![Ok((Some(63), Vec::new())), ok("ok")]).states(&[running(9)]);
        assert_eq!(
            probe(&script, &input).expect_err("too large").code,
            "http.probe_too_large",
            "{input}"
        );
        assert_eq!(script.curls().len(), 1, "{input}");
    }
    // In main's shape, exit 63 is an unsuccessful answer as on main, and the next read answers.
    let script = Script::new(vec![
        Ok((Some(63), Vec::new())),
        Ok((Some(0), b"ok".to_vec())),
    ]);
    assert_eq!(
        probe(&script, &json!([URL, 2000, ["ok"]])),
        Ok(Probed { output: None })
    );
    assert_eq!(script.curls().len(), 2);
}

#[test]
fn a_request_accepts_a_head_and_an_expected_status_with_a_trusted_ca_and_a_resolved_address() {
    let order = json!({
        "url": URL,
        "budget_ms": 600,
        "method": "HEAD",
        "status": 403,
        "ca": "/etc/ssl/certs/ca.pem",
        "resolve": "10.0.0.2:443:192.0.2.10"
    });
    let script = Script::new(vec![answered(b"", "403")]);
    assert_eq!(probe(&script, &order), Ok(Probed { output: None }));
    let argv = script.curls()[0].clone();
    let holds = |flag: &str, value: &str| {
        argv.windows(2)
            .any(|pair| pair[0] == flag && pair[1] == value)
    };
    assert!(holds("--cacert", "/etc/ssl/certs/ca.pem"));
    assert!(holds("--resolve", "10.0.0.2:443:192.0.2.10"));
    assert!(argv.iter().any(|part| part == "--head"));
    assert!(!argv
        .iter()
        .any(|part| part == "--fail" || part == "--insecure"));
    // The same order keeps today's 2xx check when it names none of the new fields.
    let script = Script::new(vec![answered(b"ok", "200")]);
    assert_eq!(
        probe(
            &script,
            &json!({"url": URL, "budget_ms": 600, "prefix": "ok"})
        ),
        Ok(Probed { output: None })
    );
    assert!(script.curls()[0].iter().any(|part| part == "--fail"));
    // 404 is not the expected 403. A request without status still refuses a 403 through `--fail`.
    let script = Script::new(vec![answered(b"", "404")]);
    assert_eq!(
        probe(&script, &order).expect_err("wrong status").code,
        "http.probe_unmet"
    );
    let script = Script::new(vec![failed()]);
    assert_eq!(
        probe(
            &script,
            &json!({"url": URL, "budget_ms": 600, "prefix": "ok"})
        )
        .expect_err("2xx")
        .code,
        "http.probe_unmet"
    );
    // A bad address, a relative CA, `ca` with `insecure`, and an explicit null refuse before curl runs.
    for input in [
        json!({"url": URL, "budget_ms": 600, "resolve": "10.0.0.2:443:not-an-address"}),
        json!({"url": URL, "budget_ms": 600, "resolve": "10.0.0.2:443:[2001:db8::1::2]"}),
        json!({"url": URL, "budget_ms": 600, "ca": "ca.pem"}),
        json!({"url": URL, "budget_ms": 600, "ca": "/etc/ssl/certs/ca.pem", "insecure": true}),
        json!({"url": URL, "budget_ms": 600, "status": null}),
        json!({"url": URL, "budget_ms": 600, "method": "HEAD", "body": "x"}),
    ] {
        let script = Script::new(vec![ok("ok")]);
        assert_eq!(
            probe(&script, &input).expect_err("refused").code,
            "host.input_invalid",
            "{input}"
        );
        assert!(script.curls().is_empty(), "{input}");
    }
    // A bracketed IPv6 address is admitted, and the hostname check is not turned off.
    let script = Script::new(vec![answered(b"", "403")]);
    assert_eq!(
        probe(
            &script,
            &json!({"url": URL, "budget_ms": 600, "status": 403, "resolve": "10.0.0.2:443:[2001:db8::1]"})
        ),
        Ok(Probed { output: None })
    );
    assert!(!script.curls()[0].iter().any(|part| part == "--insecure"));
}

#[test]
fn a_head_drops_response_headers_before_the_body_checks() {
    let headers = b"HTTP/1.1 403 Forbidden\r\nX-Marker: needle\r\n\r\n";
    let head = json!({
        "url": URL,
        "budget_ms": 600,
        "method": "HEAD",
        "status": 403,
        "contains": ["needle"]
    });
    let script = Script::new(vec![answered(headers, "403")]);
    assert_eq!(
        probe(&script, &head).expect_err("header").code,
        "http.probe_unmet"
    );
    assert_ne!(script.curls(), Vec::<Vec<String>>::new());
    let script = Script::new(vec![answered(headers, "403")]);
    let probed = probe(
        &script,
        &json!({"url": URL, "budget_ms": 600, "method": "HEAD", "status": 403, "answer": "body"}),
    )
    .expect("empty body");
    let output: Value = serde_json::from_str(&probed.output.expect("output")).expect("JSON");
    assert_eq!(output, json!({"body": ""}));
    // The same bytes on a GET are the body: `contains` can match them, and `answer: "body"` returns them.
    let script = Script::new(vec![answered(headers, "200")]);
    assert_eq!(
        probe(
            &script,
            &json!({"url": URL, "budget_ms": 600, "contains": ["needle"]})
        ),
        Ok(Probed { output: None })
    );
    let script = Script::new(vec![answered(headers, "200")]);
    let probed = probe(
        &script,
        &json!({"url": URL, "budget_ms": 600, "answer": "body", "contains": ["needle"]}),
    )
    .expect("body");
    let output: Value = serde_json::from_str(&probed.output.expect("output")).expect("JSON");
    assert_eq!(
        output["body"].as_str().expect("text"),
        std::str::from_utf8(headers).expect("utf-8")
    );
}

#[test]
fn a_resolve_pin_runs_only_when_its_host_and_port_match_the_url() {
    let runs = |url: &str, pin: &str| {
        let script = Script::new(vec![ok("ok")]);
        assert_eq!(
            probe(
                &script,
                &json!({"url": url, "budget_ms": 600, "resolve": pin})
            ),
            Ok(Probed { output: None }),
            "{url} {pin}"
        );
        assert!(
            script.curls().iter().any(|argv| {
                argv.windows(2)
                    .any(|pair| pair[0] == "--resolve" && pair[1] == pin)
                    && argv.iter().any(|part| part == "--fail")
            }),
            "{url} {pin}"
        );
    };
    // The URL host `10.0.0.2` and https port 443. A different host or port never reaches curl.
    runs(URL, "10.0.0.2:443:192.0.2.10");
    runs("https://10.0.0.2:8443/health", "10.0.0.2:8443:192.0.2.10");
    runs("http://example.test/health", "example.test:80:192.0.2.10");
    runs("https://Example.Test/health", "example.test:443:192.0.2.10");
    // Curl stores `10.0.0.02` as `10.0.0.2` (octal) and `2130706433` as `127.0.0.1`. `08` is not octal, so it stays.
    runs("http://10.0.0.02/health", "10.0.0.2:80:192.0.2.10");
    runs("http://10.0.0.08/health", "10.0.0.08:80:192.0.2.10");
    runs("http://2130706433/health", "127.0.0.1:80:192.0.2.10");
    runs("http://127.1/health", "127.0.0.1:80:192.0.2.10");
    runs("http://0x7f.1/health", "127.0.0.1:80:192.0.2.10");
    runs("http://example.test:/health", "example.test:80:192.0.2.10");
    runs("http://ex%61mple.test/health", "example.test:80:192.0.2.10");
    runs(
        "http://user:pw@example.test/health",
        "example.test:80:192.0.2.10",
    );

    let refuses = |url: &str, pin: &str| {
        let script = Script::new(vec![ok("ok")]);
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
    refuses(URL, "10.0.0.2:80:192.0.2.10");
    refuses(URL, "10.0.0.2:8443:192.0.2.10");
    refuses("https://10.0.0.2:8443/health", "10.0.0.2:443:192.0.2.10");
    refuses(URL, "10.0.0.2:443:[2001:db8::1::2]");
    refuses(URL, "10.0.0.2:443:[2001:db8:::1]");
    refuses("http://10.0.0.02/health", "10.0.0.02:80:192.0.2.10");
    refuses("http://10.0.0.08/health", "10.0.0.8:80:192.0.2.10");
    refuses("http://2130706433/health", "2130706433:80:192.0.2.10");
    refuses(
        "http://ex%61mple.test/health",
        "ex%61mple.test:80:192.0.2.10",
    );
    refuses("https://[2001:db8::1]/health", "2001:db8::1:443:192.0.2.10");
}

#[test]
fn status_modes_match_only_completed_http_answers() {
    for (mode, code, accepted) in [
        ("any", "503", true),
        ("any", "000", false),
        ("any", "600", false),
        ("non5xx", "302", true),
        ("non5xx", "404", true),
        ("non5xx", "500", false),
        ("non5xx", "000", false),
    ] {
        let script = Script::new(vec![answered(b"", code)]);
        let order = json!({
            "url": URL, "budget_ms": 600, "method": "HEAD", "status": mode,
            "ca": "/etc/ssl/certs/ca.pem", "resolve": "10.0.0.2:443:192.0.2.10"
        });
        assert_eq!(probe(&script, &order).is_ok(), accepted, "{mode}: {code}");
        let argv = &script.curls()[0];
        for flag in ["--head", "--resolve", "--cacert"] {
            assert!(argv.iter().any(|arg| arg == flag));
        }
        assert!(argv.windows(2).any(|pair| pair == ["--output", "/dev/null"]));
        assert!(!argv.iter().any(|arg| matches!(arg.as_str(), "--fail" | "--location" | "--insecure")));
    }
    let script = Script::new(vec![failed()]);
    assert_eq!(
        probe(&script, &json!({"url": URL, "budget_ms": 600, "status": "any"}))
            .expect_err("transport failure").code,
        "http.probe_unmet"
    );
    let script = Script::new(vec![]);
    for status in [json!("2xx"), json!("403"), json!({"any": {}})] {
        assert_eq!(
            probe(&script, &json!({"url": URL, "budget_ms": 600, "status": status}))
                .expect_err("invalid mode").code,
            "host.input_invalid"
        );
    }
    assert_eq!(script.curls(), Vec::<Vec<String>>::new());
}

#[test]
fn rejects_a_missing_namespace_pin_before_curl() {
    let system = Script::new(vec![ok("unexpected")]);
    let input = json!({
        "url": "http://169.254.254.1:8319/v1/responses",
        "status": 401, "method": "POST", "budget_ms": 100,
        "namespace": {"path": "/run/witness/slot/net", "owner": "a".repeat(64), "device": 4, "inode": 10}
    });
    let error = probe(&system, &input).unwrap_err();
    assert_eq!(error.code, "netns.conflict");
    assert!(system.ran.borrow().is_empty());

    let mut both = input;
    both["at"] = json!({"instance": {"project": "default", "name": "guest"}});
    assert_eq!(
        probe(&system, &both).unwrap_err().code,
        "host.input_invalid"
    );
    assert!(system.ran.borrow().is_empty());
}
