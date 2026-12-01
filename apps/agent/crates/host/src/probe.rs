//! `http.probe`: one HTTP answer, read again within a bounded wait until it meets a typed expectation. Lifted from the
//! Caddy admin read-back of `route.withdraw_site`; the URL, the budget, the request and the expectation come from input.
//!
//! An order in main's shape (a positional array, or an object with only `url`, `budget_ms`, `contains` and `lacks`) runs
//! main's command line and wait, byte for byte. An object with any other option is a request: curl's final status must be
//! 2xx, or the status the order names, read with a fixed `--write-out`, and the state reads and curl share one deadline.
//!
//! With `at`, the Node's own `curl` reads the answer inside the network namespace of one Incus instance on it, entered with
//! `nsenter --net=/proc/<pid>/ns/net`: nothing runs inside the instance. The pid is the instance's init, from the Incus API's
//! `/1.0/instances/<name>/state`, read again after each read that would answer: a pid that changed or ended between the two
//! reads may have named another process's namespace, so that answer is a miss.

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
    status: Option<u16>,
    /// A PEM file of CAs curl trusts for this read. Hostname checking stays on.
    ca: Option<String>,
    /// `host:port:address` for curl `--resolve`. The URL's host name is still checked.
    resolve: Option<String>,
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
    crate::at::objects(input, &[&["at"], &["at", "instance"]])
        && TEXTS
            .iter()
            .all(|key| input.get(key).is_none_or(Value::is_string))
        && ["ca", "resolve"]
            .iter()
            .all(|key| input.get(*key).is_none_or(Value::is_string))
        && input
            .get("status")
            .is_none_or(|status| status.as_u64().is_some())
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
            && self.at.as_ref().is_none_or(|at| {
                crate::at::instance_name(&at.instance.name)
                    && crate::at::project_name(&at.instance.project)
                    && !at.instance.project.contains('\0')
            })
            && self
                .body
                .as_ref()
                .is_none_or(|body| self.method == Some(Method::Post) && body.len() <= MAX_BODY)
            && self.headers.len() <= MAX_HEADERS
            && self.headers.iter().all(header)
            && self.status.is_none_or(|status| (100..=599).contains(&status))
            && self
                .ca
                .as_ref()
                .is_none_or(|path| crate::absolute(path) && crate::bounded(path))
            && self.resolve.as_ref().is_none_or(|spec| resolve_spec(spec))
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
    fn argv(&self, pid: Option<u32>, seconds: &str) -> Vec<String> {
        let mut argv = Vec::new();
        if let Some(pid) = pid {
            argv.extend([
                NSENTER.to_owned(),
                format!("--net=/proc/{pid}/ns/net"),
                "--".to_owned(),
            ]);
        }
        argv.push(CURL.to_owned());
        argv.extend(strings(&CURL_FIRST));
        argv.extend(strings(&[
            "--globoff",
            "--silent",
            "--show-error",
        ]));
        if self.status.is_none() {
            argv.push("--fail".to_owned());
        }
        argv.extend(strings(&[
            "--max-redirs",
            "0",
            "--max-filesize",
            &MAX_FILESIZE.to_string(),
            "--write-out",
            STATUS,
        ]));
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
        // Main's reading of the answer: a success is exit 0, its body the lossy text.
        let read = match system.status_input(outer, &argv, None) {
            Ok((Some(0), out)) => Ok(String::from_utf8_lossy(&out).into_owned()),
            _ => Err(()),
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
    let (code, mut out) = system
        .status_input(outer, &request.argv(pid, &seconds), stdin)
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
    if !final_status(request, &status) {
        let detail = match request.status {
            Some(expected) => format!("the final status is not {expected}"),
            None => "the final status is not 2xx".to_owned(),
        };
        return Err(unmet(&detail));
    }
    if !request.met(&out) {
        return Err(unmet("the answer does not meet the expectation"));
    }
    if let Some(at) = &request.at {
        if init_pid(system, at, deadline) != pid {
            return Err(unmet("the instance's process changed during the read"));
        }
    }
    // An answer whose checks end after the budget meets nothing: the wait is bounded by the budget.
    if system.now() > deadline {
        return Err(unmet("the answer came after the budget"));
    }
    Ok(out)
}

/// The final status is the expected one, or a 2xx when the order names none.
fn final_status(request: &Request, status: &[u8]) -> bool {
    let digits = status.len() == STATUS_DIGITS && status.iter().all(u8::is_ascii_digit);
    match request.status {
        Some(expected) => digits && status == expected.to_string().as_bytes(),
        None => digits && status >= b"200" && status <= b"299",
    }
}

/// `host:port:address` for `--resolve`: a host name, a port, and an IPv4 address or a bracketed IPv6 address.
fn resolve_spec(spec: &str) -> bool {
    let Some((host, rest)) = spec.split_once(':') else {
        return false;
    };
    let Some((port, address)) = rest.split_once(':') else {
        return false;
    };
    host_name(host)
        && port.parse::<u16>().is_ok_and(|port| port > 0)
        && (ipv4(address) || bracketed_ipv6(address))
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

/// Four decimal octets, without a leading zero.
fn ipv4(text: &str) -> bool {
    let parts: Vec<&str> = text.split('.').collect();
    parts.len() == 4
        && parts.iter().all(|part| {
            (part.len() == 1 || !part.starts_with('0')) && part.parse::<u8>().is_ok()
        })
}

/// `[ipv6]`: hex digits and colons inside one pair of brackets.
fn bracketed_ipv6(text: &str) -> bool {
    let Some(inner) = text
        .strip_prefix('[')
        .and_then(|text| text.strip_suffix(']'))
    else {
        return false;
    };
    (2..=39).contains(&inner.len())
        && inner.contains(':')
        && !inner.contains(":::")
        && inner
            .bytes()
            .all(|byte| byte.is_ascii_hexdigit() || byte == b':')
}

/// curl's exit code when `--max-filesize` stops a transfer.
const CURL_FILESIZE_EXCEEDED: i32 = 63;

/// The digits `--write-out %{http_code}` appends.
const STATUS_DIGITS: usize = 3;
