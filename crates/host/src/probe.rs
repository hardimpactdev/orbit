//! `http.probe`: one HTTP answer, read again within a bounded wait until its final status meets a typed expectation. The
//! URL, the budget, the headers, the trusted CA and the `--resolve` pin come from input. The body is never read: curl
//! writes it to `/dev/null` and answers only the final status, with a fixed `--write-out`.

use std::net::{Ipv4Addr, Ipv6Addr};
use std::time::{Duration, Instant};

use serde::Deserialize;
use serde_json::Value;

use crate::{invalid, parse, strings, Failure, System};

/// The wait between two reads.
const INTERVAL: Duration = Duration::from_millis(250);
/// The longest budget an order may ask for.
const MAX_BUDGET_MS: u64 = 60_000;
/// The most `headers` an order names.
const MAX_HEADERS: usize = 8;
/// The headers curl owns: an order that sets one could frame a request curl does not send.
const CURL_OWNS: [&str; 3] = ["content-length", "transfer-encoding", "connection"];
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
/// curl writes the final status after the body: always three digits.
const STATUS: &str = "%{http_code}";
/// The digits `--write-out %{http_code}` appends.
const STATUS_DIGITS: usize = 3;

/// One probe order.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Request {
    /// An `http://` or `https://` URL.
    url: String,
    budget_ms: u64,
    #[serde(default)]
    headers: Vec<Header>,
    /// The final status the answer must have. Omitted, curl `--fail` requires a 2xx.
    status: Option<ExpectedStatus>,
    /// A PEM file of CAs curl trusts for this read. Hostname checking stays on.
    ca: Option<String>,
    /// `host:port:address` for curl `--resolve`. The host and port are the URL's destination. The TLS host check stays on.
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
}

/// `{"name", "value"}`: one request header, sent as data.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Header {
    name: String,
    value: String,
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

/// Whether the order's members have their one shape: an object, `ca` and `resolve` strings, `status` a number or a
/// string, and each header an object. serde's derive also fills a struct from a positional array and reads `null` as an
/// omitted option.
fn shaped(input: &Value) -> bool {
    input.is_object()
        && ["ca", "resolve"]
            .iter()
            .all(|key| input.get(*key).is_none_or(Value::is_string))
        && input
            .get("status")
            .is_none_or(|status| status.as_u64().is_some() || status.is_string())
        && input.get("headers").is_none_or(|headers| {
            headers
                .as_array()
                .is_some_and(|list| list.iter().all(Value::is_object))
        })
}

impl Request {
    fn valid(&self) -> bool {
        (self.url.starts_with("http://") || self.url.starts_with("https://"))
            && !self
                .url
                .chars()
                .any(|c| c.is_whitespace() || c.is_control())
            && self.budget_ms != 0
            && self.budget_ms <= MAX_BUDGET_MS
            && self.headers.len() <= MAX_HEADERS
            && self.headers.iter().all(header)
            && self.status.is_none_or(|status| match status {
                ExpectedStatus::Exact(code) => (100..=599).contains(&code),
                ExpectedStatus::Mode(_) => true,
            })
            && self
                .ca
                .as_ref()
                .is_none_or(|path| crate::absolute(path) && crate::bounded(path))
            && self
                .resolve
                .as_ref()
                .is_none_or(|spec| resolve_matches(&self.url, spec))
    }

    /// curl's command line: the fixed flags, then the request's own.
    fn argv(&self, seconds: &str) -> Vec<String> {
        let mut argv = strings(&[CURL]);
        argv.extend(strings(&CURL_FIRST));
        argv.extend(strings(&["--globoff", "--silent", "--show-error"]));
        if self.status.is_none() {
            argv.push("--fail".to_owned());
        }
        argv.extend(strings(&["--max-redirs", "0"]));
        // No check reads the body: discard it, so a page of any size answers with its status alone.
        argv.extend(strings(&["--output", "/dev/null"]));
        argv.extend(strings(&["--write-out", STATUS]));
        if let Some(ca) = &self.ca {
            argv.extend(["--cacert".to_owned(), ca.clone()]);
        }
        if let Some(resolve) = &self.resolve {
            argv.extend(["--resolve".to_owned(), resolve.clone()]);
        }
        for header in &self.headers {
            argv.extend([
                "--header".to_owned(),
                format!("{}: {}", header.name, header.value),
            ]);
        }
        argv.extend(strings(&["--max-time", seconds, "--", &self.url]));
        argv
    }
}

/// Reads the URL until a final status meets the expectation, or the budget ends. Reads only.
///
/// # Errors
///
/// `host.input_invalid` for an input outside the admitted shape, and `http.probe_unmet` when no answer within the budget met
/// the expectation.
pub fn probe(system: &impl System, input: &Value) -> Result<(), Failure> {
    probe_status(system, input).map(drop)
}

