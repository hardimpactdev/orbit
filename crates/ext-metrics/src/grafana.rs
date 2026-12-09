use std::time::Duration;

use laravel::db::Connection;
use orbit_extension::{Host, HostResult, Refusal, Secret};
use reqwest::{Certificate, Client, StatusCode, redirect::Policy};
use serde::Serialize;

use crate::store::{self, Credentials, Stack};

pub(super) struct Grafana {
    client: Client,
    origin: String,
}

impl Grafana {
    pub(super) async fn connect(host: &dyn Host, placement: &Stack) -> HostResult<Self> {
        let tls = host.private_route_tls(&placement.node).await?;
        let root = Certificate::from_pem(tls.certificate.as_bytes()).map_err(|_| unavailable())?;
        let client = Client::builder()
            .https_only(true)
            .no_proxy()
            .local_address(tls.source)
            .redirect(Policy::none())
            .tls_certs_only([root])
            .resolve(&placement.domain, tls.destination)
            .timeout(Duration::from_secs(5))
            .build()
            .map_err(|_| unavailable())?;
        Ok(Self {
            client,
            origin: format!("https://{}:{}", placement.domain, tls.destination.port()),
        })
    }

    async fn accepts(&self, username: &Secret, password: &Secret) -> HostResult<bool> {
        match self
            .client
            .get(format!("{}/api/user", self.origin))
            .basic_auth(username.expose(), Some(password.expose()))
            .send()
            .await
            .map_err(|_| unavailable())?
            .status()
        {
            StatusCode::OK => Ok(true),
            StatusCode::UNAUTHORIZED => Ok(false),
            _ => Err(unavailable()),
        }
    }

    async fn change(&self, current: &Credentials, password: &Secret) -> HostResult<()> {
        #[derive(Serialize)]
        #[serde(rename_all = "camelCase")]
        struct Change<'a> {
            old_password: &'a str,
            new_password: &'a str,
            confirm_new: &'a str,
        }

        let response = self
            .client
            .put(format!("{}/api/user/password", self.origin))
            .basic_auth(current.username.expose(), Some(current.password.expose()))
            .json(&Change {
                old_password: current.password.expose(),
                new_password: password.expose(),
                confirm_new: password.expose(),
            })
            .send()
            .await
            .map_err(|_| unavailable())?;
        if response.status().is_success() {
            Ok(())
        } else {
            Err(Refusal::new(
                502,
                "metrics.grafana_reset_failed",
                "Grafana rejected the password change.",
            ))
        }
    }
}

pub(super) fn missing() -> Refusal {
    Refusal::conflict(
        "metrics.credentials_missing",
        "Deploy Metrics to initialize the Grafana login.",
    )
}

fn unavailable() -> Refusal {
    Refusal::new(
        502,
        "metrics.grafana_unavailable",
        "The Gateway could not verify the Grafana login.",
    )
}

pub(super) async fn verified(db: &Connection, client: &Grafana) -> HostResult<Credentials> {
    let mut credentials = store::credentials(db).await?.ok_or_else(missing)?;
    if client
        .accepts(&credentials.username, &credentials.password)
        .await?
    {
        return Ok(credentials);
    }
    // A previous reset may have committed in Grafana before the Gateway could promote its password.
    if let Some(password) = store::pending_password(db).await?
        && client.accepts(&credentials.username, &password).await?
    {
        credentials.password = password;
        return Ok(credentials);
    }
    Err(unavailable())
}

pub(super) async fn initialize(
    host: &dyn Host,
    db: &Connection,
    placement: &Stack,
) -> HostResult<()> {
    // Grafana's first-run login is only reachable on loopback or through this Route by the Gateway.
    // The managed password never enters Docker's environment or files.
    let initial = Credentials {
        username: Secret::new("admin"),
        password: Secret::new("admin"),
    };
    let client = Grafana::connect(host, placement).await?;
    if let Some(active) = store::credentials(db).await? {
        if !client.accepts(&active.username, &active.password).await? {
            if let Some(pending) = store::pending_password(db).await?
                && client.accepts(&active.username, &pending).await?
            {
                store::promote_password(db, &active.username).await?;
            } else {
                // A new volume, for example after moving the stack, starts with Grafana's first-run login.
                client.change(&initial, &active.password).await?;
                if !client.accepts(&active.username, &active.password).await? {
                    return Err(unavailable());
                }
            }
        }
    } else {
        rotate(db, &client, &initial).await?;
    }
    store::set_readiness(db, store::Readiness::Ready).await
}

pub(super) async fn rotate(
    db: &Connection,
    client: &Grafana,
    current: &Credentials,
) -> HostResult<()> {
    let pending = match store::pending_password(db).await? {
        Some(password) => {
            if client.accepts(&current.username, &password).await? {
                return store::promote_password(db, &current.username).await;
            }
            password
        }
        None => store::stage_password(db).await?,
    };
    // Persist the candidate first. A lost response or failed commit leaves both logins available
    // for verification on retry. Only the verified candidate can become the active password.
    let changed = client.change(current, &pending).await;
    if client.accepts(&current.username, &pending).await? {
        return store::promote_password(db, &current.username).await;
    }
    changed?;
    Err(unavailable())
}
