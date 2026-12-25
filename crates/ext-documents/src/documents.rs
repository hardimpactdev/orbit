//! Project Document HTTP handlers, shared with the Gateway's MCP dispatcher.

use axum::{
    Extension, Json,
    body::{Body, Bytes, to_bytes},
    extract::{
        Path, Query, Request,
        rejection::{PathRejection, QueryRejection},
    },
    http::{HeaderMap, HeaderValue, StatusCode, header},
    response::{IntoResponse as _, Response},
};
use base64::{Engine as _, engine::general_purpose::STANDARD};
use futures::{StreamExt as _, stream};
use laravel::{container::Inject, db::Connection, http::middleware::LimitBody};
use orbit_extension::{Api, Caller, Host, HostResult, ProjectFacts, Refusal};
use percent_encoding::{NON_ALPHANUMERIC, utf8_percent_encode};
use serde::{Deserialize, Serialize};
use sha2::{Digest as _, Sha256};
use uuid::Uuid;

use crate::{
    cleanup,
    entries::{
        self, Entry, Kind, NewEntry, NewVersion, Precondition, Version, invalid, positive,
        transaction,
    },
    s3::{ClientService, S3, Unavailable},
    storage::{Config, LOCK_KEY},
};

mod lifecycle;

pub(super) const MAX_BYTES: usize = 10 * 1024 * 1024;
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
    api.post("project:document:create", ROOT, create)
        .middleware(LimitBody::bytes(MAX_REQUEST));
    api.get("project:document:list", ROOT, list);
    api.get("project:document:show", ENTRY, show);
    api.get(
        "project:document:read",
        "/projects/{project}/documents/{entry}/content",
        read,
    );
    api.put(
        "project:document:write",
        "/projects/{project}/documents/{entry}/content",
        write,
    )
    .middleware(LimitBody::bytes(MAX_REQUEST));
    api.get(
        "project:document:download",
        "/projects/{project}/documents/{entry}/download",
        download,
    );
    api.patch("project:document:update", ENTRY, update);
    api.get(
        "project:document:version:list",
        "/projects/{project}/documents/{entry}/versions",
        versions,
    );
    api.post(
        "project:document:restore-version",
        "/projects/{project}/documents/{entry}/restore-version",
        restore_version,
    );
    api.get(
        "project:document:search",
        "/projects/{project}/documents/search",
        lifecycle::search,
    );
    api.post(
        "project:document:archive",
        "/projects/{project}/documents/{entry}/archive",
        lifecycle::archive,
    );
    api.post(
        "project:document:restore",
        "/projects/{project}/documents/{entry}/restore",
        lifecycle::restore,
    );
    api.delete("project:document:destroy", ENTRY, lifecycle::destroy);
}

#[derive(Deserialize)]
struct Create {
    kind: Kind,
    name: String,
    parent_id: Option<i64>,
    #[serde(flatten)]
    content: ContentInput,
}

#[derive(Deserialize)]
struct ContentInput {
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
        let content = match self.kind {
            Kind::Folder if self.content.is_empty() => None,
            Kind::Folder => {
                return Err(invalid(
                    "kind",
                    "Folders cannot contain a body or media type.",
                ));
            }
            Kind::File => Some(self.content.parse(None)?),
        };
        Ok((entry, content))
    }
}

impl ContentInput {
    fn is_empty(&self) -> bool {
        self.content_text.is_none() && self.content_base64.is_none() && self.media_type.is_none()
    }

    fn parse(self, current_type: Option<&str>) -> HostResult<Content> {
        match (self.content_text, self.content_base64, self.media_type) {
            (Some(text), None, media) => {
                let content = Content::new(
                    text.into_bytes(),
                    media,
                    current_type.unwrap_or("text/plain"),
                )?;
                editable_text(&content.bytes, &content.media_type)?;
                Ok(content)
            }
            (None, Some(encoded), media) => {
                if encoded.len() > MAX_BASE64 {
                    return Err(too_large());
                }
                let bytes = STANDARD
                    .decode(encoded)
                    .map_err(|_| invalid("content_base64", "Use canonical base64."))?;
                Content::new(
                    bytes,
                    media,
                    current_type.unwrap_or("application/octet-stream"),
                )
            }
            _ => Err(invalid(
                "content",
                "Supply exactly one of content_text or content_base64.",
            )),
        }
    }
}

