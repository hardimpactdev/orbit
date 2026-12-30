//! The task clones around the orders: who owns their VMs, what the forwarder and the relay ask about them, and the passes that
//! put them right at startup and on a tick.

use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use orbit_agent::Uplink;
use orbit_proto::{ActionError, ask};
use tokio_util::sync::CancellationToken;

use super::context::MacContext;
use super::{ai_forwarder, config, host, vmpal};

/// How long the Hub may take to list its Instances.
const INVENTORY_WAIT: Duration = Duration::from_secs(3);

/// The clones as the Conn relay reaches them: through the host's forwards and `vmpal exec` as the `primary_user`.
pub(super) fn conn_guest(ctx: &MacContext) -> vmpal::SystemGuest {
    let primary_user = ctx.primary_user.clone();
    vmpal::guest(Path::new(&ctx.state_dir), move || {
        vmpal_run_as(primary_user.as_deref()).map_err(|e| e.message().to_owned())
    })
}

/// The uid VMPal commands run as: the `primary_user` under the root daemon, none in a developer's own run.
pub(super) fn vmpal_run_as(primary_user: Option<&str>) -> Result<Option<u32>, ActionError> {
    if !host::is_root() {
        return Ok(None);
    }
    host::primary_account(primary_user)
        .map(|user| Some(user.uid))
        .map_err(|err| ActionError::from_parts(err, None, Some("host".into())))
}

/// Reads a missing address only when the forwarder sees a shared-network request.
pub(super) fn clone_address(user: Option<&str>, id: u64) -> Option<std::net::IpAddr> {
    let uid = vmpal_run_as(user).ok()?;
    vmpal::clone_address(
        &vmpal::SystemHost::new(uid).capped(Duration::from_secs(3)),
        id,
    )
}

/// The Remote Control UDP relay's ownership evidence: a failed lookup stays distinct from a stopped clone.
pub(super) fn clone_ownership(user: Option<&str>, id: u64) -> vmpal::Ownership {
    match vmpal_run_as(user) {
        Ok(uid) => vmpal::clone_ownership(
            &vmpal::SystemHost::new(uid).capped(Duration::from_secs(3)),
            id,
        ),
        Err(error) => vmpal::Ownership::Unknown(error.to_string()),
    }
}

/// One best-effort pass before restoring clone identities, routes or accepting orders.
pub async fn reconcile_task_orphans(
    ctx: &Arc<MacContext>,
    uplink: &Uplink,
    shutdown: &CancellationToken,
) {
    let ctx = Arc::clone(ctx);
    let uplink = uplink.clone();
    let cancel = Arc::new(AtomicBool::new(false));
    let flag = Arc::clone(&cancel);
    let stop = shutdown.clone();
    let deadline = Instant::now() + Duration::from_secs(15);
    let mut worker = tokio::task::spawn_blocking(move || {
        let uid = vmpal_run_as(ctx.primary_user.as_deref()).map_err(|e| e.message().to_owned())?;
        let state = Path::new(&ctx.state_dir);
        let host = vmpal::SystemHost::with_cancel(uid, Some(flag));
        let sweep = vmpal::TaskSweep {
            host: &host,
            cancel: &stop,
            deadline,
            state_dir: state,
            routes: &ctx.routes,
            links: &ctx.links,
        };
        vmpal::reconcile_task_orphans(vmpal::try_exclusive()?, &sweep, &ctx.wire, |request| {
            tokio::runtime::Handle::current()
                .block_on(request_inventory(&uplink, request, &stop, deadline))
        })
    });
    let outcome = tokio::select! {
        result = &mut worker => result,
        () = shutdown.cancelled() => {
            cancel.store(true, Ordering::Release);
            let _ = worker.await;
            return;
        }
    };
    match outcome {
        Ok(Ok(removed)) if removed.is_empty() => {}
        Ok(Ok(removed)) => tracing::info!(?removed, "removed orphaned task VMs"),
        Ok(Err(err)) => tracing::warn!(%err, "task VM reconciliation incomplete"),
        Err(err) => tracing::warn!(%err, "task VM reconciliation worker failed"),
    }
}

/// The Hub's answer to `request`, an [`orbit_proto::instance_inventory::Request`], while the pass still has time.
async fn request_inventory(
    uplink: &Uplink,
    request: Vec<u8>,
    shutdown: &CancellationToken,
    deadline: Instant,
) -> Result<Vec<u8>, String> {
    let limit = INVENTORY_WAIT.min(deadline.saturating_duration_since(Instant::now()));
    tokio::select! {
        biased;
        () = shutdown.cancelled() => Err("cancelled".into()),
        reply = uplink.ask(ask::INSTANCES, request, limit) => reply
            .map(Vec::from)
            .map_err(|error| format!("Instance inventory unavailable: {error}")),
    }
}

