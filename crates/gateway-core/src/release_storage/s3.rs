//! Zero-SDK hardened path-style S3 client signed with AWS Signature Version 4.
//!
//! Mirrors the hardened SigV4 posture of `ext-documents`:
//! - built strictly on [`orbit_http::hardened_client`] (no redirects, no host proxy, explicit
//!   connect/read timeouts, rustls TLS),
//! - path-style object URLs (`/<bucket>/<key>`),
//! - streaming multipart uploads in 8 MiB chunks from disk (never buffering 200+ MiB archives in
//!   RAM), falling back to a single `PUT` for small files `< 8 MiB`, and calling
//!   `AbortMultipartUpload` on any chunk error,
//! - query-string SigV4 presigned `GET` URLs (`X-Amz-Algorithm=AWS4-HMAC-SHA256`),
//! - never leaks credentials, signed headers, or raw provider response bodies in error messages.

use std::fmt;
use std::path::Path;
use std::time::Duration;

use axum::body::Bytes;
use chrono::{DateTime, Utc};
use data_encoding::HEXLOWER;
use hmac::{Hmac, Mac};
use percent_encoding::{AsciiSet, NON_ALPHANUMERIC, utf8_percent_encode};
use reqwest::{
    Client, ClientBuilder, Method, Response, StatusCode,
    header::{AUTHORIZATION, CONTENT_LENGTH, CONTENT_TYPE, ETAG, HeaderValue, InvalidHeaderValue},
};
use sha2::{Digest as _, Sha256};
use tokio::io::AsyncReadExt as _;
use url::{Position, Url};

/// Standard AWS SigV4 URI component encoding (unreserved: `A-Za-z0-9-._~`).
const SIGV4_QUERY: &AsciiSet = &NON_ALPHANUMERIC
    .remove(b'-')
    .remove(b'.')
    .remove(b'_')
    .remove(b'~');

/// AWS SigV4 URI path encoding (same as [`SIGV4_QUERY`] except `/` is preserved).
const SIGV4_PATH: &AsciiSet = &SIGV4_QUERY.remove(b'/');

const SIGNED_HEADERS: &str = "host;x-amz-content-sha256;x-amz-date";

/// Default streaming multipart upload chunk size: 8 MiB (above S3's 5 MiB minimum part size).
pub const MULTIPART_CHUNK_BYTES: usize = 8 * 1024 * 1024;

/// Maximum number of parts allowed by the S3 multipart upload specification.
const MAX_MULTIPART_PARTS: usize = 10_000;

/// Maximum bytes accepted for small S3 XML control responses (`CreateMultipartUpload`,
/// `CompleteMultipartUpload`, `ListObjectsV2`).
const MAX_XML_RESPONSE_BYTES: usize = 4 * 1024 * 1024;

/// Maximum pages followed by `list_objects_v2` to guard against broken pagination loops.
const MAX_LIST_PAGES: usize = 1_000;

/// Default per-request timeout for metadata/control S3 operations.
const METADATA_REQUEST_TIMEOUT: Duration = Duration::from_secs(30);

/// Per-request timeout for uploading a single 8 MiB chunk or small object.
const UPLOAD_PART_TIMEOUT: Duration = Duration::from_secs(120);

/// Maximum presigned GET TTL permitted by AWS SigV4 (7 days).
pub const MAX_PRESIGN_TTL_SECS: u64 = 7 * 24 * 60 * 60;

/// Default presigned GET TTL (15 minutes).
pub const DEFAULT_PRESIGN_TTL_SECS: u64 = 900;

/// Validated S3 destination coordinates.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct S3Destination {
    pub endpoint: Url,
    pub region: String,
    pub bucket: String,
}

/// Borrowed S3 credentials. Custom [`fmt::Debug`] always redacts keys.
#[derive(Clone, Copy)]
pub struct S3Credentials<'a> {
    pub access_key_id: &'a str,
    pub secret_access_key: &'a str,
}

impl fmt::Debug for S3Credentials<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("S3Credentials")
            .field("access_key_id", &"<redacted>")
            .field("secret_access_key", &"<redacted>")
            .finish()
    }
}

/// Metadata returned by `HEAD` or `PUT` on an S3 object.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ObjectHead {
    pub content_length: u64,
    pub etag: Option<String>,
}

