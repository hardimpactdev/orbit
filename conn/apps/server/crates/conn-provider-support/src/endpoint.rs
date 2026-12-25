//! Where a provider sends inference, for comparing endpoints.

/// An http(s) URL's scheme, host and origin (`URL` in the WHATWG sense, for what these reads
/// need). `None` for anything else.
pub fn http_origin(url: &str) -> Option<(String, String, String)> {
    let (scheme, rest) = url.trim().split_once("://")?;
    let scheme = scheme.to_ascii_lowercase();
    if scheme != "http" && scheme != "https" {
        return None;
    }
    let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
    let host_port = authority.rsplit_once('@').map_or(authority, |(_, h)| h);
    let (host, port) = if let Some(stripped) = host_port.strip_prefix('[') {
        let (host, after) = stripped.split_once(']')?;
        (
            format!("[{}]", host.to_ascii_lowercase()),
            after.strip_prefix(':').map(str::to_owned),
        )
    } else {
        match host_port.rsplit_once(':') {
            Some((h, p)) => (h.to_ascii_lowercase(), Some(p.to_owned())),
            None => (host_port.to_ascii_lowercase(), None),
        }
    };
    if host.is_empty() {
        return None;
    }
    let default_port = if scheme == "https" { "443" } else { "80" };
    let port = port.filter(|p| !p.is_empty());
    if let Some(p) = &port
        && (!p.bytes().all(|b| b.is_ascii_digit()) || p.parse::<u32>().map_or(true, |n| n > 65_535))
    {
        return None;
    }
    let port = port
        .map(|p| p.trim_start_matches('0').to_owned())
        .map(|p| if p.is_empty() { "0".into() } else { p });
    let origin = match port.filter(|p| p != default_port) {
        Some(port) => format!("{scheme}://{host}:{port}"),
        None => format!("{scheme}://{host}"),
    };
    Some((scheme, host, origin))
}

/// The origin of `url`, or `None` for anything but an http(s) URL.
#[must_use]
pub fn origin(url: &str) -> Option<String> {
    http_origin(url).map(|(_, _, origin)| origin)
}
