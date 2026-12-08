//! One Route's site as the Gateway sends it, and the upstream address (`dial`) Caddy proxies to.

use serde::{Deserialize, Serialize};

/// One Route on this node. The Gateway checked it; [`Site::check`] still refuses anything the node cannot serve.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Site {
    pub id: i64,
    pub domain: String,
    pub publication: Publication,
    /// A proxy to this URL (`http://` or `https://`, a host and an optional port). Exactly one of `upstream` and
    /// `release` is set.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub upstream: Option<String>,
    /// The production Instance whose live release serves the site.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub release: Option<u64>,
    /// The Instance an app Route serves, also for a development Instance.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub instance_id: Option<u64>,
    /// The wake handler of a development Instance's Route.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub wake: Option<Wake>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Publication {
    /// A certificate from the node's own authority.
    Private,
    /// A certificate from a public ACME authority.
    Public,
}

/// While the Instance sleeps (its asleep marker exists), a visit first goes to the Gateway's activation endpoint.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Wake {
    pub instance_id: u64,
    /// The Gateway's origin, such as `http://10.0.0.1:8080`.
    pub activation_origin: String,
    /// The `Host` the Gateway expects, when it is not the origin's.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub activation_host: Option<String>,
}

/// Where Caddy sends a request: `host:port`, or `unix/<path>` for a Unix socket, with TLS to the upstream or not.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Dial {
    pub address: String,
    #[serde(default)]
    pub tls: bool,
}

impl Dial {
    /// A plain HTTP upstream at `host:port`.
    pub fn http(address: impl Into<String>) -> Self {
        Self {
            address: address.into(),
            tls: false,
        }
    }

    /// A plain HTTP upstream on a Unix socket.
    #[cfg_attr(
        not(test),
        expect(
            dead_code,
            reason = "the wake.sock upstream (Wave 4C) swaps sleeping Instances to it"
        )
    )]
    pub fn unix(path: &str) -> Self {
        Self::http(format!("unix/{path}"))
    }

    /// The dial of an `http://` or `https://` URL with no path: its host and port, 80 or 443 by default.
    pub fn from_url(url: &str) -> Result<Self, String> {
        let (tls, rest) = match (url.strip_prefix("http://"), url.strip_prefix("https://")) {
            (Some(rest), _) => (false, rest),
            (_, Some(rest)) => (true, rest),
            _ => return Err(format!("{url:?} is not an http or https URL")),
        };
        let (host, port) = match rest.strip_prefix('[') {
            Some(v6) => {
                let (addr, after) = v6
                    .split_once(']')
                    .ok_or_else(|| format!("{url:?} has an open IPv6 bracket"))?;
                let port = match after {
                    "" => None,
                    a => Some(
                        a.strip_prefix(':')
                            .ok_or_else(|| format!("{url:?} has a path"))?,
                    ),
                };
                if addr.is_empty() || !addr.bytes().all(|b| b.is_ascii_hexdigit() || b == b':') {
                    return Err(format!("{url:?} has an invalid IPv6 address"));
                }
                (format!("[{addr}]"), port)
            }
            None => {
                let (host, port) = match rest.split_once(':') {
                    Some((h, p)) => (h, Some(p)),
                    None => (rest, None),
                };
                let ok = !host.is_empty()
                    && host.len() <= 253
                    && host
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b == b'.' || b == b'-');
                if !ok {
                    return Err(format!("{url:?} has an invalid host"));
                }
                (host.to_owned(), port)
            }
        };
        let port = match port {
            None => {
                if tls {
                    443
                } else {
                    80
                }
            }
            Some(p) => p
                .parse::<u16>()
                .ok()
                .filter(|p| *p > 0)
                .ok_or_else(|| format!("{url:?} has an invalid port"))?,
        };
        Ok(Self {
            address: format!("{host}:{port}"),
            tls,
        })
    }
}

/// A lowercase DNS name of two or more labels, optionally a one-label wildcard (`*.old.test`), as Orbit's `DOMAIN`.
pub fn valid_domain(domain: &str) -> bool {
    let name = domain.strip_prefix("*.").unwrap_or(domain);
    let labels: Vec<&str> = name.split('.').collect();
    domain.len() <= 253
        && labels.len() >= 2
        && labels.iter().all(|l| {
            !l.is_empty()
                && l.len() <= 63
                && !l.starts_with('-')
                && !l.ends_with('-')
                && l.bytes()
                    .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
        })
}

impl Site {
    /// The Instance whose state (a sleeping swap, a live release) may change this site's upstream.
    pub fn instance(&self) -> Option<u64> {
        self.release
            .or(self.instance_id)
            .or(self.wake.as_ref().map(|w| w.instance_id))
    }