/// One object entry returned by `ListObjectsV2`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ListedObject {
    pub key: String,
    pub size: u64,
    pub last_modified: Option<DateTime<Utc>>,
    pub etag: Option<String>,
}

/// Errors returned by the zero-SDK S3 client.
///
/// Intentionally keeps provider response bodies, credentials, URLs, and authorization headers out
/// of the error path.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum S3Error {
    /// Invalid key, TTL, part size, or local request parameter.
    InvalidInput(String),
    /// Local file I/O failure while streaming an upload from disk.
    LocalIo(String),
    /// Transport, TLS, timeout, or connection failure reaching S3.
    Transport,
    /// Non-success HTTP status or malformed XML/headers returned by S3.
    Response { status: Option<u16>, reason: String },
}

impl fmt::Display for S3Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidInput(msg) => write!(f, "invalid S3 input: {msg}"),
            Self::LocalIo(msg) => write!(f, "local file I/O failed: {msg}"),
            Self::Transport => f.write_str("S3 transport request failed"),
            Self::Response {
                status: Some(code),
                reason,
            } => write!(f, "S3 returned HTTP {code}: {reason}"),
            Self::Response {
                status: None,
                reason,
            } => write!(f, "S3 returned an invalid response: {reason}"),
        }
    }
}

impl std::error::Error for S3Error {}

/// Builds a hardened [`reqwest::Client`] for S3 requests (no redirects, no host proxy).
pub fn http_client() -> Result<Client, S3Error> {
    http_client_builder()
        .build()
        .map_err(|_| S3Error::Transport)
}

/// Returns the hardened [`reqwest::ClientBuilder`] used by [`http_client`] and tests.
pub fn http_client_builder() -> ClientBuilder {
    orbit_http::hardened_client(Duration::from_secs(5), Duration::from_secs(30))
}

/// Path-style SigV4 S3 client bound to one destination and credential pair.
pub struct S3Client<'a> {
    http: &'a Client,
    destination: &'a S3Destination,
    credentials: S3Credentials<'a>,
}

impl fmt::Debug for S3Client<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("S3Client")
            .field("destination", self.destination)
            .field("credentials", &self.credentials)
            .finish_non_exhaustive()
    }
}

impl<'a> S3Client<'a> {
    #[must_use]
    pub fn new(
        http: &'a Client,
        destination: &'a S3Destination,
        credentials: S3Credentials<'a>,
    ) -> Self {
        Self {
            http,
            destination,
            credentials,
        }
    }

    /// Non-mutating bucket accessibility probe (`GET /<bucket>?list-type=2&max-keys=1`).
    pub async fn probe(&self) -> Result<(), S3Error> {
        let query = [("list-type", "2"), ("max-keys", "1")];
        let response = self
            .send_signed(
                &Method::GET,
                None,
                &query,
                Bytes::new(),
                None,
                METADATA_REQUEST_TIMEOUT,
            )
            .await?;
        let status = response.status();
        if !status.is_success() {
            return Err(S3Error::Response {
                status: Some(status.as_u16()),
                reason: "bucket probe failed".into(),
            });
        }
        let body = read_bounded_xml(response).await?;
        if body.contains("<Error>") {
            return Err(S3Error::Response {
                status: Some(status.as_u16()),
                reason: "bucket probe returned XML error".into(),
            });
        }
        Ok(())
    }

    /// Performs `HEAD /<bucket>/<key>`. Returns `Ok(None)` when the object does not exist (`404`).
    pub async fn head_object(&self, key: &str) -> Result<Option<ObjectHead>, S3Error> {
        validate_object_key(key)?;
        let response = self
            .send_signed(
                &Method::HEAD,
                Some(key),
                &[],
                Bytes::new(),
                None,
                METADATA_REQUEST_TIMEOUT,
            )
            .await?;
        let status = response.status();
        if status == StatusCode::NOT_FOUND {
            return Ok(None);
        }
        if !status.is_success() {
            return Err(S3Error::Response {
                status: Some(status.as_u16()),
                reason: "HEAD object failed".into(),
            });
        }
        let content_length = response
            .headers()
            .get(CONTENT_LENGTH)
            .and_then(|v| v.to_str().ok())
            .and_then(|s| s.trim().parse::<u64>().ok())
            .ok_or_else(|| S3Error::Response {
                status: Some(status.as_u16()),
                reason: "HEAD object response missing valid Content-Length".into(),
            })?;
        let etag = extract_etag(response.headers());
        Ok(Some(ObjectHead {
            content_length,
            etag,
        }))
    }

