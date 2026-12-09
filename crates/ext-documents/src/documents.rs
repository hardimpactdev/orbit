//! Project Document HTTP handlers, shared with the Gateway's MCP dispatcher.

use axum::{
    Extension, Json,
    body::{Body, Bytes, to_bytes},
    extract::{
        Path, Query, Request,
        rejection::{PathRejection, QueryRejection},
    },
    http::{HeaderMap, StatusCode, header},
    response::{IntoResponse as _, Response},
};
use base64::{Engine as _, engine::general_purpose::STANDARD};
use futures::stream;
use laravel::{container::Inject, db::Connection};
use orbit_extension::{Api, Caller, Host, HostResult, Refusal};
use percent_encoding::{NON_ALPHANUMERIC, utf8_percent_encode};
use serde::{Deserialize, Serialize};
use sha2::{Digest as _, Sha256};
use uuid::Uuid;

use crate::{
    cleanup,
    entries::{
        self, Entry, InitialVersion, Kind, NewEntry, Version, invalid, positive, transaction,
    },
    s3::{ClientService, S3, Unavailable},
    storage::{Config, LOCK_KEY},
};

const MAX_BYTES: usize = 10 * 1024 * 1024;
const INLINE_BYTES: usize = 1024 * 1024;
const MAX_BASE64: usize = 4 * MAX_BYTES.div_ceil(3);
const MAX_REQUEST: usize = MAX_BASE64 + 64 * 1024;
const EDITABLE_TYPES: &[&str] = &[
    "text/plain",
    "text/markdown",
    "application/json",
    "application/yaml",
    "text/csv",
];

pub(super) fn routes(api: &mut Api<'_>) {
    const ROOT: &str = "/projects/{project}/documents";
    const ENTRY: &str = "/projects/{project}/documents/{entry}";
    api.post("project:document:create", ROOT, create);
    api.get("project:document:list", ROOT, list);
    api.get("project:document:show", ENTRY, show);
    api.get(
        "project:document:read",
        "/projects/{project}/documents/{entry}/content",
        read,
    );
    api.get(
        "project:document:download",
        "/projects/{project}/documents/{entry}/download",
        download,
    );
    api.patch("project:document:update", ENTRY, update);
}

#[derive(Deserialize)]
struct Create {
    kind: Kind,
    name: String,
    parent_id: Option<i64>,
    #[serde(default, deserialize_with = "entries::supplied")]
    content_text: Option<String>,
    #[serde(default, deserialize_with = "entries::supplied")]
    content_base64: Option<String>,
    #[serde(default, deserialize_with = "entries::supplied")]
    media_type: Option<String>,
}

impl Create {
    fn into_entry(self) -> HostResult<(NewEntry, Option<Content>)> {
        let entry = NewEntry {
            kind: self.kind,
            name: entries::normalized_name(&self.name)?,
            parent_id: self.parent_id,
        };
        let content = match (
            self.kind,
            self.content_text,
            self.content_base64,
            self.media_type,
        ) {
            (Kind::Folder, None, None, None) => None,
            (Kind::Folder, ..) => {
                return Err(invalid(
                    "kind",
                    "Folders cannot contain a body or media type.",
                ));
            }
            (Kind::File, Some(text), None, media) => {
                let content = Content::new(text.into_bytes(), media, "text/plain")?;
                editable_text(&content.bytes, &content.media_type)?;
                Some(content)
            }
            (Kind::File, None, Some(encoded), media) => {
                if encoded.len() > MAX_BASE64 {
                    return Err(too_large());
                }
                let bytes = STANDARD
                    .decode(encoded)
                    .map_err(|_| invalid("content_base64", "Use canonical base64."))?;
                Some(Content::new(bytes, media, "application/octet-stream")?)
            }
            (Kind::File, ..) => {
                return Err(invalid(
                    "content",
                    "Supply exactly one of content_text or content_base64.",
                ));
            }
        };
        Ok((entry, content))
    }
}

struct Content {
    bytes: Bytes,
    media_type: String,
}

