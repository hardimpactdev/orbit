use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::io;
use std::net::SocketAddr;
use std::os::unix::fs::{DirBuilderExt as _, PermissionsExt as _};
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime};

use axum::{
    Router,
    body::{Bytes, to_bytes},
    extract::{Request, State},
    http::{HeaderMap, StatusCode, header},
    response::{IntoResponse as _, Response},
    serve::Listener,
};
use chrono::{DateTime, TimeDelta, TimeZone as _, Utc};
use data_encoding::HEXLOWER;
use laravel::config::Env;
use laravel::crypt::{Cipher, Encrypter};
use orbit_proto::macos_signing::{
    ApprovedBinary, BinarySignReceipt, CEF_ASSET_NAME, CEF_PLATFORM, CEF_VERSION, ObjectKey,
    OutputObjectRef, Sha256Hex, SignReceipt,
};

const TRUSTED_TEAM_ID: &str = "TEAMID1234";
use reqwest::{Client, Method};
use serde_json::{Value, json};
use sha2::{Digest as _, Sha256};
use tokio::{
    net::{TcpListener, TcpStream},
    task::JoinHandle,
};
use tokio_rustls::{
    TlsAcceptor,
    rustls::{ServerConfig, pki_types::PrivatePkcs8KeyDer},
    server::TlsStream,
};
use url::{Position, Url};
use uuid::Uuid;

use super::ArtifactKey;
use super::config::{
    self, ConfigError, ReleaseStorageUpdate, is_valid_bucket, validate_https_origin,
};
use super::prune::{PruneOptions, run_prune};
use super::publish::{
    IMMUTABLE_CONFLICT_CODE, PublishError, PublishOutcome, PublishRequest, checksum_sidecar_line,
    publish_artifact_with_options,
};
use super::s3::{
    S3Client, S3Credentials, S3Destination, authorization_header, canonical_query_string,
    hmac_sha256, http_client_builder, sign_string_to_sign,
};
use crate::db::{self, secrets};
use crate::macos_signing::{LocalPrunePolicy, prune_retained};
use crate::testing;

pub(crate) const ACCESS_KEY: &str = "release-test-access-key";
pub(crate) const SECRET_KEY: &str = "release-test-secret-key";
pub(crate) const REGION: &str = "nl-ams1";
pub(crate) const BUCKET: &str = "orbit-releases";

#[derive(Clone)]
pub(crate) struct StoredObject {
    pub(crate) bytes: Bytes,
    pub(crate) content_type: String,
    pub(crate) etag: String,
    pub(crate) last_modified: DateTime<Utc>,
}

struct ActiveMultipart {
    key: String,
    content_type: String,
    parts: BTreeMap<usize, (String, Bytes)>,
}

#[derive(Default)]
pub(crate) struct MockState {
    pub(crate) requests: Vec<(String, String, Option<String>)>,
    pub(crate) objects: BTreeMap<String, StoredObject>,
    multiparts: HashMap<String, ActiveMultipart>,
    aborted_uploads: Vec<String>,
    next_upload_seq: u64,
    max_list_keys: Option<usize>,
    fail_probe: bool,
    fail_upload_part: Option<usize>,
    fixed_last_modified: Option<DateTime<Utc>>,
}

pub(crate) struct MockS3 {
    pub(crate) endpoint: Url,
    pub(crate) client: Client,
    pub(crate) state: Arc<Mutex<MockState>>,
    server: JoinHandle<()>,
}

impl MockS3 {
    pub(crate) async fn start() -> Self {
        let rcgen::CertifiedKey { cert, signing_key } =
            rcgen::generate_simple_self_signed(vec!["127.0.0.1".into()]).expect("test certificate");
        let client = http_client_builder()
            .no_proxy()
            .tls_certs_only([
                reqwest::Certificate::from_der(cert.der()).expect("trust test certificate")
            ])
            .build()
            .expect("test S3 client");
        let tls = ServerConfig::builder()
            .with_no_client_auth()
            .with_single_cert(
                vec![cert.der().clone()],
                PrivatePkcs8KeyDer::from(signing_key.serialize_der()).into(),
            )
            .expect("test TLS server");
        let tcp = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("mock S3 port");
        let endpoint = Url::parse(&format!(
            "https://{}",
            tcp.local_addr().expect("mock address")
        ))
        .expect("mock URL");
        let state = Arc::<Mutex<MockState>>::default();
        let app = Router::new()
            .fallback(mock_s3_handler)
            .with_state(Arc::clone(&state));
        let listener = TlsListener(tcp, TlsAcceptor::from(Arc::new(tls)));
        let server = tokio::spawn(async move {
            axum::serve(listener, app).await.expect("mock S3 server");
        });
        Self {
            endpoint,
            client,
            state,
            server,
        }
    }

    pub(crate) fn destination(&self) -> S3Destination {
        S3Destination {
            endpoint: self.endpoint.clone(),
            region: REGION.into(),
            bucket: BUCKET.into(),
        }
    }

    pub(crate) fn credentials(&self) -> S3Credentials<'static> {
        S3Credentials {
            access_key_id: ACCESS_KEY,
            secret_access_key: SECRET_KEY,
        }
    }
}

impl Drop for MockS3 {
    fn drop(&mut self) {
        self.server.abort();
    }
}

struct TlsListener(TcpListener, TlsAcceptor);

impl Listener for TlsListener {
    type Io = TlsStream<TcpStream>;
    type Addr = SocketAddr;

    async fn accept(&mut self) -> (Self::Io, Self::Addr) {
        loop {
            let (socket, addr) = self.0.accept().await.expect("test TCP socket");
            if let Ok(stream) = self.1.accept(socket).await {
                return (stream, addr);
            }
        }
    }

    fn local_addr(&self) -> io::Result<Self::Addr> {
        self.0.local_addr()
    }
}

fn parse_query_map(raw_query: Option<&str>) -> BTreeMap<String, String> {
    let mut map = BTreeMap::new();
    let Some(q) = raw_query else {
        return map;
    };
    for pair in q.split('&') {
        if pair.is_empty() {
            continue;
        }
        let (k, v) = pair.split_once('=').unwrap_or((pair, ""));
        let dk = percent_encoding::percent_decode_str(k)
            .decode_utf8_lossy()
            .into_owned();
        let dv = percent_encoding::percent_decode_str(v)
            .decode_utf8_lossy()
            .into_owned();
        map.insert(dk, dv);
    }
    map
}

fn verify_sigv4_headers(
    method: &Method,
    path: &str,
    raw_query: Option<&str>,
    headers: &HeaderMap,
    body: &[u8],
) {
    let timestamp = headers["x-amz-date"].to_str().expect("x-amz-date");
    let host = headers[header::HOST].to_str().expect("host");
    let payload_hash = HEXLOWER.encode(&Sha256::digest(body));
    assert_eq!(headers["x-amz-content-sha256"], payload_hash);

    let canonical_query = raw_query.unwrap_or("");
    let canonical = format!(
        "{method}\n{path}\n{canonical_query}\nhost:{host}\nx-amz-content-sha256:{payload_hash}\nx-amz-date:{timestamp}\n\nhost;x-amz-content-sha256;x-amz-date\n{payload_hash}"
    );
    let day = &timestamp[..8];
    let scope = format!("{day}/{REGION}/s3/aws4_request");
    let string_to_sign = format!(
        "AWS4-HMAC-SHA256\n{timestamp}\n{scope}\n{}",
        HEXLOWER.encode(&Sha256::digest(canonical.as_bytes()))
    );
    let expected_sig = sign_string_to_sign(day, REGION, SECRET_KEY, &string_to_sign);
    assert_eq!(
        headers[header::AUTHORIZATION],
        format!(
            "AWS4-HMAC-SHA256 Credential={ACCESS_KEY}/{scope}, SignedHeaders=host;x-amz-content-sha256;x-amz-date, Signature={expected_sig}"
        )
    );
}

fn verify_presigned_query(path: &str, raw_query: &str, headers: &HeaderMap) -> bool {
    let params = parse_query_map(Some(raw_query));
    if params.get("X-Amz-Algorithm").map(String::as_str) != Some("AWS4-HMAC-SHA256") {
        return false;
    }
    let Some(sig) = params.get("X-Amz-Signature") else {
        return false;
    };
    let Some(timestamp) = params.get("X-Amz-Date") else {
        return false;
    };
    let Some(cred) = params.get("X-Amz-Credential") else {
        return false;
    };
    let Some(expires) = params.get("X-Amz-Expires") else {
        return false;
    };
    let Some(signed_headers) = params.get("X-Amz-SignedHeaders") else {
        return false;
    };
    let host = headers[header::HOST].to_str().expect("host");
    let day = &timestamp[..8];
    let scope = format!("{day}/{REGION}/s3/aws4_request");
    if cred != &format!("{ACCESS_KEY}/{scope}") || signed_headers != "host" {
        return false;
    }
    let canonical_query = canonical_query_string(&[
        ("X-Amz-Algorithm", "AWS4-HMAC-SHA256"),
        ("X-Amz-Credential", cred.as_str()),
        ("X-Amz-Date", timestamp.as_str()),
        ("X-Amz-Expires", expires.as_str()),
        ("X-Amz-SignedHeaders", "host"),
    ]);
    let canonical =
        format!("GET\n{path}\n{canonical_query}\nhost:{host}\n\nhost\nUNSIGNED-PAYLOAD");
    let string_to_sign = format!(
        "AWS4-HMAC-SHA256\n{timestamp}\n{scope}\n{}",
        HEXLOWER.encode(&Sha256::digest(canonical.as_bytes()))
    );
    let expected = sign_string_to_sign(day, REGION, SECRET_KEY, &string_to_sign);
    sig == &expected
}

async fn mock_s3_handler(State(state): State<Arc<Mutex<MockState>>>, request: Request) -> Response {
    let (parts, body) = request.into_parts();
    let body = to_bytes(body, 32 * 1024 * 1024)
        .await
        .expect("mock S3 body");
    let path = parts.uri.path().to_owned();
    let raw_query = parts.uri.query().map(str::to_owned);
    let query = parse_query_map(raw_query.as_deref());

    let is_presigned = query.contains_key("X-Amz-Signature");
    if is_presigned {
        if parts.method != Method::GET
            || !verify_presigned_query(&path, raw_query.as_deref().unwrap_or(""), &parts.headers)
        {
            return StatusCode::FORBIDDEN.into_response();
        }
    } else {
        verify_sigv4_headers(
            &parts.method,
            &path,
            raw_query.as_deref(),
            &parts.headers,
            &body,
        );
    }

    let mut st = state.lock().expect("mock state");
    st.requests
        .push((parts.method.to_string(), path.clone(), raw_query.clone()));

    let bucket_prefix = format!("/{BUCKET}");
    if path == bucket_prefix
        && parts.method == Method::GET
        && query.get("list-type").map(String::as_str) == Some("2")
    {
        if st.fail_probe {
            return (
                StatusCode::FORBIDDEN,
                format!("provider echoed {ACCESS_KEY} {SECRET_KEY}"),
            )
                .into_response();
        }
        let prefix = query.get("prefix").cloned().unwrap_or_default();
        let req_max: Option<usize> = query.get("max-keys").and_then(|s| s.parse().ok());
        let page_limit = match (req_max, st.max_list_keys) {
            (Some(a), Some(b)) => a.min(b),
            (Some(a), None) => a,
            (None, Some(b)) => b,
            (None, None) => 1_000,
        };
        let token = query.get("continuation-token").cloned();

        let matching: Vec<(&String, &StoredObject)> = st
            .objects
            .iter()
            .filter(|(k, _)| k.starts_with(&prefix))
            .filter(|(k, _)| match &token {
                Some(after) => k.as_str() > after.as_str(),
                None => true,
            })
            .collect();
        let truncated = matching.len() > page_limit;
        let slice = &matching[..matching.len().min(page_limit)];
        let next_token = if truncated {
            slice.last().map(|(k, _)| (*k).clone())
        } else {
            None
        };

        let mut xml = String::from("<?xml version=\"1.0\" encoding=\"UTF-8\"?><ListBucketResult>");
        xml.push_str(&format!(
            "<IsTruncated>{}</IsTruncated>",
            if truncated { "true" } else { "false" }
        ));
        if let Some(tok) = next_token {
            xml.push_str(&format!(
                "<NextContinuationToken>{tok}</NextContinuationToken>"
            ));
        }
        for (k, obj) in slice {
            xml.push_str(&format!(
                "<Contents><Key>{k}</Key><LastModified>{}</LastModified><ETag>{}</ETag><Size>{}</Size></Contents>",
                obj.last_modified.to_rfc3339(),
                obj.etag,
                obj.bytes.len()
            ));
        }
        xml.push_str("</ListBucketResult>");
        return (
            StatusCode::OK,
            [(header::CONTENT_TYPE, "application/xml")],
            xml,
        )
            .into_response();
    }

    let Some(object_key) = path.strip_prefix(&format!("/{BUCKET}/")).map(str::to_owned) else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let object_key = percent_encoding::percent_decode_str(&object_key)
        .decode_utf8_lossy()
        .into_owned();

    match parts.method {
        Method::POST if query.contains_key("uploads") => {
            st.next_upload_seq += 1;
            let upload_id = format!("upload-{}", st.next_upload_seq);
            let content_type = parts
                .headers
                .get(header::CONTENT_TYPE)
                .and_then(|v| v.to_str().ok())
                .unwrap_or("application/octet-stream")
                .to_owned();
            st.multiparts.insert(
                upload_id.clone(),
                ActiveMultipart {
                    key: object_key,
                    content_type,
                    parts: BTreeMap::new(),
                },
            );
            let xml = format!(
                "<InitiateMultipartUploadResult><UploadId>{upload_id}</UploadId></InitiateMultipartUploadResult>"
            );
            (
                StatusCode::OK,
                [(header::CONTENT_TYPE, "application/xml")],
                xml,
            )
                .into_response()
        }
        Method::PUT if query.contains_key("uploadId") => {
            let upload_id = query["uploadId"].clone();
            let part_number: usize = query["partNumber"].parse().expect("partNumber");
            if st.fail_upload_part == Some(part_number) {
                return StatusCode::BAD_GATEWAY.into_response();
            }
            let Some(mp) = st.multiparts.get_mut(&upload_id) else {
                return StatusCode::NOT_FOUND.into_response();
            };
            assert_eq!(mp.key, object_key);
            let etag = format!("\"{}\"", &HEXLOWER.encode(&Sha256::digest(&body))[..32]);
            mp.parts.insert(part_number, (etag.clone(), body));
            (StatusCode::OK, [(header::ETAG, etag)]).into_response()
        }
        Method::POST if query.contains_key("uploadId") => {
            let upload_id = query["uploadId"].clone();
            let Some(mp) = st.multiparts.remove(&upload_id) else {
                return StatusCode::NOT_FOUND.into_response();
            };
            assert_eq!(mp.key, object_key);
            let mut combined = Vec::new();
            for (_, (_, part_bytes)) in mp.parts {
                combined.extend_from_slice(&part_bytes);
            }
            let etag = format!(
                "\"{}-mp\"",
                &HEXLOWER.encode(&Sha256::digest(&combined))[..16]
            );
            let ts = st.fixed_last_modified.unwrap_or_else(Utc::now);
            st.objects.insert(
                object_key,
                StoredObject {
                    bytes: Bytes::from(combined),
                    content_type: mp.content_type,
                    etag: etag.clone(),
                    last_modified: ts,
                },
            );
            let xml = format!(
                "<CompleteMultipartUploadResult><ETag>{etag}</ETag></CompleteMultipartUploadResult>"
            );
            (
                StatusCode::OK,
                [
                    (header::CONTENT_TYPE, "application/xml"),
                    (header::ETAG, etag.as_str()),
                ],
                xml,
            )
                .into_response()
        }
        Method::DELETE if query.contains_key("uploadId") => {
            let upload_id = query["uploadId"].clone();
            st.multiparts.remove(&upload_id);
            st.aborted_uploads.push(upload_id);
            StatusCode::NO_CONTENT.into_response()
        }
        Method::PUT => {
            let content_type = parts
                .headers
                .get(header::CONTENT_TYPE)
                .and_then(|v| v.to_str().ok())
                .unwrap_or("application/octet-stream")
                .to_owned();
            let etag = format!("\"{}\"", &HEXLOWER.encode(&Sha256::digest(&body))[..32]);
            let ts = st.fixed_last_modified.unwrap_or_else(Utc::now);
            st.objects.insert(
                object_key,
                StoredObject {
                    bytes: body,
                    content_type,
                    etag: etag.clone(),
                    last_modified: ts,
                },
            );
            (StatusCode::OK, [(header::ETAG, etag)]).into_response()
        }
        Method::HEAD => match st.objects.get(&object_key) {
            Some(obj) => (
                StatusCode::OK,
                [
                    (header::CONTENT_LENGTH, obj.bytes.len().to_string()),
                    (header::ETAG, obj.etag.clone()),
                    (header::CONTENT_TYPE, obj.content_type.clone()),
                ],
            )
                .into_response(),
            None => StatusCode::NOT_FOUND.into_response(),
        },
        Method::GET => match st.objects.get(&object_key) {
            Some(obj) => (
                StatusCode::OK,
                [
                    (header::CONTENT_TYPE, obj.content_type.clone()),
                    (header::ETAG, obj.etag.clone()),
                ],
                obj.bytes.clone(),
            )
                .into_response(),
            None => StatusCode::NOT_FOUND.into_response(),
        },
        Method::DELETE => {
            if st.objects.remove(&object_key).is_some() {
                StatusCode::NO_CONTENT.into_response()
            } else {
                StatusCode::NOT_FOUND.into_response()
            }
        }
        _ => StatusCode::METHOD_NOT_ALLOWED.into_response(),
    }
}

fn sha256_hex(bytes: &[u8]) -> String {
    HEXLOWER.encode(&Sha256::digest(bytes))
}

