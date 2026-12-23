//! Host-only control plane. The viewer pump owns both transports and watches one admission.
use std::{
    collections::HashMap,
    io,
    net::{IpAddr, Ipv4Addr, SocketAddr},
    path::Path,
    sync::Arc,
    time::Duration,
};

use orbit_proto::{
    host_link::{self, Command, Identity, Node},
    remote_control,
    state::NodeRemoteControlStatus as Status,
};
use tokio::{
    io::AsyncReadExt,
    net::{TcpListener, UdpSocket, UnixStream},
    sync::watch,
    time::{self, Instant},
};

use crate::{
    auth::{Gate, Refusal},
    gateway::PeerFilter,
    protocol::ScreenTccStatus,
    server::{self, Service},
    watch::Snapshot,
};

const RETRY: Duration = Duration::from_millis(250);

#[derive(Debug, Default)]
struct State {
    active: Option<Identity>,
    generation: u64,
    listening: bool,
    reconnected_ms: Option<i64>,
    blocked: HashMap<Ipv4Addr, Instant>,
}

/// A link generation cannot admit again after a disconnect, even if the viewer
/// task misses the disconnected state between two watch notifications.
#[derive(Debug, Default)]
pub struct Access(watch::Sender<State>);

pub(crate) struct Admission {
    state: watch::Receiver<State>,
    generation: u64,
    pub peer: Ipv4Addr,
}

impl Admission {
    pub async fn revoked(mut self) {
        let _ = self
            .state
            .wait_for(|s| {
                s.generation != self.generation
                    || s.blocked
                        .get(&self.peer)
                        .is_some_and(|until| *until > Instant::now())
            })
            .await;
    }
}

impl Access {
    pub(crate) fn admit(
        &self,
        gate: &Gate,
        token: &str,
        identity: &Identity,
        source: IpAddr,
        now_ms: i64,
    ) -> Result<(String, Admission), Refusal> {
        let state = self.0.subscribe();
        let current = state.borrow();
        if current.active.as_ref() != Some(identity) {
            return Err(Refusal::NotConfigured);
        }
        let IpAddr::V4(peer) = source.to_canonical() else {
            return Err(Refusal::WrongPeer);
        };
        let claims = remote_control::verify_node(
            token,
            &identity.hub_key,
            &identity.target.node,
            now_ms.div_euclid(1000),
        )
        .map_err(Refusal::Token)?;
        if claims.wireguard_ip.parse() != Ok(peer)
            || claims.node.is_empty()
            || current
                .blocked
                .get(&peer)
                .is_some_and(|until| *until > Instant::now())
        {
            return Err(Refusal::WrongPeer);
        }
        if current
            .reconnected_ms
            .is_some_and(|at| claims.iat.saturating_mul(1000) <= at)
        {
            return Err(Refusal::BeforeStart);
        }
        gate.consume(claims.iat, claims.exp, &claims.jti, now_ms.div_euclid(1000))?;
        let generation = current.generation;
        drop(current);
        Ok((
            claims.node,
            Admission {
                state,
                generation,
                peer,
            },
        ))
    }

    fn disconnect(&self) {
        self.0.send_modify(|s| {
            s.active = None;
            s.generation += 1;
        });
    }

    async fn commands(
        &self,
        mut reader: tokio::net::unix::ReadHalf<'_>,
        node: &Node,
    ) -> io::Result<()> {
        loop {
            match host_link::read(&mut reader).await? {
                Command::Activate { identity } => {
                    if &identity.target != node || self.0.borrow().active.is_some() {
                        return Err(io::ErrorKind::InvalidData.into());
                    }
                    self.0.send_modify(|s| {
                        // An unused token may predate a grant change during
                        // Technician downtime. Require a fresh one after a gap.
                        if s.generation != 0 {
                            s.reconnected_ms = Some(server::now_ms());
                        }
                        s.active = Some(identity);
                    });
                }
                Command::DropPeer {
                    peer_ip,
                    remaining_ms,
                } => {
                    let now = Instant::now();
                    let duration = Duration::from_millis(remaining_ms).min(Duration::from_secs(
                        remote_control::DROP_REFUSAL_SECS as u64,
                    ));
                    self.0.send_modify(|s| {
                        s.blocked.retain(|_, until| *until > now);
                        s.blocked.insert(peer_ip, now + duration);
                    });
                }
            }
        }
    }

