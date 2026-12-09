pub(super) mod stats;

use std::time::Duration;

use orbit_extension::{Host, Secret};
use reqwest::{Certificate, Client, redirect::Policy};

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
        let client = Client::builder()
            .https_only(true)
            .no_proxy()
            .local_address(tls.source)
            .redirect(Policy::none())
            .tls_certs_only([root])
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
