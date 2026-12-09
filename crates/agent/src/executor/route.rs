//! The node's Routes, served by its Caddy through the admin socket ([`crate::caddy`]).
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
use crate::caddy::{self, Applied, Site};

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
    let applied = caddy::block_on(caddy::node(&ctx.roles).reconcile(sites, &keep))??;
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
    let caddy = caddy::node(&ctx.roles);
    let applied = caddy::block_on(async {
        let Some(check) = check else {
            return caddy.change_sites(sites, &remove, None).await;
        };
        let client = ingress_client()?;
        verify_upstreams(&client, &sites).await?;
        let applied = caddy
            .change_sites(sites.clone(), &remove, Some(check))
            .await?;
        verify_public_cutover(&client, &sites, check).await?;
        caddy.change_sites(sites, &[], None).await?;
        Ok(applied)
    })??;
    Ok(answer(applied, &ids))
}

/// Saves a Cluster's routing and source rules alongside the node's ordinary Routes.
pub fn configure_cluster(ctx: &Context, p: &Value) -> Result<Value, String> {
    let config: orbit_proto::cluster::Configure = params(p)?;
    let caddy = caddy::node(&ctx.roles);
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
                    tokio::time::timeout(Duration::from_secs(8), async {
                        let stream = tokio::net::TcpStream::connect(&probe.address).await?;
                        let source = stream.local_addr()?.ip().to_canonical();
                    if !probe.allowed_sources.is_empty() && !probe.allowed_sources.contains(&source) {
                        return Err(std::io::Error::other(format!("the Router uses {source}, which is outside its recorded LAN and WireGuard addresses")));
                    }
                    client.connect(name, stream).await?;
                        Ok::<_, std::io::Error>(())
                    })
                    .await
                    .map_err(|_| {
                        format!(
                            "route.probe_failed: {} at {} timed out",
                            probe.domain, probe.address
                        )
                    })?
                    .map_err(|e| {
                        format!(
                            "route.probe_failed: {} at {}: {e}",
                            probe.domain, probe.address
                        )
                    })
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

fn ingress_client() -> Result<reqwest::Client, String> {
    if rustls::crypto::CryptoProvider::get_default().is_none() {
        // Another thread may install the same process-wide provider first.
        #[expect(
            deprecated,
            reason = "Use the same ring provider as the agent's database clients"
        )]
        let _ = rustls::crypto::ring::default_provider().install_default();
    }
    reqwest::Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(Duration::from_secs(5))
        .build()
        .map_err(|_| "could not start the public ingress check".into())
}

async fn verify_upstreams(client: &reqwest::Client, sites: &[Site]) -> Result<(), String> {
    let checks = async {
        let mut results = futures::stream::iter(sites)
            .map(|site| async move {
                site.check()?;
                let upstream = site
                    .upstream
                    .as_ref()
                    .ok_or("ingress needs a proxy upstream")?;
                client
                    .head(upstream)
                    .header(reqwest::header::HOST, &site.domain)
                    .send()
                    .await
                    .map_err(|_| {
                        format!("ingress cannot reach the upstream for {}", site.domain)
                    })?;
                Ok::<(), String>(())
            })
            .buffer_unordered(16);
        while let Some(result) = results.next().await {
            result?;
        }
        Ok(())
    };
    tokio::time::timeout(Duration::from_secs(15), checks)
        .await
        .map_err(|_| "ingress upstream checks timed out".to_owned())?
}

/// Wait for public HTTPS to reach the staging configuration before the Gateway retires the source.
/// Public DNS and upstream load balancers have no local change events to subscribe to.
async fn verify_public_cutover(
    client: &reqwest::Client,
    sites: &[Site],
    check: Uuid,
) -> Result<(), String> {
    let marker = check.to_string();
    let mut interval = tokio::time::interval(Duration::from_secs(5));
    let finished = async {
        loop {
            interval.tick().await;
            super::cancellation::checkpoint().map_err(|error| error.to_string())?;
            let reached: Vec<bool> = futures::stream::iter(sites)
                .map(|site| {
                    let marker = &marker;
                    async move {
                        let path = caddy::build::ingress_check_path(check);
                        let answer = client
                            .get(format!("https://{}{path}", site.domain))
                            .header(reqwest::header::CACHE_CONTROL, "no-cache")
                            .send()
                            .await;
                        answer.is_ok_and(|r| {
                            r.status() == reqwest::StatusCode::NO_CONTENT
                                && r.headers()
                                    .get(caddy::build::INGRESS_CHECK_HEADER)
                                    .is_some_and(|h| h == marker.as_str())
                        })
                    }
                })
                .buffer_unordered(16)
                .collect()
                .await;
            if reached.into_iter().all(|ok| ok) {
                return Ok(());
            }
        }
    };
    tokio::time::timeout(orbit_proto::INGRESS_CUTOVER_TIMEOUT, finished)
        .await
        .map_err(|_| {
            "ingress.cutover_unverified: public HTTPS did not reach the destination".to_owned()
        })?
}

#[cfg(test)]
mod tests {
    use super::*;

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
        let client = ingress_client().unwrap();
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
        tokio::try_join!(verify_upstreams(&client, &sites), reply).unwrap();
    }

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
}
