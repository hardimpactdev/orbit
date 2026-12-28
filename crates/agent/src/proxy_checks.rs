//! Narrow local interface between the unprivileged services door and the agent.
//! Each request opens a fresh socket so an agent replacement needs no reconnect protocol.

use std::{path::PathBuf, sync::Arc, time::Duration};

use orbit_ai_forwarder::{
    CredentialDecision, CredentialVerifier, InstanceCredential, Pending, Router, RouterKey,
    Snapshot, TaskGuardDecision, TaskGuards, Upstream, Upstreams,
};
use serde::{Deserialize, Serialize};
use tokio::{
    io::{AsyncReadExt as _, AsyncWriteExt as _},
    net::{UnixListener, UnixStream},
    sync::watch,
};

// The proxy cannot fetch or issue credentials, sign proofs, or send arbitrary
// NATS requests. Only these four operations cross the local socket. A door from
// before `Upstream` never asks it, and keeps using the Hub's relay.
#[derive(Serialize, Deserialize)]
enum Request {
    Verify(InstanceCredential),
    Guard {
        container: String,
        model: Option<String>,
    },
    State,
    /// Where a model request that presents this credential goes.
    Upstream(InstanceCredential),
}

/// [`Upstream`] on the socket. It carries the node's router key, so it has no Debug output. Only a request whose
/// credential the node admitted gets the key.
#[derive(Serialize, Deserialize)]
enum Answer {
    Relay,
    Direct {
        url: String,
        key: String,
        guarded: bool,
    },
    Refused(CredentialDecision),
}

impl From<Upstream> for Answer {
    fn from(upstream: Upstream) -> Self {
        match upstream {
            Upstream::Relay => Self::Relay,
            Upstream::Direct { router, guarded } => Self::Direct {
                url: router.url,
                key: router.key.expose().to_owned(),
                guarded,
            },
            Upstream::Refused(decision) => Self::Refused(decision),
            _ => Self::Refused(CredentialDecision::Unavailable),
        }
    }
}

impl From<Answer> for Upstream {
    fn from(answer: Answer) -> Self {
        match answer {
            Answer::Relay => Self::Relay,
            Answer::Direct { url, key, guarded } => Self::Direct {
                router: Router {
                    url,
                    key: RouterKey::new(key),
                },
                guarded,
            },
            Answer::Refused(decision) => Self::Refused(decision),
        }
    }
}

/// Lets no other user enter the agent's state folder `dir`, above the folder that holds the checks socket: whoever can
/// connect there with an Instance's credential gets the node's router key. The door itself enters before it drops its
/// privileges.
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

impl Upstreams for Agent {
    /// An agent that does not answer has said nothing about the credential, so the request ends here.
    fn upstream<'a>(&'a self, key: &'a InstanceCredential) -> Pending<'a, Upstream> {
        Box::pin(async move {
            self.ask::<Answer>(Request::Upstream(key.clone()))
                .await
                .map_or(
                    Upstream::Refused(CredentialDecision::Unavailable),
                    Into::into,
                )
        })
    }
}

pub(crate) struct Checks<C, T, U, F> {
    pub(crate) credentials: C,
    pub(crate) tasks: T,
    pub(crate) upstreams: U,
    pub(crate) guards: watch::Receiver<Option<Snapshot>>,
    pub(crate) active: F,
}

impl<C, T, U, F, R> Checks<C, T, U, F>
where
    C: CredentialVerifier + 'static,
    T: TaskGuards + 'static,
    U: Upstreams + 'static,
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
            Request::Upstream(key) => {
                serde_json::to_vec(&Answer::from(self.upstreams.upstream(&key).await))?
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

#[cfg(test)]
mod tests {
    use std::os::unix::fs::{PermissionsExt as _, symlink};

    use super::*;

    /// The agent behind the socket: it admits Instance 7 for the router, and knows nothing else.
    struct Node(fn() -> Upstream);
    impl Upstreams for Node {
        fn upstream<'a>(&'a self, key: &'a InstanceCredential) -> Pending<'a, Upstream> {
            assert_eq!(key.expose(), "instance-7.synthetic");
            Box::pin(std::future::ready((self.0)()))
        }
    }
    impl CredentialVerifier for Node {
        fn verify<'a>(&'a self, _: &'a InstanceCredential) -> Pending<'a, CredentialDecision> {
            Box::pin(std::future::ready(CredentialDecision::Unknown))
        }
    }
    impl TaskGuards for Node {
        fn check<'a>(&'a self, _: &'a str, _: Option<&'a str>) -> Pending<'a, TaskGuardDecision> {
            Box::pin(std::future::ready(TaskGuardDecision::Allow))
        }
    }

    fn direct() -> Upstream {
        Upstream::Direct {
            router: Router {
                url: "https://router.test".into(),
                key: RouterKey::new("orbit-node-synthetic".into()),
            },
            guarded: true,
        }
    }

    #[tokio::test]
    async fn the_door_learns_where_a_model_request_goes_and_never_guesses() {
        let dir = tempfile::tempdir().unwrap();
        let key = InstanceCredential::new("instance-7.synthetic".into());
        let revoked = || Upstream::Refused(CredentialDecision::Revoked);
        let answers: [fn() -> Upstream; 3] = [|| Upstream::Relay, direct, revoked];
        for (n, answer) in answers.into_iter().enumerate() {
            let path = dir.path().join(format!("{n}.sock"));
            let checks = Checks {
                credentials: Node(answer),
                tasks: Node(answer),
                upstreams: Node(answer),
                guards: watch::channel(None).1,
                active: || std::future::ready(true),
            };
            let serving = tokio::spawn(checks.serve(UnixListener::bind(&path).unwrap()));
            assert_eq!(Agent(path.clone()).upstream(&key).await, answer());
            // A door from before this question still gets its own answers.
            assert_eq!(Agent(path).state().await.map(|(on, _)| on), Some(true));
            serving.abort();
        }

        // No agent, and one from before this question, which closes the socket without a word.
        let unknown = Upstream::Refused(CredentialDecision::Unavailable);
        let gone = Agent(dir.path().join("gone.sock"));
        assert_eq!(gone.upstream(&key).await, unknown);
        let path = dir.path().join("earlier.sock");
        let earlier = UnixListener::bind(&path).unwrap();
        tokio::spawn(async move {
            let (mut socket, _) = earlier.accept().await.unwrap();
            socket.read_to_end(&mut Vec::new()).await.unwrap();
        });
        assert_eq!(Agent(path).upstream(&key).await, unknown);
    }

    #[test]
    fn no_other_user_can_enter_the_state_folder_above_the_checks_socket() {
        let dir = tempfile::tempdir().unwrap();
        let state = dir.path().join("agent");
        std::fs::create_dir(&state).unwrap();
        let mode = || state.metadata().unwrap().permissions().mode() & 0o7777;
        for open in [0o755, 0o750, 0o711, 0o2700, 0o1700, 0o500, 0o700] {
            std::fs::set_permissions(&state, std::fs::Permissions::from_mode(open)).unwrap();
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
