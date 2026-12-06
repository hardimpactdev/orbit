//! `http.probe`: one HTTP answer, read again within a bounded wait until it meets a typed expectation. Lifted from the
//! Caddy admin read-back of `route.withdraw_site`; the URL, the budget, the request and the expectation come from input.
//!
//! An order in main's shape (a positional array, or an object with only `url`, `budget_ms`, `contains` and `lacks`) runs
//! main's command line and wait, byte for byte. An object with any other option is a request: curl's final status must be
//! 2xx, or match the exact status or status mode named in the order. The state reads and curl share one deadline.
//!
//! With `at`, the Node's own `curl` reads the answer inside the network namespace of one Incus instance on it, entered with
//! `nsenter --net=/proc/<pid>/ns/net`: nothing runs inside the instance. The pid is the instance's init, from the Incus API's
//! `/1.0/instances/<name>/state`, read again after each read that would answer: a pid that changed or ended between the two
//! reads may have named another process's namespace, so that answer is a miss.

use std::net::{Ipv4Addr, Ipv6Addr};
use std::os::fd::AsRawFd as _;
use std::time::{Duration, Instant};

use serde::Deserialize;
use serde_json::Value;

use crate::{invalid, parse, strings, Failure, System};

/// The wait between two reads.
const INTERVAL: Duration = Duration::from_millis(250);
/// The shortest time a read of main's shape gets, also when less of the budget is left.
const FLOOR: Duration = Duration::from_millis(500);
/// The longest budget an order may ask for.
const MAX_BUDGET_MS: u64 = 60_000;
/// The largest `body` a `POST` sends, in raw bytes.
pub const MAX_BODY: usize = 1024;
/// The most `headers` an order names.
const MAX_HEADERS: usize = 8;
/// The headers curl owns: an order that sets one could frame a request curl does not send.
const CURL_OWNS: [&str; 3] = ["content-length", "transfer-encoding", "connection"];
/// The keys of main's shape.
const MAIN_KEYS: [&str; 4] = ["url", "budget_ms", "contains", "lacks"];
/// The members that are text when present: `null` or any other type refuses.
const TEXTS: [&str; 4] = ["method", "body", "prefix", "answer"];
const CURL: &str = "/usr/bin/curl";
/// curl's first arguments on every probe: `-q` first, so no `.curlrc` is read, and only `http` and `https`, also on a
/// redirect. curl runs with a clean environment, so no `HOME`, `CURL_HOME` or proxy variable reaches it.
pub(crate) const CURL_FIRST: [&str; 5] = [
    "-q",
    "--proto",
    "=http,https",
    "--proto-redir",
    "=http,https",
];
/// The largest body a request's curl reads: the most a body can be and still fit the output dispatch admits.
const MAX_FILESIZE: usize = orbit_executor_core::relay::MAX_OUTPUT_BYTES;
const NSENTER: &str = "/usr/bin/nsenter";
const INCUS: &str = "/usr/bin/incus";
/// The longest time one Incus state read gets, within what is left of the budget.
const STATE_SECONDS: u64 = 10;
/// curl writes the final status after the body: always three digits.
const STATUS: &str = "%{http_code}";

/// Main's shape, decoded as main decodes it: an object or a positional array `[url, budget_ms, contains?, lacks?]`.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Main {
    /// An `http://` or `https://` URL.
    url: String,
    budget_ms: u64,
    /// Text the body must contain, each.
    #[serde(default)]
    contains: Vec<String>,
    /// Text the body must not contain, any.
    #[serde(default)]
    lacks: Vec<String>,
}

/// A request: main's fields and at least one option.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Request {
    url: String,
    budget_ms: u64,
    #[serde(default)]
    contains: Vec<String>,
    #[serde(default)]
    lacks: Vec<String>,
    /// Text the body must start with.
    prefix: Option<String>,
    /// The Incus instance whose network namespace the read runs in.
    at: Option<At>,
    /// A named private network namespace pinned to its admitted owner and identity.
    namespace: Option<crate::netns::NamespacePin>,
    /// Run a plain loopback GET with the guest's own curl through Incus.
    #[serde(default)]
    guest_exec: bool,
    /// Run a public loopback GET as this numeric guest account.
    account: Option<GuestAccount>,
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
    /// The final status the answer must have. Omitted, curl `--fail` requires a 2xx.
    status: Option<ExpectedStatus>,
    /// A PEM file of CAs curl trusts for this read. Hostname checking stays on.
    ca: Option<String>,
    /// `host:port:address` for curl `--resolve`. The host and port are the URL's destination.
    /// The TLS host check stays on.
    resolve: Option<String>,
}

