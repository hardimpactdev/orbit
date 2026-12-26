//! Where a bus server listens.

use serde::{Deserialize, Serialize};

/// How a client is connected.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Transport {
    /// QUIC over UDP.
    Quic,
    /// Binary WebSocket over TLS and TCP.
    Wss,
}

/// One address of a bus server, written as `quic://<host>:<port>` or `wss://<host>:<port>`. The host is an IP address or
/// a DNS name, and the server's certificate holds it.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct Endpoint {
    /// How to connect.
    pub transport: Transport,
    /// The IP address, without brackets, or the DNS name.
    pub host: String,
    /// The UDP or TCP port.
    pub port: u16,
}

impl std::fmt::Display for Endpoint {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let scheme = match self.transport {
            Transport::Quic => "quic",
            Transport::Wss => "wss",
        };
        if self.host.contains(':') {
            write!(f, "{scheme}://[{}]:{}", self.host, self.port)
        } else {
            write!(f, "{scheme}://{}:{}", self.host, self.port)
        }
    }
}

impl std::str::FromStr for Endpoint {
    type Err = String;

    fn from_str(text: &str) -> Result<Self, String> {
        let parse = || {
            let (scheme, address) = text.split_once("://")?;
            let transport = match scheme {
                "quic" => Transport::Quic,
                "wss" => Transport::Wss,
                _ => return None,
            };
            let (host, port) = address.rsplit_once(':')?;
            let plain = |b: u8| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-');
            let host = match host.strip_prefix('[') {
                Some(v6) => v6
                    .strip_suffix(']')
                    .filter(|v6| v6.parse::<std::net::Ipv6Addr>().is_ok())?,
                None => Some(host).filter(|host| !host.is_empty() && host.bytes().all(plain))?,
            };
            let port = port.parse().ok().filter(|port| *port != 0)?;
            Some(Self {
                transport,
                host: host.to_owned(),
                port,
            })
        };
        parse().ok_or_else(|| format!("{text} is not quic://<host>:<port> or wss://<host>:<port>"))
    }
}

impl TryFrom<String> for Endpoint {
    type Error = String;

    fn try_from(text: String) -> Result<Self, String> {
        text.parse()
    }
}

impl From<Endpoint> for String {
    fn from(endpoint: Endpoint) -> Self {
        endpoint.to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_endpoint_reads_what_it_writes_and_nothing_else() {
        for text in [
            "quic://10.6.0.1:4470",
            "wss://bus.example.com:443",
            "quic://[fd00::1]:4470",
        ] {
            assert_eq!(text.parse::<Endpoint>().unwrap().to_string(), text);
        }
        for text in [
            "https://a:1",
            "quic://a",
            "quic://a:0",
            "quic://:1",
            "quic://a/b:1",
            "quic://fd00::1:4470",
            "quic://[a]:1",
        ] {
            assert!(text.parse::<Endpoint>().is_err(), "{text}");
        }
    }
}
