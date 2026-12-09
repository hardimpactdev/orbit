//! Check public ingress through DNS and HTTPS, including names behind a DNS proxy.

use std::collections::BTreeSet;
use std::net::{IpAddr, SocketAddr};
use std::time::Duration;

use futures::{StreamExt as _, stream};
use orbit_proto::{ActionError, ingress::Watch};
use reqwest::{Client, ClientBuilder, StatusCode, header};
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::time::{self, Instant};
use uuid::Uuid;

use super::params;
use orbit_caddy::{self as caddy, Dial, Site, build};

const RESOLVER: &str = "https://cloudflare-dns.com/dns-query";
const CHECK_INTERVAL: Duration = Duration::from_secs(5);
const REQUEST_TIMEOUT: Duration = Duration::from_secs(5);
const CONCURRENT_CHECKS: usize = 16;
const A: u16 = 1;
const CNAME: u16 = 5;
const AAAA: u16 = 28;

fn client() -> ClientBuilder {
    if rustls::crypto::CryptoProvider::get_default().is_none() {
        // Another thread may install the same process-wide provider first.
        #[expect(
            deprecated,
            reason = "Use the same ring provider as the agent's database clients"
        )]
        let _ = rustls::crypto::ring::default_provider().install_default();
    }
    Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(REQUEST_TIMEOUT)
}

pub(super) async fn verify_upstreams(sites: &[Site], root: Option<&str>) -> Result<(), String> {
    let standard = client()
        .build()
        .map_err(|_| "could not start the ingress check")?;
    let checks = async {
        let mut results = stream::iter(sites)
            .map(|site| {
                let standard = &standard;
                async move {
                    site.check()?;
                    let upstream = site
                        .upstream
                        .as_ref()
                        .ok_or("ingress needs a proxy upstream")?;
                    let dial = Dial::from_url(upstream)?;
                    let request = match dial.production_host() {
                        Some(host) => {
                            let root = root
                                .ok_or("private production upstream requires the Fleet Root CA")?;
                            let certificate = reqwest::Certificate::from_pem(root.as_bytes())
                                .map_err(|_| "invalid Fleet Root CA for the ingress check")?;
                            client()
                                .tls_certs_only([certificate])
                                .build()
                                .map_err(|_| "could not start the private ingress check")?
                                .head(upstream)
                                .header(header::HOST, host)
                        }
                        None => standard.head(upstream).header(header::HOST, &site.domain),
                    };
                    let response = request
                        .send()
                        .await
                        .map_err(|_| unavailable(&site.domain))?;
                    if response.status().is_server_error()
                        || response.status() == StatusCode::MISDIRECTED_REQUEST
                    {
                        return Err(unavailable(&site.domain));
                    }
                    Ok(())
                }
            })
            .buffer_unordered(CONCURRENT_CHECKS);
        while let Some(result) = results.next().await {
            result?;
        }
        Ok(())
    };
    time::timeout(Duration::from_secs(15), checks)
        .await
        .map_err(|_| "ingress upstream checks timed out".to_owned())?
}

fn unavailable(name: &str) -> String {
    format!("ingress cannot reach a serving upstream for {name}")
}

/// Watch the staged sites before the source may withdraw them.
pub(crate) fn watch(value: &Value) -> Result<Value, ActionError> {
    let Watch { names, check } = params(value)?;
    if names.is_empty()
        || names
            .iter()
            .any(|name| !caddy::site::valid_domain(name) || name.starts_with("*."))
    {
        return Err(ActionError::coded(
            "route.input_invalid",
            "the watch needs concrete public hostnames",
        ));
    }
    caddy::block_on(async {
        let dns = client()
            .build()
            .map_err(|_| "could not start the public DNS watch")?;
        let ttl = wait_for_dns(&dns, &names, check).await?;
        Ok(json!({"names": names, "ttl_waited_seconds": ttl.as_secs()}))
    })?
}

#[derive(Debug, Deserialize)]
struct Response {
    #[serde(rename = "Status")]
    status: u16,
    #[serde(rename = "TC")]
    truncated: bool,
    #[serde(rename = "Answer", default)]
    answers: Vec<Record>,
}

