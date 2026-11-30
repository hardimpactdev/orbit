//! `http.probe` against a scripted system: curl's answers and the Incus states come from queues whose last entry repeats,
//! every command and its standard input are kept, and the clock moves only when the probe sleeps.

use std::cell::{Cell, RefCell};
use std::collections::VecDeque;
use std::path::Path;
use std::time::{Duration, Instant};

use serde_json::{json, Value};

use super::*;

/// One command line, with its standard input when it took one.
type Ran = (Vec<String>, Option<Vec<u8>>);

struct Script {
    root: tempfile::TempDir,
    curl: RefCell<VecDeque<Result<String, String>>>,
    states: RefCell<VecDeque<Result<String, String>>>,
    /// Every command, with its standard input when it took one.
    ran: RefCell<Vec<Ran>>,
    clock: Cell<Instant>,
}

impl Script {
    fn new(curl: &[Result<&str, &str>]) -> Self {
        let owned = |list: &[Result<&str, &str>]| {
            list.iter()
                .map(|reply| reply.map(str::to_owned).map_err(str::to_owned))
                .collect()
        };
        Self {
            root: tempfile::tempdir().expect("a scratch root"),
            curl: RefCell::new(owned(curl)),
            states: RefCell::default(),
            ran: RefCell::default(),
            clock: Cell::new(Instant::now()),
        }
    }

    fn states(self, states: &[Value]) -> Self {
        *self.states.borrow_mut() = states.iter().map(|state| Ok(state.to_string())).collect();
        self
    }

    fn next(queue: &RefCell<VecDeque<Result<String, String>>>) -> Result<String, String> {
        let mut queue = queue.borrow_mut();
        if queue.len() > 1 {
            queue.pop_front()
        } else {
            queue.front().cloned()
        }
        .unwrap_or_else(|| Err("nothing scripted".to_owned()))
    }

    /// The curl command lines, each without its `--max-time` value, which the clock sets.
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

    fn answer(&self, argv: &[String], stdin: Option<&[u8]>) -> Result<String, String> {
        self.ran
            .borrow_mut()
            .push((argv.to_vec(), stdin.map(<[u8]>::to_vec)));
        if argv[0] == "/usr/bin/incus" {
            Self::next(&self.states)
        } else {
            Self::next(&self.curl)
        }
    }
}

impl System for Script {
    fn root(&self) -> &Path {
        self.root.path()
    }

    fn run(&self, _seconds: u32, argv: &[String]) -> Result<String, String> {
        self.answer(argv, None)
    }

