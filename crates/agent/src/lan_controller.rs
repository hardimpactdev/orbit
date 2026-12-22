//! Event-driven LAN peer selection shared by platform tunnel adapters.

use std::sync::Arc;
use std::time::Duration;

use orbit_proto::lan_route::{ProbeOutcome, SettleOutcome};
use tokio::sync::{Notify, mpsc};
use tokio::time::{Instant, sleep_until};
use tokio_util::sync::CancellationToken;

/// Event-driven probe/settle state machine, parameterized for deterministic tests.
pub async fn run<P, PFut, S, SFut>(
    order_trigger: Arc<Notify>,
    mut network_events: mpsc::Receiver<()>,
    state_changed: Arc<Notify>,
    shutdown: CancellationToken,
    deadline: Duration,
    mut probe: P,
    mut settle: S,
) where
    P: FnMut() -> PFut,
    PFut: Future<Output = Result<ProbeOutcome, String>>,
    S: FnMut() -> SFut,
    SFut: Future<Output = Result<SettleOutcome, String>>,
{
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
            () = shutdown.cancelled() => return,
            () = order_trigger.notified() => {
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
            event = network_events.recv() => {
                if event.is_none() {
                    // Drain a pending settle on input closure unless shutdown cancels it.
                    if let Some(at) = settle_at {
                        tokio::select! {
                            () = shutdown.cancelled() => return,
                            () = sleep_until(at) => {
                                if let Ok(SettleOutcome::Changed | SettleOutcome::Reprobing) = settle().await {
                                    state_changed.notify_one();
                                }
                            }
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
                    }
                    Ok(ProbeOutcome::Idle | ProbeOutcome::Settled) => {}
                    Err(error) => {
                        tracing::warn!(%error, "WireGuard LAN peer probe after network change failed");
                    }
                }
                state_changed.notify_one();
            }
            () = async {
                match settle_at {
                    Some(at) => sleep_until(at).await,
                    None => std::future::pending().await,
                }
            } => {
                settle_at = None;
                match settle().await {
                    Ok(SettleOutcome::Reprobing) => {
                        recheck_after_settle = false;
                        settle_at = Some(Instant::now() + deadline);
                        state_changed.notify_one();
                    }
                    Ok(SettleOutcome::Changed) => state_changed.notify_one(),
                    Ok(SettleOutcome::Unchanged) => {}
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

    #[tokio::test(start_paused = true)]
    async fn lan_controller_reprobing_arms_one_new_deadline() {
        let (_tx, rx) = mpsc::channel(1);
        let stop = CancellationToken::new();
        let (events, mut settled) = mpsc::unbounded_channel();
        let mut outcomes = [SettleOutcome::Reprobing, SettleOutcome::Changed].into_iter();
        let deadline = Duration::from_secs(10);
        let start = Instant::now();
        let task = tokio::spawn(run(
            Arc::default(),
            rx,
            Arc::default(),
            stop.clone(),
            deadline,
            || async { Ok(ProbeOutcome::NeedsSettle) },
            move || {
                events.send(Instant::now()).unwrap();
                std::future::ready(Ok(outcomes.next().unwrap()))
            },
        ));
        for n in 1..=2 {
            assert_eq!(settled.recv().await, Some(start + deadline * n));
        }
        tokio::time::advance(deadline * 10).await;
        tokio::task::yield_now().await;
        stop.cancel();
        task.await.unwrap();
        assert_eq!(settled.recv().await, None);
    }

    #[tokio::test(start_paused = true)]
    async fn lan_controller_shutdown_cancels_pending_settle() {
        let (tx, rx) = mpsc::channel(1);
        let stop = CancellationToken::new();
        let task = tokio::spawn(run(
            Arc::default(),
            rx,
            Arc::default(),
            stop.clone(),
            Duration::from_secs(10),
            || async { Ok(ProbeOutcome::NeedsSettle) },
            || async { panic!("unexpected settle after shutdown") },
        ));
        drop(tx);
        tokio::task::yield_now().await;
        stop.cancel();
        task.await.unwrap();
    }
}
