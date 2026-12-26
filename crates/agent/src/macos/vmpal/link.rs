//! The host end of each clone's state link ([`orbit_proto::vm_link`]).
//!
//! `instance.create` opens a Unix socket for the Instance before the clone is configured, and `Configure` forwards the
//! guest's vsock port 5780 into it (`--vsock-forward 5780:<socket>:to-mac`). VMPal runs as the `primary_user` and
//! connects there when Remote Control in the guest opens the link, so the socket belongs to that user, mode `0600`, in a
//! folder only root writes. A restarted agent listens again for every clone VMPal still lists ([`Links::recover`]), and a
//! destroy closes the listener, its links and the socket ([`Links::close`]).
//!
//! Each accepted link must first say `hello` for the socket's own Instance; anything else closes it. While a link is
//! open the Instance's observation says the VM runs, with the address and Remote Control readiness of its latest
//! `status`; when it closes, or misses [`LIVENESS_TIMEOUT`], the VM is stopped. Every change is published at once
//! through the node state's `changed` notice. A newer link of the same Instance replaces the older one, and each link
//! carries its own generation, so an older link that closes later never overwrites the newer link's observation.

use std::collections::{BTreeMap, HashMap};
use std::io;
use std::net::Ipv4Addr;
use std::os::unix::fs::{PermissionsExt, chown};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard};

use futures::StreamExt;
use orbit_proto::vm_link::{
    self, LIVENESS_TIMEOUT, MAX_FRAME_LEN, Message, PING_INTERVAL, RemoteControlStatus, VERSION,
    VmObservation,
};
use tokio::io::{AsyncRead, AsyncWrite, AsyncWriteExt};
use tokio::net::UnixListener;
use tokio::sync::{Notify, watch};
use tokio::task::{AbortHandle, JoinSet};
use tokio::time::Instant;
use tokio_util::codec::{FramedRead, LengthDelimitedCodec};
use tokio_util::sync::CancellationToken;

/// Where the root daemon keeps the link sockets: root's own folder beside its IPC socket, which every user may enter.
#[cfg(target_os = "macos")]
const ROOT_DIR: &str = "/var/run/orbit-vm-link";

/// The folder the link sockets live in: [`ROOT_DIR`] under the root daemon, the agent's state folder in a developer's
/// own run.
#[cfg(target_os = "macos")]
pub(crate) fn dir(state_dir: &Path, root: bool) -> PathBuf {
    if root {
        PathBuf::from(ROOT_DIR)
    } else {
        state_dir.join("vm-link")
    }
}

/// The links of this Mac's clones and what they last said.
pub(crate) struct Links {
    dir: PathBuf,
    runtime: tokio::runtime::Handle,
    shared: Arc<Shared>,
}

struct Shared {
    state: Mutex<State>,
    changed: Arc<Notify>,
}

#[derive(Default)]
struct State {
    observations: BTreeMap<u64, VmObservation>,
    /// The open link that owns each Instance's observation: its generation and what closes it.
    current: HashMap<u64, (u64, CancellationToken)>,
    generation: u64,
    /// Separate from node-state notifications so a relay never consumes the observer's wakeup.
    ready: HashMap<u64, watch::Sender<Option<Ipv4Addr>>>,
    /// The running guest's address, whatever Remote Control's readiness.
    running: HashMap<u64, watch::Sender<Option<Ipv4Addr>>>,
    listeners: HashMap<u64, AbortHandle>,
}

impl Links {
    /// Links whose sockets live in `dir`. Their tasks run on `runtime`; every change of an observation notifies
    /// `changed`.
    pub(crate) fn new(dir: PathBuf, runtime: tokio::runtime::Handle, changed: Arc<Notify>) -> Self {
        Self {
            dir,
            runtime,
            shared: Arc::new(Shared {
                state: Mutex::default(),
                changed,
            }),
        }
    }

    /// Links for a test that never opens one: no folder, and a runtime shared by every such test.
    #[cfg(test)]
    pub(crate) fn unused() -> Self {
        Self::in_dir(Path::new("/nonexistent/orbit-vm-link"))
    }

