//! Observe one TCP handshake from an explicit local address without sending application data.

use std::{
    io::ErrorKind,
    net::{IpAddr, Ipv4Addr, SocketAddr},
    time::Duration,
};

use serde::{Deserialize, Serialize};
use tokio::net::TcpSocket;

use crate::{invalid, parse, Failure, System};

const MAX_BUDGET_MS: u64 = 15_000;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Input {
    source: IpAddr,
    destination: SocketAddr,
    budget_ms: u64,
}

/// The observed outcome of one TCP connection attempt.
#[derive(Debug, PartialEq, Eq, Serialize)]
#[serde(tag = "state", rename_all = "snake_case")]
#[non_exhaustive]
pub enum TcpConnect {
    /// The peer accepted the TCP handshake. The stream was closed without sending data.
    Connected,
    /// The destination rejected the handshake.
    Refused,
    /// The handshake stayed incomplete throughout the requested budget.
    TimedOut,
}

/// Observe one TCP handshake from the supplied local source IP.
///
/// # Errors
///
/// Refuses a malformed endpoint or budget, an unavailable local address, or a network error other than a refusal or timeout.
pub fn tcp_connect_read(_: &impl System, input: &serde_json::Value) -> Result<TcpConnect, Failure> {
    let input: Input = parse(input)?;
    if input.source.is_ipv4() != input.destination.is_ipv4()
        || !unicast(input.source)
        || !unicast(input.destination.ip())
        || input.destination.port() == 0
        || !(1..=MAX_BUDGET_MS).contains(&input.budget_ms)
    {
        return Err(invalid("TCP source, destination or budget"));
    }

    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_io()
        .enable_time()
        .build()
        .map_err(|_| failed())?;

    runtime.block_on(async {
        let socket = if input.source.is_ipv4() {
            TcpSocket::new_v4()
        } else {
            TcpSocket::new_v6()
        }
        .map_err(|_| failed())?;
        socket.bind(SocketAddr::new(input.source, 0)).map_err(|_| {
            Failure::new(
                "tcp.connect.source_unavailable",
                "could not bind the requested local TCP source",
            )
        })?;

        match tokio::time::timeout(
            Duration::from_millis(input.budget_ms),
            socket.connect(input.destination),
        )
        .await
        {
            Ok(Ok(_)) => Ok(TcpConnect::Connected),
            Ok(Err(error)) if error.kind() == ErrorKind::ConnectionRefused => {
                Ok(TcpConnect::Refused)
            }
            Ok(Err(_)) => Err(failed()),
            Err(_) => Ok(TcpConnect::TimedOut),
        }
    })
}

fn unicast(address: IpAddr) -> bool {
    !address.is_unspecified() && !address.is_multicast() && address != Ipv4Addr::BROADCAST
}

fn failed() -> Failure {
    Failure::new(
        "tcp.connect.read_failed",
        "could not observe the TCP connection",
    )
}

#[cfg(test)]
mod tests {
    use std::net::TcpListener;

    use serde_json::json;

    use super::*;
    use crate::NodeSystem;

    #[test]
    fn connects_from_the_requested_source_without_application_data() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let destination = listener.local_addr().unwrap();
        let result = tcp_connect_read(
            &NodeSystem::new("."),
            &json!({"source":"127.0.0.2", "destination":destination, "budget_ms":2000}),
        );
        assert_eq!(result.unwrap(), TcpConnect::Connected);

        let (mut client, address) = listener.accept().unwrap();
        assert_eq!(address.ip(), "127.0.0.2".parse::<IpAddr>().unwrap());
        client
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        let mut probe = [0];
        assert_eq!(std::io::Read::read(&mut client, &mut probe).unwrap(), 0);
    }

    #[test]
    fn distinguishes_refusal_from_an_unavailable_source() {
        let socket = TcpSocket::new_v4().unwrap();
        socket.bind("127.0.0.1:0".parse().unwrap()).unwrap();
        let destination = socket.local_addr().unwrap();
        let read = |source| {
            tcp_connect_read(
                &NodeSystem::new("."),
                &json!({"source":source, "destination":destination, "budget_ms":2000}),
            )
        };

        assert_eq!(read("127.0.0.1").unwrap(), TcpConnect::Refused);
        assert_eq!(
            read("192.0.2.1").unwrap_err().code,
            "tcp.connect.source_unavailable"
        );
    }

    #[test]
    fn rejects_invalid_endpoints_and_budgets_before_connecting() {
        for input in [
            json!({"source":"::1", "destination":"127.0.0.1:55", "budget_ms":100}),
            json!({"source":"0.0.0.0", "destination":"127.0.0.1:55", "budget_ms":100}),
            json!({"source":"127.0.0.1", "destination":"224.0.0.1:55", "budget_ms":100}),
            json!({"source":"127.0.0.1", "destination":"127.0.0.1:0", "budget_ms":100}),
            json!({"source":"127.0.0.1", "destination":"127.0.0.1:55", "budget_ms":15001}),
        ] {
            assert_eq!(
                tcp_connect_read(&NodeSystem::new("."), &input)
                    .unwrap_err()
                    .code,
                "host.input_invalid"
            );
        }
    }
}
