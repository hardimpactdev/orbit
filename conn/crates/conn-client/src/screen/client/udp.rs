//! Reorder within a decoder record, retaining packets that beat its WebSocket
//! barrier. A frame gap blocks every dependent frame until repair or an IDR.

use std::{collections::BTreeMap, net::SocketAddr, time::Duration};

use bytes::Bytes;
use screen_transport::{BIND_BYTES, Barrier, Feedback, Frame, Offer, PAYLOAD, Packet};
use tokio::{net::UdpSocket, time::Instant};

use super::{ScreenClientEvent, ScreenServerMessage, ScreenTag};

/// How long the frame that blocks the stream may go without a new fragment before only a
/// keyframe can move the stream on. A large keyframe that keeps arriving never times out.
const REPAIR: Duration = Duration::from_millis(120);
/// A fragment or frame skipped while later ones arrived is lost or reordered: ask soon.
const NACK_DELAY: Duration = Duration::from_millis(8);
/// The fragments after the newest one received may simply still be in flight. Ask for them
/// only once the frame has gone this long without a new fragment.
const TAIL_DELAY: Duration = Duration::from_millis(40);
const NACK_RETRY: Duration = Duration::from_millis(22);
const REPORT: Duration = Duration::from_millis(125);
/// The bind datagram goes again at these times after the first, until the service answers.
const BIND_RETRIES: [Duration; 2] = [Duration::from_millis(30), Duration::from_millis(80)];
pub(super) const MAX_PENDING: usize = 32;
/// Charged by allocated capacity, so sparse, duplicate or malformed fragments cannot hold
/// more memory than this.
pub(super) const MAX_BUFFER: usize = 24 * 1024 * 1024;
/// The UDP socket's receive buffer: a 10+ MP keyframe arrives in four bursts of thousands
/// of datagrams.
const RECV_BUFFER: usize = 4 * 1024 * 1024;

/// One access unit being reassembled into a single buffer sized for all its fragments.
struct Partial {
    frame: Frame,
    /// The first fragment's arrival.
    since: Instant,
    /// The newest fragment's arrival, a repeat excluded.
    last: Instant,
    /// When a fragment below the newest one was first seen missing; `None` while none is.
    gap_seen: Option<Instant>,
    count: u16,
    /// Every fragment at `index * PAYLOAD`. Its length is the capacity charged.
    buf: Vec<u8>,
    /// One bit per received fragment.
    have: Vec<u64>,
    received: u16,
    /// The highest fragment index received.
    highest: u16,
    /// Known once the last fragment arrives.
    len: Option<usize>,
}

impl Partial {
    fn new(frame: Frame, count: u16, now: Instant) -> Self {
        Self {
            frame,
            since: now,
            last: now,
            gap_seen: None,
            count,
            buf: vec![0; Self::capacity(count)],
            have: vec![0; usize::from(count).div_ceil(64)],
            received: 0,
            highest: 0,
            len: None,
        }
    }

    const fn capacity(count: u16) -> usize {
        count as usize * PAYLOAD
    }

    fn charged(&self) -> usize {
        self.buf.len()
    }

    fn has(&self, index: u16) -> bool {
        self.have[usize::from(index) / 64] & (1 << (index % 64)) != 0
    }

    /// Copies one fragment into place. False for a repeat.
    fn put(&mut self, index: u16, data: &[u8], now: Instant) -> bool {
        if self.has(index) {
            return false;
        }
        let start = usize::from(index) * PAYLOAD;
        self.buf[start..start + data.len()].copy_from_slice(data);
        self.have[usize::from(index) / 64] |= 1 << (index % 64);
        if index + 1 == self.count {
            self.len = Some(start + data.len());
        }
        self.highest = if self.received == 0 {
            index
        } else {
            self.highest.max(index)
        };
        self.received += 1;
        self.last = now;
        // Every received index is at most `highest`: a hole below it shows as a shortfall.
        if self.received <= self.highest {
            self.gap_seen.get_or_insert(now);
        } else {
            self.gap_seen = None;
        }
        true
    }

    const fn complete(&self) -> bool {
        self.received == self.count
    }

    fn key(&self) -> bool {
        self.has(0) && self.buf[0] == ScreenTag::KeyFrame.byte()
    }

    /// The frame as one buffer, without copying it again.
    fn assemble(self) -> Bytes {
        let mut buf = self.buf;
        buf.truncate(self.len.unwrap_or(0));
        buf.into()
    }