    /// Performs bounded `GET /<bucket>/<key>`. Returns `Ok(None)` on `404`.
    pub async fn get_object_bytes(
        &self,
        key: &str,
        max_bytes: usize,
    ) -> Result<Option<Vec<u8>>, S3Error> {
        validate_object_key(key)?;
        let response = self
            .send_signed(
                &Method::GET,
                Some(key),
                &[],
                Bytes::new(),
                None,
                METADATA_REQUEST_TIMEOUT,
            )
            .await?;
        let status = response.status();
        if status == StatusCode::NOT_FOUND {
            return Ok(None);
        }
        if !status.is_success() {
            return Err(S3Error::Response {
                status: Some(status.as_u16()),
                reason: "GET object failed".into(),
            });
        }
        let bytes = orbit_http::read_bounded_bytes(response, max_bytes)
            .await
            .map_err(|err| match err {
                orbit_http::BodyError::Transport(_) => S3Error::Transport,
                _ => S3Error::Response {
                    status: Some(status.as_u16()),
                    reason: "GET object exceeded maximum byte limit".into(),
                },
            })?;
        Ok(Some(bytes))
    }

    /// Uploads in-memory bytes via single `PUT /<bucket>/<key>`.
    pub async fn put_object_bytes(
        &self,
        key: &str,
        bytes: impl Into<Bytes>,
        content_type: &str,
    ) -> Result<ObjectHead, S3Error> {
        validate_object_key(key)?;
        let body = bytes.into();
        let len = body.len() as u64;
        let response = self
            .send_signed(
                &Method::PUT,
                Some(key),
                &[],
                body,
                Some(content_type),
                UPLOAD_PART_TIMEOUT,
            )
            .await?;
        let status = response.status();
        if !status.is_success() {
            return Err(S3Error::Response {
                status: Some(status.as_u16()),
                reason: "PUT object failed".into(),
            });
        }
        Ok(ObjectHead {
            content_length: len,
            etag: extract_etag(response.headers()),
        })
    }

    /// Streams a file from disk into S3 using 8 MiB multipart chunks (never buffering the full
    /// archive in RAM). Falls back to a single `PUT` for files smaller than 8 MiB, and calls
    /// `AbortMultipartUpload` on any chunk or completion failure.
    pub async fn put_multipart_from_file(
        &self,
        key: &str,
        path: &Path,
        content_type: &str,
    ) -> Result<ObjectHead, S3Error> {
        self.put_multipart_from_file_with_part_size(key, path, content_type, MULTIPART_CHUNK_BYTES)
            .await
    }

