//! The node's Routes, served by its Caddy through the admin socket ([`orbit_caddy`]).
//!
//! `route.caddy_converge` `{"sites": [...], "keep": [...]}`: the node serves exactly these sites, and the sites in
//! `keep` (Routes another running Operation changes) as it serves them now. A Route whose only change is its target is
//! one `PATCH /id/route-<id>`; a new or removed Route, domain or publication is one `POST /load`, as it also changes the
//! TLS names. Either keeps each sleeping Instance's swapped upstream and each production Instance's live release.
//!
//! A production Instance's site (`release`, the Instance's id) proxies to the Instance's live release, which its
//! release switch sets; before the first release it answers 503.
//!
//! For a sleeping development Instance, Caddy proxies to the agent's local wake socket. The agent wakes the
//! Instance and swaps the upstream back. Caddy's per-host request metrics track the last visit.

use std::time::Duration;

use serde::Deserialize;
use serde_json::{Value, json};
use uuid::Uuid;

use super::Context;
use orbit_caddy::{self as caddy, Applied, Site};
use orbit_proto::ActionError;

mod ingress;
pub(super) use ingress::watch;

/// The folder of the production Instances' release files on the node.
pub fn production(s: &super::roles::Settings) -> String {
    format!("{}/production", s.lib())
}

#[derive(Deserialize)]
struct Converge {
    sites: Vec<Site>,
    #[serde(default)]
    keep: Vec<i64>,
}

fn params<T: serde::de::DeserializeOwned>(params: &Value) -> Result<T, String> {
    T::deserialize(params).map_err(|e| format!("route.input_invalid: params: {e}"))
}

fn answer(applied: Applied, sites: &[i64]) -> Value {
    json!({"applied": applied, "sites": sites})
}

pub fn converge(ctx: &Context, p: &Value) -> Result<Value, String> {
    let Converge { sites, keep } = params(p)?;
    let ids: Vec<i64> = sites.iter().map(|s| s.id).collect();
    let applied =
        caddy::block_on(crate::executor::roles::caddy::node(&ctx.roles).reconcile(sites, &keep))??;
    Ok(answer(applied, &ids))
}

#[derive(Deserialize)]
struct Change {
    sites: Vec<Site>,
    remove: Vec<i64>,
    check: Option<Uuid>,
}

/// Adds or removes only the named sites, so ingress handoff never replaces the node's route set.
pub fn change(ctx: &Context, p: &Value) -> Result<Value, String> {
    let Change {
        sites,
        remove,
        check,
    } = params(p)?;
    if check.is_some()
        && sites.iter().any(|site| {
            site.publication != caddy::site::Publication::Public || site.domain.starts_with("*.")
        })
    {
        return Err("ingress cutover checks need concrete public hostnames".into());
    }
    let ids: Vec<i64> = sites.iter().map(|s| s.id).collect();
    let caddy = crate::executor::roles::caddy::node(&ctx.roles);
    let applied = caddy::block_on(async {
        let Some(check) = check else {
            return caddy.change_sites(sites, &remove, None).await;
        };
        let settings = ctx.roles.effective();
        let pki = settings.pki.as_ref().map(|pki| pki.root.as_str());
        ingress::verify_upstreams(&sites, pki).await?;
        caddy.change_sites(sites, &remove, Some(check)).await
    })??;
    Ok(answer(applied, &ids))
}

/// Changes the upstream of one proxy Route without loading Caddy's entire configuration.
pub fn switch(ctx: &Context, p: &Value) -> Result<Value, String> {
    let orbit_proto::ingress::Switch { id, upstream } = params(p)?;
    let caddy = crate::executor::roles::caddy::node(&ctx.roles);
    let applied = caddy::block_on(caddy.switch_proxy(id, upstream))??;
    Ok(answer(applied, &[id]))
}

/// Saves a Cluster's routing and source rules alongside the node's ordinary Routes.
pub fn configure_cluster(ctx: &Context, p: &Value) -> Result<Value, String> {
    let config: orbit_proto::cluster::Configure = params(p)?;
    let caddy = crate::executor::roles::caddy::node(&ctx.roles);
    let applied = caddy::block_on(caddy.configure_cluster(config))??;
    Ok(json!({"applied": applied}))
}

