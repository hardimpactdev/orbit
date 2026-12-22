//! Narrow local interface between the unprivileged services door and the agent.
//! Each request opens a fresh socket so an agent replacement needs no reconnect protocol.

use std::{path::PathBuf, sync::Arc, time::Duration};

use orbit_ai_forwarder::{
    CredentialDecision, CredentialVerifier, InstanceCredential, Pending, Snapshot,
    TaskGuardDecision, TaskGuards,
};
use serde::{Deserialize, Serialize};
use tokio::{
    io::{AsyncReadExt as _, AsyncWriteExt as _},
    net::{UnixListener, UnixStream},
    sync::watch,
};

// The proxy cannot fetch or issue credentials, sign proofs, or send arbitrary
// NATS requests. Only these three operations cross the local socket.
#[derive(Serialize, Deserialize)]
enum Request {
    Verify(InstanceCredential),
    Guard {
        container: String,
        model: Option<String>,
    },
    State,
}

#[derive(Clone)]
pub(crate) struct Agent(pub(crate) PathBuf);

impl Agent {
    pub(crate) async fn state(&self) -> Option<(bool, Option<Snapshot>)> {
        self.ask(Request::State).await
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
    fn verify<'a>(&'a self, key: &'a InstanceCredential) -> Pending<'a, CredentialDecision> {
        Box::pin(async move {
            self.ask(Request::Verify(key.clone()))
                .await
                .unwrap_or(CredentialDecision::Unavailable)
        })
    }
}

impl TaskGuards for Agent {
    fn check<'a>(
        &'a self,
        container: &'a str,
        model: Option<&'a str>,
    ) -> Pending<'a, TaskGuardDecision> {
        Box::pin(async move {
            self.ask(Request::Guard {
                container: container.into(),
                model: model.map(str::to_owned),
            })
            .await
            .unwrap_or(TaskGuardDecision::Unavailable)
        })
    }
}

pub(crate) struct Checks<C, T, F> {
    pub(crate) credentials: C,
    pub(crate) tasks: T,
    pub(crate) guards: watch::Receiver<Option<Snapshot>>,
    pub(crate) active: F,
}

impl<C, T, F, R> Checks<C, T, F>
where
    C: CredentialVerifier + 'static,
    T: TaskGuards + 'static,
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
            Request::Guard { container, model } => {
                serde_json::to_vec(&self.tasks.check(&container, model.as_deref()).await)?
            }
            Request::State => {
                let active = (self.active)().await;
                serde_json::to_vec(&(active, self.guards.borrow().as_ref().filter(|_| active)))?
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
