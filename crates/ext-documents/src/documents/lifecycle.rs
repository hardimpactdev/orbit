use axum::{
    body::Bytes,
    extract::{
        Path, Query,
        rejection::{PathRejection, QueryRejection},
    },
    http::StatusCode,
    response::Response,
};
use laravel::container::Inject;
use orbit_extension::{Host, HostResult};
use serde::{Deserialize, Serialize};

use super::{Data, EntryResponse, Page, PageMeta, entry_path, json, query, resolve_project};
use crate::{
    cleanup,
    entries::{self, ArchiveChange, invalid, positive, transaction},
    s3::ClientService,
    storage::LOCK_KEY,
};

pub(super) async fn search(
    host: Inject<dyn Host>,
    Path(slug): Path<String>,
    filters: Result<Query<entries::Search>, QueryRejection>,
) -> HostResult<Response> {
    let filters = query(filters)?;
    let db = host.database()?;
    let (project, data, next_cursor) = transaction(async {
        let project = resolve_project(&*host, &slug).await?;
        let (data, next_cursor) = entries::search(&db, project.id, filters).await?;
        Ok((project, data, next_cursor))
    })
    .await?;
    let data = data
        .into_iter()
        .map(|entry| EntryResponse::new(entry, &project.slug))
        .collect();
    Ok(json(
        StatusCode::OK,
        Page {
            data,
            meta: PageMeta { next_cursor },
        },
    ))
}

#[derive(Deserialize)]
struct Revision {
    expected_revision: i64,
}

pub(super) async fn archive(
    host: Inject<dyn Host>,
    path: Result<Path<(String, String)>, PathRejection>,
    body: Bytes,
) -> HostResult<Response> {
    set_archive(&*host, path, &body, ArchiveChange::Archive).await
}

pub(super) async fn restore(
    host: Inject<dyn Host>,
    path: Result<Path<(String, String)>, PathRejection>,
    body: Bytes,
) -> HostResult<Response> {
    set_archive(&*host, path, &body, ArchiveChange::Restore).await
}

async fn set_archive(
    host: &dyn Host,
    path: Result<Path<(String, String)>, PathRejection>,
    body: &[u8],
    change: ArchiveChange,
) -> HostResult<Response> {
    let (slug, id) = entry_path(path)?;
    let Revision { expected_revision } =
        serde_json::from_slice(body).map_err(|_| invalid("body", "Supply expected_revision."))?;
    positive("expected_revision", expected_revision)?;
    let db = host.database()?;
    let (project, data) = transaction(async {
        let project = resolve_project(host, &slug).await?;
        let data = entries::set_archive(&db, project.id, id, expected_revision, change).await?;
        Ok((project, data))
    })
    .await?;
    Ok(json(
        StatusCode::OK,
        Data {
            data: EntryResponse::new(data, &project.slug),
        },
    ))
}

#[derive(Serialize)]
struct DestroyResult {
    id: i64,
    removed: bool,
    cleanup_pending: bool,
}

pub(super) async fn destroy(
    host: Inject<dyn Host>,
    http: Inject<ClientService>,
    path: Result<Path<(String, String)>, PathRejection>,
    body: Bytes,
) -> HostResult<Response> {
    let (slug, id) = entry_path(path)?;
    let input: entries::Destroy = serde_json::from_slice(&body)
        .map_err(|_| invalid("body", "Supply expected_revision and optional recursive."))?;
    positive("expected_revision", input.expected_revision)?;
    let db = host.database()?;
    let _lock = host.lock(crate::SLUG, LOCK_KEY).await?;
    let keys = transaction(async {
        let project = resolve_project(&*host, &slug).await?;
        entries::destroy(&db, project.id, id, input).await
    })
    .await?;
    let cleanup_pending = cleanup::drain_keys(&db, &http.0, keys).await.is_err();
    Ok(json(
        StatusCode::OK,
        Data {
            data: DestroyResult {
                id,
                removed: true,
                cleanup_pending,
            },
        },
    ))
}