fn commit_sha(n: u8) -> String {
    format!("{n:02x}").repeat(20)
}

pub(crate) fn test_app_in_memory() -> laravel::Application {
    testing::testing_with(|_| {})
}

fn test_app_file(path: &Path, key: &str, previous: Option<&str>) -> laravel::Application {
    let mut env = vec![("APP_KEY", key.to_owned())];
    if let Some(prev) = previous {
        env.push(("APP_PREVIOUS_KEYS", prev.to_owned()));
    }
    crate::app::configure(
        "127.0.0.1:8080",
        Env::from_iter(env),
        crate::app::sqlite(path.to_str().expect("utf8 db path")),
    )
    .create()
}

fn gzip_fixture(label: &str) -> Vec<u8> {
    let mut bytes = vec![0x1f, 0x8b, 0x08, 0x00];
    bytes.extend_from_slice(label.as_bytes());
    bytes
}

#[test]
fn sigv4_authorization_and_presign_get_are_deterministic() {
    // Official AWS SigV4 GET vector.
    let url = Url::parse("https://examplebucket.s3.amazonaws.com/test.txt").expect("fixture URL");
    let destination = S3Destination {
        endpoint: url.clone(),
        region: "us-east-1".into(),
        bucket: "examplebucket".into(),
    };
    let date = Utc
        .with_ymd_and_hms(2013, 5, 24, 0, 0, 0)
        .single()
        .expect("UTC date");
    let auth = authorization_header(
        &Method::GET,
        &url,
        "",
        date,
        &sha256_hex(&[]),
        &destination,
        &S3Credentials {
            access_key_id: "AKIAIOSFODNN7EXAMPLE",
            secret_access_key: "wJalrXUtnFEMI/K7MDENG/bPxRfiCYEXAMPLEKEY",
        },
    )
    .expect("signed header");
    assert!(auth.is_sensitive());
    assert_eq!(
        auth,
        "AWS4-HMAC-SHA256 Credential=AKIAIOSFODNN7EXAMPLE/20130524/us-east-1/s3/aws4_request, SignedHeaders=host;x-amz-content-sha256;x-amz-date, Signature=df548e2ce037944d03f3e68682813b093763996d597cf890ca3d9037fd231eb4"
    );

    // Deterministic path-style SigV4 presigned GET URL verification.
    let http = http_client_builder().build().expect("http client");
    let presign_dest = S3Destination {
        endpoint: Url::parse("https://s3.nl-ams1.upcloudobjects.com").expect("endpoint"),
        region: "nl-ams1".into(),
        bucket: "orbit-releases".into(),
    };
    let creds = S3Credentials {
        access_key_id: "AKIAIOSFODNN7EXAMPLE",
        secret_access_key: "wJalrXUtnFEMI/K7MDENG/bPxRfiCYEXAMPLEKEY",
    };
    let s3 = S3Client::new(&http, &presign_dest, creds);
    let key = "macos/conn/0123456789abcdef0123456789abcdef01234567/conn-macos-arm64.zip";
    let presigned = s3.presign_get_at(key, 900, date).expect("presigned URL");

    let query_str = presigned.query().expect("query string");
    let params = parse_query_map(Some(query_str));
    assert_eq!(params["X-Amz-Algorithm"], "AWS4-HMAC-SHA256");
    assert_eq!(
        params["X-Amz-Credential"],
        "AKIAIOSFODNN7EXAMPLE/20130524/nl-ams1/s3/aws4_request"
    );
    assert_eq!(params["X-Amz-Date"], "20130524T000000Z");
    assert_eq!(params["X-Amz-Expires"], "900");
    assert_eq!(params["X-Amz-SignedHeaders"], "host");

    // Recompute expected signature independently.
    let canonical_query = canonical_query_string(&[
        ("X-Amz-Algorithm", "AWS4-HMAC-SHA256"),
        (
            "X-Amz-Credential",
            "AKIAIOSFODNN7EXAMPLE/20130524/nl-ams1/s3/aws4_request",
        ),
        ("X-Amz-Date", "20130524T000000Z"),
        ("X-Amz-Expires", "900"),
        ("X-Amz-SignedHeaders", "host"),
    ]);
    let host = &presigned[Position::BeforeHost..Position::AfterPort];
    let canonical_req = format!(
        "GET\n{}\n{canonical_query}\nhost:{host}\n\nhost\nUNSIGNED-PAYLOAD",
        presigned.path()
    );
    let sts = format!(
        "AWS4-HMAC-SHA256\n20130524T000000Z\n20130524/nl-ams1/s3/aws4_request\n{}",
        sha256_hex(canonical_req.as_bytes())
    );
    let k_date = hmac_sha256(b"AWS4wJalrXUtnFEMI/K7MDENG/bPxRfiCYEXAMPLEKEY", b"20130524");
    let k_region = hmac_sha256(&k_date, b"nl-ams1");
    let k_service = hmac_sha256(&k_region, b"s3");
    let k_signing = hmac_sha256(&k_service, b"aws4_request");
    let expected_sig = HEXLOWER.encode(&hmac_sha256(&k_signing, sts.as_bytes()));
    assert_eq!(params["X-Amz-Signature"], expected_sig);

    // Invalid TTLs are refused.
    assert!(s3.presign_get_at(key, 0, date).is_err());
    assert!(s3.presign_get_at(key, 604_801, date).is_err());
}

#[test]
fn validates_immutable_key_layouts_and_endpoint_bucket_rules() {
    let sha = commit_sha(0xab);
    let cmd = ArtifactKey::macos_conn()
        .object_paths(&sha, "conn-macos-arm64.zip")
        .expect("Conn paths");
    assert_eq!(cmd.prefix, format!("macos/conn/{sha}/"));
    assert_eq!(
        cmd.archive_key,
        format!("macos/conn/{sha}/conn-macos-arm64.zip")
    );
    assert_eq!(
        cmd.checksum_key,
        format!("macos/conn/{sha}/conn-macos-arm64.zip.sha256")
    );
    assert_eq!(cmd.manifest_key, format!("macos/conn/{sha}/manifest.json"));
    assert_eq!(
        ArtifactKey::macos_conn().revision_from_object_key(&cmd.archive_key),
        Some(sha.clone())
    );

    let cef_rev = format!("{CEF_VERSION}/{CEF_PLATFORM}");
    let cef = ArtifactKey::macos_chromium()
        .object_paths(&cef_rev, CEF_ASSET_NAME)
        .expect("chromium paths");
    assert_eq!(
        cef.prefix,
        format!("macos/chromium/{CEF_VERSION}/{CEF_PLATFORM}/")
    );
    assert_eq!(
        ArtifactKey::macos_chromium().revision_from_object_key(&cef.manifest_key),
        Some(cef_rev)
    );

    let key = ArtifactKey::linux_conn_server();
    let archive = format!("conn-server-{sha}-linux-x86_64.tar.gz");
    let paths = key.object_paths(&sha, &archive).expect("linux paths");
    let prefix = format!("linux/conn-server/{sha}/");
    assert_eq!(paths.prefix, prefix);
    assert_eq!(paths.archive_key, format!("{prefix}{archive}"));
    assert_eq!(paths.checksum_key, format!("{prefix}{archive}.sha256"));
    assert_eq!(paths.manifest_key, format!("{prefix}manifest.json"));
    assert_eq!(ArtifactKey::parse("linux/conn-server"), Ok(key.clone()));
    assert_eq!(
        key.revision_from_object_key(&paths.archive_key),
        Some(sha.clone())
    );
    assert!(key.object_paths("not-a-sha", &archive).is_err());
    assert!(key.holds_linux_conn_server());
    assert!(!ArtifactKey::macos_conn_server().holds_linux_conn_server());

    let st = ArtifactKey::static_asset("docs-bundle")
        .expect("static key")
        .object_paths("v1.2.3", "bundle.tar.gz")
        .expect("static paths");
    assert_eq!(st.archive_key, "static/docs-bundle/v1.2.3/bundle.tar.gz");
    assert_eq!(
        ArtifactKey::static_asset("docs-bundle")
            .expect("static key")
            .revision_from_object_key(&st.archive_key),
        Some("v1.2.3".into())
    );

    // Reject traversal / invalid SHAs / reserved filenames.
    assert!(
        ArtifactKey::macos_conn_server()
            .object_paths("not-a-sha", "a.zip")
            .is_err()
    );
    assert!(
        ArtifactKey::macos_conn_server()
            .object_paths(&sha, "manifest.json")
            .is_err()
    );
    assert!(
        ArtifactKey::macos_conn_server()
            .object_paths(&sha, "a.zip.sha256")
            .is_err()
    );
    assert_eq!(
        ArtifactKey::parse("macos/orbit").unwrap(),
        ArtifactKey::macos_orbit()
    );
    let orb = ArtifactKey::macos_orbit()
        .object_paths(&sha, "orbit-macos-arm64.zip")
        .expect("orbit paths");
    assert_eq!(
        orb.archive_key,
        format!("macos/orbit/{sha}/orbit-macos-arm64.zip")
    );
    assert_eq!(
        ArtifactKey::macos_orbit().revision_from_object_key(&orb.archive_key),
        Some(sha.clone())
    );
    assert!(ArtifactKey::static_asset("../evil").is_err());

    // Endpoint and bucket validation (including SSRF protections).
    for bad in [
        "http://example.test",
        "https://user:pass@example.test",
        "https://example.test/bucket",
        "https://example.test/?k=v",
        "https://example.test/#frag",
        "https://example.test:0",
        "https://127.0.0.1",
        "https://127.0.0.1:8443",
        "https://[::1]",
        "https://169.254.169.254",
        "https://10.44.0.1",
        "https://2130706433",
        "https://0177.0.0.1",
        "https://127.1",
        "https://localhost",
        "https://s3.localhost",
        "https://mini.local",
        "https://s3.internal",
        "https://bucket.home.arpa",
        "https://singlelabel",
        "https://example.test.",
    ] {
        assert!(
            matches!(
                validate_https_origin(bad),
                Err(ConfigError::Validation { .. })
            ),
            "expected SSRF/origin validator to reject {bad}"
        );
    }
    assert!(validate_https_origin("https://s3.nl-ams1.upcloudobjects.com").is_ok());
    assert!(is_valid_bucket("orbit-releases"));
    assert!(!is_valid_bucket("192.0.2.1"));
    assert!(!is_valid_bucket("BAD_BUCKET"));
}

#[tokio::test]
async fn streaming_multipart_upload_fallback_abort_pagination_and_presign_roundtrip() {
    let mock = MockS3::start().await;
    let dest = mock.destination();
    let s3 = S3Client::new(&mock.client, &dest, mock.credentials());

    // Non-mutating probe creates zero objects.
    s3.probe().await.expect("probe succeeds");
    assert!(mock.state.lock().expect("state").objects.is_empty());

    let tmp = tempfile::tempdir().expect("tempdir");

    // 1. Small file (< part_size): single PUT fallback.
    let small_path = tmp.path().join("small.bin");
    let small_bytes = b"small-release-archive";
    std::fs::write(&small_path, small_bytes).expect("write small");
    let head = s3
        .put_multipart_from_file_with_part_size(
            "static/test/v1/small.bin",
            &small_path,
            "application/octet-stream",
            64,
        )
        .await
        .expect("small PUT");
    assert_eq!(head.content_length, small_bytes.len() as u64);
    {
        let st = mock.state.lock().expect("state");
        assert!(
            st.requests
                .iter()
                .all(|(m, _, q)| !(m == "POST" && q.as_deref() == Some("uploads=")))
        );
    }

    // 2. Multi-part file (>= part_size): streams in 3 parts (64 + 64 + 20 = 148 bytes).
    let large_path = tmp.path().join("large.zip");
    let large_bytes: Vec<u8> = (0u8..148).collect();
    std::fs::write(&large_path, &large_bytes).expect("write large");
    let mp_head = s3
        .put_multipart_from_file_with_part_size(
            "static/test/v2/large.zip",
            &large_path,
            "application/zip",
            64,
        )
        .await
        .expect("multipart upload");
    assert_eq!(mp_head.content_length, large_bytes.len() as u64);
    let head_check = s3
        .head_object("static/test/v2/large.zip")
        .await
        .expect("HEAD")
        .expect("exists");
    assert_eq!(head_check.content_length, large_bytes.len() as u64);

    // 3. Presigned GET URL downloads the exact uploaded bytes without Authorization header!
    let presigned = s3
        .presign_get("static/test/v2/large.zip", 900)
        .expect("presign");
    let resp = mock
        .client
        .get(presigned)
        .send()
        .await
        .expect("GET presigned");
    assert_eq!(resp.status(), StatusCode::OK);
    let downloaded = resp.bytes().await.expect("bytes");
    assert_eq!(downloaded.as_ref(), large_bytes.as_slice());

    // 4. Chunk error triggers AbortMultipartUpload cleanly.
    mock.state.lock().expect("state").fail_upload_part = Some(2);
    let err = s3
        .put_multipart_from_file_with_part_size(
            "static/test/v3/aborted.zip",
            &large_path,
            "application/zip",
            64,
        )
        .await
        .expect_err("part 2 should fail");
    assert!(err.to_string().contains("UploadPart 2 failed"));
    {
        let mut st = mock.state.lock().expect("state");
        assert!(
            st.multiparts.is_empty(),
            "multipart must be removed by abort"
        );
        assert_eq!(st.aborted_uploads.len(), 1);
        assert!(!st.objects.contains_key("static/test/v3/aborted.zip"));
        st.fail_upload_part = None;
    }

    // 5. Pagination (max_list_keys = 1) + idempotent delete (including 404).
    s3.put_object_bytes("static/test/v3/extra.txt", b"x".to_vec(), "text/plain")
        .await
        .expect("extra PUT");
    mock.state.lock().expect("state").max_list_keys = Some(1);
    let listed = s3
        .list_objects_v2("static/test/")
        .await
        .expect("list paginated");
    let listed_keys: Vec<String> = listed.into_iter().map(|o| o.key).collect();
    assert_eq!(
        listed_keys,
        vec![
            "static/test/v1/small.bin",
            "static/test/v2/large.zip",
            "static/test/v3/extra.txt",
        ]
    );
    s3.delete_object("static/test/v3/extra.txt")
        .await
        .expect("delete existing");
    s3.delete_object("static/test/v3/extra.txt")
        .await
        .expect("delete 404 is idempotent");
}

#[tokio::test]
async fn encrypted_config_probe_and_app_key_rotation() {
    let mock = MockS3::start().await;
    let key1 = Encrypter::generate_key(Cipher::Aes256Cbc);
    let key2 = Encrypter::generate_key(Cipher::Aes256Cbc);
    let app = test_app_in_memory();

    app.scope(async || {
        config::allow_loopback_for_test(async {
            // Starts unconfigured.
            let status = config::load_status().await.expect("status");
            assert!(!status.configured);
            assert_eq!(status.max_releases_per_artifact, 5);
            assert!(config::load_config().await.expect("load").is_none());

            // Probe failure preserves unconfigured state and never leaks secrets.
            mock.state.lock().expect("state").fail_probe = true;
            let bad = config::configure(
                ReleaseStorageUpdate::parse(
                    json!({
                        "endpoint": mock.endpoint.as_str(),
                        "region": REGION,
                        "bucket": BUCKET,
                        "access_key_id": ACCESS_KEY,
                        "secret_access_key": SECRET_KEY,
                    })
                    .to_string()
                    .as_bytes(),
                )
                .expect("parse"),
                None,
                &mock.client,
            )
            .await
            .expect_err("probe should fail");
            assert!(matches!(bad, ConfigError::Unavailable(_)));
            assert!(!bad.to_string().contains(ACCESS_KEY));
            assert!(!bad.to_string().contains(SECRET_KEY));
            assert!(!config::load_status().await.expect("still unconfigured").configured);

            // Probe succeeds -> stores encrypted credentials.
            mock.state.lock().expect("state").fail_probe = false;
            let saved = config::configure(
                ReleaseStorageUpdate::parse(
                    json!({
                        "endpoint": mock.endpoint.as_str(),
                        "region": REGION,
                        "bucket": BUCKET,
                        "access_key_id": ACCESS_KEY,
                        "secret_access_key": SECRET_KEY,
                        "max_releases_per_artifact": 7
                    })
                    .to_string()
                    .as_bytes(),
                )
                .expect("parse"),
                None,
                &mock.client,
            )
            .await
            .expect("configure succeeds");
            assert!(saved.configured);
            assert!(saved.credentials_configured);
            assert_eq!(saved.bucket.as_deref(), Some(BUCKET));
            assert_eq!(saved.max_releases_per_artifact, 7);
            let saved_json = serde_json::to_string(&saved).expect("serialize");
            assert!(!saved_json.contains(ACCESS_KEY));
            assert!(!saved_json.contains(SECRET_KEY));

            // Verify raw SQLite columns are encrypted ciphertexts.
            let row = db::sql(
                "SELECT access_key_id, secret_access_key_ciphertext FROM release_artifact_storage WHERE id = 1",
            )
            .expect("sql")
            .select_one()
            .await
            .expect("query")
            .expect("row");
            let ak_ct: String = row.try_get(0).expect("ak");
            let sk_ct: String = row.try_get(1).expect("sk");
            assert!(!ak_ct.contains(ACCESS_KEY));
            assert!(!sk_ct.contains(SECRET_KEY));

            // Partial update reuses existing encrypted credentials.
            let updated = config::configure(
                ReleaseStorageUpdate::parse(
                    json!({ "max_releases_per_artifact": 5 })
                        .to_string()
                        .as_bytes(),
                )
                .expect("parse"),
                None,
                &mock.client,
            )
            .await
            .expect("partial update");
            assert_eq!(updated.max_releases_per_artifact, 5);
            assert_eq!(updated.bucket.as_deref(), Some(BUCKET));

            // Verify encrypted column registration assertion passes.
            secrets::assert_encrypted_columns_registered().await;
        })
        .await;
    })
    .await;

    // Verify APP_KEY rotation re-encrypts both release_artifact_storage columns.
    let db_dir = tempfile::tempdir().expect("temp db dir");
    let db_path = db_dir.path().join("hub.db");
    let app1 = test_app_file(&db_path, &key1, None);
    app1.scope(async || {
        config::allow_loopback_for_test(async {
            crate::app::migrate().await.expect("migrate");
            config::configure(
                ReleaseStorageUpdate::parse(
                    json!({
                        "endpoint": mock.endpoint.as_str(),
                        "region": REGION,
                        "bucket": BUCKET,
                        "access_key_id": ACCESS_KEY,
                        "secret_access_key": SECRET_KEY
                    })
                    .to_string()
                    .as_bytes(),
                )
                .expect("parse"),
                None,
                &mock.client,
            )
            .await
            .expect("save under key1");
        })
        .await;
    })
    .await;

    let app2 = test_app_file(&db_path, &key2, Some(&key1));
    app2.scope(async || {
        config::allow_loopback_for_test(async {
            let rotated = secrets::reencrypt().await.expect("reencrypt");
            assert_eq!(rotated, 2);
            let cfg = config::load_config()
                .await
                .expect("load")
                .expect("configured");
            assert_eq!(cfg.credentials().access_key_id, ACCESS_KEY);
            assert_eq!(cfg.credentials().secret_access_key, SECRET_KEY);
        })
        .await;
    })
    .await;
}

