pub(super) mod stats;

use std::{net::SocketAddr, time::Duration};

use orbit_extension::{Host, HostResult, Refusal, Secret};
use reqwest::{Certificate, Client, Method, Response, StatusCode, redirect::Policy};
use serde::Serialize;

use crate::store::Stack;

pub(super) struct Plausible {
    client: Client,
    origin: String,
    key: Secret,
    pub destination: SocketAddr,
}

impl Plausible {
    pub(super) async fn connect(host: &dyn Host, stack: &Stack, key: Secret) -> HostResult<Self> {
        let tls = host.private_route_tls(&stack.node).await?;
        let root = Certificate::from_pem(tls.certificate.as_bytes()).map_err(|_| unavailable())?;
        let client = Client::builder()
            .https_only(true)
            .no_proxy()
            .local_address(tls.source)
            .redirect(Policy::none())
            .tls_certs_only([root])
            .resolve(&stack.domain, tls.destination)
            .timeout(Duration::from_secs(10))
            .build()
            .map_err(|_| unavailable())?;
        Ok(Self {
            client,
            origin: format!("https://{}:{}", stack.domain, tls.destination.port()),
            key,
            destination: tls.destination,
        })
    }

    pub(super) async fn exists(&self, domain: &str) -> HostResult<bool> {
        let response = self.site(Method::GET, domain).await?;
        match response.status() {
            StatusCode::OK => Ok(true),
            StatusCode::NOT_FOUND => Ok(false),
            status => Err(rejected(status)),
        }
    }

    pub(super) async fn create(&self, domain: &str) -> HostResult<StatusCode> {
        #[derive(Serialize)]
        struct Site<'a> {
            domain: &'a str,
        }
        let response = self
            .client
            .post(format!("{}/api/v1/sites", self.origin))
            .bearer_auth(self.key.expose())
            .json(&Site { domain })
            .send()
            .await
            .map_err(|_| unavailable())?;
        Ok(response.status())
    }

    pub(super) async fn remove(&self, domain: &str) -> HostResult<()> {
        let status = self.site(Method::DELETE, domain).await?.status();
        if status.is_success() || status == StatusCode::NOT_FOUND {
            Ok(())
        } else {
            Err(rejected(status))
        }
    }

    async fn site(&self, method: Method, domain: &str) -> HostResult<Response> {
        self.client
            .request(method, format!("{}/api/v1/sites/{domain}", self.origin))
            .bearer_auth(self.key.expose())
            .send()
            .await
            .map_err(|_| unavailable())
    }
}

fn unavailable() -> Refusal {
    Refusal::new(
        502,
        "analytics.plausible_unavailable",
        "The Gateway could not reach the Plausible Sites API.",
    )
}

pub(super) fn rejected(status: StatusCode) -> Refusal {
    Refusal::new(
        502,
        "analytics.plausible_refused",
        format!("The Plausible Sites API returned HTTP {}.", status.as_u16()),
    )
}
