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
// calls to the Hub. Only these two operations cross the local socket.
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

/// Lets no other user enter the agent's state folder `dir`, above the folder that holds the checks socket: whoever can
/// connect there can ask for the node's router key. The door itself enters before it drops its privileges.
#[cfg(any(test, target_os = "macos"))]
pub(crate) fn seal_state_folder(dir: &std::path::Path) -> anyhow::Result<()> {
    use std::os::unix::fs::{MetadataExt as _, PermissionsExt as _};
    let meta = dir.symlink_metadata()?;
    // SAFETY: `geteuid` returns this process's effective user id and cannot fail.
    let own = meta.uid() == unsafe { libc::geteuid() };
    anyhow::ensure!(meta.is_dir() && own, "unsafe agent state folder");
    if meta.mode() & 0o7777 != 0o700 {
        std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))?;
        let mode = dir.symlink_metadata()?.mode() & 0o7777;
        anyhow::ensure!(mode == 0o700, "agent state folder stays at mode {mode:o}");
    }
    Ok(())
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

#[cfg(test)]
mod tests {
    use std::os::unix::fs::{PermissionsExt as _, symlink};

    use super::seal_state_folder;

    #[test]
    fn no_other_user_can_enter_the_state_folder_above_the_checks_socket() {
        let dir = tempfile::tempdir().unwrap();
        let state = dir.path().join("agent");
        std::fs::create_dir(&state).unwrap();
        let mode = || state.metadata().unwrap().permissions().mode() & 0o7777;
        for open in [0o755, 0o750, 0o711, 0o2700, 0o1700, 0o500, 0o700] {
            std::fs::set_permissions(&state, std::fs::Permissions::from_mode(open)).unwrap();
            assert_eq!(mode(), open);
            seal_state_folder(&state).unwrap();
            assert_eq!(mode(), 0o700, "{open:o}");
        }
        // Neither a link nor another user's folder is the agent's own.
        let link = dir.path().join("link");
        symlink(&state, &link).unwrap();
        assert!(seal_state_folder(&link).is_err());
        assert!(seal_state_folder(std::path::Path::new("/proc/1")).is_err());
        assert!(seal_state_folder(&dir.path().join("missing")).is_err());
    }
}
