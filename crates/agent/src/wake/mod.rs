//! `wake.sock`: the agent wakes a sleeping Instance on this node when a visit arrives, without the Hub.
//!
//! While an Instance sleeps its sites' upstream is `unix//run/<prefix>/wake.sock`
//! ([`crate::executor::instance::wake_socket`]), so Caddy proxies each visit here. [`server`] holds the visits and
//! shares one wake per Instance; [`Node`] runs that wake through the same power path as the Hub's `instance.wake`
//! (resume, `instance.env`, web check, sites swapped back) and then tells the Hub, which only records it.

#[cfg(test)]
mod caddy_tests;
pub(crate) mod calendar;
pub mod idle;
pub mod server;

use std::collections::HashMap;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use futures::FutureExt as _;
use futures::future::BoxFuture;
use orbit_agent::Uplink;
use orbit_proto::{PowerNotice, PowerNoticeReply, PowerState, ask};

use crate::executor::Context;
use orbit_caddy as caddy;
use server::{Backend, Flavor, Target};

/// How long the Hub may take to answer one notice.
const NOTICE_REPLY: Duration = Duration::from_secs(5);
/// The waits between the tries of a notice the Hub did not take. Its idle check reads the sleeping set too, so a
/// notice lost after the last try is corrected there.
const NOTICE_RETRIES: [Duration; 4] = [
    Duration::from_secs(1),
    Duration::from_secs(5),
    Duration::from_secs(15),
    Duration::from_secs(60),
];

/// Tracks Instances that are already awake and web-ready while their wake task still holds `instance_lock` to swap
/// Caddy back and run post-wake reconciliation, so follow-up visits on `wake.sock` proxy immediately without queuing on
/// `instance_lock`.
#[derive(Default)]
struct ReadyUpstreams(Mutex<HashMap<u64, String>>);

impl ReadyUpstreams {
    fn get(&self, instance_id: u64) -> Option<String> {
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(&instance_id)
            .cloned()
    }

    fn insert(self: &Arc<Self>, instance_id: u64, address: String) -> ReadyGuard {
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(instance_id, address);
        ReadyGuard {
            upstreams: Arc::clone(self),
            instance_id,
        }
    }
}

struct ReadyGuard {
    upstreams: Arc<ReadyUpstreams>,
    instance_id: u64,
}

impl Drop for ReadyGuard {
    fn drop(&mut self) {
        self.upstreams
            .0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(&self.instance_id);
    }
}

/// The node: its Caddy state names the sites, its power path wakes the Instances.
pub struct Node {
    ctx: Arc<Context>,
    ready: Arc<ReadyUpstreams>,
}

impl Node {
    pub fn new(ctx: Arc<Context>) -> Self {
        Self {
            ctx,
            ready: Arc::default(),
        }
    }
}

impl Backend for Node {
    fn resolve(&self, host: &str) -> BoxFuture<'_, Option<Target>> {
        let host = host.to_owned();
        async move {
            let held = crate::executor::roles::caddy::node(&self.ctx.roles)
                .hold()
                .await
                .ok()?;
            let site = held
                .state()
                .sites
                .values()
                .filter(|s| caddy::metrics::covers(&s.domain, &host))
                // An exact name before a wildcard that covers it, as Caddy matches them.
                .min_by_key(|s| s.domain.starts_with("*."))?;
            Some(Target {
                instance_id: site.instance()?,
                flavor: if site.release.is_some() {
                    Flavor::Prod
                } else {
                    Flavor::Dev
                },
            })
        }
        .boxed()
    }

    fn wake(
        &self,
        target: Target,
        visit: Option<server::Visit>,
    ) -> BoxFuture<'static, Result<String, String>> {
        let instance_id = target.instance_id;
        if let Some(address) = self.ready.get(instance_id) {
            return futures::future::ready(Ok(address)).boxed();
        }
        // The agent's own restart waits for a wake in progress; while that restart is next, the
        // visit is refused and the visitor tries again.
        let Some(hold) = self.ctx.running.hold() else {
            return futures::future::ready(Err(
                "instance.wake_failed: the agent is restarting; try again".into(),
            ))
            .boxed();
        };
        let ctx = Arc::clone(&self.ctx);
        let ready = Arc::clone(&self.ready);
        let started = std::time::Instant::now();
        async move {
            let (tx, rx) = tokio::sync::oneshot::channel::<Result<String, String>>();
            let mut tx = Some(tx);
            let local = Arc::clone(&ctx);
            // Run the full wake + Caddy upstream swap + post-wake reconciliation under `instance_lock`, releasing
            // held visits as soon as the container is awake and web-ready.
            tokio::spawn(async move {
                let notify_ctx = Arc::clone(&local);
                let finished = tokio::task::spawn_blocking(move || {
                    let mut ready_after = None;
                    let outcome =
                        crate::executor::instance::wake_on_visit(&local, instance_id, |address| {
                            ready_after = Some(started.elapsed());
                            let guard = ready.insert(instance_id, address.clone());
                            if let Some(sender) = tx.take() {
                                let _ = sender.send(Ok(address));
                            }
                            guard
                        });
                    if let Err(error) = &outcome {
                        if let Some(sender) = tx.take() {
                            let _ = sender.send(Err(error.clone()));
                        } else {
                            tracing::warn!(
                                instance = instance_id,
                                %error,
                                "post-ready wake completion failed"
                            );
                        }
                    } else if let Some(sender) = tx.take() {
                        let _ = sender.send(Err(
                            "instance.wake_failed: wake finished without an upstream".into(),
                        ));
                    }
                    (outcome, ready_after)
                })
                .await;
                drop(hold);
                if let Ok((Ok(Some(at)), ready_after)) = finished {
                    notify(&notify_ctx, instance_id, PowerState::Awake, at);
                    if let Some((trigger, waited)) =
                        visit_wake(target.flavor, visit.as_ref(), ready_after)
                    {
                        crate::site_metrics::record_wake(
                            instance_id,
                            &trigger.path,
                            trigger.refresh,
                            waited,
                        );
                    }
                }
            });
            rx.await
                .unwrap_or_else(|_| Err("instance.wake_failed: wake task stopped".into()))
        }
        .boxed()
    }
}