struct Content {
    bytes: Bytes,
    media_type: String,
    sha256: String,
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
            sha256: hex::encode(Sha256::digest(&bytes)),
            bytes: Bytes::from(bytes),
            media_type,
        })
    }
}

#[derive(Deserialize)]
struct ContentQuery {
    version: Option<i64>,
}

#[derive(Deserialize)]
struct Write {
    #[serde(default, deserialize_with = "entries::supplied")]
    expected_version: Option<i64>,
    #[serde(flatten)]
    content: ContentInput,
}

#[derive(Deserialize)]
struct RestoreVersion {
    version_id: i64,
    expected_revision: i64,
}

#[derive(Serialize)]
struct Data<T> {
    data: T,
}

#[derive(Serialize)]
struct Page<T> {
    data: Vec<T>,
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
    link: String,
    version: Version,
    #[serde(skip_serializing_if = "Option::is_none")]
    content_text: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    content_base64: Option<String>,
}

const DOCUMENT_LINK_SCHEME: &str = "orbit";

/// Formats a verbatim Markdown deep link (`[Name](orbit://document/<project>/<entry>)`) for a file
/// entry, escaping Markdown label brackets and backslashes so filenames render intact.
pub(super) fn document_link(project_slug: &str, entry_id: i64, name: &str) -> String {
    let href = format!("{DOCUMENT_LINK_SCHEME}://document/{project_slug}/{entry_id}");
    let destination = if href.contains(['(', ')']) {
        format!("<{href}>")
    } else {
        href.clone()
    };
    let mut escaped = String::with_capacity(name.len());
    for ch in name.chars() {
        match ch {
            '\\' | '[' | ']' => {
                escaped.push('\\');
                escaped.push(ch);
            }
            '\r' | '\n' => escaped.push(' '),
            _ => escaped.push(ch),
        }
    }
    let label = escaped.trim();
    if label.is_empty() {
        format!("<{href}>")
    } else {
        format!("[{label}]({destination})")
    }
}

#[derive(Serialize)]
pub(super) struct EntryResponse {
    #[serde(flatten)]
    entry: Entry,
    #[serde(skip_serializing_if = "Option::is_none")]
    link: Option<String>,
}

impl EntryResponse {
    pub(super) fn new(entry: Entry, project_slug: &str) -> Self {
        let link =
            (entry.kind == Kind::File).then(|| document_link(project_slug, entry.id, &entry.name));
        Self { entry, link }
    }
}

fn json(status: StatusCode, data: impl Serialize) -> Response {
    (status, [(header::CACHE_CONTROL, "no-store")], Json(data)).into_response()
}

fn with_etag(mut response: Response, version: i64) -> Response {
    let tag = HeaderValue::from_str(&format!("\"{version}\"")).expect("numeric version ETag");
    response.headers_mut().insert(header::ETAG, tag);
    response
}

fn content_response(entry: Entry, project_slug: &str) -> HostResult<Response> {
    let version = entry.version()?.id;
    Ok(with_etag(
        json(
            StatusCode::OK,
            Data {
                data: EntryResponse::new(entry, project_slug),
            },
        ),
        version,
    ))
}

pub(super) async fn resolve_project(
    host: &dyn Host,
    project_ref: &str,
) -> HostResult<ProjectFacts> {
    if let Some(project) = host.project(project_ref).await? {
        return Ok(project);
    }
    if !project_ref.is_empty()
        && !project_ref.starts_with('0')
        && project_ref.bytes().all(|b| b.is_ascii_digit())
        && let Ok(id) = project_ref.parse::<i64>()
        && let Some(project) = host.project_by_id(id).await?
    {
        return Ok(project);
    }
    Err(project_not_found())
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
    let project = resolve_project(&*host, &slug).await?;
    let record = if let Some(content) = content {
        let _lock = host.lock(super::SLUG, LOCK_KEY).await?;
        let author = caller.as_ref().and_then(|Extension(caller)| caller.node());
        create_file(&db, &http.0, project.id, entry, content, author, || {
            check_project(&*host, &slug, project.id)
        })
        .await?
    } else {
        transaction(async {
            check_project(&*host, &slug, project.id).await?;
            entries::insert(&db, project.id, entry, None).await
        })
        .await?
    };
    Ok(json(
        StatusCode::CREATED,
        Data {
            data: EntryResponse::new(record, &project.slug),
        },
    ))
}

async fn check_project(host: &dyn Host, slug: &str, project: i64) -> HostResult<()> {
    if resolve_project(host, slug).await?.id != project {
        return Err(project_not_found());
    }
    Ok(())
}