    /// Missing ranges below the newest fragment received.
    fn interior(&self) -> impl Iterator<Item = [u16; 2]> + '_ {
        let mut indices = (0..self.highest).filter(|&i| !self.has(i)).peekable();
        std::iter::from_fn(move || {
            let start = indices.next()?;
            let mut end = start;
            while indices.next_if_eq(&(end + 1)).is_some() {
                end += 1;
            }
            Some([start, end])
        })
    }

    /// The fragments after the newest one received, if any are expected.
    fn tail(&self) -> Option<[u16; 2]> {
        (self.highest + 1 < self.count).then(|| [self.highest + 1, self.count - 1])
    }
}

pub(super) struct Receiver {
    pub(super) socket: UdpSocket,
    session: u64,
    bind: [u8; BIND_BYTES],
    /// When the bind went first, while the service has not answered it yet.
    binding: Option<Instant>,
    rebinds: usize,
    epoch: Option<u64>,
    record: bool,
    first: Option<u64>,
    next: u64,
    pending: BTreeMap<u64, Partial>,
    bytes: usize,
    nack_at: Option<Instant>,
    report_at: Instant,
    report: Option<u64>,
    waiting_key: bool,
}

impl Receiver {
    pub(super) async fn bind(addr: SocketAddr, offer: Offer) -> std::io::Result<Self> {
        let socket = UdpSocket::bind(if addr.is_ipv4() {
            "0.0.0.0:0"
        } else {
            "[::]:0"
        })
        .await?;
        if let Err(error) = socket2::SockRef::from(&socket).set_recv_buffer_size(RECV_BUFFER) {
            tracing::debug!(%error, "conn-client screen: cannot raise the UDP receive buffer");
        }
        socket.connect(addr).await?;
        let bind = offer.bind();
        socket.send(&bind).await?;
        Ok(Self {
            socket,
            session: offer.session,
            bind,
            binding: Some(Instant::now()),
            rebinds: 0,
            epoch: None,
            record: false,
            first: None,
            next: 1,
            pending: BTreeMap::new(),
            bytes: 0,
            nack_at: None,
            report_at: Instant::now() + REPORT,
            report: None,
            waiting_key: false,
        })
    }

    pub(super) fn observe(&mut self, event: &ScreenClientEvent) -> bool {
        match event {
            ScreenClientEvent::Control(ScreenServerMessage::Config { epoch, .. }) => {
                self.epoch = Some(*epoch);
                self.record = false;
                self.first = None;
            }
            ScreenClientEvent::Video {
                tag: ScreenTag::AvcConfig,
                ..
            } => {
                self.record = true;
                self.first = None;
            }
            ScreenClientEvent::Video { .. } => return self.record,
            _ => {}
        }
        true
    }

    pub(super) fn ready(&mut self, barrier: Barrier) -> bool {
        let Barrier::UdpReady { epoch, first } = barrier else {
            return false;
        };
        // Any readiness proves the service took the bind.
        self.binding = None;
        if self.epoch != Some(epoch) || !self.record || first < self.next {
            return false;
        }
        self.first = Some(first);
        self.next = first;
        self.nack_at = None;
        self.discard_old();
        true
    }

    fn discard_old(&mut self) {
        self.pending.retain(|&id, part| {
            let keep = id >= self.next
                && part.frame.first >= self.first.unwrap_or(0)
                && self.epoch.is_none_or(|epoch| part.frame.epoch >= epoch);
            if !keep {
                self.bytes -= part.charged();
            }
            keep
        });
    }

    /// Return true only for a resend from this session.
    pub(super) fn insert(&mut self, packet: Packet<'_>) -> bool {
        let frame = packet.frame;
        if frame.session != self.session
            || frame.id < self.next
            || self.epoch.is_some_and(|epoch| frame.epoch < epoch)
            || self.first.is_some_and(|first| frame.first < first)
            || (packet.index == 0
                && !matches!(
                    ScreenTag::from_byte(packet.data[0]),
                    Some(ScreenTag::KeyFrame | ScreenTag::DeltaFrame)
                ))
        {
            return false;
        }
        // Media from this session proves the bind.
        self.binding = None;
        let now = Instant::now();
        let held = self.pending.len();
        let part = match self.pending.entry(frame.id) {
            std::collections::btree_map::Entry::Occupied(entry) => entry.into_mut(),
            std::collections::btree_map::Entry::Vacant(entry) => {
                // The whole frame's buffer is charged up front, whatever arrives of it.
                let charge = Partial::capacity(packet.count);
                if held >= MAX_PENDING || self.bytes + charge > MAX_BUFFER {
                    return false;
                }
                self.bytes += charge;
                entry.insert(Partial::new(frame, packet.count, now))
            }
        };
        if part.frame != frame || part.count != packet.count {
            return false;
        }
        part.put(packet.index, packet.data, now);
        packet.resent
    }

