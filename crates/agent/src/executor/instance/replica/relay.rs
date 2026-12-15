//! A short-lived endpoint for exactly one Incus migration. Never bind or reconfigure
//! core.https_address. An established stream reaches only an upgraded migration websocket.
use super::{ActionError, invalid, lan_error};
use crate::executor::{firewall, roles::Settings};
use orbit_firewall::policy::LanPeerPort;
use std::{
    collections::{BTreeMap, BTreeSet},
    io,
    net::{Ipv4Addr, TcpListener},
    num::NonZeroU16,
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWriteExt},
    net::UnixStream,
    sync::oneshot,
};
use uuid::Uuid;

struct Session {
    operation: String,
    stop: oneshot::Sender<()>,
    thread: std::thread::JoinHandle<()>,
}

static ACTIVE: Mutex<BTreeMap<Uuid, Session>> = Mutex::new(BTreeMap::new());

pub(super) fn bind(ip: Ipv4Addr, first: u16, reserved: &[u16]) -> Result<TcpListener, ActionError> {
    if first < 1024 {
        return Err(lan_error());
    }
    (first..=first.saturating_add(15))
        .filter(|port| !reserved.contains(port))
        .find_map(|port| TcpListener::bind((ip, port)).ok())
        .ok_or_else(|| ActionError::coded("instance.replica_lan", "No free LAN migration port."))
}

fn grant(id: Uuid) -> String {
    format!("replica:{id}")
}

struct Permit(Option<Settings>, Uuid);
impl Drop for Permit {
    fn drop(&mut self) {
        if let Some(roles) = &self.0
            && firewall::remove_lan_peer(roles, &grant(self.1)).is_err()
        {
            tracing::warn!(generation=%self.1, "retry removing the replica LAN grant during cleanup");
        }
    }
}

/// A finish must match the specific part's operation. Terminal cleanup may stop either part.
pub(super) fn close(
    roles: &Settings,
    id: Uuid,
    operation: Option<&str>,
) -> Result<(), ActionError> {
    let mut active = ACTIVE
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if let Some(current) = active.get(&id)
        && operation.is_some_and(|op| current.operation != op)
    {
        return Err(invalid());
    }
    let session = active.remove(&id);
    drop(active);
    if let Some(session) = session {
        let _ = session.stop.send(());
        let _ = session.thread.join();
    }
    firewall::remove_lan_peer(roles, &grant(id))?;
    Ok(())
}

pub(super) fn open(
    listener: TcpListener,
    peer: Ipv4Addr,
    id: Uuid,
    operation: &str,
    secrets: &BTreeMap<String, String>,
    roles: Option<&Settings>,
) -> Result<(String, u16), ActionError> {
    let addr = listener.local_addr().map_err(|_| lan_error())?;
    listener.set_nonblocking(true).map_err(|_| lan_error())?;
    let cert =
        rcgen::generate_simple_self_signed(vec![addr.ip().to_string()]).map_err(|_| invalid())?;
    #[expect(deprecated, reason = "Use the same ring provider as the agent")]
    let provider = rustls::crypto::ring::default_provider();
    let tls = rustls::ServerConfig::builder_with_provider(Arc::new(provider))
        .with_safe_default_protocol_versions()
        .map_err(|_| invalid())?
        .with_no_client_auth()
        .with_single_cert(
            vec![cert.cert.der().clone()],
            rustls::pki_types::PrivatePkcs8KeyDer::from(cert.signing_key.serialize_der()).into(),
        )
        .map_err(|_| invalid())?;
    let urls: BTreeSet<_> = secrets
        .values()
        .map(|secret| format!("GET {operation}/websocket?secret={secret} HTTP/1.1"))
        .collect();
    if urls.is_empty() || urls.len() != secrets.len() {
        return Err(invalid());
    }
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|_| lan_error())?;
    let mut active = ACTIVE
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if active.contains_key(&id) {
        return Err(invalid());
    }
    if let Some(settings) = roles {
        firewall::set_lan_peer(
            settings,
            &grant(id),
            LanPeerPort {
                source: peer,
                port: NonZeroU16::new(addr.port()).ok_or_else(lan_error)?,
            },
        )?;
    }
    let permit = Permit(roles.cloned(), id);
    let (stop, cancelled) = oneshot::channel();
    let thread = std::thread::Builder::new()
        .name("replica-pull".into())
        .spawn(move || {
            runtime.block_on(async move {
                let session = serve(
                    listener,
                    peer,
                    tokio_rustls::TlsAcceptor::from(Arc::new(tls)),
                    urls,
                    permit,
                );
                tokio::select! {
                    _ = cancelled => {},
                    _ = tokio::time::timeout(Duration::from_secs(7200),session) => {},
                }
            });
            // The socket, scoped grant and streams have gone, even if the Gateway never returned.
            ACTIVE
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .remove(&id);
        })
        .map_err(|_| lan_error())?;
    active.insert(
        id,
        Session {
            operation: operation.into(),
            stop,
            thread,
        },
    );
    Ok((cert.cert.pem(), addr.port()))
}

