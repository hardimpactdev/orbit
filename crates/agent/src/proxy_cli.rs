//! Argument parsing for `orbit-agent proxy --listen <addr:port> [--cidr <ipv4/prefix>] [--upstream-proxy <url>]`.

use std::ffi::OsString;
use std::net::{IpAddr, SocketAddr};

use anyhow::{Context as _, bail};
use orbit_proxy::{Config, Ipv4Cidr, UpstreamProxy};

/// Parses the arguments after `orbit-agent proxy` into an [`orbit_proxy::Config`].
///
/// Falls back to `UPSTREAM_PROXY` from the environment when `--upstream-proxy` is omitted.
pub fn parse(args: &[OsString]) -> anyhow::Result<Config> {
    let env_upstream = std::env::var("UPSTREAM_PROXY")
        .ok()
        .filter(|v| !v.is_empty());
    let mut config = parse_with_env(args, env_upstream.as_deref())?;
    if let Some(dir) = std::env::var_os("ORBIT_PROXY_OWNER_DIR") {
        config.owner_dir = dir.into();
        let user = config
            .owner_dir
            .file_name()
            .and_then(|v| v.to_str())
            .context("missing proxy directory name")?;
        config.policy_dir = crate::egress_policy::directory(user);
    }
    Ok(config)
}

fn parse_with_env(args: &[OsString], env_upstream: Option<&str>) -> anyhow::Result<Config> {
    let mut listen: Option<SocketAddr> = None;
    let mut cidr: Option<Ipv4Cidr> = None;
    let mut upstream_raw: Option<String> = None;

    let mut i = 0;
    while i < args.len() {
        let arg = args[i]
            .to_str()
            .with_context(|| format!("non-UTF-8 proxy argument at position {}", i + 1))?;
        let (flag, inline_val) = match arg.split_once('=') {
            Some((k, v)) => (k, Some(v)),
            None => (arg, None),
        };
        let mut next_value = |flag_name: &str| -> anyhow::Result<String> {
            if let Some(v) = inline_val {
                return Ok(v.to_owned());
            }
            i += 1;
            let raw = args
                .get(i)
                .with_context(|| format!("{flag_name} requires a value"))?;
            raw.to_str()
                .map(str::to_owned)
                .with_context(|| format!("{flag_name} value is not valid UTF-8"))
        };
        match flag {
            "--listen" => {
                let raw = next_value("--listen")?;
                listen = Some(
                    raw.parse::<SocketAddr>()
                        .with_context(|| format!("invalid --listen address: {raw}"))?,
                );
            }
            "--cidr" => {
                let raw = next_value("--cidr")?;
                cidr = Some(
                    raw.parse::<Ipv4Cidr>()
                        .with_context(|| format!("invalid --cidr subnet: {raw}"))?,
                );
            }
            "--upstream-proxy" => {
                let raw = next_value("--upstream-proxy")?;
                if !raw.is_empty() {
                    upstream_raw = Some(raw);
                }
            }
            other => bail!("unknown proxy argument: {other}"),
        }
        i += 1;
    }

    let listen = listen.context("--listen <addr:port> is required")?;
    let client_cidr = match cidr {
        Some(c) => c,
        None => match listen.ip() {
            IpAddr::V4(v4) => Ipv4Cidr::slash_24(v4),
            IpAddr::V6(_) => {
                bail!("--cidr <ipv4/prefix> is required when --listen is not an IPv4 address")
            }
        },
    };
    let mut config = Config::new(listen, client_cidr);
    if let Some(raw) = upstream_raw.as_deref().or(env_upstream) {
        let parsed =
            UpstreamProxy::parse(raw).with_context(|| format!("invalid upstream proxy: {raw}"))?;
        config.upstream_proxy = Some(parsed);
    }
    Ok(config)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn os(items: &[&str]) -> Vec<OsString> {
        items.iter().map(OsString::from).collect()
    }

    #[test]
    fn parses_listen_with_default_slash_24_cidr() {
        let cfg = parse_with_env(&os(&["--listen", "10.253.2.1:3128"]), None).unwrap();
        assert_eq!(cfg.listen, "10.253.2.1:3128".parse::<SocketAddr>().unwrap());
        assert_eq!(cfg.client_cidr.to_string(), "10.253.2.0/24");
        assert!(cfg.upstream_proxy.is_none());
    }

    #[test]
    fn parses_explicit_cidr_and_upstream_proxy_in_both_flag_forms() {
        let cfg = parse_with_env(
            &os(&[
                "--listen=10.253.4.1:3128",
                "--cidr=10.253.4.0/25",
                "--upstream-proxy",
                "http://10.253.0.1:3128",
            ]),
            Some("http://10.99.0.1:3128"),
        )
        .unwrap();
        assert_eq!(cfg.listen, "10.253.4.1:3128".parse::<SocketAddr>().unwrap());
        assert_eq!(cfg.client_cidr.to_string(), "10.253.4.0/25");
        assert_eq!(
            cfg.upstream_proxy.as_ref().map(ToString::to_string),
            Some("http://10.253.0.1:3128".to_owned())
        );
    }

    #[test]
    fn falls_back_to_upstream_proxy_env() {
        let cfg = parse_with_env(
            &os(&["--listen", "10.253.2.1:3128"]),
            Some("http://10.232.2.1:3128"),
        )
        .unwrap();
        assert_eq!(
            cfg.upstream_proxy.as_ref().map(ToString::to_string),
            Some("http://10.232.2.1:3128".to_owned())
        );
    }

    #[test]
    fn rejects_missing_listen_unknown_flags_and_invalid_values() {
        assert!(parse_with_env(&os(&[]), None).is_err());
        assert!(parse_with_env(&os(&["--listen"]), None).is_err());
        assert!(parse_with_env(&os(&["--listen", "not-an-addr"]), None).is_err());
        assert!(parse_with_env(&os(&["--listen", "10.253.2.1:3128", "--bogus"]), None).is_err());
        assert!(
            parse_with_env(
                &os(&[
                    "--listen",
                    "10.253.2.1:3128",
                    "--upstream-proxy",
                    "https://10.253.0.1:3128"
                ]),
                None,
            )
            .is_err()
        );
    }
}
