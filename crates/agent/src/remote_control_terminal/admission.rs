//! Who may connect now, and which streams end when that changes. The relay holds one of these behind its one lock.

use std::{collections::HashMap, net::Ipv4Addr, path::Path, sync::Arc, time::Duration};

use orbit_proto::{
    remote_control::DROP_REFUSAL_SECS, state::NodeRemoteControlTerminalStatus as Status,
};
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

const DROP_REFUSAL: Duration = Duration::from_secs(DROP_REFUSAL_SECS.unsigned_abs());

/// What the agent reports of the Terminal: the two fields of [`orbit_proto::state::NodeState`].
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Report {
    /// None until the first order.
    pub status: Option<Status>,
    /// The order in force. None asks the Hub for one: before the first order, while one starts Rex, after the bus was
    /// away, and after a drop took a peer out of the order.
    pub digest: Option<String>,
}

/// The bus connection an order arrived on. An order that arrived on none, or on an earlier one, is stale.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct Epoch(Option<u64>);

pub(super) struct Admission {
    /// Only grows: each disconnect starts another epoch.
    bus_epoch: u64,
    connected: bool,
    /// Rex's socket while the relay admits peers.
    open: Option<Arc<Path>>,
    /// The `allowed_peers` in force. Each peer's token is the parent of its streams' tokens.
    peers: HashMap<Ipv4Addr, CancellationToken>,
    /// Dropped peers, each refused until its deadline whatever an order says.
    refused: HashMap<Ipv4Addr, Instant>,
    report: Report,
}

impl Admission {
    /// Unsynced: nobody is admitted until the first order. That order proves the bus is there.
    pub(super) fn unsynced() -> Self {
        Self {
            bus_epoch: 0,
            connected: true,
            open: None,
            peers: HashMap::new(),
            refused: HashMap::new(),
            report: Report::default(),
        }
    }

    pub(super) fn report(&self) -> Report {
        self.report.clone()
    }

    pub(super) fn epoch(&self) -> Epoch {
        Epoch(self.connected.then_some(self.bus_epoch))
    }

    pub(super) fn is_current(&self, epoch: Epoch) -> bool {
        epoch.0 == Some(self.bus_epoch)
    }

    /// Admits one connection of `peer`: Rex's socket, and the token that ends the stream. The token is registered when
    /// this returns, so a drop that follows ends the stream however far it got.
    pub(super) fn admit(&self, peer: Ipv4Addr) -> Option<(Arc<Path>, CancellationToken)> {
        let socket = self.open.as_ref()?;
        if self
            .refused
            .get(&peer)
            .is_some_and(|until| *until > Instant::now())
        {
            return None;
        }
        let streams = self.peers.get(&peer)?;
        Some((Arc::clone(socket), streams.child_token()))
    }

    /// Makes `allowed` the peers in force. A peer that stays keeps its streams; one that goes loses them.
    pub(super) fn allow(&mut self, allowed: &[Ipv4Addr]) {
        self.peers.retain(|peer, streams| {
            let stays = allowed.contains(peer);
            if !stays {
                streams.cancel();
            }
            stays
        });
        for peer in allowed {
            self.peers.entry(*peer).or_default();
        }
    }

    /// Admits nobody and ends every stream, while an order brings the Terminal to `status`.
    pub(super) fn close(&mut self, status: Status) {
        self.open = None;
        self.allow(&[]);
        self.report = Report {
            status: Some(status),
            digest: None,
        };
    }

    /// Admits the peers in force to `socket`, unless the order is stale: then only its status counts.
    pub(super) fn ready(
        &mut self,
        epoch: Epoch,
        socket: &Arc<Path>,
        allowed: &[Ipv4Addr],
        digest: String,
    ) {
        self.report.status = Some(Status::Ready);
        if self.is_current(epoch) {
            self.open = Some(Arc::clone(socket));
            // A drop while Rex started took a peer out of this order: what is in force is not the order.
            let whole = allowed.iter().all(|peer| self.peers.contains_key(peer));
            self.report.digest = whole.then_some(digest);
        }
    }

    /// Ends an order that serves nobody.
    pub(super) fn closed(&mut self, epoch: Epoch, status: Status, digest: String) {
        self.close(status);
        self.report.digest = self.is_current(epoch).then_some(digest);
    }

    /// Ends `peer`'s streams, takes it out of the peers in force and refuses it for [`DROP_REFUSAL_SECS`]. True when an
    /// order allowed it: the Hub must then send its order again, or a peer granted anew under the same digest would
    /// stay out for good.
    pub(super) fn drop_peer(&mut self, peer: Ipv4Addr) -> bool {
        let now = Instant::now();
        self.refused.retain(|_, until| *until > now);
        self.refused.insert(peer, now + DROP_REFUSAL);
        let Some(streams) = self.peers.remove(&peer) else {
            return false;
        };
        streams.cancel();
        self.report.digest = None;
        true
    }

    /// Admits nobody new and forgets the order. Open streams stay.
    pub(super) fn disconnected(&mut self) {
        self.bus_epoch += 1;
        self.connected = false;
        self.open = None;
        self.report.digest = None;
    }

    /// Stays closed: only an order that arrives from now on may open.
    pub(super) fn connected(&mut self) {
        self.connected = true;
    }
}
