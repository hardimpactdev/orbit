//! Path-style S3 requests signed with Signature Version 4.

use std::time::Duration;

use axum::body::Bytes;
use chrono::{DateTime, Utc};
use hmac::{Hmac, Mac};
use percent_encoding::{AsciiSet, NON_ALPHANUMERIC, utf8_percent_encode};
use reqwest::{
    Client, Method, Response,
    header::{AUTHORIZATION, HeaderValue, InvalidHeaderValue},
};
use sha2::{Digest, Sha256};
use url::{Position, Url};
use uuid::Uuid;

const OBJECT_PATH: &AsciiSet = &NON_ALPHANUMERIC
    .remove(b'-')
    .remove(b'.')
    .remove(b'_')
    .remove(b'~')
    .remove(b'/');
const SIGNED_HEADERS: &str = "host;x-amz-content-sha256;x-amz-date";

pub(super) struct Destination {
    pub(super) endpoint: Url,
    pub(super) region: String,
    pub(super) bucket: String,
}

pub(super) struct Credentials<'a> {
    pub(super) access_key_id: &'a str,
    pub(super) secret_access_key: &'a str,
}

// Keep provider responses, URLs and request headers out of the error path.
#[derive(Clone, Copy, Debug)]
pub(super) enum Unavailable {
    Transport,
    Response,
}

pub(super) struct ClientService(pub(super) Client);

pub(super) fn http_client() -> Result<Client, Unavailable> {
    http_client_builder()
        .build()
        .map_err(|_| Unavailable::Transport)
}

fn http_client_builder() -> reqwest::ClientBuilder {
    laravel_core::tls::install_crypto_provider();
    Client::builder()
        .connect_timeout(Duration::from_secs(2))
        .read_timeout(Duration::from_secs(5))
        .redirect(reqwest::redirect::Policy::none())
        .retry(reqwest::retry::never())
}

pub(super) struct S3<'a> {
    http: &'a Client,
    destination: &'a Destination,
    credentials: Credentials<'a>,
}

impl<'a> S3<'a> {
    pub(super) fn new(
        http: &'a Client,
        destination: &'a Destination,
        credentials: Credentials<'a>,
    ) -> Self {
        Self {
            http,
            destination,
            credentials,
        }
    }

    pub(super) async fn probe(&self) -> Result<(), Unavailable> {
        let key = format!("orbit-document-probes/{}", Uuid::new_v4());
        let payload = Sha256::digest(Uuid::new_v4().as_bytes());
        let verified = async {
            self.put(&key, Bytes::copy_from_slice(&payload)).await?;
            let actual = self.get(&key, payload.len()).await?;
            (actual.as_slice() == payload.as_slice())
                .then_some(())
                .ok_or(Unavailable::Response)
        }
        .await;
        // Even a failed PUT may have reached S3. Delete only this probe's generated key.
        let deleted = self.delete(&key).await;
        verified.and(deleted)
    }

    pub(super) async fn get(&self, key: &str, max_bytes: usize) -> Result<Vec<u8>, Unavailable> {
        let mut response = self.open(key).await?;
        let mut data = Vec::new();
        while let Some(chunk) = response.chunk().await.map_err(|_| Unavailable::Transport)? {
            if chunk.len() > max_bytes - data.len() {
                return Err(Unavailable::Response);
            }
            data.extend_from_slice(&chunk);
        }
        Ok(data)
    }

    pub(super) async fn open(&self, key: &str) -> Result<Response, Unavailable> {
        self.request(&Method::GET, key, Bytes::new()).await
    }

    pub(super) async fn put(&self, key: &str, body: Bytes) -> Result<(), Unavailable> {
        self.request(&Method::PUT, key, body).await?;
        Ok(())
    }

    pub(super) async fn delete(&self, key: &str) -> Result<(), Unavailable> {
        self.request(&Method::DELETE, key, Bytes::new()).await?;
        Ok(())
    }

    async fn request(
        &self,
        method: &Method,
        key: &str,
        body: Bytes,
    ) -> Result<Response, Unavailable> {
        if key.is_empty() || key.split('/').any(|part| matches!(part, "." | "..")) {
            return Err(Unavailable::Response);
        }
        let path = utf8_percent_encode(key, OBJECT_PATH);
        let mut url = self.destination.endpoint.clone();
        url.set_path(&format!("/{}/{path}", self.destination.bucket));

        let date = Utc::now();
        let timestamp = date.format("%Y%m%dT%H%M%SZ").to_string();
        let payload_hash = hex::encode(Sha256::digest(&body));
        let authorization = authorization(
            method,
            &url,
            date,
            &payload_hash,
            self.destination,
            &self.credentials,
        )
        .map_err(|_| Unavailable::Transport)?;
        let response = self
            .http
            .request(method.clone(), url)
            .timeout(Duration::from_secs(30))
            .header(AUTHORIZATION, authorization)
            .header("x-amz-date", timestamp)
            .header("x-amz-content-sha256", payload_hash)
            .body(body)
            .send()
            .await
            .map_err(|_| Unavailable::Transport)?;
        if response.status().is_success() {
            Ok(response)
        } else {
            Err(if response.status() == reqwest::StatusCode::NOT_FOUND {
                Unavailable::Response
            } else {
                Unavailable::Transport
            })
        }
    }
}

fn authorization(
    method: &Method,
    url: &Url,
    date: DateTime<Utc>,
    payload_hash: &str,
    destination: &Destination,
    credentials: &Credentials<'_>,
) -> Result<HeaderValue, InvalidHeaderValue> {
    let timestamp = date.format("%Y%m%dT%H%M%SZ");
    let day = date.format("%Y%m%d");
    let host = &url[Position::BeforeHost..Position::AfterPort];
    let path = url.path();
    let canonical = format!(
        "{method}\n{path}\n\nhost:{host}\nx-amz-content-sha256:{payload_hash}\nx-amz-date:{timestamp}\n\n{SIGNED_HEADERS}\n{payload_hash}"
    );
    let scope = format!("{day}/{}/s3/aws4_request", destination.region);
    let canonical_hash = hex::encode(Sha256::digest(canonical.as_bytes()));
    let string_to_sign = format!("AWS4-HMAC-SHA256\n{timestamp}\n{scope}\n{canonical_hash}");

    let secret = format!("AWS4{}", credentials.secret_access_key);
    let date_key = hmac(secret.as_bytes(), day.to_string().as_bytes());
    let region_key = hmac(&date_key, destination.region.as_bytes());
    let service_key = hmac(&region_key, b"s3");
    let signing_key = hmac(&service_key, b"aws4_request");
    let signature = hex::encode(hmac(&signing_key, string_to_sign.as_bytes()));
    let mut value = HeaderValue::from_str(&format!(
        "AWS4-HMAC-SHA256 Credential={}/{scope}, SignedHeaders={SIGNED_HEADERS}, Signature={signature}",
        credentials.access_key_id
    ))?;
    value.set_sensitive(true);
    Ok(value)
}

fn hmac(key: &[u8], data: &[u8]) -> [u8; 32] {
    let mut mac = Hmac::<Sha256>::new_from_slice(key).expect("HMAC permits any key length");
    mac.update(data);
    mac.finalize().into_bytes().into()
}

#[cfg(test)]
pub(super) mod tests;
