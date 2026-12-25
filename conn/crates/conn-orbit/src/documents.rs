//! Read-only Orbit Project documents (`/api/v1/projects/{project}/documents/{entry}`).
//!
//! Conn Desktop opens a `orbit://document/<project>/<entry>` link in its Files viewer. The
//! document is read over the same authenticated [`GatewayTransport`] every other Orbit call uses
//! (the live [`OrbitGateway`] over WireGuard); there is no other transport and no fallback. Three
//! calls are allowed, all `GET`:
//!
//! - the entry (`…/documents/{entry}`): its name, path, revision and current version's media type
//!   and size, which decide how the document is shown;
//! - the text (`…/documents/{entry}/content`) for text, code and Markdown documents;
//! - the bytes (`…/documents/{entry}/download`, as the JSON envelope with base64 content the
//!   Gateway sends for `Accept: application/json`) for images.
//!
//! Nothing here logs: neither the Gateway's answers nor a document's contents leave the caller.

use std::sync::Arc;
use std::time::Duration;

use serde::Deserialize;

use super::gateway::{
    DEFAULT_ORBIT_HUB_URL, GatewayError, GatewayRequest, GatewayResponse, GatewayTransport,
    LEGACY_ORBIT_HUB_URL, OrbitGateway,
};

/// Where the path of a Hub document URL starts. Read from links, never requested.
const DOCUMENT_URL_PATH: &str = "/api/v1/projects/";

/// The Project and entry a Hub document URL names, as written in it:
/// `https://hub.orbit/api/v1/projects/<project>/documents/<entry>`, alone or with `/content`, also at the Hub's older
/// name `gateway.orbit`. Stored messages and documents hold such URLs, so they open the document instead of its raw
/// text. A query or fragment is ignored; any other origin or path is no document. The caller checks both values.
#[must_use]
pub fn document_of_url(raw: &str) -> Option<(String, String)> {
    let url = url::Url::parse(raw).ok()?;
    let hub = [DEFAULT_ORBIT_HUB_URL, LEGACY_ORBIT_HUB_URL]
        .iter()
        .any(|hub| url::Url::parse(hub).is_ok_and(|hub| hub.origin() == url.origin()));
    if !hub || !url.username().is_empty() || url.password().is_some() {
        return None;
    }
    let path = url.path().strip_prefix(DOCUMENT_URL_PATH)?;
    let (project, rest) = path.split_once("/documents/")?;
    let entry = rest.strip_suffix("/content").unwrap_or(rest);
    Some((project.to_owned(), entry.to_owned()))
}

/// Whether `text` starts as a Hub Project URL does ([`document_of_url`]), its origin in any letter case. Prose scanners
/// use it to find bare links.
#[must_use]
pub fn starts_document_url(text: &str) -> bool {
    [DEFAULT_ORBIT_HUB_URL, LEGACY_ORBIT_HUB_URL]
        .iter()
        .any(|hub| {
            text.get(..hub.len())
                .is_some_and(|head| head.eq_ignore_ascii_case(hub))
                && text[hub.len()..].starts_with(DOCUMENT_URL_PATH)
        })
}

/// The largest text document the Files viewer shows: 1 MiB.
pub const MAX_TEXT_BYTES: u64 = 1024 * 1024;
/// The largest image document the Files viewer downloads: Hub's own 10 MiB limit.
pub const MAX_IMAGE_BYTES: u64 = 10 * 1024 * 1024;
/// How long an image download may take.
/// The media types Hub's `…/content` serves (matched exactly, as Hub does). Hub answers any
/// other type with 422 `not_editable`, so other text, such as an uploaded `main.rs` Hub stored as
/// `application/octet-stream`, is downloaded instead.
pub const HUB_INLINE_TYPES: [&str; 5] = [
    "text/plain",
    "text/markdown",
    "application/json",
    "application/yaml",
    "text/csv",
];
const DOWNLOAD_TIMEOUT: Duration = Duration::from_secs(60);

/// The image types the Files viewer draws, by extension, with the media type each decodes as.
const IMAGE_EXTENSIONS: [(&str, &str); 7] = [
    ("png", "image/png"),
    ("jpg", "image/jpeg"),
    ("jpeg", "image/jpeg"),
    ("gif", "image/gif"),
    ("webp", "image/webp"),
    ("svg", "image/svg+xml"),
    ("bmp", "image/bmp"),
];

/// Extensions of documents the viewer shows as text even when Hub stored them as
/// `application/octet-stream`.
const TEXT_EXTENSIONS: [&str; 52] = [
    "md", "markdown", "mdx", "txt", "text", "log", "json", "jsonl", "ndjson", "yaml", "yml",
    "toml", "ini", "cfg", "conf", "env", "csv", "tsv", "xml", "html", "htm", "css", "scss", "js",
    "mjs", "cjs", "jsx", "ts", "tsx", "rs", "py", "rb", "go", "java", "kt", "swift", "c", "h",
    "cc", "cpp", "hpp", "cs", "php", "sh", "bash", "zsh", "fish", "sql", "lua", "mmd", "diff",
    "patch",
];