    /// Same as [`Self::put_multipart_from_file`] with an explicit chunk size (for tests).
    pub async fn put_multipart_from_file_with_part_size(
        &self,
        key: &str,
        path: &Path,
        content_type: &str,
        part_size: usize,
    ) -> Result<ObjectHead, S3Error> {
        validate_object_key(key)?;
        if part_size == 0 {
            return Err(S3Error::InvalidInput("part_size must be positive".into()));
        }
        let mut file = tokio::fs::File::open(path)
            .await
            .map_err(|err| S3Error::LocalIo(format!("open upload file: {err}")))?;
        let metadata = file
            .metadata()
            .await
            .map_err(|err| S3Error::LocalIo(format!("stat upload file: {err}")))?;
        let total_bytes = metadata.len();

        // Small files (< part_size): single PUT without multipart overhead.
        if total_bytes < part_size as u64 {
            let cap = usize::try_from(total_bytes).unwrap_or(0);
            let mut buf = Vec::with_capacity(cap);
            file.read_to_end(&mut buf)
                .await
                .map_err(|err| S3Error::LocalIo(format!("read small upload file: {err}")))?;
            return self.put_object_bytes(key, buf, content_type).await;
        }

        let estimated_parts = total_bytes.div_ceil(part_size as u64);
        if estimated_parts > MAX_MULTIPART_PARTS as u64 {
            return Err(S3Error::InvalidInput(format!(
                "file requires {estimated_parts} parts, exceeding S3 limit of {MAX_MULTIPART_PARTS}"
            )));
        }

        let upload_id = self.create_multipart_upload(key, content_type).await?;
        let upload_result: Result<ObjectHead, S3Error> = async {
            let mut completed_parts: Vec<(usize, String)> = Vec::new();
            let mut buf = vec![0u8; part_size];
            let mut part_number: usize = 0;
            let mut uploaded_bytes: u64 = 0;

            loop {
                let filled = read_full_chunk(&mut file, &mut buf).await?;
                if filled == 0 {
                    break;
                }
                part_number = part_number.saturating_add(1);
                if part_number > MAX_MULTIPART_PARTS {
                    return Err(S3Error::InvalidInput(format!(
                        "upload exceeded {MAX_MULTIPART_PARTS} multipart parts"
                    )));
                }
                let chunk = Bytes::copy_from_slice(&buf[..filled]);
                let etag = self.upload_part(key, &upload_id, part_number, chunk).await?;
                completed_parts.push((part_number, etag));
                uploaded_bytes = uploaded_bytes.saturating_add(filled as u64);
            }

            if completed_parts.is_empty() {
                return Err(S3Error::LocalIo("upload file became empty mid-read".into()));
            }
            if uploaded_bytes != total_bytes {
                return Err(S3Error::LocalIo(format!(
                    "upload file size changed during streaming (expected {total_bytes}, read {uploaded_bytes})"
                )));
            }

            let etag = self
                .complete_multipart_upload(key, &upload_id, &completed_parts)
                .await?;
            Ok(ObjectHead {
                content_length: uploaded_bytes,
                etag,
            })
        }
        .await;

        match upload_result {
            Ok(head) => Ok(head),
            Err(err) => {
                // Best-effort abort so orphaned multipart parts never accumulate in UpCloud S3.
                if let Err(abort_err) = self.abort_multipart_upload(key, &upload_id).await {
                    tracing::warn!(
                        key = %key,
                        error = %abort_err,
                        "AbortMultipartUpload failed after multipart upload error"
                    );
                }
                Err(err)
            }
        }
    }

    async fn create_multipart_upload(
        &self,
        key: &str,
        content_type: &str,
    ) -> Result<String, S3Error> {
        let query = [("uploads", "")];
        let response = self
            .send_signed(
                &Method::POST,
                Some(key),
                &query,
                Bytes::new(),
                Some(content_type),
                METADATA_REQUEST_TIMEOUT,
            )
            .await?;
        let status = response.status();
        if !status.is_success() {
            return Err(S3Error::Response {
                status: Some(status.as_u16()),
                reason: "CreateMultipartUpload failed".into(),
            });
        }
        let xml = read_bounded_xml(response).await?;
        let upload_id = extract_xml_tag(&xml, "UploadId").ok_or_else(|| S3Error::Response {
            status: Some(status.as_u16()),
            reason: "CreateMultipartUpload response missing UploadId".into(),
        })?;
        let upload_id = unescape_xml(&upload_id);
        if upload_id.is_empty() {
            return Err(S3Error::Response {
                status: Some(status.as_u16()),
                reason: "CreateMultipartUpload returned empty UploadId".into(),
            });
        }
        Ok(upload_id)
    }

    async fn upload_part(
        &self,
        key: &str,
        upload_id: &str,
        part_number: usize,
        chunk: Bytes,
    ) -> Result<String, S3Error> {
        let part_str = part_number.to_string();
        let query = [("partNumber", part_str.as_str()), ("uploadId", upload_id)];
        let response = self
            .send_signed(
                &Method::PUT,
                Some(key),
                &query,
                chunk,
                None,
                UPLOAD_PART_TIMEOUT,
            )
            .await?;
        let status = response.status();
        if !status.is_success() {
            return Err(S3Error::Response {
                status: Some(status.as_u16()),
                reason: format!("UploadPart {part_number} failed"),
            });
        }
        extract_etag(response.headers()).ok_or_else(|| S3Error::Response {
            status: Some(status.as_u16()),
            reason: format!("UploadPart {part_number} missing ETag header"),
        })
    }

