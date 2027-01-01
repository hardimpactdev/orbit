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
use orbit_proto::dependencies::Ecosystem;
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
        for ecosystem in Ecosystem::ALL {
            feeds.publish(ecosystem, &[]);
        }
        feeds
    }

    /// An agent's store in `folder` that reads from here.
    pub fn store(&self, folder: &Path) -> Store {
        Store::at(folder.join("advisories"), &self.origin)
    }

    /// Publishes a new archive of `ecosystem` with `advisories`, and the one for a package that nobody has.
    pub fn publish(&self, ecosystem: Ecosystem, advisories: &[Value]) {
        let filler = advisory(
            "GHSA-filler",
            ecosystem,
            "orbit-fixture/filler",
            &json!([{"introduced": "0"}]),
        );
        let mut archive = ZipWriter::new(Cursor::new(Vec::new()));
        for (index, advisory) in advisories.iter().chain([&filler]).enumerate() {
            archive
                .start_file(format!("{index}.json"), SimpleFileOptions::default())
                .expect("an archive in memory takes a file");
            archive
                .write_all(advisory.to_string().as_bytes())
                .expect("an archive in memory takes bytes");
        }
        let archive = archive
            .finish()
            .expect("an archive in memory ends")
            .into_inner();
        self.published()
            .archives
            .insert(osv_name(ecosystem).to_owned(), archive);
    }

    /// Every feed fails like that from here on, or answers again.
    pub fn fail(&self, failure: Option<Failure>) {
        let mut published = self.published();
        published.failure = failure;
        published.failing = None;
    }

    /// The feed of `ecosystem` fails like that from here on, and the others answer.
    pub fn fail_only(&self, ecosystem: Ecosystem, failure: Failure) {
        let mut published = self.published();
        published.failure = Some(failure);
        published.failing = Some(osv_name(ecosystem).to_owned());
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

/// An advisory in the OSV format that affects one range of a package.
pub fn advisory(id: &str, ecosystem: Ecosystem, package: &str, events: &Value) -> Value {
    let kind = match ecosystem {
        Ecosystem::Composer => "ECOSYSTEM",
        Ecosystem::Npm | Ecosystem::Cargo => "SEMVER",
    };
    json!({
        "schema_version": "1.7.0",
        "id": id,
        "summary": "A synthetic advisory",
        "affected": [{
            "package": {"ecosystem": osv_name(ecosystem), "name": package},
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
    let name = uri.path().strip_prefix('/');
    let name = name.and_then(|path| path.strip_suffix("/all.zip"));
    let Some(archive) = name.and_then(|name| published.archives.get(name)) else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let etag = format!("\"{:x}\"", Sha256::digest(archive));
    let failing = published.failing.as_deref();
    let failure = published
        .failure
        .filter(|_| failing.is_none_or(|failing| name == Some(failing)));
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