/// Media types outside `text/*` that hold text.
const TEXT_MEDIA_TYPES: [&str; 14] = [
    "application/json",
    "application/ld+json",
    "application/x-ndjson",
    "application/yaml",
    "application/x-yaml",
    "application/toml",
    "application/xml",
    "application/javascript",
    "application/x-javascript",
    "application/typescript",
    "application/x-sh",
    "application/sql",
    "application/x-httpd-php",
    "application/csv",
];

/// One version of a document file (`ProjectDocumentVersion`).
#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
pub struct OrbitDocumentVersion {
    pub id: i64,
    pub number: i64,
    pub media_type: String,
    pub size_bytes: u64,
}

/// A Project document entry (`ProjectDocumentEntry`): a file or a folder.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
pub struct OrbitDocumentEntry {
    pub id: i64,
    pub project_id: i64,
    pub kind: String,
    pub name: String,
    #[serde(default)]
    pub path: String,
    pub revision: i64,
    #[serde(default)]
    pub is_archived: bool,
    #[serde(default)]
    pub current_version: Option<OrbitDocumentVersion>,
}

impl OrbitDocumentEntry {
    /// True for a folder, which has no content to show.
    #[must_use]
    pub fn is_folder(&self) -> bool {
        self.kind == "folder"
    }
}

/// A document's text (`GET …/content`).
#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
pub struct OrbitDocumentText {
    pub entry_id: i64,
    pub revision: i64,
    pub version: OrbitDocumentVersion,
    pub content_text: String,
}

/// A document's bytes (`GET …/download` with `Accept: application/json`).
#[derive(Clone, PartialEq, Eq)]
pub struct OrbitDocumentBytes {
    pub entry_id: i64,
    pub revision: i64,
    pub version: OrbitDocumentVersion,
    pub bytes: Vec<u8>,
}

impl std::fmt::Debug for OrbitDocumentBytes {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("OrbitDocumentBytes")
            .field("entry_id", &self.entry_id)
            .field("revision", &self.revision)
            .field("version", &self.version)
            .field("len", &self.bytes.len())
            .finish()
    }
}

/// How the Files viewer shows a document file.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OrbitDocumentFormat {
    /// Text, code or Markdown: read through `…/content` when Hub serves the media type inline
    /// ([`HUB_INLINE_TYPES`]), otherwise downloaded through `…/download` and read as UTF-8.
    Text,
    /// An image of this media type: downloaded through `…/download`.
    Image(&'static str),
}

/// A document ready to show.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OrbitDocument {
    pub entry_id: i64,
    pub name: String,
    /// Its path in the Project: its folders and its name.
    pub path: String,
    pub revision: i64,
    pub media_type: String,
    pub size_bytes: u64,
    pub body: OrbitDocumentBody,
}

/// What a document holds.
#[derive(Clone, PartialEq, Eq)]
pub enum OrbitDocumentBody {
    Text(String),
    Image { mime: &'static str, bytes: Vec<u8> },
}

impl std::fmt::Debug for OrbitDocumentBody {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // A document's contents are private: only their size is printed.
        match self {
            Self::Text(text) => f.debug_tuple("Text").field(&text.len()).finish(),
            Self::Image { mime, bytes } => f
                .debug_struct("Image")
                .field("mime", mime)
                .field("len", &bytes.len())
                .finish(),
        }
    }
}

/// Why a document cannot be shown. Each says so in words the Files panel shows as they are.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum OrbitDocumentError {
    #[error("This Orbit document does not exist. It may have been archived or deleted.")]
    NotFound,
    #[error("This Orbit document is archived.")]
    Archived,
    #[error("This is an Orbit documents folder, not a document.")]
    Folder,
    #[error("This Orbit document has no content yet.")]
    Empty,
    #[error("Orbit refused access to this document (403).")]
    Forbidden,
    #[error("The Orbit Gateway is unreachable: {0}")]
    Unreachable(String),
    #[error("The Orbit Gateway did not answer in time.")]
    Timeout,
    #[error("This Orbit document cannot be shown here ({media_type}).")]
    Unsupported { media_type: String },
    #[error("This Orbit document is too large to show here ({}).", format_size(*size_bytes))]
    TooLarge { size_bytes: u64 },
    #[error("The Orbit Gateway answered {status}: {message}")]
    Gateway { status: u16, message: String },
    #[error("The Orbit Gateway sent an answer Conn could not read: {0}")]
    InvalidResponse(String),
    #[error("That is not an Orbit document link.")]
    InvalidReference,
}

/// `1.5 MiB`, `640 KiB`, `12 B`.
fn format_size(bytes: u64) -> String {
    const KIB: f64 = 1024.0;
    let value = bytes as f64;
    if value >= KIB * KIB {
        format!("{:.1} MiB", value / (KIB * KIB))
    } else if value >= KIB {
        format!("{:.0} KiB", value / KIB)
    } else {
        format!("{bytes} B")
    }
}

/// The extension of `name`, lowercased.
fn extension(name: &str) -> Option<String> {
    let (stem, ext) = name.rsplit_once('.')?;
    (!stem.is_empty() && !ext.is_empty()).then(|| ext.to_ascii_lowercase())
}

/// The media type without its parameters, lowercased.
fn bare_media_type(media_type: &str) -> String {
    media_type
        .split(';')
        .next()
        .unwrap_or_default()
        .trim()
        .to_ascii_lowercase()
}

