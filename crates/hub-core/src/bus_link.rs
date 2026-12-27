//! The Hub's connection to the message bus.
//!
//! The bus runs on the node that holds the `bus` role, or beside the Hub when none does. The Hub makes itself a certificate at
//! each start, dials that address, and does the same for every connection it gets: it gives the bus the list of who may
//! connect ([`crate::bus_access`]). Until then the bus lets in nobody else.
//!
//! When the role moves, [`follow`] finds the bus at its new node and leaves the old one. The nodes learn the new address when
//! they ask for their certificate ([`certify`]), which they do whenever they lose the bus.

use std::net::IpAddr;
use std::time::Duration;

use chrono::{DateTime, TimeDelta, Utc};
use orbit_bus_client::{Client, Config, Credentials, Error, link::Tuning};
use orbit_bus_proto::{Endpoint, PORT, Principal};
use orbit_proto::node_key::{Certified, Certify};
use tokio::sync::oneshot;

use crate::bus_access::SyncError;
use crate::{AppState, access, db, pki, presence};

/// How long the Hub's certificate lasts. Each start makes a new one.
const HUB_CERTIFICATE: TimeDelta = TimeDelta::days(365);
/// How long a node's certificate lasts. Its agent asks for a new one well before.
const NODE_CERTIFICATE: TimeDelta = TimeDelta::hours(24);
/// How long the Hub waits before it gives the bus the list again that it did not take.
const RETRY: Duration = Duration::from_secs(2);

/// Where the bus is: the address of the node that holds the role, in the fleet's network, or the Hub's own.
///
/// # Errors
/// The records could not be read.
pub async fn endpoint(state: &AppState) -> db::Result<Option<Endpoint>> {
    let holder = db::sql(
        "SELECT coalesce(n.wireguard_ip, n.host) FROM node_roles r JOIN nodes n ON n.name = r.node
         WHERE r.role = 'bus' AND r.status = 'active'",
    )?
    .scalar::<String>()
    .await?;
    let host = match holder {
        Some(host) => host,
        None => match state.node_http_address {
            Some(own) => own.ip().to_string(),
            None => return Ok(None),
        },
    };
    Ok(Some(Endpoint { host, port: PORT }))
}

/// Dials the bus at `endpoint` as the Hub.
///
/// # Errors
/// The Hub's certificate could not be made.
pub async fn connect(endpoint: Endpoint, now: DateTime<Utc>) -> anyhow::Result<Client> {
    let root = pki::root().await?;
    let key = rcgen::KeyPair::generate()?;
    let certificate = pki::issue_bus(
        &root,
        &Principal::Hub,
        &[],
        &key.public_key_pem(),
        HUB_CERTIFICATE,
        now,
    )?;
    Client::start(Config {
        endpoints: vec![endpoint],
        root: root.certificate,
        credentials: Credentials::Certificate {
            certificate,
            key: key.serialize_pem(),
        },
        tuning: Tuning::default(),
    })
    .map_err(anyhow::Error::msg)
}

/// Serves the nodes on `client`, gives the bus the list with each new connection, and follows who is online. It ends only
/// with the client.
async fn run(state: &AppState, client: &Client, ready: oneshot::Sender<()>) -> anyhow::Result<()> {
    let _serving = state.asks.serve(client).await?;
    let lists = async {
        let mut status = client.status();
        let mut given = None;
        loop {
            let connection = status
                .borrow_and_update()
                .connected
                .as_ref()
                .map(|c| c.connection_id);
            if connection.is_some() && connection != given {
                match state.access.connected(client).await {
                    Ok(()) => given = connection,
                    Err(error) => {
                        tracing::warn!(%error, "the bus did not take the list of who may connect");
                        tokio::time::sleep(RETRY).await;
                        continue;
                    }
                }
            }
            if status.changed().await.is_err() {
                return;
            }
        }
    };
    tokio::select! {
        () = lists => anyhow::bail!("the bus client ended"),
        followed = presence::follow(state, client, ready) => Ok(followed?),
    }
}