impl Content {
    fn new(bytes: Vec<u8>, media_type: Option<String>, default_type: &str) -> HostResult<Self> {
        if bytes.len() > MAX_BYTES {
            return Err(too_large());
        }
        let media_type = media_type.unwrap_or_else(|| default_type.to_owned());
        let valid_token = |token: &str| {
            !token.is_empty()
                && token.bytes().all(|b| {
                    b.is_ascii_lowercase() || b.is_ascii_digit() || b"!#$&^_.+-".contains(&b)
                })
        };
        if media_type.len() > 127
            || !media_type
                .split_once('/')
                .is_some_and(|(a, b)| valid_token(a) && valid_token(b))
        {
            return Err(invalid(
                "media_type",
                "Use a lowercase media type without parameters.",
            ));
        }
        Ok(Self {
            bytes: Bytes::from(bytes),
            media_type,
        })
    }
}

#[derive(Deserialize)]
struct ContentQuery {
    version: Option<i64>,
}

#[derive(Serialize)]
struct Data<T> {
    data: T,
}

#[derive(Serialize)]
struct Page {
    data: Vec<Entry>,
    meta: PageMeta,
}

#[derive(Serialize)]
struct PageMeta {
    next_cursor: Option<String>,
}

#[derive(Serialize)]
struct FileContent<'a> {
    entry_id: i64,
    revision: i64,
    version: Version,
    #[serde(skip_serializing_if = "Option::is_none")]
    content_text: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    content_base64: Option<String>,
}

fn json(status: StatusCode, data: impl Serialize) -> Response {
    (status, [(header::CACHE_CONTROL, "no-store")], Json(data)).into_response()
}

async fn project_id(host: &dyn Host, slug: &str) -> HostResult<i64> {
    host.project(slug)
        .await?
        .map(|p| p.id)
        .ok_or_else(project_not_found)
}

fn project_not_found() -> Refusal {
    Refusal::new(404, "http.404", "Project was not found.")
}

fn entry_path(path: Result<Path<(String, String)>, PathRejection>) -> HostResult<(String, i64)> {
    let Path((slug, id)) = path.map_err(|_| invalid("entry", "Use a valid document ID."))?;
    let id = id
        .parse()
        .map_err(|_| invalid("entry", "Use a positive integer."))?;
    positive("entry", id)?;
    Ok((slug, id))
}

fn query<T>(query: Result<Query<T>, QueryRejection>) -> HostResult<T> {
    query
        .map(|Query(value)| value)
        .map_err(|_| invalid("query", "Use valid document query parameters."))
}

async fn create(
    host: Inject<dyn Host>,
    http: Inject<ClientService>,
    caller: Option<Extension<Caller>>,
    Path(slug): Path<String>,
    request: Request,
) -> HostResult<Response> {
    let body = to_bytes(request.into_body(), MAX_REQUEST)
        .await
        .map_err(|_| too_large())?;
    let input: Create = serde_json::from_slice(&body)
        .map_err(|_| invalid("body", "Supply a valid document to create."))?;
    let (entry, content) = input.into_entry()?;
    let db = host.database()?;
    let project = project_id(&*host, &slug).await?;
    let record = if let Some(content) = content {
        let _lock = host.try_lock(super::SLUG, LOCK_KEY)?;
        let author = caller.as_ref().and_then(|Extension(caller)| caller.node());
        create_file(&db, &http.0, project, entry, content, author, async || {
            check_project(&*host, &slug, project).await
        })
        .await?
    } else {
        transaction(&db, async || {
            check_project(&*host, &slug, project).await?;
            entries::insert(&db, project, entry, None).await
        })
        .await?
    };
    Ok(json(StatusCode::CREATED, Data { data: record }))
}

async fn check_project(host: &dyn Host, slug: &str, project: i64) -> HostResult<()> {
    if project_id(host, slug).await? != project {
        return Err(project_not_found());
    }
    Ok(())
}