    async fn session(&self, mut stream: UnixStream, node: &Node, files: watch::Receiver<Snapshot>) {
        let (reader, mut writer) = stream.split();
        let reports = async {
            let mut state = self.0.subscribe();
            if state.wait_for(|s| s.active.is_some()).await.is_err() {
                return;
            }
            let mut files = files;
            let mut tick = time::interval(Duration::from_secs(3));
            let mut previous = None;
            loop {
                tokio::select! {
                    _ = tick.tick() => {}
                    changed = files.changed() => if changed.is_err() { return; },
                    _ = state.changed() => {}
                }
                let snapshot = files.borrow().clone();
                let status = if snapshot.enabled()
                    && snapshot.identity().is_some()
                    && state.borrow().listening
                    && state.borrow().active == snapshot.identity()
                {
                    probe(&snapshot.socket()).await
                } else {
                    Status::NotRunning
                };
                if previous != Some(status) {
                    if host_link::write(&mut writer, &status).await.is_err() {
                        return;
                    }
                    previous = Some(status);
                }
            }
        };
        tokio::select! {
            _ = self.commands(reader, node) => {}
            () = reports => {}
        }
        self.disconnect();
    }

    pub(crate) async fn follow<F: Future<Output = io::Result<UnixStream>>>(
        &self,
        node: &Node,
        files: watch::Receiver<Snapshot>,
        connect: impl Fn() -> F,
    ) {
        loop {
            if let Ok(stream) = connect().await {
                self.session(stream, node, files.clone()).await;
            }
            time::sleep(RETRY).await;
        }
    }
}

async fn connect_technician() -> io::Result<UnixStream> {
    let stream = UnixStream::connect(host_link::SOCKET).await?;
    if stream.peer_cred()?.uid() != 0 {
        return Err(io::ErrorKind::PermissionDenied.into());
    }
    Ok(stream)
}

async fn probe(socket: &Path) -> Status {
    use std::os::unix::fs::FileTypeExt;
    let read = async {
        if !socket.metadata()?.file_type().is_socket() {
            return Err(io::ErrorKind::NotFound.into());
        }
        let mut bytes = Vec::new();
        UnixStream::connect(socket.with_file_name("status.sock"))
            .await?
            .take(1024)
            .read_to_end(&mut bytes)
            .await?;
        serde_json::from_slice::<ScreenTccStatus>(&bytes).map_err(io::Error::other)
    };
    match time::timeout(Duration::from_secs(1), read).await {
        Ok(Ok(tcc)) if tcc.screen_capture && tcc.accessibility && tcc.post_events => Status::Ready,
        Ok(Ok(_)) => Status::NeedsPermissions,
        _ => Status::NotRunning,
    }
}

/// Hold neither socket until both transports can bind the exact same host address.
pub async fn serve(service: Arc<Service>) -> io::Result<()> {
    let mut files = service.snapshot.clone();
    let node = files
        .wait_for(|s| matches!(s.node, Some(Ok(_))))
        .await
        .map_err(io::Error::other)?
        .node
        .clone()
        .and_then(Result::ok)
        .ok_or(io::ErrorKind::InvalidData)?;
    let network = node.wireguard_network.parse().map_err(io::Error::other)?;
    let address = SocketAddr::from((node.wireguard_ip, remote_control::HOST_PORT));
    let access = service.host.as_ref().ok_or(io::ErrorKind::InvalidInput)?;
    let run = async {
        // The user owns node.json. Pin the bind to the identity the root
        // Technician received from Hub before opening either network socket.
        access
            .0
            .subscribe()
            .wait_for(|s| s.active.is_some())
            .await
            .map_err(io::Error::other)?;
        let (listener, socket) = bind(address, async |addr| {
            Ok((TcpListener::bind(addr).await?, UdpSocket::bind(addr).await?))
        })
        .await?;
        access.0.send_modify(|s| s.listening = true);
        server::serve_bound(
            listener,
            PeerFilter::Host(network),
            service.clone(),
            Some(socket),
        )
        .await
    };
    tokio::select! {
        result = run => result,
        () = access.follow(&node, files.clone(), connect_technician) => Ok(()),
    }
}