#[tokio::test]
async fn publish_order_idempotency_and_immutable_conflict_refusal() {
    let mock = MockS3::start().await;
    let app = test_app_in_memory();
    let tmp = tempfile::tempdir().expect("tempdir");

    app.scope(async || {
        let dest = mock.destination();
        let s3 = S3Client::new(&mock.client, &dest, mock.credentials());

        let sha = commit_sha(0x11);
        let filename = format!("orbit-agent-{sha}-darwin-arm64.tar.gz");
        let payload = b"\x1f\x8b\x08\x00signed-agent-archive-payload-v1";
        let payload_sha = sha256_hex(payload);
        let file_path = tmp.path().join(&filename);
        std::fs::write(&file_path, payload).expect("write archive");

        let now = Utc
            .with_ymd_and_hms(2026, 12, 17, 12, 0, 0)
            .single()
            .expect("ts");
        let req = PublishRequest {
            artifact_key: ArtifactKey::macos_agent(),
            revision: &sha,
            archive_filename: &filename,
            archive_path: &file_path,
            expected_sha256: &payload_sha,
            expected_bytes: payload.len() as u64,
            signing_operation_id: Some("00000000-0000-0000-0000-000000000001"),
            metadata: json!({"source_commit": sha}),
        };

        // First publish uploads archive -> .sha256 -> manifest.json LAST.
        let outcome = publish_artifact_with_options(&s3, &req, 16, now)
            .await
            .expect("first publish");
        assert!(matches!(outcome, PublishOutcome::Published { .. }));

        let put_order: Vec<String> = mock
            .state
            .lock()
            .expect("state")
            .requests
            .iter()
            .filter(|(m, _, q)| {
                (m == "POST" && q.as_deref().is_some_and(|s| s.starts_with("uploadId=")))
                    || (m == "PUT" && q.is_none())
            })
            .map(|(_, path, _)| path.clone())
            .collect();
        assert_eq!(
            put_order,
            vec![
                format!("/{BUCKET}/macos/agent/{sha}/{filename}"),
                format!("/{BUCKET}/macos/agent/{sha}/{filename}.sha256"),
                format!("/{BUCKET}/macos/agent/{sha}/manifest.json"),
            ]
        );

        // Verify .sha256 content format `<64-hex>  <basename>\n`.
        let checksum_obj = mock
            .state
            .lock()
            .expect("state")
            .objects
            .get(&format!("macos/agent/{sha}/{filename}.sha256"))
            .expect("checksum")
            .bytes
            .clone();
        assert_eq!(
            checksum_obj.as_ref(),
            checksum_sidecar_line(&payload_sha, &filename).as_bytes()
        );

        // Second identical publish is an idempotent no-op with ZERO writes.
        let reqs_before = mock.state.lock().expect("state").requests.len();
        let replay = publish_artifact_with_options(&s3, &req, 16, now)
            .await
            .expect("idempotent replay");
        assert!(matches!(replay, PublishOutcome::AlreadyPublished { .. }));
        let reqs_after: Vec<_> = mock.state.lock().expect("state").requests[reqs_before..].to_vec();
        assert!(
            reqs_after.iter().all(|(m, _, _)| m == "HEAD" || m == "GET"),
            "idempotent replay must never write to S3: {reqs_after:?}"
        );

        // Conflicting digest for the same (artifact_key, revision) fails closed without overwriting.
        let tampered = b"\x1f\x8b\x08\x00DIFFERENT-agent-archive-payload";
        let tampered_sha = sha256_hex(tampered);
        let tampered_path = tmp.path().join("tampered.tar.gz");
        std::fs::write(&tampered_path, tampered).expect("write tampered");
        let conflict_req = PublishRequest {
            artifact_key: ArtifactKey::macos_agent(),
            revision: &sha,
            archive_filename: &filename,
            archive_path: &tampered_path,
            expected_sha256: &tampered_sha,
            expected_bytes: tampered.len() as u64,
            signing_operation_id: None,
            metadata: Value::Null,
        };
        let err = publish_artifact_with_options(&s3, &conflict_req, 16, now)
            .await
            .expect_err("conflict must fail closed");
        assert_eq!(err.code(), IMMUTABLE_CONFLICT_CODE);
        assert!(matches!(err, PublishError::ImmutableConflict(_)));
        // Original S3 bytes untouched!
        assert_eq!(
            mock.state.lock().expect("state").objects[&format!("macos/agent/{sha}/{filename}")]
                .bytes
                .as_ref(),
            payload
        );

        // If `.sha256` sidecar is missing while `manifest.json` exists, re-publish must NOT
        // silently return `AlreadyPublished` (fails closed).
        mock.state
            .lock()
            .expect("state")
            .objects
            .remove(&format!("macos/agent/{sha}/{filename}.sha256"));
        let missing_checksum_err = publish_artifact_with_options(&s3, &req, 16, now)
            .await
            .expect_err("missing .sha256 must fail closed");
        assert_eq!(missing_checksum_err.code(), IMMUTABLE_CONFLICT_CODE);
    })
    .await;
}

fn set_deterministic_mtime(path: &Path, order_index: u8) {
    let ts =
        SystemTime::UNIX_EPOCH + Duration::from_secs(1_700_000_000 + u64::from(order_index) * 60);
    std::fs::OpenOptions::new()
        .write(true)
        .open(path)
        .expect("open for mtime")
        .set_modified(ts)
        .expect("set deterministic mtime");
}

/// Helper to create a valid owner-only `0700`/`0600` retained signing directory matching
/// `macos_signing::retention` on disk with an explicit monotonic `mtime` (avoids coarse-tick
/// `mtime` ties on Linux `tmpfs`/`ext4`).
fn write_retained_dir(
    root: &Path,
    op_id: Uuid,
    source_commit: &str,
    archive_bytes: &[u8],
    order_index: u8,
) -> String {
    let dir = root.join(op_id.to_string());
    let mut b = std::fs::DirBuilder::new();
    b.mode(0o700);
    b.create(&dir).expect("mkdir op dir");
    std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700)).expect("chmod 0700");

    let sha = sha256_hex(archive_bytes);
    let bin_sha = sha256_hex(b"inner-binary");
    let artifact_path = dir.join("signed.tar.gz");
    std::fs::write(&artifact_path, archive_bytes).expect("write artifact");
    std::fs::set_permissions(&artifact_path, std::fs::Permissions::from_mode(0o600))
        .expect("chmod 0600");

    let checksum_path = dir.join("signed.tar.gz.sha256");
    std::fs::write(&checksum_path, format!("{sha}  signed.tar.gz\n")).expect("write checksum");
    std::fs::set_permissions(&checksum_path, std::fs::Permissions::from_mode(0o600))
        .expect("chmod 0600");

    let receipt = SignReceipt::Binary(BinarySignReceipt {
        binary: ApprovedBinary::DarwinAgent.into(),
        binary_name: "orbit-agent".into(),
        identifier: "dev.hardimpact.orbit.agent".into(),
        team_id: TRUSTED_TEAM_ID.into(),
        source_commit: source_commit.into(),
        binary_sha256: Sha256Hex::parse(&bin_sha).expect("bin sha"),
        binary_bytes: 12,
        sha256: Sha256Hex::parse(&sha).expect("sha"),
        bytes: archive_bytes.len() as u64,
        output: OutputObjectRef {
            bucket: "orbit-out-mini".into(),
            object: ObjectKey::parse("sign-out-00000001").expect("object key"),
        },
    });
    let binding = json!({
        "schema_version": 1,
        "operation_id": op_id,
        "caller_scope": "hub",
        "idempotency_key": format!("k-{op_id}"),
        "fingerprint": "fp",
        "policy": "darwin-technician",
        "target": "darwin-technician",
        "repository": "hardimpactdev/orbit",
        "release_version": null,
        "source_commit": source_commit,
        "input_sha256": sha,
        "input_bytes": archive_bytes.len(),
        "artifact_filename": "signed.tar.gz",
        "receipt": receipt,
    });
    let binding_path = dir.join("binding.json");
    std::fs::write(
        &binding_path,
        serde_json::to_vec_pretty(&binding).expect("binding json"),
    )
    .expect("write binding");
    std::fs::set_permissions(&binding_path, std::fs::Permissions::from_mode(0o600))
        .expect("chmod 0600");
    set_deterministic_mtime(&binding_path, order_index);

    sha
}

#[tokio::test]
async fn max5_pruner_preserves_pins_in_flight_grace_and_deletes_reverse_commit_order() {
    let mock = MockS3::start().await;
    let app = test_app_in_memory();
    let tmp = tempfile::tempdir().expect("tempdir");

    app.scope(async || {
        config::allow_loopback_for_test(async {
        config::configure(
            ReleaseStorageUpdate::parse(
                json!({
                    "endpoint": mock.endpoint.as_str(),
                    "region": REGION,
                    "bucket": BUCKET,
                    "access_key_id": ACCESS_KEY,
                    "secret_access_key": SECRET_KEY,
                    "max_releases_per_artifact": 5
                })
                .to_string()
                .as_bytes(),
            )
            .expect("parse"),
            None,
            &mock.client,
        )
        .await
        .expect("configure S3");

        let dest = mock.destination();
        let s3 = S3Client::new(&mock.client, &dest, mock.credentials());
        let base_time = Utc
            .with_ymd_and_hms(2026, 12, 17, 10, 0, 0)
            .single()
            .expect("base_time");
        let prune_now = base_time + TimeDelta::hours(2);

        // Publish 9 revisions: r1 (oldest) .. r9 (newest).
        // Top 5 = r5..r9.
        // r1: unpinned & old -> MUST BE PRUNED (manifest.json -> .sha256 -> archive).
        // r2: pinned via open running operation -> MUST BE KEPT.
        // r3: pinned via node tool `release.sha256` -> MUST BE KEPT.
        // r4: unpinned but inside 10-minute grace window -> MUST BE SKIPPED (grace).
        let mut shas = Vec::new();
        let mut digests = Vec::new();
        for idx in 1u8..=9 {
            let commit = commit_sha(idx);
            let filename = format!("orbit-agent-{commit}-darwin-arm64.tar.gz");
            let bytes = gzip_fixture(&format!("agent-build-{idx}"));
            let digest = sha256_hex(&bytes);
            let file_path = tmp.path().join(&filename);
            std::fs::write(&file_path, &bytes).expect("write");

            let pub_time = if idx == 4 {
                prune_now - TimeDelta::minutes(3) // inside 10-min grace window!
            } else {
                base_time + TimeDelta::minutes(i64::from(idx))
            };
            mock.state.lock().expect("state").fixed_last_modified = Some(pub_time);

            let req = PublishRequest {
                artifact_key: ArtifactKey::macos_agent(),
                revision: &commit,
                archive_filename: &filename,
                archive_path: &file_path,
                expected_sha256: &digest,
                expected_bytes: bytes.len() as u64,
                signing_operation_id: None,
                metadata: Value::Null,
            };
            publish_artifact_with_options(&s3, &req, 64 * 1024, pub_time)
                .await
                .expect("publish");
            shas.push(commit);
            digests.push(digest);
        }

        // Wait: because r4 got pub_time = prune_now - 3m, it would sort into Top-5 by published_at!
        // Instead let's make r4 an S3-only orphan (not in Top-5) with recent LastModified inside grace,
        // OR publish r1..r9 with r1..r4 old, and give r4 an S3 LastModified 3 min ago!
        // Let's adjust r4's ledger published_at back to old (base_time + 4m) while S3 LastModified stays prune_now - 3m!
        let r4_old = db::ts(base_time + TimeDelta::minutes(4));
        db::sql("UPDATE release_publications SET published_at = ?1 WHERE revision = ?2")
            .expect("sql")
            .bind(&r4_old)
            .bind(&shas[3])
            .update()
            .await
            .expect("update r4 published_at");

        // Pin r2 via an open `running` operation.
        db::insert_node("mini", "10.0.0.9", &[], prune_now)
            .await
            .expect("insert the signing host");
        let open_op_id = Uuid::new_v4();
        db::sql(
            "INSERT INTO operations (id, node, kind, params, status, created_at)
             VALUES (?1, (SELECT id FROM nodes WHERE name = 'mini'), 'macos.app_sign', ?2, 'running', ?3)",
        )
        .expect("sql")
        .bind(open_op_id.to_string())
        .bind(json!({"source_commit": shas[1]}).to_string())
        .bind(db::ts(prune_now))
        .update()
        .await
        .expect("insert open op");

        // Pin r3 via a node tool's `release` JSON referencing r3's archive_sha256.
        db::insert_node("nick", "10.0.0.2", &[], prune_now)
            .await
            .expect("node");
        db::sql(
            "UPDATE tools SET release = ?1 WHERE node = (SELECT id FROM nodes WHERE name = 'nick') AND manager = 'orbit' AND package = 'orbit-agent'",
        )
            .expect("sql")
            .bind(
                json!({
                    "url": "https://s3.example/orbit-agent.tar.gz",
                    "sha256": digests[2],
                    "source": "orbit-agent"
                })
                .to_string(),
            )
            .update()
            .await
            .expect("update tool release");

        // Clear recorded requests so we can assert exact S3 delete order.
        let req_start = mock.state.lock().expect("state").requests.len();
        let report = run_prune(
            Some(&mock.client),
            &PruneOptions {
                local_storage_root: None,
                artifact_keys: Some(vec![ArtifactKey::macos_agent()]),
                newly_published: None,
                extra_pins: BTreeMap::new(),
                max_releases_override: Some(5),
                max_releases_by_artifact: BTreeMap::new(),
                grace_window: Duration::from_secs(10 * 60),
                now: prune_now,
                node_states: None,
            },
        )
        .await;

        assert!(report.s3_configured);
        assert!(report.errors.is_empty(), "errors: {:?}", report.errors);
        assert_eq!(report.artifacts.len(), 1);
        let summary = &report.artifacts[0];
        // Only r1 should be pruned!
        assert_eq!(summary.pruned_s3_revisions, vec![shas[0].clone()]);
        assert_eq!(summary.pruned_s3_objects, 3);
        // r4 skipped by grace window!
        assert_eq!(summary.skipped_grace_revisions, vec![shas[3].clone()]);
        // r2 and r3 are in pinned_revisions!
        assert!(summary.pinned_revisions.contains(&shas[1]));
        assert!(summary.pinned_revisions.contains(&shas[2]));

        // Verify strict reverse-commit delete order: manifest.json -> .sha256 -> archive!
        let deletes: Vec<String> = mock.state.lock().expect("state").requests[req_start..]
            .iter()
            .filter(|(m, _, _)| m == "DELETE")
            .map(|(_, path, _)| path.clone())
            .collect();
        let r1 = &shas[0];
        assert_eq!(
            deletes,
            vec![
                format!("/{BUCKET}/macos/agent/{r1}/manifest.json"),
                format!(
                    "/{BUCKET}/macos/agent/{r1}/orbit-agent-{r1}-darwin-arm64.tar.gz.sha256"
                ),
                format!("/{BUCKET}/macos/agent/{r1}/orbit-agent-{r1}-darwin-arm64.tar.gz"),
            ]
        );

        // Verify `pruned_at` recorded for r1, and NULL for r2..r9.
        let r1_row = config::find_publication("macos/agent", r1)
            .await
            .expect("find")
            .expect("r1 row");
        assert!(r1_row.pruned_at.is_some());
        for kept in &shas[1..] {
            let row = config::find_publication("macos/agent", kept)
                .await
                .expect("find")
                .expect("kept row");
            assert!(row.pruned_at.is_none());
        }
        })
        .await;
    })
    .await;
}