    /// Links in `dir` for a synchronous test, served by a runtime shared by every such test.
    #[cfg(test)]
    pub(crate) fn in_dir(dir: &Path) -> Self {
        static RUNTIME: std::sync::LazyLock<tokio::runtime::Runtime> =
            std::sync::LazyLock::new(|| {
                tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .expect("a test runtime")
            });
        Self::new(
            dir.to_path_buf(),
            RUNTIME.handle().clone(),
            Arc::new(Notify::new()),
        )
    }

    /// The socket of Instance `instance`.
    pub(crate) fn socket(&self, instance: u64) -> PathBuf {
        self.dir.join(format!("{instance}.sock"))
    }

    /// What each Instance's link last said, for the node state.
    pub(crate) fn observations(&self) -> BTreeMap<u64, VmObservation> {
        self.shared.lock().observations.clone()
    }

    /// The current link's ready address. Even a disconnect followed immediately by
    /// the same address changes the watch version, invalidating the old flows.
    pub(super) fn ready_address(&self, instance: u64) -> watch::Receiver<Option<Ipv4Addr>> {
        self.shared
            .lock()
            .ready
            .entry(instance)
            .or_default()
            .subscribe()
    }

    /// The current link's address, which a change of Remote Control's readiness leaves alone. As with
    /// [`Links::ready_address`], every replaced link marks it changed.
    pub(super) fn running_address(&self, instance: u64) -> watch::Receiver<Option<Ipv4Addr>> {
        self.shared
            .lock()
            .running
            .entry(instance)
            .or_default()
            .subscribe()
    }

    #[cfg(test)]
    pub(super) fn report(&self, instance: u64, ip: Option<Ipv4Addr>, ready: bool) {
        let current = self.shared.lock().current.get(&instance).map(|(id, _)| *id);
        let generation = current.unwrap_or_else(|| self.shared.open(instance).0);
        self.shared.status(instance, generation, ip, ready);
    }

    /// Listens on the socket of Instance `instance`, owned by `owner` (the account VMPal runs as) when there is one,
    /// replacing an earlier listener of the Instance. Answers the socket's path.
    ///
    /// # Errors
    /// The folder or the socket cannot be made or handed to `owner`; nothing is left listening then.
    pub(crate) fn listen(&self, instance: u64, owner: Option<u32>) -> io::Result<PathBuf> {
        let path = self.socket(instance);
        // VMPal splits `--vsock-forward` at its colons.
        if path.to_string_lossy().contains(':') {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("the link socket {} names a colon", path.display()),
            ));
        }
        std::fs::create_dir_all(&self.dir)?;
        std::fs::set_permissions(&self.dir, std::fs::Permissions::from_mode(0o755))?;
        remove(&path)?;
        let bound = bind(&path, owner, &self.runtime);
        let listener = match bound {
            Ok(listener) => listener,
            Err(error) => {
                let _ = remove(&path);
                return Err(error);
            }
        };
        let task = self
            .runtime
            .spawn(accept(listener, instance, Arc::clone(&self.shared)));
        if let Some(earlier) = self
            .shared
            .lock()
            .listeners
            .insert(instance, task.abort_handle())
        {
            earlier.abort();
        }
        Ok(path)
    }

    /// Closes the listener of Instance `instance`, its links and its socket, and forgets its observation.
    pub(crate) fn close(&self, instance: u64) {
        if let Err(error) = self.try_close(instance) {
            tracing::warn!(instance, %error, "cannot remove the VM link socket");
        }
    }

    pub(super) fn try_close(&self, instance: u64) -> io::Result<()> {
        let forgot = {
            let mut state = self.shared.lock();
            if let Some(listener) = state.listeners.remove(&instance) {
                listener.abort();
            }
            if let Some((_, link)) = state.current.remove(&instance) {
                link.cancel();
            }
            if let Some(ready) = state.ready.remove(&instance) {
                ready.send_replace(None);
            }
            if let Some(running) = state.running.remove(&instance) {
                running.send_replace(None);
            }
            state.observations.remove(&instance).is_some()
        };
        let result = remove(&self.socket(instance));
        if forgot {
            self.shared.changed.notify_one();
        }
        result
    }

    /// Listens for every Instance of `instances` that has no listener yet, and removes the sockets of every other
    /// Instance from the folder. Runs at agent start with the clones VMPal lists.
    pub(crate) fn recover(&self, instances: &[u64], owner: Option<u32>) {
        if let Ok(entries) = std::fs::read_dir(&self.dir) {
            for entry in entries.flatten() {
                let name = entry.file_name();
                let Some(instance) = name
                    .to_str()
                    .and_then(|name| name.strip_suffix(".sock"))
                    .and_then(|id| id.parse::<u64>().ok())
                else {
                    continue;
                };
                if !instances.contains(&instance) && !self.listening(instance) {
                    self.close(instance);
                }
            }
        }
        for &instance in instances {
            if self.listening(instance) {
                continue;
            }
            if let Err(error) = self.listen(instance, owner) {
                tracing::warn!(instance, %error, "cannot listen for the VM state link");
            }
        }
    }

    fn listening(&self, instance: u64) -> bool {
        self.shared.lock().listeners.contains_key(&instance)
    }
}