/// Reads the URL as [`probe`] does and returns the matched final HTTP status code (100..=599).
///
/// # Errors
///
/// Same as [`probe`].
pub fn probe_status(system: &impl System, input: &Value) -> Result<u16, Failure> {
    if !shaped(input) {
        return Err(invalid("probe"));
    }
    let request: Request = parse(input)?;
    if !request.valid() {
        return Err(invalid("probe"));
    }
    let deadline = system.now() + Duration::from_millis(request.budget_ms);
    loop {
        let last = match read(system, &request, deadline) {
            Ok(status) => return Ok(status),
            Err(miss) => miss,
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

/// One read: the HTTP status code of an answer that met the expectation, or the miss.
fn read(system: &impl System, request: &Request, deadline: Instant) -> Result<u16, Failure> {
    let unmet = |detail: &str| Failure::new("http.probe_unmet", detail.to_owned());
    let left = deadline.saturating_duration_since(system.now());
    if left.as_millis() == 0 {
        return Err(unmet("the budget ended before the read"));
    }
    let seconds = format!("{:.3}", left.as_secs_f64());
    let outer = u32::try_from(left.as_secs())
        .unwrap_or(u32::MAX)
        .saturating_add(2);
    let (code, out) = system
        .status_input(outer, &request.argv(&seconds), None)
        .map_err(|_| unmet("no successful answer"))?;
    if code != Some(0) || out.len() != STATUS_DIGITS {
        return Err(unmet("no successful answer"));
    }
    let Some(status) = final_status(request, &out) else {
        let detail = match request.status {
            Some(ExpectedStatus::Exact(expected)) => format!("the final status is not {expected}"),
            Some(ExpectedStatus::Mode(StatusMode::Any)) => {
                "the final status is not an HTTP status".to_owned()
            }
            None => "the final status is not 2xx".to_owned(),
        };
        return Err(unmet(&detail));
    };
    // An answer that arrives after the budget meets nothing: the wait is bounded by the budget.
    if system.now() > deadline {
        return Err(unmet("the answer came after the budget"));
    }
    Ok(status)
}

/// Match the final HTTP status emitted by curl. A transport failure's 000 never matches.
fn final_status(request: &Request, status: &[u8]) -> Option<u16> {
    if !status.iter().all(u8::is_ascii_digit) {
        return None;
    }
    let code: u16 = std::str::from_utf8(status).ok()?.parse().ok()?;
    let matched = match request.status {
        Some(ExpectedStatus::Exact(expected)) => code == expected,
        Some(ExpectedStatus::Mode(StatusMode::Any)) => (100..=599).contains(&code),
        None => (200..=299).contains(&code),
    };
    matched.then_some(code)
}

/// Whether `spec` is a `--resolve` pin curl uses for `url`: `host:port:address` whose host is the URL's DNS host name
/// (without ASCII case) and whose port is the URL's port, or 80 for `http` and 443 for `https`. The address is one
/// `Ipv4Addr`, or one `Ipv6Addr` inside brackets. A URL whose host is not a plain DNS name takes no pin.
fn resolve_matches(url: &str, spec: &str) -> bool {
    let Some((host, rest)) = spec.split_once(':') else {
        return false;
    };
    let Some((port, address)) = rest.split_once(':') else {
        return false;
    };
    let Some(port) = decimal_port(port).filter(|port| *port > 0) else {
        return false;
    };
    if !host_name(host) || !ip_address(address) {
        return false;
    }
    url_endpoint(url)
        .is_some_and(|(url_host, url_port)| url_port == port && url_host.eq_ignore_ascii_case(host))
}

/// An IPv4 address, or an IPv6 address in one pair of brackets.
fn ip_address(address: &str) -> bool {
    match address
        .strip_prefix('[')
        .and_then(|body| body.strip_suffix(']'))
    {
        Some(inner) => inner.parse::<Ipv6Addr>().is_ok(),
        None => address.parse::<Ipv4Addr>().is_ok(),
    }
}

/// The DNS host name and port of `url`, when its authority is `name` or `name:port` with no user part.
fn url_endpoint(url: &str) -> Option<(&str, u16)> {
    let (default_port, rest) = if let Some(rest) = url.strip_prefix("https://") {
        (443, rest)
    } else {
        (80, url.strip_prefix("http://")?)
    };
    let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
    let (host, port) = match authority.split_once(':') {
        Some((host, port)) => (host, decimal_port(port)?),
        None => (authority, default_port),
    };
    host_name(host).then_some((host, port))
}

/// A decimal port, the whole string, from 0 to 65535.
fn decimal_port(text: &str) -> Option<u16> {
    if text.is_empty() || !text.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    text.parse().ok()
}

/// A DNS host name: labels of letters, digits and hyphens, with at least one letter or hyphen so an IPv4 literal is no
/// name.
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
        && name
            .bytes()
            .any(|byte| !byte.is_ascii_digit() && byte != b'.')
}