/// How a file named `name` of `media_type` and `size_bytes` shows, or why it cannot: images
/// (`.png`, `.jpg`, `.jpeg`, `.gif`, `.webp`, `.svg`, `.bmp`) up to 10 MiB, and text up to
/// 1 MiB. Anything else, such as an archive, is unsupported.
///
/// # Errors
/// [`OrbitDocumentError::Unsupported`] for a binary type, [`OrbitDocumentError::TooLarge`] for a
/// document over its limit.
pub fn classify(
    name: &str,
    media_type: &str,
    size_bytes: u64,
) -> Result<OrbitDocumentFormat, OrbitDocumentError> {
    let media = bare_media_type(media_type);
    let ext = extension(name);
    let image = IMAGE_EXTENSIONS
        .iter()
        .find(|(candidate, mime)| ext.as_deref() == Some(*candidate) || media == *mime)
        .map(|(_, mime)| *mime);
    if let Some(mime) = image {
        if size_bytes > MAX_IMAGE_BYTES {
            return Err(OrbitDocumentError::TooLarge { size_bytes });
        }
        return Ok(OrbitDocumentFormat::Image(mime));
    }
    let text_media = media.starts_with("text/")
        || TEXT_MEDIA_TYPES.contains(&media.as_str())
        || media.ends_with("+json")
        || media.ends_with("+xml");
    let generic = media.is_empty() || media == "application/octet-stream";
    let text_ext = ext
        .as_deref()
        .is_some_and(|ext| TEXT_EXTENSIONS.contains(&ext));
    if !(text_media || (generic && text_ext)) {
        return Err(OrbitDocumentError::Unsupported {
            media_type: unsupported_label(&media),
        });
    }
    if size_bytes > MAX_TEXT_BYTES {
        return Err(OrbitDocumentError::TooLarge { size_bytes });
    }
    Ok(OrbitDocumentFormat::Text)
}

/// The media type an unsupported-type message names.
fn unsupported_label(media_type: &str) -> String {
    let media = bare_media_type(media_type);
    if media.is_empty() {
        "unknown type".to_owned()
    } else {
        media
    }
}

/// Downloaded bytes as text: valid UTF-8 without a NUL byte, else `None` (binary).
fn text_of(bytes: Vec<u8>) -> Option<String> {
    if bytes.contains(&0) {
        return None;
    }
    String::from_utf8(bytes).ok()
}

/// Reads Orbit Project documents over [`GatewayTransport`].
#[derive(Clone)]
pub struct OrbitDocumentsClient {
    transport: Arc<dyn GatewayTransport>,
}

impl std::fmt::Debug for OrbitDocumentsClient {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("OrbitDocumentsClient")
            .finish_non_exhaustive()
    }
}

const _: () = {
    const fn assert_send_sync<T: Send + Sync>() {}
    assert_send_sync::<OrbitDocumentsClient>();
};

/// `{"data": …}`.
#[derive(Deserialize)]
struct Envelope<T> {
    data: T,
}

#[derive(Deserialize)]
struct DownloadData {
    entry_id: i64,
    revision: i64,
    version: OrbitDocumentVersion,
    content_base64: String,
}

impl OrbitDocumentsClient {
    /// A client over the live [`OrbitGateway`].
    ///
    /// # Errors
    /// Returns [`GatewayError`] if the HTTP client cannot be built.
    pub fn live() -> Result<Self, GatewayError> {
        Ok(Self::new(Arc::new(OrbitGateway::new()?)))
    }

    /// A client over any [`GatewayTransport`].
    #[must_use]
    pub fn new(transport: Arc<dyn GatewayTransport>) -> Self {
        Self { transport }
    }

    /// The entry (`GET /api/v1/projects/{project}/documents/{entry}`).
    ///
    /// # Errors
    /// See [`OrbitDocumentError`].
    pub async fn entry(
        &self,
        project: &str,
        entry: u64,
    ) -> Result<OrbitDocumentEntry, OrbitDocumentError> {
        let request = checked(
            GatewayRequest::get(format!("/projects/{project}/documents/{entry}")).at_root(),
        )?;
        let response = self.send(request).await?;
        decode::<OrbitDocumentEntry>(&response)
    }

    /// The text (`GET /api/v1/projects/{project}/documents/{entry}/content`).
    ///
    /// # Errors
    /// See [`OrbitDocumentError`].
    pub async fn content(
        &self,
        project: &str,
        entry: u64,
    ) -> Result<OrbitDocumentText, OrbitDocumentError> {
        let request = checked(
            GatewayRequest::get(format!("/projects/{project}/documents/{entry}/content")).at_root(),
        )?;
        let response = self.send(request).await?;
        decode::<OrbitDocumentText>(&response)
    }

    /// The bytes (`GET /api/v1/projects/{project}/documents/{entry}/download`, which the
    /// Gateway answers with base64 content because the client asks for `application/json`).
    ///
    /// # Errors
    /// See [`OrbitDocumentError`].
    pub async fn download(
        &self,
        project: &str,
        entry: u64,
    ) -> Result<OrbitDocumentBytes, OrbitDocumentError> {
        let request = checked(
            GatewayRequest::get(format!("/projects/{project}/documents/{entry}/download"))
                .at_root(),
        )?
        .with_timeout(DOWNLOAD_TIMEOUT);
        let response = self.send(request).await?;
        let data = decode::<DownloadData>(&response)?;
        let bytes = decode_base64(&data.content_base64).ok_or_else(|| {
            OrbitDocumentError::InvalidResponse("the document bytes are not base64".to_owned())
        })?;
        Ok(OrbitDocumentBytes {
            entry_id: data.entry_id,
            revision: data.revision,
            version: data.version,
            bytes,
        })
    }