#[derive(Debug, Deserialize)]
struct Record {
    #[serde(rename = "type")]
    kind: u16,
    #[serde(rename = "TTL")]
    ttl: u32,
    data: String,
}

#[derive(Debug, Default, PartialEq, Eq)]
struct Addresses {
    ips: BTreeSet<IpAddr>,
    ttl: Duration,
}

impl Addresses {
    fn add(&mut self, response: Response, kind: u16) -> Result<(), ()> {
        if response.status != 0 || response.truncated {
            return Err(());
        }
        for record in response.answers {
            if record.kind == kind {
                let ip: IpAddr = record.data.parse().map_err(|_| ())?;
                if ip.is_ipv4() != (kind == A) {
                    return Err(());
                }
                self.ips.insert(ip);
            } else if record.kind != CNAME {
                continue;
            }
            self.ttl = self.ttl.max(Duration::from_secs(record.ttl.into()));
        }
        Ok(())
    }
}

async fn lookup(client: &Client, name: &str, kind: u16) -> Result<Response, reqwest::Error> {
    client
        .get(RESOLVER)
        .query(&[
            ("name", name),
            ("type", if kind == A { "A" } else { "AAAA" }),
        ])
        .header(header::ACCEPT, "application/dns-json")
        .send()
        .await?
        .error_for_status()?
        .json()
        .await
}

async fn reaches_destination(name: &str, ip: IpAddr, check: Uuid) -> bool {
    let Ok(client) = client().resolve(name, SocketAddr::new(ip, 443)).build() else {
        return false;
    };
    let path = build::ingress_check_path(check);
    let probe = Uuid::new_v4();
    let response = client
        .get(format!("https://{name}{path}/{probe}"))
        .header(header::CACHE_CONTROL, "no-cache")
        .send()
        .await;
    response.is_ok_and(|response| {
        response.status() == StatusCode::NO_CONTENT
            && response
                .headers()
                .get(build::INGRESS_CHECK_HEADER)
                .is_some_and(|header| header == check.to_string().as_str())
    })
}

#[derive(Debug, Default)]
struct Observation {
    ready: bool,
    ttl: Duration,
}

async fn observe(client: &Client, name: &str, check: Uuid) -> Observation {
    let mut addresses = Addresses::default();
    let Ok((a, aaaa)) = tokio::try_join!(lookup(client, name, A), lookup(client, name, AAAA))
    else {
        return Observation::default();
    };
    if addresses.add(a, A).is_err()
        || addresses.add(aaaa, AAAA).is_err()
        || addresses.ips.is_empty()
    {
        return Observation::default();
    }
    let mut probes = stream::iter(addresses.ips)
        .map(|ip| reaches_destination(name, ip, check))
        .buffer_unordered(CONCURRENT_CHECKS);
    let mut ready = true;
    while let Some(reached) = probes.next().await {
        ready &= reached;
    }
    Observation {
        ready,
        ttl: addresses.ttl,
    }
}

#[derive(Debug, Default)]
struct Grace {
    longest_ttl: Duration,
    ready_since: Option<Instant>,
}

impl Grace {
    fn confirm(&mut self, now: Instant, all_ready: bool, ttl: Duration) -> Option<Duration> {
        self.longest_ttl = self.longest_ttl.max(ttl);
        if !all_ready {
            self.ready_since = None;
            return None;
        }
        let since = self.ready_since.get_or_insert(now);
        (now - *since >= self.longest_ttl).then_some(self.longest_ttl)
    }
}

