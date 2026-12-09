use std::{collections::BTreeSet, time::Duration};

use futures::future::try_join_all;
use orbit_extension::{HostResult, Refusal};
use orbit_proto::dependencies::{Ecosystem, Package};
use reqwest::Client;
use serde::{Deserialize, Serialize};

const DEFAULT_URL: &str = "https://api.osv.dev/v1/querybatch";
const BATCH_SIZE: usize = 500;
const MAX_PAGES: usize = 10;
const MAX_BATCH_BYTES: usize = 2 * 1024 * 1024;

#[derive(Clone, Debug)]
pub(super) struct AdvisoryUrl(String);

impl AdvisoryUrl {
    pub(super) fn from_env(env: &laravel::config::Env) -> Self {
        Self(
            env.get("ORBIT_FACTORY_OSV_QUERY_URL")
                .unwrap_or_else(|| DEFAULT_URL.to_owned()),
        )
    }
}

#[derive(Serialize)]
struct QueryBatch<'a> {
    queries: &'a [Query],
}

#[derive(Serialize)]
struct Query {
    package: Identity,
    version: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    page_token: Option<String>,
}

#[derive(Serialize)]
struct Identity {
    ecosystem: &'static str,
    name: String,
}

impl Query {
    fn new(package: &Package) -> Option<Self> {
        let version = package
            .version
            .strip_prefix('v')
            .unwrap_or(&package.version);
        // Composer locks may pin branch aliases (dev-main, 2.x-dev) instead of releases.
        if !version.starts_with(|c: char| c.is_ascii_digit())
            || version.ends_with("-dev")
            || version
                .split('.')
                .any(|part| part.eq_ignore_ascii_case("x"))
        {
            return None;
        }
        let ecosystem = match package.ecosystem {
            Ecosystem::Composer => "Packagist",
            Ecosystem::Npm => "npm",
            Ecosystem::Cargo => "crates.io",
        };
        Some(Self {
            package: Identity {
                ecosystem,
                name: package.name.clone(),
            },
            version: version.to_owned(),
            page_token: None,
        })
    }
}

#[derive(Deserialize)]
struct BatchResult {
    results: Vec<Matches>,
}

#[derive(Deserialize)]
struct Matches {
    #[serde(default)]
    vulns: Vec<Vulnerability>,
    next_page_token: Option<String>,
}

#[derive(Deserialize)]
struct Vulnerability {
    id: String,
}

fn unavailable() -> Refusal {
    Refusal::new(
        502,
        "dependencies.advisories_unavailable",
        "Could not read the vulnerability advisories.",
    )
}

/// Returns advisory IDs in package order. OSV matches the exact locked package version.
pub(super) async fn lookup(packages: &[Package]) -> HostResult<Vec<Option<BTreeSet<String>>>> {
    let config = laravel::config();
    let url = config
        .get::<AdvisoryUrl>()
        .map_or(DEFAULT_URL, |url| url.0.as_str());
    lookup_at(url, packages).await
}

async fn lookup_at(url: &str, packages: &[Package]) -> HostResult<Vec<Option<BTreeSet<String>>>> {
    let mut matched = vec![None; packages.len()];
    let queries: Vec<_> = packages
        .iter()
        .enumerate()
        .filter_map(|(index, package)| Some((index, Query::new(package)?)))
        .collect();
    if queries.is_empty() {
        return Ok(matched);
    }

    laravel_core::tls::install_crypto_provider();
    let client = Client::builder()
        .user_agent("orbit-gateway")
        .timeout(Duration::from_secs(8))
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .map_err(|_| unavailable())?;
    let mut queries = queries.into_iter().peekable();
    while queries.peek().is_some() {
        let work = (0..4).map_while(|_| {
            let batch: Vec<_> = queries.by_ref().take(BATCH_SIZE).collect();
            (!batch.is_empty()).then(|| query_batch(&client, url, batch))
        });
        for (index, ids) in try_join_all(work).await?.into_iter().flatten() {
            matched[index] = Some(ids);
        }
    }
    Ok(matched)
}