/// Recover the VMPal inventory before taking orders.
pub async fn restore_ai_clones(
    ctx: &Arc<MacContext>,
    shutdown: &CancellationToken,
    client: orbit_ai_forwarder::CredentialClient,
) {
    let user = ctx.primary_user.clone();
    let dir = ctx.state_dir.clone();
    let cancel = Arc::new(AtomicBool::new(false));
    let flag = Arc::clone(&cancel);
    let mut list = tokio::task::spawn_blocking(move || {
        vmpal_run_as(user.as_deref())
            .map_err(|err| err.message().to_owned())
            .and_then(|uid| {
                ai_forwarder::restore(
                    Path::new(&dir),
                    &vmpal::SystemHost::with_cancel(uid, Some(flag)),
                    &config::nats_key_path(&dir),
                    &client,
                )
                .map_err(|err| err.to_string())
            })
    });
    let listed = tokio::select! {
        result = &mut list => result,
        () = shutdown.cancelled() => {
            // Dropping the blocking task would leave the CLI running until its two-minute timeout.
            cancel.store(true, Ordering::Release);
            let _ = list.await;
            return;
        }
    };
    match listed {
        Ok(Ok(())) => {}
        Ok(Err(err)) => {
            tracing::warn!(%err, "could not restore the VMPal clones for model forwarding")
        }
        Err(err) => tracing::warn!(%err, "listing the VMPal clones for model forwarding panicked"),
    }
}

/// Deletes the converge clones an earlier agent process left behind. A failure, or a Mac without VMPal, only logs.
/// Shutdown kills the running VMPal command and returns once it is gone.
pub async fn sweep_converge_orphans(ctx: &Arc<MacContext>, shutdown: &CancellationToken) {
    let user = ctx.primary_user.clone();
    let cancel = Arc::new(AtomicBool::new(false));
    let flag = Arc::clone(&cancel);
    let mut sweep = tokio::task::spawn_blocking(move || {
        vmpal_run_as(user.as_deref())
            .map_err(|err| err.message().to_owned())
            .and_then(|run_as| vmpal::sweep_converge_orphans(run_as, flag))
    });
    let outcome = tokio::select! {
        result = &mut sweep => result,
        () = shutdown.cancelled() => {
            // Dropping the blocking task would leave the CLI running until its two-minute timeout.
            cancel.store(true, Ordering::Release);
            let _ = sweep.await;
            return;
        }
    };
    match outcome {
        Ok(Ok(removed)) if removed.is_empty() => {}
        Ok(Ok(removed)) => tracing::info!(?removed, "removed leftover converge clones"),
        Ok(Err(err)) => tracing::warn!(%err, "could not sweep leftover converge clones"),
        Err(err) => tracing::warn!(%err, "sweeping leftover converge clones panicked"),
    }
}

/// Rechecks active private Conn routes against live tunnel evidence without waiting on VMPal operations or inventory.
pub async fn revalidate_conn_routes(ctx: &Arc<MacContext>) {
    let routes = Arc::clone(&ctx.routes);
    if let Err(err) = tokio::task::spawn_blocking(move || {
        vmpal::revalidate_routes(&routes);
    })
    .await
    {
        tracing::warn!(%err, "revalidating the Conn routes panicked");
    }
}

/// Publishes the private Conn routes of the clones this Mac's records trust, closes routes whose clone is gone, and
/// listens for the state link of every clone. Runs at startup and then on every tick, so a route whose guest or tunnel
/// is not up yet opens once it is, and a link listener a failed list at startup missed opens on a later tick.
pub async fn reconcile_conn_routes(ctx: &Arc<MacContext>) {
    revalidate_conn_routes(ctx).await;
    let ctx = Arc::clone(ctx);
    let outcome = tokio::task::spawn_blocking(move || {
        let run_as =
            vmpal_run_as(ctx.primary_user.as_deref()).map_err(|e| e.message().to_owned())?;
        vmpal::recover_routes(run_as, Path::new(&ctx.state_dir), &ctx.routes, &ctx.links)
    })
    .await;
    match outcome {
        Ok(Ok(_)) => {}
        Ok(Err(err)) => {
            tracing::warn!(%err, "could not list the VMPal clones for their Conn routes")
        }
        Err(err) => tracing::warn!(%err, "reconciling the Conn routes panicked"),
    }
}
