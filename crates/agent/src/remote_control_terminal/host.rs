//! What the platforms share around the relay: the orders they read, the bus events they hand over and how they tell that
//! Rex answers.

use std::{
    fs, io,
    os::unix::fs::{FileTypeExt as _, MetadataExt as _},
    path::{Path, PathBuf},
    time::Duration,
};

use orbit_proto::{
    ActionError, remote_control::RemoteControlTerminalOrder,
    state::NodeRemoteControlTerminalStatus as Status,
};
use serde::de::DeserializeOwned;
use serde_json::Value;
use tokio::{
    net::UnixStream,
    time::{Instant, sleep, timeout, timeout_at},
};

use super::{Relay, Report, RexService, lock};

/// How long Rex may take from its start until it answers on its socket.
pub(super) const PROBE_LIMIT: Duration = Duration::from_secs(10);
pub(super) const PROBE_RETRY: Duration = Duration::from_millis(100);
/// How long one connection to Rex's socket may take. The kernel answers for a Rex that listens, however busy it is.
const DIAL_LIMIT: Duration = Duration::from_secs(2);

/// The longest reason of a failed command that an error keeps, in characters.
const REASON: usize = 300;

/// Reads an action's params, which are an object: serde would take the fields of a struct from a list too. The error
/// leaves out serde's reason, which quotes the params.
///
/// # Errors
/// `remote_control.params_invalid`, with `wanted` as its message.
pub fn read<T: DeserializeOwned>(params: &Value, wanted: &str) -> Result<T, ActionError> {
    let read = params.is_object().then(|| T::deserialize(params).ok());
    read.flatten()
        .ok_or_else(|| ActionError::coded("remote_control.params_invalid", wanted))
}

/// The order in the params of [`orbit_proto::action::REMOTE_CONTROL_TERMINAL_CONVERGE`].
///
/// # Errors
/// `remote_control.params_invalid`.
pub fn read_order(params: &Value) -> Result<RemoteControlTerminalOrder, ActionError> {
    let wanted = "a Terminal order takes enabled, login_user, listen_ip and allowed_peers";
    read(params, wanted)
}

/// Applies `order` as [`Relay::apply`] does. The relay takes an order for the account and address it serves as already
/// done, and only changes its peers. That comes first here too, so whoever lost access is out at once. Then Rex must
/// still answer: one that ended starts again behind a closed relay, or the order ends as failed.
///
/// The order arrives with this call, not with the first poll.
pub fn converge<S: RexService>(
    relay: &Relay<S>,
    order: RemoteControlTerminalOrder,
) -> impl Future<Output = Report> + Send + '_ {
    let arrival = lock(&relay.admission).arrival();
    let enabled = order.enabled;
    let apply = relay.apply(order.clone());
    let again = relay.apply(order);
    async move {
        // No other order comes between the parts of this one.
        let _converging = relay.converging.lock().await;
        let served = relay.report().status == Some(Status::Ready);
        let report = apply.await;
        if !(enabled && served && report.status == Some(Status::Ready))
            || relay.service.is_healthy().await
        {
            return relay.report();
        }
        let mut turn = relay.turn.lock().await;
        {
            let mut admission = lock(&relay.admission);
            // Without the bus the order could not open again what this closes.
            if !admission.is_current(arrival) {
                return admission.report();
            }
            admission.close(Status::Starting);
        }
        tracing::warn!("Rex no longer answers; starting it again");
        if let Some(mut serving) = turn.serving.take() {
            serving.accepting.shutdown().await;
        }
        drop(turn);
        again.await
    }
}

/// Tells the relay when the agent's connection to its Hub comes and goes, whichever way that is.
pub fn on_connection<S: RexService>(relay: &Relay<S>, connected: bool) {
    if connected {
        relay.bus_connected();
    } else {
        relay.bus_disconnected();
    }
}

/// [`on_connection`] for an agent whose Hub is on NATS.
pub fn on_bus_event<S: RexService>(relay: &Relay<S>, event: &async_nats::Event) {
    match event {
        async_nats::Event::Connected => on_connection(relay, true),
        async_nats::Event::Disconnected | async_nats::Event::Closed => on_connection(relay, false),
        _ => {}
    }
}

/// Opens a connection to Rex's socket and closes it: the `dial` of [`connect`] outside tests.
///
/// # Errors
/// Why Rex does not answer there.
pub async fn dial(socket: PathBuf) -> io::Result<()> {
    UnixStream::connect(socket).await.map(drop)
}

/// Connects to Rex once, with `dial`. Only a socket that `owner` alone may open counts, and only an answer within
/// [`DIAL_LIMIT`]: orders wait for this one.
///
/// # Errors
/// Why Rex does not answer there, or that its socket is open to others.
pub async fn connect<D: Future<Output = io::Result<()>>>(
    socket: &Path,
    owner: u32,
    dial: impl FnOnce(PathBuf) -> D,
) -> io::Result<()> {
    let meta = fs::symlink_metadata(socket)?;
    if !meta.file_type().is_socket() || meta.uid() != owner || meta.mode() & 0o777 != 0o600 {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "Rex's socket is not private to its account",
        ));
    }
    timeout(DIAL_LIMIT, dial(socket.into())).await?
}

/// Waits until [`connect`] succeeds: a service manager counts Rex as started before it listens.
///
/// # Errors
/// As the last [`connect`], once Rex had its time.
pub async fn wait_for_socket<D: Future<Output = io::Result<()>>>(
    socket: &Path,
    owner: u32,
    dial: impl Fn(PathBuf) -> D,
) -> io::Result<()> {
    let deadline = Instant::now() + PROBE_LIMIT;
    loop {
        let refused = match timeout_at(deadline, connect(socket, owner, &dial)).await {
            Ok(Ok(())) => return Ok(()),
            Ok(Err(refused)) => refused,
            Err(late) => late.into(),
        };
        if Instant::now() + PROBE_RETRY >= deadline {
            return Err(refused);
        }
        sleep(PROBE_RETRY).await;
    }
}

/// What a failed command printed, fit for an error: one line without credentials, cut short.
#[must_use]
pub fn reason(printed: &str) -> String {
    let printed = orbit_redact::redact_credentials(printed);
    let words: Vec<_> = printed.split_whitespace().collect();
    words.join(" ").chars().take(REASON).collect()
}
