//! Converge intent and signed app delivery may arrive in either order. The
//! Orbit Agent persists the intent independently of the app-install receipt.
#[cfg(target_os = "macos")]
pub(crate) mod signature;
mod user;
#[cfg(target_os = "macos")]
pub(in crate::macos) use user::run_as_user;
#[cfg(target_os = "macos")]
pub(crate) use user::user_main;

use std::{
    collections::HashMap,
    fs, io,
    net::Ipv4Addr,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::{Duration, SystemTime},
};

use orbit_proto::{
    RoleSettings,
    host_link::{self, Command, Identity, Report, StatusFrame},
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
        let identity = host_link::screen_order(node, &order.settings, order.host_identity)
            .map_err(io::Error::other)?;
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
    /// An off order arrived without a setup record. Wait for a console user
    /// before claiming cleanup, even across an Orbit Agent restart.
    #[serde(default)]
    recover_owner: bool,
}

#[derive(Clone)]
struct Active {
    uid: u32,
    identity: Identity,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub(super) struct Snapshot {
    opted_in: bool,
    #[serde(flatten)]
    report: Report,
}

impl Default for Snapshot {
    fn default() -> Self {
        Self {
            opted_in: false,
            report: Report {
                status: Status::NotRunning,
                enabled: false,
                permissions: None,
                viewer: None,
            },
        }
    }
}

#[derive(Default)]
pub(crate) struct Supervisor {
    path: PathBuf,
    node: String,
    setup: Mutex<()>,
    active: watch::Sender<Option<Active>>,
    digest: watch::Sender<Option<String>>,
    snapshot: watch::Sender<Option<Snapshot>>,
    #[cfg(target_os = "macos")]
    sync: Option<Arc<super::sync::MacSync>>,
    changed: Arc<Notify>,
    refusal_path: PathBuf,
    refusals_loaded: Mutex<bool>,
    refusals: watch::Sender<HashMap<Ipv4Addr, Instant>>,
}

impl Supervisor {
    pub(super) fn new(dir: &Path, node: &str, changed: Arc<Notify>) -> Self {
        Self {
            path: dir.join("host-remote-control.json"),
            refusal_path: dir.join("host-remote-control-refusals.json"),
            node: node.into(),
            changed,
            ..Self::default()
        }
    }

    pub(super) fn digest(&self) -> Option<String> {
        self.digest.borrow().clone()
    }

    #[cfg(target_os = "macos")]
    pub(super) fn with_sync(mut self, sync: Arc<super::sync::MacSync>) -> Self {
        self.sync = Some(sync);
        self
    }

    pub(super) fn status(&self) -> Option<Status> {
        self.snapshot.borrow().as_ref().map(|s| s.report.status)
    }

    pub(super) fn snapshot(&self) -> Snapshot {
        self.snapshot.borrow().clone().unwrap_or_default()
    }

    fn update(&self, edit: impl FnOnce(&mut Snapshot)) {
        let mut readiness_changed = false;
        let modified = self.snapshot.send_if_modified(|old| {
            let mut next = old.clone().unwrap_or_default();
            edit(&mut next);
            if old.as_ref() == Some(&next) {
                return false;
            }
            readiness_changed = old.as_ref().map(|s| s.report.status) != Some(next.report.status);
            *old = Some(next);
            true
        });
        if !modified {
            return;
        }
        if readiness_changed {
            self.changed.notify_one();
        }
        #[cfg(target_os = "macos")]
        if let Some(sync) = &self.sync {
            sync.notify_ui();
        }
    }

    pub(super) fn set_opted_in(&self, opted_in: bool) {
        self.update(|s| {
            if opted_in {
                s.opted_in = true;
            } else {
                *s = Snapshot::default();
            }
        });
    }

    pub(super) fn report(&self, frame: StatusFrame) {
        self.update(|s| {
            if !s.opted_in {
                return;
            }
            s.report = match frame {
                StatusFrame::Report(report) => report,
                StatusFrame::Legacy(status) => Report {
                    status,
                    enabled: status != Status::NotRunning,
                    permissions: None,
                    viewer: None,
                },
            };
        });
    }