async fn header(socket: &mut (impl AsyncRead + Unpin)) -> io::Result<String> {
    let mut bytes = Vec::new();
    while bytes.len() < 4096 {
        bytes.push(socket.read_u8().await?);
        if bytes.ends_with(b"\r\n\r\n") {
            return String::from_utf8(bytes).map_err(|_| io::ErrorKind::InvalidData.into());
        }
    }
    Err(io::ErrorKind::InvalidData.into())
}

async fn serve(
    listener: TcpListener,
    peer: Ipv4Addr,
    tls: tokio_rustls::TlsAcceptor,
    mut urls: BTreeSet<String>,
    permit: Permit,
) -> io::Result<()> {
    let listener = tokio::net::TcpListener::from_std(listener)?;
    let mut work = tokio::task::JoinSet::new();
    // Bound the admission window independently of the bulk transfer.
    tokio::time::timeout(Duration::from_secs(90), async {
        while !urls.is_empty() {
            let (tcp, from) = listener.accept().await?;
            if from.ip() != peer {
                continue;
            }
            let mut stream = tls.accept(tcp).await?;
            let text = header(&mut stream).await?;
            let request = text.lines().next().ok_or(io::ErrorKind::InvalidData)?;
            if !urls.remove(request) {
                return Err(io::ErrorKind::PermissionDenied.into());
            }
            let key = text
                .lines()
                .find_map(|line| line.strip_prefix("Sec-WebSocket-Key: "))
                .filter(|s| {
                    s.len() == 24
                        && s.bytes()
                            .all(|c| c.is_ascii_alphanumeric() || b"+/=".contains(&c))
                })
                .ok_or(io::ErrorKind::InvalidData)?;
            // Reconstruct the authorized request. Never pass through headers, paths or body bytes.
            let mut local = UnixStream::connect(orbit_incus::DEFAULT_SOCKET).await?;
            let upgrade = format!(
                "{request}\r\nHost: unix.socket\r\nConnection: Upgrade\r\nUpgrade: websocket\r\n\
                 Sec-WebSocket-Version: 13\r\nSec-WebSocket-Key: {key}\r\n\r\n"
            );
            local.write_all(upgrade.as_bytes()).await?;
            let reply = header(&mut local).await?;
            if !reply.starts_with("HTTP/1.1 101 ") {
                return Err(io::ErrorKind::PermissionDenied.into());
            }
            stream.write_all(reply.as_bytes()).await?;
            work.spawn(async move {
                let _ = tokio::io::copy_bidirectional(&mut stream, &mut local).await;
            });
        }
        Ok::<_, io::Error>(())
    })
    .await??;
    drop(listener);
    drop(permit);
    while work.join_next().await.is_some() {}
    Ok(())
}
