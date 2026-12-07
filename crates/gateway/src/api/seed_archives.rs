//! `POST /seed-archives`: takes a seed archive, an Incus export of a container that becomes a Project's default
//! (`seed_archive` on `POST /instances`), and keeps it in the transfer object store, where the agent that creates the
//! default reads it. The body is the archive itself; the answer is its name, SHA-256 and size. The archive leaves the
//! store once a create that imported it succeeded ([`delete`]; agents may only read it), or after a day.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_nats::jetstream::{self, object_store};
use axum::{body::Body, http::StatusCode, response::IntoResponse, response::Response};
use futures::StreamExt as _;
use laravel::{container::Inject, routing::Router};
use serde_json::json;
use sha2::{Digest, Sha256};
use tokio_util::io::StreamReader;

use super::{ApiError, ApiResult, data};
use crate::AppState;
use crate::api::instances::SEED_ARCHIVE_LIMIT;

/// An archive nobody imported leaves the store after a day, as an abandoned transfer does.
const MAX_AGE: Duration = Duration::from_secs(24 * 60 * 60);

pub fn routes(route: &mut Router) {
    route.post("/seed-archives", upload);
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

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

async fn store(
    client: &async_nats::Client,
    name: String,
) -> Result<object_store::ObjectStore, String> {
    let js = jetstream::new(client.clone());
    if let Ok(store) = js.get_object_store(&name).await {
        return Ok(store);
    }
    js.create_object_store(object_store::Config {
        bucket: name,
        description: Some("Orbit Instance transfers".into()),
        max_age: MAX_AGE,
        ..Default::default()
    })
    .await
    .map_err(|e| format!("transfer bucket: {e}"))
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
    let mut chunks = Box::pin(body.into_data_stream().map(move |chunk| {
        let chunk = chunk.map_err(std::io::Error::other)?;
        counted
            .lock()
            .expect("the tally lock is not poisoned")
            .take(&chunk)?;
        Ok::<_, std::io::Error>(chunk)
    }));
    // The first chunk before any NATS work: an empty body is refused at once.
    let first = match chunks.next().await {
        None => None,
        Some(Err(e)) => return Err(refused(&e)),
        Some(Ok(c)) if c.is_empty() => None,
        Some(Ok(c)) => Some(c),
    };
    let Some(first) = first else {
        return Err(ApiError::validation("body: the seed archive is empty"));
    };
    let stream = futures::stream::once(async move { Ok::<_, std::io::Error>(first) }).chain(chunks);
    let mut reader = StreamReader::new(Box::pin(stream));
    let name = format!("seed-{}", uuid::Uuid::new_v4().simple());
    let bucket = orbit_proto::subject::transfer_bucket(&state.subject_prefix);
    let store = store(&state.nats, bucket)
        .await
        .map_err(|e| unavailable(&e))?;
    if let Err(e) = store.put(name.as_str(), &mut reader).await {
        let _ = store.delete(&name).await;
        let text = e.to_string();
        if text.contains("seed_archive.too_large") {
            return Err(too_large());
        }
        return Err(unavailable(&text));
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

/// Deletes seed archive `name` from the transfer store after the create that imported it succeeded. A failure only
/// logs: the store's age limit takes the archive after a day.
pub(crate) async fn delete(state: &AppState, name: &str) {
    let bucket = orbit_proto::subject::transfer_bucket(&state.subject_prefix);
    let deleted = match store(&state.nats, bucket).await {
        Ok(store) => store.delete(name).await.map_err(|e| e.to_string()),
        Err(e) => Err(e),
    };
    if let Err(err) = deleted {
        tracing::warn!(%err, %name, "delete seed archive; it expires in a day");
    }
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
        ApiError::validation("body: the seed archive could not be read")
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