/// The site metric of a wake that woke its sleeping Instance: the starting visit's path and how long until its held
/// visits were released. Only a production visit counts; a development visit's wake and a Schedule's calendar wake
/// (no visit) do not. The path is handed on and never logged.
fn visit_wake(
    flavor: Flavor,
    visit: Option<&server::Visit>,
    ready_after: Option<Duration>,
) -> Option<(&server::Visit, Duration)> {
    match (flavor, visit, ready_after) {
        (Flavor::Prod, Some(path), Some(waited)) => Some((path, waited)),
        _ => None,
    }
}

/// Reports a local power transition. The node-state snapshot also carries the current power.
pub(crate) fn notify(
    ctx: &Context,
    instance_id: u64,
    power: PowerState,
    observed_at: chrono::DateTime<chrono::Utc>,
) {
    if let Some(link) = &ctx.link {
        let notice = PowerNotice {
            instance_id,
            power,
            observed_at,
        };
        tokio::spawn(send_notice(link.uplink.clone(), notice));
    }
}

async fn send_notice(uplink: Uplink, notice: PowerNotice) {
    let Ok(payload) = serde_json::to_vec(&notice) else {
        return;
    };
    for wait in std::iter::once(Duration::ZERO).chain(NOTICE_RETRIES) {
        tokio::time::sleep(wait).await;
        let reply = uplink.ask(ask::POWER, payload.clone(), NOTICE_REPLY).await;
        if let Ok(reply) = reply
            && serde_json::from_slice::<PowerNoticeReply>(&reply).is_ok_and(|r| r.ok)
        {
            return;
        }
    }
    tracing::warn!(
        instance = notice.instance_id,
        "the Hub did not take the power notice"
    );
}

fn bind_raw(path: &str) -> std::io::Result<tokio::net::UnixListener> {
    use std::os::unix::fs::PermissionsExt as _;
    let file = std::path::Path::new(path);
    if let Some(parent) = file.parent()
        && !parent.exists()
    {
        std::fs::DirBuilder::new().recursive(true).create(parent)?;
        std::fs::set_permissions(parent, std::fs::Permissions::from_mode(0o755))?;
    }
    match std::fs::remove_file(file) {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => return Err(e),
        _ => {}
    }
    tokio::net::UnixListener::bind(file)
}

/// Binds a node-local Unix socket mounted into unprivileged Instance containers (`reports.sock`, `credentials.sock`).
/// Container processes connect from shifted user-namespace UIDs and are authenticated by kernel peer credentials in
/// each server's `admit` filter.
pub(crate) fn bind_container_socket(path: &str) -> std::io::Result<tokio::net::UnixListener> {
    use std::os::unix::fs::PermissionsExt as _;
    let listener = bind_raw(path)?;
    if let Err(error) = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o666)) {
        drop(listener);
        let _ = std::fs::remove_file(path);
        return Err(error);
    }
    Ok(listener)
}