/// Verifies each listener using only the authorities the probe trusts ([`Trust`](orbit_proto::cluster::Trust), the installed
/// Fleet Root CA unless it says otherwise) and the requested SNI, and each probe's HTTP direct-client
/// [`Access`](orbit_proto::cluster::Access) decision. The answer carries the `direct_client_policy` and
/// `public_certificates` capabilities, which older Orbit Agents lack. Without a probe it is the answer to what the agent can, also of
/// a node that has no CA yet.
pub fn probe_cluster(ctx: &Context, p: &Value) -> Result<Value, ActionError> {
    let orbit_proto::cluster::Probes { probes } = params(p)?;
    if probes.is_empty() {
        return serde_json::to_value(probe::report(0)).map_err(|e| e.to_string().into());
    }
    let settings = ctx.roles.effective();
    let pki = settings
        .pki
        .ok_or_else(|| ActionError::coded("pki.no_caddy", "no Fleet Root CA on the Router"))?;
    let clients = probe::Clients::new(&pki.root, webpki_roots::TLS_SERVER_ROOTS)?;
    let report = caddy::block_on(probe::all(probes, &clients, Duration::from_secs(8)))??;
    serde_json::to_value(report).map_err(|e| e.to_string().into())
}

mod probe {
    use std::sync::Arc;
    use std::time::Duration;

    use futures::StreamExt as _;
    use orbit_proto::ActionError;
    use orbit_proto::cluster::{
        Access, DIRECT_ACCESS_DENIED, DIRECT_ACCESS_HEADER, Probe, ProbeReport, Trust,
    };
    use rustls::pki_types::{CertificateDer, ServerName, TrustAnchor, pem::PemObject};
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
    use tokio_rustls::TlsConnector;

    /// The largest response head the access check reads.
    const HEAD_LIMIT: usize = 16 * 1024;

    /// A TLS client for each [`Trust`]. The public authorities are the ones of browsers, never the node's trust store: that
    /// holds the Fleet Root CA too.
    pub(super) struct Clients {
        fleet: TlsConnector,
        public: TlsConnector,
    }

    impl Clients {
        /// The clients for the Fleet Root CA `root` (PEM) and the `public` authorities.
        pub(super) fn new(
            root: &str,
            public: &[TrustAnchor<'static>],
        ) -> Result<Self, ActionError> {
            let root = CertificateDer::from_pem_slice(root.as_bytes())
                .map_err(|_| invalid("invalid Fleet Root CA"))?;
            let mut fleet = rustls::RootCertStore::empty();
            fleet
                .add(root)
                .map_err(|_| invalid("invalid Fleet Root CA"))?;
            let public = rustls::RootCertStore::from_iter(public.iter().cloned());
            Ok(Self {
                fleet: connector(fleet)?,
                public: connector(public)?,
            })
        }

        fn trusting(&self, trust: Trust) -> &TlsConnector {
            match trust {
                Trust::Fleet => &self.fleet,
                Trust::Public => &self.public,
            }
        }
    }

    fn invalid(what: &str) -> ActionError {
        ActionError::coded("pki.certificate_invalid", what)
    }