impl Drop for Links {
    fn drop(&mut self) {
        for listener in self.shared.lock().listeners.values() {
            listener.abort();
        }
    }
}

fn bind(
    path: &Path,
    owner: Option<u32>,
    runtime: &tokio::runtime::Handle,
) -> io::Result<UnixListener> {
    let listener = std::os::unix::net::UnixListener::bind(path)?;
    if let Some(uid) = owner {
        chown(path, Some(uid), None)?;
    }
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))?;
    listener.set_nonblocking(true)?;
    let _entered = runtime.enter();
    UnixListener::from_std(listener)
}

fn remove(path: &Path) -> io::Result<()> {
    match std::fs::remove_file(path) {
        Err(error) if error.kind() != io::ErrorKind::NotFound => Err(error),
        _ => Ok(()),
    }
}

impl Shared {
    fn lock(&self) -> MutexGuard<'_, State> {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Sets Instance `instance`'s observation to `observed` and publishes a change.
    fn observe(state: &mut State, instance: u64, observed: VmObservation) -> bool {
        if state.observations.get(&instance) == Some(&observed) {
            return false;
        }
        let ready = observed.running && observed.remote_control == RemoteControlStatus::Ready;
        state
            .ready
            .entry(instance)
            .or_default()
            .send_replace(observed.ip.filter(|_| ready));
        let address = observed.ip.filter(|_| observed.running);
        state
            .running
            .entry(instance)
            .or_default()
            .send_if_modified(|current| std::mem::replace(current, address) != address);
        state.observations.insert(instance, observed);
        true
    }

    /// A link of `instance` said hello: it becomes the Instance's current link, and the one it replaces closes.
    fn open(&self, instance: u64) -> (u64, CancellationToken) {
        let token = CancellationToken::new();
        let (generation, changed) = {
            let mut state = self.lock();
            state.generation += 1;
            let generation = state.generation;
            if let Some((_, earlier)) = state.current.insert(instance, (generation, token.clone()))
            {
                earlier.cancel();
            }
            let changed = Self::observe(&mut state, instance, VmObservation::opened());
            (generation, changed)
        };
        if changed {
            self.changed.notify_one();
        }
        (generation, token)
    }

    /// The `generation` link of `instance` reported its status; a replaced link's report is ignored.
    fn status(&self, instance: u64, generation: u64, ip: Option<Ipv4Addr>, ready: bool) {
        let changed = {
            let mut state = self.lock();
            if state.current.get(&instance).map(|(g, _)| *g) != Some(generation) {
                return;
            }
            let observed = VmObservation {
                running: true,
                ip,
                remote_control: RemoteControlStatus::from_ready(ready),
            };
            Self::observe(&mut state, instance, observed)
        };
        if changed {
            self.changed.notify_one();
        }
    }

    /// The `generation` link of `instance` closed. Only the current link's close stops the VM.
    fn closed(&self, instance: u64, generation: u64) {
        let changed = {
            let mut state = self.lock();
            if state.current.get(&instance).map(|(g, _)| *g) != Some(generation) {
                return;
            }
            state.current.remove(&instance);
            Self::observe(&mut state, instance, VmObservation::stopped())
        };
        if changed {
            self.changed.notify_one();
        }
    }
}

