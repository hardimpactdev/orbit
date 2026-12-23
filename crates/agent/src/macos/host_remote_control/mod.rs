//! Converge intent and signed app delivery may arrive in either order. The
//! Technician persists the intent independently of the app-install receipt.
#[cfg(target_os = "macos")]
mod signature;
mod user;
#[cfg(target_os = "macos")]
pub(crate) use user::user_main;

use std::{
    collections::HashMap,
    fs, io,
    net::Ipv4Addr,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::Duration,
};

use orbit_proto::{
    RoleSettings,
    host_link::{self, Command, Identity},
    remote_control::DROP_REFUSAL_SECS,
    state::NodeRemoteControlStatus as Status,
};
use serde::{Deserialize, Serialize};
use tokio::{
    net::UnixStream,
    sync::{Notify, watch},
    time::{self, Instant},
};
use user::Job;

#[derive(Clone, Debug, Default, PartialEq, Eq, Deserialize, Serialize)]
struct Desired {
    digest: String,
    identity: Option<Identity>,
}

#[derive(Deserialize)]
struct Converge {
    settings: RoleSettings,
    host_identity: Option<Identity>,
}

impl Desired {
    fn parse(node: &str, params: &serde_json::Value) -> io::Result<Self> {
        let order: Converge = serde_json::from_value(params.clone())?;
        let identity = match (order.settings.remote_control, order.host_identity) {
            (Some(true), Some(id))
                if id.target.node == node && !id.target.wireguard_ip.is_unspecified() =>
            {
                Some(id)
            }
            (Some(false), None) => None,
            _ => {
                return Err(io::Error::other(
                    "missing or inconsistent Remote Control identity",
                ));
            }
        };
        Ok(Self {
            digest: order.settings.digest(),
            identity,
        })
    }
}

#[derive(Clone, Default, Serialize, Deserialize)]
struct Saved {
    desired: Desired,
    /// Keep the previous owner through logout and partial cleanup.
    owner: Option<u32>,
    installed: Option<String>,
}

#[derive(Clone)]
struct Active {
    uid: u32,
    identity: Identity,
}

#[derive(Default)]
pub(crate) struct Supervisor {
    path: PathBuf,
    node: String,
    setup: Mutex<()>,
    active: watch::Sender<Option<Active>>,
    digest: watch::Sender<Option<String>>,
    status: watch::Sender<Option<Status>>,
    changed: Arc<Notify>,
    refusals: watch::Sender<HashMap<Ipv4Addr, Instant>>,
}

impl Supervisor {
    pub(super) fn new(dir: &Path, node: &str, changed: Arc<Notify>) -> Self {
        Self {
            path: dir.join("host-remote-control.json"),
            node: node.into(),
            changed,
            ..Self::default()
        }
    }

    pub(super) fn digest(&self) -> Option<String> {
        self.digest.borrow().clone()
    }
    pub(super) fn status(&self) -> Option<Status> {
        *self.status.borrow()
    }

    pub(super) fn report(&self, status: Option<Status>) {
        if self.status.send_if_modified(|old| {
            if *old == status {
                return false;
            }
            *old = status;
            true
        }) {
            self.changed.notify_one();
        }
    }

    fn save(&self, saved: &Saved) -> io::Result<()> {
        orbit_atomic_file::publish_file(&self.path, &serde_json::to_vec(saved)?, 0o600)
    }

    // Only the setup worker holds this mutex. Revocations and the link never wait on launchctl.
    fn apply(
        &self,
        order: Option<Desired>,
        console: Option<u32>,
        release: impl FnOnce(u32) -> Option<(PathBuf, String)>,
        mut execute: impl FnMut(u32, &Job) -> io::Result<()>,
    ) -> io::Result<()> {
        let _setup = self
            .setup
            .lock()
            .map_err(|_| io::Error::other("setup interrupted"))?;
        let saved = fs::read(&self.path)
            .and_then(|bytes| serde_json::from_slice::<Saved>(&bytes).map_err(io::Error::other));
        if order.is_some() || (saved.is_err() && self.active.borrow().is_some()) {
            self.active.send_replace(None);
            self.digest.send_replace(None);
            self.report(Some(Status::NotRunning));
        }
        let mut saved = match saved {
            Ok(saved) => saved,
            Err(e) if e.kind() == io::ErrorKind::NotFound && order.is_none() => return Ok(()),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Saved::default(),
            Err(e) => return Err(e),
        };
        if let Some(desired) = order {
            saved.desired = desired;
            saved.installed = None;
            self.save(&saved)?;
        }
        let console = console.filter(|uid| *uid != 0);
        if let Some(owner) = saved.owner
            && (saved.desired.identity.is_none() || console.is_some_and(|uid| uid != owner))
        {
            self.active.send_replace(None);
            execute(owner, &Job::Remove)?;
            saved.owner = None;
            saved.installed = None;
            self.save(&saved)?;
        }
        if let Some(identity) = &saved.desired.identity {
            if identity.target.node != self.node {
                self.active.send_replace(None);
                self.report(Some(Status::NotRunning));
                return Err(io::Error::other("host identity belongs to another node"));
            }
            let (Some(uid), Some((bundle, version))) = (console, console.and_then(release)) else {
                self.active.send_replace(None);
                self.report(Some(Status::NotRunning));
                return Ok(());
            };
            if saved.installed.as_ref() != Some(&version) {
                self.active.send_replace(None);
                self.report(Some(Status::NotRunning));
                saved.owner = Some(uid);
                self.save(&saved)?;
                execute(
                    uid,
                    &Job::Install {
                        identity: identity.clone(),
                        bundle,
                    },
                )?;
                saved.installed = Some(version);
                self.save(&saved)?;
            }
            if self.active.borrow().is_none() {
                self.report(Some(Status::NotRunning));
                self.active.send_replace(Some(Active {
                    uid,
                    identity: identity.clone(),
                }));
            }
        } else {
            self.report(Some(Status::NotRunning));
        }
        if self.digest.borrow().as_ref() != Some(&saved.desired.digest) {
            self.digest.send_replace(Some(saved.desired.digest));
            self.changed.notify_one();
        }
        Ok(())
    }