    fn connector(roots: rustls::RootCertStore) -> Result<TlsConnector, ActionError> {
        #[expect(
            deprecated,
            reason = "Use the same ring provider as the agent's database clients"
        )]
        let provider = rustls::crypto::ring::default_provider();
        let config = rustls::ClientConfig::builder_with_provider(Arc::new(provider))
            .with_safe_default_protocol_versions()
            .map_err(|_| invalid("cannot configure TLS"))?
            .with_root_certificates(roots)
            .with_no_client_auth();
        Ok(TlsConnector::from(Arc::new(config)))
    }

    /// Runs every probe, 16 at a time, each within `limit`.
    pub(super) async fn all(
        probes: Vec<Probe>,
        clients: &Clients,
        limit: Duration,
    ) -> Result<ProbeReport, ActionError> {
        let probed = probes.len();
        let checks = futures::stream::iter(probes)
            .map(|probe| {
                let client = clients.trusting(probe.trust);
                one(probe, client, limit)
            })
            .buffer_unordered(16);
        tokio::pin!(checks);
        while let Some(result) = checks.next().await {
            result?;
        }
        Ok(report(probed))
    }

    /// The report of `probed` passed probes, with what this agent can.
    pub(super) fn report(probed: usize) -> ProbeReport {
        ProbeReport {
            probed,
            direct_client_policy: true,
            public_certificates: true,
        }
    }

    async fn one(probe: Probe, client: &TlsConnector, limit: Duration) -> Result<(), ActionError> {
        let name = ServerName::try_from(probe.domain.clone())
            .map_err(|_| ActionError::coded("route.input_invalid", "invalid probe name"))?;
        let fail = |why: String| {
            ActionError::coded(
                "route.probe_failed",
                format_args!("{} at {}: {why}", probe.domain, probe.address),
            )
        };
        let mut refused = None;
        let probed = tokio::time::timeout(limit, async {
            loop {
                let stream = tokio::net::TcpStream::connect(&probe.address).await?;
                let source = stream.local_addr()?.ip().to_canonical();
                if !probe.allowed_sources.is_empty() && !probe.allowed_sources.contains(&source) {
                    return Err(std::io::Error::other(format!(
                        "the Router uses {source}, which is outside its recorded LAN and WireGuard addresses"
                    )));
                }
                let connected = client.connect(name.clone(), stream).await;
                match connected.and_then(|tls| presents(tls, probe.leaf_sha256.as_deref())) {
                    Ok(tls) => return Ok::<_, std::io::Error>(tls),
                    // Caddy obtains a newly served name's certificate just after the load, never during a
                    // handshake, and the servers of its earlier configuration can still answer: try again until it
                    // holds the one that is asked for.
                    Err(error) => {
                        refused = Some(error);
                        tokio::time::sleep(Duration::from_millis(250)).await;
                    }
                }
            }
        })
        .await;
        let tls = match probed {
            Ok(result) => result.map_err(|e| fail(e.to_string()))?,
            Err(_) => {
                return Err(match refused {
                    Some(error) => fail(error.to_string()),
                    None => ActionError::coded(
                        "route.probe_failed",
                        format_args!("{} at {} timed out", probe.domain, probe.address),
                    ),
                });
            }
        };
        let Some(expected) = probe.access else {
            return Ok(());
        };
        let decided = tokio::time::timeout(limit, access(tls, &probe.domain))
            .await
            .map_err(|_| fail("the HTTP access check timed out".into()))?
            .map_err(|e| fail(format!("the HTTP access check failed: {e}")))?;
        if decided == expected {
            Ok(())
        } else {
            Err(fail(format!(
                "the direct-client policy gave {} where {} was expected",
                name_of(decided),
                name_of(expected)
            )))
        }
    }

    /// `tls`, unless the site has to present another leaf than it did.
    fn presents<S>(
        tls: tokio_rustls::client::TlsStream<S>,
        leaf_sha256: Option<&str>,
    ) -> std::io::Result<tokio_rustls::client::TlsStream<S>> {
        let Some(expected) = leaf_sha256 else {
            return Ok(tls);
        };
        let leaf = tls.get_ref().1.peer_certificates().and_then(<[_]>::first);
        if leaf.is_some_and(|leaf| orbit_proto::pki::sha256_hex(leaf) == expected) {
            Ok(tls)
        } else {
            Err(std::io::Error::other(
                "the site presents another certificate",
            ))
        }
    }

    fn name_of(access: Access) -> &'static str {
        match access {
            Access::Allowed => "allowed",
            Access::Denied => "denied",
        }
    }

    /// The direct-client decision for one request on `tls`. The request claims to be forwarded for loopback, so a
    /// policy that trusted a direct client's `X-Forwarded-For` would admit it and fail a `denied` probe.
    async fn access<S>(mut tls: S, domain: &str) -> std::io::Result<Access>
    where
        S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
    {
        let host = domain.trim_start_matches("*.");
        let request = format!(
            "GET / HTTP/1.1\r\nHost: {host}\r\nX-Forwarded-For: 127.0.0.1\r\nUser-Agent: orbit-cluster-probe\r\nConnection: close\r\n\r\n"
        );
        tls.write_all(request.as_bytes()).await?;
        tls.flush().await?;
        let mut head = Vec::new();
        let mut chunk = [0u8; 2048];
        while !head.windows(4).any(|w| w == b"\r\n\r\n") {
            let n = tls.read(&mut chunk).await?;
            if n == 0 {
                break;
            }
            head.extend_from_slice(&chunk[..n]);
            if head.len() > HEAD_LIMIT {
                return Err(std::io::Error::other("the response head is too large"));
            }
        }
        decide(&head)
    }

    /// Reads the decision from a response head: a 403 the policy marks, or the Router-only source rule's 421, is a
    /// denial; any other answer is allowed.
    fn decide(head: &[u8]) -> std::io::Result<Access> {
        let invalid = || std::io::Error::other("the site sent no HTTP response");
        let head = std::str::from_utf8(head).map_err(|_| invalid())?;
        let mut lines = head.split("\r\n");
        let status = lines
            .next()
            .filter(|line| line.starts_with("HTTP/1."))
            .and_then(|line| line.split(' ').nth(1))
            .and_then(|code| code.parse::<u16>().ok())
            .ok_or_else(invalid)?;
        let marked = lines.take_while(|l| !l.is_empty()).any(|line| {
            line.split_once(':').is_some_and(|(name, value)| {
                name.trim().eq_ignore_ascii_case(DIRECT_ACCESS_HEADER)
                    && value.trim().eq_ignore_ascii_case(DIRECT_ACCESS_DENIED)
            })
        });
        Ok(if (status == 403 && marked) || status == 421 {
            Access::Denied
        } else {
            Access::Allowed
        })
    }

    #[cfg(test)]
    mod tests;
}

