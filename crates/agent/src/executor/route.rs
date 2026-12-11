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

use futures::StreamExt as _;
use serde::Deserialize;
use serde_json::{Value, json};
use uuid::Uuid;

use super::Context;
use orbit_caddy::{self as caddy, Applied, Site};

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

/// Verifies each listener using only the installed Fleet Root CA and the requested SNI.
pub fn probe_cluster(ctx: &Context, p: &Value) -> Result<Value, String> {
    use rustls::pki_types::{CertificateDer, ServerName, pem::PemObject};
    use std::sync::Arc;
    use tokio_rustls::TlsConnector;

    let orbit_proto::cluster::Probes { probes } = params(p)?;
    let settings = ctx.roles.effective();
    let pki = settings
        .pki
        .ok_or("pki.no_caddy: no Fleet Root CA on the Router")?;
    let root = CertificateDer::from_pem_slice(pki.root.as_bytes())
        .map_err(|_| "pki.certificate_invalid: invalid Fleet Root CA")?;
    let mut roots = rustls::RootCertStore::empty();
    roots
        .add(root)
        .map_err(|_| "pki.certificate_invalid: invalid Fleet Root CA")?;
    #[expect(
        deprecated,
        reason = "Use the same ring provider as the agent's database clients"
    )]
    let provider = rustls::crypto::ring::default_provider();
    let config = rustls::ClientConfig::builder_with_provider(Arc::new(provider))
        .with_safe_default_protocol_versions()
        .map_err(|_| "pki.certificate_invalid: cannot configure TLS")?
        .with_root_certificates(roots)
        .with_no_client_auth();
    let client = TlsConnector::from(Arc::new(config));
    caddy::block_on(async {
        let count = probes.len();
        let checks = futures::stream::iter(probes)
            .map(|probe| {
                let client = &client;
                async move {
                    let name = ServerName::try_from(probe.domain.clone())
                        .map_err(|_| "route.input_invalid: invalid probe name")?;
                    let mut refused = None;
                    let probed = tokio::time::timeout(Duration::from_secs(8), async {
                        loop {
                            let stream = tokio::net::TcpStream::connect(&probe.address).await?;
                            let source = stream.local_addr()?.ip().to_canonical();
                            if !probe.allowed_sources.is_empty()
                                && !probe.allowed_sources.contains(&source)
                            {
                                return Err(std::io::Error::other(format!(
                                    "the Router uses {source}, which is outside its recorded LAN and WireGuard addresses"
                                )));
                            }
                            match client.connect(name.clone(), stream).await {
                                Ok(_) => return Ok::<_, std::io::Error>(()),
                                // Caddy obtains a newly served name's certificate just after the load, never
                                // during a handshake: try again until it holds one.
                                Err(error) => {
                                    refused = Some(error);
                                    tokio::time::sleep(Duration::from_millis(250)).await;
                                }
                            }
                        }
                    })
                    .await;
                    let fail = |why: String| {
                        format!(
                            "route.probe_failed: {} at {}: {why}",
                            probe.domain, probe.address
                        )
                    };
                    match probed {
                        Ok(result) => result.map_err(|e| fail(e.to_string())),
                        Err(_) => Err(match refused {
                            Some(error) => fail(error.to_string()),
                            None => format!(
                                "route.probe_failed: {} at {} timed out",
                                probe.domain, probe.address
                            ),
                        }),
                    }
                }
            })
            .buffer_unordered(16);
        tokio::pin!(checks);
        while let Some(result) = checks.next().await {
            result?;
        }
        Ok(json!({"probed": count}))
    })?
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
