//! Narrow local interface between the unprivileged services door and the agent.
//! Each request opens a fresh socket so an agent replacement needs no reconnect protocol.

use std::{net::SocketAddr, path::PathBuf, sync::Arc, time::Duration};

use orbit_ai_forwarder::{
    Access, Admission, CredentialVerifier, InstanceCredential, Pending, Router, RouterKey,
};
use serde::{Deserialize, Serialize};
use tokio::{
    io::{AsyncReadExt as _, AsyncWriteExt as _},
    net::{UnixListener, UnixStream},
};

// The proxy cannot fetch or issue credentials, sign proofs, or send arbitrary
// NATS requests. Only these two operations cross the local socket.
#[derive(Serialize, Deserialize)]
enum Request {
    Verify(InstanceCredential),
    State,
}

/// What the services door may use now. It holds the node's router key, so it has no Debug output.
#[derive(Default, Serialize, Deserialize)]
struct State {
    models: bool,
    origin: Option<SocketAddr>,
    /// The router's URL and the node's key. The door sends the model requests itself.
    router: Option<(String, String)>,
}

/// [`State`] as the door reads it.
pub(crate) struct Upstreams {
    pub(crate) models: bool,
    pub(crate) origin: Option<SocketAddr>,
    pub(crate) router: Option<Router>,
}

#[derive(Clone)]
pub(crate) struct Agent(pub(crate) PathBuf);

impl Agent {
    pub(crate) async fn state(&self) -> Option<Upstreams> {
        let state: State = self.ask(Request::State).await?;
        Some(Upstreams {
            models: state.models,
            origin: state.origin,
            router: state.router.map(|(url, key)| Router {
                url,
                key: RouterKey::new(key),
            }),
        })
    }

    async fn ask<T: serde::de::DeserializeOwned>(&self, request: Request) -> Option<T> {
        let exchange = async {
            let mut socket = UnixStream::connect(&self.0).await.ok()?;
            socket
                .write_all(&serde_json::to_vec(&request).ok()?)
                .await
                .ok()?;
            socket.shutdown().await.ok()?;
            let mut bytes = Vec::new();
            socket.read_to_end(&mut bytes).await.ok()?;
            serde_json::from_slice(&bytes).ok()
        };
        tokio::time::timeout(Duration::from_secs(10), exchange)
            .await
            .ok()
            .flatten()
    }
}

impl CredentialVerifier for Agent {
    fn verify<'a>(&'a self, key: &'a InstanceCredential) -> Pending<'a, Admission> {
        Box::pin(async move {
            self.ask(Request::Verify(key.clone()))
                .await
                .unwrap_or(Admission::Unavailable)
        })
    }
}

pub(crate) struct Checks<C, F> {
    pub(crate) credentials: C,
    pub(crate) access: Arc<Access>,
    /// Whether this node forwards model requests.
    pub(crate) active: F,
}

impl<C, F, R> Checks<C, F>
where
    C: CredentialVerifier + 'static,
    F: Fn() -> R + Send + Sync + 'static,
    R: Future<Output = bool> + Send,
{
    async fn answer(&self, mut socket: UnixStream) -> anyhow::Result<()> {
        let mut bytes = Vec::new();
        (&mut socket)
            .take(64 * 1024)
            .read_to_end(&mut bytes)
            .await?;
        let answer = match serde_json::from_slice(&bytes)? {
            Request::Verify(key) => serde_json::to_vec(&self.credentials.verify(&key).await)?,
            Request::State => {
                let models = (self.active)().await && self.access.serves_models();
                let (origin, router) = self.access.upstreams();
                serde_json::to_vec(&State {
                    models,
                    origin,
                    router: router
                        .filter(|_| models)
                        .map(|router| (router.url, router.key.expose().to_owned())),
                })?
            }
        };
        socket.write_all(&answer).await?;
        Ok(())
    }

    pub(crate) async fn serve(self, listener: UnixListener) -> anyhow::Result<()> {
        let checks = Arc::new(self);
        let slots = Arc::new(tokio::sync::Semaphore::new(512));
        loop {
            let slot = slots.clone().acquire_owned().await?;
            let (socket, _) = listener.accept().await?;
            let checks = checks.clone();
            tokio::spawn(async move {
                let _slot = slot;
                let _ = tokio::time::timeout(Duration::from_secs(10), checks.answer(socket)).await;
            });
        }
    }
}