/// Purges cached Varnish objects for one Route domain on this ingress node's loopback Varnish.
pub fn cache_purge(ctx: &Context, p: &Value) -> Result<Value, orbit_proto::ActionError> {
    let order: orbit_proto::ingress::CachePurge =
        serde_json::from_value(p.clone()).map_err(|e| {
            orbit_proto::ActionError::coded("route.input_invalid", format!("params: {e}"))
        })?;
    let domain = order.domain.trim().to_ascii_lowercase();
    if domain.is_empty()
        || domain.len() > 253
        || !domain
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'.' || b == b'-')
    {
        return Err(orbit_proto::ActionError::coded(
            "route.input_invalid",
            "domain must be a valid hostname",
        ));
    }
    let port = ctx.roles.effective().varnish_port;
    caddy::block_on(purge_at(port, &domain, &order.keys, order.soft))
        .map_err(|e| orbit_proto::ActionError::coded("route.cache_purge_failed", e))?
}

async fn purge_at(
    port: u16,
    domain: &str,
    keys: &[String],
    soft: bool,
) -> Result<Value, orbit_proto::ActionError> {
    let client = orbit_http::hardened_client(Duration::from_secs(5), Duration::from_secs(10))
        .timeout(Duration::from_secs(10))
        .build()
        .map_err(|e| orbit_proto::ActionError::coded("route.cache_purge_failed", e.to_string()))?;
    let method = reqwest::Method::from_bytes(b"PURGE")
        .map_err(|e| orbit_proto::ActionError::coded("route.cache_purge_failed", e.to_string()))?;
    let mut req = client
        .request(method, format!("http://127.0.0.1:{port}/"))
        .header(orbit_proto::ingress::EDGE_CACHE_INTERNAL_PURGE_HEADER, "1")
        .header(orbit_proto::ingress::EDGE_CACHE_SITE_HEADER, domain);
    let cleaned_keys: Vec<&str> = keys
        .iter()
        .map(|k| k.trim())
        .filter(|k| !k.is_empty())
        .collect();
    if !cleaned_keys.is_empty() {
        req = req.header("X-Purge-Keys", cleaned_keys.join(" "));
    }
    if soft {
        req = req.header("X-Purge-Soft", "1");
    }
    let resp = req.send().await.map_err(|e| {
        orbit_proto::ActionError::coded(
            "route.cache_purge_failed",
            format!("varnish at 127.0.0.1:{port} unreachable: {e}"),
        )
    })?;
    let status = resp.status();
    let body = resp.text().await.unwrap_or_default();
    if !status.is_success() {
        return Err(orbit_proto::ActionError::coded(
            "route.cache_purge_failed",
            format!("varnish returned {status}: {}", body.trim()),
        ));
    }
    let parsed: Value = serde_json::from_str(&body).unwrap_or_else(|_| json!({}));
    let purged = parsed
        .get("purged")
        .and_then(Value::as_u64)
        .unwrap_or_default();
    Ok(json!({
        "domain": domain,
        "purged": purged,
        "soft": soft,
        "keys": cleaned_keys,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn params_are_typed() {
        let ok = json!({"sites": [{"id": 1, "domain": "a.orbit", "publication": "private",
            "upstream": "http://127.0.0.1:1"}]});
        assert_eq!(params::<Converge>(&ok).unwrap().sites[0].domain, "a.orbit");
        assert!(params::<Converge>(&json!({})).is_err());
        assert!(params::<Converge>(&json!({"sites": [{"id": 1}]})).is_err());
        assert_eq!(
            params::<Converge>(&json!({"sites": [], "keep": [4]}))
                .unwrap()
                .keep,
            vec![4]
        );
    }

    /// The Hub sends the private Metrics Route with the node's other sites on every route converge.
    #[test]
    fn a_metrics_order_is_read_whole_and_needs_the_hub_it_asks() {
        let order = json!({"sites": [
            {"id": 3, "domain": "metrics.orbit", "publication": "private",
                "upstream": "http://127.0.0.1:13000",
                "authorization": {"hub": "10.44.0.7:8080", "path": "/api/v1/metrics/grafana/authorize"}},
            {"id": 4, "domain": "shop.orbit", "publication": "private", "upstream": "http://127.0.0.1:8001"},
        ], "keep": [9]});
        let read = params::<Converge>(&order).unwrap();
        assert_eq!(read.keep, [9]);
        for site in &read.sites {
            site.check().unwrap();
        }
        assert_eq!(json!(read.sites), order["sites"]);
        let mut unnamed = order;
        unnamed["sites"][0]["authorization"] = json!({"path": "/api/v1/metrics/grafana/authorize"});
        assert!(params::<Converge>(&unnamed).is_err());
    }

    #[tokio::test]
    async fn cache_purge_sends_scoped_internal_purge_headers() {
        use tokio::io::{AsyncBufReadExt as _, AsyncWriteExt as _, BufReader};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = async {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut reader = BufReader::new(&mut stream);
            let mut raw = String::new();
            while !raw.ends_with("\r\n\r\n") {
                assert_ne!(reader.read_line(&mut raw).await.unwrap(), 0);
            }
            let lower = raw.to_ascii_lowercase();
            assert!(raw.starts_with("PURGE / HTTP/1.1"), "{raw}");
            assert!(lower.contains("x-orbit-internal-purge: 1"), "{raw}");
            assert!(lower.contains("x-orbit-cache-site: nckrtl.com"), "{raw}");
            assert!(
                lower.contains("x-purge-keys: entry:/articles overview:articles"),
                "{raw}"
            );
            assert!(lower.contains("x-purge-soft: 1"), "{raw}");
            let body = r#"{"status":"ok","purged":3,"soft":true,"message":"Purged 3 objects"}"#;
            let reply = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{}",
                body.len(),
                body
            );
            stream.write_all(reply.as_bytes()).await.unwrap();
        };
        let keys = vec!["entry:/articles".into(), "overview:articles".into()];
        let (result, ()) = tokio::join!(purge_at(port, "nckrtl.com", &keys, true), server);
        let value = result.unwrap();
        assert_eq!(value["domain"], "nckrtl.com");
        assert_eq!(value["purged"], 3);
        assert_eq!(value["soft"], true);
    }
}
