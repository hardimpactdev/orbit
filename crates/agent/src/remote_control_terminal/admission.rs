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

/// When an order arrived. It may wait long for its turn, and what happened since outranks it.
#[derive(Debug, Clone, Copy)]
pub(super) struct Arrival {
    /// The bus connection it arrived on. An order that arrived on none, or on an earlier one, is stale.
    bus_epoch: Option<u64>,
    /// The drops before it. A later drop takes its peer out of the order.
    drops: u64,
}

/// The last drop of a peer.
struct Dropped {
    /// Its place among all drops, from 1.
    number: u64,
    /// The peer is refused until then, whatever an order says.
    until: Instant,
}

pub(super) struct Admission {
    /// Only grows: each disconnect starts another epoch.
    bus_epoch: u64,
    connected: bool,
    /// Rex's socket while the relay admits peers.
    open: Option<Arc<Path>>,
    /// The `allowed_peers` in force. Each peer's token is the parent of its streams' tokens.
    peers: HashMap<Ipv4Addr, CancellationToken>,
    /// Only grows: each drop takes the next number.
    drops: u64,
    /// Kept past the refusal: an order from before the drop may still wait for its turn. One entry for each address.
    dropped: HashMap<Ipv4Addr, Dropped>,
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
            drops: 0,
            dropped: HashMap::new(),
            report: Report::default(),
        }
    }

    pub(super) fn report(&self) -> Report {
        self.report.clone()
    }

    /// The arrival of an order that is here now.
    pub(super) fn arrival(&self) -> Arrival {
        Arrival {
            bus_epoch: self.connected.then_some(self.bus_epoch),
            drops: self.drops,
        }
    }

    pub(super) fn is_current(&self, arrival: Arrival) -> bool {
        arrival.bus_epoch == Some(self.bus_epoch)
    }

    /// Admits one connection of `peer`: Rex's socket, and the token that ends the stream. The token is registered when
    /// this returns, so a drop that follows ends the stream however far it got.
    pub(super) fn admit(&self, peer: Ipv4Addr) -> Option<(Arc<Path>, CancellationToken)> {
        let socket = self.open.as_ref()?;
        if self
            .dropped
            .get(&peer)
            .is_some_and(|dropped| dropped.until > Instant::now())
        {
            return None;
        }
        let streams = self.peers.get(&peer)?;
        Some((Arc::clone(socket), streams.child_token()))
    }

    /// Makes `allowed`, of the order that arrived at `arrival`, the peers in force, less those dropped since. A peer that
    /// stays keeps its streams; one that goes loses them.
    pub(super) fn allow(&mut self, arrival: Arrival, allowed: &[Ipv4Addr]) {
        let dropped = &self.dropped;
        let allowed = allowed.iter().copied().filter(|peer| {
            dropped
                .get(peer)
                .is_none_or(|dropped| dropped.number <= arrival.drops)
        });
        self.keep(&allowed.collect::<Vec<_>>());
    }

    fn keep(&mut self, allowed: &[Ipv4Addr]) {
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
        self.keep(&[]);
        self.report = Report {
            status: Some(status),
            digest: None,
        };
    }

    /// Admits the peers in force to `socket`, unless the order is stale: then only its status counts.
    pub(super) fn ready(
        &mut self,
        arrival: Arrival,
        socket: &Arc<Path>,
        allowed: &[Ipv4Addr],
        digest: String,
    ) {
        self.report.status = Some(Status::Ready);
        if self.is_current(arrival) {
            self.open = Some(Arc::clone(socket));
            // A drop since this order arrived took a peer out of it: what is in force is not the order.
            let whole = allowed.iter().all(|peer| self.peers.contains_key(peer));
            self.report.digest = whole.then_some(digest);
        }
    }

    /// Ends an order that serves nobody.
    pub(super) fn closed(&mut self, arrival: Arrival, status: Status, digest: String) {
        self.close(status);
        self.report.digest = self.is_current(arrival).then_some(digest);
    }

    /// Ends `peer`'s streams, takes it out of the peers in force and of every order that already arrived, and refuses it
    /// for [`DROP_REFUSAL_SECS`]. True when the order in force allowed it: the Hub must then send its order again, or a
    /// peer granted anew under the same digest would stay out for good.
    pub(super) fn drop_peer(&mut self, peer: Ipv4Addr) -> bool {
        self.drops += 1;
        self.dropped.insert(
            peer,
            Dropped {
                number: self.drops,
                until: Instant::now() + DROP_REFUSAL,
            },
        );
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
