//! The public advisory feeds as a server that a test starts, which records every request it gets.

use std::{
    collections::BTreeMap,
    io::{Cursor, Write as _},
    path::Path,
    sync::{Arc, Mutex, MutexGuard, PoisonError},
};

use axum::{
    Router,
    body::{Body, Bytes},
    extract::State,
    http::{HeaderMap, Method, StatusCode, Uri, header},
    response::{IntoResponse as _, Response},
};
use futures::{StreamExt as _, stream};
use orbit_proto::advisories::Catalog;
use serde_json::{Value, json};
use sha2::{Digest as _, Sha256};
use zip::{ZipWriter, write::SimpleFileOptions};

use super::{Store, catalog::osv_name};

/// One request as it arrived.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Request {
    pub method: String,
    pub uri: String,
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
}

/// What a feed does in place of an answer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Failure {
    /// It answers 503.
    Refused,
    /// The connection ends in the middle of the archive.
    Interrupted,
    /// What it sends whole is no archive.
    Garbled,
    /// It sends half of the archive and then nothing more.
    Stalled,
}

#[derive(Default)]
struct Published {
    archives: BTreeMap<String, Vec<u8>>,
    failure: Option<Failure>,
    /// The one feed that fails. All of them do without one.
    failing: Option<String>,
    requests: Vec<Request>,
}

/// The server. It ends with the runtime of the test.
pub struct Feeds {
    pub origin: String,
    published: Arc<Mutex<Published>>,
}

impl Feeds {
    /// Starts a server whose feeds each have one advisory, for a package that nobody has.
    pub async fn start() -> Self {
        let published = Arc::<Mutex<Published>>::default();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("a local port is free");
        let origin = format!(
            "http://{}",
            listener.local_addr().expect("the listener is bound")
        );
        let router = Router::new()
            .fallback(answer)
            .with_state(Arc::clone(&published));
        tokio::spawn(async move {
            axum::serve(listener, router)
                .await
                .expect("the feeds are served")
        });
        let feeds = Self { origin, published };
        for catalog in Catalog::ALL {
            feeds.publish(catalog, &[]);
        }
        feeds
    }

    /// An agent's store in `folder` that reads from here.
    pub fn store(&self, folder: &Path) -> Store {
        Store::at(folder.join("advisories"), &self.origin)
    }

    /// Publishes a new archive of `catalog` with `advisories`, and the one for a package that nobody has. For
    /// [`Catalog::KnownExploited`] each of them is [`exploited`].
    pub fn publish(&self, catalog: impl Into<Catalog>, advisories: &[Value]) {
        let catalog = catalog.into();
        let archive = match catalog {
            Catalog::KnownExploited => {
                let filler = exploited("CVE-1999-0000", "2021-11-03");
                let all: Vec<_> = advisories.iter().chain([&filler]).collect();
                json!({"title": "A synthetic catalog", "vulnerabilities": all})
                    .to_string()
                    .into_bytes()
            }
            _ => archive(catalog, advisories),
        };
        self.published()
            .archives
            .insert(path(catalog).to_owned(), archive);
    }

    /// Writes what is published to its place in a mirror under `folder`.
    pub fn save(&self, folder: &Path) {
        for (path, archive) in &self.published().archives {
            let path = folder.join(path.trim_start_matches('/'));
            let parent = path.parent().expect("an archive is in a folder");
            std::fs::create_dir_all(parent).expect("the folder can be made");
            std::fs::write(path, archive).expect("the archive can be written");
        }
    }

    /// Every feed fails like that from here on, or answers again.
    pub fn fail(&self, failure: Option<Failure>) {
        let mut published = self.published();
        published.failure = failure;
        published.failing = None;
    }

    /// The feed of `catalog` fails like that from here on, and the others answer.
    pub fn fail_only(&self, catalog: impl Into<Catalog>, failure: Failure) {
        let mut published = self.published();
        published.failure = Some(failure);
        published.failing = Some(path(catalog.into()).to_owned());
    }

    /// How many requests came since the last call of [`Self::requests`].
    pub fn requests_so_far(&self) -> usize {
        self.published().requests.len()
    }

    /// Every request since the last call of this, in the order of arrival.
    pub fn requests(&self) -> Vec<Request> {
        std::mem::take(&mut self.published().requests)
    }

    fn published(&self) -> MutexGuard<'_, Published> {
        self.published
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }
}

/// Where a mirror has each catalog.
pub fn path(catalog: Catalog) -> &'static str {
    match catalog {
        Catalog::Composer => "/Packagist/all.zip",
        Catalog::Npm => "/npm/all.zip",
        Catalog::Cargo => "/crates.io/all.zip",
        Catalog::Debian => "/Debian/all.zip",
        Catalog::Ubuntu => "/Ubuntu/osv-all.tar.xz",
        Catalog::KnownExploited => "/known_exploited_vulnerabilities.json",
    }
}