    /// Refuses a site the node cannot serve as sent.
    pub fn check(&self) -> Result<(), String> {
        let domain = &self.domain;
        if !valid_domain(domain) {
            return Err(format!("site {domain:?} has an invalid domain"));
        }
        match (&self.upstream, self.release) {
            (Some(url), None) => {
                Dial::from_url(url).map_err(|e| format!("site {domain}: upstream {e}"))?;
            }
            (None, Some(id)) if id > 0 => {}
            _ => {
                return Err(format!(
                    "site {domain} needs either upstream or release, a positive Instance id"
                ));
            }
        }
        if let Some(wake) = &self.wake {
            if self.release.is_some() {
                return Err(format!(
                    "site {domain}: a production Route has no wake handler"
                ));
            }
            if wake.instance_id == 0 {
                return Err(format!(
                    "site {domain}: wake.instance_id must be a positive integer"
                ));
            }
            Dial::from_url(&wake.activation_origin)
                .map_err(|e| format!("site {domain}: wake.activation_origin {e}"))?;
            if let Some(host) = &wake.activation_host {
                let ok = !host.is_empty()
                    && host
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b".-:[]".contains(&b));
                if !ok {
                    return Err(format!(
                        "site {domain}: wake.activation_host must be a host name"
                    ));
                }
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn site(v: serde_json::Value) -> Result<Site, String> {
        let site: Site = serde_json::from_value(v).map_err(|e| e.to_string())?;
        site.check().map(|()| site)
    }

    #[test]
    fn urls_become_dials() {
        assert_eq!(
            Dial::from_url("http://10.0.3.7:8080").unwrap(),
            Dial::http("10.0.3.7:8080")
        );
        assert_eq!(
            Dial::from_url("https://api.example").unwrap(),
            Dial {
                address: "api.example:443".into(),
                tls: true
            }
        );
        assert_eq!(
            Dial::from_url("http://[fd00::1]").unwrap().address,
            "[fd00::1]:80"
        );
        assert_eq!(
            Dial::unix("/run/orbit/wake.sock").address,
            "unix//run/orbit/wake.sock"
        );
        for bad in [
            "ftp://x",
            "http://x/path",
            "http://x:0",
            "http://x:99999",
            "http://a b",
            "http://[zz]",
            "http://",
        ] {
            assert!(Dial::from_url(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn sites_are_checked() {
        let ok = site(
            json!({"id": 1, "domain": "a.orbit", "publication": "private",
            "upstream": "http://127.0.0.1:1", "some_later_field": true}),
        )
        .unwrap();
        assert_eq!(ok.publication, Publication::Private);
        let release =
            site(json!({"id": 9, "domain": "shop.orbit", "publication": "public", "release": 12}))
                .unwrap();
        assert_eq!(release.instance(), Some(12));
        for bad in [
            json!({"id": 1, "domain": "a.orbit", "publication": "open", "upstream": "http://x"}),
            json!({"id": 1, "domain": "A.orbit", "publication": "private", "upstream": "http://x"}),
            json!({"id": 1, "domain": "a.orbit", "publication": "private", "upstream": "http://x\nrespond 1"}),
            json!({"id": 9, "domain": "a.orbit", "publication": "private", "release": 0}),
            json!({"id": 9, "domain": "a.orbit", "publication": "private", "release": 3, "upstream": "http://x"}),
            json!({"id": 9, "domain": "a.orbit", "publication": "private"}),
            json!({"id": 9, "domain": "a.orbit", "publication": "private", "release": 3,
                "wake": {"instance_id": 3, "activation_origin": "http://x"}}),
            json!({"id": 1, "domain": "a.orbit", "publication": "private", "upstream": "http://x",
                "wake": {"instance_id": 0, "activation_origin": "http://x"}}),
            json!({"id": 1, "domain": "a.orbit", "publication": "private", "upstream": "http://x",
                "wake": {"instance_id": 7, "activation_origin": "ftp://x"}}),
            json!({"id": 1, "domain": "a.orbit", "publication": "private", "upstream": "http://x",
                "wake": {"instance_id": 7, "activation_origin": "http://x", "activation_host": "a/b"}}),
        ] {
            assert!(site(bad.clone()).is_err(), "{bad}");
        }
    }

    #[test]
    fn domains_follow_orbit_shapes() {
        for good in ["shop.test", "*.old.test", "a-1.b.test"] {
            assert!(valid_domain(good), "{good}");
        }
        for bad in [
            "test",
            "Shop.test",
            "*.test",
            "a..test",
            "-a.test",
            "a.test {",
            "a.*.test",
            "",
        ] {
            assert!(!valid_domain(bad), "{bad}");
        }
    }
}