    async fn complete_multipart_upload(
        &self,
        key: &str,
        upload_id: &str,
        parts: &[(usize, String)],
    ) -> Result<Option<String>, S3Error> {
        let mut xml = String::from("<CompleteMultipartUpload>");
        for (part_number, etag) in parts {
            xml.push_str("<Part><PartNumber>");
            xml.push_str(&part_number.to_string());
            xml.push_str("</PartNumber><ETag>");
            xml.push_str(&escape_xml(etag));
            xml.push_str("</ETag></Part>");
        }
        xml.push_str("</CompleteMultipartUpload>");

        let query = [("uploadId", upload_id)];
        let response = self
            .send_signed(
                &Method::POST,
                Some(key),
                &query,
                Bytes::from(xml),
                Some("application/xml"),
                METADATA_REQUEST_TIMEOUT,
            )
            .await?;
        let status = response.status();
        if !status.is_success() {
            return Err(S3Error::Response {
                status: Some(status.as_u16()),
                reason: "CompleteMultipartUpload failed".into(),
            });
        }
        let header_etag = extract_etag(response.headers());
        let body = read_bounded_xml(response).await?;
        // S3 can return HTTP 200 with an inline <Error> XML body during CompleteMultipartUpload.
        if body.contains("<Error>") {
            return Err(S3Error::Response {
                status: Some(status.as_u16()),
                reason: "CompleteMultipartUpload returned XML error".into(),
            });
        }
        let body_etag = extract_xml_tag(&body, "ETag").map(|v| unescape_xml(&v));
        Ok(body_etag.or(header_etag))
    }

    async fn abort_multipart_upload(&self, key: &str, upload_id: &str) -> Result<(), S3Error> {
        let query = [("uploadId", upload_id)];
        let response = self
            .send_signed(
                &Method::DELETE,
                Some(key),
                &query,
                Bytes::new(),
                None,
                METADATA_REQUEST_TIMEOUT,
            )
            .await?;
        let status = response.status();
        if status.is_success() || status == StatusCode::NOT_FOUND {
            Ok(())
        } else {
            Err(S3Error::Response {
                status: Some(status.as_u16()),
                reason: "AbortMultipartUpload failed".into(),
            })
        }
    }

    /// Lists all objects under `prefix` using `ListObjectsV2`, following `IsTruncated` /
    /// `NextContinuationToken` pagination cleanly.
    pub async fn list_objects_v2(&self, prefix: &str) -> Result<Vec<ListedObject>, S3Error> {
        if prefix.split('/').any(|part| matches!(part, "." | "..")) {
            return Err(S3Error::InvalidInput(
                "list prefix must not contain '.' or '..'".into(),
            ));
        }
        let mut results = Vec::new();
        let mut continuation_token: Option<String> = None;

        for _page in 0..MAX_LIST_PAGES {
            let mut query: Vec<(&str, &str)> = vec![("list-type", "2")];
            if !prefix.is_empty() {
                query.push(("prefix", prefix));
            }
            if let Some(token) = continuation_token.as_deref() {
                query.push(("continuation-token", token));
            }
            let response = self
                .send_signed(
                    &Method::GET,
                    None,
                    &query,
                    Bytes::new(),
                    None,
                    METADATA_REQUEST_TIMEOUT,
                )
                .await?;
            let status = response.status();
            if !status.is_success() {
                return Err(S3Error::Response {
                    status: Some(status.as_u16()),
                    reason: "ListObjectsV2 failed".into(),
                });
            }
            let xml = read_bounded_xml(response).await?;
            if xml.contains("<Error>") {
                return Err(S3Error::Response {
                    status: Some(status.as_u16()),
                    reason: "ListObjectsV2 returned XML error".into(),
                });
            }
            let page = parse_list_objects_v2(&xml)?;
            results.extend(page.objects);
            if page.is_truncated {
                let next = page
                    .next_continuation_token
                    .filter(|t| !t.is_empty())
                    .ok_or_else(|| S3Error::Response {
                        status: Some(status.as_u16()),
                        reason: "ListObjectsV2 marked IsTruncated without NextContinuationToken"
                            .into(),
                    })?;
                continuation_token = Some(next);
            } else {
                return Ok(results);
            }
        }

        Err(S3Error::Response {
            status: None,
            reason: format!("ListObjectsV2 exceeded {MAX_LIST_PAGES} pages"),
        })
    }