/// Binds `wake.sock` with owner-only (`0600`) permissions: the folder is made when missing and a stale socket from an
/// earlier agent goes.
pub fn bind(path: &str) -> std::io::Result<tokio::net::UnixListener> {
    use std::os::unix::fs::PermissionsExt as _;
    let listener = bind_raw(path)?;
    if let Err(error) = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600)) {
        drop(listener);
        let _ = std::fs::remove_file(path);
        return Err(error);
    }
    Ok(listener)
}

/// Binds `wake.sock` and applies defense-in-depth permissions for `group` (`root:<group>` mode `0660` when running as
/// root and `group` exists, `0600` otherwise).
pub fn bind_for_group(path: &str, group: &str) -> std::io::Result<tokio::net::UnixListener> {
    let listener = bind(path)?;
    if let Err(error) = tighten_permissions(std::path::Path::new(path), group) {
        drop(listener);
        let _ = std::fs::remove_file(path);
        return Err(error);
    }
    Ok(listener)
}

/// Desired `(owner_uid, owner_gid)` and mode for `wake.sock`.
///
/// Running as root with `<prefix>-caddy` present: `root:<prefix>-caddy` `0660` so Caddy can connect while other
/// unprivileged accounts are denied at the filesystem level (in addition to `SO_PEERCRED`). Running as root before
/// `<prefix>-caddy` exists: `root:root` `0600` until the Caddy role installs and calls [`tighten_permissions`].
/// Running unprivileged (unit tests): keep the current owner with mode `0600`.
fn desired_socket_access(is_root: bool, group_gid: Option<u32>) -> (Option<(u32, u32)>, u32) {
    match (is_root, group_gid) {
        (true, Some(gid)) => (Some((0, gid)), 0o660),
        (true, None) => (Some((0, 0)), 0o600),
        (false, _) => (None, 0o600),
    }
}

/// Tightens `wake.sock` ownership and permissions for `group` (`root:<group>` `0660` when running as root and `group`
/// exists; `0600` otherwise). Returns `Ok(true)` if ownership or mode changed, or `Ok(false)` if the socket is absent
/// or already configured.
pub fn tighten_permissions(path: &std::path::Path, group: &str) -> std::io::Result<bool> {
    use std::os::unix::fs::{FileTypeExt as _, MetadataExt as _, PermissionsExt as _, lchown};

    let meta = match std::fs::symlink_metadata(path) {
        Ok(meta) => meta,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(error) => return Err(error),
    };
    if !meta.file_type().is_socket() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            format!("{} is not a Unix socket", path.display()),
        ));
    }

    // SAFETY: geteuid has no preconditions and cannot fail.
    let is_root = unsafe { libc::geteuid() } == 0;
    let group_gid = crate::executor::accounts::group_id(group)?;
    let (target_owner, target_mode) = desired_socket_access(is_root, group_gid);

    let mut changed = false;
    if let Some((uid, gid)) = target_owner
        && (meta.uid() != uid || meta.gid() != gid)
    {
        lchown(path, Some(uid), Some(gid))?;
        changed = true;
    }
    if changed || meta.mode() & 0o7777 != target_mode {
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(target_mode))?;
        changed = true;
    }
    Ok(changed)
}

