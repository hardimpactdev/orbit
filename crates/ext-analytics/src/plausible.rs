pub(super) mod stats;
mod visitors;

use std::time::Duration;

use orbit_extension::{Host, Secret};
use reqwest::{Certificate, Client};

use crate::{plausible::stats::ReadError, store::Stack};

pub(super) struct Plausible {
    client: Client,
    origin: String,
    key: Secret,
}

impl Plausible {
    pub(super) async fn connect(
        host: &dyn Host,
        stack: &Stack,
        key: Secret,
    ) -> Result<Self, ReadError> {
        let tls = host
            .private_route_tls(&stack.node)
            .await
            .map_err(|_| ReadError::UNREACHABLE)?;
        let root = Certificate::from_pem(tls.certificate.as_bytes())
            .map_err(|_| ReadError::UNREACHABLE)?;
        let client =
            orbit_http::HardenedClient::new(Duration::from_secs(5), Duration::from_secs(10))
                .root_certificate(root)
                .builder()
                .https_only(true)
                .local_address(tls.source)
                .resolve(&stack.domain, tls.destination)
                .timeout(Duration::from_secs(10))
                .build()
                .map_err(|_| ReadError::UNREACHABLE)?;
        Ok(Self {
            client,
            origin: format!("https://{}:{}", stack.domain, tls.destination.port()),
            key,
        })
    }
}