async fn create_file(
    db: &Connection,
    http: &reqwest::Client,
    project: i64,
    entry: NewEntry,
    content: Content,
    author: Option<&str>,
    check_project: impl AsyncFnOnce() -> HostResult<()>,
) -> HostResult<Entry> {
    entries::check_create(db, project, &entry).await?;
    let config = Config::load(db).await?;
    let s3 = config.s3(http);
    let storage_key = format!("orbit-project-documents/{}", Uuid::new_v4());
    let sha256 = hex::encode(Sha256::digest(&content.bytes));
    let size_bytes = content.bytes.len();
    // Reserve cleanup before uploading. The publish transaction removes this reservation.
    cleanup::reserve(db, &storage_key).await?;
    let published = async {
        s3.put(&storage_key, content.bytes)
            .await
            .map_err(body_error)?;
        transaction(db, async || {
            check_project().await?;
            let version = InitialVersion {
                media_type: &content.media_type,
                size_bytes,
                sha256: &sha256,
                storage_key: &storage_key,
                author,
            };
            let inserted = entries::insert(db, project, entry, Some(version)).await?;
            cleanup::forget(db, &storage_key).await?;
            Ok(inserted)
        })
        .await
    }
    .await;
    if published.is_err() {
        let _ = cleanup::remove(db, &s3, &storage_key).await;
    }
    published
}

async fn list(
    host: Inject<dyn Host>,
    Path(slug): Path<String>,
    filters: Result<Query<entries::List>, QueryRejection>,
) -> HostResult<Response> {
    let filters = query(filters)?;
    let db = host.database()?;
    let (data, next_cursor) = transaction(&db, async || {
        entries::list(&db, project_id(&*host, &slug).await?, filters).await
    })
    .await?;
    Ok(json(
        StatusCode::OK,
        Page {
            data,
            meta: PageMeta { next_cursor },
        },
    ))
}

async fn show(
    host: Inject<dyn Host>,
    path: Result<Path<(String, String)>, PathRejection>,
) -> HostResult<Response> {
    let (slug, entry) = entry_path(path)?;
    let data = entries::show(&host.database()?, project_id(&*host, &slug).await?, entry).await?;
    Ok(json(StatusCode::OK, Data { data }))
}

async fn update(
    host: Inject<dyn Host>,
    path: Result<Path<(String, String)>, PathRejection>,
    body: Bytes,
) -> HostResult<Response> {
    let (slug, entry) = entry_path(path)?;
    let changes = serde_json::from_slice(&body)
        .map_err(|_| invalid("body", "Supply expected_revision and a name or parent_id."))?;
    let db = host.database()?;
    let data = transaction(&db, async || {
        entries::update(&db, project_id(&*host, &slug).await?, entry, changes).await
    })
    .await?;
    Ok(json(StatusCode::OK, Data { data }))
}

async fn file(
    host: &dyn Host,
    path: Result<Path<(String, String)>, PathRejection>,
    args: Result<Query<ContentQuery>, QueryRejection>,
) -> HostResult<(Entry, Version, Config)> {
    let (slug, id) = entry_path(path)?;
    let ContentQuery { version } = query(args)?;
    let db = host.database()?;
    transaction(&db, async || {
        let mut entry = entries::show(&db, project_id(host, &slug).await?, id).await?;
        let version = entries::version(&db, &mut entry, version).await?;
        let config = Config::load(&db).await?;
        Ok((entry, version, config))
    })
    .await
}

async fn read(
    host: Inject<dyn Host>,
    http: Inject<ClientService>,
    path: Result<Path<(String, String)>, PathRejection>,
    args: Result<Query<ContentQuery>, QueryRejection>,
) -> HostResult<Response> {
    let (entry, version, config) = file(&*host, path, args).await?;
    read_file(&config.s3(&http.0), entry, version).await
}

async fn read_file(s3: &S3<'_>, entry: Entry, version: Version) -> HostResult<Response> {
    if version.size_bytes > INLINE_BYTES || !EDITABLE_TYPES.contains(&version.media_type.as_str()) {
        return Err(not_editable());
    }
    let body = verified_body(s3, &version).await?;
    let text = editable_text(&body, &version.media_type)?;
    Ok(json(
        StatusCode::OK,
        Data {
            data: FileContent {
                entry_id: entry.id,
                revision: entry.revision,
                version,
                content_text: Some(text),
                content_base64: None,
            },
        },
    ))
}

async fn download(
    host: Inject<dyn Host>,
    http: Inject<ClientService>,
    path: Result<Path<(String, String)>, PathRejection>,
    args: Result<Query<ContentQuery>, QueryRejection>,
    headers: HeaderMap,
) -> HostResult<Response> {
    let (entry, version, config) = file(&*host, path, args).await?;
    download_file(&config.s3(&http.0), entry, version, &headers).await
}