    fn disconnected(&self) {
        self.update(|s| {
            s.report.status = Status::NotRunning;
            s.report.permissions = None;
            s.report.viewer = None;
        });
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
        // The Hub resends converge orders. One that repeats the saved intent changes nothing, so it must not
        // reinstall the LaunchAgents and end a live viewer's session. A new app version still reinstalls below.
        let order = order.filter(|desired| !saved.as_ref().is_ok_and(|s| s.desired == *desired));
        if order.is_some()
            || (saved.is_err()
                && (self.active.borrow().is_some() || self.digest.borrow().is_some()))
        {
            self.active.send_replace(None);
            self.digest.send_replace(None);
            if order.is_none() {
                self.set_opted_in(false);
            } else {
                self.disconnected();
            }
        }
        let mut saved = match saved {
            Ok(saved) => saved,
            Err(e) if e.kind() == io::ErrorKind::NotFound && order.is_none() => return Ok(()),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Saved {
                recover_owner: true,
                ..Saved::default()
            },
            Err(e) => return Err(e),
        };
        if let Some(desired) = order {
            if desired.identity.is_some() {
                saved.recover_owner = false;
            }
            saved.desired = desired;
            saved.installed = None;
            self.save(&saved)?;
        }
        self.set_opted_in(
            saved
                .desired
                .identity
                .as_ref()
                .is_some_and(|id| id.target.node == self.node),
        );
        let console = console.filter(|uid| *uid != 0);
        if saved.recover_owner {
            saved.owner = Some(console.ok_or_else(|| {
                io::Error::other("waiting for console user to recover Remote Control cleanup")
            })?);
            saved.recover_owner = false;
            self.save(&saved)?;
        }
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
                self.disconnected();
                return Err(io::Error::other("host identity belongs to another node"));
            }
            let (Some(uid), Some((bundle, version))) = (console, console.and_then(release)) else {
                self.active.send_replace(None);
                self.disconnected();
                return Ok(());
            };
            if saved.installed.as_ref() != Some(&version) {
                self.active.send_replace(None);
                self.disconnected();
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
                self.disconnected();
                self.sync_refusals(None)?;
                self.active.send_replace(Some(Active {
                    uid,
                    identity: identity.clone(),
                }));
            }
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

    pub(super) fn drop_peer(&self, peer: Ipv4Addr) -> io::Result<()> {
        self.sync_refusals(Some(peer))
    }

    /// The peers this Mac refuses, each until its deadline: for the device relay, which one drop covers too. An error means
    /// that earlier refusals cannot be read, so nobody may be admitted.
    pub(super) fn refusals(&self) -> io::Result<watch::Receiver<HashMap<Ipv4Addr, Instant>>> {
        self.sync_refusals(None)?;
        Ok(self.refusals.subscribe())
    }

    /// The first activation and any earlier orders share one restore. Serialize
    /// writes separately from setup so revocation never waits for launchctl.
    fn sync_refusals(&self, peer: Option<Ipv4Addr>) -> io::Result<()> {
        let mut loaded = self
            .refusals_loaded
            .lock()
            .map_err(|_| io::Error::other("interrupted Remote Control revocation"))?;
        let lifetime = Duration::from_secs(DROP_REFUSAL_SECS as u64);
        let now = Instant::now();
        let wall = SystemTime::now();
        if !*loaded {
            let saved: HashMap<Ipv4Addr, SystemTime> = match fs::read(&self.refusal_path) {
                Ok(bytes) => serde_json::from_slice(&bytes)?,
                Err(e) if e.kind() == io::ErrorKind::NotFound => HashMap::new(),
                Err(e) => return Err(e),
            };
            // Only the persisted deadlines need wall time. Use the monotonic
            // clock for enforcement and replay for the rest of this process.
            self.refusals.send_replace(
                saved
                    .into_iter()
                    .filter_map(|(ip, until)| {
                        let left = until.duration_since(wall).ok()?;
                        (!left.is_zero()).then_some((ip, now + left.min(lifetime)))
                    })
                    .collect(),
            );
            *loaded = true;
        }
        let Some(peer) = peer else { return Ok(()) };
        // End a live session immediately, even if persisting the order fails.
        self.refusals.send_modify(|peers| {
            peers.retain(|_, until| *until > now);
            peers.insert(peer, now + lifetime);
        });
        let saved: HashMap<_, _> = self
            .refusals
            .borrow()
            .iter()
            .map(|(&ip, &until)| (ip, wall + until.duration_since(now)))
            .collect();
        orbit_atomic_file::publish_file(&self.refusal_path, &serde_json::to_vec(&saved)?, 0o600)
    }

    async fn session(&self, mut stream: UnixStream, active: Active) -> io::Result<()> {
        let (mut reader, mut writer) = stream.split();
        let receive = async {
            loop {
                self.report(host_link::read(&mut reader).await?);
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
        let result = tokio::select! {
            result = receive => result,
            result = send => result,
        };
        self.disconnected();
        result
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
            self.disconnected();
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