    #[cfg(target_os = "macos")]
    pub(super) fn reconcile(
        &self,
        env: &super::app_install::InstallEnv,
        params: Option<&serde_json::Value>,
    ) -> io::Result<()> {
        let order = params.map(|p| Desired::parse(&self.node, p)).transpose()?;
        self.apply(
            order,
            super::host::console_uid(),
            |uid| env.remote_control_release(uid),
            user::execute,
        )
    }

    pub(super) fn drop_peer(&self, peer: Ipv4Addr) {
        self.refusals.send_modify(|peers| {
            let now = Instant::now();
            peers.retain(|_, until| *until > now);
            peers.insert(peer, now + Duration::from_secs(DROP_REFUSAL_SECS as u64));
        });
    }

    async fn session(&self, mut stream: UnixStream, active: Active) -> io::Result<()> {
        let (mut reader, mut writer) = stream.split();
        let receive = async {
            loop {
                self.report(Some(host_link::read(&mut reader).await?));
            }
        };
        let send = async {
            let mut updates = self.refusals.subscribe();
            let mut activate = Some(active.identity);
            loop {
                // A snapshot survives a disconnected app and coalesced watch notifications.
                let blocked = updates.borrow_and_update().clone();
                for (peer_ip, until) in blocked {
                    let Some(remaining) = until.checked_duration_since(Instant::now()) else {
                        continue;
                    };
                    let remaining_ms = remaining.as_millis() as u64 + 1;
                    host_link::write(
                        &mut writer,
                        &Command::DropPeer {
                            peer_ip,
                            remaining_ms,
                        },
                    )
                    .await?;
                }
                if let Some(identity) = activate.take() {
                    host_link::write(&mut writer, &Command::Activate { identity }).await?;
                }
                updates.changed().await.map_err(io::Error::other)?;
            }
        };
        tokio::select! {
            result = receive => result,
            result = send => result,
        }
    }

    #[cfg(target_os = "macos")]
    pub(super) async fn serve(&self, env: &super::app_install::InstallEnv) {
        let mut changes = self.active.subscribe();
        loop {
            let Ok(active) = changes.wait_for(Option::is_some).await.map(|s| s.clone()) else {
                return;
            };
            let Some(active) = active else {
                continue;
            };
            tokio::select! {
                _ = changes.changed() => {}
                result = self.listen(active, env) => {
                    if let Err(err) = result { tracing::warn!(%err, "Remote Control socket unavailable"); }
                    time::sleep(Duration::from_millis(250)).await;
                }
            }
            self.report(Some(Status::NotRunning));
        }
    }

    #[cfg(target_os = "macos")]
    async fn listen(&self, active: Active, env: &super::app_install::InstallEnv) -> io::Result<()> {
        use std::os::unix::fs::PermissionsExt;
        // /var/run is root-owned. Only the authenticated console app receives Activate.
        if !super::host::is_root() {
            return Err(io::ErrorKind::PermissionDenied.into());
        }
        let path = Path::new(host_link::SOCKET);
        match fs::remove_file(path) {
            Ok(()) => {}
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => return Err(e),
        }
        let listener = tokio::net::UnixListener::bind(path)?;
        std::os::unix::fs::chown(path, Some(active.uid), None)?;
        fs::set_permissions(path, fs::Permissions::from_mode(0o600))?;
        let env = env.clone();
        let team = tokio::task::spawn_blocking(move || env.remote_control_team())
            .await?
            .ok_or_else(|| io::Error::other("no trusted Remote Control signing team"))?;
        loop {
            let (stream, _) = listener.accept().await?;
            let team = team.clone();
            let uid = active.uid;
            let accepted = tokio::task::spawn_blocking(move || {
                let peer = stream.peer_cred().ok().map(|cred| cred.uid());
                authorized(uid, super::host::console_uid(), peer, || {
                    signature::signed(&stream, &team)
                })
                .then_some(stream)
            })
            .await?;
            let Some(stream) = accepted else {
                continue;
            };
            let _ = self.session(stream, active.clone()).await;
            self.report(Some(Status::NotRunning));
        }
    }
}

fn authorized(
    uid: u32,
    console: Option<u32>,
    peer: Option<u32>,
    verify: impl FnOnce() -> bool,
) -> bool {
    uid != 0 && console == Some(uid) && peer == Some(uid) && verify()
}

#[cfg(test)]
mod tests;