async fn query_batch(
    client: &Client,
    url: &str,
    queries: Vec<(usize, Query)>,
) -> HostResult<Vec<(usize, BTreeSet<String>)>> {
    let (indices, mut queries): (Vec<_>, Vec<_>) = queries.into_iter().unzip();
    let mut pending = (0..indices.len()).collect::<Vec<_>>();
    let mut ids = vec![BTreeSet::new(); indices.len()];
    for _ in 0..MAX_PAGES {
        let mut response = client
            .post(url)
            .json(&QueryBatch { queries: &queries })
            .send()
            .await
            .map_err(|_| unavailable())?;
        if !response.status().is_success() {
            return Err(unavailable());
        }
        let mut bytes = Vec::new();
        while let Some(chunk) = response.chunk().await.map_err(|_| unavailable())? {
            if chunk.len() > MAX_BATCH_BYTES - bytes.len() {
                return Err(unavailable());
            }
            bytes.extend(chunk);
        }
        let result: BatchResult = serde_json::from_slice(&bytes).map_err(|_| unavailable())?;
        if result.results.len() != queries.len() {
            return Err(unavailable());
        }
        let mut next = Vec::new();
        let mut next_pending = Vec::new();
        for ((slot, mut query), matches) in pending.into_iter().zip(queries).zip(result.results) {
            ids[slot].extend(matches.vulns.into_iter().map(|v| v.id));
            if let Some(token) = matches.next_page_token {
                query.page_token = Some(token);
                next.push(query);
                next_pending.push(slot);
            }
        }
        if next.is_empty() {
            return Ok(indices.into_iter().zip(ids).collect());
        }
        pending = next_pending;
        queries = next;
    }
    Err(unavailable())
}

#[cfg(test)]
mod tests {
    use axum::{Json, Router, routing::post};
    use serde_json::{Value, json};

    use super::*;

    #[tokio::test]
    async fn matches_advisories_to_exact_versions_across_pages() {
        let router = Router::new().route(
            "/",
            post(|Json(body): Json<Value>| async move {
                let queries = body["queries"].as_array().expect("query batch");
                let missing =
                    json!({"package":{"ecosystem":"npm","name":"example"},"version":"2.0.0"});
                let mut vulnerable =
                    json!({"package":{"ecosystem":"npm","name":"example"},"version":"1.0.0"});
                let results = match queries.len() {
                    2 => {
                        assert_eq!(queries, &[vulnerable, missing]);
                        json!([{"vulns":[{"id":"GHSA-1"}],"next_page_token":"next"},{}])
                    }
                    1 => {
                        vulnerable["page_token"] = json!("next");
                        assert_eq!(queries, &[vulnerable]);
                        json!([{"vulns":[{"id":"GHSA-2"},{"id":"GHSA-1"}]}])
                    }
                    _ => panic!("unexpected batch"),
                };
                Json(json!({"results":results}))
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("advisory fixture listener");
        let url = format!(
            "http://{}",
            listener.local_addr().expect("listener address")
        );
        let server = tokio::spawn(async move {
            axum::serve(listener, router)
                .await
                .expect("advisory fixture server");
        });
        let packages = [
            Package {
                ecosystem: Ecosystem::Npm,
                name: "example".into(),
                version: "1.0.0".into(),
            },
            Package {
                ecosystem: Ecosystem::Composer,
                name: "vendor/package".into(),
                version: "dev-main".into(),
            },
            Package {
                ecosystem: Ecosystem::Npm,
                name: "example".into(),
                version: "2.0.0".into(),
            },
        ];
        let result = lookup_at(&url, &packages)
            .await
            .expect("advisory fixture matches");
        assert_eq!(
            result,
            [
                Some(BTreeSet::from(["GHSA-1".into(), "GHSA-2".into()])),
                None,
                Some(BTreeSet::new())
            ]
        );
        server.abort();
    }
}
