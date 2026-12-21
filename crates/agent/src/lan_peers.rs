//! Event-driven Cluster LAN WireGuard peer selection.
//!
//! No periodic scan runs here: probing runs once at agent startup (after boot `wireguard-up`
//! brought up the hub tunnel), whenever a new `node.wireguard_converge` completes, and whenever the
//! Linux kernel reports an IPv4 address or route change over rtnetlink (`RTNLGRP_IPV4_IFADDR` /
//! `RTNLGRP_IPV4_ROUTE`). Each probe arms at most one short one-shot deadline
//! ([`orbit_agent_vpn::LAN_PROBE_DEADLINE`]) to promote handshaking peers to `/32` and remove peers
//! that did not handshake so traffic stays on the hub.

use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use orbit_agent_vpn::{Host, LAN_PROBE_DEADLINE, ProbeOutcome, RouteMonitor};
use tokio::io::unix::AsyncFd;
use tokio::sync::{Notify, mpsc};
use tokio::time::{Instant, sleep_until};

use crate::executor::roles::Settings;

/// Runs the event-driven LAN peer controller for this node's WireGuard interface.
pub async fn run(roles: Settings, converge_trigger: Arc<Notify>, state_changed: Arc<Notify>) {
    let host = Host::system(roles.wireguard_interface(), &roles.prefix);
    let role_marks = roles.role_marks();
    let is_hub_node = move || Path::new(&format!("{role_marks}/vpn")).exists();

    let (net_tx, net_rx) = mpsc::channel::<()>(1);
    let monitor_task = match RouteMonitor::open() {
        // SAFETY: `RouteMonitor` holds an exclusively owned `OwnedFd` (`SOCK_NONBLOCK`) that stays
        // open for the full lifetime of the `AsyncFd` wrapper.
        Ok(monitor) => match unsafe { AsyncFd::register(monitor) } {
            Ok(fd) => {
                let host = host.clone();
                Some(tokio::spawn(watch_netlink(fd, host, net_tx)))
            }
            Err(err) => {
                tracing::warn!(%err, "could not register netlink route monitor with async runtime");
                None
            }
        },
        Err(err) => {
            tracing::warn!(%err, "could not subscribe to IPv4 netlink events for WireGuard LAN peers");
            None
        }
    };

    let probe_host = host.clone();
    let settle_host = host;
    let is_hub_probe = is_hub_node.clone();
    let is_hub_settle = is_hub_node;

    run_loop(
        converge_trigger,
        net_rx,
        state_changed,
        LAN_PROBE_DEADLINE,
        move || {
            let host = probe_host.clone();
            let is_hub = is_hub_probe.clone();
            async move {
                if is_hub() {
                    return Ok(ProbeOutcome::Idle);
                }
                tokio::task::spawn_blocking(move || orbit_agent_vpn::probe_lan_peers(&host))
                    .await
                    .map_err(|err| format!("LAN peer probe task failed: {err}"))?
            }
        },
        move || {
            let host = settle_host.clone();
            let is_hub = is_hub_settle.clone();
            async move {
                if is_hub() {
                    return Ok(false);
                }
                tokio::task::spawn_blocking(move || orbit_agent_vpn::settle_lan_peers(&host))
                    .await
                    .map_err(|err| format!("LAN peer settle task failed: {err}"))?
            }
        },
    )
    .await;

    if let Some(task) = monitor_task {
        task.abort();
    }
}

/// Reads `RTNLGRP_IPV4_IFADDR` and `RTNLGRP_IPV4_ROUTE` datagrams from the kernel without polling
/// and signals `events` whenever an IPv4 address or route changed on a non-WireGuard interface.
async fn watch_netlink(fd: AsyncFd<RouteMonitor>, host: Host, events: mpsc::Sender<()>) {
    loop {
        let Ok(mut guard) = fd.readable().await else {
            return;
        };
        let ignore_ifindex = host
            .kernel
            .link(&host.interface)
            .ok()
            .flatten()
            .map(|link| link.index);
        let mut relevant = false;
        loop {
            match guard.try_io(|inner| inner.get_ref().recv_relevant(ignore_ifindex)) {
                Ok(Ok(hit)) => relevant |= hit,
                Ok(Err(err)) => {
                    tracing::warn!(%err, "read IPv4 netlink event for WireGuard LAN peers");
                    break;
                }
                Err(_would_block) => break,
            }
        }
        if relevant {
            // Bounded capacity 1 coalesces rapid bursts while never dropping a pending wakeup.
            let _ = events.try_send(());
        }
    }
}