/// Connects to the bus and stays connected, wherever it is, until the Hub stops. `ready` is told once the Hub first knows
/// who is online.
pub async fn follow(state: AppState, ready: oneshot::Sender<()>) {
    let mut ready = Some(ready);
    let mut moved = state.bus_moved.subscribe();
    loop {
        moved.borrow_and_update();
        let started: anyhow::Result<_> = async {
            let endpoint = endpoint(&state)
                .await
                .map_err(|error| anyhow::anyhow!("{error}"))?
                .ok_or_else(|| {
                    anyhow::anyhow!(
                        "no node holds the bus role, and the Hub has no address of its own"
                    )
                })?;
            tracing::info!(%endpoint, "connecting to the message bus");
            Ok((connect(endpoint.clone(), Utc::now()).await?, endpoint))
        }
        .await;
        match started {
            Ok((client, endpoint)) => {
                if let Some(former) = state.bus.connect(client.clone(), endpoint) {
                    former.close().await;
                }
                let ready = ready.take().unwrap_or_else(|| oneshot::channel().0);
                tokio::select! {
                    ended = run(&state, &client, ready) => if let Err(error) = ended {
                        tracing::warn!(%error, "the message bus is lost; connecting again");
                    },
                    _ = moved.changed() => continue,
                }
            }
            Err(error) => tracing::warn!(
                error = format!("{error:#}"),
                "cannot connect to the message bus"
            ),
        }
        tokio::select! {
            () = tokio::time::sleep(RETRY) => {}
            _ = moved.changed() => {}
        }
    }
}

/// Tests: connects to the bus at `endpoint` and stays there, as [`follow`] does with the one the records name.
#[cfg(any(test, feature = "test-fixtures"))]
pub async fn test_connect(state: &AppState, endpoint: Endpoint) {
    let client = connect(endpoint.clone(), Utc::now())
        .await
        .expect("connect to the test bus");
    drop(state.bus.connect(client.clone(), endpoint));
    let (ready, online) = oneshot::channel();
    let state = state.clone();
    laravel::task::spawn(async move { run(&state, &client, ready).await });
    online.await.expect("the test bus takes the Hub");
}

/// Whether the Hub is connected to the bus at the address the records name now.
pub async fn is_current(state: &AppState) -> bool {
    #[cfg(any(test, feature = "test-fixtures"))]
    if state.bus.agent().is_some() {
        return true;
    }
    let Some((client, at)) = state.bus.connection() else {
        return false;
    };
    let connected = client.status().borrow().connected.is_some();
    connected && endpoint(state).await.is_ok_and(|now| now == Some(at))
}

/// Why a node got no certificate.
#[derive(Debug)]
pub enum CertifyError {
    /// The request is not one the node signed just now, or did not come from the node's address. The answer does not say
    /// which.
    Refused,
    /// The public key cannot be certified.
    KeyInvalid(String),
    /// The Hub could not do its part.
    Failed(String),
}

impl From<laravel::Error> for CertifyError {
    fn from(error: laravel::Error) -> Self {
        Self::Failed(error.to_string())
    }
}

