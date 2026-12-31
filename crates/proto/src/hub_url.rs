//! The Hub's HTTP origin, which a node needs to ask the Hub for a certificate ([`crate::node_key::Certify`]). The Hub has it
//! from its own settings and from nowhere else. A Linux node gets it at its bootstrap, and an installed one in an order
//! ([`PARAM`]) once its agent takes it ([`crate::HUB_URL_CAPABILITY`]).

use std::net::{Ipv4Addr, Ipv6Addr};

/// The member of `node.converge` and `role.add` params that carries the origin.
pub const PARAM: &str = "hub_url";

/// The variable that holds the origin, in the Hub's environment and in the agent's environment file.
pub const VAR: &str = "ORBIT_HUB_URL";

/// A text that is no origin. It never says which: the text may hold credentials.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Invalid;

impl std::fmt::Display for Invalid {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(
            "must be an http or https origin such as https://hub.example.com:8443, without credentials, path, query or \
             fragment",
        )
    }
}

impl std::error::Error for Invalid {}

/// Reads an origin and writes it the one way both ends keep and compare it: a lowercase host, no closing slash, and no
/// port where it is the scheme's own.
///
/// # Errors
/// [`Invalid`] for anything else than `http` or `https`, a host and an optional port.
pub fn parse(text: &str) -> Result<String, Invalid> {
    let (scheme, authority) = text.split_once("://").ok_or(Invalid)?;
    let default_port = match scheme {
        "http" => 80,
        "https" => 443,
        _ => return Err(Invalid),
    };
    let authority = authority.strip_suffix('/').unwrap_or(authority);
    let (host, port) = if let Some(rest) = authority.strip_prefix('[') {
        let (address, port) = rest.split_once(']').ok_or(Invalid)?;
        let address: Ipv6Addr = address.parse().map_err(|_| Invalid)?;
        (format!("[{address}]"), port)
    } else {
        let (host, port) = authority.split_at(authority.find(':').unwrap_or(authority.len()));
        if !is_host(host) {
            return Err(Invalid);
        }
        (host.to_ascii_lowercase(), port)
    };
    if port.is_empty() {
        return Ok(format!("{scheme}://{host}"));
    }
    let port = port
        .strip_prefix(':')
        .filter(|digits| digits.bytes().all(|b| b.is_ascii_digit()))
        .and_then(|digits| digits.parse::<u16>().ok())
        .filter(|port| *port != 0)
        .ok_or(Invalid)?;
    Ok(if port == default_port {
        format!("{scheme}://{host}")
    } else {
        format!("{scheme}://{host}:{port}")
    })
}

/// An IPv4 address or a DNS name. A name whose last label is a number is neither: URL parsers read it as an address.
fn is_host(host: &str) -> bool {
    host.parse::<Ipv4Addr>().is_ok()
        || (host.len() <= 253
            && host.split('.').all(|label| {
                (1..=63).contains(&label.len())
                    && !label.starts_with('-')
                    && !label.ends_with('-')
                    && label
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b == b'-')
            })
            && host.rsplit('.').next().is_some_and(|last| {
                !last.bytes().all(|b| b.is_ascii_digit()) && !is_hex_number(last)
            }))
}

fn is_hex_number(label: &str) -> bool {
    let digits = label
        .strip_prefix("0x")
        .or_else(|| label.strip_prefix("0X"));
    digits.is_some_and(|digits| digits.bytes().all(|b| b.is_ascii_hexdigit()))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Every agent reports [`crate::CAPABILITIES`] whether it takes the origin or not, so the capability is in no shared list.
    #[test]
    fn only_an_agent_of_its_own_accord_says_that_it_takes_the_origin() {
        for shared in [crate::CAPABILITIES, crate::NODE_CAPABILITIES] {
            assert!(!shared.contains(&crate::HUB_URL_CAPABILITY));
        }
    }

    #[test]
    fn an_origin_is_kept_one_way() {
        for (text, origin) in [
            ("https://hub.orbit", "https://hub.orbit"),
            ("https://Hub.Orbit:443/", "https://hub.orbit"),
            (
                "https://hub.example.com:8443",
                "https://hub.example.com:8443",
            ),
            ("http://10.232.2.11:8080/", "http://10.232.2.11:8080"),
            ("http://hub:80", "http://hub"),
            ("https://hub.3com", "https://hub.3com"),
            ("https://hub:80", "https://hub:80"),
            ("http://[FD00::1]:8080", "http://[fd00::1]:8080"),
        ] {
            assert_eq!(parse(text).as_deref(), Ok(origin), "{text}");
            assert_eq!(parse(origin).as_deref(), Ok(origin), "{origin}");
        }
    }

    #[test]
    fn anything_else_is_refused_without_repeating_it() {
        for text in [
            "",
            "hub.orbit",
            "https://",
            "https:///hub.orbit",
            "https:hub.orbit",
            "ftp://hub.orbit",
            "nats://hub.orbit:4222",
            "https://synthetic-user:synthetic-secret@hub.orbit",
            "https://synthetic-secret@hub.orbit",
            "https://@hub.orbit",
            "https://hub.orbit/api",
            "https://hub.orbit//",
            "https://hub.orbit?token=synthetic-secret",
            "https://hub.orbit/#synthetic-secret",
            "https://hub.orbit:",
            "https://hub.orbit:0",
            "https://hub.orbit:+80",
            "https://hub.orbit:65536",
            "https://hub.orbit:8443:1",
            " https://hub.orbit",
            "https://hub.orbit\n",
            "https://hub.orbit\nORBIT_NODE=other",
            "https://hub\\orbit",
            "https://hub'orbit",
            "https://-hub.orbit",
            "https://hub..orbit",
            "https://10.0.0.256",
            "https://10.0.0.0x1",
            "https://[fd00::1",
            "https://[fd00::1]8443",
        ] {
            let refused = parse(text).unwrap_err();
            assert!(!refused.to_string().contains("synthetic"), "{text:?}");
        }
    }
}