    /// Deletes one object, treating `404 Not Found` as idempotent success.
    pub async fn delete_object(&self, key: &str) -> Result<(), S3Error> {
        validate_object_key(key)?;
        let response = self
            .send_signed(
                &Method::DELETE,
                Some(key),
                &[],
                Bytes::new(),
                None,
                METADATA_REQUEST_TIMEOUT,
            )
            .await?;
        let status = response.status();
        if status.is_success() || status == StatusCode::NOT_FOUND {
            Ok(())
        } else {
            Err(S3Error::Response {
                status: Some(status.as_u16()),
                reason: "DELETE object failed".into(),
            })
        }
    }

    /// Generates an AWS SigV4 query-string presigned `GET` URL valid for `ttl_secs` seconds.
    pub fn presign_get(&self, key: &str, ttl_secs: u64) -> Result<Url, S3Error> {
        self.presign_get_at(key, ttl_secs, Utc::now())
    }

    /// Deterministic variant of [`Self::presign_get`] taking an explicit UTC signing timestamp.
    pub fn presign_get_at(
        &self,
        key: &str,
        ttl_secs: u64,
        date: DateTime<Utc>,
    ) -> Result<Url, S3Error> {
        validate_object_key(key)?;
        if ttl_secs == 0 || ttl_secs > MAX_PRESIGN_TTL_SECS {
            return Err(S3Error::InvalidInput(format!(
                "presign TTL must be between 1 and {MAX_PRESIGN_TTL_SECS} seconds"
            )));
        }

        let mut url = self.object_url(Some(key));
        let timestamp = date.format("%Y%m%dT%H%M%SZ").to_string();
        let day = date.format("%Y%m%d").to_string();
        let host = &url[Position::BeforeHost..Position::AfterPort];
        let scope = format!("{day}/{}/s3/aws4_request", self.destination.region);
        let credential = format!("{}/{scope}", self.credentials.access_key_id);
        let expires = ttl_secs.to_string();

        let query_params = [
            ("X-Amz-Algorithm", "AWS4-HMAC-SHA256"),
            ("X-Amz-Credential", credential.as_str()),
            ("X-Amz-Date", timestamp.as_str()),
            ("X-Amz-Expires", expires.as_str()),
            ("X-Amz-SignedHeaders", "host"),
        ];
        let canonical_query = canonical_query_string(&query_params);
        let canonical_path = url.path();
        let canonical_request = format!(
            "GET\n{canonical_path}\n{canonical_query}\nhost:{host}\n\nhost\nUNSIGNED-PAYLOAD"
        );
        let canonical_hash = HEXLOWER.encode(&Sha256::digest(canonical_request.as_bytes()));
        let string_to_sign = format!("AWS4-HMAC-SHA256\n{timestamp}\n{scope}\n{canonical_hash}");
        let signature = sign_string_to_sign(
            &day,
            &self.destination.region,
            self.credentials.secret_access_key,
            &string_to_sign,
        );

        let full_query = format!("{canonical_query}&X-Amz-Signature={signature}");
        url.set_query(Some(&full_query));
        Ok(url)
    }

    fn object_url(&self, key: Option<&str>) -> Url {
        let mut url = self.destination.endpoint.clone();
        let path = match key {
            Some(k) => {
                let encoded = utf8_percent_encode(k, SIGV4_PATH);
                format!("/{}/{encoded}", self.destination.bucket)
            }
            None => format!("/{}", self.destination.bucket),
        };
        url.set_path(&path);
        url.set_query(None);
        url
    }

    async fn send_signed(
        &self,
        method: &Method,
        key: Option<&str>,
        query: &[(&str, &str)],
        body: Bytes,
        content_type: Option<&str>,
        timeout: Duration,
    ) -> Result<Response, S3Error> {
        let mut url = self.object_url(key);
        let canonical_query = canonical_query_string(query);
        if !canonical_query.is_empty() {
            url.set_query(Some(&canonical_query));
        }

        let date = Utc::now();
        let timestamp = date.format("%Y%m%dT%H%M%SZ").to_string();
        let payload_hash = HEXLOWER.encode(&Sha256::digest(&body));
        let authorization = authorization_header(
            method,
            &url,
            &canonical_query,
            date,
            &payload_hash,
            self.destination,
            &self.credentials,
        )
        .map_err(|_| S3Error::Transport)?;

        let mut req = self
            .http
            .request(method.clone(), url)
            .timeout(timeout)
            .header(AUTHORIZATION, authorization)
            .header("x-amz-date", timestamp)
            .header("x-amz-content-sha256", payload_hash);

        if let Some(ct) = content_type {
            req = req.header(CONTENT_TYPE, ct);
        }

        req.body(body).send().await.map_err(|_| S3Error::Transport)
    }
}