    /// The document ready to show: the entry decides whether its text or its bytes are read.
    ///
    /// # Errors
    /// See [`OrbitDocumentError`]: a missing, archived or folder entry, an unsupported or
    /// oversized type, a refusal, or an unreachable Gateway.
    pub async fn load(
        &self,
        project: &str,
        entry: u64,
    ) -> Result<OrbitDocument, OrbitDocumentError> {
        let found = self.entry(project, entry).await?;
        if found.is_folder() {
            return Err(OrbitDocumentError::Folder);
        }
        if found.is_archived {
            return Err(OrbitDocumentError::Archived);
        }
        let version = found.current_version.ok_or(OrbitDocumentError::Empty)?;
        let path = if found.path.trim().is_empty() {
            found.name.clone()
        } else {
            found.path
        };
        match classify(&found.name, &version.media_type, version.size_bytes)? {
            OrbitDocumentFormat::Text
                if !HUB_INLINE_TYPES.contains(&version.media_type.as_str()) =>
            {
                let bytes = self.download(project, entry).await?;
                let media_type = bytes.version.media_type;
                let text = text_of(bytes.bytes).ok_or_else(|| OrbitDocumentError::Unsupported {
                    media_type: unsupported_label(&media_type),
                })?;
                Ok(OrbitDocument {
                    entry_id: found.id,
                    name: found.name,
                    path,
                    revision: bytes.revision,
                    media_type,
                    size_bytes: bytes.version.size_bytes,
                    body: OrbitDocumentBody::Text(text),
                })
            }
            OrbitDocumentFormat::Text => {
                // Hub refuses inline text it cannot read (a NUL byte, invalid UTF-8) with 422
                // `not_editable`; in a read-only viewer that is an unsupported document.
                let text = self
                    .content(project, entry)
                    .await
                    .map_err(|error| match error {
                        OrbitDocumentError::Gateway { status: 422, .. } => {
                            OrbitDocumentError::Unsupported {
                                media_type: unsupported_label(&version.media_type),
                            }
                        }
                        error => error,
                    })?;
                Ok(OrbitDocument {
                    entry_id: found.id,
                    name: found.name,
                    path,
                    revision: text.revision,
                    media_type: text.version.media_type,
                    size_bytes: text.version.size_bytes,
                    body: OrbitDocumentBody::Text(text.content_text),
                })
            }
            OrbitDocumentFormat::Image(mime) => {
                let bytes = self.download(project, entry).await?;
                Ok(OrbitDocument {
                    entry_id: found.id,
                    name: found.name,
                    path,
                    revision: bytes.revision,
                    media_type: bytes.version.media_type,
                    size_bytes: bytes.version.size_bytes,
                    body: OrbitDocumentBody::Image {
                        mime,
                        bytes: bytes.bytes,
                    },
                })
            }
        }
    }

    /// An image document's bytes and media type, for an image a Markdown document shows inline.
    ///
    /// # Errors
    /// See [`OrbitDocumentError`]; a document that is not an image is
    /// [`OrbitDocumentError::Unsupported`].
    pub async fn load_image(
        &self,
        project: &str,
        entry: u64,
    ) -> Result<(&'static str, Vec<u8>), OrbitDocumentError> {
        match self.load(project, entry).await?.body {
            OrbitDocumentBody::Image { mime, bytes } => Ok((mime, bytes)),
            OrbitDocumentBody::Text(_) => Err(OrbitDocumentError::Unsupported {
                media_type: "not an image".to_owned(),
            }),
        }
    }

    async fn send(&self, request: GatewayRequest) -> Result<GatewayResponse, OrbitDocumentError> {
        let response = self
            .transport
            .send(request)
            .await
            .map_err(|error| match error {
                GatewayError::Timeout => OrbitDocumentError::Timeout,
                GatewayError::PathNotAllowed | GatewayError::QueryNotAllowed => {
                    OrbitDocumentError::InvalidReference
                }
                GatewayError::InvalidRequest(message) | GatewayError::Network(message) => {
                    OrbitDocumentError::Unreachable(message)
                }
            })?;
        match response.status {
            200..=299 => Ok(response),
            404 => Err(OrbitDocumentError::NotFound),
            401 | 403 => Err(OrbitDocumentError::Forbidden),
            413 => Err(OrbitDocumentError::TooLarge {
                size_bytes: MAX_IMAGE_BYTES + 1,
            }),
            status => Err(OrbitDocumentError::Gateway {
                status,
                message: error_message(&response.body),
            }),
        }
    }
}

/// The document call, when the allowlist admits it (a valid project key and entry id).
fn checked(request: GatewayRequest) -> Result<GatewayRequest, OrbitDocumentError> {
    super::gateway::checked_url(&request).map_err(|_| OrbitDocumentError::InvalidReference)?;
    Ok(request)
}