async fn accept(listener: UnixListener, instance: u64, shared: Arc<Shared>) {
    // Dropping the set when the listener is aborted closes every link it accepted.
    let mut links = JoinSet::new();
    loop {
        tokio::select! {
            accepted = listener.accept() => match accepted {
                Ok((stream, _)) => {
                    let shared = Arc::clone(&shared);
                    links.spawn(async move { serve(stream, instance, &shared).await });
                }
                Err(error) => {
                    tracing::warn!(instance, %error, "the VM link listener stopped");
                    // Forget this listener, unless a newer one replaced it, so the next recovery listens again.
                    let mut state = shared.lock();
                    if state
                        .listeners
                        .get(&instance)
                        .is_some_and(|listener| listener.id() == tokio::task::id())
                    {
                        state.listeners.remove(&instance);
                    }
                    return;
                }
            },
            Some(_) = links.join_next(), if !links.is_empty() => {}
        }
    }
}

/// Serves one link of Instance `instance` until it closes, and answers why it closed.
async fn serve<S: AsyncRead + AsyncWrite>(stream: S, instance: u64, shared: &Shared) -> String {
    let (reader, mut writer) = tokio::io::split(stream);
    let mut frames = FramedRead::new(
        reader,
        LengthDelimitedCodec::builder()
            .big_endian()
            .length_field_length(4)
            .max_frame_length(MAX_FRAME_LEN as usize)
            .new_codec(),
    );
    let hello = match tokio::time::timeout(LIVENESS_TIMEOUT, frames.next()).await {
        Ok(Some(Ok(body))) => vm_link::decode(&body),
        _ => return "no hello".into(),
    };
    match hello {
        Ok(Message::Hello {
            instance_id,
            version,
        }) if instance_id == instance && version == VERSION => {}
        Ok(Message::Hello { instance_id, .. }) if instance_id != instance => {
            tracing::warn!(
                instance,
                claimed = instance_id,
                "refused a VM link that names another Instance"
            );
            return "another instance".into();
        }
        _ => {
            tracing::warn!(instance, "refused a VM link without a version 1 hello");
            return "no hello".into();
        }
    }
    // Aborting a listener drops its link futures without letting follow return.
    struct OpenLink<'a>(&'a Shared, u64, u64);
    impl Drop for OpenLink<'_> {
        fn drop(&mut self) {
            self.0.closed(self.1, self.2);
        }
    }
    let (generation, replaced) = shared.open(instance);
    let _link = OpenLink(shared, instance, generation);
    let reason = follow(
        &mut frames,
        &mut writer,
        instance,
        generation,
        shared,
        &replaced,
    )
    .await;
    tracing::debug!(instance, generation, %reason, "the VM link closed");
    reason
}

async fn follow<R: AsyncRead + Unpin, W: AsyncWrite + Unpin>(
    frames: &mut FramedRead<R, LengthDelimitedCodec>,
    writer: &mut W,
    instance: u64,
    generation: u64,
    shared: &Shared,
    replaced: &CancellationToken,
) -> String {
    let mut deadline = Instant::now() + LIVENESS_TIMEOUT;
    let mut ping = tokio::time::interval_at(Instant::now() + PING_INTERVAL, PING_INTERVAL);
    loop {
        tokio::select! {
            () = replaced.cancelled() => return "replaced".into(),
            () = tokio::time::sleep_until(deadline) => return "missed ping".into(),
            _ = ping.tick() => {
                if let Err(error) = send(writer, &Message::Ping).await {
                    return error;
                }
            }
            frame = frames.next() => {
                let body = match frame {
                    None => return "ended".into(),
                    Some(Err(error)) => return error.to_string(),
                    Some(Ok(body)) => body,
                };
                match vm_link::decode(&body) {
                    Ok(Message::Ping) => {
                        deadline = Instant::now() + LIVENESS_TIMEOUT;
                        if let Err(error) = send(writer, &Message::Pong).await {
                            return error;
                        }
                    }
                    Ok(Message::Pong) => deadline = Instant::now() + LIVENESS_TIMEOUT,
                    Ok(Message::Status { ip, remote_control_ready }) => {
                        shared.status(instance, generation, ip, remote_control_ready);
                    }
                    Ok(Message::Hello { .. }) => return "a second hello".into(),
                    Err(error) => return error.to_string(),
                }
            }
        }
    }
}

