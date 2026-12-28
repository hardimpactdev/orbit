//! `POST /seed-archives`: takes a seed archive, an Incus export of a container that becomes a Project's default
//! (`seed_archive` on `POST /instances`), and keeps it in the Hub's artifact store, where no node may read it. The create
//! names the node, and hands the archive to that one alone ([`crate::objects::hand_over_seed`]). The body is the archive itself; the answer is its name, SHA-256 and size. The archive leaves the store once a
//! create imported it, or after a day.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::{body::Body, http::StatusCode, response::IntoResponse, response::Response};
use futures::StreamExt as _;
use laravel::{
    container::Inject,
    http::middleware::{LimitBody, Timeout},
};
use serde_json::json;
use sha2::{Digest, Sha256};
use tokio::io::AsyncReadExt as _;
use tokio_util::io::StreamReader;

use super::{ApiError, ApiResult, data};
use crate::AppState;
use crate::api::instances::SEED_ARCHIVE_LIMIT;

pub fn routes(route: &mut super::Api<'_>) {
    // The stream applies the archive size limit without buffering the request.
    route
        .post("seed:archive:create", "/seed-archives", upload)
        .middleware(LimitBody::none())
        .middleware(Timeout::after(Duration::from_secs(3600)));
    route.http_only("seed:archive:create");
}

/// What the upload counted while it streamed.
#[derive(Default)]
struct Tally {
    hash: Sha256,
    bytes: u64,
}

impl Tally {
    /// Counts one chunk; fails once the archive passes the limit.
    fn take(&mut self, chunk: &[u8]) -> std::io::Result<()> {
        self.bytes += chunk.len() as u64;
        if self.bytes > SEED_ARCHIVE_LIMIT {
            return Err(std::io::Error::other("seed_archive.too_large"));
        }
        self.hash.update(chunk);
        Ok(())
    }
}

pub(super) fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

fn unavailable(e: &str) -> ApiError {
    tracing::error!(err = %e, "seed archive upload");
    ApiError::new(
        StatusCode::SERVICE_UNAVAILABLE,
        "seed_archive.store_unavailable",
        "the archive could not be stored",
    )
}

async fn upload(state: Inject<AppState>, body: Body) -> ApiResult<Response> {
    let tally = Arc::new(Mutex::new(Tally::default()));
    let counted = Arc::clone(&tally);
    let chunks = body.into_data_stream().map(move |chunk| {
        let chunk = chunk.map_err(std::io::Error::other)?;
        counted
            .lock()
            .expect("the tally lock is not poisoned")
            .take(&chunk)?;
        Ok::<_, std::io::Error>(chunk)
    });
    let mut reader = StreamReader::new(Box::pin(chunks));
    // Incus validates the whole archive at import. Reject unrecognized formats before occupying the store.
    let mut prefix = [0; 262];
    let mut size = 0;
    while size < prefix.len() {
        let read = reader
            .read(&mut prefix[size..])
            .await
            .map_err(|e| refused(&e))?;
        if read == 0 {
            break;
        }
        size += read;
    }
    if size == 0 {
        return Err(ApiError::validation("body", "the seed archive is empty"));
    }
    if !archive_header(&prefix[..size]) {
        return Err(ApiError::validation(
            "body",
            "expected an Incus backup archive",
        ));
    }
    let mut reader = (&prefix[..size]).chain(reader);
    let name = format!("seed-{}", uuid::Uuid::new_v4().simple());
    let place = crate::objects::Place::SeedArchives;
    let kind = crate::bulk::Kind::SeedArchive;
    let stored = state
        .artifacts
        .put(place, &name, kind, &mut reader, SEED_ARCHIVE_LIMIT);
    if let Err(error) = stored.await {
        if tally.lock().expect("the tally lock is not poisoned").bytes > SEED_ARCHIVE_LIMIT {
            return Err(too_large());
        }
        return Err(unavailable(&error.to_string()));
    }
    let (sha256, bytes) = {
        let t = tally.lock().expect("the tally lock is not poisoned");
        (hex(&t.hash.clone().finalize()), t.bytes)
    };
    Ok((
        StatusCode::CREATED,
        data(json!({"name": name, "sha256": sha256, "bytes": bytes})),
    )
        .into_response())
}

/// Tar and the compressed archive formats recognized by Incus's backup importer.
fn archive_header(prefix: &[u8]) -> bool {
    prefix.get(257..262) == Some(b"ustar")
        || prefix.get(1..5) == Some(b"7zXZ")
        || [
            b"BZ".as_slice(),
            b"\x1f\x8b",
            b"\x5d\x00\x00",
            b"\x28\xb5\x2f\xfd",
            b"\x04\x22\x4d\x18",
            b"hsqs",
        ]
        .iter()
        .any(|magic| prefix.starts_with(magic))
}

fn too_large() -> ApiError {
    ApiError::new(
        StatusCode::PAYLOAD_TOO_LARGE,
        "seed_archive.too_large",
        format!("a seed archive holds at most {SEED_ARCHIVE_LIMIT} bytes"),
    )
}

fn refused(e: &std::io::Error) -> ApiError {
    if e.to_string().contains("seed_archive.too_large") {
        too_large()
    } else {
        ApiError::validation("body", "the seed archive could not be read")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_tally_hashes_and_bounds_what_streams() {
        let mut t = Tally::default();
        t.take(b"a").unwrap();
        t.take(b"bc").unwrap();
        assert_eq!(t.bytes, 3);
        assert_eq!(
            hex(&t.hash.clone().finalize()),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        let mut full = Tally {
            bytes: SEED_ARCHIVE_LIMIT,
            ..Tally::default()
        };
        assert!(full.take(b"x").is_err());
    }
}
