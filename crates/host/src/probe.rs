//! `http.probe`: one HTTP answer, read again within a bounded wait until its final status meets a typed expectation. The
//! URL, the budget, the headers, the trusted CA and the `--resolve` pin come from input. The body is never read: curl
//! writes it to `/dev/null` and answers only the final status, with a fixed `--write-out`.

use std::net::{Ipv4Addr, Ipv6Addr};
use std::time::{Duration, Instant};

use crate::{invalid, strings, Failure, System};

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

/// An HTTP probe performed from the Node.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProbeRequest {
    /// An HTTP or HTTPS URL.
    pub url: String,
    /// Maximum time to wait for a matching response, in milliseconds.
    pub budget_ms: u64,
    /// Extra headers sent with the request.
    pub headers: Vec<ProbeHeader>,
    /// The final HTTP status that counts as a match.
    pub status: ProbeStatus,
    /// Optional PEM file containing trusted CAs. Hostname verification remains enabled.
    pub ca: Option<String>,
    /// Optional `host:port:address` pin for the URL's host and port.
    pub resolve: Option<String>,
}

/// Which final HTTP status matches the probe.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
#[non_exhaustive]
pub enum ProbeStatus {
    /// Any 2xx status.
    #[default]
    Success,
    /// One exact status code.
    Exact(u16),
    /// Any HTTP status from 100 to 599.
    Any,
}

/// One additional request header.
#[derive(Debug, Clone, PartialEq, Eq)]
#[cfg_attr(test, derive(serde::Deserialize), serde(deny_unknown_fields))]
pub struct ProbeHeader {
    /// HTTP header name.
    pub name: String,
    /// HTTP header value.
    pub value: String,
}

/// A response whose final status matched the request.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ProbeResponse {
    /// Final HTTP status code.
    pub status: u16,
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
fn header(header: &ProbeHeader) -> bool {
    token(&header.name)
        && !CURL_OWNS.contains(&header.name.to_ascii_lowercase().as_str())
        && !header.value.is_empty()
        && header.value.trim() == header.value
        && !header.value.bytes().any(|byte| byte < 0x20 || byte == 0x7f)
}

impl ProbeRequest {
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
            && match self.status {
                ProbeStatus::Exact(code) => (100..=599).contains(&code),
                _ => true,
            }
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
        if self.status == ProbeStatus::Success {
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
pub fn probe(system: &impl System, request: &ProbeRequest) -> Result<ProbeResponse, Failure> {
    probe_status(system, request)
}

/// Reads the URL as [`probe`] does and returns the matched final HTTP status code (100..=599).
///
/// # Errors
///
/// Same as [`probe`].
pub fn probe_status(
    system: &impl System,
    request: &ProbeRequest,
) -> Result<ProbeResponse, Failure> {
    if !request.valid() {
        return Err(invalid("probe"));
    }
    let deadline = system.now() + Duration::from_millis(request.budget_ms);
    loop {
        let last = match read(system, request, deadline) {
            Ok(status) => return Ok(ProbeResponse { status }),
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

/// Makes one HTTP request within the budget and checks its status.
///
/// # Errors
///
/// Returns `host.input_invalid` for invalid input and `http.probe_unmet` if the request fails or its status differs.
pub fn probe_once(system: &impl System, request: &ProbeRequest) -> Result<ProbeResponse, Failure> {
    if !request.valid() {
        return Err(invalid("probe"));
    }
    let deadline = system.now() + Duration::from_millis(request.budget_ms);
    read(system, request, deadline).map(|status| ProbeResponse { status })
}

/// One read: the HTTP status code of an answer that met the expectation, or the miss.
fn read(system: &impl System, request: &ProbeRequest, deadline: Instant) -> Result<u16, Failure> {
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
            ProbeStatus::Exact(expected) => format!("the final status is not {expected}"),
            ProbeStatus::Any => "the final status is not an HTTP status".to_owned(),
            ProbeStatus::Success => "the final status is not 2xx".to_owned(),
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
fn final_status(request: &ProbeRequest, status: &[u8]) -> Option<u16> {
    if !status.iter().all(u8::is_ascii_digit) {
        return None;
    }
    let code: u16 = std::str::from_utf8(status).ok()?.parse().ok()?;
    let matched = match request.status {
        ProbeStatus::Exact(expected) => code == expected,
        ProbeStatus::Any => (100..=599).contains(&code),
        ProbeStatus::Success => (200..=299).contains(&code),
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
