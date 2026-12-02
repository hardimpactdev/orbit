use std::{net::IpAddr, time::Duration};

use tokio::time::Instant;

use super::control_ssh::{Endpoint, ReadError, SshIdentity, scan};

pub(super) struct Observation {
    pub architecture: &'static str,
    pub fingerprint: String,
    pub public_key: String,
}

pub(super) async fn observe_existing_mac(
    identity: &SshIdentity<'_>,
    bootstrap: &Endpoint<'_>,
    managed: &Endpoint<'_>,
    address: IpAddr,
    fingerprint: &str,
    expected_architecture: Option<&str>,
    deadline: Instant,
) -> Result<Observation, ReadError> {
    if !managed.is_managed(address, bootstrap) || !address.is_ipv4() {
        return Err(ReadError::Invalid);
    }
    let pin = scan(bootstrap, fingerprint, deadline).await?;
    let read = |endpoint, command, limit| {
        identity.read(
            endpoint,
            &pin,
            command,
            &[],
            limit,
            deadline,
            Duration::from_secs(30),
        )
    };
    let platform = read(bootstrap, "uname -sm", 256).await?;
    let architecture = match platform.trim_ascii_end() {
        b"Darwin arm64" => "arm64",
        b"Darwin x86_64" => "x86_64",
        _ => return Err(ReadError::Output),
    };
    if expected_architecture.is_some_and(|value| value != architecture) {
        return Err(ReadError::Output);
    }
    let managed_platform = read(managed, "uname -sm", 256).await?;
    if managed_platform.trim_ascii_end() != platform.trim_ascii_end() {
        return Err(ReadError::Output);
    }
    let tunnel = read(managed, "ifconfig", 64 * 1024).await?;
    let tunnel = std::str::from_utf8(&tunnel).map_err(|_| ReadError::Output)?;
    if !tunnel.lines().any(|line| {
        let mut words = line.split_ascii_whitespace();
        words.next() == Some("inet") && words.next().and_then(|ip| ip.parse().ok()) == Some(address)
    }) {
        return Err(ReadError::Output);
    }
    Ok(Observation {
        architecture,
        fingerprint: pin.fingerprint().into(),
        public_key: pin.public_key(),
    })
}