/// Event-driven probe/settle state machine, parameterized for deterministic tests.
async fn run_loop<P, PFut, S, SFut>(
    converge_trigger: Arc<Notify>,
    mut netlink_events: mpsc::Receiver<()>,
    state_changed: Arc<Notify>,
    deadline: Duration,
    mut probe: P,
    mut settle: S,
) where
    P: FnMut() -> PFut,
    PFut: Future<Output = Result<ProbeOutcome, String>>,
    S: FnMut() -> SFut,
    SFut: Future<Output = Result<bool, String>>,
{
    // One startup probe restores LAN peer selection after boot (`wireguard-up` brings up only the
    // hub peer) or an agent restart.
    let mut settle_at: Option<Instant> = match probe().await {
        Ok(ProbeOutcome::NeedsSettle) => Some(Instant::now() + deadline),
        Ok(ProbeOutcome::Idle | ProbeOutcome::Settled) => None,
        Err(error) => {
            tracing::warn!(%error, "initial WireGuard LAN peer probe failed");
            None
        }
    };
    let mut recheck_after_settle = false;

    loop {
        tokio::select! {
            () = converge_trigger.notified() => {
                recheck_after_settle = false;
                match probe().await {
                    Ok(ProbeOutcome::NeedsSettle) => {
                        settle_at = Some(Instant::now() + deadline);
                    }
                    Ok(ProbeOutcome::Idle | ProbeOutcome::Settled) => {
                        settle_at = None;
                    }
                    Err(error) => {
                        tracing::warn!(%error, "WireGuard LAN peer probe after converge failed");
                    }
                }
                state_changed.notify_one();
            }
            event = netlink_events.recv() => {
                if event.is_none() {
                    // Sender dropped (only in tests shutting down the loop): flush any armed
                    // one-shot settle, then exit cleanly.
                    if let Some(at) = settle_at.take() {
                        sleep_until(at).await;
                        if let Ok(changed) = settle().await && changed {
                            state_changed.notify_one();
                        }
                    }
                    return;
                }
                // Always run `probe` immediately on a network event so any promoted LAN peer whose
                // endpoint route disappeared or changed is demoted to empty AllowedIPs straight
                // away (routing back to the hub without waiting for another peer's settle window).
                match probe().await {
                    Ok(ProbeOutcome::NeedsSettle) => {
                        if settle_at.is_none() {
                            settle_at = Some(Instant::now() + deadline);
                        } else {
                            // Keep the existing settle deadline from starving on route bursts, and
                            // run one follow-up probe/settle pass afterwards so any newly demoted
                            // peer still gets a full probe window.
                            recheck_after_settle = true;
                        }
                        state_changed.notify_one();
                    }
                    Ok(ProbeOutcome::Idle | ProbeOutcome::Settled) => {}
                    Err(error) => {
                        tracing::warn!(%error, "WireGuard LAN peer probe after network change failed");
                    }
                }
            }
            () = async {
                match settle_at {
                    Some(at) => sleep_until(at).await,
                    None => std::future::pending().await,
                }
            } => {
                settle_at = None;
                match settle().await {
                    Ok(changed) => {
                        if changed {
                            state_changed.notify_one();
                        }
                    }
                    Err(error) => {
                        tracing::warn!(%error, "WireGuard LAN peer settle failed");
                    }
                }
                if recheck_after_settle {
                    recheck_after_settle = false;
                    match probe().await {
                        Ok(ProbeOutcome::NeedsSettle) => {
                            settle_at = Some(Instant::now() + deadline);
                            state_changed.notify_one();
                        }
                        Ok(ProbeOutcome::Idle | ProbeOutcome::Settled) => {}
                        Err(error) => {
                            tracing::warn!(%error, "follow-up WireGuard LAN peer probe failed");
                        }
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[tokio::test(start_paused = true)]
    async fn converge_and_netlink_triggers_run_one_shot_settle_with_no_periodic_loop() {
        let converge = Arc::new(Notify::new());
        let state_changed = Arc::new(Notify::new());
        let (net_tx, net_rx) = mpsc::channel(1);
        let probes = Arc::new(AtomicUsize::new(0));
        let settles = Arc::new(AtomicUsize::new(0));

        let probes_c = Arc::clone(&probes);
        let settles_c = Arc::clone(&settles);
        let handle = tokio::spawn(run_loop(
            Arc::clone(&converge),
            net_rx,
            Arc::clone(&state_changed),
            Duration::from_secs(10),
            move || {
                let n = probes_c.fetch_add(1, Ordering::SeqCst);
                async move {
                    // Startup probe: idle (no lan_peers yet). Subsequent probes need settle.
                    Ok(if n == 0 {
                        ProbeOutcome::Idle
                    } else {
                        ProbeOutcome::NeedsSettle
                    })
                }
            },
            move || {
                settles_c.fetch_add(1, Ordering::SeqCst);
                async { Ok(true) }
            },
        ));

        // Let startup probe complete; advancing an hour with no triggers must do zero work.
        tokio::task::yield_now().await;
        assert_eq!(probes.load(Ordering::SeqCst), 1);
        assert_eq!(settles.load(Ordering::SeqCst), 0);
        tokio::time::advance(Duration::from_secs(3600)).await;
        tokio::task::yield_now().await;
        assert_eq!(probes.load(Ordering::SeqCst), 1);
        assert_eq!(settles.load(Ordering::SeqCst), 0);

        // Trigger 1: node.wireguard_converge -> probe now, one-shot settle at +10s.
        converge.notify_one();
        tokio::task::yield_now().await;
        assert_eq!(probes.load(Ordering::SeqCst), 2);
        assert_eq!(settles.load(Ordering::SeqCst), 0);

        tokio::time::advance(Duration::from_secs(9)).await;
        tokio::task::yield_now().await;
        assert_eq!(settles.load(Ordering::SeqCst), 0);

        tokio::time::advance(Duration::from_secs(1)).await;
        tokio::task::yield_now().await;
        assert_eq!(settles.load(Ordering::SeqCst), 1);

        // Idle again: advancing another hour does nothing.
        tokio::time::advance(Duration::from_secs(3600)).await;
        tokio::task::yield_now().await;
        assert_eq!(probes.load(Ordering::SeqCst), 2);
        assert_eq!(settles.load(Ordering::SeqCst), 1);

        // Trigger 2: netlink IPv4 address/route event -> probe now, one-shot settle at +10s.
        net_tx.send(()).await.unwrap();
        tokio::task::yield_now().await;
        assert_eq!(probes.load(Ordering::SeqCst), 3);
        assert_eq!(settles.load(Ordering::SeqCst), 1);

        tokio::time::advance(Duration::from_secs(10)).await;
        tokio::task::yield_now().await;
        assert_eq!(settles.load(Ordering::SeqCst), 2);

        drop(net_tx);
        handle.await.unwrap();
    }

    #[tokio::test(start_paused = true)]
    async fn startup_and_netlink_events_preserve_switched_hub_peer() {
        use orbit_agent_vpn::fixture::{Fixture, other_public};
        use orbit_agent_vpn::handoff;
        use orbit_agent_vpn::kernel::KernelWg;
        use serde_json::json;

        const HUB_1: &str = "HHHHHHHHHHHHHHHHHHHHHHHHHHHHHHHHHHHHHHHHHHA=";
        const HUB_2: &str = "DDDDDDDDDDDDDDDDDDDDDDDDDDDDDDDDDDDDDDDDDDA=";

        let f = Fixture::new("orbit");
        let params = json!({
            "address": "10.6.0.5/24",
            "listen_port": 51820,
            "hub": {"public_key": HUB_1, "endpoint": "vpn.example.net:51820", "allowed_ips": "10.6.0.0/24"},
            "lan_peers": [{
                "name": "sabre",
                "public_key": other_public(),
                "endpoint": "192.168.6.20:51820",
                "allowed_ips": "10.6.0.6/32"
            }],
            "dns": null
        });
        let input = orbit_agent_vpn::parse_peer(&params).unwrap();
        orbit_agent_vpn::converge_peer(&f.host, &input, &params).unwrap();

        let prior = handoff::snapshot(&f.host).unwrap();
        let switched =
            handoff::render_peer_switch(&f.host, &prior, "203.0.113.9:51820", HUB_2).unwrap();
        handoff::apply_switch(&f.host, &switched).unwrap();
        f.kernel.clear_log();

        let converge = Arc::new(Notify::new());
        let state_changed = Arc::new(Notify::new());
        let (net_tx, net_rx) = mpsc::channel(1);
        let probe_host = f.host.clone();
        let settle_host = f.host.clone();
        let handle = tokio::spawn(run_loop(
            Arc::clone(&converge),
            net_rx,
            Arc::clone(&state_changed),
            Duration::from_secs(10),
            move || {
                let host = probe_host.clone();
                async move { orbit_agent_vpn::probe_lan_peers(&host) }
            },
            move || {
                let host = settle_host.clone();
                async move { orbit_agent_vpn::settle_lan_peers(&host) }
            },
        ));

        // Startup probe runs; then a netlink event arrives. Neither may disturb H2.
        tokio::task::yield_now().await;
        net_tx.send(()).await.unwrap();
        tokio::task::yield_now().await;
        tokio::time::advance(Duration::from_secs(15)).await;
        tokio::task::yield_now().await;

        drop(net_tx);
        handle.await.unwrap();

        assert!(
            f.kernel.log().is_empty(),
            "startup and netlink events must not touch H2: {:?}",
            f.kernel.log()
        );
        let device = f.kernel.device("orbit").unwrap().unwrap();
        assert_eq!(device.peers.len(), 1);
        assert_eq!(
            f.live_peers(),
            vec![(HUB_2.to_owned(), "10.6.0.0/24".to_owned())]
        );
    }

    #[tokio::test(start_paused = true)]
    async fn netlink_event_during_pending_settle_still_probes_immediately() {
        let converge = Arc::new(Notify::new());
        let state_changed = Arc::new(Notify::new());
        let (net_tx, net_rx) = mpsc::channel(1);
        let probes = Arc::new(AtomicUsize::new(0));
        let settles = Arc::new(AtomicUsize::new(0));

        let probes_c = Arc::clone(&probes);
        let settles_c = Arc::clone(&settles);
        let handle = tokio::spawn(run_loop(
            Arc::clone(&converge),
            net_rx,
            Arc::clone(&state_changed),
            Duration::from_secs(10),
            move || {
                let n = probes_c.fetch_add(1, Ordering::SeqCst);
                async move {
                    Ok(if n < 2 {
                        ProbeOutcome::NeedsSettle
                    } else {
                        ProbeOutcome::Settled
                    })
                }
            },
            move || {
                settles_c.fetch_add(1, Ordering::SeqCst);
                async { Ok(true) }
            },
        ));

        // Startup arms a 10 s settle deadline.
        tokio::task::yield_now().await;
        assert_eq!(probes.load(Ordering::SeqCst), 1);

        // Netlink event at +2 s must run `probe` immediately (e.g. to demote a route-less peer)
        // without waiting 8 s for the pending settle.
        tokio::time::advance(Duration::from_secs(2)).await;
        net_tx.send(()).await.unwrap();
        tokio::task::yield_now().await;
        assert_eq!(probes.load(Ordering::SeqCst), 2);
        assert_eq!(settles.load(Ordering::SeqCst), 0);

        // Original settle fires on schedule at +10 s, followed by the queued follow-up probe.
        tokio::time::advance(Duration::from_secs(8)).await;
        tokio::task::yield_now().await;
        assert_eq!(settles.load(Ordering::SeqCst), 1);
        assert_eq!(probes.load(Ordering::SeqCst), 3);

        drop(net_tx);
        handle.await.unwrap();
    }
}