    fn current(&self) -> impl Iterator<Item = (&u64, &Partial)> {
        self.pending
            .iter()
            .filter(|(_, p)| self.first == Some(p.frame.first) && self.epoch == Some(p.frame.epoch))
    }

    /// A loss exhausted the repair window: only a keyframe moves the stream on.
    pub(super) const fn waiting_key(&self) -> bool {
        self.waiting_key
    }

    /// Advance only through complete access units. A new complete keyframe
    /// makes earlier missing data irrelevant.
    pub(super) fn pop(&mut self) -> Option<Bytes> {
        let id = self.current().find_map(|(&id, p)| {
            (p.complete() && (p.key() || (!self.waiting_key && id == self.next))).then_some(id)
        })?;
        let part = self.pending.remove(&id)?;
        self.bytes -= part.charged();
        self.waiting_key = false;
        self.next = id + 1;
        self.report = Some(id);
        self.discard_old();
        if self.pending.is_empty() {
            self.nack_at = None;
        }
        Some(part.assemble())
    }

    /// When the stream stopped moving: the newest fragment of the frame it waits for, or the
    /// first arrival of the frames held behind a frame that never arrived.
    fn stalled(&self) -> Option<Instant> {
        let mut current = self.current().peekable();
        let (&id, head) = current.peek().copied()?;
        if id == self.next {
            return Some(head.last);
        }
        current.map(|(_, p)| p.since).min()
    }

    /// Visits every NACK in order with the time it is due. One that was already due at the
    /// last NACK went out then, so it waits for the retry spacing; a newly due one does not.
    /// `visit` answers false to stop.
    fn nacks(&self, mut visit: impl FnMut(Instant, Feedback) -> bool) {
        let hold = |due: Instant| match self.nack_at {
            Some(retry) if due + NACK_RETRY <= retry => retry,
            _ => due,
        };
        let mut expected = self.next;
        for (&id, part) in self.current() {
            // A new record always starts with a keyframe. Repair that
            // frame even if it is the answer to an earlier loss.
            if !self.waiting_key || self.first == Some(expected) {
                for frame in expected..id {
                    let nack = Feedback::UdpNack {
                        session: self.session,
                        frame,
                        missing: None,
                    };
                    if !visit(hold(part.since + NACK_DELAY), nack) {
                        return;
                    }
                }
            }
            expected = id + 1;
            if self.waiting_key && part.has(0) && !part.key() {
                continue;
            }
            if let Some(seen) = part.gap_seen {
                for range in part.interior() {
                    let nack = Feedback::UdpNack {
                        session: self.session,
                        frame: id,
                        missing: Some(range),
                    };
                    if !visit(hold(seen + NACK_DELAY), nack) {
                        return;
                    }
                }
            }
            if let Some(range) = part.tail() {
                let nack = Feedback::UdpNack {
                    session: self.session,
                    frame: id,
                    missing: Some(range),
                };
                if !visit(hold(part.last + TAIL_DELAY), nack) {
                    return;
                }
            }
        }
    }

    fn next_rebind(&self) -> Option<Instant> {
        Some(self.binding? + *BIND_RETRIES.get(self.rebinds)?)
    }

    pub(super) async fn wake(&self) {
        let mut nack = None::<Instant>;
        self.nacks(|due, _| {
            nack = Some(nack.map_or(due, |at| at.min(due)));
            true
        });
        let repair = (!self.waiting_key)
            .then(|| self.stalled().map(|at| at + REPAIR))
            .flatten();
        let report = self.report.map(|_| self.report_at);
        let deadline = [nack, repair, report, self.next_rebind()]
            .into_iter()
            .flatten()
            .min();
        if let Some(deadline) = deadline {
            tokio::time::sleep_until(deadline).await;
        } else {
            std::future::pending().await
        }
    }

