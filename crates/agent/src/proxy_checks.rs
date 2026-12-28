//! Narrow local interface between the unprivileged services door and the agent.
//! Each request opens a fresh socket so an agent replacement needs no reconnect protocol.

use std::{
    net::SocketAddr,
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};

use orbit_ai_forwarder::{
    Access, BridgeState, CredentialDecision, CredentialVerifier, InstanceCredential, Pending,
    Router, RouterKey, Upstream, Upstreams,
};
use serde::{Deserialize, Serialize};
use tokio::{
    io::{AsyncReadExt as _, AsyncWriteExt as _},
    net::{UnixListener, UnixStream},
};

// The proxy cannot fetch or issue credentials, sign proofs, or send arbitrary
// NATS requests. Only these operations cross the local socket.
//
// An update restarts the agent first and replaces the door only once the agent stayed healthy. A rollback has them the
// other way around. So the doors and agents of this release and of `60f6ad36` read each other's answers.
#[derive(Serialize, Deserialize)]
enum Request {
    Verify(InstanceCredential),
    /// Whether the node forwards models, and the Hub's origin.
    State,
    /// Where a model request that presents this credential goes.
    Upstream(InstanceCredential),
}

/// The Hub's origin on the socket.
#[derive(Serialize, Deserialize)]
struct HubOrigin {
    origin: Option<SocketAddr>,
}

/// [`Upstream`] on the socket. It carries the node's router key, so it has no Debug output. Only a request whose
/// credential the node admitted gets the key.
#[derive(Serialize, Deserialize)]
enum Answer {
    Direct { url: String, key: String },
    Unrouted,
    Refused(CredentialDecision),
}

impl From<Upstream> for Answer {
    fn from(upstream: Upstream) -> Self {
        match upstream {
            Upstream::Direct(router) => Self::Direct {
                url: router.url,
                key: router.key.expose().to_owned(),
            },
            Upstream::Unrouted => Self::Unrouted,
            Upstream::Refused(decision) => Self::Refused(decision),
            _ => Self::Refused(CredentialDecision::Unavailable),
        }
    }
}

impl From<Answer> for Upstream {
    fn from(answer: Answer) -> Self {
        match answer {
            Answer::Direct { url, key } => Self::Direct(Router {
                url,
                key: RouterKey::new(key),
            }),
            Answer::Unrouted => Self::Unrouted,
            Answer::Refused(decision) => Self::Refused(decision),
        }
    }
}

/// The Hub's address for the annotation and device routes: what the agent heard with its access state, else what the
/// internet policy in `policies` names, which is there before the agent heard anything.
pub(crate) async fn hub_origin(heard: Option<SocketAddr>, policies: &Path) -> Option<SocketAddr> {
    if heard.is_some() {
        return heard;
    }
    let policy = tokio::fs::read(policies.join("egress.json")).await.ok()?;
    orbit_proto::egress::Snapshot::decode(&policy).ok()?.origin
}

/// The agent's own answer for [`Checks::origin`].
pub(crate) fn origin(
    access: Arc<Access>,
    policies: PathBuf,
) -> impl Fn() -> Pending<'static, Option<SocketAddr>> + Send + Sync + 'static {
    move || {
        let (heard, policies) = (access.origin(), policies.clone());
        Box::pin(async move { hub_origin(heard, &policies).await })
    }
}

