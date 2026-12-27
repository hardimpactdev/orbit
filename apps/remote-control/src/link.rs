//! The guest's state-only connection to the host Orbit Agent. Viewer traffic stays on TCP.

use std::{io, net::Ipv4Addr, sync::Arc, time::Duration};

use orbit_proto::vm_link::{self, FrameError, LIVENESS_TIMEOUT, Message, PING_INTERVAL, VERSION};
use tokio::{
    io::{AsyncRead, AsyncWrite},
    sync::watch,
    time::{self, Instant},
};

use crate::{server::Service, watch::Snapshot};

#[cfg(target_os = "macos")]
mod macos;
mod readiness;

#[cfg(test)]
mod tests;

#[derive(Clone, Copy, Default, PartialEq, Eq)]
struct Status {
    ip: Option<Ipv4Addr>,
    ready: bool,
}

impl From<Status> for Message {
    fn from(status: Status) -> Self {
        Self::Status {
            ip: status.ip,
            remote_control_ready: status.ready,
        }
    }
}

/// The listener is already bound. A failed monitor or an absent host must never stop HTTP.
#[cfg(target_os = "macos")]
pub async fn start(service: Arc<Service>) {
    serve(service, macos::connect).await;
}

pub(crate) async fn serve<S: AsyncRead + AsyncWrite>(
    service: Arc<Service>,
    connect: impl AsyncFnMut() -> io::Result<S>,
) {
    let mut snapshot = service.snapshot.clone();
    if snapshot.wait_for(|s| s.instance.is_ok()).await.is_err() {
        return;
    }
    let (tx, status) = watch::channel(Status::default());
    #[cfg(target_os = "macos")]
    let _network = macos::watch_ipv4(tx.clone()).await;
    let mut helper = readiness::Helper::new(service.hub.clone(), snapshot.clone());
    helper.refresh(&tx).await;
    tokio::select! {
        () = helper.follow(tx) => {}
        () = run(snapshot, status, connect) => {}
    }
}

/// An identity change cancels even a pending connect, blocked write or retry delay.
async fn run<S: AsyncRead + AsyncWrite>(
    mut snapshot: watch::Receiver<Snapshot>,
    mut status: watch::Receiver<Status>,
    mut connect: impl AsyncFnMut() -> io::Result<S>,
) {
    loop {
        let Some(id) = snapshot
            .wait_for(|s| s.instance.is_ok())
            .await
            .ok()
            .and_then(|s| s.instance.as_ref().ok().copied())
        else {
            return;
        };
        tokio::select! {
            biased;
            _ = snapshot.wait_for(|s| s.instance.as_ref().ok() != Some(&id)) => {}
            () = maintain(id, &mut status, &mut connect) => {}
        }
    }
}

async fn maintain<S: AsyncRead + AsyncWrite>(
    id: u64,
    status: &mut watch::Receiver<Status>,
    connect: &mut impl AsyncFnMut() -> io::Result<S>,
) {
    const BACKOFF: [u64; 4] = [1, 2, 5, 10];
    let mut failures = 0;
    loop {
        let mut confirmed = false;
        match time::timeout(LIVENESS_TIMEOUT, connect()).await {
            Ok(Ok(stream)) => {
                if let Err(error) = session(stream, id, status, &mut confirmed).await {
                    crate::log!("remote-control: VM link closed: {error}");
                }
            }
            Ok(Err(error)) => crate::log!("remote-control: VM link connect: {error}"),
            Err(_) => crate::log!("remote-control: VM link connect timed out"),
        }
        // A forwarder can accept and immediately close when the Orbit Agent is down.
        if confirmed {
            failures = 0;
        }
        time::sleep(Duration::from_secs(BACKOFF[failures])).await;
        failures = (failures + 1).min(BACKOFF.len() - 1);
    }
}

async fn session<S: AsyncRead + AsyncWrite>(
    stream: S,
    instance_id: u64,
    status: &mut watch::Receiver<Status>,
    confirmed: &mut bool,
) -> Result<(), FrameError> {
    let (mut reader, mut writer) = tokio::io::split(stream);
    let start = Instant::now();
    let mut deadline = start + LIVENESS_TIMEOUT;
    let mut ping = time::interval_at(start + PING_INTERVAL, PING_INTERVAL);
    ping.set_missed_tick_behavior(time::MissedTickBehavior::Skip);
    let hello = Message::Hello {
        instance_id,
        version: VERSION,
    };
    send(&mut writer, hello, deadline).await?;
    let mut sent = *status.borrow_and_update();
    send(&mut writer, sent.into(), deadline).await?;

    loop {
        // read_exact is not cancellation safe. Keep a partial frame across ticks and status changes.
        let frame = vm_link::read(&mut reader);
        tokio::pin!(frame);
        loop {
            tokio::select! {
                biased;
                () = time::sleep_until(deadline) => return Err(io::Error::from(io::ErrorKind::TimedOut).into()),
                _ = ping.tick() => send(&mut writer, Message::Ping, deadline).await?,
                Ok(()) = status.changed() => {
                    let next = *status.borrow_and_update();
                    if next != sent {
                        send(&mut writer, next.into(), deadline).await?;
                        sent = next;
                    }
                }
                message = &mut frame => {
                    match message? {
                        Message::Ping => send(&mut writer, Message::Pong, deadline).await?,
                        Message::Pong => {
                            deadline = Instant::now() + LIVENESS_TIMEOUT;
                            if !*confirmed {
                                crate::log!("remote-control: VM link confirmed for instance {instance_id}");
                                *confirmed = true;
                            }
                        }
                        _ => return Err(io::Error::other("unexpected VM link message").into()),
                    }
                    break;
                }
            }
        }
    }
}

async fn send(
    writer: &mut (impl AsyncWrite + Unpin),
    message: Message,
    deadline: Instant,
) -> Result<(), FrameError> {
    time::timeout_at(deadline, vm_link::write(writer, &message))
        .await
        .map_err(io::Error::from)?
}