async fn download_file(
    s3: &S3<'_>,
    entry: Entry,
    version: Version,
    headers: &HeaderMap,
) -> HostResult<Response> {
    if version.size_bytes > MAX_BYTES {
        return Err(too_large());
    }
    let mut response = if headers
        .get_all(header::ACCEPT)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .flat_map(|v| v.split(','))
        .any(|v| v.trim().eq_ignore_ascii_case("application/json"))
    {
        let body = verified_body(s3, &version).await?;
        json(
            StatusCode::OK,
            Data {
                data: FileContent {
                    entry_id: entry.id,
                    revision: entry.revision,
                    version,
                    content_text: None,
                    content_base64: Some(STANDARD.encode(body)),
                },
            },
        )
    } else {
        let object = s3.open(&version.storage_key).await.map_err(body_error)?;
        if object
            .content_length()
            .is_some_and(|len| Some(len) != u64::try_from(version.size_bytes).ok())
        {
            return Err(body_unavailable());
        }
        let filename = utf8_percent_encode(&entry.name, NON_ALPHANUMERIC);
        (
            [
                (header::CACHE_CONTROL, "no-store".to_owned()),
                (header::CONTENT_TYPE, "application/octet-stream".to_owned()),
                (
                    header::CONTENT_DISPOSITION,
                    format!("attachment; filename*=UTF-8''{filename}"),
                ),
                (header::X_CONTENT_TYPE_OPTIONS, "nosniff".to_owned()),
            ],
            verified_stream(object, version),
        )
            .into_response()
    };
    response
        .headers_mut()
        .insert(header::VARY, header::HeaderValue::from_static("Accept"));
    Ok(response)
}

async fn verified_body(s3: &S3<'_>, version: &Version) -> HostResult<Vec<u8>> {
    let body = s3
        .get(&version.storage_key, version.size_bytes)
        .await
        .map_err(body_error)?;
    if body.len() != version.size_bytes || hex::encode(Sha256::digest(&body)) != version.sha256 {
        return Err(body_unavailable());
    }
    Ok(body)
}

fn verified_stream(response: reqwest::Response, version: Version) -> Body {
    let initial = Some((response, Sha256::new(), version.size_bytes, version.sha256));
    Body::from_stream(stream::try_unfold(initial, |state| async move {
        let Some((mut response, mut digest, remaining, sha256)) = state else {
            return Ok(None);
        };
        let interrupted = |_| std::io::Error::other("Document stream interrupted");
        let corrupt = || std::io::Error::other("Document body failed integrity verification");
        let Some(chunk) = response.chunk().await.map_err(interrupted)? else {
            return if remaining == 0 && hex::encode(digest.finalize()) == sha256 {
                Ok(None)
            } else {
                Err(corrupt())
            };
        };
        let remaining = remaining.checked_sub(chunk.len()).ok_or_else(corrupt)?;
        digest.update(&chunk);
        if remaining == 0 {
            // Hold the final chunk until both the digest and the upstream EOF are verified.
            if hex::encode(digest.finalize()) != sha256
                || response.chunk().await.map_err(interrupted)?.is_some()
            {
                return Err(corrupt());
            }
            return Ok(Some((chunk, None)));
        }
        Ok(Some((chunk, Some((response, digest, remaining, sha256)))))
    }))
}

fn editable_text<'a>(bytes: &'a [u8], media_type: &str) -> HostResult<&'a str> {
    if bytes.len() > INLINE_BYTES || bytes.contains(&0) || !EDITABLE_TYPES.contains(&media_type) {
        return Err(not_editable());
    }
    std::str::from_utf8(bytes).map_err(|_| not_editable())
}

fn not_editable() -> Refusal {
    Refusal::new(
        422,
        "project_documents.not_editable",
        "Document cannot be edited inline.",
    )
}

fn too_large() -> Refusal {
    Refusal::new(
        413,
        "project_documents.content_too_large",
        "Document content is too large.",
    )
}

fn body_unavailable() -> Refusal {
    Refusal::new(
        502,
        "project_documents.body_unavailable",
        "Stored document content is missing or corrupt.",
    )
}

pub(super) fn body_error(error: Unavailable) -> Refusal {
    match error {
        Unavailable::Response => body_unavailable(),
        Unavailable::Transport => Refusal::new(
            503,
            "project_documents.storage_unavailable",
            "Document storage is unavailable.",
        ),
    }
}

#[cfg(test)]
mod tests;
