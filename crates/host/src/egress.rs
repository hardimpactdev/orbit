//! The node's egress proxy: the plain HTTP relay in the executor's own `HTTPS_PROXY`. Every download from the node takes
//! it, though each one runs with a cleared environment: Git through `https_proxy`, curl through its `proxy` setting.

/// The node's egress proxy, when the executor's `HTTPS_PROXY` names a plain relay ([`plain_proxy`]).
#[must_use]
pub fn egress_proxy() -> Option<String> {
    std::env::var("HTTPS_PROXY")
        .ok()
        .filter(|proxy| plain_proxy(proxy))
}

/// Whether `value` is a plain HTTP relay, `http://<host>:<port>` with an optional final `/`: no credentials, path or query,
/// so it can go in a child's environment or a curl config without carrying a secret or another setting.
#[must_use]
pub fn plain_proxy(value: &str) -> bool {
    let Some((host, port)) = value
        .strip_prefix("http://")
        .map(|authority| authority.strip_suffix('/').unwrap_or(authority))
        .and_then(|authority| authority.rsplit_once(':'))
    else {
        return false;
    };
    !host.is_empty()
        && host.len() <= 253
        && host
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'-'))
        && !port.is_empty()
        && port.bytes().all(|byte| byte.is_ascii_digit())
        && port.parse::<u16>().is_ok_and(|port| port > 0)
}

/// The curl config line that sends a download through `proxy`, or nothing without one.
#[must_use]
pub fn curl_proxy(proxy: Option<&str>) -> String {
    proxy.map_or_else(String::new, |proxy| format!("proxy = \"{proxy}\"\n"))
}

#[cfg(test)]
mod tests {
    use super::{curl_proxy, plain_proxy};

    #[test]
    fn a_proxy_is_a_plain_relay_without_credentials_or_url_overrides() {
        assert!(plain_proxy("http://10.253.4.1:3128"));
        assert!(plain_proxy("http://relay.internal:3128/"));
        for url in [
            "",
            "https://10.253.4.1:3128",
            "http://user:secret@10.253.4.1:3128",
            "http://10.253.4.1",
            "http://10.253.4.1:0",
            "http://10.253.4.1:3128/path",
            "http://10.253.4.1:3128?x=1",
            "http://10.253.4.1:99999",
            "http://a b:3128",
            "http://secret@relay:3128",
            "http://relay:65536",
            "http://relay/path:3128",
        ] {
            assert!(!plain_proxy(url), "{url}");
        }
    }

    #[test]
    fn curl_takes_the_proxy_in_its_config() {
        assert_eq!(
            curl_proxy(Some("http://10.232.2.1:3128")),
            "proxy = \"http://10.232.2.1:3128\"\n"
        );
        assert_eq!(curl_proxy(None), "");
    }
}