async fn create_file<CheckProject>(
    db: &Connection,
    http: &reqwest::Client,
    project: i64,
    entry: NewEntry,
    content: Content,
    author: Option<&str>,
    check_project: impl FnOnce() -> CheckProject + Send,
) -> HostResult<Entry>
where
    CheckProject: Future<Output = HostResult<()>> + Send,
{
    entries::check_create(db, project, &entry).await?;
    let config = Config::load(db).await?;
    let s3 = config.s3(http);
    upload(db, &s3, content, author, move |version| async move {
        check_project().await?;
        entries::insert(db, project, entry, Some(version)).await
    })
    .await
}

// The storage lock prevents reconciliation from deleting a live upload reservation.
async fn upload<Published>(
    db: &Connection,
    s3: &S3<'_>,
    content: Content,
    author: Option<&str>,
    publish: impl FnOnce(NewVersion) -> Published + Send,
) -> HostResult<Entry>
where
    Published: Future<Output = HostResult<Entry>> + Send,
{
    let storage_key = format!("orbit-project-documents/{}", Uuid::new_v4());
    let size_bytes = content.bytes.len();
    // Reserve cleanup before uploading. The publish transaction removes this reservation.
    cleanup::reserve(db, &storage_key).await?;
    let published = async {
        s3.put(&storage_key, content.bytes.clone())
            .await
            .map_err(body_error)?;
        transaction(async {
            let version = NewVersion {
                media_type: content.media_type.clone(),
                size_bytes,
                sha256: content.sha256.clone(),
                storage_key: storage_key.clone(),
                author: author.map(str::to_owned),
            };
            let inserted = publish(version).await?;
            entries::index_body(
                db,
                inserted.id,
                inserted.version()?.id,
                searchable_text(&content.bytes, &content.media_type),
            )
            .await?;
            cleanup::forget(db, &storage_key).await?;
            Ok(inserted)
        })
        .await
    }
    .await;
    if published.is_err() {
        let _ = cleanup::remove(db, s3, &storage_key).await;
    }
    published
}

fn expected_version(expected: Option<i64>, headers: &HeaderMap) -> HostResult<i64> {
    let mut tags = headers.get_all(header::IF_MATCH).iter();
    let tag = tags
        .next()
        .map(|tag| {
            tag.to_str()
                .ok()
                .and_then(|tag| tag.strip_prefix('"')?.strip_suffix('"'))
                .and_then(|id| id.parse::<i64>().ok().filter(|n| n.to_string() == id))
                .filter(|id| *id > 0 && tags.next().is_none())
                .ok_or_else(|| invalid("If-Match", "Use one strong document version ETag."))
        })
        .transpose()?;
    if let Some(expected) = expected {
        positive("expected_version", expected)?;
        if tag.is_some_and(|tag| tag != expected) {
            return Err(invalid("expected_version", "Version must match If-Match."));
        }
    }
    expected.or(tag).ok_or_else(|| {
        invalid(
            "expected_version",
            "Supply the current version ID or If-Match.",
        )
    })
}

async fn write(
    host: Inject<dyn Host>,
    http: Inject<ClientService>,
    caller: Option<Extension<Caller>>,
    path: Result<Path<(String, String)>, PathRejection>,
    request: Request,
) -> HostResult<Response> {
    let (slug, id) = entry_path(path)?;
    let (parts, body) = request.into_parts();
    let body = to_bytes(body, MAX_REQUEST).await.map_err(|_| too_large())?;
    let input: Write = serde_json::from_slice(&body)
        .map_err(|_| invalid("body", "Supply a valid document body."))?;
    let precondition =
        Precondition::Version(expected_version(input.expected_version, &parts.headers)?);
    let db = host.database()?;
    let project = resolve_project(&*host, &slug).await?;
    let entry = entries::show(&db, project.id, id).await?;
    let current = entry.check_content_change(precondition)?;
    let content = input.content.parse(Some(&current.media_type))?;
    let author = caller.as_ref().and_then(|Extension(caller)| caller.node());
    let _lock = host.lock(super::SLUG, LOCK_KEY).await?;
    content_response(
        write_file(&db, &http.0, &entry, precondition, content, author).await?,
        &project.slug,
    )
}