    fn run_input(&self, _seconds: u32, argv: &[String], stdin: &[u8]) -> Result<String, String> {
        self.answer(argv, Some(stdin))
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

/// The command line without `--max-time`'s value.
fn shape(argv: &[String]) -> Vec<String> {
    let mut argv = argv.to_vec();
    let at = argv
        .iter()
        .position(|part| part == "--max-time")
        .expect("--max-time");
    argv[at + 1] = "<seconds>".to_owned();
    argv
}

fn strings(parts: &[&str]) -> Vec<String> {
    parts.iter().map(|part| (*part).to_owned()).collect()
}

const URL: &str = "https://10.0.0.2/api/v1/doctor";
const CURL: [&str; 6] = [
    "/usr/bin/curl",
    "--globoff",
    "--silent",
    "--show-error",
    "--fail",
    "--max-time",
];

fn running(pid: u64) -> Value {
    json!({"status": "Running", "pid": pid})
}

fn at() -> Value {
    json!({"instance": {"project": "fleet:1", "name": "copy-1"}})
}

#[test]
fn without_an_option_the_probe_runs_the_command_line_it_ran_before() {
    let script = Script::new(&[Ok("ok")]);
    assert_eq!(
        probe(
            &script,
            &json!({"url": URL, "budget_ms": 600, "contains": ["ok"]})
        ),
        Ok(Probed { body: None })
    );
    let mut before = strings(&CURL);
    before.extend(strings(&["<seconds>", "--", URL]));
    assert_eq!(
        script
            .curls()
            .iter()
            .map(|argv| shape(argv))
            .collect::<Vec<_>>(),
        vec![before]
    );
    assert_eq!(script.inputs(), vec![None], "a GET takes no standard input");
    assert_eq!(script.state_reads(), Vec::<Vec<String>>::new());
    // `method: "GET"` and `insecure: false` are the defaults, and the command line is the same.
    let script = Script::new(&[Ok("ok")]);
    assert_eq!(
        probe(
            &script,
            &json!({"url": URL, "budget_ms": 600, "method": "GET", "insecure": false})
        ),
        Ok(Probed { body: None })
    );
    let mut before = strings(&CURL);
    before.extend(strings(&["<seconds>", "--", URL]));
    assert_eq!(shape(&script.curls()[0]), before);
}

#[test]
fn at_reads_in_the_instance_network_namespace_without_a_proxy() {
    let script = Script::new(&[Ok("ok")]).states(&[running(4242)]);
    assert_eq!(
        probe(&script, &json!({"url": URL, "budget_ms": 600, "at": at()})),
        Ok(Probed { body: None })
    );
    let expected = strings(&[
        "/usr/bin/nsenter",
        "--net=/proc/4242/ns/net",
        "--",
        "/usr/bin/curl",
        "--globoff",
        "--silent",
        "--show-error",
        "--fail",
        "--noproxy",
        "*",
        "--max-time",
        "<seconds>",
        "--",
        URL,
    ]);
    assert_eq!(shape(&script.curls()[0]), expected);
    // The state of that one instance is read before and again after the read; the project is one query value.
    let state = strings(&[
        "/usr/bin/incus",
        "query",
        "--",
        "/1.0/instances/copy-1/state?project=fleet%3A1",
    ]);
    assert_eq!(script.state_reads(), vec![state.clone(), state]);
}

#[test]
fn at_counts_a_read_whose_instance_process_changed_as_a_miss() {
    // The pid changes during the first read: its answer may be another process's namespace, so the next read, with the new
    // pid, answers.
    let script = Script::new(&[Ok("ok")]).states(&[running(100), running(200)]);
    assert_eq!(
        probe(
            &script,
            &json!({"url": URL, "budget_ms": 2000, "at": at(), "answer": "body"})
        ),
        Ok(Probed {
            body: Some("ok".to_owned())
        })
    );
    let nets: Vec<String> = script.curls().iter().map(|argv| argv[1].clone()).collect();
    assert_eq!(
        nets,
        vec!["--net=/proc/100/ns/net", "--net=/proc/200/ns/net"]
    );
    // A pid that never holds still meets nothing within the budget.
    let script = Script::new(&[Ok("ok")]).states(&[
        running(100),
        running(200),
        running(300),
        running(400),
        running(500),
        running(600),
    ]);
    script
        .states
        .borrow_mut()
        .extend((700..800).map(|pid| Ok(running(pid).to_string())));
    assert_eq!(
        probe(&script, &json!({"url": URL, "budget_ms": 600, "at": at()}))
            .expect_err("unstable")
            .code,
        "http.probe_unmet"
    );
}

#[test]
fn at_on_an_instance_that_does_not_run_runs_no_curl() {
    for state in [
        json!({"status": "Stopped", "pid": 0}),
        json!({"status": "Running", "pid": 0}),
        json!({"status": "Running"}),
        json!("no state"),
    ] {
        let script = Script::new(&[Ok("ok")]).states(&[state]);
        assert_eq!(
            probe(&script, &json!({"url": URL, "budget_ms": 600, "at": at()}))
                .expect_err("not running")
                .code,
            "http.probe_unmet"
        );
        assert_eq!(script.curls(), Vec::<Vec<String>>::new());
    }
    let script = Script::new(&[Ok("ok")]);
    *script.states.borrow_mut() = VecDeque::from([Err("Error: Instance not found".to_owned())]);
    assert_eq!(
        probe(&script, &json!({"url": URL, "budget_ms": 600, "at": at()}))
            .expect_err("missing")
            .code,
        "http.probe_unmet"
    );
    assert_eq!(script.curls(), Vec::<Vec<String>>::new());
    // The instance starts within the budget.
    let script =
        Script::new(&[Ok("ok")]).states(&[json!({"status": "Stopped", "pid": 0}), running(7)]);
    assert_eq!(
        probe(&script, &json!({"url": URL, "budget_ms": 2000, "at": at()})),
        Ok(Probed { body: None })
    );
}

#[test]
fn a_post_sends_its_body_and_headers_as_data() {
    let script = Script::new(&[Ok(r#"{"data":{"healthy":true}}"#)]);
    let input = json!({
        "url": URL, "budget_ms": 600, "method": "POST", "body": "{\"secret\":1}", "insecure": true,
        "headers": [{"name": "Host", "value": "gateway.test"}, {"name": "Content-Type", "value": "application/json"}],
        "prefix": r#"{"data":{"healthy":true"#,
    });
    assert_eq!(probe(&script, &input), Ok(Probed { body: None }));
    let argv = shape(&script.curls()[0]);
    let expected = strings(&[
        "/usr/bin/curl",
        "--globoff",
        "--silent",
        "--show-error",
        "--fail",
        "--insecure",
        "--header",
        "Host: gateway.test",
        "--header",
        "Content-Type: application/json",
        "--data-binary",
        "@-",
        "--max-time",
        "<seconds>",
        "--",
        URL,
    ]);
    assert_eq!(argv, expected);
    assert!(
        !argv.iter().any(|part| part.contains("secret")),
        "the body is never an argument"
    );
    assert_eq!(script.inputs(), vec![Some(b"{\"secret\":1}".to_vec())]);
    // A POST without a body sends an empty one.
    let script = Script::new(&[Ok("ok")]);
    assert_eq!(
        probe(
            &script,
            &json!({"url": URL, "budget_ms": 600, "method": "POST"})
        ),
        Ok(Probed { body: None })
    );
    assert_eq!(script.inputs(), vec![Some(Vec::new())]);
}

#[test]
fn prefix_is_the_start_of_the_body() {
    let script = Script::new(&[
        Ok(r#"{"data":{"healthy":false}}"#),
        Ok(r#"x{"data":{"healthy":true}}"#),
        Ok(r#"{"data":{"healthy":true}}"#),
    ]);
    let input = json!({"url": URL, "budget_ms": 2000, "prefix": r#"{"data":{"healthy":true"#, "answer": "body"});
    assert_eq!(
        probe(&script, &input),
        Ok(Probed {
            body: Some(r#"{"data":{"healthy":true}}"#.to_owned())
        })
    );
    assert_eq!(script.curls().len(), 3);
    let script = Script::new(&[Ok("no")]);
    assert_eq!(
        probe(
            &script,
            &json!({"url": URL, "budget_ms": 600, "prefix": "yes"})
        )
        .expect_err("unmet")
        .code,
        "http.probe_unmet"
    );
}

#[test]
fn answer_body_returns_the_first_answer_that_meets_the_expectation() {
    let script = Script::new(&[
        Err("curl: (22) The requested URL returned error: 503"),
        Ok(r#"{"data":[]}"#),
        Ok(r#"{"data":[{"name":"a"}]}"#),
    ]);
    let probed = probe(
        &script,
        &json!({"url": URL, "budget_ms": 2000, "contains": ["\"name\""], "answer": "body"}),
    )
    .expect("met");
    let output: Value = serde_json::from_str(&probed.output().expect("an output")).expect("JSON");
    assert_eq!(output, json!({"body": r#"{"data":[{"name":"a"}]}"#}));
    // Without `answer`, there is no output.
    assert_eq!(Probed { body: None }.output(), None);
}

#[test]
fn answer_body_refuses_a_body_above_32_kib() {
    let at_bound = "a".repeat(32 * 1024);
    let script = Script::new(&[Ok(&at_bound)]);
    assert_eq!(
        probe(
            &script,
            &json!({"url": URL, "budget_ms": 600, "answer": "body"})
        ),
        Ok(Probed {
            body: Some(at_bound)
        })
    );
    let above = "a".repeat(32 * 1024 + 1);
    let script = Script::new(&[Ok(&above)]);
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
    let script = Script::new(&[Ok(&above)]);
    assert_eq!(
        probe(&script, &json!({"url": URL, "budget_ms": 600})),
        Ok(Probed { body: None })
    );
}

#[test]
fn the_probe_refuses_inputs_outside_their_shape() {
    let header = |name: &str, value: &str| json!({"url": URL, "budget_ms": 600, "headers": [{"name": name, "value": value}]});
    let nine: Vec<Value> = (0..9)
        .map(|n| json!({"name": format!("X-{n}"), "value": "v"}))
        .collect();
    let refused = [
        json!({"url": URL, "budget_ms": 600, "prefix": ""}),
        json!({"url": URL, "budget_ms": 600, "method": "PUT"}),
        json!({"url": URL, "budget_ms": 600, "method": "get"}),
        json!({"url": URL, "budget_ms": 600, "body": "x"}),
        json!({"url": URL, "budget_ms": 600, "method": "GET", "body": "x"}),
        json!({"url": URL, "budget_ms": 600, "method": "POST", "body": "a".repeat(4097)}),
        json!({"url": URL, "budget_ms": 600, "headers": nine}),
        header("Content-Length", "1"),
        header("transfer-encoding", "chunked"),
        header("CONNECTION", "close"),
        header("Bad Name", "v"),
        header("Bad:Name", "v"),
        header("", "v"),
        header("@file", "v"),
        header("X-A", ""),
        header("X-A", "a\r\nX-B: b"),
        header("X-A", "a\nb"),
        header("X-A", "a\0b"),
        json!({"url": URL, "budget_ms": 600, "headers": [{"name": "X-A", "value": "v", "extra": 1}]}),
        json!({"url": URL, "budget_ms": 600, "insecure": "yes"}),
        json!({"url": URL, "budget_ms": 600, "answer": "json"}),
        json!({"url": URL, "budget_ms": 600, "at": {"instance": {"project": "default", "name": "-bad"}}}),
        json!({"url": URL, "budget_ms": 600, "at": {"instance": {"project": "a/b", "name": "copy-1"}}}),
        json!({"url": URL, "budget_ms": 600, "at": {"instance": {"project": "default"}}}),
        json!({"url": URL, "budget_ms": 600, "at": {"instance": {"project": "default", "name": "copy-1", "pid": 1}}}),
        json!({"url": URL, "budget_ms": 600, "at": {"project": "default", "name": "copy-1"}}),
        json!({"url": URL, "budget_ms": 600, "command": ["/bin/sh"]}),
    ];
    for input in refused {
        let script = Script::new(&[Ok("ok")]).states(&[running(5)]);
        assert_eq!(
            probe(&script, &input).expect_err("refused").code,
            "host.input_invalid",
            "{input}"
        );
        assert!(script.ran.borrow().is_empty(), "{input} ran a command");
    }
    // The bounds themselves are admitted: 4 KiB of body, 8 headers, any RFC 9110 token name.
    let eight: Vec<Value> = (0..8)
        .map(|n| json!({"name": format!("X-{n}!#$%&'*+.^_`|~"), "value": "v w"}))
        .collect();
    let script = Script::new(&[Ok("ok")]);
    assert_eq!(
        probe(
            &script,
            &json!({"url": URL, "budget_ms": 600, "method": "POST", "body": "a".repeat(4096), "headers": eight})
        ),
        Ok(Probed { body: None })
    );
}