fn decode<T: serde::de::DeserializeOwned>(
    response: &GatewayResponse,
) -> Result<T, OrbitDocumentError> {
    let mut deserializer = serde_json::Deserializer::from_str(&response.body);
    serde_path_to_error::deserialize::<_, Envelope<T>>(&mut deserializer)
        .map(|envelope| envelope.data)
        .map_err(|error| {
            // The path names the field, never the document's contents.
            OrbitDocumentError::InvalidResponse(format!("unexpected `{}`", error.path()))
        })
}

/// The Gateway error body's `error.message`, or a plain word when it has none. The message is
/// capped so a large answer cannot fill the panel.
fn error_message(body: &str) -> String {
    let message = serde_json::from_str::<serde_json::Value>(body)
        .ok()
        .and_then(|value| {
            value
                .pointer("/error/message")
                .and_then(serde_json::Value::as_str)
                .map(str::to_owned)
        })
        .unwrap_or_else(|| "request failed".to_owned());
    message.chars().take(200).collect()
}

/// Standard base64 (with or without padding; whitespace ignored), or `None` when malformed.
#[must_use]
pub fn decode_base64(input: &str) -> Option<Vec<u8>> {
    fn value(byte: u8) -> Option<u32> {
        match byte {
            b'A'..=b'Z' => Some(u32::from(byte - b'A')),
            b'a'..=b'z' => Some(u32::from(byte - b'a') + 26),
            b'0'..=b'9' => Some(u32::from(byte - b'0') + 52),
            b'+' => Some(62),
            b'/' => Some(63),
            _ => None,
        }
    }
    let mut out = Vec::with_capacity(input.len() / 4 * 3);
    let mut buffer = 0u32;
    let mut bits = 0u32;
    let mut padding = 0usize;
    for byte in input.bytes() {
        if byte.is_ascii_whitespace() {
            continue;
        }
        if byte == b'=' {
            padding += 1;
            continue;
        }
        if padding > 0 {
            return None;
        }
        buffer = (buffer << 6) | value(byte)?;
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push(((buffer >> bits) & 0xff) as u8);
        }
    }
    // Leftover bits must be zero padding of the last byte, and at most two `=`.
    if padding > 2 || bits >= 6 || (buffer & ((1 << bits) - 1)) != 0 {
        return None;
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gateway::{BoxFuture, GatewayMethod, checked_url};
    use serde_json::json;
    use std::sync::Mutex;

    type Handler = Box<dyn FnMut(GatewayRequest) -> Result<GatewayResponse, GatewayError> + Send>;

    struct Scripted {
        handler: Mutex<Handler>,
        seen: Mutex<Vec<String>>,
    }

    impl Scripted {
        fn new(
            handler: impl FnMut(GatewayRequest) -> Result<GatewayResponse, GatewayError>
            + Send
            + 'static,
        ) -> Arc<Self> {
            Arc::new(Self {
                handler: Mutex::new(Box::new(handler)),
                seen: Mutex::new(Vec::new()),
            })
        }

        fn seen(&self) -> Vec<String> {
            self.seen.lock().expect("seen").clone()
        }
    }

    impl GatewayTransport for Scripted {
        fn send(
            &self,
            request: GatewayRequest,
        ) -> BoxFuture<'_, Result<GatewayResponse, GatewayError>> {
            // Every call the reader makes must pass the allowlist, as the live Gateway checks.
            assert_eq!(request.method, GatewayMethod::Get);
            assert!(checked_url(&request).is_ok(), "{request:?}");
            self.seen.lock().expect("seen").push(request.path.clone());
            let answer = (self.handler.lock().expect("handler"))(request);
            Box::pin(async move { answer })
        }
    }

    fn ok(body: serde_json::Value) -> Result<GatewayResponse, GatewayError> {
        Ok(GatewayResponse {
            status: 200,
            body: body.to_string(),
        })
    }

    fn status(status: u16, body: &str) -> Result<GatewayResponse, GatewayError> {
        Ok(GatewayResponse {
            status,
            body: body.to_owned(),
        })
    }

    fn version(media_type: &str, size: u64) -> serde_json::Value {
        json!({
            "id": 7, "number": 1, "media_type": media_type, "size_bytes": size,
            "sha256": "0".repeat(64), "created_at": "2026-12-01T00:00:00Z", "created_by_node": null
        })
    }

    fn entry(name: &str, path: &str, media_type: &str, size: u64) -> serde_json::Value {
        json!({"data": {
            "id": 341, "project_id": 1, "kind": "file", "parent_id": 3, "name": name,
            "revision": 1, "archived_at": null, "created_at": "2026-12-01T00:00:00Z",
            "updated_at": "2026-12-01T00:00:00Z", "path": path, "is_archived": false,
            "current_version": version(media_type, size),
            "link": "[x](orbit://document/orbit/341)"
        }})
    }

    #[test]
    fn a_document_url_at_either_hub_name_names_its_document() {
        let orbit = Some(("orbit".to_owned(), "341".to_owned()));
        for url in [
            "https://gateway.orbit/api/v1/projects/orbit/documents/341/content",
            "https://hub.orbit/api/v1/projects/orbit/documents/341/content",
            "https://gateway.orbit/api/v1/projects/orbit/documents/341",
            "https://GATEWAY.orbit:443/api/v1/projects/orbit/documents/341/content?version=2#L10",
        ] {
            assert_eq!(document_of_url(url), orbit, "{url}");
        }
        assert!(starts_document_url(
            "https://GATEWAY.orbit/api/v1/projects/orbit/documents/341"
        ));
        assert!(!starts_document_url("https://gateway.orbit/api/v1/nodes"));
        for url in [
            "http://gateway.orbit/api/v1/projects/orbit/documents/341/content",
            "https://gateway.orbit:8443/api/v1/projects/orbit/documents/341/content",
            "https://user@gateway.orbit/api/v1/projects/orbit/documents/341/content",
            "https://gateway.orbit.example/api/v1/projects/orbit/documents/341/content",
            "https://example.com/api/v1/projects/orbit/documents/341/content",
            "https://gateway.orbit/api/v1/projects/orbit",
            "conn://document/orbit/341",
        ] {
            assert_eq!(document_of_url(url), None, "{url}");
        }
    }

    #[test]
    fn allows_exactly_the_three_document_reads() {
        for path in [
            "/projects/orbit/documents/341",
            "/projects/orbit/documents/341/content",
            "/projects/orbit/documents/341/download",
            "/projects/42/documents/1/content",
            "/projects/my_project-2/documents/9/download",
        ] {
            let url = checked_url(&GatewayRequest::get(path).at_root()).expect(path);
            assert_eq!(url.path(), format!("/api/v1{path}"));
        }
        for request in [
            GatewayRequest::get("/projects/orbit/documents/341"),
            GatewayRequest::put("/projects/orbit/documents/341/content").at_root(),
            GatewayRequest::patch("/projects/orbit/documents/341").at_root(),
            GatewayRequest::delete("/projects/orbit/documents/341").at_root(),
            GatewayRequest::post("/projects/orbit/documents/341/archive").at_root(),
            GatewayRequest::get("/projects/orbit/documents").at_root(),
            GatewayRequest::get("/projects/orbit/documents/search").at_root(),
            GatewayRequest::get("/projects/orbit/documents/341/versions").at_root(),
            GatewayRequest::get("/projects/orbit/documents/0/content").at_root(),
            GatewayRequest::get("/projects/orbit/documents/01").at_root(),
            GatewayRequest::get("/projects/orbit/documents/-1").at_root(),
            GatewayRequest::get("/projects/%2e%2e/documents/1").at_root(),
            GatewayRequest::get("/projects/../documents/1").at_root(),
            GatewayRequest::get("/projects/a.b/documents/1").at_root(),
            GatewayRequest::get("/projects//documents/1").at_root(),
        ] {
            assert_eq!(
                checked_url(&request),
                Err(GatewayError::PathNotAllowed),
                "{request:?}"
            );
        }
        assert_eq!(
            checked_url(
                &GatewayRequest::get("/projects/orbit/documents/341/content")
                    .at_root()
                    .with_query("version", "2")
            ),
            Err(GatewayError::QueryNotAllowed)
        );
    }

    #[test]
    fn classifies_text_images_and_what_cannot_show() {
        use OrbitDocumentFormat::{Image, Text};
        assert_eq!(classify("Guide.md", "text/markdown", 10), Ok(Text));
        assert_eq!(classify("a.json", "application/json", 10), Ok(Text));
        assert_eq!(
            classify("a.yaml", "application/yaml; charset=utf-8", 10),
            Ok(Text)
        );
        assert_eq!(classify("a.csv", "text/csv", 10), Ok(Text));
        assert_eq!(classify("lib.rs", "application/octet-stream", 10), Ok(Text));
        assert_eq!(
            classify("shot.PNG", "image/png", 10),
            Ok(Image("image/png"))
        );
        assert_eq!(
            classify("a.jpg", "application/octet-stream", 1),
            Ok(Image("image/jpeg"))
        );
        assert_eq!(
            classify("logo", "image/svg+xml", 1),
            Ok(Image("image/svg+xml"))
        );
        assert_eq!(classify("a.webp", "image/webp", 1), Ok(Image("image/webp")));
        assert_eq!(classify("a.bmp", "image/bmp", 1), Ok(Image("image/bmp")));
        assert_eq!(classify("a.gif", "image/gif", 1), Ok(Image("image/gif")));
        assert_eq!(
            classify("logs.gz", "application/gzip", 10),
            Err(OrbitDocumentError::Unsupported {
                media_type: "application/gzip".to_owned()
            })
        );
        assert_eq!(
            classify("repo.bundle", "application/octet-stream", 10),
            Err(OrbitDocumentError::Unsupported {
                media_type: "application/octet-stream".to_owned()
            })
        );
        assert_eq!(
            classify("big.md", "text/markdown", MAX_TEXT_BYTES + 1),
            Err(OrbitDocumentError::TooLarge {
                size_bytes: MAX_TEXT_BYTES + 1
            })
        );
        assert_eq!(
            classify("edge.md", "text/markdown", MAX_TEXT_BYTES),
            Ok(Text)
        );
        assert_eq!(
            classify("huge.png", "image/png", MAX_IMAGE_BYTES + 1),
            Err(OrbitDocumentError::TooLarge {
                size_bytes: MAX_IMAGE_BYTES + 1
            })
        );
        assert_eq!(
            OrbitDocumentError::TooLarge {
                size_bytes: 3 * 1024 * 1024 / 2
            }
            .to_string(),
            "This Orbit document is too large to show here (1.5 MiB)."
        );
    }

    #[tokio::test]
    async fn loads_a_markdown_document_through_entry_then_content() {
        let gateway = Scripted::new(|request| match request.path.as_str() {
            "/projects/orbit/documents/341" => ok(entry(
                "Migration orchestrator guide.md",
                "Orbit - Hub and Commander implementation plan/Migration orchestrator guide.md",
                "text/markdown",
                12,
            )),
            "/projects/orbit/documents/341/content" => ok(json!({"data": {
                "entry_id": 341, "revision": 1, "link": "[x](orbit://document/orbit/341)",
                "version": version("text/markdown", 12), "content_text": "# Guide\n\nHello"
            }})),
            other => panic!("unexpected {other}"),
        });
        let client = OrbitDocumentsClient::new(gateway.clone());
        let document = client.load("orbit", 341).await.expect("loaded");
        assert_eq!(document.entry_id, 341);
        assert_eq!(document.revision, 1);
        assert_eq!(
            document.path,
            "Orbit - Hub and Commander implementation plan/Migration orchestrator guide.md"
        );
        assert_eq!(
            document.body,
            OrbitDocumentBody::Text("# Guide\n\nHello".into())
        );
        assert_eq!(
            gateway.seen(),
            [
                "/projects/orbit/documents/341",
                "/projects/orbit/documents/341/content"
            ]
        );
        // Debug output never carries the text.
        assert!(!format!("{document:?}").contains("Hello"));
    }

    #[tokio::test]
    async fn downloads_text_hub_does_not_serve_inline() {
        // Hub stores an uploaded `main.rs` as application/octet-stream and answers its
        // `…/content` with 422, so the reader downloads it and reads the bytes as UTF-8.
        let gateway = Scripted::new(|request| match request.path.as_str() {
            "/projects/orbit/documents/12" => ok(entry(
                "main.rs",
                "src/main.rs",
                "application/octet-stream",
                12,
            )),
            "/projects/orbit/documents/12/download" => ok(json!({"data": {
                "entry_id": 12, "revision": 2, "link": "x",
                "version": version("application/octet-stream", 12),
                // "fn main() {}"
                "content_base64": "Zm4gbWFpbigpIHt9"
            }})),
            "/projects/orbit/documents/12/content" => status(
                422,
                r#"{"error":{"code":"project_documents.not_editable","message":"Document cannot be edited inline."}}"#,
            ),
            other => panic!("unexpected {other}"),
        });
        let client = OrbitDocumentsClient::new(gateway.clone());
        let document = client.load("orbit", 12).await.expect("loaded");
        assert_eq!(document.revision, 2);
        assert_eq!(
            document.body,
            OrbitDocumentBody::Text("fn main() {}".into())
        );
        assert_eq!(
            gateway.seen(),
            [
                "/projects/orbit/documents/12",
                "/projects/orbit/documents/12/download"
            ]
        );

        // Bytes that are not text (a NUL byte) are unsupported, not garbled.
        let binary = Scripted::new(|request| match request.path.as_str() {
            "/projects/orbit/documents/13" => {
                ok(entry("data.py", "data.py", "application/octet-stream", 3))
            }
            "/projects/orbit/documents/13/download" => ok(json!({"data": {
                "entry_id": 13, "revision": 1, "link": "x",
                "version": version("application/octet-stream", 3), "content_base64": "YQBi"
            }})),
            other => panic!("unexpected {other}"),
        });
        assert_eq!(
            OrbitDocumentsClient::new(binary).load("orbit", 13).await,
            Err(OrbitDocumentError::Unsupported {
                media_type: "application/octet-stream".to_owned()
            })
        );

        // Other text types Hub does not serve inline, such as XML, download too.
        let xml = Scripted::new(|request| match request.path.as_str() {
            "/projects/orbit/documents/14" => {
                ok(entry("feed.xml", "feed.xml", "application/xml", 4))
            }
            "/projects/orbit/documents/14/download" => ok(json!({"data": {
                "entry_id": 14, "revision": 1, "link": "x",
                "version": version("application/xml", 4), "content_base64": "PGEvPg=="
            }})),
            other => panic!("unexpected {other}"),
        });
        assert_eq!(
            OrbitDocumentsClient::new(xml)
                .load("orbit", 14)
                .await
                .map(|d| d.body),
            Ok(OrbitDocumentBody::Text("<a/>".into()))
        );

        // Inline text Hub still refuses (422) reads as unsupported, never as an edit error.
        let refused = Scripted::new(|request| match request.path.as_str() {
            "/projects/orbit/documents/15" => ok(entry("notes.md", "notes.md", "text/markdown", 3)),
            "/projects/orbit/documents/15/content" => status(
                422,
                r#"{"error":{"code":"project_documents.not_editable","message":"Document cannot be edited inline."}}"#,
            ),
            other => panic!("unexpected {other}"),
        });
        assert_eq!(
            OrbitDocumentsClient::new(refused).load("orbit", 15).await,
            Err(OrbitDocumentError::Unsupported {
                media_type: "text/markdown".to_owned()
            })
        );
    }

    #[tokio::test]
    async fn loads_an_image_document_through_download() {
        let gateway = Scripted::new(|request| match request.path.as_str() {
            "/projects/orbit/documents/9" => {
                ok(entry("shot.png", "Shots/shot.png", "image/png", 4))
            }
            "/projects/orbit/documents/9/download" => {
                assert!(request.timeout.is_some());
                ok(json!({"data": {
                    "entry_id": 9, "revision": 3, "link": "x",
                    "version": version("image/png", 4), "content_base64": "iVBORw=="
                }}))
            }
            other => panic!("unexpected {other}"),
        });
        let client = OrbitDocumentsClient::new(gateway.clone());
        let document = client.load("orbit", 9).await.expect("loaded");
        assert_eq!(document.revision, 3);
        assert_eq!(
            document.body,
            OrbitDocumentBody::Image {
                mime: "image/png",
                bytes: vec![0x89, b'P', b'N', b'G']
            }
        );
        assert_eq!(
            client.load_image("orbit", 9).await,
            Ok(("image/png", vec![0x89, b'P', b'N', b'G']))
        );
    }

    #[tokio::test]
    async fn says_why_a_document_cannot_show() {
        let not_found = Scripted::new(|_| {
            status(
                404,
                r#"{"error":{"code":"not_found","message":"Not found"}}"#,
            )
        });
        assert_eq!(
            OrbitDocumentsClient::new(not_found)
                .load("orbit", 999_999)
                .await,
            Err(OrbitDocumentError::NotFound)
        );
        let forbidden = Scripted::new(|_| status(403, "{}"));
        assert_eq!(
            OrbitDocumentsClient::new(forbidden).load("orbit", 1).await,
            Err(OrbitDocumentError::Forbidden)
        );
        let down = Scripted::new(|_| Err(GatewayError::Network("connection refused".into())));
        assert_eq!(
            OrbitDocumentsClient::new(down).load("orbit", 1).await,
            Err(OrbitDocumentError::Unreachable("connection refused".into()))
        );
        let slow = Scripted::new(|_| Err(GatewayError::Timeout));
        assert_eq!(
            OrbitDocumentsClient::new(slow).load("orbit", 1).await,
            Err(OrbitDocumentError::Timeout)
        );
        let disabled = Scripted::new(|_| {
            status(
                409,
                r#"{"error":{"code":"conflict","message":"Documents is disabled"}}"#,
            )
        });
        assert_eq!(
            OrbitDocumentsClient::new(disabled).load("orbit", 1).await,
            Err(OrbitDocumentError::Gateway {
                status: 409,
                message: "Documents is disabled".into()
            })
        );
        // A binary document is refused from its entry: its bytes are never asked for.
        let archive = Scripted::new(|request| {
            assert_eq!(request.path, "/projects/orbit/documents/5");
            ok(entry("logs.gz", "logs.gz", "application/gzip", 10))
        });
        assert_eq!(
            OrbitDocumentsClient::new(archive.clone())
                .load("orbit", 5)
                .await,
            Err(OrbitDocumentError::Unsupported {
                media_type: "application/gzip".into()
            })
        );
        assert_eq!(archive.seen().len(), 1);
        let folder = Scripted::new(|_| {
            let mut body = entry("Plans", "Plans", "text/plain", 0);
            body["data"]["kind"] = json!("folder");
            body["data"]["current_version"] = json!(null);
            ok(body)
        });
        assert_eq!(
            OrbitDocumentsClient::new(folder).load("orbit", 3).await,
            Err(OrbitDocumentError::Folder)
        );
        let archived = Scripted::new(|_| {
            let mut body = entry("Old.md", "Old.md", "text/markdown", 1);
            body["data"]["is_archived"] = json!(true);
            ok(body)
        });
        assert_eq!(
            OrbitDocumentsClient::new(archived).load("orbit", 3).await,
            Err(OrbitDocumentError::Archived)
        );
        let garbled = Scripted::new(|_| status(200, r#"{"data":{"id":"x"}}"#));
        assert!(matches!(
            OrbitDocumentsClient::new(garbled).load("orbit", 3).await,
            Err(OrbitDocumentError::InvalidResponse(_))
        ));
        // A reference the allowlist refuses never reaches the transport.
        let never = Scripted::new(|request| panic!("sent {request:?}"));
        assert_eq!(
            OrbitDocumentsClient::new(never.clone())
                .load("../x", 1)
                .await,
            Err(OrbitDocumentError::InvalidReference)
        );
        assert_eq!(
            OrbitDocumentsClient::new(never.clone())
                .load("orbit", 0)
                .await,
            Err(OrbitDocumentError::InvalidReference)
        );
        assert!(never.seen().is_empty());
    }

    #[test]
    fn decodes_base64() {
        assert_eq!(decode_base64(""), Some(vec![]));
        assert_eq!(decode_base64("aGk="), Some(b"hi".to_vec()));
        assert_eq!(decode_base64("aGk"), Some(b"hi".to_vec()));
        assert_eq!(decode_base64("aGVs\nbG8="), Some(b"hello".to_vec()));
        assert_eq!(decode_base64("+/8="), Some(vec![0xfb, 0xff]));
        assert_eq!(decode_base64("a!=="), None);
        assert_eq!(decode_base64("aGk=x"), None);
        assert_eq!(decode_base64("aGl="), None);
    }
}