fn archive(catalog: Catalog, advisories: &[Value]) -> Vec<u8> {
    let filler = advisory(
        "GHSA-filler",
        catalog,
        "orbit-fixture/filler",
        &json!([{"introduced": "0"}]),
    );
    let files = advisories.iter().chain([&filler]).enumerate();
    let files = files.map(|(index, advisory)| (format!("{index}.json"), advisory.to_string()));
    if catalog == Catalog::Ubuntu {
        let options = lzma_rust2::XzOptions::with_preset(0);
        let archive =
            lzma_rust2::XzWriter::new(Vec::new(), options).expect("an archive in memory begins");
        let mut archive = tar::Builder::new(archive);
        for (name, text) in files {
            let mut header = tar::Header::new_gnu();
            header.set_size(text.len() as u64);
            header.set_mode(0o644);
            archive
                .append_data(&mut header, format!("osv/cve/{name}"), text.as_bytes())
                .expect("an archive in memory takes a file");
        }
        let archive = archive.into_inner().expect("an archive in memory ends");
        return archive.finish().expect("an archive in memory ends");
    }
    let mut archive = ZipWriter::new(Cursor::new(Vec::new()));
    for (name, text) in files {
        archive
            .start_file(name, SimpleFileOptions::default())
            .expect("an archive in memory takes a file");
        archive
            .write_all(text.as_bytes())
            .expect("an archive in memory takes bytes");
    }
    archive
        .finish()
        .expect("an archive in memory ends")
        .into_inner()
}

/// An entry of the catalog of what is exploited.
pub fn exploited(cve: &str, added_on: &str) -> Value {
    json!({"cveID": cve, "dateAdded": added_on, "vulnerabilityName": "A synthetic entry"})
}

/// An advisory in the OSV format that affects one range of a package. For a distribution that is of Debian 12
/// or Ubuntu 24.04.
pub fn advisory(id: &str, catalog: impl Into<Catalog>, package: &str, events: &Value) -> Value {
    let catalog = catalog.into();
    let (kind, ecosystem) = match catalog {
        Catalog::Npm | Catalog::Cargo => ("SEMVER", osv_name(catalog).to_owned()),
        Catalog::Debian => ("ECOSYSTEM", "Debian:12".to_owned()),
        Catalog::Ubuntu => ("ECOSYSTEM", "Ubuntu:24.04:LTS".to_owned()),
        _ => ("ECOSYSTEM", osv_name(catalog).to_owned()),
    };
    json!({
        "schema_version": "1.7.0",
        "id": id,
        "summary": "A synthetic advisory",
        "affected": [{
            "package": {"ecosystem": ecosystem, "name": package},
            "ranges": [{"type": kind, "events": events}],
        }],
    })
}

async fn answer(
    State(published): State<Arc<Mutex<Published>>>,
    method: Method,
    uri: Uri,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let mut published = published.lock().unwrap_or_else(PoisonError::into_inner);
    let text = |value: &header::HeaderValue| String::from_utf8_lossy(value.as_bytes()).into_owned();
    published.requests.push(Request {
        method: method.to_string(),
        uri: uri.to_string(),
        headers: headers
            .iter()
            .map(|(name, value)| (name.to_string(), text(value)))
            .collect(),
        body: body.to_vec(),
    });
    let name = uri.path();
    let Some(archive) = published.archives.get(name) else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let etag = format!("\"{:x}\"", Sha256::digest(archive));
    let failing = published.failing.as_deref();
    let failure = published
        .failure
        .filter(|_| failing.is_none_or(|failing| name == failing));
    match failure {
        Some(Failure::Refused) => return StatusCode::SERVICE_UNAVAILABLE.into_response(),
        Some(Failure::Interrupted) => {
            let half = Bytes::copy_from_slice(&archive[..archive.len() / 2]);
            let parts = [Ok(half), Err(std::io::Error::other("cut off"))];
            return (
                [(header::CONTENT_LENGTH, archive.len())],
                Body::from_stream(stream::iter(parts)),
            )
                .into_response();
        }
        Some(Failure::Stalled) => {
            let half = Bytes::copy_from_slice(&archive[..archive.len() / 2]);
            let rest = stream::pending::<std::io::Result<Bytes>>();
            let parts = stream::iter([Ok(half)]).chain(rest);
            return (
                [(header::CONTENT_LENGTH, archive.len())],
                Body::from_stream(parts),
            )
                .into_response();
        }
        Some(Failure::Garbled) => return "no archive".into_response(),
        None => {}
    }
    if headers.get(header::IF_NONE_MATCH).map(text) == Some(etag.clone()) {
        return StatusCode::NOT_MODIFIED.into_response();
    }
    let headers = [
        (header::ETAG, etag),
        (
            header::LAST_MODIFIED,
            "Fri, 01 Jan 2027 00:49:36 GMT".to_owned(),
        ),
    ];
    (headers, archive.clone()).into_response()
}