async fn bind<T>(
    address: SocketAddr,
    mut attempt: impl AsyncFnMut(SocketAddr) -> io::Result<T>,
) -> io::Result<T> {
    if address.ip().is_unspecified() {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    loop {
        match attempt(address).await {
            Err(e)
                if matches!(
                    e.kind(),
                    io::ErrorKind::AddrNotAvailable | io::ErrorKind::AddrInUse
                ) =>
            {
                time::sleep(RETRY).await
            }
            result => return result,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        config::{self, Paths},
        watch::Snapshot,
    };
    use tokio::{io::AsyncWriteExt, net::UnixListener};

    #[tokio::test(start_paused = true)]
    async fn host_bind_retries_only_the_wireguard_address() {
        let target = "10.44.0.9:3780".parse().unwrap();
        let mut attempts = 0;
        bind(target, async |addr| {
            assert_eq!(addr, target);
            attempts += 1;
            if attempts == 1 {
                Err(io::ErrorKind::AddrNotAvailable.into())
            } else {
                Ok(())
            }
        })
        .await
        .unwrap();
        assert_eq!(attempts, 2);
        assert!(
            bind("0.0.0.0:3780".parse().unwrap(), async |_| Ok(()))
                .await
                .is_err()
        );
        let filter = PeerFilter::Host("10.44.0.0/24".parse().unwrap());
        assert!(filter.allows("10.44.0.4".parse().unwrap()).await);
        for bad in ["10.44.1.5", "127.0.0.1", "10.44.0.255", "10.44.0.0", "::1"] {
            assert!(!filter.allows(bad.parse().unwrap()).await);
        }
    }

    #[test]
    fn host_unreadable_or_ambiguous_identity_never_grants_trust() {
        let home = tempfile::tempdir().unwrap();
        let paths = Paths::host(home.path());
        let node = paths.node.as_ref().unwrap();
        let dir = node.parent().unwrap();
        config::create_private_dir(dir).unwrap();
        let valid =
            br#"{"node":"mini","wireguard_ip":"10.44.0.9","wireguard_network":"10.44.0.0/24"}"#;
        for (path, data) in [
            (node, valid.as_slice()),
            (&paths.hub_key, "07".repeat(32).as_bytes()),
        ] {
            assert!(Snapshot::load(&paths).identity().is_none());
            std::fs::create_dir(path).unwrap();
            assert!(Snapshot::load(&paths).identity().is_none());
            std::fs::remove_dir(path).unwrap();
            std::fs::write(path, data).unwrap();
        }
        assert!(Snapshot::load(&paths).identity().is_some());
        for ip in ["0.0.0.0", "10.45.0.9", "10.44.0.0"] {
            std::fs::write(
                node,
                std::str::from_utf8(valid).unwrap().replace("10.44.0.9", ip),
            )
            .unwrap();
            assert!(Snapshot::load(&paths).identity().is_none());
        }
        std::fs::write(
            &paths.screen,
            br#"{"enabled":true,"socket_path":"/tmp/elsewhere"}"#,
        )
        .unwrap();
        assert_eq!(Snapshot::load(&paths).socket(), dir.join("screen.sock"));
        assert_eq!(paths.watched_dirs(), vec![dir]);
        assert!(!home.path().join(".conn").exists());
    }

    #[tokio::test]
    async fn host_readiness_requires_a_helper_and_every_permission() {
        let tmp = tempfile::tempdir().unwrap();
        let socket = tmp.path().join("screen.sock");
        assert_eq!(probe(&socket).await, Status::NotRunning);
        let _screen = UnixListener::bind(&socket).unwrap();
        let status = UnixListener::bind(tmp.path().join("status.sock")).unwrap();
        for mask in 0..8 {
            let tcc = ScreenTccStatus {
                screen_capture: mask & 1 != 0,
                accessibility: mask & 2 != 0,
                post_events: mask & 4 != 0,
            };
            let (actual, ()) = tokio::join!(probe(&socket), async {
                let (mut helper, _) = status.accept().await.unwrap();
                helper
                    .write_all(&serde_json::to_vec(&tcc).unwrap())
                    .await
                    .unwrap();
            });
            assert_eq!(
                actual,
                if mask == 7 {
                    Status::Ready
                } else {
                    Status::NeedsPermissions
                }
            );
        }
    }
}