#[tokio::test]
async fn local_prune_retained_preserves_adr0229_nofollow_and_runs_when_s3_unconfigured() {
    let app = test_app_in_memory();
    let tmp = tempfile::tempdir().expect("tempdir");
    let root = tmp.path().join("macos-signing-retained");
    let mut b = std::fs::DirBuilder::new();
    b.mode(0o700);
    b.create(&root).expect("create root");
    std::fs::set_permissions(&root, std::fs::Permissions::from_mode(0o700)).expect("chmod 0700");

    app.scope(async || {
        // S3 intentionally NOT configured!
        assert!(config::load_config().await.expect("load").is_none());

        db::insert_node("mini", "10.0.0.9", &[], Utc::now())
            .await
            .expect("insert the signing host");
        let mut op_ids = Vec::new();
        let mut commits = Vec::new();
        for idx in 1u8..=7 {
            let op_id = Uuid::from_u128(0x0000_0000_0000_4000_8000_0000_0000_0100 + u128::from(idx));
            let commit = commit_sha(0x50 + idx);
            let archive = gzip_fixture(&format!("local-retained-{idx}"));
            write_retained_dir(&root, op_id, &commit, &archive, idx);

            // Also record matching SQLite `operations` and `operation_idempotency_keys` rows
            // so we prove ADR 0229: pruning disk NEVER deletes SQLite rows!
            let now_str = db::ts(Utc::now());
            db::sql(
                "INSERT INTO operations (id, node, kind, params, status, created_at, finished_at)
                 VALUES (?1, (SELECT id FROM nodes WHERE name = 'mini'), 'macos.app_sign', ?2, 'succeeded', ?3, ?3)",
            )
            .expect("sql")
            .bind(op_id.to_string())
            .bind(json!({"source_commit": commit}).to_string())
            .bind(&now_str)
            .update()
            .await
            .expect("insert op");
            db::sql(
                "INSERT INTO operation_idempotency_keys (caller, scope, key, fingerprint, operation_id, created_at)
                 VALUES ('hub', 'macos.app_sign', ?1, 'fp', ?2, ?3)",
            )
            .expect("sql")
            .bind(format!("k-{op_id}"))
            .bind(op_id.to_string())
            .bind(&now_str)
            .update()
            .await
            .expect("insert idem");

            op_ids.push(op_id);
            commits.push(commit);
        }

        // Plant a `.staging-` directory and a symlink to a target outside `root` (must NEVER be followed/deleted!).
        let staging = root.join(".staging-in-progress");
        std::fs::create_dir(&staging).expect("staging");
        let outside_dir = tmp.path().join("outside-secret");
        std::fs::create_dir(&outside_dir).expect("outside");
        let outside_file = outside_dir.join("keep.txt");
        std::fs::write(&outside_file, b"must-survive").expect("outside file");
        let symlink_op_id = Uuid::new_v4();
        std::os::unix::fs::symlink(&outside_dir, root.join(symlink_op_id.to_string()))
            .expect("symlink");

        // Pin op_ids[0] explicitly via protected_operation_ids; run prune with `now` 1 hour in the
        // future so all 7 entries are past the 10-minute grace window.
        let future_now = Utc::now() + TimeDelta::hours(1);
        let policy = LocalPrunePolicy {
            max_releases_per_artifact: 5,
            grace_window: Duration::from_secs(10 * 60),
            now: future_now,
            protected_global_revisions: BTreeSet::new(),
            protected_scoped_revisions: BTreeMap::new(),
            protected_sha256s: BTreeSet::new(),
            protected_operation_ids: BTreeSet::from([op_ids[0]]),
            keep_revisions_by_artifact: BTreeMap::new(),
            allowed_artifact_keys: None,
        };
        let local_report = prune_retained(&root, &policy).expect("prune_retained");

        // 7 dirs total: op_ids[0] (oldest, explicitly pinned) + 5 newest top-N (op_ids[2..7])
        // kept => strictly op_ids[1] pruned!
        // Plus symlink error recorded without touching outside_file.
        assert_eq!(local_report.pruned_operation_ids, vec![op_ids[1].to_string()]);
        assert!(root.join(op_ids[0].to_string()).exists(), "pinned op must remain");
        assert!(staging.exists(), ".staging dir must never be touched");
        assert!(outside_file.exists(), "symlink target must never be followed or deleted");
        assert!(
            local_report
                .errors
                .iter()
                .any(|e| e.contains(&symlink_op_id.to_string())),
            "symlink refusal should be logged in errors: {:?}",
            local_report.errors
        );

        // ADR 0229 check: ALL 7 operations and idempotency keys remain intact in SQLite!
        let op_count: i64 = db::sql("SELECT COUNT(*) FROM operations")
            .expect("sql")
            .scalar()
            .await
            .expect("count")
            .expect("some");
        let idem_count: i64 = db::sql("SELECT COUNT(*) FROM operation_idempotency_keys")
            .expect("sql")
            .scalar()
            .await
            .expect("count")
            .expect("some");
        assert_eq!(op_count, 7);
        assert_eq!(idem_count, 7);

        // Also run full `run_prune` with S3 unconfigured -> graceful no-op on S3 while still
        // pruning Hub local disk down to max-5 once `op_ids[0]` is no longer explicitly pinned!
        let full_report = run_prune(
            None,
            &PruneOptions {
                local_storage_root: Some(&root),
                now: future_now,
                ..PruneOptions::default()
            },
        )
        .await;
        assert!(!full_report.s3_configured);
        assert_eq!(full_report.pruned_local_dirs, vec![op_ids[0].to_string()]);
        assert_eq!(full_report.kept_local_dirs, 6); // 5 retained + 1 skipped symlink entry

        // Second `run_prune` with S3 unconfigured is now an idempotent no-op.
        let second_report = run_prune(
            None,
            &PruneOptions {
                local_storage_root: Some(&root),
                now: future_now,
                ..PruneOptions::default()
            },
        )
        .await;
        assert!(!second_report.s3_configured);
        assert!(second_report.pruned_local_dirs.is_empty());
    })
    .await;
}

#[tokio::test]
async fn chromium_depth2_pruning_always_protects_compiled_cef_pin() {
    let mock = MockS3::start().await;
    let app = test_app_in_memory();
    let tmp = tempfile::tempdir().expect("tempdir");

    app.scope(async || {
        config::allow_loopback_for_test(async {
            config::configure(
                ReleaseStorageUpdate::parse(
                    json!({
                        "endpoint": mock.endpoint.as_str(),
                        "region": REGION,
                        "bucket": BUCKET,
                        "access_key_id": ACCESS_KEY,
                        "secret_access_key": SECRET_KEY,
                        "max_releases_per_artifact": 2
                    })
                    .to_string()
                    .as_bytes(),
                )
                .expect("parse"),
                None,
                &mock.client,
            )
            .await
            .expect("configure S3");

            let dest = mock.destination();
            let s3 = S3Client::new(&mock.client, &dest, mock.credentials());
            let base_time = Utc
                .with_ymd_and_hms(2026, 12, 17, 10, 0, 0)
                .single()
                .expect("base");
            let prune_now = base_time + TimeDelta::hours(2);

            // Publish 4 Chromium revisions: oldest is compiled-in CEF_VERSION/CEF_PLATFORM (MUST stay
            // pinned even outside Top-2!), next is old unpinned (MUST be pruned), newest 2 are Top-2.
            let revisions = [
                format!("{CEF_VERSION}/{CEF_PLATFORM}"),
                "140.0.1-g0000001/macosarm64".to_owned(),
                "157.0.1-g1111111/macosarm64".to_owned(),
                "158.0.1-g2222222/macosarm64".to_owned(),
            ];
            for (i, rev) in revisions.iter().enumerate() {
                let bytes = format!("PK\x03\x04cef-runtime-{i}").into_bytes();
                let digest = sha256_hex(&bytes);
                let file_path = tmp.path().join(format!("cef-{i}.zip"));
                std::fs::write(&file_path, &bytes).expect("write cef");
                let t = base_time + TimeDelta::minutes(i as i64);
                mock.state.lock().expect("state").fixed_last_modified = Some(t);
                let req = PublishRequest {
                    artifact_key: ArtifactKey::macos_chromium(),
                    revision: rev,
                    archive_filename: CEF_ASSET_NAME,
                    archive_path: &file_path,
                    expected_sha256: &digest,
                    expected_bytes: bytes.len() as u64,
                    signing_operation_id: None,
                    metadata: Value::Null,
                };
                publish_artifact_with_options(&s3, &req, 64 * 1024, t)
                    .await
                    .expect("publish cef");
            }

            let report = run_prune(
                Some(&mock.client),
                &PruneOptions {
                    artifact_keys: Some(vec![ArtifactKey::macos_chromium()]),
                    max_releases_override: Some(2),
                    now: prune_now,
                    ..PruneOptions::default()
                },
            )
            .await;

            assert!(report.errors.is_empty(), "errors: {:?}", report.errors);
            let summary = &report.artifacts[0];
            assert_eq!(
                summary.pruned_s3_revisions,
                vec!["140.0.1-g0000001/macosarm64".to_owned()]
            );
            assert!(summary.pinned_revisions.contains(&revisions[0]));
            assert!(summary.kept_revisions.contains(&revisions[0]));
            assert!(summary.kept_revisions.contains(&revisions[2]));
            assert!(summary.kept_revisions.contains(&revisions[3]));
        })
        .await;
    })
    .await;
}

/// Helper to create a valid owner-only `0700`/`0600` retained signing directory for an app target
/// (`agent-station` or `commander`).
fn write_app_retained_dir(
    root: &Path,
    op_id: Uuid,
    target: &str,
    bundle_id: &str,
    source_commit: &str,
    archive_bytes: &[u8],
    order_index: u8,
) {
    let dir = root.join(op_id.to_string());
    let mut b = std::fs::DirBuilder::new();
    b.mode(0o700);
    b.create(&dir).expect("mkdir op dir");
    std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700)).expect("chmod 0700");

    let sha = sha256_hex(archive_bytes);
    let artifact_path = dir.join("signed.zip");
    std::fs::write(&artifact_path, archive_bytes).expect("write artifact");
    std::fs::set_permissions(&artifact_path, std::fs::Permissions::from_mode(0o600))
        .expect("chmod 0600");

    let checksum_path = dir.join("signed.zip.sha256");
    std::fs::write(&checksum_path, format!("{sha}  signed.zip\n")).expect("write checksum");
    std::fs::set_permissions(&checksum_path, std::fs::Permissions::from_mode(0o600))
        .expect("chmod 0600");

    let bundle_kind = if target == "commander" {
        "conn"
    } else {
        "conn_server"
    };
    let binding = json!({
        "schema_version": 1,
        "operation_id": op_id,
        "caller_scope": "hub",
        "idempotency_key": format!("k-{op_id}"),
        "fingerprint": "fp",
        "policy": target,
        "target": target,
        "repository": "hardimpactdev/orbit",
        "release_version": "0.9.0",
        "source_commit": source_commit,
        "input_sha256": sha,
        "input_bytes": archive_bytes.len(),
        "artifact_filename": "signed.zip",
        "receipt": {
            "bundle": bundle_kind,
            "bundle_id": bundle_id,
            "team_id": TRUSTED_TEAM_ID,
            "signed_helpers": [],
            "sha256": sha,
            "bytes": archive_bytes.len(),
            "output": {
                "bucket": "orbit-out-mini",
                "object": "sign-out-00000001"
            }
        },
    });
    let binding_path = dir.join("binding.json");
    std::fs::write(
        &binding_path,
        serde_json::to_vec_pretty(&binding).expect("binding json"),
    )
    .expect("write binding");
    std::fs::set_permissions(&binding_path, std::fs::Permissions::from_mode(0o600))
        .expect("chmod 0600");
    set_deterministic_mtime(&binding_path, order_index);
}

#[tokio::test]
async fn fresh_hub_with_empty_ledger_preserves_5_newest_preexisting_s3_revisions() {
    let mock = MockS3::start().await;
    let app = test_app_in_memory();

    app.scope(async || {
        config::allow_loopback_for_test(async {
            config::configure(
                ReleaseStorageUpdate::parse(
                    json!({
                        "endpoint": mock.endpoint.as_str(),
                        "region": REGION,
                        "bucket": BUCKET,
                        "access_key_id": ACCESS_KEY,
                        "secret_access_key": SECRET_KEY,
                        "max_releases_per_artifact": 5
                    })
                    .to_string()
                    .as_bytes(),
                )
                .expect("parse"),
                None,
                &mock.client,
            )
            .await
            .expect("configure S3");

            let base_time = Utc
                .with_ymd_and_hms(2026, 12, 17, 8, 0, 0)
                .single()
                .expect("base");
            let prune_now = base_time + TimeDelta::hours(3);

            // Seed 7 pre-existing S3 revisions directly in the bucket with ZERO rows in SQLite
            // `release_publications` (simulating a fresh or restored Hub!).
            let mut shas = Vec::new();
            {
                let mut st = mock.state.lock().expect("state");
                for idx in 1u8..=7 {
                    let sha = commit_sha(0x90 + idx);
                    let t = base_time + TimeDelta::minutes(i64::from(idx));
                    for name in [
                        "conn-macos-arm64.zip",
                        "conn-macos-arm64.zip.sha256",
                        "manifest.json",
                    ] {
                        let key = format!("macos/conn/{sha}/{name}");
                        st.objects.insert(
                            key,
                            StoredObject {
                                bytes: Bytes::from_static(b"preexisting"),
                                content_type: "application/octet-stream".into(),
                                etag: "\"etag\"".into(),
                                last_modified: t,
                            },
                        );
                    }
                    shas.push(sha);
                }
            }

            let report = run_prune(
                Some(&mock.client),
                &PruneOptions {
                    artifact_keys: Some(vec![ArtifactKey::macos_conn()]),
                    now: prune_now,
                    ..PruneOptions::default()
                },
            )
            .await;

            assert!(report.errors.is_empty(), "errors: {:?}", report.errors);
            let summary = &report.artifacts[0];
            // Only the 2 oldest (shas[0], shas[1]) may be pruned; the 5 newest (shas[2..7]) MUST survive!
            let mut pruned = summary.pruned_s3_revisions.clone();
            pruned.sort();
            let mut expected_pruned = vec![shas[0].clone(), shas[1].clone()];
            expected_pruned.sort();
            assert_eq!(pruned, expected_pruned);

            let remaining_keys: Vec<String> = mock
                .state
                .lock()
                .expect("state")
                .objects
                .keys()
                .cloned()
                .collect();
            for kept in &shas[2..] {
                assert!(
                    remaining_keys
                        .iter()
                        .any(|k| k.starts_with(&format!("macos/conn/{kept}/"))),
                    "pre-existing S3 revision {kept} must be preserved"
                );
            }
            for gone in &shas[..2] {
                assert!(
                    !remaining_keys
                        .iter()
                        .any(|k| k.starts_with(&format!("macos/conn/{gone}/"))),
                    "oldest S3 revision {gone} should be pruned"
                );
            }
        })
        .await;
    })
    .await;
}

#[tokio::test]
async fn pruner_fails_closed_on_db_pin_publication_and_config_read_errors() {
    let mock = MockS3::start().await;
    let tmp = tempfile::tempdir().expect("tempdir");
    let root = tmp.path().join("macos-signing-retained");
    let mut b = std::fs::DirBuilder::new();
    b.mode(0o700);
    b.create(&root).expect("create root");
    std::fs::set_permissions(&root, std::fs::Permissions::from_mode(0o700)).expect("chmod 0700");

    // Seed 7 old local retained directories.
    let mut local_ops = Vec::new();
    for idx in 1u8..=7 {
        let op_id = Uuid::from_u128(0x0000_0000_0000_4000_8000_0000_0000_0200 + u128::from(idx));
        let sha = commit_sha(0x30 + idx);
        write_retained_dir(&root, op_id, &sha, &gzip_fixture(&format!("fc-{idx}")), idx);
        local_ops.push(op_id);
    }
    // Seed 7 old S3 revisions.
    let base_time = Utc
        .with_ymd_and_hms(2026, 12, 17, 8, 0, 0)
        .single()
        .expect("base");
    let prune_now = base_time + TimeDelta::hours(3);
    {
        let mut st = mock.state.lock().expect("state");
        for idx in 1u8..=7 {
            let sha = commit_sha(0x30 + idx);
            let key = format!("macos/agent/{sha}/manifest.json");
            st.objects.insert(
                key,
                StoredObject {
                    bytes: Bytes::from_static(b"{}"),
                    content_type: "application/json".into(),
                    etag: "\"e\"".into(),
                    last_modified: base_time + TimeDelta::minutes(i64::from(idx)),
                },
            );
        }
    }

    // Case A: Pin query failure (`DROP TABLE tools`) -> aborts ALL S3 & local deletions!
    let app_a = test_app_in_memory();
    app_a
        .scope(async || {
            config::allow_loopback_for_test(async {
                config::configure(
                    ReleaseStorageUpdate::parse(
                        json!({
                            "endpoint": mock.endpoint.as_str(),
                            "region": REGION,
                            "bucket": BUCKET,
                            "access_key_id": ACCESS_KEY,
                            "secret_access_key": SECRET_KEY,
                            "max_releases_per_artifact": 2
                        })
                        .to_string()
                        .as_bytes(),
                    )
                    .expect("parse"),
                    None,
                    &mock.client,
                )
                .await
                .expect("configure");
                db::sql("DROP TABLE tools")
                    .expect("sql")
                    .statement()
                    .await
                    .expect("drop tools");

                let report = run_prune(
                    Some(&mock.client),
                    &PruneOptions {
                        local_storage_root: Some(&root),
                        artifact_keys: Some(vec![ArtifactKey::macos_agent()]),
                        now: prune_now,
                        ..PruneOptions::default()
                    },
                )
                .await;
                assert!(!report.errors.is_empty(), "expected pin query error");
                assert!(
                    report.pruned_local_dirs.is_empty(),
                    "must not prune local dirs"
                );
                assert!(report.artifacts.is_empty(), "must abort before S3 prune");
                assert_eq!(mock.state.lock().expect("state").objects.len(), 7);
                assert!(
                    local_ops
                        .iter()
                        .all(|id| root.join(id.to_string()).exists())
                );
            })
            .await;
        })
        .await;

    // Case B: `list_active_publications` failure (`DROP TABLE release_publications`) -> skips that
    // artifact key completely (zero S3 deletes, zero local deletes)!
    let app_b = test_app_in_memory();
    app_b
        .scope(async || {
            config::allow_loopback_for_test(async {
                config::configure(
                    ReleaseStorageUpdate::parse(
                        json!({
                            "endpoint": mock.endpoint.as_str(),
                            "region": REGION,
                            "bucket": BUCKET,
                            "access_key_id": ACCESS_KEY,
                            "secret_access_key": SECRET_KEY,
                            "max_releases_per_artifact": 2
                        })
                        .to_string()
                        .as_bytes(),
                    )
                    .expect("parse"),
                    None,
                    &mock.client,
                )
                .await
                .expect("configure");
                db::sql("DROP TABLE release_publications")
                    .expect("sql")
                    .statement()
                    .await
                    .expect("drop release_publications");

                let report = run_prune(
                    Some(&mock.client),
                    &PruneOptions {
                        local_storage_root: Some(&root),
                        artifact_keys: Some(vec![ArtifactKey::macos_agent()]),
                        now: prune_now,
                        ..PruneOptions::default()
                    },
                )
                .await;
                assert!(
                    !report.errors.is_empty(),
                    "expected publication query error"
                );
                assert!(
                    report.pruned_local_dirs.is_empty(),
                    "must not prune local dirs"
                );
                assert_eq!(mock.state.lock().expect("state").objects.len(), 7);
                assert!(
                    local_ops
                        .iter()
                        .all(|id| root.join(id.to_string()).exists())
                );
            })
            .await;
        })
        .await;

    // Case C: `load_config` failure (corrupt ciphertext in `release_artifact_storage`) -> aborts
    // fail-closed without touching local disk!
    let app_c = test_app_in_memory();
    app_c
        .scope(async || {
            db::sql(
                "INSERT INTO release_artifact_storage
                    (id, endpoint, region, bucket, access_key_id, secret_access_key_ciphertext,
                     max_releases_per_artifact, updated_at)
                 VALUES (1, 'https://s3.nl-ams1.upcloudobjects.com', 'nl-ams1', 'orbit-releases',
                         'not-valid-ciphertext', 'not-valid-ciphertext', 5, '2026-12-17T00:00:00Z')",
            )
            .expect("sql")
            .statement()
            .await
            .expect("corrupt config row");

            let report = run_prune(
                None,
                &PruneOptions {
                    local_storage_root: Some(&root),
                    now: prune_now,
                    ..PruneOptions::default()
                },
            )
            .await;
            assert!(!report.errors.is_empty(), "expected load_config error");
            assert!(report.pruned_local_dirs.is_empty(), "must fail closed on local disk");
            assert!(local_ops.iter().all(|id| root.join(id.to_string()).exists()));
        })
        .await;
}

