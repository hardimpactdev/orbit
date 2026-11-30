//! `http.probe`: one HTTP answer, read again within a bounded wait until it meets a typed expectation. Lifted from the
//! Caddy admin read-back of `route.withdraw_site`; the URL, the budget, the request and the expectation come from input.
//!
//! With `at`, the Node's own `curl` reads the answer inside the network namespace of one Incus instance on it, entered with
//! `nsenter --net=/proc/<pid>/ns/net`: nothing runs inside the instance. The pid is the instance's init, from the Incus API's
//! `/1.0/instances/<name>/state`, read again after each read that would answer: a pid that changed or ended between the two
//! reads may have named another process's namespace, so that answer is a miss.

use std::time::Duration;

use serde::Deserialize;
use serde_json::Value;

use crate::{invalid, parse, strings, Failure, System};

/// The wait between two reads.
const INTERVAL: Duration = Duration::from_millis(250);
/// The shortest time a read gets, also when less of the budget is left.
const FLOOR: Duration = Duration::from_millis(500);
/// The longest budget an order may ask for.
const MAX_BUDGET_MS: u64 = 60_000;
/// The largest `body` a `POST` sends.
const MAX_BODY: usize = 4096;
/// The most `headers` an order names.
const MAX_HEADERS: usize = 8;
/// The largest answer `answer: "body"` returns.
const MAX_ANSWER: usize = 32 * 1024;
/// The headers curl owns: an order that sets one could frame a request curl does not send.
const CURL_OWNS: [&str; 3] = ["content-length", "transfer-encoding", "connection"];
const CURL: &str = "/usr/bin/curl";
const NSENTER: &str = "/usr/bin/nsenter";
const INCUS: &str = "/usr/bin/incus";
/// The time limit of one Incus state read.
const STATE_SECONDS: u32 = 10;

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Input {
    /// An `http://` or `https://` URL.
    url: String,
    budget_ms: u64,
    /// Text the body must contain, each.
    #[serde(default)]
    contains: Vec<String>,
    /// Text the body must not contain, any.
    #[serde(default)]
    lacks: Vec<String>,
    /// Text the body must start with.
    prefix: Option<String>,
    /// The Incus instance whose network namespace the read runs in.
    at: Option<At>,
    method: Option<Method>,
    /// What a `POST` sends, on curl's standard input.
    body: Option<String>,
    #[serde(default)]
    headers: Vec<Header>,
    /// Whether curl skips the server certificate's check (`--insecure`).
    #[serde(default)]
    insecure: bool,
    /// `body`: the answer that meets the expectation returns `{"body"}`.
    answer: Option<Answer>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
enum Method {
    #[serde(rename = "GET")]
    Get,
    #[serde(rename = "POST")]
    Post,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
enum Answer {
    Body,
}

/// `{"name", "value"}`: one request header, sent as data.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Header {
    name: String,
    value: String,
}

/// `{"instance": {"project", "name"}}`.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct At {
    instance: Instance,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Instance {
    project: String,
    name: String,
}

/// What a probe answers: nothing, or with `answer: "body"` the body of the answer that met the expectation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Probed {
    /// The body, at most 32 KiB.
    pub body: Option<String>,
}

/// An RFC 9110 token: one or more `tchar`.
fn token(name: &str) -> bool {
    !name.is_empty()
        && name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"!#$%&'*+-.^_`|~".contains(&byte))
}

/// Whether a header is data curl sends as given: a token name curl does not own, and a value with no CR, LF or NUL. An empty
/// value is refused: curl reads `Name:` as the removal of its own header.
fn header(header: &Header) -> bool {
    token(&header.name)
        && !CURL_OWNS.contains(&header.name.to_ascii_lowercase().as_str())
        && !header.value.is_empty()
        && !header.value.contains(['\r', '\n', '\0'])
}

impl Input {
    fn valid(&self) -> bool {
        let scheme = self.url.starts_with("http://") || self.url.starts_with("https://");
        let post = self.method == Some(Method::Post);
        scheme
            && !self
                .url
                .chars()
                .any(|c| c.is_whitespace() || c.is_control())
            && self.budget_ms != 0
            && self.budget_ms <= MAX_BUDGET_MS
            && !self
                .contains
                .iter()
                .chain(&self.lacks)
                .chain(&self.prefix)
                .any(String::is_empty)
            && self.at.as_ref().is_none_or(|at| {
                crate::at::instance_name(&at.instance.name)
                    && crate::at::project_name(&at.instance.project)
                    && !at.instance.project.contains('\0')
            })
            && self
                .body
                .as_ref()
                .is_none_or(|body| post && body.len() <= MAX_BODY)
            && self.headers.len() <= MAX_HEADERS
            && self.headers.iter().all(header)
    }

    fn met(&self, body: &str) -> bool {
        self.contains.iter().all(|text| body.contains(text))
            && !self.lacks.iter().any(|text| body.contains(text))
            && self
                .prefix
                .as_ref()
                .is_none_or(|prefix| body.starts_with(prefix.as_str()))
    }

