use std::{
    io,
    net::SocketAddr,
    sync::{Arc, Mutex},
};

use axum::{
    Router,
    extract::{Request, State},
    http::{StatusCode, header},
    response::{IntoResponse as _, Response},
    serve::Listener,
};
use tokio::{
    net::{TcpListener, TcpStream},
    task::JoinHandle,
};
use tokio_rustls::{
    TlsAcceptor,
    rustls::{ServerConfig, pki_types::PrivatePkcs8KeyDer},
    server::TlsStream,
};

use super::{Credentials, Destination, S3, authorization, hmac, http_client_builder};
use axum::body::{Bytes, to_bytes};
use chrono::{TimeZone as _, Utc};
use reqwest::{Client, Method};
use sha2::{Digest as _, Sha256};
use url::Url;

pub(crate) const ACCESS_KEY: &str = "example-test-access-key";
pub(crate) const SECRET_KEY: &str = "example-test-secret-key";
pub(crate) const REGION: &str = "test-region-1";

#[test]
fn signs_a_fixed_s3_request() {
    let url = Url::parse("https://examplebucket.s3.amazonaws.com/test.txt").expect("fixture URL");
    let destination = Destination {
        endpoint: url.clone(),
        region: "us-east-1".into(),
        bucket: "examplebucket".into(),
    };
    let value = authorization(
        &Method::GET,
        &url,
        Utc.with_ymd_and_hms(2013, 5, 24, 0, 0, 0)
            .single()
            .expect("UTC fixture date"),
        &hex::encode(Sha256::digest([])),
        &destination,
        &Credentials {
            access_key_id: "AKIAIOSFODNN7EXAMPLE",
            secret_access_key: "wJalrXUtnFEMI/K7MDENG/bPxRfiCYEXAMPLEKEY",
        },
    )
    .expect("signed test request");
    assert!(value.is_sensitive());
    assert_eq!(
        value,
        "AWS4-HMAC-SHA256 Credential=AKIAIOSFODNN7EXAMPLE/20130524/us-east-1/s3/aws4_request, SignedHeaders=host;x-amz-content-sha256;x-amz-date, Signature=df548e2ce037944d03f3e68682813b093763996d597cf890ca3d9037fd231eb4"
    );
}

#[tokio::test]
async fn sends_signed_get_put_and_delete_without_acl_or_path_normalization() {
    let s3 = MockS3::start().await;
    let destination = Destination {
        endpoint: s3.endpoint.clone(),
        region: REGION.into(),
        bucket: "documents".into(),
    };
    let storage = S3::new(
        &s3.client,
        &destination,
        Credentials {
            access_key_id: ACCESS_KEY,
            secret_access_key: SECRET_KEY,
        },
    );

    let key = "a//b% +?#é";
    storage
        .put(key, Bytes::from_static(b"content"))
        .await
        .expect("signed PUT");
    assert!(storage.get(key, 6).await.is_err());
    assert_eq!(storage.get(key, 7).await.expect("signed GET"), b"content");
    storage.delete(key).await.expect("signed DELETE");
    let path = "/documents/a//b%25%20%2B%3F%23%C3%A9";
    let state = s3.state.lock().expect("mock state");
    assert_eq!(
        state.requests,
        ["PUT", "GET", "GET", "DELETE"].map(|method| (method.to_owned(), path.to_owned()))
    );
    assert!(state.object.is_none());
}

#[derive(Default)]
pub(crate) struct MockState {
    pub(crate) requests: Vec<(String, String)>,
    pub(crate) object: Option<(String, Bytes)>,
    pub(crate) refuse_put: bool,
    pub(crate) refuse_delete: bool,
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
        let app = Router::new().fallback(mock).with_state(Arc::clone(&state));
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

async fn mock(State(state): State<Arc<Mutex<MockState>>>, request: Request) -> Response {
    let (parts, body) = request.into_parts();
    let body = to_bytes(body, 1024).await.expect("small test body");
    let timestamp = parts.headers["x-amz-date"].to_str().expect("signing time");
    let host = parts.headers[header::HOST].to_str().expect("S3 host");
    let payload_hash = hex::encode(Sha256::digest(&body));
    assert_eq!(parts.headers["x-amz-content-sha256"], payload_hash);
    assert!(!parts.headers.contains_key("x-amz-acl"));
    let path = parts.uri.path();
    assert!(parts.uri.query().is_none());
    let canonical = [
        parts.method.as_str(),
        path,
        "",
        &format!("host:{host}"),
        &format!("x-amz-content-sha256:{payload_hash}"),
        &format!("x-amz-date:{timestamp}"),
        "",
        "host;x-amz-content-sha256;x-amz-date",
        &payload_hash,
    ]
    .join("\n");
    let scope = format!("{}/{REGION}/s3/aws4_request", &timestamp[..8]);
    let signing_key = scope
        .split('/')
        .fold(format!("AWS4{SECRET_KEY}").into_bytes(), |key, part| {
            hmac(&key, part.as_bytes()).to_vec()
        });
    let message = [
        "AWS4-HMAC-SHA256",
        timestamp,
        &scope,
        &hex::encode(Sha256::digest(canonical.as_bytes())),
    ]
    .join("\n");
    let signature = hex::encode(hmac(&signing_key, message.as_bytes()));
    assert_eq!(
        parts.headers[header::AUTHORIZATION],
        format!(
            "AWS4-HMAC-SHA256 Credential={ACCESS_KEY}/{scope}, SignedHeaders=host;x-amz-content-sha256;x-amz-date, Signature={signature}"
        )
    );

    let mut state = state.lock().expect("mock state");
    state
        .requests
        .push((parts.method.to_string(), path.to_owned()));
    match parts.method {
        Method::PUT => {
            state.object = Some((path.to_owned(), body));
            if state.refuse_put {
                (
                    StatusCode::BAD_GATEWAY,
                    format!("provider echoed {ACCESS_KEY} {SECRET_KEY}"),
                )
                    .into_response()
            } else {
                StatusCode::OK.into_response()
            }
        }
        Method::GET => {
            if let Some((key, content)) = &state.object
                && key == path
            {
                return content.clone().into_response();
            }
            StatusCode::NOT_FOUND.into_response()
        }
        Method::DELETE if state.refuse_delete => StatusCode::FORBIDDEN.into_response(),
        Method::DELETE => {
            assert_eq!(
                state.object.as_ref().map(|(key, _)| key.as_str()),
                Some(path)
            );
            state.object = None;
            StatusCode::NO_CONTENT.into_response()
        }
        _ => StatusCode::METHOD_NOT_ALLOWED.into_response(),
    }
}
