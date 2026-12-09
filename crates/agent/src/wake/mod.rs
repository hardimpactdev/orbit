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

use std::sync::Arc;
use std::time::Duration;

use futures::FutureExt as _;
use futures::future::BoxFuture;
use orbit_proto::{PowerNotice, PowerNoticeReply, PowerState, subject};

use crate::executor::Context;
use orbit_caddy::{self as caddy, Dial};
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

/// The node: its Caddy state names the sites, its power path wakes the Instances.
pub struct Node {
    ctx: Arc<Context>,
}

impl Node {
    pub fn new(ctx: Arc<Context>) -> Self {
        Self { ctx }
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
        let ctx = Arc::clone(&self.ctx);
        async move {
            let local = Arc::clone(&ctx);
            let woke = tokio::task::spawn_blocking(move || {
                crate::executor::instance::wake_on_visit(&local, instance_id)
            })
            .await
            .map_err(|e| format!("instance.wake_failed: {e}"))??;
            if let Some(at) = woke {
                notify(&ctx, instance_id, PowerState::Awake, at);
            }
            upstream(&ctx, instance_id).await?.ok_or_else(|| {
                format!("instance.not_routed: Instance {instance_id} has no site on this node")
            })
        }
        .boxed()
    }
}

/// Where Instance `instance_id`'s visits go once it is awake: its development site's container, or its live release.
async fn upstream(ctx: &Context, instance_id: u64) -> Result<Option<String>, String> {
    let held = crate::executor::roles::caddy::node(&ctx.roles)
        .hold()
        .await?;
    let state = held.state();
    if let Some(live) = state.releases.get(&instance_id) {
        return Ok(Some(live.address.clone()));
    }
    Ok(state
        .sites
        .values()
        .filter(|s| s.instance() == Some(instance_id))
        .find_map(|s| s.upstream.as_deref().and_then(|u| Dial::from_url(u).ok()))
        .map(|dial| dial.address))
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