#[derive(Debug, Clone, Copy, Deserialize)]
#[serde(untagged)]
enum ExpectedStatus {
    Exact(u16),
    Mode(StatusMode),
}

#[derive(Debug, Clone, Copy, Deserialize)]
#[serde(rename_all = "snake_case")]
enum StatusMode {
    Any,
    Non5xx,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct GuestAccount {
    uid: u32,
    gid: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
enum Method {
    #[serde(rename = "GET")]
    Get,
    #[serde(rename = "POST")]
    Post,
    #[serde(rename = "HEAD")]
    Head,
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

/// What a probe answers: nothing, or with `answer: "body"` the receipt's output `{"body"}`, already encoded.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Probed {
    /// `{"body": "…"}`, which fits one relay reply.
    pub output: Option<String>,
}

/// The receipt's output `{"body"}` for a body's raw bytes.
///
/// # Errors
///
/// `http.probe_body_invalid` when the bytes are not UTF-8, which is never converted lossily, and `http.probe_too_large` when
/// the output, encoded as the reply carries it, does not fit the bytes dispatch admits
/// ([`orbit_executor_core::relay::output_fits`]).
pub fn body_output(bytes: Vec<u8>) -> Result<String, Failure> {
    let size = bytes.len();
    let body = String::from_utf8(bytes).map_err(|_| {
        Failure::new(
            "http.probe_body_invalid",
            format!("{size} bytes that are not UTF-8"),
        )
    })?;
    let output = serde_json::json!({ "body": body }).to_string();
    if orbit_executor_core::relay::output_fits(&output) {
        Ok(output)
    } else {
        Err(Failure::new(
            "http.probe_too_large",
            format!("{size} bytes"),
        ))
    }
}

/// An RFC 9110 token: one or more `tchar`.
fn token(name: &str) -> bool {
    !name.is_empty()
        && name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"!#$%&'*+-.^_`|~".contains(&byte))
}

/// Whether a header is data curl sends as given: a token name curl does not own, and a value that is not empty, has no
/// leading or trailing white space and no ASCII control byte (0x00 to 0x1F, tab included) or DEL. curl reads an empty value
/// as the removal of its own header.
fn header(header: &Header) -> bool {
    token(&header.name)
        && !CURL_OWNS.contains(&header.name.to_ascii_lowercase().as_str())
        && !header.value.is_empty()
        && header.value.trim() == header.value
        && !header.value.bytes().any(|byte| byte < 0x20 || byte == 0x7f)
}

/// Whether the URL, budget and expectation texts are admitted, in both shapes.
fn admitted(url: &str, budget_ms: u64, texts: &[&String]) -> bool {
    (url.starts_with("http://") || url.starts_with("https://"))
        && !url.chars().any(|c| c.is_whitespace() || c.is_control())
        && budget_ms != 0
        && budget_ms <= MAX_BUDGET_MS
        && !texts.iter().any(|text| text.is_empty())
}

/// Whether the request's members have their one shape: only an omitted `at` selects the Node, each text member is a string,
/// and each header is an object. serde's derive also fills a struct from a positional array, reads `null` as an omitted
/// option, and an enum from a one-key object.
fn shaped(input: &Value) -> bool {
    crate::at::objects(input, &[&["at"], &["at", "instance"], &["namespace"], &["account"]])
        && TEXTS
            .iter()
            .all(|key| input.get(key).is_none_or(Value::is_string))
        && ["ca", "resolve"]
            .iter()
            .all(|key| input.get(*key).is_none_or(Value::is_string))
        && input
            .get("status")
            .is_none_or(|status| status.is_u64() || status.is_string())
        && input.get("headers").is_none_or(|headers| {
            headers
                .as_array()
                .is_some_and(|list| list.iter().all(Value::is_object))
        })
}

/// Whether `needle` is in `bytes`.
fn holds(bytes: &[u8], needle: &str) -> bool {
    bytes
        .windows(needle.len())
        .any(|window| window == needle.as_bytes())
}

impl Request {
    fn valid(&self) -> bool {
        let texts: Vec<&String> = self
            .contains
            .iter()
            .chain(&self.lacks)
            .chain(&self.prefix)
            .collect();
        admitted(&self.url, self.budget_ms, &texts)
            && self
                .namespace
                .as_ref()
                .is_none_or(|pin| self.at.is_none() && pin.valid())
            && self.at.as_ref().is_none_or(|at| {
                crate::at::instance_name(&at.instance.name)
                    && crate::at::project_name(&at.instance.project)
                    && !at.instance.project.contains('\0')
            })
            && (!self.guest_exec || self.guest_get())
            && self.account.as_ref().is_none_or(|_| {
                self.at.is_some() && !self.guest_exec
                    && self.method.is_none_or(|method| method == Method::Get)
                    && self.headers.is_empty()
                    && self.ca.is_none()
                    && self.resolve.is_none()
                    && !self.insecure
                    && self.url.strip_prefix("http://127.0.0.1:").is_some_and(|rest| {
                        rest.split_once('/').is_some_and(|(port, _)| {
                            port.bytes().all(|byte| byte.is_ascii_digit())
                                && port.parse::<u16>().is_ok_and(|port| port > 0)
                        })
                    })
            })
            && self
                .body
                .as_ref()
                .is_none_or(|body| self.method == Some(Method::Post) && body.len() <= MAX_BODY)
            && self.headers.len() <= MAX_HEADERS
            && self.headers.iter().all(header)
            && self
                .status
                .is_none_or(|status| match status {
                    ExpectedStatus::Exact(code) => (100..=599).contains(&code),
                    ExpectedStatus::Mode(_) => true,
                })
            && self.ca.as_ref().is_none_or(|path| {
                // `--cacert` with `--insecure` does not trust that CA: curl skips certificate and hostname checks.
                !self.insecure && crate::absolute(path) && crate::bounded(path)
            })
            && self
                .resolve
                .as_ref()
                .is_none_or(|spec| resolve_matches(&self.url, spec))
    }