pub(crate) fn validate_object_key(key: &str) -> Result<(), S3Error> {
    if key.is_empty()
        || key.starts_with('/')
        || key.ends_with('/')
        || key.bytes().any(|b| b == 0 || b.is_ascii_control())
        || key.split('/').any(|part| matches!(part, "" | "." | ".."))
    {
        return Err(S3Error::InvalidInput("invalid S3 object key".into()));
    }
    Ok(())
}

pub(crate) fn canonical_query_string(params: &[(&str, &str)]) -> String {
    if params.is_empty() {
        return String::new();
    }
    let mut encoded: Vec<(String, String)> = params
        .iter()
        .map(|(k, v)| {
            (
                utf8_percent_encode(k, SIGV4_QUERY).to_string(),
                utf8_percent_encode(v, SIGV4_QUERY).to_string(),
            )
        })
        .collect();
    encoded.sort();
    encoded
        .into_iter()
        .map(|(k, v)| format!("{k}={v}"))
        .collect::<Vec<_>>()
        .join("&")
}

pub(crate) fn authorization_header(
    method: &Method,
    url: &Url,
    canonical_query: &str,
    date: DateTime<Utc>,
    payload_hash: &str,
    destination: &S3Destination,
    credentials: &S3Credentials<'_>,
) -> Result<HeaderValue, InvalidHeaderValue> {
    let timestamp = date.format("%Y%m%dT%H%M%SZ").to_string();
    let day = date.format("%Y%m%d").to_string();
    let host = &url[Position::BeforeHost..Position::AfterPort];
    let path = url.path();
    let canonical = format!(
        "{method}\n{path}\n{canonical_query}\nhost:{host}\nx-amz-content-sha256:{payload_hash}\nx-amz-date:{timestamp}\n\n{SIGNED_HEADERS}\n{payload_hash}"
    );
    let scope = format!("{day}/{}/s3/aws4_request", destination.region);
    let canonical_hash = HEXLOWER.encode(&Sha256::digest(canonical.as_bytes()));
    let string_to_sign = format!("AWS4-HMAC-SHA256\n{timestamp}\n{scope}\n{canonical_hash}");
    let signature = sign_string_to_sign(
        &day,
        &destination.region,
        credentials.secret_access_key,
        &string_to_sign,
    );

    let mut value = HeaderValue::from_str(&format!(
        "AWS4-HMAC-SHA256 Credential={}/{scope}, SignedHeaders={SIGNED_HEADERS}, Signature={signature}",
        credentials.access_key_id
    ))?;
    value.set_sensitive(true);
    Ok(value)
}

pub(crate) fn sign_string_to_sign(
    day: &str,
    region: &str,
    secret_access_key: &str,
    string_to_sign: &str,
) -> String {
    let secret = format!("AWS4{secret_access_key}");
    let date_key = hmac_sha256(secret.as_bytes(), day.as_bytes());
    let region_key = hmac_sha256(&date_key, region.as_bytes());
    let service_key = hmac_sha256(&region_key, b"s3");
    let signing_key = hmac_sha256(&service_key, b"aws4_request");
    HEXLOWER.encode(&hmac_sha256(&signing_key, string_to_sign.as_bytes()))
}

pub(crate) fn hmac_sha256(key: &[u8], data: &[u8]) -> [u8; 32] {
    let mut mac = Hmac::<Sha256>::new_from_slice(key).expect("HMAC permits any key length");
    mac.update(data);
    mac.finalize().into_bytes().into()
}

fn extract_etag(headers: &reqwest::header::HeaderMap) -> Option<String> {
    headers
        .get(ETAG)
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
}