/// Writes one message within the liveness deadline.
async fn send<W: AsyncWrite + Unpin>(writer: &mut W, message: &Message) -> Result<(), String> {
    let write = async {
        writer.write_all(&vm_link::encode(message)).await?;
        writer.flush().await
    };
    match tokio::time::timeout(LIVENESS_TIMEOUT, write).await {
        Ok(Ok(())) => Ok(()),
        Ok(Err(error)) => Err(error.to_string()),
        Err(_) => Err("write timed out".into()),
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;
    use orbit_proto::vm_link::{read, write};
    use tokio::net::UnixStream;

    const GUEST_IP: Ipv4Addr = Ipv4Addr::new(192, 168, 64, 5);

    fn links(dir: &Path) -> Links {
        Links::new(
            dir.to_path_buf(),
            tokio::runtime::Handle::current(),
            Arc::new(Notify::new()),
        )
    }

    /// Waits until the observations satisfy `done`, woken by each published change.
    async fn until(links: &Links, done: impl Fn(&BTreeMap<u64, VmObservation>) -> bool) {
        tokio::time::timeout(Duration::from_secs(60), async {
            while !done(&links.observations()) {
                links.shared.changed.notified().await;
            }
        })
        .await
        .expect("the observation changes");
    }

    fn running(ip: Option<Ipv4Addr>, ready: bool) -> VmObservation {
        VmObservation {
            running: true,
            ip,
            remote_control: RemoteControlStatus::from_ready(ready),
        }
    }

    async fn hello(links: &Links, instance: u64, claimed: u64) -> UnixStream {
        let mut guest = UnixStream::connect(links.socket(instance)).await.unwrap();
        write(
            &mut guest,
            &Message::Hello {
                instance_id: claimed,
                version: VERSION,
            },
        )
        .await
        .unwrap();
        guest
    }

    async fn status(guest: &mut UnixStream, ip: Option<Ipv4Addr>, ready: bool) {
        write(
            guest,
            &Message::Status {
                ip,
                remote_control_ready: ready,
            },
        )
        .await
        .unwrap();
    }

    #[test]
    fn udp_relay_only_tracks_the_current_ready_link() {
        let links = Links::unused();
        let mut address = links.ready_address(7);
        let (first, _) = links.shared.open(7);
        links.shared.status(7, first, Some(GUEST_IP), false);
        assert_eq!(*address.borrow_and_update(), None);
        links.shared.status(7, first, Some(GUEST_IP), true);
        assert_eq!(*address.borrow_and_update(), Some(GUEST_IP));
        links.shared.status(7, first, Some(GUEST_IP), true);
        assert!(!address.has_changed().unwrap());
        links.shared.status(7, first, None, true);
        assert_eq!(*address.borrow_and_update(), None);
        links.shared.status(7, first, Some(GUEST_IP), true);
        address.mark_unchanged();
        let (second, _) = links.shared.open(7);
        links.shared.status(7, second, Some(GUEST_IP), true);
        assert!(
            address.has_changed().unwrap(),
            "replacement invalidates the first binding"
        );
        assert_eq!(*address.borrow_and_update(), Some(GUEST_IP));
        links.shared.closed(7, first);
        assert!(!address.has_changed().unwrap());
        links.shared.status(7, second, Some(GUEST_IP), false);
        assert_eq!(*address.borrow_and_update(), None);
        links.shared.status(7, second, Some(GUEST_IP), true);
        links.shared.closed(7, second);
        assert_eq!(*address.borrow_and_update(), None);
    }

    #[test]
    fn udp_relay_running_address_ignores_remote_control_readiness() {
        let links = Links::unused();
        let mut address = links.running_address(7);
        let (first, _) = links.shared.open(7);
        links.shared.status(7, first, Some(GUEST_IP), false);
        assert_eq!(*address.borrow_and_update(), Some(GUEST_IP));
        for ready in [true, false] {
            links.shared.status(7, first, Some(GUEST_IP), ready);
            assert!(!address.has_changed().unwrap(), "ready: {ready}");
        }
        let (second, _) = links.shared.open(7);
        links.shared.status(7, second, Some(GUEST_IP), false);
        assert!(
            address.has_changed().unwrap(),
            "replacement invalidates the first binding"
        );
        assert_eq!(*address.borrow_and_update(), Some(GUEST_IP));
        links.shared.closed(7, second);
        assert_eq!(*address.borrow_and_update(), None);
    }

    #[tokio::test]
    async fn a_link_opens_reports_its_status_and_closes() {
        let dir = tempfile::tempdir().unwrap();
        let links = links(dir.path());
        let socket = links.listen(7, None).unwrap();
        assert_eq!(socket, dir.path().join("7.sock"));
        let mode = std::fs::metadata(&socket).unwrap().permissions().mode();
        assert_eq!(
            mode & 0o777,
            0o600,
            "only VMPal's account reaches the socket"
        );
        assert!(links.observations().is_empty(), "no link has opened yet");

        let mut guest = hello(&links, 7, 7).await;
        until(&links, |o| o.get(&7) == Some(&VmObservation::opened())).await;
        status(&mut guest, Some(GUEST_IP), false).await;
        until(&links, |o| {
            o.get(&7) == Some(&running(Some(GUEST_IP), false))
        })
        .await;
        status(&mut guest, Some(GUEST_IP), true).await;
        until(&links, |o| {
            o.get(&7) == Some(&running(Some(GUEST_IP), true))
        })
        .await;
        // A ping is answered.
        write(&mut guest, &Message::Ping).await.unwrap();
        assert_eq!(read(&mut guest).await.unwrap(), Message::Pong);

        drop(guest);
        until(&links, |o| o.get(&7) == Some(&VmObservation::stopped())).await;
    }

    #[tokio::test]
    async fn a_hello_for_another_instance_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let links = links(dir.path());
        links.listen(7, None).unwrap();
        let mut guest = hello(&links, 7, 8).await;
        // The host closes the link without a word.
        assert!(read(&mut guest).await.is_err());
        assert!(links.observations().is_empty());

        // Another version is refused the same way.
        let mut guest = UnixStream::connect(links.socket(7)).await.unwrap();
        write(
            &mut guest,
            &Message::Hello {
                instance_id: 7,
                version: 2,
            },
        )
        .await
        .unwrap();
        assert!(read(&mut guest).await.is_err());
        assert!(links.observations().is_empty());
    }

    #[tokio::test]
    async fn a_newer_link_replaces_the_older_and_its_late_close_changes_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let links = links(dir.path());
        links.listen(7, None).unwrap();
        let mut older = hello(&links, 7, 7).await;
        status(&mut older, Some(GUEST_IP), true).await;
        until(&links, |o| {
            o.get(&7) == Some(&running(Some(GUEST_IP), true))
        })
        .await;

        let newer_ip = Ipv4Addr::new(192, 168, 64, 6);
        let mut newer = hello(&links, 7, 7).await;
        // The older link is closed by the host once the newer one said hello.
        assert!(read(&mut older).await.is_err());
        status(&mut newer, Some(newer_ip), false).await;
        until(&links, |o| {
            o.get(&7) == Some(&running(Some(newer_ip), false))
        })
        .await;
        drop(older);

        // A stale close of the older generation never stops the VM the newer link reports.
        links.shared.closed(7, 1);
        links.shared.status(7, 1, None, true);
        assert_eq!(links.observations()[&7], running(Some(newer_ip), false));
        write(&mut newer, &Message::Ping).await.unwrap();
        assert_eq!(read(&mut newer).await.unwrap(), Message::Pong);
        assert_eq!(links.observations()[&7], running(Some(newer_ip), false));
    }

    #[test]
    fn generations_order_open_status_and_close() {
        let shared = Shared {
            state: Mutex::default(),
            changed: Arc::new(Notify::new()),
        };
        let (first, first_closed) = shared.open(7);
        let (second, _) = shared.open(7);
        assert!(
            first_closed.is_cancelled(),
            "the newer link replaces the older"
        );
        shared.status(7, second, Some(GUEST_IP), true);
        shared.closed(7, first);
        shared.status(7, first, None, false);
        assert_eq!(
            shared.lock().observations[&7],
            running(Some(GUEST_IP), true)
        );
        shared.closed(7, second);
        assert_eq!(shared.lock().observations[&7], VmObservation::stopped());
    }

    #[tokio::test(start_paused = true)]
    async fn a_link_without_ping_or_pong_for_15_seconds_closes() {
        let links = Links::new(
            PathBuf::from("/nonexistent"),
            tokio::runtime::Handle::current(),
            Arc::new(Notify::new()),
        );
        let (host, mut guest) = tokio::io::duplex(64 * 1024);
        let shared = Arc::clone(&links.shared);
        let served = tokio::spawn(async move { serve(host, 7, &shared).await });
        write(
            &mut guest,
            &Message::Hello {
                instance_id: 7,
                version: VERSION,
            },
        )
        .await
        .unwrap();
        write(
            &mut guest,
            &Message::Status {
                ip: Some(GUEST_IP),
                remote_control_ready: true,
            },
        )
        .await
        .unwrap();
        until(&links, |o| {
            o.get(&7) == Some(&running(Some(GUEST_IP), true))
        })
        .await;
        let opened = Instant::now();
        // The guest goes quiet: it reads the host's pings but never answers them.
        assert_eq!(read(&mut guest).await.unwrap(), Message::Ping);
        assert_eq!(served.await.unwrap(), "missed ping");
        assert!(opened.elapsed() >= LIVENESS_TIMEOUT - Duration::from_millis(1));
        assert!(opened.elapsed() < LIVENESS_TIMEOUT + PING_INTERVAL);
        assert_eq!(links.observations()[&7], VmObservation::stopped());
    }

    #[tokio::test(start_paused = true)]
    async fn a_pong_keeps_the_link_open() {
        let links = Links::new(
            PathBuf::from("/nonexistent"),
            tokio::runtime::Handle::current(),
            Arc::new(Notify::new()),
        );
        let (host, mut guest) = tokio::io::duplex(64 * 1024);
        let shared = Arc::clone(&links.shared);
        let served = tokio::spawn(async move { serve(host, 7, &shared).await });
        write(
            &mut guest,
            &Message::Hello {
                instance_id: 7,
                version: VERSION,
            },
        )
        .await
        .unwrap();
        // Answering every ping for well past the deadline keeps the VM running.
        for _ in 0..8 {
            assert_eq!(read(&mut guest).await.unwrap(), Message::Ping);
            write(&mut guest, &Message::Pong).await.unwrap();
        }
        assert!(!served.is_finished());
        assert_eq!(links.observations()[&7], VmObservation::opened());
        drop(guest);
        assert_eq!(served.await.unwrap(), "ended");
        assert_eq!(links.observations()[&7], VmObservation::stopped());
    }

    #[tokio::test]
    async fn recovery_listens_for_listed_clones_and_close_removes_everything() {
        let dir = tempfile::tempdir().unwrap();
        let links = links(dir.path());
        // A socket an earlier process left for a clone that is gone.
        std::fs::write(dir.path().join("9.sock"), b"").unwrap();
        links.recover(&[7], None);
        assert!(!dir.path().join("9.sock").exists());
        let mut guest = hello(&links, 7, 7).await;
        status(&mut guest, Some(GUEST_IP), true).await;
        until(&links, |o| {
            o.get(&7) == Some(&running(Some(GUEST_IP), true))
        })
        .await;

        // Recovering again keeps the open listener and its link.
        links.recover(&[7], None);
        write(&mut guest, &Message::Ping).await.unwrap();
        assert_eq!(read(&mut guest).await.unwrap(), Message::Pong);

        links.close(7);
        assert!(
            read(&mut guest).await.is_err(),
            "the destroy closes the link"
        );
        assert!(!links.socket(7).exists());
        assert!(links.observations().is_empty());
        assert!(UnixStream::connect(links.socket(7)).await.is_err());
    }
}