/// Lets no other user enter the agent's state folder `dir`, above the folder that holds the checks socket: whoever can
/// connect there with an Instance's credential gets the node's router key. The door itself enters before it drops its
/// privileges.
#[cfg(any(test, target_os = "macos"))]
pub(crate) fn seal_state_folder(dir: &Path) -> anyhow::Result<()> {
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
    /// What the services door may do now, with the node's `proof`. None when the agent does not answer.
    pub(crate) async fn bridge_state(&self, policies: &Path, proof: String) -> Option<BridgeState> {
        let (models, hub): (bool, Option<HubOrigin>) = self.ask(Request::State).await?;
        let heard = hub.and_then(|hub| hub.origin);
        Some(BridgeState {
            models,
            origin: hub_origin(heard, policies).await,
            proof,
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
    fn verify<'a>(&'a self, key: &'a InstanceCredential) -> Pending<'a, CredentialDecision> {
        Box::pin(async move {
            self.ask(Request::Verify(key.clone()))
                .await
                .unwrap_or(CredentialDecision::Unavailable)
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

pub(crate) struct Checks<C, U, O, F> {
    pub(crate) credentials: C,
    pub(crate) upstreams: U,
    /// The Hub's origin ([`origin`]).
    pub(crate) origin: O,
    pub(crate) active: F,
}

impl<C, U, O, H, F, R> Checks<C, U, O, F>
where
    C: CredentialVerifier + 'static,
    U: Upstreams + 'static,
    O: Fn() -> H + Send + Sync + 'static,
    H: Future<Output = Option<SocketAddr>> + Send,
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
            Request::Upstream(key) => {
                serde_json::to_vec(&Answer::from(self.upstreams.upstream(&key).await))?
            }
            Request::State => {
                let active = (self.active)().await;
                let hub = HubOrigin {
                    origin: (self.origin)().await,
                };
                serde_json::to_vec(&(active, hub))?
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
    fn direct() -> Upstream {
        Upstream::Direct(Router {
            url: "https://router.test".into(),
            key: RouterKey::new("orbit-node-synthetic".into()),
        })
    }

    #[tokio::test]
    async fn the_door_learns_where_a_model_request_goes_and_never_guesses() {
        let dir = tempfile::tempdir().unwrap();
        let key = InstanceCredential::new("instance-7.synthetic".into());
        let revoked = || Upstream::Refused(CredentialDecision::Revoked);
        let answers: [fn() -> Upstream; 3] = [|| Upstream::Unrouted, direct, revoked];
        for (n, answer) in answers.into_iter().enumerate() {
            let path = dir.path().join(format!("{n}.sock"));
            let checks = Checks {
                credentials: Node(answer),
                upstreams: Node(answer),
                origin: || std::future::ready(None),
                active: || std::future::ready(true),
            };
            let serving = tokio::spawn(checks.serve(UnixListener::bind(&path).unwrap()));
            assert_eq!(Agent(path).upstream(&key).await, answer());
            serving.abort();
        }

        // No agent, and one that closes the socket without a word.
        let unknown = Upstream::Refused(CredentialDecision::Unavailable);
        let gone = Agent(dir.path().join("gone.sock"));
        assert_eq!(gone.upstream(&key).await, unknown);
        let path = dir.path().join("silent.sock");
        let silent = UnixListener::bind(&path).unwrap();
        tokio::spawn(async move {
            let (mut socket, _) = silent.accept().await.unwrap();
            socket.read_to_end(&mut Vec::new()).await.unwrap();
        });
        assert_eq!(Agent(path).upstream(&key).await, unknown);
    }

    #[tokio::test]
    async fn the_door_takes_the_hubs_address_from_the_agent_and_else_from_the_internet_policy() {
        let (heard, published) = ("10.44.0.1:8080", "10.44.0.2:8080");
        for (heard, policy, expected) in [
            (Some(heard), Some(published), Some(heard)),
            (None, Some(published), Some(published)),
            (Some(heard), None, Some(heard)),
            (None, None, None),
        ] {
            let dir = tempfile::tempdir().unwrap();
            if let Some(origin) = policy {
                let policy = serde_json::json!({"revision":1,"origin":origin,"instances":{}});
                std::fs::write(dir.path().join("egress.json"), policy.to_string()).unwrap();
            }
            let heard = heard.map(|origin| origin.parse().unwrap());
            let checks = Checks {
                credentials: Node(direct),
                upstreams: Node(direct),
                origin: move || std::future::ready(heard),
                active: || std::future::ready(false),
            };
            let path = dir.path().join("checks.sock");
            let serving = tokio::spawn(checks.serve(UnixListener::bind(&path).unwrap()));
            let state = Agent(path)
                .bridge_state(dir.path(), "proof".into())
                .await
                .unwrap();
            assert_eq!(state.origin, expected.map(|origin| origin.parse().unwrap()));
            assert!(!state.models);
            assert_eq!(state.proof, "proof");
            serving.abort();
        }
    }

    /// During an update and its rollback, a door and an agent of this release and of `60f6ad36` meet on the socket, in
    /// either order.
    #[tokio::test]
    async fn doors_and_agents_of_this_release_and_the_previous_one_read_each_other() {
        let key = InstanceCredential::new("instance-7.synthetic".into());
        let origin = Some("10.44.0.1:8080".parse().unwrap());
        let dir = tempfile::tempdir().unwrap();
        let refused = [
            || Upstream::Refused(CredentialDecision::Revoked),
            || {
                Upstream::Refused(CredentialDecision::Unissued {
                    instance_id: 7,
                    guarded: false,
                })
            },
        ];
        let answers: [fn() -> Upstream; 4] =
            [direct, || Upstream::Unrouted, refused[0], refused[1]];
        for (n, answer) in answers.into_iter().enumerate() {
            let path = dir.path().join(format!("{n}.sock"));
            let checks = Checks {
                credentials: Node(answer),
                upstreams: Node(answer),
                origin: move || std::future::ready(origin),
                active: || std::future::ready(true),
            };
            let serving = tokio::spawn(checks.serve(UnixListener::bind(&path).unwrap()));
            assert_eq!(
                testing::ask(&path, serde_json::json!("State")).await,
                serde_json::json!([true, {"origin": "10.44.0.1:8080"}])
            );
            let door = testing::PreviousDoor(path);
            assert_eq!(door.state().await, (true, origin));
            assert_eq!(door.upstream(&key).await, answer());
            assert_eq!(door.verify(&key).await, CredentialDecision::Unknown);
            serving.abort();
        }
        // Neither release asks for a guard, so the agent knows no such request.
        let guard = serde_json::json!({"Guard": {}});
        assert!(serde_json::from_value::<Request>(guard).is_err());

        // This door beside the previous agent, before and after its Hub named an origin.
        let policy = r#"{"revision":1,"origin":"10.44.0.2:8080","instances":{}}"#;
        std::fs::write(dir.path().join("egress.json"), policy).unwrap();
        for (name, heard, expected) in [
            ("before", None, Some("10.44.0.2:8080".parse().unwrap())),
            ("after", origin, origin),
        ] {
            let path = dir.path().join(name);
            testing::previous_agent(
                UnixListener::bind(&path).unwrap(),
                "https://router.test",
                "orbit-node-synthetic",
                heard,
            );
            let agent = Agent(path);
            let state = agent.bridge_state(dir.path(), "proof".into()).await;
            let state = state.unwrap();
            assert!(state.models);
            assert_eq!(state.origin, expected, "{name}");
            assert_eq!(agent.upstream(&key).await, direct());
            let verified = CredentialDecision::Verified {
                instance_id: 7,
                guarded: false,
            };
            assert_eq!(agent.verify(&key).await, verified);
        }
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
        assert!(seal_state_folder(Path::new("/proc/1")).is_err());
        assert!(seal_state_folder(&dir.path().join("missing")).is_err());
    }
}

/// What the door tests of both platforms share: the documents a Hub at `60f6ad36` sent, the doors and agents of that
/// release, and the servers behind a door.
#[cfg(test)]
pub(crate) mod testing {
    use orbit_ai_forwarder::{AccessState, AccessUpdate, Forwarder};
    use tokio::net::{TcpListener, TcpStream};

    use super::*;

    /// The state for Instance 7, with the test's own addresses.
    pub(crate) fn previous_state(router: SocketAddr, origin: Option<SocketAddr>) -> AccessState {
        let mut state: AccessState = serde_json::from_str(include_str!(
            "../../ai-forwarder/testdata/60f6ad36/access-state.json"
        ))
        .unwrap();
        state.router.as_mut().unwrap().url = format!("http://{router}/router");
        state.origin = origin;
        state
    }

    /// Replaces credential `A` of [`previous_state`] with `B`.
    pub(crate) fn previous_issued() -> AccessUpdate {
        serde_json::from_str(include_str!(
            "../../ai-forwarder/testdata/60f6ad36/access-issued.json"
        ))
        .unwrap()
    }

    pub(crate) fn open(sealed: &str) -> Option<String> {
        sealed.strip_prefix("sealed:").map(str::to_owned)
    }

    /// Instance 7's credential `letter`.
    pub(crate) fn key(letter: char) -> String {
        format!("instance-7.{}", letter.to_string().repeat(43))
    }

    /// What the agent behind `path` answers a door's `request`, as it is on the socket.
    pub(crate) async fn ask(path: &Path, request: serde_json::Value) -> serde_json::Value {
        let mut socket = UnixStream::connect(path).await.unwrap();
        let request = request.to_string();
        socket.write_all(request.as_bytes()).await.unwrap();
        socket.shutdown().await.unwrap();
        let mut answer = Vec::new();
        socket.read_to_end(&mut answer).await.unwrap();
        serde_json::from_slice(&answer).unwrap()
    }

    /// Ends Instance 7's credential, right after [`previous_issued`].
    pub(crate) fn revoked() -> AccessUpdate {
        let mut update = previous_issued();
        update.version.revision += 1;
        update.change = orbit_ai_forwarder::AccessChange::Revoked { instance_id: 7 };
        update
    }

    /// What a door at `60f6ad36` reads from the checks socket at this path, by the rules it reads it with.
    #[derive(Clone)]
    pub(crate) struct PreviousDoor(pub(crate) PathBuf);

    #[derive(Deserialize)]
    struct PreviousOrigin {
        origin: Option<SocketAddr>,
    }

    #[derive(Deserialize)]
    enum PreviousAnswer {
        Direct {
            url: String,
            key: String,
            #[serde(default)]
            guarded: bool,
        },
        Unrouted,
        Refused(PreviousDecision),
    }

    /// It has no default for `guarded`.
    #[derive(Deserialize)]
    #[serde(tag = "decision", rename_all = "snake_case")]
    enum PreviousDecision {
        Verified { instance_id: i64, guarded: bool },
        Unissued { instance_id: i64, guarded: bool },
        Revoked,
        Unknown,
        InstanceDenied,
        Unavailable,
    }

    impl From<PreviousDecision> for CredentialDecision {
        fn from(decision: PreviousDecision) -> Self {
            match decision {
                PreviousDecision::Verified {
                    instance_id,
                    guarded,
                } => Self::Verified {
                    instance_id,
                    guarded,
                },
                PreviousDecision::Unissued {
                    instance_id,
                    guarded,
                } => Self::Unissued {
                    instance_id,
                    guarded,
                },
                PreviousDecision::Revoked => Self::Revoked,
                PreviousDecision::Unknown => Self::Unknown,
                PreviousDecision::InstanceDenied => Self::InstanceDenied,
                PreviousDecision::Unavailable => Self::Unavailable,
            }
        }
    }

    impl PreviousDoor {
        async fn read<T: serde::de::DeserializeOwned>(&self, request: serde_json::Value) -> T {
            serde_json::from_value(ask(&self.0, request).await).unwrap()
        }

        /// Whether the node forwards models, and the Hub's origin.
        pub(crate) async fn state(&self) -> (bool, Option<SocketAddr>) {
            let state: (bool, Option<PreviousOrigin>) = self.read(serde_json::json!("State")).await;
            (state.0, state.1.unwrap().origin)
        }

        /// The whole door, with the node's `proof`.
        pub(crate) fn open(self, policies: PathBuf, proof: &'static str) -> Forwarder {
            Forwarder::new(self.clone(), self.clone(), move || {
                let (door, policies) = (self.clone(), policies.clone());
                Box::pin(async move {
                    let (models, heard) = door.state().await;
                    Some(BridgeState {
                        models,
                        origin: hub_origin(heard, &policies).await,
                        proof: proof.into(),
                    })
                })
            })
            .unwrap()
        }
    }

    impl CredentialVerifier for PreviousDoor {
        fn verify<'a>(&'a self, key: &'a InstanceCredential) -> Pending<'a, CredentialDecision> {
            Box::pin(async move {
                let request = serde_json::json!({ "Verify": key });
                self.read::<PreviousDecision>(request).await.into()
            })
        }
    }

    impl Upstreams for PreviousDoor {
        fn upstream<'a>(&'a self, key: &'a InstanceCredential) -> Pending<'a, Upstream> {
            Box::pin(async move {
                match self.read(serde_json::json!({ "Upstream": key })).await {
                    PreviousAnswer::Direct { url, key, guarded } => {
                        assert!(!guarded);
                        Upstream::Direct(Router {
                            url,
                            key: RouterKey::new(key),
                        })
                    }
                    PreviousAnswer::Unrouted => Upstream::Unrouted,
                    PreviousAnswer::Refused(decision) => Upstream::Refused(decision.into()),
                }
            })
        }
    }

    /// The checks socket as an agent at `60f6ad36` answers it for Instance 7. This door asks it nothing else.
    pub(crate) fn previous_agent(
        listener: UnixListener,
        router: &str,
        key: &str,
        origin: Option<SocketAddr>,
    ) -> tokio::task::JoinHandle<()> {
        let state = serde_json::json!([true, {
            "origin": origin,
            "guards": {"revision": 0, "models": {}},
        }]);
        let direct = serde_json::json!({"Direct": {"url": router, "key": key, "guarded": false}});
        tokio::spawn(async move {
            loop {
                let (mut socket, _) = listener.accept().await.unwrap();
                let mut request = String::new();
                socket.read_to_string(&mut request).await.unwrap();
                let answer = match request.split('"').nth(1).unwrap() {
                    "State" => state.clone(),
                    "Upstream" => direct.clone(),
                    "Verify" => serde_json::json!({
                        "decision": "verified", "instance_id": 7, "guarded": false,
                    }),
                    other => panic!("{other}"),
                };
                socket
                    .write_all(answer.to_string().as_bytes())
                    .await
                    .unwrap();
            }
        })
    }

    /// A server that answers with a model list or an empty device list, and hands over what it received.
    pub(crate) struct Site {
        pub(crate) address: SocketAddr,
        received: tokio::sync::Mutex<tokio::sync::mpsc::UnboundedReceiver<String>>,
    }

    impl Site {
        pub(crate) async fn start() -> Self {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let address = listener.local_addr().unwrap();
            let (tx, received) = tokio::sync::mpsc::unbounded_channel();
            tokio::spawn(async move {
                loop {
                    let (mut socket, _) = listener.accept().await.unwrap();
                    let mut request = Vec::new();
                    while !request.ends_with(b"\r\n\r\n") {
                        request.push(socket.read_u8().await.unwrap());
                    }
                    let body = if request.starts_with(b"GET /router/v1/models ") {
                        r#"{"data":[{"id":"any-model"}]}"#
                    } else {
                        r#"{"data":{"nodes":[]}}"#
                    };
                    tx.send(String::from_utf8(request).unwrap()).unwrap();
                    let reply = format!(
                        "HTTP/1.1 200 OK\r\nConnection: close\r\nContent-Length: {}\r\n\r\n{body}",
                        body.len()
                    );
                    socket.write_all(reply.as_bytes()).await.unwrap();
                }
            });
            Self {
                address,
                received: tokio::sync::Mutex::new(received),
            }
        }

        /// The one request this server got.
        async fn request(&self) -> String {
            let mut received = self.received.lock().await;
            let request = received.try_recv().expect("the request came here");
            assert!(received.try_recv().is_err());
            request
        }
    }

    async fn get(door: SocketAddr, path: &str, letter: char, status: u16) -> String {
        let key = key(letter);
        let mut guest = TcpStream::connect(door).await.unwrap();
        let request = format!(
            "GET {path} HTTP/1.1\r\nHost: bridge\r\nAuthorization: Bearer {key}\r\nConnection: close\r\n\r\n"
        );
        guest.write_all(request.as_bytes()).await.unwrap();
        let mut answer = String::new();
        tokio::time::timeout(Duration::from_secs(5), guest.read_to_string(&mut answer))
            .await
            .expect("answer")
            .unwrap();
        let expected = format!("HTTP/1.1 {status} ");
        assert!(answer.starts_with(&expected), "{path}: {answer}");
        answer
    }

    /// The door refuses a model request with a credential that ended.
    pub(crate) async fn revoked_model(door: SocketAddr, letter: char) {
        let answer = get(door, "/v1/models", letter, 401).await;
        assert!(answer.contains("model_key_revoked"), "{answer}");
    }

    /// A model request reaches `router` with the node's key.
    pub(crate) async fn model(door: SocketAddr, letter: char, router: &Site) {
        get(door, "/v1/models", letter, 200).await;
        let request = router.request().await;
        assert!(request.starts_with("GET /router/v1/models "), "{request}");
        assert!(request.contains("Bearer node-secret\r\n"), "{request}");
        assert!(!request.contains(&key(letter)));
    }

    /// An annotation request reaches `hub` with the node's `proof`, for Instance 7.
    pub(crate) async fn annotation(door: SocketAddr, letter: char, hub: &Site, proof: &str) {
        vouched(door, "/api/v1/annotations", letter, hub, proof).await;
    }

    /// As [`annotation`], for the devices. Only the Linux door serves them.
    #[cfg(target_os = "linux")]
    pub(crate) async fn devices(door: SocketAddr, letter: char, hub: &Site, proof: &str) {
        vouched(door, "/api/v1/devices/nodes", letter, hub, proof).await;
    }

    async fn vouched(door: SocketAddr, path: &str, letter: char, hub: &Site, proof: &str) {
        get(door, path, letter, 200).await;
        let request = hub.request().await;
        assert!(request.starts_with(&format!("GET {path} ")), "{request}");
        assert!(request.contains("x-orbit-instance: 7\r\n"), "{request}");
        assert!(request.contains(&format!("x-orbit-model-forwarder: {proof}\r\n")));
        assert!(!request.contains(&key(letter)));
    }
}