/// Serves `wake.sock` for the node until the listener fails.
pub async fn run(ctx: Arc<Context>, settings: idle::Settings) -> anyhow::Result<()> {
    let path = crate::executor::instance::wake_socket(&ctx.roles);
    let caddy_user = crate::executor::roles::caddy::user(&ctx.roles);
    let listener = bind_for_group(&path, &caddy_user)?;
    let allowed = server::AllowedPeers::root_or_user(caddy_user);
    tracing::info!(socket = %path, "serving wake.sock");
    let waker = Arc::new(server::Waker::new(Arc::new(Node::new(Arc::clone(&ctx)))));
    tokio::select! {
        result = server::serve(listener, Arc::clone(&waker), allowed) => result?,
        result = calendar::run(crate::executor::roles::caddy::node(&ctx.roles), waker) => result?,
        () = idle::run(Arc::clone(&ctx), settings) => {}
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::{MetadataExt as _, PermissionsExt as _};

    /// Over the message bus: a notice goes again until the Hub took it, and then no more.
    #[tokio::test]
    async fn a_power_notice_goes_over_the_bus_until_the_hub_took_it() {
        use crate::test_bus::Line;
        use orbit_bus_proto::Refusal;

        let mut line = Line::start().await;
        let heard = Arc::new(Mutex::new(Vec::new()));
        let told = Arc::clone(&heard);
        let answer = move |notice: &[u8]| {
            let mut told = told.lock().unwrap();
            told.push(serde_json::from_slice::<PowerNotice>(notice).unwrap());
            if told.len() == 1 {
                return Err(Refusal::new("hub.not_ready", "synthetic"));
            }
            Ok(serde_json::to_vec(&PowerNoticeReply { ok: true }).unwrap())
        };
        line.answer(ask::POWER, answer).await;
        let notice = PowerNotice {
            instance_id: 7,
            power: PowerState::Asleep,
            observed_at: chrono::Utc::now(),
        };
        send_notice(line.uplink(), notice).await;
        let heard = heard.lock().unwrap();
        assert_eq!(heard.len(), 2);
        assert!(heard.iter().all(|notice| notice.instance_id == 7));
        assert!(
            heard
                .iter()
                .all(|notice| notice.power == PowerState::Asleep)
        );
    }

    #[test]
    fn only_a_production_visit_wake_counts_as_a_site_wake() {
        let waited = Duration::from_millis(850);
        let visit = server::Visit {
            path: "/pricing".into(),
            refresh: true,
        };
        assert_eq!(
            visit_wake(Flavor::Prod, Some(&visit), Some(waited)),
            Some((&visit, waited))
        );
        assert_eq!(visit_wake(Flavor::Dev, Some(&visit), Some(waited)), None);
        assert_eq!(visit_wake(Flavor::Prod, None, Some(waited)), None);
        assert_eq!(visit_wake(Flavor::Prod, Some(&visit), None), None);
    }

    #[test]
    fn ready_upstreams_serves_address_until_guard_drops() {
        let upstreams = Arc::new(ReadyUpstreams::default());
        assert_eq!(upstreams.get(42), None);
        {
            let _guard = upstreams.insert(42, "10.0.4.2:8080".into());
            assert_eq!(upstreams.get(42).as_deref(), Some("10.0.4.2:8080"));
            assert_eq!(upstreams.get(7), None);
        }
        assert_eq!(upstreams.get(42), None);
    }

    #[test]
    fn ready_guard_clears_even_when_post_ready_work_unwinds() {
        let upstreams = Arc::new(ReadyUpstreams::default());
        let cloned = Arc::clone(&upstreams);
        let outcome = std::panic::catch_unwind(move || {
            let _guard = cloned.insert(99, "10.0.4.9:8080".into());
            assert_eq!(cloned.get(99).as_deref(), Some("10.0.4.9:8080"));
            panic!("post-ready unwind");
        });
        assert!(outcome.is_err());
        assert_eq!(upstreams.get(99), None);
    }

    #[test]
    fn desired_socket_access_requires_root_and_caddy_group_for_group_access() {
        assert_eq!(
            desired_socket_access(true, Some(998)),
            (Some((0, 998)), 0o660)
        );
        assert_eq!(desired_socket_access(true, None), (Some((0, 0)), 0o600));
        assert_eq!(desired_socket_access(false, Some(998)), (None, 0o600));
        assert_eq!(desired_socket_access(false, None), (None, 0o600));
    }

    #[tokio::test]
    async fn bind_and_tighten_permissions_lock_down_wake_socket() {
        let dir = tempfile::tempdir().unwrap();
        let socket = dir.path().join("run/wake.sock");
        // Missing socket is a no-op.
        assert!(!tighten_permissions(&socket, "orbit-no-such-caddy-group").unwrap());

        let _listener =
            bind_for_group(socket.to_str().unwrap(), "orbit-no-such-caddy-group").unwrap();
        assert_eq!(
            std::fs::symlink_metadata(&socket).unwrap().mode() & 0o777,
            0o600
        );

        // Loosening permissions is repaired by tighten_permissions and then idempotent.
        std::fs::set_permissions(&socket, std::fs::Permissions::from_mode(0o666)).unwrap();
        assert!(tighten_permissions(&socket, "orbit-no-such-caddy-group").unwrap());
        assert_eq!(
            std::fs::symlink_metadata(&socket).unwrap().mode() & 0o777,
            0o600
        );
        assert!(!tighten_permissions(&socket, "orbit-no-such-caddy-group").unwrap());

        // Non-socket paths are refused instead of being chmod/chowned.
        let file = dir.path().join("not-a-socket");
        std::fs::write(&file, b"hello").unwrap();
        assert_eq!(
            tighten_permissions(&file, "orbit-no-such-caddy-group")
                .unwrap_err()
                .kind(),
            std::io::ErrorKind::InvalidInput
        );
    }
}