/// Seeds Hub backup objects next to stale release revisions, runs the full release prune, and
/// proves the pruner neither listed nor deleted anything under `hub-backups/`.
pub(crate) async fn assert_release_pruner_ignores_hub_backups() {
    let mock = MockS3::start().await;
    let app = test_app_in_memory();
    app.scope(async || {
        config::allow_loopback_for_test(async {
            config::configure(
                ReleaseStorageUpdate::parse(
                    json!({
                        "endpoint": mock.endpoint.as_str(),
                        "region": REGION,
                        "bucket": BUCKET,
                        "access_key_id": ACCESS_KEY,
                        "secret_access_key": SECRET_KEY,
                        "max_releases_per_artifact": 1
                    })
                    .to_string()
                    .as_bytes(),
                )
                .expect("parse"),
                None,
                &mock.client,
            )
            .await
            .expect("configure S3");

            let base_time = Utc
                .with_ymd_and_hms(2026, 12, 1, 8, 0, 0)
                .single()
                .expect("base");
            let hub_keys = [
                "hub-backups/latest.json".to_owned(),
                "hub-backups/previous.json".to_owned(),
                format!("hub-backups/gen/20261201T080000Z-{}.db.enc", "a".repeat(64)),
                format!(
                    "hub-backups/gen/20261201T080000Z-{}.manifest.enc",
                    "a".repeat(64)
                ),
                format!("hub-backups/gen/20261201T070000Z-{}.db.enc", "b".repeat(64)),
                format!("hub-backups/gen/20261201T060000Z-{}.db.enc", "c".repeat(64)),
            ];
            {
                let mut st = mock.state.lock().expect("state");
                let object = |t| StoredObject {
                    bytes: Bytes::from_static(b"opaque"),
                    content_type: "application/octet-stream".into(),
                    etag: "\"e\"".into(),
                    last_modified: t,
                };
                for key in &hub_keys {
                    st.objects.insert(key.clone(), object(base_time));
                }
                for idx in 1u8..=3 {
                    let sha = commit_sha(0x60 + idx);
                    st.objects.insert(
                        format!("macos/agent/{sha}/manifest.json"),
                        object(base_time + TimeDelta::minutes(i64::from(idx))),
                    );
                }
            }

            let report = run_prune(
                Some(&mock.client),
                &PruneOptions {
                    now: base_time + TimeDelta::days(3),
                    ..PruneOptions::default()
                },
            )
            .await;
            assert!(report.errors.is_empty(), "errors: {:?}", report.errors);
            let st = mock.state.lock().expect("state");
            // The prune really ran: stale Orbit Agent revisions beyond max=1 are gone.
            assert_eq!(
                st.objects
                    .keys()
                    .filter(|k| k.starts_with("macos/agent/"))
                    .count(),
                1
            );
            for key in &hub_keys {
                assert!(
                    st.objects.contains_key(key),
                    "{key} must survive a release prune"
                );
            }
            for (method, path, query) in &st.requests {
                let query = query.as_deref().unwrap_or("");
                assert!(
                    !path.contains("hub-backups") && !query.contains("hub-backups"),
                    "release pruner touched Hub backups: {method} {path}?{query}"
                );
                let lists_whole_bucket = method == "GET"
                    && path == &format!("/{BUCKET}")
                    && query.contains("list-type=2")
                    && !query.contains("prefix=")
                    && !query.contains("max-keys=1");
                assert!(
                    !lists_whole_bucket,
                    "release pruner listed the whole bucket"
                );
            }
        })
        .await;
    })
    .await;
}

#[tokio::test]
async fn pruner_never_lists_or_deletes_hub_backups() {
    assert_release_pruner_ignores_hub_backups().await;
}

#[test]
fn hub_backups_are_not_an_artifact_key() {
    assert!(ArtifactKey::parse("hub-backups").is_err());
    assert!(ArtifactKey::parse("hub-backups/gen").is_err());
}

#[tokio::test]
async fn scoped_local_prune_for_conn_mac_never_touches_conn_server_directories() {
    let app = test_app_in_memory();
    let tmp = tempfile::tempdir().expect("tempdir");
    let root = tmp.path().join("macos-signing-retained");
    let mut b = std::fs::DirBuilder::new();
    b.mode(0o700);
    b.create(&root).expect("create root");
    std::fs::set_permissions(&root, std::fs::Permissions::from_mode(0o700)).expect("chmod 0700");

    app.scope(async || {
        let mut conn_mac_ops = Vec::new();
        let mut conn_server_ops = Vec::new();
        for idx in 1u8..=7 {
            let cmd_op =
                Uuid::from_u128(0x0000_0000_0000_4000_8000_0000_0000_0300 + u128::from(idx));
            write_app_retained_dir(
                &root,
                cmd_op,
                "commander",
                "dev.hardimpact.conn",
                &commit_sha(0x10 + idx),
                format!("PK\x03\x04conn-mac-{idx}").as_bytes(),
                idx,
            );
            conn_mac_ops.push(cmd_op);

            let sta_op =
                Uuid::from_u128(0x0000_0000_0000_4000_8000_0000_0000_0400 + u128::from(idx));
            write_app_retained_dir(
                &root,
                sta_op,
                "agent-station",
                "dev.hardimpact.conn.server",
                &commit_sha(0x20 + idx),
                format!("PK\x03\x04conn-server-{idx}").as_bytes(),
                idx,
            );
            conn_server_ops.push(sta_op);
        }

        let future_now = Utc::now() + TimeDelta::hours(1);
        let report = run_prune(
            None,
            &PruneOptions {
                local_storage_root: Some(&root),
                artifact_keys: Some(vec![ArtifactKey::macos_conn()]),
                now: future_now,
                ..PruneOptions::default()
            },
        )
        .await;

        assert!(report.errors.is_empty(), "errors: {:?}", report.errors);
        // Exactly 2 old Conn dirs pruned (5 remain), and ALL 7 Conn Server dirs MUST remain untouched!
        assert_eq!(report.pruned_local_dirs.len(), 2);
        let remaining_conn_mac = conn_mac_ops
            .iter()
            .filter(|id| root.join(id.to_string()).exists())
            .count();
        assert_eq!(remaining_conn_mac, 5);
        for sta_op in &conn_server_ops {
            assert!(
                root.join(sta_op.to_string()).exists(),
                "Conn Server dir {sta_op} must NOT be touched by conn-mac-scoped prune"
            );
        }
    })
    .await;
}

#[tokio::test]
async fn max5_pruner_protects_desired_installed_and_previous_revisions_from_orbit_conn_mac_tool() {
    let mock = MockS3::start().await;
    let app = test_app_in_memory();
    let tmp = tempfile::tempdir().expect("tempdir");

    app.scope(async || {
        config::allow_loopback_for_test(async {
            config::configure(
                ReleaseStorageUpdate::parse(
                    json!({
                        "endpoint": mock.endpoint.as_str(),
                        "region": REGION,
                        "bucket": BUCKET,
                        "access_key_id": ACCESS_KEY,
                        "secret_access_key": SECRET_KEY,
                        "max_releases_per_artifact": 5
                    })
                    .to_string()
                    .as_bytes(),
                )
                .expect("parse"),
                None,
                &mock.client,
            )
            .await
            .expect("configure S3");

            let dest = mock.destination();
            let s3 = S3Client::new(&mock.client, &dest, mock.credentials());
            let base_time = Utc
                .with_ymd_and_hms(2026, 12, 17, 10, 0, 0)
                .single()
                .expect("base_time");
            let prune_now = base_time + TimeDelta::hours(2);

            // Publish 9 Conn releases: r1 (oldest) .. r9 (newest), all past grace window.
            // Top-5 = r5..r9.
            // r1: unpinned -> MUST BE PRUNED.
            // r2: referenced by `tools.previous_version` -> MUST BE KEPT.
            // r3: referenced by `tools.installed_version` -> MUST BE KEPT.
            // r4: referenced by `tools.desired_version` -> MUST BE KEPT.
            let mut shas = Vec::new();
            for idx in 1u8..=9 {
                let commit = commit_sha(0x50 + idx);
                let filename = "conn-macos-arm64.zip";
                let bytes = format!("PK\x03\x04conn-mac-release-{idx}").into_bytes();
                let digest = sha256_hex(&bytes);
                let file_path = tmp.path().join(format!("conn-{idx}.zip"));
                std::fs::write(&file_path, &bytes).expect("write");

                let pub_time = base_time + TimeDelta::minutes(i64::from(idx));
                mock.state.lock().expect("state").fixed_last_modified = Some(pub_time);

                let req = PublishRequest {
                    artifact_key: ArtifactKey::macos_conn(),
                    revision: &commit,
                    archive_filename: filename,
                    archive_path: &file_path,
                    expected_sha256: &digest,
                    expected_bytes: bytes.len() as u64,
                    signing_operation_id: None,
                    metadata: json!({"release_version": format!("0.8.{idx}")}),
                };
                publish_artifact_with_options(&s3, &req, 64 * 1024, pub_time)
                    .await
                    .expect("publish");
                shas.push(commit);
            }

            // Insert enrolled Mac node and record Orbit app Tool referencing r2 (previous),
            // r3 (installed), and r4 (desired).
            db::insert_node("workstation-mac-1", "10.44.0.12", &[], base_time)
                .await
                .expect("insert workstation");
            let tool = db::tools::ensure_orbit_app_enrolled(
                "workstation-mac-1",
                "conn",
                Some("Conn for Mac"),
                base_time,
            )
            .await
            .expect("enroll Conn");
            db::tools::mark_orbit_app_installed(tool.id, &shas[1], None, false, base_time)
                .await
                .expect("install r2");
            db::tools::mark_orbit_app_installed(tool.id, &shas[2], None, false, base_time)
                .await
                .expect("install r3");
            assert!(
                db::tools::claim_orbit_app_delivery(tool.id, &shas[3], false, base_time)
                    .await
                    .expect("claim r4")
            );

            let report = run_prune(
                Some(&mock.client),
                &PruneOptions {
                    artifact_keys: Some(vec![ArtifactKey::macos_conn()]),
                    now: prune_now,
                    ..PruneOptions::default()
                },
            )
            .await;

            assert!(
                report.errors.is_empty(),
                "prune errors: {:?}",
                report.errors
            );
            let summary = report
                .artifacts
                .iter()
                .find(|a| a.artifact_key == "macos/conn")
                .expect("Conn summary");

            // ONLY r1 (shas[0]) is pruned! r2, r3, r4 (ledger pins) + r5..r9 (Top-5) stay in S3!
            assert_eq!(summary.pruned_s3_revisions, vec![shas[0].clone()]);
            for (idx, sha) in shas.iter().enumerate().skip(1) {
                assert!(
                    summary.kept_revisions.contains(sha),
                    "expected r{} ({}) to remain kept; kept={:?}",
                    idx + 1,
                    sha,
                    summary.kept_revisions
                );
            }
            for pin_idx in [1usize, 2, 3] {
                assert!(
                    summary.pinned_revisions.contains(&shas[pin_idx]),
                    "expected r{} ({}) to be in pinned_revisions; pinned={:?}",
                    pin_idx + 1,
                    shas[pin_idx],
                    summary.pinned_revisions
                );
            }

            let remaining_keys: BTreeSet<String> = mock
                .state
                .lock()
                .expect("state")
                .objects
                .keys()
                .cloned()
                .collect();
            assert!(
                !remaining_keys.iter().any(|k| k.contains(&shas[0])),
                "r1 objects must be deleted from S3"
            );
            for pin_idx in [1usize, 2, 3] {
                assert!(
                    remaining_keys.iter().any(|k| k.contains(&shas[pin_idx])),
                    "pinned r{} objects must survive in S3",
                    pin_idx + 1
                );
            }
        })
        .await;
    })
    .await;
}

#[tokio::test]
async fn max5_pruner_protects_conn_server_revisions_from_orbit_conn_server_tool() {
    let mock = MockS3::start().await;
    let app = test_app_in_memory();
    let tmp = tempfile::tempdir().expect("tempdir");

    app.scope(async || {
        config::allow_loopback_for_test(async {
            config::configure(
                ReleaseStorageUpdate::parse(
                    json!({
                        "endpoint": mock.endpoint.as_str(),
                        "region": REGION,
                        "bucket": BUCKET,
                        "access_key_id": ACCESS_KEY,
                        "secret_access_key": SECRET_KEY,
                        "max_releases_per_artifact": 5
                    })
                    .to_string()
                    .as_bytes(),
                )
                .expect("parse"),
                None,
                &mock.client,
            )
            .await
            .expect("configure S3");

            let dest = mock.destination();
            let s3 = S3Client::new(&mock.client, &dest, mock.credentials());
            let base_time = Utc
                .with_ymd_and_hms(2026, 12, 17, 11, 0, 0)
                .single()
                .expect("base_time");
            let prune_now = base_time + TimeDelta::hours(2);

            // Publish 9 Conn Server releases: r1 (oldest) .. r9 (newest), all past grace window.
            // Top-5 = r5..r9.
            // r1: unpinned -> MUST BE PRUNED.
            // r2: referenced by `tools.previous_version` (package = 'conn_server') -> KEPT.
            // r3: referenced by `tools.installed_version` (package = 'conn_server') -> KEPT.
            // r4: referenced by `tools.desired_version` (package = 'conn_server') -> KEPT.
            let mut shas = Vec::new();
            for idx in 1u8..=9 {
                let commit = commit_sha(0x70 + idx);
                let filename = "conn-server-macos-arm64.zip";
                let bytes = format!("PK\x03\x04conn-server-release-{idx}").into_bytes();
                let digest = sha256_hex(&bytes);
                let file_path = tmp.path().join(format!("conn-server-{idx}.zip"));
                std::fs::write(&file_path, &bytes).expect("write");

                let pub_time = base_time + TimeDelta::minutes(i64::from(idx));
                mock.state.lock().expect("state").fixed_last_modified = Some(pub_time);

                let req = PublishRequest {
                    artifact_key: ArtifactKey::macos_conn_server(),
                    revision: &commit,
                    archive_filename: filename,
                    archive_path: &file_path,
                    expected_sha256: &digest,
                    expected_bytes: bytes.len() as u64,
                    signing_operation_id: None,
                    metadata: json!({"release_version": format!("0.9.{idx}")}),
                };
                publish_artifact_with_options(&s3, &req, 64 * 1024, pub_time)
                    .await
                    .expect("publish Conn Server");
                shas.push(commit);
            }

            db::insert_node("workstation-mac-2", "10.44.0.11", &[], base_time)
                .await
                .expect("insert workstation");
            let tool = db::tools::ensure_orbit_app_enrolled(
                "workstation-mac-2",
                "conn_server",
                Some("Conn Server"),
                base_time,
            )
            .await
            .expect("enroll Conn Server");
            db::tools::mark_orbit_app_installed(tool.id, &shas[1], None, false, base_time)
                .await
                .expect("install Conn Server r2");
            db::tools::mark_orbit_app_installed(tool.id, &shas[2], None, false, base_time)
                .await
                .expect("install Conn Server r3");
            assert!(
                db::tools::claim_orbit_app_delivery(tool.id, &shas[3], false, base_time)
                    .await
                    .expect("claim Conn Server r4")
            );

            let report = run_prune(
                Some(&mock.client),
                &PruneOptions {
                    artifact_keys: Some(vec![ArtifactKey::macos_conn_server()]),
                    now: prune_now,
                    ..PruneOptions::default()
                },
            )
            .await;

            assert!(
                report.errors.is_empty(),
                "prune errors: {:?}",
                report.errors
            );
            let summary = report
                .artifacts
                .iter()
                .find(|a| a.artifact_key == "macos/conn-server")
                .expect("Conn Server summary");

            // ONLY r1 (shas[0]) is pruned! r2, r3, r4 (Conn Server ledger pins) + r5..r9 (Top-5) survive!
            assert_eq!(summary.pruned_s3_revisions, vec![shas[0].clone()]);
            for (idx, sha) in shas.iter().enumerate().skip(1) {
                assert!(
                    summary.kept_revisions.contains(sha),
                    "expected Conn Server r{} ({}) to remain kept; kept={:?}",
                    idx + 1,
                    sha,
                    summary.kept_revisions
                );
            }
            for pin_idx in [1usize, 2, 3] {
                assert!(
                    summary.pinned_revisions.contains(&shas[pin_idx]),
                    "expected Conn Server r{} ({}) in pinned_revisions; pinned={:?}",
                    pin_idx + 1,
                    shas[pin_idx],
                    summary.pinned_revisions
                );
            }

            let remaining_keys: BTreeSet<String> = mock
                .state
                .lock()
                .expect("state")
                .objects
                .keys()
                .cloned()
                .collect();
            assert!(
                !remaining_keys.iter().any(|k| k.contains(&shas[0])),
                "unpinned Conn Server r1 objects must be deleted from S3"
            );
            for pin_idx in [1usize, 2, 3] {
                assert!(
                    remaining_keys.iter().any(|k| k.contains(&shas[pin_idx])),
                    "pinned Conn Server r{} objects must survive in S3",
                    pin_idx + 1
                );
            }
        })
        .await;
    })
    .await;
}