async fn write_file(
    db: &Connection,
    http: &reqwest::Client,
    entry: &Entry,
    precondition: Precondition,
    content: Content,
    author: Option<&str>,
) -> HostResult<Entry> {
    let current = entry.version()?;
    if current.sha256 == content.sha256
        && current.size_bytes == content.bytes.len()
        && current.media_type == content.media_type
    {
        return transaction(async {
            entries::publish_content(db, entry, precondition, None).await
        })
        .await;
    }
    let config = Config::load(db).await?;
    append_version(db, &config.s3(http), entry, precondition, content, author).await
}

async fn append_version(
    db: &Connection,
    s3: &S3<'_>,
    entry: &Entry,
    precondition: Precondition,
    content: Content,
    author: Option<&str>,
) -> HostResult<Entry> {
    upload(db, s3, content, author, move |version| {
        entries::publish_content(db, entry, precondition, Some(version))
    })
    .await
}

async fn versions(
    host: Inject<dyn Host>,
    path: Result<Path<(String, String)>, PathRejection>,
    filters: Result<Query<entries::VersionPage>, QueryRejection>,
) -> HostResult<Response> {
    let (slug, id) = entry_path(path)?;
    let filters = query(filters)?;
    let db = host.database()?;
    let (data, next_cursor) = transaction(async {
        let project = resolve_project(&*host, &slug).await?;
        let entry = entries::show(&db, project.id, id).await?;
        entries::versions(&db, &entry, filters).await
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

async fn restore_version(
    host: Inject<dyn Host>,
    http: Inject<ClientService>,
    caller: Option<Extension<Caller>>,
    path: Result<Path<(String, String)>, PathRejection>,
    body: Bytes,
) -> HostResult<Response> {
    let (slug, id) = entry_path(path)?;
    let input: RestoreVersion = serde_json::from_slice(&body)
        .map_err(|_| invalid("body", "Supply version_id and expected_revision."))?;
    positive("version_id", input.version_id)?;
    positive("expected_revision", input.expected_revision)?;
    let precondition = Precondition::Revision(input.expected_revision);
    let db = host.database()?;
    let (project, entry, source) = transaction(async {
        let project = resolve_project(&*host, &slug).await?;
        let mut entry = entries::show(&db, project.id, id).await?;
        entry.check_content_change(precondition)?;
        let source = entries::version(&db, &mut entry, Some(input.version_id)).await?;
        Ok((project, entry, source))
    })
    .await?;
    let author = caller.as_ref().and_then(|Extension(caller)| caller.node());
    let _lock = host.lock(super::SLUG, LOCK_KEY).await?;
    content_response(
        restore_file(&db, &http.0, &entry, precondition, source, author).await?,
        &project.slug,
    )
}

async fn restore_file(
    db: &Connection,
    http: &reqwest::Client,
    entry: &Entry,
    precondition: Precondition,
    source: Version,
    author: Option<&str>,
) -> HostResult<Entry> {
    if source.size_bytes > MAX_BYTES {
        return Err(too_large());
    }
    let config = Config::load(db).await?;
    let s3 = config.s3(http);
    let bytes = verified_body(&s3, &source).await?;
    let content = Content {
        bytes: Bytes::from(bytes),
        media_type: source.media_type,
        sha256: source.sha256,
    };
    append_version(db, &s3, entry, precondition, content, author).await
}

async fn list(
    host: Inject<dyn Host>,
    Path(slug): Path<String>,
    filters: Result<Query<entries::List>, QueryRejection>,
) -> HostResult<Response> {
    let filters = query(filters)?;
    let db = host.database()?;
    let (project, data, next_cursor) = transaction(async {
        let project = resolve_project(&*host, &slug).await?;
        let (data, next_cursor) = entries::list(&db, project.id, filters).await?;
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

async fn show(
    host: Inject<dyn Host>,
    path: Result<Path<(String, String)>, PathRejection>,
) -> HostResult<Response> {
    let (slug, entry) = entry_path(path)?;
    let project = resolve_project(&*host, &slug).await?;
    let data = entries::show(&host.database()?, project.id, entry).await?;
    Ok(json(
        StatusCode::OK,
        Data {
            data: EntryResponse::new(data, &project.slug),
        },
    ))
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
    let (project, data) = transaction(async {
        let project = resolve_project(&*host, &slug).await?;
        let data = entries::update(&db, project.id, entry, changes).await?;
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

async fn file(
    host: &dyn Host,
    path: Result<Path<(String, String)>, PathRejection>,
    args: Result<Query<ContentQuery>, QueryRejection>,
) -> HostResult<(ProjectFacts, Entry, Version, Config)> {
    let (slug, id) = entry_path(path)?;
    let ContentQuery { version } = query(args)?;
    let db = host.database()?;
    transaction(async {
        let project = resolve_project(host, &slug).await?;
        let mut entry = entries::show(&db, project.id, id).await?;
        let version = entries::version(&db, &mut entry, version).await?;
        let config = Config::load(&db).await?;
        Ok((project, entry, version, config))
    })
    .await
}

async fn read(
    host: Inject<dyn Host>,
    http: Inject<ClientService>,
    path: Result<Path<(String, String)>, PathRejection>,
    args: Result<Query<ContentQuery>, QueryRejection>,
) -> HostResult<Response> {
    let (project, entry, version, config) = file(&*host, path, args).await?;
    read_file(&config.s3(&http.0), &project.slug, entry, version).await
}

async fn read_file(
    s3: &S3<'_>,
    project_slug: &str,
    entry: Entry,
    version: Version,
) -> HostResult<Response> {
    if version.size_bytes > INLINE_BYTES || !EDITABLE_TYPES.contains(&version.media_type.as_str()) {
        return Err(not_editable());
    }
    let body = verified_body(s3, &version).await?;
    let text = editable_text(&body, &version.media_type)?;
    let id = version.id;
    Ok(with_etag(
        json(
            StatusCode::OK,
            Data {
                data: FileContent {
                    entry_id: entry.id,
                    revision: entry.revision,
                    link: document_link(project_slug, entry.id, &entry.name),
                    version,
                    content_text: Some(text),
                    content_base64: None,
                },
            },
        ),
        id,
    ))
}

async fn download(
    host: Inject<dyn Host>,
    http: Inject<ClientService>,
    path: Result<Path<(String, String)>, PathRejection>,
    args: Result<Query<ContentQuery>, QueryRejection>,
    headers: HeaderMap,
) -> HostResult<Response> {
    let (project, entry, version, config) = file(&*host, path, args).await?;
    download_file(&config.s3(&http.0), &project.slug, entry, version, &headers).await
}

async fn download_file(
    s3: &S3<'_>,
    project_slug: &str,
    entry: Entry,
    version: Version,
    headers: &HeaderMap,
) -> HostResult<Response> {
    if version.size_bytes > MAX_BYTES {
        return Err(too_large());
    }
    let id = version.id;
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
                    link: document_link(project_slug, entry.id, &entry.name),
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
    Ok(with_etag(response, id))
}

async fn verified_body(s3: &S3<'_>, version: &Version) -> HostResult<Vec<u8>> {
    verified_object(
        s3,
        &version.storage_key,
        version.size_bytes,
        &version.sha256,
    )
    .await
}

pub(super) async fn verified_object(
    s3: &S3<'_>,
    key: &str,
    size: usize,
    sha256: &str,
) -> HostResult<Vec<u8>> {
    let body = s3.get(key, size).await.map_err(body_error)?;
    if body.len() != size || hex::encode(Sha256::digest(&body)) != sha256 {
        return Err(body_unavailable());
    }
    Ok(body)
}

fn searchable_type(media_type: &str) -> bool {
    media_type.starts_with("text/") || EDITABLE_TYPES.contains(&media_type)
}

pub(super) fn searchable_text<'body>(bytes: &'body [u8], media_type: &str) -> Option<&'body str> {
    if searchable_type(media_type) && !bytes.contains(&0) {
        return std::str::from_utf8(bytes).ok();
    }
    None
}

// The storage lock pins the destination and current versions during migration backfill.
pub(super) async fn reindex(db: &Connection, http: &reqwest::Client) -> HostResult<()> {
    let versions = entries::unindexed_versions(db).await?;
    if versions.is_empty() {
        return Ok(());
    }
    let config = Config::load(db).await?;
    let s3 = config.s3(http);
    let s3 = &s3;
    let mut backfill = stream::iter(versions.into_iter().map(|(entry, version)| async move {
        let body = if version.size_bytes <= MAX_BYTES && searchable_type(&version.media_type) {
            verified_body(s3, &version).await?
        } else {
            Vec::new()
        };
        entries::index_body(
            db,
            entry,
            version.id,
            searchable_text(&body, &version.media_type),
        )
        .await
    }))
    .buffer_unordered(4);
    let mut result = Ok(());
    while let Some(indexed) = backfill.next().await {
        result = result.and(indexed);
    }
    result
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