    /// NACK only observed gaps. An idle sender creates no deadline.
    pub(super) fn feedback(&mut self) -> (Vec<Feedback>, bool) {
        let now = Instant::now();
        if self.next_rebind().is_some_and(|at| now >= at) {
            self.rebinds += 1;
            // A lost bind is retried by the next deadline; there is nothing else to do.
            let _ = self.socket.try_send(&self.bind);
        }
        let mut messages = Vec::new();
        if now >= self.report_at
            && let Some(frame) = self.report.take()
        {
            messages.push(Feedback::UdpReport {
                session: self.session,
                frame,
            });
            self.report_at = now + REPORT;
        }
        if !self.waiting_key && self.stalled().is_some_and(|at| now >= at + REPAIR) {
            self.waiting_key = true;
            if let Some(last) = self.current().map(|(&id, _)| id).max() {
                self.next = last + 1;
            }
            self.discard_old();
            self.nack_at = None;
            return (messages, true);
        }
        let mut nacked = false;
        self.nacks(|due, nack| {
            if now >= due {
                messages.push(nack);
                nacked = true;
            }
            messages.len() < MAX_PENDING
        });
        if nacked {
            self.nack_at = Some(now + NACK_RETRY);
        }
        (messages, false)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn frame(id: u64) -> Frame {
        Frame {
            session: 5,
            epoch: 1,
            first: 1,
            id,
            sent_ms: 0,
        }
    }

    /// A receiver on loopback, past its bind, with record 1 of epoch 1 ready.
    async fn receiver() -> Receiver {
        let peer = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let mut offer = Offer::new([0; 24]);
        offer.session = 5;
        let mut rx = Receiver::bind(peer.local_addr().unwrap(), offer)
            .await
            .unwrap();
        rx.epoch = Some(1);
        rx.record = true;
        assert!(rx.ready(Barrier::UdpReady { epoch: 1, first: 1 }));
        rx
    }

    fn packet<'a>(
        id: u64,
        bytes: &[u8],
        index: u16,
        out: &'a mut [u8; screen_transport::MAX_PACKET],
    ) -> Packet<'a> {
        let wire = frame(id).packet(bytes, index, false, out).unwrap();
        Packet::parse(wire).unwrap()
    }

    fn nacks(rx: &mut Receiver) -> Vec<Feedback> {
        let (feedback, lost) = rx.feedback();
        assert!(!lost);
        feedback
            .into_iter()
            .filter(|f| matches!(f, Feedback::UdpNack { .. }))
            .collect()
    }

    /// A loss-free keyframe that keeps arriving for longer than the repair window assembles
    /// whole, with no NACK and no keyframe request.
    #[tokio::test(start_paused = true)]
    async fn a_slow_loss_free_keyframe_assembles_without_repairs() {
        let mut rx = receiver().await;
        let mut bytes = vec![7; 200 * PAYLOAD + 99];
        bytes[0] = ScreenTag::KeyFrame.byte();
        let mut out = [0; screen_transport::MAX_PACKET];
        for index in 0..201 {
            rx.insert(packet(1, &bytes, index, &mut out));
            // 201 fragments over 1 s: far past REPAIR, never TAIL_DELAY between two.
            tokio::time::advance(Duration::from_millis(5)).await;
            assert!(nacks(&mut rx).is_empty(), "fragment {index}");
        }
        assert_eq!(rx.pop().as_deref(), Some(bytes.as_slice()));
        assert!(!rx.waiting_key());
        assert_eq!(rx.bytes, 0, "the charge is returned");
    }

    #[tokio::test(start_paused = true)]
    async fn interior_gaps_nack_at_8_ms_and_the_tail_after_40_ms_of_silence() {
        let mut rx = receiver().await;
        let bytes = vec![ScreenTag::DeltaFrame.byte(); 10 * PAYLOAD];
        let mut out = [0; screen_transport::MAX_PACKET];
        for index in [0, 1, 4, 5] {
            rx.insert(packet(1, &bytes, index, &mut out));
        }
        tokio::time::advance(NACK_DELAY).await;
        assert_eq!(
            nacks(&mut rx),
            [Feedback::UdpNack {
                session: 5,
                frame: 1,
                missing: Some([2, 3])
            }],
            "the interior gap only"
        );
        // A new fragment resets the tail's clock.
        tokio::time::advance(Duration::from_millis(30)).await;
        rx.insert(packet(1, &bytes, 6, &mut out));
        tokio::time::advance(Duration::from_millis(39)).await;
        let early = nacks(&mut rx);
        assert!(
            !early.iter().any(|f| matches!(
                f,
                Feedback::UdpNack {
                    missing: Some([7, 9]),
                    ..
                }
            )),
            "{early:?}"
        );
        tokio::time::advance(Duration::from_millis(1)).await;
        assert!(nacks(&mut rx).contains(&Feedback::UdpNack {
            session: 5,
            frame: 1,
            missing: Some([7, 9])
        }));
        // Genuine loss ends in a keyframe request once the frame goes quiet for the window.
        tokio::time::advance(REPAIR).await;
        assert!(rx.feedback().1);
        assert!(rx.waiting_key());
        assert_eq!(rx.bytes, 0);
    }

    /// Sparse, repeated and malformed fragments are charged by allocated capacity, so 32
    /// frames or 24 MiB is a hard bound.
    #[tokio::test(start_paused = true)]
    async fn reassembly_charges_capacity_against_the_frame_and_byte_budget() {
        let mut rx = receiver().await;
        let mut out = [0; screen_transport::MAX_PACKET];
        // One fragment of a 2 MiB frame charges the whole frame.
        let big = vec![ScreenTag::DeltaFrame.byte(); 1800 * PAYLOAD];
        rx.insert(packet(1, &big, 1799, &mut out));
        assert_eq!(rx.bytes, 1800 * PAYLOAD);
        // Repeats charge nothing more, and a conflicting count is refused.
        rx.insert(packet(1, &big, 1799, &mut out));
        assert_eq!(rx.bytes, 1800 * PAYLOAD);
        rx.insert(packet(1, &big[..PAYLOAD * 3], 0, &mut out));
        assert_eq!(rx.bytes, 1800 * PAYLOAD);
        assert_eq!(rx.pending[&1].received, 1);
        // Sparse fragments of further large frames stop at the byte budget.
        let mut id = 2;
        while rx.bytes + 1800 * PAYLOAD <= MAX_BUFFER {
            rx.insert(packet(id, &big, 0, &mut out));
            id += 1;
        }
        let full = rx.bytes;
        rx.insert(packet(id, &big, 5, &mut out));
        assert_eq!(rx.bytes, full, "over 24 MiB is refused");
        assert!(rx.pending.len() < MAX_PENDING);
        // Small frames stop at 32 pending.
        let small = [ScreenTag::DeltaFrame.byte(); 2 * PAYLOAD];
        while rx.pending.len() < MAX_PENDING {
            rx.insert(packet(id, &small, 1, &mut out));
            id += 1;
        }
        rx.insert(packet(id, &small, 1, &mut out));
        assert_eq!(rx.pending.len(), MAX_PENDING);
        assert!(rx.bytes <= MAX_BUFFER);
        assert_eq!(
            rx.bytes,
            rx.pending.values().map(Partial::charged).sum::<usize>()
        );
    }

    #[tokio::test]
    async fn the_receive_buffer_holds_a_keyframe_burst() {
        let rx = receiver().await;
        let size = socket2::SockRef::from(&rx.socket)
            .recv_buffer_size()
            .unwrap();
        assert!((2 << 20..=8 << 20).contains(&size), "{size}");
    }

    #[tokio::test(start_paused = true)]
    async fn the_bind_goes_three_times_until_the_service_answers() {
        // A plain socket: reading it never depends on Tokio's reactor seeing it readable.
        let service = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
        service.set_nonblocking(true).unwrap();
        let offer = Offer::new([3; 24]);
        let expected = offer.bind();
        let mut rx = Receiver::bind(service.local_addr().unwrap(), offer)
            .await
            .unwrap();
        let mut buf = [0; 64];
        let mut binds = |expected: [u8; BIND_BYTES]| {
            let mut n = 0;
            while let Ok(len) = service.recv(&mut buf) {
                assert_eq!(buf[..len], expected);
                n += 1;
            }
            n
        };
        for step in [29, 1, 50, 420] {
            tokio::time::advance(Duration::from_millis(step)).await;
            rx.feedback();
        }
        // Loopback delivery is not instant: give the kernel a moment outside Tokio's clock.
        std::thread::sleep(Duration::from_millis(20));
        assert_eq!(binds(expected), 3, "the first bind and two retries");
        assert!(rx.next_rebind().is_none());

        // An answer stops the retries.
        let offer = Offer::new([4; 24]);
        let expected = offer.bind();
        let mut rx = Receiver::bind(service.local_addr().unwrap(), offer)
            .await
            .unwrap();
        std::thread::sleep(Duration::from_millis(5));
        assert_eq!(binds(expected), 1);
        rx.ready(Barrier::UdpReady { epoch: 9, first: 1 });
        tokio::time::advance(Duration::from_millis(100)).await;
        rx.feedback();
        std::thread::sleep(Duration::from_millis(5));
        assert_eq!(binds(expected), 0);
    }
}