#[tokio::test]
async fn linux_conn_server_publish_and_max5_prune_protects_active_and_node_reported_pins() {
    conn_server_prune(false).await;
}

#[tokio::test]
async fn host_conn_server_rollout_prune_keeps_the_running_release_until_replaced() {
    conn_server_prune(true).await;
}

async fn conn_server_prune(standalone: bool) {
    let key = ArtifactKey::linux_conn_server();
    let key_str = key.as_str();
    let mock = MockS3::start().await;
    let tmp = tempfile::tempdir().expect("tempdir");
    let app = test_app_in_memory();

    app.scope(async || {
        config::allow_loopback_for_test(async {
            // Before S3 is configured, latest_active_linux_conn_server returns None.
            assert_eq!(
                config::latest_active_linux_conn_server().await.unwrap(),
                None
            );

            config::configure(
                ReleaseStorageUpdate::parse(
                    json!({
                        "endpoint": mock.endpoint.as_str(),
                        "region": REGION,
                        "bucket": BUCKET,
                        "access_key_id": ACCESS_KEY,
                        "secret_access_key": SECRET_KEY,
                        "max_releases_per_artifact": 5
                    })
                    .to_string()
                    .as_bytes(),
                )
                .expect("parse"),
                None,
                &mock.client,
            )
            .await
            .expect("configure");

            let destination = mock.destination();
            let s3 = S3Client::new(&mock.client, &destination, mock.credentials());
            let base_time = Utc.with_ymd_and_hms(2026, 12, 17, 10, 0, 0).unwrap();
            mock.state.lock().expect("state").fixed_last_modified = Some(base_time);

            let mut commits = Vec::new();
            let mut digests = Vec::new();
            for idx in 0u8..7 {
                let commit = commit_sha(0x60 + idx);
                let filename = format!("conn-server-{commit}-linux-x86_64.tar.gz");
                let payload = format!("linux-conn-server-archive-{idx}");
                let archive_path = tmp.path().join(&filename);
                std::fs::write(&archive_path, payload.as_bytes()).expect("write archive");
                let sha256 = HEXLOWER.encode(&Sha256::digest(payload.as_bytes()));
                let bytes = payload.len() as u64;
                let published_at = base_time + TimeDelta::minutes(i64::from(idx));
                mock.state.lock().expect("state").fixed_last_modified = Some(published_at);

                let outcome = publish_artifact_with_options(
                    &s3,
                    &PublishRequest {
                        artifact_key: key.clone(),
                        revision: &commit,
                        archive_filename: &filename,
                        archive_path: &archive_path,
                        expected_sha256: &sha256,
                        expected_bytes: bytes,
                        signing_operation_id: None,
                        metadata: json!({"source": "builds-main", "platform": "linux-x86_64"}),
                    },
                    64 * 1024,
                    published_at,
                )
                .await
                .expect("publish linux Conn Server");

                let record = outcome.record();
                assert_eq!(record.artifact_key, key_str);
                assert_eq!(record.revision, commit);
                assert_eq!(
                    record.archive_key(),
                    format!("{key_str}/{commit}/{filename}")
                );
                let id = record
                    .conn_server_identity()
                    .expect("valid Conn Server identity");
                digests.push(id.digest());
                commits.push(commit);
            }

            // Active Linux Conn Server must be the newest (7th) published revision.
            let active = config::latest_active_linux_conn_server()
                .await
                .expect("latest_active_linux_conn_server")
                .expect("some active");
            assert_eq!(active.revision, commits[6]);

            // Simulate an online/known Linux app-dev node still reporting the OLDEST revision
            // (commits[0]) via NodeState.conn_server!
            let node_states = crate::converge::NodeStates::default();
            let mut node_report = orbit_proto::state::NodeState {
                provider_clis: None,
                apt_auto_upgrades_disabled: None,
                fleet_root_ca_sha256: None,
                reboot_required: false,
                kernel: None,
                time: None,
                dns: None,
                wireguard_peer: None,
                wireguard: None,
                broker: None,
                dns_resolution: None,
                instance_power: Default::default(),
                remote_control: None,
                vm_observations: Default::default(),
                devices: None,
                device_settings: None,
                remote_control_terminal: None,
                remote_control_terminal_digest: None,
                vm_templates: Vec::new(),
                database_sizes: None,
                running_vm_templates: Vec::new(),
                vm_template_clis: None,
                lan_addresses: Vec::new(),
                agent: None,
                boot_id: None,
                seq: 0,
                node: "dev-host-1".into(),
                observed_at: base_time + TimeDelta::minutes(10),
                tool_names: BTreeMap::new(),
                tool_updates: BTreeMap::new(),
                tool_updates_checked_at: None,
                packages: Default::default(),
                roles: BTreeMap::new(),
                tools: BTreeMap::new(),
                settings: "s".into(),
                role_settings: None,
                pki: None,
                runtimes: None,
                development_mail: None,
                conn_server: Some(digests[0].clone()),
                conn_server_observation: None,
                bridge_address: None,
                apt_repositories: Default::default(),
                firewall: None,
                reserved: BTreeMap::new(),
                extra_capabilities: Vec::new(),
                apple_signing_team_id: None,
                apple_signing_targets: Vec::new(),
                app_install_targets: Vec::new(),
                ios_delivery_targets: Default::default(),
            };
            if standalone {
                node_report.conn_server = None;
                node_report.conn_server_observation = Some(serde_json::from_value(json!({
                    "install":"missing",
                    "host":{"active": HEXLOWER.encode(&Sha256::digest(b"linux-conn-server-archive-0")),
                            "healthy":true, "outcome":"ready"}
                })).unwrap());
            }
            node_states.record(node_report.clone(), base_time + TimeDelta::minutes(10));
            if standalone {
                // Both the receipt and the next KV put lose access to the
                // running process. Only retention may use the previous ID.
                let mut unreadable = node_report.clone();
                unreadable.observed_at += TimeDelta::minutes(1);
                unreadable.conn_server_observation = Some(
                    serde_json::from_value(json!({
                        "install":"missing", "host":{"outcome":"unknown"}
                    }))
                    .unwrap(),
                );
                node_states.record_receipt(unreadable.clone(), unreadable.observed_at);
                node_states.record(unreadable, base_time + TimeDelta::minutes(12));
                let latest = node_states.latest(&node_report.node).unwrap();
                assert!(
                    latest
                        .conn_server_observation
                        .as_ref()
                        .unwrap()
                        .host
                        .as_ref()
                        .unwrap()
                        .active
                        .is_none()
                );
                assert_eq!(
                    crate::converge::host_conn_server_rollout(
                        &active.archive_sha256,
                        Some(&latest)
                    ),
                    Some(crate::converge::ConnServerRollout::Unknown)
                );
            }

            // Defense-in-depth fail-closed guard: omitting `node_states` skips S3 deletion for
            // either Linux Conn Server key so no caller can accidentally prune a revision active on a host.
            let prune_now = base_time + TimeDelta::hours(2);
            let guarded_report = run_prune(
                Some(&mock.client),
                &PruneOptions {
                    artifact_keys: Some(vec![key.clone()]),
                    now: prune_now,
                    node_states: None,
                    ..PruneOptions::default()
                },
            )
            .await;
            assert!(
                guarded_report.errors.is_empty(),
                "errors: {:?}",
                guarded_report.errors
            );
            assert!(guarded_report.artifacts[0].pruned_s3_revisions.is_empty());
            assert_eq!(guarded_report.artifacts[0].pruned_s3_objects, 0);
            assert!(
                mock.state
                    .lock()
                    .expect("state")
                    .objects
                    .contains_key(&format!("{key_str}/{}/manifest.json", commits[1])),
                "Linux Conn Server objects must survive when node_states is omitted"
            );

            // Prune past the 10-minute grace window with `node_states`: commits[2..=6] are Top-5,
            // commits[6] is active pin, and commits[0] is protected by dev-host-1! Only commits[1]
            // is pruned.
            let report = run_prune(
                Some(&mock.client),
                &PruneOptions {
                    artifact_keys: Some(vec![key.clone()]),
                    now: prune_now,
                    node_states: Some(&node_states),
                    ..PruneOptions::default()
                },
            )
            .await;

            assert!(report.errors.is_empty(), "errors: {:?}", report.errors);
            assert_eq!(report.artifacts.len(), 1);
            let summary = &report.artifacts[0];
            assert_eq!(summary.artifact_key, key_str);
            assert!(summary.pinned_revisions.contains(&commits[0]));
            assert!(summary.pinned_revisions.contains(&commits[6]));
            assert_eq!(summary.pruned_s3_revisions, vec![commits[1].clone()]);
            assert_eq!(summary.pruned_s3_objects, 3);

            // commits[0] and commits[2..=6] remain in S3; commits[1] is gone and marked pruned.
            {
                let st = mock.state.lock().expect("state");
                assert!(
                    st.objects
                        .contains_key(&format!("{key_str}/{}/manifest.json", commits[0]))
                );
                assert!(
                    !st.objects
                        .contains_key(&format!("{key_str}/{}/manifest.json", commits[1]))
                );
                for (idx, commit) in commits.iter().enumerate().skip(2) {
                    assert!(
                        st.objects
                            .contains_key(&format!("{key_str}/{commit}/manifest.json")),
                        "expected Top-5 revision {idx} to remain in S3"
                    );
                }
            }
            assert!(
                config::find_publication(&key_str, &commits[1])
                    .await
                    .unwrap()
                    .unwrap()
                    .pruned_at
                    .is_some()
            );

            // On restart the KV bucket has only the unknown report. There is
            // no previous receipt to pin A, so deletion must wait for B.
            let node_states = if standalone {
                let fresh = crate::converge::NodeStates::default();
                fresh.record(node_states.reported(&node_report.node).unwrap(), prune_now);
                assert!(fresh.reported_conn_server_releases().is_empty());
                let guarded = run_prune(
                    Some(&mock.client),
                    &PruneOptions {
                        artifact_keys: Some(vec![key.clone()]),
                        now: prune_now,
                        node_states: Some(&fresh),
                        ..PruneOptions::default()
                    },
                )
                .await;
                assert!(guarded.errors.is_empty(), "{:?}", guarded.errors);
                assert_eq!(guarded.artifacts[0].pruned_s3_objects, 0);
                assert!(
                    mock.state
                        .lock()
                        .expect("state")
                        .objects
                        .contains_key(&format!("{key_str}/{}/manifest.json", commits[0]))
                );
                fresh
            } else {
                node_states
            };

            // Once dev-host-1 converges to commits[6], a subsequent prune deletes commits[0].
            if let Some(obs) = &mut node_report.conn_server_observation {
                obs.host.as_mut().unwrap().active = Some(active.archive_sha256.clone());
            } else {
                node_report.conn_server = Some(digests[6].clone());
            }
            node_report.observed_at = prune_now;
            node_states.record(node_report.clone(), prune_now);
            let report2 = run_prune(
                Some(&mock.client),
                &PruneOptions {
                    artifact_keys: Some(vec![key.clone()]),
                    now: prune_now + TimeDelta::minutes(1),
                    node_states: Some(&node_states),
                    ..PruneOptions::default()
                },
            )
            .await;
            assert!(report2.errors.is_empty(), "errors: {:?}", report2.errors);
            assert_eq!(
                report2.artifacts[0].pruned_s3_revisions,
                vec![commits[0].clone()]
            );
            assert!(
                !mock
                    .state
                    .lock()
                    .expect("state")
                    .objects
                    .contains_key(&format!("{key_str}/{}/manifest.json", commits[0]))
            );
            if standalone {
                assert!(
                    node_states
                        .reported_conn_server_releases()
                        .contains(&active.archive_sha256)
                );
                node_report.conn_server_observation.as_mut().unwrap().host = None;
                node_states.record(node_report, prune_now + TimeDelta::minutes(2));
                assert!(node_states.reported_conn_server_releases().is_empty());
            }
        })
        .await;
    })
    .await;
}

#[tokio::test]
async fn pruner_scopes_delivery_pins_to_the_one_storage_key_of_a_product() {
    let app = test_app_in_memory();
    app.scope(async || {
        let now = Utc::now();
        db::insert_node("workstation-mac-3", "10.44.0.12", &[], now)
            .await
            .unwrap();
        // The first two names are the slugs `tools.package` holds for the built-in apps.
        for (idx, (app, key)) in (0x22u8..).zip([
            ("conn", "macos/conn"),
            ("conn_server", "macos/conn-server"),
            ("agent", "macos/agent"),
        ]) {
            let installed = commit_sha(idx);
            let tool = db::tools::ensure_orbit_app_enrolled("workstation-mac-3", app, None, now)
                .await
                .unwrap();
            db::tools::mark_orbit_app_installed(tool.id, &installed, None, false, now)
                .await
                .unwrap();
            let pins = super::prune::collect_protected_pins(&PruneOptions::default())
                .await
                .unwrap();
            let pinned: Vec<&str> = pins
                .scoped_revisions
                .iter()
                .filter(|(_, revisions)| revisions.contains(&installed))
                .map(|(key, _)| key.as_str())
                .collect();
            assert_eq!(pinned, [key], "{app}");
        }
    })
    .await;
}

/// A product has one key. Releases of it under any other are neither selected nor pruned with it.
#[tokio::test]
async fn a_product_reads_and_prunes_only_its_own_key() {
    let mock = MockS3::start().await;
    let app = test_app_in_memory();
    let tmp = tempfile::tempdir().expect("tempdir");

    app.scope(async || {
        config::allow_loopback_for_test(async {
            config::configure(
                ReleaseStorageUpdate::parse(
                    json!({
                        "endpoint": mock.endpoint.as_str(),
                        "region": REGION,
                        "bucket": BUCKET,
                        "access_key_id": ACCESS_KEY,
                        "secret_access_key": SECRET_KEY,
                        "max_releases_per_artifact": 1
                    })
                    .to_string()
                    .as_bytes(),
                )
                .expect("parse"),
                None,
                &mock.client,
            )
            .await
            .expect("configure S3");
            let dest = mock.destination();
            let s3 = S3Client::new(&mock.client, &dest, mock.credentials());
            let base = Utc
                .with_ymd_and_hms(2026, 12, 17, 10, 0, 0)
                .single()
                .expect("base");

            for (round, (own, other)) in (0u8..).zip([
                (
                    ArtifactKey::macos_conn(),
                    ArtifactKey::macos("other-conn").unwrap(),
                ),
                (
                    ArtifactKey::linux_conn_server(),
                    ArtifactKey::linux("other-server").unwrap(),
                ),
            ]) {
                // Two releases under the product's key, then two newer ones under the other.
                let mut releases = Vec::new();
                for idx in 0u8..4 {
                    let key = if idx < 2 { &own } else { &other };
                    let sha = commit_sha(0x70 + round * 8 + idx);
                    let bytes = format!("PK\x03\x04release-{round}-{idx}").into_bytes();
                    let path = tmp.path().join(format!("{round}-{idx}.zip"));
                    std::fs::write(&path, &bytes).expect("write");
                    let at = base + TimeDelta::minutes(i64::from(idx));
                    mock.state.lock().expect("state").fixed_last_modified = Some(at);
                    let request = PublishRequest {
                        artifact_key: key.clone(),
                        revision: &sha,
                        archive_filename: "release.zip",
                        archive_path: &path,
                        expected_sha256: &sha256_hex(&bytes),
                        expected_bytes: bytes.len() as u64,
                        signing_operation_id: None,
                        metadata: json!({}),
                    };
                    publish_artifact_with_options(&s3, &request, 64 * 1024, at)
                        .await
                        .expect("publish");
                    releases.push((key.clone(), sha));
                }
                if own.holds_linux_conn_server() {
                    let latest = config::latest_active_linux_conn_server().await.unwrap();
                    assert_eq!(latest.unwrap().revision, releases[1].1);
                    let active = config::list_active_linux_conn_server().await.unwrap();
                    assert_eq!(active.len(), 2);
                }

                let node_states = crate::converge::NodeStates::default();
                let report = run_prune(
                    Some(&mock.client),
                    &PruneOptions {
                        artifact_keys: Some(vec![own.clone()]),
                        node_states: Some(&node_states),
                        now: base + TimeDelta::hours(2),
                        ..PruneOptions::default()
                    },
                )
                .await;
                assert!(report.errors.is_empty(), "{:?}", report.errors);
                let state = mock.state.lock().expect("state");
                let kept: Vec<bool> = releases
                    .iter()
                    .map(|(key, sha)| {
                        let prefix = format!("{key}/{sha}/");
                        state.objects.keys().any(|name| name.starts_with(&prefix))
                    })
                    .collect();
                assert_eq!(kept, [false, true, true, true], "{own}");
            }
        })
        .await;
    })
    .await;
}