    /// curl's command line: the fixed flags, then the request's own. Without an option it is the probe's line before them.
    fn argv(&self, pid: Option<u32>, seconds: &str) -> Vec<String> {
        let mut argv = Vec::new();
        if let Some(pid) = pid {
            argv.extend([
                NSENTER.to_owned(),
                format!("--net=/proc/{pid}/ns/net"),
                "--".to_owned(),
            ]);
        }
        argv.extend(strings(&[
            CURL,
            "--globoff",
            "--silent",
            "--show-error",
            "--fail",
        ]));
        if pid.is_some() {
            argv.extend(strings(&["--noproxy", "*"]));
        }
        if self.insecure {
            argv.push("--insecure".to_owned());
        }
        for header in &self.headers {
            argv.extend([
                "--header".to_owned(),
                format!("{}: {}", header.name, header.value),
            ]);
        }
        if self.method == Some(Method::Post) {
            // `@-`: the body is read from standard input, never from the command line, which any process can read.
            argv.extend(strings(&["--data-binary", "@-"]));
        }
        argv.extend(strings(&["--max-time", seconds, "--", &self.url]));
        argv
    }
}

/// The pid of the instance's init when it runs, from the Incus API's state of that one instance; `None` when it does not run
/// or Incus does not answer.
fn init_pid(system: &impl System, at: &At) -> Option<u32> {
    let url = format!(
        "/1.0/instances/{}/state?project={}",
        at.instance.name,
        query_value(&at.instance.project)
    );
    let state: Value = serde_json::from_str(
        &system
            .run(STATE_SECONDS, &strings(&[INCUS, "query", "--", &url]))
            .ok()?,
    )
    .ok()?;
    if state.get("status").and_then(Value::as_str) != Some("Running") {
        return None;
    }
    state
        .get("pid")
        .and_then(Value::as_u64)
        .and_then(|pid| u32::try_from(pid).ok())
        .filter(|pid| *pid > 1)
}

/// A query value, percent-encoded but for the unreserved characters.
fn query_value(value: &str) -> String {
    value.bytes().fold(String::new(), |mut out, byte| {
        if byte.is_ascii_alphanumeric() || b"-._~".contains(&byte) {
            out.push(char::from(byte));
        } else {
            let _ = std::fmt::Write::write_fmt(&mut out, format_args!("%{byte:02X}"));
        }
        out
    })
}

/// Reads the URL until a successful answer meets the expectation, or the budget ends. Reads only: it answers `0`, or with
/// `answer: "body"` the body as `{"body"}`.
///
/// # Errors
///
/// `host.input_invalid` for an input outside the admitted shape, `http.probe_unmet` when no answer within the budget met the
/// expectation, and `http.probe_too_large` when the answer that met it is above 32 KiB for `answer: "body"`.
pub fn probe(system: &impl System, input: &Value) -> Result<Probed, Failure> {
    let input: Input = parse(input)?;
    if !input.valid() {
        return Err(invalid("probe"));
    }
    let unmet = |detail: &str| Failure::new("http.probe_unmet", detail.to_owned());
    let deadline = system.now() + Duration::from_millis(input.budget_ms);
    loop {
        let limit = deadline.saturating_duration_since(system.now()).max(FLOOR);
        let seconds = format!("{:.3}", limit.as_secs_f64());
        let outer = u32::try_from(limit.as_secs())
            .unwrap_or(u32::MAX)
            .saturating_add(2);
        let pid = input.at.as_ref().map(|at| init_pid(system, at));
        let last = if pid == Some(None) {
            unmet("the instance does not run")
        } else {
            let argv = input.argv(pid.flatten(), &seconds);
            let read = match (input.method, &input.body) {
                (Some(Method::Post), body) => {
                    system.run_input(outer, &argv, body.as_deref().unwrap_or_default().as_bytes())
                }
                _ => system.run(outer, &argv),
            };
            match read {
                // An answer that arrives after the budget meets nothing: the wait is bounded by the budget, not by curl's last read.
                Ok(_) if system.now() > deadline => unmet("the answer came after the budget"),
                Ok(body) if input.met(&body) => {
                    match input.at.as_ref().map(|at| init_pid(system, at)) {
                        Some(after) if after != pid.flatten() => {
                            unmet("the instance's process changed during the read")
                        }
                        _ if input.answer.is_none() => return Ok(Probed { body: None }),
                        _ if body.len() > MAX_ANSWER => {
                            return Err(Failure::new(
                                "http.probe_too_large",
                                format!("{} bytes", body.len()),
                            ))
                        }
                        _ => return Ok(Probed { body: Some(body) }),
                    }
                }
                Ok(_) => unmet("the answer does not meet the expectation"),
                Err(_) => unmet("no successful answer"),
            }
        };
        let left = deadline.saturating_duration_since(system.now());
        if left.is_zero() {
            return Err(last);
        }
        system.sleep(INTERVAL.min(left));
        if system.now() >= deadline {
            return Err(last);
        }
    }
}

impl Probed {
    /// The receipt's output for `answer: "body"`, `None` without it.
    #[must_use]
    pub fn output(self) -> Option<String> {
        self.body
            .map(|body| serde_json::json!({"body": body}).to_string())
    }
}