async fn wait_for_dns(
    client: &Client,
    names: &[String],
    check: Uuid,
) -> Result<Duration, ActionError> {
    // Public DNS offers no change stream. Recheck throughout the grace period so a
    // mixed or reverted answer resets it. The final round must also pass.
    let mut interval = time::interval(CHECK_INTERVAL);
    interval.set_missed_tick_behavior(time::MissedTickBehavior::Delay);
    let mut grace = Grace::default();
    let mut pending = names.iter().map(String::as_str).collect::<Vec<_>>();
    let watch = async {
        loop {
            interval.tick().await;
            super::super::cancellation::checkpoint()?;
            let observations = stream::iter(names)
                .map(|name| async move { (name.as_str(), observe(client, name, check).await) })
                .buffer_unordered(CONCURRENT_CHECKS)
                .collect::<Vec<_>>()
                .await;
            pending.clear();
            let mut ttl = Duration::ZERO;
            for (name, observation) in observations {
                ttl = ttl.max(observation.ttl);
                if !observation.ready {
                    pending.push(name);
                }
            }
            if let Some(ttl) = grace.confirm(Instant::now(), pending.is_empty(), ttl) {
                return Ok(ttl);
            }
        }
    };
    time::timeout(orbit_proto::INGRESS_CUTOVER_TIMEOUT, watch)
        .await
        .map_err(|_| {
            let detail = if pending.is_empty() {
                "public DNS had not reached the destination for a full TTL".into()
            } else {
                pending.sort_unstable();
                format!(
                    "public HTTPS did not consistently reach the destination for {}",
                    pending.join(", ")
                )
            };
            ActionError::coded("ingress.dns_unchanged", detail)
        })?
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dns_tracks_both_address_families_and_the_longest_alias_or_address_ttl() {
        let response = |answers| {
            serde_json::from_value(json!({
                "Status": 0, "TC": false, "Answer": answers,
            }))
            .unwrap()
        };
        let mut addresses = Addresses::default();
        addresses
            .add(
                response(json!([
                    {"type": 5, "TTL": 300, "data": "origin.example."},
                    {"type": 1, "TTL": 120, "data": "188.114.96.0"},
                    {"type": 1, "TTL": 90, "data": "188.114.97.0"}
                ])),
                A,
            )
            .unwrap();
        addresses
            .add(
                response(json!([
                    {"type": 28, "TTL": 150, "data": "2606:4700::1"},
                ])),
                AAAA,
            )
            .unwrap();
        assert_eq!(
            addresses.ips,
            ["188.114.96.0", "188.114.97.0", "2606:4700::1"]
                .map(|ip| ip.parse().unwrap())
                .into()
        );
        assert_eq!(addresses.ttl, Duration::from_secs(300));
        assert!(
            addresses
                .add(
                    response(json!([{"type": 28, "TTL": 150, "data": "188.114.96.0"}])),
                    AAAA
                )
                .is_err()
        );
    }

    #[test]
    fn grace_restarts_when_a_public_origin_reverts() {
        let origin = Instant::now();
        let mut grace = Grace::default();
        let at = |seconds| origin + Duration::from_secs(seconds);
        let ttl = Duration::from_secs(30);
        assert_eq!(grace.confirm(at(0), false, ttl), None);
        assert_eq!(grace.confirm(at(5), true, Duration::ZERO), None);
        assert_eq!(grace.confirm(at(30), false, Duration::ZERO), None);
        assert_eq!(grace.confirm(at(35), true, Duration::ZERO), None);
        assert_eq!(grace.confirm(at(64), true, Duration::ZERO), None);
        assert_eq!(grace.confirm(at(65), true, Duration::ZERO), Some(ttl));
    }

    #[tokio::test]
    async fn ingress_probes_the_upstream_as_the_public_host() {
        use tokio::io::{AsyncBufReadExt as _, AsyncWriteExt as _, BufReader};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let site = serde_json::from_value(json!({
            "id": 1, "domain": "shop.example.test", "publication": "public",
            "upstream": format!("http://{}", listener.local_addr().unwrap()),
        }))
        .unwrap();
        let sites = [site];
        let reply = async {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut reader = BufReader::new(&mut stream);
            let mut request = String::new();
            while !request.ends_with("\r\n\r\n") {
                assert_ne!(reader.read_line(&mut request).await.unwrap(), 0);
            }
            assert!(request.starts_with("HEAD / HTTP/1.1"));
            assert!(
                request
                    .to_ascii_lowercase()
                    .contains("host: shop.example.test")
            );
            stream
                .write_all(b"HTTP/1.1 405 Method Not Allowed\r\nContent-Length: 0\r\n\r\n")
                .await
                .unwrap();
            Ok(())
        };
        tokio::try_join!(verify_upstreams(&sites, None), reply).unwrap();
    }
}