/// The sweep of every key prunes the products' and configured pipelines' keys, wherever it learns of them, and never one
/// that no product uses any more: nothing would protect what a node still runs from there.
#[tokio::test]
async fn no_prune_touches_a_retired_key() {
    let mock = MockS3::start().await;
    let app = test_app_in_memory();

    app.scope(async || {
        config::allow_loopback_for_test(async {
            config::configure(
                ReleaseStorageUpdate::parse(
                    json!({
                        "endpoint": mock.endpoint.as_str(),
                        "region": REGION,
                        "bucket": BUCKET,
                        "access_key_id": ACCESS_KEY,
                        "secret_access_key": SECRET_KEY,
                        "max_releases_per_artifact": 1
                    })
                    .to_string()
                    .as_bytes(),
                )
                .expect("parse"),
                None,
                &mock.client,
            )
            .await
            .expect("configure S3");
            let dest = mock.destination();
            let s3 = S3Client::new(&mock.client, &dest, mock.credentials());
            let tmp = tempfile::tempdir().expect("tempdir");
            let path = tmp.path().join("release.zip");
            std::fs::write(&path, b"PK").expect("write");
            let base = Utc
                .with_ymd_and_hms(2026, 12, 17, 10, 0, 0)
                .single()
                .expect("base");
            let keys = [
                ("macos/commander", false),
                ("macos/station", false),
                ("macos/technician", false),
                ("linux/station", false),
                ("macos/conn", true),
                ("linux/conn-server", true),
                ("macos/acme-app", true),
            ];
            // Three aged releases of each key, where one may stay. The first is in S3 alone.
            for (key, _) in keys {
                for idx in 0u8..3 {
                    let sha = commit_sha(0xa0 + idx);
                    let at = base + TimeDelta::minutes(i64::from(idx));
                    mock.state.lock().expect("state").fixed_last_modified = Some(at);
                    let request = PublishRequest {
                        artifact_key: ArtifactKey::parse(key).unwrap(),
                        revision: &sha,
                        archive_filename: "release.zip",
                        archive_path: &path,
                        expected_sha256: &sha256_hex(b"PK"),
                        expected_bytes: 2,
                        signing_operation_id: None,
                        metadata: json!({}),
                    };
                    publish_artifact_with_options(&s3, &request, 64 * 1024, at)
                        .await
                        .expect("publish");
                }
                db::sql(
                    "DELETE FROM release_publications WHERE artifact_key = ?1 AND revision = ?2",
                )
                .unwrap()
                .bind(key)
                .bind(commit_sha(0xa0))
                .delete()
                .await
                .unwrap();
            }
            let sweep = async || {
                let node_states = crate::converge::NodeStates::default();
                let options = PruneOptions {
                    node_states: Some(&node_states),
                    now: base + TimeDelta::days(2),
                    ..PruneOptions::default()
                };
                let report = run_prune(Some(&mock.client), &options).await;
                assert!(report.errors.is_empty(), "{:?}", report.errors);
                report
            };
            let objects = |key: &str| {
                let state = mock.state.lock().expect("state");
                let prefix = format!("{key}/");
                state
                    .objects
                    .keys()
                    .filter(|k| k.starts_with(&prefix))
                    .count()
            };
            let report = sweep().await;
            for (key, pruned) in keys {
                let swept = report.artifacts.iter().any(|a| a.artifact_key == key);
                assert_eq!(swept, pruned, "{key}");
                assert_eq!(objects(key), if pruned { 3 } else { 9 }, "{key}");
                let active = config::list_active_publications(key).await.unwrap();
                assert_eq!(active.len(), if pruned { 1 } else { 2 }, "{key}");
            }

            // Naming the keys, as a prune after a signing or an install does, changes nothing.
            let node_states = crate::converge::NodeStates::default();
            let explicit = run_prune(
                Some(&mock.client),
                &PruneOptions {
                    artifact_keys: Some(
                        keys.iter()
                            .map(|(key, _)| ArtifactKey::parse(key).unwrap())
                            .collect(),
                    ),
                    node_states: Some(&node_states),
                    now: base + TimeDelta::days(2),
                    ..PruneOptions::default()
                },
            )
            .await;
            assert!(explicit.errors.is_empty(), "{:?}", explicit.errors);
            for (key, pruned) in keys {
                let named = explicit.artifacts.iter().any(|a| a.artifact_key == key);
                assert_eq!(named, pruned, "{key}");
                assert_eq!(objects(key), if pruned { 3 } else { 9 }, "{key}");
                let active = config::list_active_publications(key).await.unwrap();
                assert_eq!(active.len(), if pruned { 1 } else { 2 }, "{key}");
            }

            // Without ledger rows the listing of the bucket is all that still names the keys.
            db::sql("DELETE FROM release_publications")
                .unwrap()
                .delete()
                .await
                .unwrap();
            let report = sweep().await;
            for (key, pruned) in keys {
                let swept = report.artifacts.iter().any(|a| a.artifact_key == key);
                assert_eq!(swept, pruned, "{key}");
                assert_eq!(objects(key), if pruned { 3 } else { 9 }, "{key}");
            }
        })
        .await;
    })
    .await;
}

/// A configured pipeline can deliver a built-in app under its own package. Its installs follow the app's own key, also
/// while the pipeline still names a retired one, so that key must keep what the package's Tools want, run and go back to.
#[tokio::test]
async fn prune_keeps_what_a_configured_builtin_delivery_installed() {
    use crate::release_pipelines::{
        NodeSelector, PipelineDelivery, PipelineKind, PipelineSigning, PipelineSource,
        PipelineStorage, ReleasePipeline,
    };
    use orbit_proto::macos_app_install::MacAppInstallScope;
    use orbit_proto::macos_signing::TargetId;

    let mock = MockS3::start().await;
    let app = test_app_in_memory();
    app.scope(async || {
        config::allow_loopback_for_test(async {
            config::configure(
                ReleaseStorageUpdate::parse(
                    json!({
                        "endpoint": mock.endpoint.as_str(),
                        "region": REGION,
                        "bucket": BUCKET,
                        "access_key_id": ACCESS_KEY,
                        "secret_access_key": SECRET_KEY,
                        "max_releases_per_artifact": 1
                    })
                    .to_string()
                    .as_bytes(),
                )
                .expect("parse"),
                None,
                &mock.client,
            )
            .await
            .expect("configure S3");
            let pipeline = ReleasePipeline {
                id: TargetId::parse("server-mac").unwrap(),
                kind: PipelineKind::MacosApp,
                enabled: true,
                package: None,
                display_name: None,
                source: PipelineSource {
                    repository: "acme/desktop-app".into(),
                    branch: "main".into(),
                    workflow_path: ".github/workflows/release.yml".into(),
                    gate_jobs: vec!["Required checks".into()],
                    build_job: "Build Acme".into(),
                    attest_job: "Attest Acme".into(),
                    verify_job: "Verify Acme".into(),
                    verify_steps: vec!["Verify build provenance attestation".into()],
                    verified_artifact_prefix: "acme-verified".into(),
                    stage_artifact_prefix: None,
                    unpinned_bootstrap_step: None,
                    build_job_implies_signing_intent: true,
                    build_after_checks_verdict: true,
                    allowed_build_runner_labels: vec![],
                    max_inner_payload_bytes: None,
                },
                signing: Some(PipelineSigning {
                    target_id: TargetId::parse("server-mac").unwrap(),
                    node_selector: NodeSelector::default(),
                    commit_plist_key: None,
                    helpers: vec![],
                    identifier: None,
                }),
                storage: Some(PipelineStorage {
                    artifact_key: "macos/station".into(),
                    archive_filename: "server.zip".into(),
                    max_releases: None,
                }),
                delivery: Some(PipelineDelivery {
                    enabled: true,
                    target_id: TargetId::parse("station").unwrap(),
                    scope: MacAppInstallScope::Applications,
                    node_selector: NodeSelector::default(),
                    restart_if_running: true,
                }),
                ios_delivery: None,
            };
            // Every start of the Hub imports the operator's file again.
            let start = async || {
                testing::import_managed_pipelines(std::slice::from_ref(&pipeline)).await;
            };

            // r0 is the rollback, r2 runs, r3 is wanted and r5 is the newest. Nothing holds r1 and r4.
            let dest = mock.destination();
            let s3 = S3Client::new(&mock.client, &dest, mock.credentials());
            let tmp = tempfile::tempdir().expect("tempdir");
            let base = Utc
                .with_ymd_and_hms(2026, 12, 17, 10, 0, 0)
                .single()
                .expect("base");
            let current = ArtifactKey::macos_conn_server();
            let mut releases = Vec::new();
            for idx in 0u8..6 {
                let key = current.clone();
                let sha = commit_sha(0x90 + idx);
                let bytes = format!("PK\x03\x04server-{idx}").into_bytes();
                let path = tmp.path().join(format!("{idx}.zip"));
                std::fs::write(&path, &bytes).expect("write");
                let at = base + TimeDelta::minutes(i64::from(idx));
                mock.state.lock().expect("state").fixed_last_modified = Some(at);
                let request = PublishRequest {
                    artifact_key: key.clone(),
                    revision: &sha,
                    archive_filename: "server.zip",
                    archive_path: &path,
                    expected_sha256: &sha256_hex(&bytes),
                    expected_bytes: bytes.len() as u64,
                    signing_operation_id: None,
                    metadata: json!({}),
                };
                publish_artifact_with_options(&s3, &request, 64 * 1024, at)
                    .await
                    .expect("publish");
                releases.push((key, sha));
            }
            let in_s3 = || -> Vec<bool> {
                let state = mock.state.lock().expect("state");
                releases
                    .iter()
                    .map(|(key, sha)| {
                        let prefix = format!("{key}/{sha}/");
                        state.objects.keys().any(|name| name.starts_with(&prefix))
                    })
                    .collect()
            };

            db::insert_node("workstation-mac-5", "10.44.0.12", &[], base)
                .await
                .unwrap();
            let tool =
                db::tools::ensure_orbit_app_enrolled("workstation-mac-5", "server-mac", None, base)
                    .await
                    .unwrap();
            for idx in [0, 2] {
                db::tools::mark_orbit_app_installed(tool.id, &releases[idx].1, None, false, base)
                    .await
                    .unwrap();
            }

            let want = async |idx: usize| {
                db::sql("UPDATE tools SET desired_version = ?2 WHERE id = ?1")
                    .unwrap()
                    .bind(tool.id)
                    .bind(&releases[idx].1)
                    .update()
                    .await
                    .unwrap();
            };
            want(3).await;

            // The release before recorded the installs under the pipeline's id, and `station` as the target.
            testing::upgrade_mac_app_names(std::slice::from_ref(&pipeline)).await;
            start().await;
            assert_eq!(
                db::tools::get(tool.id).await.unwrap().unwrap().package,
                "server-mac"
            );

            let pinned = async || {
                super::prune::collect_protected_pins(&PruneOptions::default())
                    .await
                    .unwrap()
                    .scoped_revisions
                    .remove("macos/conn-server")
                    .unwrap_or_default()
            };
            let revisions =
                |held: &[usize]| held.iter().map(|&idx| releases[idx].1.clone()).collect();
            assert_eq!(pinned().await, revisions(&[0, 2, 3]));

            // The prune after signing r5, then a full one.
            let options = PruneOptions {
                now: base + TimeDelta::hours(2),
                ..PruneOptions::default()
            };
            let targeted = PruneOptions {
                artifact_keys: Some(vec![current.clone()]),
                newly_published: Some((current.clone(), releases[5].1.clone())),
                ..options.clone()
            };
            for prune in [&targeted, &options] {
                start().await;
                let report = run_prune(Some(&mock.client), prune).await;
                assert!(report.errors.is_empty(), "{:?}", report.errors);
                assert_eq!(in_s3(), [true, false, true, true, false, true]);
            }

            // r5 installs, so r2 becomes the rollback, and r0 and r3 are released.
            db::tools::mark_orbit_app_installed(tool.id, &releases[5].1, None, false, base)
                .await
                .unwrap();
            assert_eq!(pinned().await, revisions(&[2, 5]));
            for prune in [&targeted, &options] {
                start().await;
                let report = run_prune(Some(&mock.client), prune).await;
                assert!(report.errors.is_empty(), "{:?}", report.errors);
                assert_eq!(in_s3(), [false, false, true, false, false, true]);
            }
        })
        .await;
    })
    .await;
}

#[test]
fn generic_artifact_key_validates_slugs_refuses_hub_backups_and_preserves_s3_prefixes() {
    let sha = commit_sha(0x42);

    // Byte-identical S3 prefixes for all built-in keys + arbitrary custom `macos/acme-app`.
    let expected = [
        (
            ArtifactKey::macos_conn(),
            "macos/conn",
            format!("macos/conn/{sha}/"),
        ),
        (
            ArtifactKey::macos_conn_server(),
            "macos/conn-server",
            format!("macos/conn-server/{sha}/"),
        ),
        (
            ArtifactKey::macos_agent(),
            "macos/agent",
            format!("macos/agent/{sha}/"),
        ),
        (
            ArtifactKey::macos_orbit(),
            "macos/orbit",
            format!("macos/orbit/{sha}/"),
        ),
        (
            ArtifactKey::macos_remote_control(),
            "macos/remote-control",
            format!("macos/remote-control/{sha}/"),
        ),
        (
            ArtifactKey::linux_conn_server(),
            "linux/conn-server",
            format!("linux/conn-server/{sha}/"),
        ),
        (
            ArtifactKey::macos("acme-app").expect("custom macos key"),
            "macos/acme-app",
            format!("macos/acme-app/{sha}/"),
        ),
    ];
    for (key, wire, want_prefix) in expected {
        assert_eq!(key.as_str(), wire);
        assert_eq!(ArtifactKey::parse(wire).expect("parse"), key);
        let paths = key
            .object_paths(&sha, "acme-macos-arm64.zip")
            .expect("paths");
        assert_eq!(paths.prefix, want_prefix);
        assert_eq!(
            paths.archive_key,
            format!("{want_prefix}acme-macos-arm64.zip")
        );
        assert_eq!(
            key.revision_from_object_key(&paths.archive_key),
            Some(sha.clone())
        );
    }

    // `hub-backups` and traversal/invalid slugs are unconditionally refused across all constructors.
    for bad_slug in ["hub-backups", "", "-bad", "UPPER", "a/b", "..", "a_b"] {
        assert!(ArtifactKey::macos(bad_slug).is_err(), "macos {bad_slug:?}");
        assert!(ArtifactKey::linux(bad_slug).is_err(), "linux {bad_slug:?}");
        assert!(
            ArtifactKey::static_asset(bad_slug).is_err(),
            "static {bad_slug:?}"
        );
    }
    for bad_wire in [
        "hub-backups",
        "hub-backups/gen",
        "macos/hub-backups",
        "linux/hub-backups",
        "static/hub-backups",
        "unknown/acme-app",
        "macos/acme/extra",
        "macos/../escape",
    ] {
        assert!(
            ArtifactKey::parse(bad_wire).is_err(),
            "parse {bad_wire:?} must fail"
        );
    }
}

#[tokio::test]
async fn pruner_dynamically_discovers_and_prunes_custom_artifact_keys() {
    let app = test_app_in_memory();
    app.scope(async || {
        config::allow_loopback_for_test(async {
            let mock = MockS3::start().await;
            config::configure(
                ReleaseStorageUpdate::parse(
                    json!({
                        "endpoint": mock.endpoint.as_str(),
                        "region": REGION,
                        "bucket": BUCKET,
                        "access_key_id": ACCESS_KEY,
                        "secret_access_key": SECRET_KEY,
                        "max_releases_per_artifact": 2
                    })
                    .to_string()
                    .as_bytes(),
                )
                .expect("parse"),
                None,
                &mock.client,
            )
            .await
            .expect("configure");

            let custom_key = ArtifactKey::macos("acme-app").expect("custom key");
            let base_time = Utc
                .with_ymd_and_hms(2026, 12, 2, 10, 0, 0)
                .single()
                .expect("base");

            let mut commits = Vec::new();
            for idx in 1u8..=4 {
                let sha = commit_sha(0x90 + idx);
                let paths = custom_key
                    .object_paths(&sha, "acme-app-macos-arm64.zip")
                    .expect("paths");
                let pub_at = base_time + TimeDelta::minutes(i64::from(idx));
                let payload = format!("acme-signed-payload-{idx}");
                let digest = sha256_hex(payload.as_bytes());
                {
                    let mut st = mock.state.lock().expect("state");
                    let obj = |b: Vec<u8>| StoredObject {
                        bytes: Bytes::from(b),
                        content_type: "application/octet-stream".into(),
                        etag: "\"e\"".into(),
                        last_modified: pub_at,
                    };
                    st.objects
                        .insert(paths.archive_key.clone(), obj(payload.into_bytes()));
                    st.objects
                        .insert(paths.manifest_key.clone(), obj(b"{}".to_vec()));
                }
                config::record_publication(&config::NewPublication {
                    artifact_key: &custom_key.as_str(),
                    revision: &sha,
                    s3_prefix: &paths.prefix,
                    archive_filename: "acme-app-macos-arm64.zip",
                    archive_sha256: &digest,
                    archive_bytes: 21,
                    signing_operation_id: None,
                    published_at: pub_at,
                })
                .await
                .expect("record custom publication");
                commits.push(sha);
            }

            // Default PruneOptions (artifact_keys: None) discovers `macos/acme-app` dynamically
            // from `release_publications`, keeps top-2 revisions, and prunes the oldest 2.
            let report = run_prune(
                Some(&mock.client),
                &PruneOptions {
                    now: base_time + TimeDelta::days(2),
                    ..PruneOptions::default()
                },
            )
            .await;
            assert!(report.errors.is_empty(), "errors: {:?}", report.errors);
            let acme_summary = report
                .artifacts
                .iter()
                .find(|a| a.artifact_key == "macos/acme-app")
                .expect("macos/acme-app discovered dynamically");
            assert_eq!(acme_summary.pruned_s3_revisions.len(), 2);
            assert!(acme_summary.pruned_s3_revisions.contains(&commits[0]));
            assert!(acme_summary.pruned_s3_revisions.contains(&commits[1]));

            let remaining = config::list_active_publications("macos/acme-app")
                .await
                .expect("list active");
            let remaining_revs: Vec<String> = remaining.into_iter().map(|r| r.revision).collect();
            assert_eq!(remaining_revs, vec![commits[3].clone(), commits[2].clone()]);
        })
        .await;
    })
    .await;
}

