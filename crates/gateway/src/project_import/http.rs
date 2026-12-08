//! Typed HTTP requests with fixed-origin, redacted errors.

use std::{path::Path, time::Duration};

use anyhow::{Context, Result, ensure};
use reqwest::{Client, Method, RequestBuilder, Response, StatusCode, Url, header};
use serde::{Deserialize, de::DeserializeOwned};
use zeroize::Zeroizing;

pub(super) fn client() -> reqwest::ClientBuilder {
    laravel_core::tls::install_crypto_provider();
    Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .connect_timeout(Duration::from_secs(10))
        .timeout(Duration::from_secs(60))
}

pub(super) struct Http {
    client: Client,
    base: Url,
    token: Option<Zeroizing<String>>,
}

impl Http {
    pub(super) fn new(base: &str, token_file: Option<&Path>) -> Result<Self> {
        let base = Url::parse(base).context("invalid Gateway API URL")?;
        ensure!(
            matches!(base.scheme(), "http" | "https")
                && base.host().is_some()
                && base.username().is_empty()
                && base.password().is_none()
                && base.query().is_none()
                && base.fragment().is_none(),
            "Gateway API URL must be an HTTP(S) URL without credentials, a query or a fragment"
        );
        let token = token_file
            .map(|path| {
                let contents = Zeroizing::new(
                    std::fs::read_to_string(path).context("read Gateway token file")?,
                );
                let token = contents.trim();
                ensure!(!token.is_empty(), "Gateway token file is empty");
                Ok::<_, anyhow::Error>(Zeroizing::new(token.to_owned()))
            })
            .transpose()?;
        Ok(Self {
            client: client().build()?,
            base,
            token,
        })
    }

    pub(super) fn token(&self) -> Option<&str> {
        self.token.as_ref().map(|token| token.as_str())
    }

    pub(super) fn request(&self, method: Method, path: &[&str]) -> RequestBuilder {
        let mut url = self.base.clone();
        url.path_segments_mut()
            .expect("validated HTTP URL")
            .pop_if_empty()
            .extend(path);
        let request = self
            .client
            .request(method, url)
            .header(header::ACCEPT, "application/json");
        match &self.token {
            Some(token) => request.bearer_auth(token.as_str()),
            None => request,
        }
    }

    pub(super) async fn get<T: DeserializeOwned>(&self, path: &[&str]) -> Result<T> {
        let response = send(self.request(Method::GET, path), path).await?;
        decode(response, StatusCode::OK, path).await
    }
}

#[derive(Deserialize)]
pub(super) struct Data<T> {
    pub(super) data: T,
}

pub(super) async fn send(request: RequestBuilder, path: &[&str]) -> Result<Response> {
    request
        .send()
        .await
        .map_err(reqwest::Error::without_url)
        .with_context(|| format!("Gateway request /{}", path.join("/")))
}

pub(super) fn check(response: &Response, expected: &[StatusCode], path: &[&str]) -> Result<()> {
    ensure!(
        expected.contains(&response.status()),
        "Gateway /{} returned HTTP {}",
        path.join("/"),
        response.status()
    );
    Ok(())
}

pub(super) async fn decode<T: DeserializeOwned>(
    response: Response,
    expected: StatusCode,
    path: &[&str],
) -> Result<T> {
    check(&response, &[expected], path)?;
    response
        .json()
        .await
        .map_err(|_| anyhow::anyhow!("invalid Gateway response at /{}", path.join("/")))
}