/// Certifies the key of the node that signed `request` with the key the Hub recorded, and says where the bus is.
///
/// `peer` is where the request came from. A node that has an address in the fleet's network must ask from it.
///
/// # Errors
/// See [`CertifyError`].
pub async fn certify(
    state: &AppState,
    request: &Certify,
    peer: IpAddr,
    now: DateTime<Utc>,
) -> Result<Certified, CertifyError> {
    let node = db::get_node(&request.node).await?;
    let Some((node, node_key)) = node.and_then(|node| {
        let key = node.node_key.clone()?;
        Some((node, key))
    }) else {
        return Err(CertifyError::Refused);
    };
    let elsewhere = node
        .wireguard_ip
        .as_deref()
        .is_some_and(|own| own.parse() != Ok(peer.to_canonical()));
    if elsewhere || !request.verify(&node_key, now.timestamp()) {
        return Err(CertifyError::Refused);
    }
    let failed = |error: &dyn std::fmt::Display| CertifyError::Failed(error.to_string());
    let root = pki::root().await.map_err(|error| failed(&error))?;
    let principal = Principal::Node(node.name.clone());
    let certificate = pki::issue_bus(
        &root,
        &principal,
        &[],
        &request.public_key,
        NODE_CERTIFICATE,
        now,
    )
    .map_err(|error| match error {
        pki::Error::Key(why) => CertifyError::KeyInvalid(why),
        other => failed(&other),
    })?;
    let digest = pki::certificate_digest(&certificate).map_err(|error| failed(&error))?;
    // Recorded before it is handed out, so that one the node's next key ends is always known.
    db::bus_access::issued(&digest, &node.name, &node_key, now + NODE_CERTIFICATE, now).await?;
    let endpoint = endpoint(state)
        .await?
        .ok_or_else(|| CertifyError::Failed("nobody runs the message bus".into()))?;
    Ok(Certified {
        certificate,
        root: root.certificate,
        endpoints: vec![endpoint.to_string()],
    })
}

/// How long the bus may take to cut off whoever a change of the records revokes.
const REVOKE: Duration = Duration::from_secs(60);

/// Makes a committed change of the records count on the bus. Once it returns, whoever they no longer name is cut off, with
/// its streams and calls.
///
/// # Errors
/// The bus did not confirm it. It still may let in whom the records revoked, until the Hub reaches it.
pub async fn sync(state: &AppState) -> Result<(), access::RevokeFailureCode> {
    #[cfg(any(test, feature = "test-fixtures"))]
    if state.bus.agent().is_some() && state.bus.client().is_none() {
        return Ok(());
    }
    let client = state
        .bus
        .client()
        .ok_or(access::RevokeFailureCode::Unreachable)?;
    match tokio::time::timeout(REVOKE, state.access.sync(&client)).await {
        Ok(Ok(())) => Ok(()),
        Ok(Err(error)) => {
            tracing::warn!(%error, "the bus did not take a change of who may connect");
            Err(match error {
                SyncError::Records(_) => access::RevokeFailureCode::Internal,
                SyncError::Bus(Error::Refused(_)) => access::RevokeFailureCode::Rejected,
                SyncError::Bus(_) => access::RevokeFailureCode::Unreachable,
            })
        }
        Err(_) => Err(access::RevokeFailureCode::Timeout),
    }
}

/// [`sync`] after `what` was committed, for a change that stays as it is whether or not the bus heard of it. A bus it cannot
/// reach gets the whole list when the Hub connects.
pub async fn changed(state: &AppState, what: &'static str) {
    if let Err(code) = sync(state).await {
        tracing::warn!(
            what,
            ?code,
            "the bus does not know a change of who may connect yet"
        );
    }
}

/// Ends the bus connections a change of a node or a grant revokes.
#[derive(Debug)]
pub struct AccessRemoval;

impl access::AccessRemovalHook for AccessRemoval {
    fn removed<'a>(&'a self, _consumer: &'a str, _serving: &'a str) -> access::HookFuture<'a> {
        Box::pin(std::future::ready(Ok(())))
    }

    fn revoke<'a>(
        &'a self,
        state: &'a AppState,
        node: &'a str,
        change: access::Revocation<'a>,
    ) -> access::RevokeFuture<'a> {
        Box::pin(async move {
            let serving = match change {
                access::Revocation::Grant { serving } => serving,
                access::Revocation::Identity | access::Revocation::Removal { .. } => node,
            };
            let kind = access::RevokeTargetKind::Bus;
            sync(state)
                .await
                .map_err(|code| vec![access::RevokeFailure::new(kind, serving, None, code)])
        })
    }
}