async fn read_full_chunk(file: &mut tokio::fs::File, buf: &mut [u8]) -> Result<usize, S3Error> {
    let mut filled = 0usize;
    while filled < buf.len() {
        let n = file
            .read(&mut buf[filled..])
            .await
            .map_err(|err| S3Error::LocalIo(format!("read upload chunk: {err}")))?;
        if n == 0 {
            break;
        }
        filled += n;
    }
    Ok(filled)
}

async fn read_bounded_xml(response: Response) -> Result<String, S3Error> {
    let status = response.status().as_u16();
    let bytes = orbit_http::read_bounded_bytes(response, MAX_XML_RESPONSE_BYTES)
        .await
        .map_err(|err| match err {
            orbit_http::BodyError::Transport(_) => S3Error::Transport,
            _ => S3Error::Response {
                status: Some(status),
                reason: "S3 XML response exceeded maximum size".into(),
            },
        })?;
    String::from_utf8(bytes).map_err(|_| S3Error::Response {
        status: Some(status),
        reason: "S3 XML response was not valid UTF-8".into(),
    })
}

struct ListPage {
    objects: Vec<ListedObject>,
    is_truncated: bool,
    next_continuation_token: Option<String>,
}

fn parse_list_objects_v2(xml: &str) -> Result<ListPage, S3Error> {
    let is_truncated = extract_xml_tag(xml, "IsTruncated")
        .map(|s| s.trim().eq_ignore_ascii_case("true"))
        .unwrap_or(false);
    let next_continuation_token =
        extract_xml_tag(xml, "NextContinuationToken").map(|s| unescape_xml(s.trim()));

    let mut objects = Vec::new();
    let mut cursor = xml;
    while let Some(start) = cursor.find("<Contents>") {
        let after_start = &cursor[start + "<Contents>".len()..];
        let Some(end) = after_start.find("</Contents>") else {
            return Err(S3Error::Response {
                status: None,
                reason: "ListObjectsV2 XML has unterminated <Contents> element".into(),
            });
        };
        let block = &after_start[..end];
        let key = extract_xml_tag(block, "Key")
            .map(|s| unescape_xml(&s))
            .ok_or_else(|| S3Error::Response {
                status: None,
                reason: "ListObjectsV2 <Contents> missing <Key>".into(),
            })?;
        let size = extract_xml_tag(block, "Size")
            .and_then(|s| s.trim().parse::<u64>().ok())
            .unwrap_or(0);
        let last_modified = extract_xml_tag(block, "LastModified")
            .map(|s| unescape_xml(s.trim()))
            .and_then(|s| DateTime::parse_from_rfc3339(&s).ok())
            .map(|dt| dt.with_timezone(&Utc));
        let etag = extract_xml_tag(block, "ETag").map(|s| unescape_xml(s.trim()));
        objects.push(ListedObject {
            key,
            size,
            last_modified,
            etag,
        });
        cursor = &after_start[end + "</Contents>".len()..];
    }

    Ok(ListPage {
        objects,
        is_truncated,
        next_continuation_token,
    })
}

fn extract_xml_tag(xml: &str, tag: &str) -> Option<String> {
    let open = format!("<{tag}>");
    let close = format!("</{tag}>");
    let start = xml.find(&open)?;
    let rest = &xml[start + open.len()..];
    let end = rest.find(&close)?;
    Some(rest[..end].to_owned())
}

fn escape_xml(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for ch in input.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&apos;"),
            other => out.push(other),
        }
    }
    out
}

fn unescape_xml(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut rest = input;
    while let Some(amp) = rest.find('&') {
        out.push_str(&rest[..amp]);
        let tail = &rest[amp..];
        if let Some(after) = tail.strip_prefix("&amp;") {
            out.push('&');
            rest = after;
        } else if let Some(after) = tail.strip_prefix("&lt;") {
            out.push('<');
            rest = after;
        } else if let Some(after) = tail.strip_prefix("&gt;") {
            out.push('>');
            rest = after;
        } else if let Some(after) = tail.strip_prefix("&quot;") {
            out.push('"');
            rest = after;
        } else if let Some(after) = tail.strip_prefix("&apos;") {
            out.push('\'');
            rest = after;
        } else {
            out.push('&');
            rest = &tail[1..];
        }
    }
    out.push_str(rest);
    out
}