#[tokio::test]
async fn prune_respects_per_pipeline_max_releases_and_pins_external_delivery_revisions() {
    use crate::release_pipelines::{
        NodeSelector, PipelineDelivery, PipelineKind, PipelineSigning, PipelineSource,
        PipelineStorage, ReleasePipeline, upsert_release_pipeline,
    };
    use orbit_proto::macos_app_install::MacAppInstallScope;
    use orbit_proto::macos_signing::TargetId;

    let app = test_app_in_memory();
    app.scope(async || {
        config::allow_loopback_for_test(async {
            let mock = MockS3::start().await;
            config::configure(
                ReleaseStorageUpdate::parse(
                    json!({
                        "endpoint": mock.endpoint.as_str(),
                        "region": REGION,
                        "bucket": BUCKET,
                        "access_key_id": ACCESS_KEY,
                        "secret_access_key": SECRET_KEY,
                        "max_releases_per_artifact": 3
                    })
                    .to_string()
                    .as_bytes(),
                )
                .expect("parse"),
                None,
                &mock.client,
            )
            .await
            .expect("configure");

            // Register configured external pipeline `acme-app` with per-pipeline `max_releases = 1`
            // and delivery target `acme-app` -> `macos/acme-app`.
            let pipeline = ReleasePipeline {
                id: TargetId::parse("acme-app").expect("id"),
                kind: PipelineKind::MacosApp,
                enabled: true,
                package: None,
                display_name: None,
                source: PipelineSource {
                    repository: "acme/desktop-app".into(),
                    branch: "main".into(),
                    workflow_path: ".github/workflows/release.yml".into(),
                    gate_jobs: vec!["Required checks".into()],
                    build_job: "Build Acme".into(),
                    attest_job: "Attest Acme".into(),
                    verify_job: "Verify Acme".into(),
                    verify_steps: vec!["Verify build provenance attestation".into()],
                    verified_artifact_prefix: "acme-verified".into(),
                    stage_artifact_prefix: None,
                    unpinned_bootstrap_step: None,
                    build_job_implies_signing_intent: true,
                    build_after_checks_verdict: true,
                    allowed_build_runner_labels: vec![],
                    max_inner_payload_bytes: None,
                },
                signing: Some(PipelineSigning {
                    target_id: TargetId::parse("acme-app").expect("target"),
                    node_selector: NodeSelector::default(),
                    commit_plist_key: Some("AcmeSourceCommit".into()),
                    helpers: vec![],
                    identifier: None,
                }),
                storage: Some(PipelineStorage {
                    artifact_key: "macos/acme-app".into(),
                    archive_filename: "acme-app-macos-arm64.zip".into(),
                    max_releases: Some(1),
                }),
                delivery: Some(PipelineDelivery {
                    enabled: true,
                    target_id: TargetId::parse("acme-app").expect("delivery target"),
                    scope: MacAppInstallScope::UserApplications,
                    node_selector: NodeSelector::default(),
                    restart_if_running: true,
                }),
                ios_delivery: None,
            };
            upsert_release_pipeline(&pipeline)
                .await
                .expect("upsert pipeline");

            let custom_key = ArtifactKey::macos("acme-app").expect("key");
            let base_time = Utc
                .with_ymd_and_hms(2026, 12, 5, 10, 0, 0)
                .single()
                .expect("base");

            let mut commits = Vec::new();
            for idx in 1u8..=4 {
                let sha = commit_sha(0xa0 + idx);
                let paths = custom_key
                    .object_paths(&sha, "acme-app-macos-arm64.zip")
                    .expect("paths");
                let pub_at = base_time + TimeDelta::minutes(i64::from(idx));
                let payload = format!("acme-signed-{idx}");
                let digest = sha256_hex(payload.as_bytes());
                {
                    let mut st = mock.state.lock().expect("state");
                    let obj = |b: Vec<u8>| StoredObject {
                        bytes: Bytes::from(b),
                        content_type: "application/octet-stream".into(),
                        etag: "\"e\"".into(),
                        last_modified: pub_at,
                    };
                    st.objects
                        .insert(paths.archive_key.clone(), obj(payload.into_bytes()));
                    st.objects
                        .insert(paths.manifest_key.clone(), obj(b"{}".to_vec()));
                }
                config::record_publication(&config::NewPublication {
                    artifact_key: &custom_key.as_str(),
                    revision: &sha,
                    s3_prefix: &paths.prefix,
                    archive_filename: "acme-app-macos-arm64.zip",
                    archive_sha256: &digest,
                    archive_bytes: 14,
                    signing_operation_id: None,
                    published_at: pub_at,
                })
                .await
                .expect("record publication");
                commits.push(sha);
            }

            // Pin oldest revision `commits[0]` as currently installed on `workstation-mac` in
            // `tools` under `manager = "orbit"`, `package = "acme-app"`.
            crate::db::insert_node("workstation-mac", "10.44.0.70", &[], base_time)
                .await
                .expect("insert workstation node");
            let acme_tool = crate::db::tools::ensure_orbit_app_enrolled(
                "workstation-mac",
                "acme-app",
                Some("Acme App"),
                base_time,
            )
            .await
            .expect("enroll acme-app");
            crate::db::tools::mark_orbit_app_installed(
                acme_tool.id,
                &commits[0],
                None,
                false,
                base_time,
            )
            .await
            .expect("mark installed");

            // Prune uses per-pipeline `max_releases = 1` (keeping newest `commits[3]`), AND pins
            // `commits[0]` via `release_pipelines` delivery mapping so ONLY `commits[1]` and
            // `commits[2]` are pruned!
            let report = run_prune(
                Some(&mock.client),
                &PruneOptions {
                    now: base_time + TimeDelta::days(2),
                    ..PruneOptions::default()
                },
            )
            .await;
            assert!(report.errors.is_empty(), "errors: {:?}", report.errors);
            let summary = report
                .artifacts
                .iter()
                .find(|a| a.artifact_key == "macos/acme-app")
                .expect("acme-app summary");
            assert_eq!(summary.pruned_s3_revisions.len(), 2);
            assert!(summary.pruned_s3_revisions.contains(&commits[1]));
            assert!(summary.pruned_s3_revisions.contains(&commits[2]));
            assert!(!summary.pruned_s3_revisions.contains(&commits[0]));
            assert!(!summary.pruned_s3_revisions.contains(&commits[3]));

            let remaining = config::list_active_publications("macos/acme-app")
                .await
                .expect("list active");
            let remaining_revs: Vec<String> = remaining.into_iter().map(|r| r.revision).collect();
            assert_eq!(remaining_revs, vec![commits[3].clone(), commits[0].clone()]);

            // Multi-artifact delivery pinning: when a second pipeline ALSO targets
            // `delivery.target_id = "acme-app"` with a distinct `storage.artifact_key`
            // (`macos/acme-app-alt`), BOTH artifact keys protect the installed revision
            // `commits[0]` without overwriting each other!
            let alt_pipeline = ReleasePipeline {
                id: TargetId::parse("acme-app-alt").expect("alt id"),
                storage: Some(PipelineStorage {
                    artifact_key: "macos/acme-app-alt".into(),
                    archive_filename: "acme-app-macos-arm64.zip".into(),
                    max_releases: Some(1),
                }),
                ..pipeline.clone()
            };
            upsert_release_pipeline(&alt_pipeline)
                .await
                .expect("upsert alt pipeline");

            let alt_key = ArtifactKey::macos("acme-app-alt").expect("alt key");
            for (idx, sha) in [&commits[0], &commits[1], &commits[3]]
                .into_iter()
                .enumerate()
            {
                let paths = alt_key
                    .object_paths(sha, "acme-app-macos-arm64.zip")
                    .expect("paths");
                let pub_at = base_time + TimeDelta::minutes(10 + idx as i64);
                let payload = format!("acme-alt-{idx}");
                let digest = sha256_hex(payload.as_bytes());
                {
                    let mut st = mock.state.lock().expect("state");
                    let obj = |b: Vec<u8>| StoredObject {
                        bytes: Bytes::from(b),
                        content_type: "application/octet-stream".into(),
                        etag: "\"e\"".into(),
                        last_modified: pub_at,
                    };
                    st.objects
                        .insert(paths.archive_key.clone(), obj(payload.into_bytes()));
                    st.objects
                        .insert(paths.manifest_key.clone(), obj(b"{}".to_vec()));
                }
                config::record_publication(&config::NewPublication {
                    artifact_key: &alt_key.as_str(),
                    revision: sha,
                    s3_prefix: &paths.prefix,
                    archive_filename: "acme-app-macos-arm64.zip",
                    archive_sha256: &digest,
                    archive_bytes: 10,
                    signing_operation_id: None,
                    published_at: pub_at,
                })
                .await
                .expect("record alt publication");
            }

            let multi_report = run_prune(
                Some(&mock.client),
                &PruneOptions {
                    now: base_time + TimeDelta::days(3),
                    ..PruneOptions::default()
                },
            )
            .await;
            assert!(
                multi_report.errors.is_empty(),
                "errors: {:?}",
                multi_report.errors
            );
            // Both `macos/acme-app` AND `macos/acme-app-alt` still retain `commits[0]`!
            let primary_after: Vec<String> = config::list_active_publications("macos/acme-app")
                .await
                .expect("list primary")
                .into_iter()
                .map(|r| r.revision)
                .collect();
            let alt_after: Vec<String> = config::list_active_publications("macos/acme-app-alt")
                .await
                .expect("list alt")
                .into_iter()
                .map(|r| r.revision)
                .collect();
            assert_eq!(primary_after, vec![commits[3].clone(), commits[0].clone()]);
            assert_eq!(alt_after, vec![commits[3].clone(), commits[0].clone()]);
        })
        .await;
    })
    .await;
}

#[tokio::test]
async fn pruner_protects_desired_installed_and_previous_versions_from_orbit_app_tools() {
    use crate::release_pipelines::{
        NodeSelector, PipelineKind, PipelineSigning, PipelineSource, PipelineStorage,
        ReleasePipeline, upsert_release_pipeline,
    };
    use orbit_proto::macos_signing::TargetId;

    let app = test_app_in_memory();
    app.scope(async || {
        let now = Utc::now();
        db::insert_node("mac-prune", "10.44.0.31", &[], now)
            .await
            .unwrap();

        let prev_sha = commit_sha(0x11);
        let inst_sha = commit_sha(0x22);
        let des_sha = commit_sha(0x33);
        let ext_prev_sha = commit_sha(0x44);
        let ext_inst_sha = commit_sha(0x55);

        // Built-in `conn` Orbit app tool row.
        let cmd =
            db::tools::ensure_orbit_app_enrolled("mac-prune", "conn", Some("Conn for Mac"), now)
                .await
                .unwrap();
        db::tools::mark_orbit_app_installed(cmd.id, &prev_sha, None, false, now)
            .await
            .unwrap();
        db::tools::mark_orbit_app_installed(cmd.id, &inst_sha, None, false, now)
            .await
            .unwrap();
        db::tools::claim_orbit_app_delivery(cmd.id, &des_sha, false, now)
            .await
            .unwrap();

        // External `macos_app` pipeline with custom `package` slug mapped to `macos/custom-pkg`.
        let pipeline = ReleasePipeline {
            id: TargetId::parse("custom-pipeline").unwrap(),
            kind: PipelineKind::MacosApp,
            enabled: true,
            package: Some("custom-app".into()),
            display_name: Some("Custom App".into()),
            source: PipelineSource {
                repository: "example/custom-app".into(),
                branch: "main".into(),
                workflow_path: ".github/workflows/release.yml".into(),
                gate_jobs: vec![],
                build_job: "build".into(),
                attest_job: "attest".into(),
                verify_job: "verify".into(),
                verify_steps: vec!["verify".into()],
                verified_artifact_prefix: "custom-".into(),
                stage_artifact_prefix: None,
                unpinned_bootstrap_step: None,
                build_job_implies_signing_intent: true,
                build_after_checks_verdict: true,
                allowed_build_runner_labels: vec![],
                max_inner_payload_bytes: None,
            },
            signing: Some(PipelineSigning {
                target_id: TargetId::parse("custom-pipeline").unwrap(),
                node_selector: NodeSelector::default(),
                commit_plist_key: None,
                helpers: vec![],
                identifier: None,
            }),
            storage: Some(PipelineStorage {
                artifact_key: "macos/custom-pkg".into(),
                archive_filename: "custom-app-macos-arm64.zip".into(),
                max_releases: Some(2),
            }),
            delivery: None,
            ios_delivery: None,
        };
        upsert_release_pipeline(&pipeline).await.unwrap();

        let ext = db::tools::ensure_orbit_app_enrolled(
            "mac-prune",
            "custom-app",
            Some("Custom App"),
            now,
        )
        .await
        .unwrap();
        db::tools::mark_orbit_app_installed(ext.id, &ext_prev_sha, None, false, now)
            .await
            .unwrap();
        db::tools::mark_orbit_app_installed(ext.id, &ext_inst_sha, None, false, now)
            .await
            .unwrap();

        let pins = super::prune::collect_protected_pins(&PruneOptions::default())
            .await
            .unwrap();
        assert_eq!(
            pins.scoped_revisions["macos/conn"],
            BTreeSet::from([prev_sha.clone(), inst_sha.clone(), des_sha.clone()])
        );
        assert_eq!(
            pins.scoped_revisions["macos/custom-pkg"],
            BTreeSet::from([ext_prev_sha.clone(), ext_inst_sha.clone()])
        );
        // Must stay scoped per artifact key and NOT leak into global_revisions.
        assert!(!pins.global_revisions.contains(&prev_sha));
        assert!(!pins.global_revisions.contains(&inst_sha));
        assert!(!pins.global_revisions.contains(&des_sha));
        assert!(!pins.global_revisions.contains(&ext_inst_sha));
    })
    .await;
}

#[tokio::test]
async fn linux_conn_server_artifact_keys_stay_isolated_per_architecture() {
    use orbit_proto::role_settings::LinuxArchitecture;

    let x64 = ArtifactKey::linux_conn_server_for_arch(LinuxArchitecture::X86_64);
    let arm = ArtifactKey::linux_conn_server_for_arch(LinuxArchitecture::Aarch64);
    assert_eq!(x64.as_str(), "linux/conn-server");
    assert_eq!(arm.as_str(), "linux/conn-server-aarch64");
    assert_eq!(
        ArtifactKey::parse("linux/conn-server-aarch64").unwrap(),
        arm
    );
    assert!(x64.holds_linux_conn_server());
    assert!(arm.holds_linux_conn_server());
    assert!(!ArtifactKey::macos_conn_server().holds_linux_conn_server());

    let app = test_app_in_memory();
    app.scope(async || {
        let now = Utc::now();
        let x64_sha = commit_sha(0x61);
        let arm_sha = commit_sha(0x62);
        let x64_digest = sha256_hex(b"x64-conn-server");
        let arm_digest = sha256_hex(b"arm64-conn-server");
        let x64_paths = x64
            .object_paths(
                &x64_sha,
                &format!("conn-server-{x64_sha}-linux-x86_64.tar.gz"),
            )
            .unwrap();
        let arm_paths = arm
            .object_paths(
                &arm_sha,
                &format!("conn-server-{arm_sha}-linux-aarch64.tar.gz"),
            )
            .unwrap();

        config::record_publication(&config::NewPublication {
            artifact_key: &x64.as_str(),
            revision: &x64_sha,
            s3_prefix: &x64_paths.prefix,
            archive_filename: &format!("conn-server-{x64_sha}-linux-x86_64.tar.gz"),
            archive_sha256: &x64_digest,
            archive_bytes: 15,
            signing_operation_id: None,
            published_at: now,
        })
        .await
        .unwrap();

        assert_eq!(
            config::latest_active_linux_conn_server_for_arch(LinuxArchitecture::X86_64)
                .await
                .unwrap()
                .map(|r| r.revision),
            Some(x64_sha.clone())
        );
        // No cross-arch fallback: ARM64 returns None when only x86_64 is published.
        assert_eq!(
            config::latest_active_linux_conn_server_for_arch(LinuxArchitecture::Aarch64)
                .await
                .unwrap(),
            None
        );

        config::record_publication(&config::NewPublication {
            artifact_key: &arm.as_str(),
            revision: &arm_sha,
            s3_prefix: &arm_paths.prefix,
            archive_filename: &format!("conn-server-{arm_sha}-linux-aarch64.tar.gz"),
            archive_sha256: &arm_digest,
            archive_bytes: 17,
            signing_operation_id: None,
            published_at: now + TimeDelta::seconds(1),
        })
        .await
        .unwrap();

        assert_eq!(
            config::latest_active_linux_conn_server_for_arch(LinuxArchitecture::X86_64)
                .await
                .unwrap()
                .map(|r| r.revision),
            Some(x64_sha)
        );
        assert_eq!(
            config::latest_active_linux_conn_server_for_arch(LinuxArchitecture::Aarch64)
                .await
                .unwrap()
                .map(|r| r.revision),
            Some(arm_sha)
        );
    })
    .await;
}
