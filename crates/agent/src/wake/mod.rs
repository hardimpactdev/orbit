//! `wake.sock`: the agent wakes a sleeping Instance on this node when a visit arrives, without the Gateway.
//!
//! While an Instance sleeps its sites' upstream is `unix//run/<prefix>/wake.sock`
//! ([`crate::executor::instance::wake_socket`]), so Caddy proxies each visit here. [`server`] holds the visits and
//! shares one wake per Instance; [`Node`] runs that wake through the same power path as the Gateway's `instance.wake`
//! (resume, `instance.env`, web check, sites swapped back) and then tells the Gateway, which only records it.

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
use orbit_proto::{PowerNotice, PowerNoticeReply, PowerState, subject};

use crate::executor::Context;
use orbit_caddy as caddy;
use server::{Backend, Flavor, Target};

/// How long the Gateway may take to answer one notice.
const NOTICE_REPLY: Duration = Duration::from_secs(5);
/// The waits between the tries of a notice the Gateway did not take. Its idle check reads the sleeping set too, so a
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

    fn wake(&self, instance_id: u64) -> BoxFuture<'static, Result<String, String>> {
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
        async move {
            let (tx, rx) = tokio::sync::oneshot::channel::<Result<String, String>>();
            let mut tx = Some(tx);
            let local = Arc::clone(&ctx);
            // Run the full wake + Caddy upstream swap + post-wake reconciliation under `instance_lock`, releasing
            // held visits as soon as the container is awake and web-ready.
            tokio::spawn(async move {
                let notify_ctx = Arc::clone(&local);
                let finished = tokio::task::spawn_blocking(move || {
                    let outcome =
                        crate::executor::instance::wake_on_visit(&local, instance_id, |address| {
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
                    outcome
                })
                .await;
                drop(hold);
                if let Ok(Ok(Some(at))) = finished {
                    notify(&notify_ctx, instance_id, PowerState::Awake, at);
                }
            });
            rx.await
                .unwrap_or_else(|_| Err("instance.wake_failed: wake task stopped".into()))
        }
        .boxed()
    }
}

/// Reports a local power transition. The node-state snapshot also carries the current power.
pub(crate) fn notify(
    ctx: &Context,
    instance_id: u64,
    power: PowerState,
    observed_at: chrono::DateTime<chrono::Utc>,
) {
    if let Some(nats) = &ctx.nats {
        let subject = subject::power(&ctx.subject_prefix, &ctx.node);
        let notice = PowerNotice {
            instance_id,
            power,
            observed_at,
        };
        tokio::spawn(send_notice(nats.client.clone(), subject, notice));
    }
}

async fn send_notice(client: async_nats::Client, subject: String, notice: PowerNotice) {
    let Ok(payload) = serde_json::to_vec(&notice) else {
        return;
    };
    for wait in std::iter::once(Duration::ZERO).chain(NOTICE_RETRIES) {
        tokio::time::sleep(wait).await;
        let reply = tokio::time::timeout(
            NOTICE_REPLY,
            client.request(subject.clone(), payload.clone().into()),
        )
        .await;
        if let Ok(Ok(message)) = reply
            && serde_json::from_slice::<PowerNoticeReply>(&message.payload).is_ok_and(|r| r.ok)
        {
            return;
        }
    }
    tracing::warn!(
        instance = notice.instance_id,
        "the Gateway did not take the power notice"
    );
}

/// Binds `wake.sock` for Caddy's user: the folder is made when missing, a stale socket from an earlier agent goes.
pub fn bind(path: &str) -> std::io::Result<tokio::net::UnixListener> {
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
    let listener = tokio::net::UnixListener::bind(file)?;
    // Caddy runs as its own user. A visit to `wake.sock` can only wake an Instance, as a visit to its site can.
    std::fs::set_permissions(file, std::fs::Permissions::from_mode(0o666))?;
    Ok(listener)
}

/// Serves `wake.sock` for the node until the listener fails.
pub async fn run(ctx: Arc<Context>, settings: idle::Settings) -> anyhow::Result<()> {
    let path = crate::executor::instance::wake_socket(&ctx.roles);
    let listener = bind(&path)?;
    tracing::info!(socket = %path, "serving wake.sock");
    let waker = Arc::new(server::Waker::new(Arc::new(Node::new(Arc::clone(&ctx)))));
    tokio::select! {
        result = server::serve(listener, Arc::clone(&waker)) => result?,
        result = calendar::run(crate::executor::roles::caddy::node(&ctx.roles), waker) => result?,
        () = idle::run(Arc::clone(&ctx), settings) => {}
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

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
}