    fn guest_get(&self) -> bool {
        self.at.is_some()
            && matches!(self.method, None | Some(Method::Get))
            && self.body.is_none()
            && self.headers.is_empty()
            && self.ca.is_none()
            && self.resolve.is_none()
            && !self.insecure
            && self
                .url
                .strip_prefix("http://127.0.0.1:")
                .and_then(|path| path.split_once('/'))
                .is_some_and(|(port, _)| port.parse::<u16>().is_ok_and(|port| port != 0))
    }

    fn met(&self, body: &[u8]) -> bool {
        self.contains.iter().all(|text| holds(body, text))
            && !self.lacks.iter().any(|text| holds(body, text))
            && self
                .prefix
                .as_ref()
                .is_none_or(|prefix| body.starts_with(prefix.as_bytes()))
    }

    /// curl's command line: the fixed flags, then the request's own.
    fn argv(&self, pid: Option<u32>, seconds: &str, limit: u32) -> Vec<String> {
        let mut argv = Vec::new();
        if let Some(at) = self.at.as_ref().filter(|_| self.guest_exec) {
            argv.extend(strings(&[
                INCUS,
                "--project",
                &at.instance.project,
                "exec",
                "--disable-stdin",
                &at.instance.name,
                "--",
                "/usr/bin/env",
                "-i",
                CURL,
            ]));
        } else if let Some(pid) = pid.filter(|_| self.account.is_none()) {
            argv.extend([
                NSENTER.to_owned(),
                format!("--net=/proc/{pid}/ns/net"),
                "--".to_owned(),
            ]);
        }
        if !self.guest_exec {
            argv.push(CURL.to_owned());
        }
        argv.extend(strings(&CURL_FIRST));
        argv.extend(strings(&["--globoff", "--silent", "--show-error"]));
        if self.status.is_none() {
            argv.push("--fail".to_owned());
        }
        argv.extend(strings(&["--max-redirs", "0"]));
        if matches!(self.status, Some(ExpectedStatus::Mode(_)))
            && self.answer.is_none()
            && self.prefix.is_none()
            && self.contains.is_empty()
            && self.lacks.is_empty()
        {
            argv.extend(strings(&["--output", "/dev/null"]));
        } else {
            argv.extend(strings(&["--max-filesize", &MAX_FILESIZE.to_string()]));
        }
        argv.extend(strings(&["--write-out", STATUS]));
        if pid.is_some() {
            argv.extend(strings(&["--noproxy", "*"]));
        }
        if self.insecure {
            argv.push("--insecure".to_owned());
        }
        if let Some(ca) = &self.ca {
            argv.extend(["--cacert".to_owned(), ca.clone()]);
        }
        if let Some(resolve) = &self.resolve {
            argv.extend(["--resolve".to_owned(), resolve.clone()]);
        }
        if self.method == Some(Method::Head) {
            argv.push("--head".to_owned());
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
        if let Some((at, account)) = self.at.as_ref().zip(self.account.as_ref()) {
            return crate::at::At::named(&at.instance.project, &at.instance.name)
                .exec_account(Duration::from_secs(u64::from(limit)), account.uid, account.gid, &argv);
        }
        argv
    }
}

/// The pid of the instance's init when it runs, from the Incus API's state of that one instance, read within what is left
/// of the budget; `None` when it does not run, Incus does not answer, or its answer holds no pid above 1.
fn init_pid(system: &impl System, at: &At, deadline: Instant) -> Option<u32> {
    let left = deadline.saturating_duration_since(system.now());
    if left.is_zero() {
        return None;
    }
    let seconds = u32::try_from(left.as_secs().saturating_add(1).min(STATE_SECONDS)).unwrap_or(1);
    let url = format!(
        "/1.0/instances/{}/state?project={}",
        at.instance.name,
        query_value(&at.instance.project)
    );
    let state: Value = serde_json::from_str(
        &system
            .run(seconds, &strings(&[INCUS, "query", "--", &url]))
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

/// Reads the URL until a successful answer meets the expectation, or the budget ends. Reads only: it answers no output, or
/// with `answer: "body"` the body as `{"body"}`.
///
/// # Errors
///
/// `host.input_invalid` for an input outside the admitted shape, `http.probe_unmet` when no answer within the budget met the
/// expectation, and for `answer: "body"` `http.probe_body_invalid` for a body that is not UTF-8 and `http.probe_too_large`
/// for one whose output does not fit one reply.
pub fn probe(system: &impl System, input: &Value) -> Result<Probed, Failure> {
    let main = input
        .as_object()
        .is_none_or(|members| members.keys().all(|key| MAIN_KEYS.contains(&key.as_str())));
    if main {
        return probe_main(system, input).map(|()| Probed { output: None });
    }
    if !shaped(input) {
        return Err(invalid("probe"));
    }
    let request: Request = parse(input)?;
    if !request.valid() {
        return Err(invalid("probe"));
    }
    probe_request(system, &request)
}

/// Main's probe: its decoding, its floor and its expectation on the lossy text. Its command line differs from main's only by
/// `-q` and the `--proto` flags, run in the clean environment of every probe.
fn probe_main(system: &impl System, input: &Value) -> Result<(), Failure> {
    let input: Main = parse(input)?;
    let texts: Vec<&String> = input.contains.iter().chain(&input.lacks).collect();
    if !admitted(&input.url, input.budget_ms, &texts) {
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
        let mut argv = strings(&[CURL]);
        argv.extend(strings(&CURL_FIRST));
        argv.extend(strings(&[
            "--globoff",
            "--silent",
            "--show-error",
            "--fail",
            "--max-time",
            &seconds,
            "--",
            &input.url,
        ]));
        // Main's reading of the answer: a success is exit 0, its body the lossy text. A native read is the same answer
        // without curl: a status below 400 is curl `--fail`'s exit 0, and no redirect is followed.
        let read = match system.http_get(&input.url, limit) {
            Some(Ok((status, out))) if status < 400 => Ok(String::from_utf8_lossy(&out).into_owned()),
            Some(_) => Err(()),
            None => match system.status_input(outer, &argv, None) {
                Ok((Some(0), out)) => Ok(String::from_utf8_lossy(&out).into_owned()),
                _ => Err(()),
            },
        };
        let last = match read {
            // An answer that arrives after the budget meets nothing: the wait is bounded by the budget, not by curl's last read.
            Ok(_) if system.now() > deadline => unmet("the answer came after the budget"),
            Ok(body)
                if input.contains.iter().all(|text| body.contains(text))
                    && !input.lacks.iter().any(|text| body.contains(text)) =>
            {
                return Ok(())
            }
            Ok(_) => unmet("the answer does not meet the expectation"),
            Err(()) => unmet("no successful answer"),
        };
        if wait(system, deadline) {
            return Err(last);
        }
    }
}

/// The largest body a native read keeps: what a curl read of main's shape would hand to the expectation at most.
const NATIVE_MAX_BODY: usize = 8 * 1024 * 1024;

/// One plain-HTTP `GET` within `limit`, through reqwest on a runtime of its own: no proxy, no redirect, no cookie and
/// no shell. Answers the final status and the body; a transport failure, a timeout or a body past
/// [`NATIVE_MAX_BODY`] is an error, as curl's non-zero exit is.
pub(crate) fn native_get(url: &str, limit: Duration) -> Result<(u16, Vec<u8>), String> {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_io()
        .enable_time()
        .build()
        .map_err(|error| error.to_string())?;
    runtime.block_on(async {
        let client = reqwest::Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .timeout(limit)
            .build()
            .map_err(|error| error.to_string())?;
        let mut response = client.get(url).send().await.map_err(|error| error.to_string())?;
        let status = response.status().as_u16();
        let mut body = Vec::new();
        while let Some(chunk) = response.chunk().await.map_err(|error| error.to_string())? {
            if body.len() + chunk.len() > NATIVE_MAX_BODY {
                return Err("the body is too large".to_owned());
            }
            body.extend_from_slice(&chunk);
        }
        Ok((status, body))
    })
}

/// Waits before the next read; `true` when the budget has ended.
fn wait(system: &impl System, deadline: Instant) -> bool {
    let left = deadline.saturating_duration_since(system.now());
    if left.is_zero() {
        return true;
    }
    system.sleep(INTERVAL.min(left));
    system.now() >= deadline
}

/// A request's probe: one deadline over every state read and every curl read, which gets only what is left of it.
fn probe_request(system: &impl System, request: &Request) -> Result<Probed, Failure> {
    let deadline = system.now() + Duration::from_millis(request.budget_ms);
    loop {
        let last = match read(system, request, deadline) {
            Ok(body) if request.answer.is_some() => {
                return body_output(body).map(|output| Probed {
                    output: Some(output),
                })
            }
            Ok(_) => return Ok(Probed { output: None }),
            // A body above the cap ends the probe: the same URL answers the same way again.
            Err(failure) if failure.code == "http.probe_too_large" => return Err(failure),
            Err(miss) => miss,
        };
        if wait(system, deadline) {
            return Err(last);
        }
    }
}

/// One read: the body of an answer that met the expectation, or the miss.
fn read(system: &impl System, request: &Request, deadline: Instant) -> Result<Vec<u8>, Failure> {
    let unmet = |detail: &str| Failure::new("http.probe_unmet", detail.to_owned());
    let pid = match &request.at {
        Some(at) => {
            Some(init_pid(system, at, deadline).ok_or_else(|| unmet("the instance does not run"))?)
        }
        None => None,
    };
    let namespace = request
        .namespace
        .as_ref()
        .map(|pin| pin.open(system))
        .transpose()?;
    let left = deadline.saturating_duration_since(system.now());
    if left.as_millis() == 0 {
        return Err(unmet("the budget ended before the read"));
    }
    let seconds = format!("{:.3}", left.as_secs_f64());
    let outer = u32::try_from(left.as_secs())
        .unwrap_or(u32::MAX)
        .saturating_add(2);
    let stdin = (request.method == Some(Method::Post))
        .then(|| request.body.as_deref().unwrap_or_default().as_bytes());
    let mut argv = request.argv(pid, &seconds, outer);
    if let Some(namespace) = &namespace {
        argv.splice(
            0..0,
            [
                NSENTER.to_owned(),
                format!(
                    "--net=/proc/{}/fd/{}",
                    std::process::id(),
                    namespace.as_raw_fd()
                ),
                "--".to_owned(),
            ],
        );
    }
    let (code, mut out) = system
        .status_input(outer, &argv, stdin)
        .map_err(|_| unmet("no successful answer"))?;
    // curl's exit 63: `--max-filesize` stopped the body, with or without a `Content-Length`.
    if code == Some(CURL_FILESIZE_EXCEEDED) {
        return Err(Failure::new(
            "http.probe_too_large",
            format!("the body passed {MAX_FILESIZE} bytes"),
        ));
    }
    if code != Some(0) || out.len() < STATUS_DIGITS {
        return Err(unmet("no successful answer"));
    }
    let status = out.split_off(out.len() - STATUS_DIGITS);
    // `--head` writes the response headers to stdout. They are not the body: drop them and keep the status.
    if request.method == Some(Method::Head) {
        out.clear();
    }
    if !final_status(request, &status) {
        return Err(unmet("the final status does not meet the expectation"));
    }
    if !request.met(&out) {
        return Err(unmet("the answer does not meet the expectation"));
    }
    if let Some(at) = &request.at {
        if init_pid(system, at, deadline) != pid {
            return Err(unmet("the instance's process changed during the read"));
        }
    }
    if let Some(pin) = &request.namespace {
        pin.still(system)?;
    }
    // An answer whose checks end after the budget meets nothing: the wait is bounded by the budget.
    if system.now() > deadline {
        return Err(unmet("the answer came after the budget"));
    }
    Ok(out)
}

#[cfg(test)]
mod guest_exec_tests {
    use serde_json::{json, Value};

    use super::Request;

    #[test]
    fn guest_exec_probes_the_named_guests_loopback_get_without_a_shell() {
        let admitted = json!({
            "url": "http://127.0.0.1:3773/.well-known/t3/environment",
            "budget_ms": 1500,
            "at": {"instance": {"project": "p1", "name": "guest"}},
            "guest_exec": true,
            "answer": "body",
        });
        let request: Request = serde_json::from_value(admitted.clone()).unwrap();
        assert!(request.valid());
        let argv = request.argv(Some(42), "1.5", 2);
        assert_eq!(
            &argv[..10],
            [
                "/usr/bin/incus",
                "--project",
                "p1",
                "exec",
                "--disable-stdin",
                "guest",
                "--",
                "/usr/bin/env",
                "-i",
                "/usr/bin/curl"
            ]
        );
        assert!(argv.windows(2).any(|pair| pair == ["--noproxy", "*"]));
        assert_eq!(
            argv.last(),
            Some(&admitted["url"].as_str().unwrap().to_owned())
        );
        for (field, invalid) in [
            ("url", json!("http://10.44.0.2:3773/")),
            ("url", json!("http://127.0.0.1:0/")),
            ("method", json!("POST")),
            (
                "headers",
                json!([{"name":"Authorization","value":"placeholder"}]),
            ),
            ("at", Value::Null),
        ] {
            let mut input = admitted.clone();
            input[field] = invalid;
            let request: Request = serde_json::from_value(input).unwrap();
            assert!(!request.valid(), "{field}");
        }
    }
}

/// Match the final HTTP status emitted by curl. A transport failure's 000 never matches.
fn final_status(request: &Request, status: &[u8]) -> bool {
    if status.len() != STATUS_DIGITS || !status.iter().all(u8::is_ascii_digit) {
        return false;
    }
    let (low, high): (&[u8], &[u8]) = match request.status {
        Some(ExpectedStatus::Exact(expected)) => return status == expected.to_string().as_bytes(),
        Some(ExpectedStatus::Mode(StatusMode::Any)) => (b"100", b"599"),
        Some(ExpectedStatus::Mode(StatusMode::Non5xx)) => (b"100", b"499"),
        None => (b"200", b"299"),
    };
    (low..=high).contains(&status)
}

/// Whether `spec` is a `--resolve` pin curl will use for `url`.
///
/// Curl ignores an entry whose host or port is not the connection it opens, then connects to the URL's own
/// destination. The host is the one curl stores: a parsed IPv4 form is rewritten, a percent-encoded host is decoded,
/// and the two names are compared without ASCII case. The port is the URL's port, or 80 for `http` and 443 for
/// `https`. The address is one `Ipv4Addr`, or one `Ipv6Addr` inside brackets.
fn resolve_matches(url: &str, spec: &str) -> bool {
    let Some((host, port)) = resolve_pin(spec) else {
        return false;
    };
    let Some(destination) = url_endpoint(url) else {
        return false;
    };
    port == destination.port && host.eq_ignore_ascii_case(&destination.host)
}

/// `host:port:address` once the address parses and the host is a name curl can look up.
fn resolve_pin(spec: &str) -> Option<(String, u16)> {
    let (host, rest) = spec.split_once(':')?;
    let (port, address) = rest.split_once(':')?;
    if !host_name(host) || !ip_address(address) {
        return None;
    }
    let port = port.parse::<u16>().ok().filter(|port| *port > 0)?;
    Some((host.to_owned(), port))
}

/// An IPv4 address, or an IPv6 address in one pair of brackets. Malformed bracketed text fails here.
fn ip_address(address: &str) -> bool {
    match address
        .strip_prefix('[')
        .and_then(|body| body.strip_suffix(']'))
    {
        Some(inner) => inner.parse::<Ipv6Addr>().is_ok(),
        None => address.parse::<Ipv4Addr>().is_ok(),
    }
}

/// The host and port curl connects to.
struct Endpoint {
    host: String,
    port: u16,
}

/// The destination curl opens for `url`, in the form its `--resolve` table uses.
fn url_endpoint(url: &str) -> Option<Endpoint> {
    let (default_port, rest) = if let Some(rest) = url.strip_prefix("https://") {
        (443, rest)
    } else {
        (80, url.strip_prefix("http://")?)
    };
    let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
    if authority.is_empty() {
        return None;
    }
    // Curl takes the host after the first `@`.
    let hostport = authority
        .split_once('@')
        .map_or(authority, |(_, host)| host);
    if hostport.is_empty() {
        return None;
    }
    let (host, port) = split_host_port(hostport, default_port)?;
    Some(Endpoint {
        host: curl_host(&host)?,
        port,
    })
}

/// The host text and the port that follows it. An empty port uses `default_port`, as curl does.
fn split_host_port(hostport: &str, default_port: u16) -> Option<(String, u16)> {
    if let Some(body) = hostport.strip_prefix('[') {
        let (host, after) = body.split_once(']')?;
        let port = if after.is_empty() {
            default_port
        } else {
            decimal_port(after.strip_prefix(':')?)?
        };
        return Some((host.to_owned(), port));
    }
    match hostport.split_once(':') {
        Some((host, "")) => Some((host.to_owned(), default_port)),
        Some((host, port)) => Some((host.to_owned(), decimal_port(port)?)),
        None => Some((hostport.to_owned(), default_port)),
    }
}

/// A decimal port, the whole string, from 0 to 65535. Leading zeros are decimal, as curl parses them.
fn decimal_port(text: &str) -> Option<u16> {
    if text.is_empty() || !text.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    u16::try_from(text.parse::<u32>().ok()?).ok()
}

/// The host curl stores. `None` when curl would reject the URL, so a pin cannot be shown to match.
fn curl_host(host: &str) -> Option<String> {
    if let Some(address) = ipv4_form(host) {
        return Some(address);
    }
    let decoded = if host.contains('%') {
        percent_decode(host)?
    } else {
        host.to_owned()
    };
    hostname_ok(&decoded).then_some(decoded)
}

/// Curl's IPv4 rewrite. `Some` is the dotted address it stores. `None` means it keeps the host text.
///
/// The parts are `strtoul` base 0: a leading `0` is octal and a leading `0x` is hex. An octet such as `08` stops the
/// octal parse, so curl does not rewrite that host.
fn ipv4_form(host: &str) -> Option<String> {
    let bytes = host.as_bytes();
    if bytes.first().is_none_or(|byte| *byte == b'[') {
        return None;
    }
    let mut parts = [0u32; 4];
    let mut count = 0usize;
    let mut index = 0usize;
    loop {
        let (value, len) = curl_u32(&bytes[index..])?;
        parts[count] = value;
        index += len;
        if index == bytes.len() {
            break;
        }
        if bytes.get(index).copied() != Some(b'.') || count == 3 {
            return None;
        }
        count += 1;
        index += 1;
    }
    let octets = match count {
        0 => [
            parts[0] >> 24,
            (parts[0] >> 16) & 0xff,
            (parts[0] >> 8) & 0xff,
            parts[0] & 0xff,
        ],
        1 if parts[0] <= 0xff && parts[1] <= 0x00ff_ffff => [
            parts[0],
            (parts[1] >> 16) & 0xff,
            (parts[1] >> 8) & 0xff,
            parts[1] & 0xff,
        ],
        2 if parts[0] <= 0xff && parts[1] <= 0xff && parts[2] <= 0xffff => {
            [parts[0], parts[1], (parts[2] >> 8) & 0xff, parts[2] & 0xff]
        }
        3 if parts.iter().all(|part| *part <= 0xff) => parts,
        _ => return None,
    };
    Some(format!(
        "{}.{}.{}.{}",
        octets[0], octets[1], octets[2], octets[3]
    ))
}

/// One `strtoul(..., 0)` component that fits in `u32`. `None` when curl treats the host as a name instead.
fn curl_u32(bytes: &[u8]) -> Option<(u32, usize)> {
    let (value, len) = curl_u64(bytes)?;
    Some((u32::try_from(value).ok()?, len))
}

/// `strtoul` base 0 over the leading number. A bare `0x` consumes only the `0`.
fn curl_u64(bytes: &[u8]) -> Option<(u64, usize)> {
    if bytes.first().is_none_or(|byte| !byte.is_ascii_digit()) {
        return None;
    }
    if bytes.len() >= 2 && bytes[0] == b'0' && (bytes[1] == b'x' || bytes[1] == b'X') {
        let hex_len = bytes[2..]
            .iter()
            .take_while(|byte| byte.is_ascii_hexdigit())
            .count();
        if hex_len == 0 {
            return Some((0, 1));
        }
        let text = std::str::from_utf8(&bytes[2..2 + hex_len]).ok()?;
        return Some((u64::from_str_radix(text, 16).ok()?, 2 + hex_len));
    }
    if bytes[0] == b'0' {
        let oct_len = bytes
            .iter()
            .take_while(|byte| (b'0'..=b'7').contains(byte))
            .count();
        let text = std::str::from_utf8(&bytes[..oct_len]).ok()?;
        return Some((u64::from_str_radix(text, 8).ok()?, oct_len));
    }
    let dec_len = bytes
        .iter()
        .take_while(|byte| byte.is_ascii_digit())
        .count();
    let text = std::str::from_utf8(&bytes[..dec_len]).ok()?;
    Some((text.parse().ok()?, dec_len))
}

/// Curl's host check after percent-decoding: no empty name and none of the characters it rejects.
fn hostname_ok(name: &str) -> bool {
    !name.is_empty() && !name.bytes().any(forbidden_in_host)
}

/// The characters `hostname_check` rejects, including `:`.
fn forbidden_in_host(byte: u8) -> bool {
    matches!(
        byte,
        b' ' | b'\t'
            | b'\n'
            | b'\r'
            | b'/'
            | b':'
            | b'#'
            | b'?'
            | b'!'
            | b'@'
            | b'{'
            | b'}'
            | b'['
            | b']'
            | b'\\'
            | b'$'
            | b'\''
            | b'"'
            | b'^'
            | b'`'
            | b'*'
            | b'<'
            | b'>'
            | b'='
            | b';'
            | b','
            | b'+'
            | b'&'
            | b'('
            | b')'
            | b'%'
    )
}

/// Curl's URL decode of a host, rejecting a decoded control byte.
fn percent_decode(host: &str) -> Option<String> {
    let bytes = host.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'%'
            && index + 2 < bytes.len()
            && bytes[index + 1].is_ascii_hexdigit()
            && bytes[index + 2].is_ascii_hexdigit()
        {
            let value = (hex_digit(bytes[index + 1]) << 4) | hex_digit(bytes[index + 2]);
            if value < 0x20 {
                return None;
            }
            out.push(value);
            index += 3;
        } else {
            out.push(bytes[index]);
            index += 1;
        }
    }
    String::from_utf8(out).ok()
}

/// One hex digit. The caller has already checked `is_ascii_hexdigit`.
fn hex_digit(byte: u8) -> u8 {
    match byte {
        b'0'..=b'9' => byte - b'0',
        b'a'..=b'f' => byte - b'a' + 10,
        b'A'..=b'F' => byte - b'A' + 10,
        _ => 0,
    }
}

/// A DNS host name: labels of letters, digits and hyphens.
fn host_name(name: &str) -> bool {
    (1..=253).contains(&name.len())
        && name.split('.').all(|label| {
            (1..=63).contains(&label.len())
                && !label.starts_with('-')
                && !label.ends_with('-')
                && label
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
        })
}

/// curl's exit code when `--max-filesize` stops a transfer.
const CURL_FILESIZE_EXCEEDED: i32 = 63;

/// The digits `--write-out %{http_code}` appends.
const STATUS_DIGITS: usize = 3;

#[cfg(test)]
mod guest_account_tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn guest_account_reads_loopback_as_the_admitted_numeric_identity() {
        let request = json!({
            "at":{"instance":{"project":"copies","name":"instance-9"}},
            "account":{"uid":2750,"gid":2750},
            "url":"http://127.0.0.1:3773/.well-known/t3/environment",
            "budget_ms":3000,"answer":"body"
        });
        let decode = |row: &Value| serde_json::from_value::<Request>(row.clone()).unwrap();
        let admitted = decode(&request);
        assert!(admitted.valid());
        let argv = admitted.argv(Some(42), "2.900", 4);
        assert_eq!(argv[0], INCUS);
        assert!(argv.windows(4).any(|fields| fields == ["--user", "2750", "--group", "2750"]));
        assert!(argv.windows(2).any(|fields| fields == ["--noproxy", "*"]));
        assert!(argv.iter().all(|arg| arg != NSENTER));

        for url in [
            "http://127.0.0.1:3773@example.test/",
            "http://127.0.0.1:0/",
            "https://127.0.0.1:3773/",
        ] {
            let mut refused = request.clone();
            refused["url"] = json!(url);
            assert!(!decode(&refused).valid());
        }
    }
}
