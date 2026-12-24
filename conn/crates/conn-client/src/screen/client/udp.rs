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
/// The longest the carrier stays silent in both directions before the bind goes again as a
/// keepalive. Relays expire idle flows (VMPal after 60 s), and a paused or still screen sends
/// no media, while all feedback goes over the WebSocket. The service ignores the repeat.
pub(super) const KEEPALIVE: Duration = Duration::from_secs(25);
pub(super) const MAX_PENDING: usize = 32;
/// Datagrams read in one turn of the session loop, so a burst never starves input, pings or
/// the WebSocket.
pub(super) const UDP_BATCH: usize = 64;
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
    /// Each time a fragment arrived past missing ones: the lowest index it skipped, and when,
    /// in microseconds after `since`. A gap is known missing from its own jump: overlapping gaps
    /// keep their own deadlines. A jump skips at least one index and lands on a received one, so
    /// a frame has at most `count / 2`, all allocated (and charged) up front.
    jumps: Vec<(u16, u32)>,
    count: u16,
    /// Every fragment at `index * PAYLOAD`.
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
            jumps: Vec::with_capacity(Self::max_jumps(count)),
            count,
            buf: vec![0; usize::from(count) * PAYLOAD],
            have: vec![0; Self::words(count)],
            received: 0,
            highest: 0,
            len: None,
        }
    }

    const fn words(count: u16) -> usize {
        (count as usize).div_ceil(64)
    }

    const fn max_jumps(count: u16) -> usize {
        count as usize / 2
    }

    /// What a frame of `count` fragments allocates: its payload buffer, its bitset and its
    /// gap observations.
    const fn capacity(count: u16) -> usize {
        count as usize * PAYLOAD
            + Self::words(count) * size_of::<u64>()
            + Self::max_jumps(count) * size_of::<(u16, u32)>()
    }

    /// What this frame holds allocated, charged against [`MAX_BUFFER`] until it goes.
    fn charged(&self) -> usize {
        self.buf.capacity()
            + self.have.capacity() * size_of::<u64>()
            + self.jumps.capacity() * size_of::<(u16, u32)>()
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
        // The lowest index not yet passed: a fragment beyond it skips the ones between.
        let passed = if self.received == 0 {
            0
        } else {
            self.highest + 1
        };
        if index > passed {
            let after = now.saturating_duration_since(self.since).as_micros();
            self.jumps
                .push((passed, u32::try_from(after).unwrap_or(u32::MAX)));
            debug_assert!(
                self.jumps.len() <= Self::max_jumps(self.count),
                "a jump skips one index and lands on another, so the charged record never grows"
            );
        }
        self.highest = if self.received == 0 {
            index
        } else {
            self.highest.max(index)
        };
        self.received += 1;
        self.last = now;
        true
    }

    /// When the gap starting at `start` was first seen: when the fragment that skipped it
    /// arrived. A missing run never spans two jumps, since each jump lands on a received one.
    fn seen(&self, start: u16) -> Instant {
        let jump = self.jumps.partition_point(|&(lower, _)| lower <= start);
        let after = jump.checked_sub(1).map_or(0, |jump| self.jumps[jump].1);
        self.since + Duration::from_micros(u64::from(after))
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
    /// When a datagram last went either way.
    traffic: Instant,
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
            traffic: Instant::now(),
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
                // The whole frame's allocations are charged up front, whatever arrives of it.
                if held >= MAX_PENDING || self.bytes + Partial::capacity(packet.count) > MAX_BUFFER
                {
                    return false;
                }
                let part = entry.insert(Partial::new(frame, packet.count, now));
                self.bytes += part.charged();
                part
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

    /// The frame [`Self::pop`] hands on next, if any.
    fn poppable(&self) -> Option<u64> {
        self.current().find_map(|(&id, p)| {
            (p.complete() && (p.key() || (!self.waiting_key && id == self.next))).then_some(id)
        })
    }

    /// Takes the datagram `first` read into `buf`, then reads on while more are queued: up to
    /// [`UDP_BATCH`] in all, and no further than a frame that is ready, so the session loop
    /// hands it on before the reorder window can fill. Every datagram read is inserted and
    /// counted with `counted(len, resent)`; none is read and left unused.
    ///
    /// # Errors
    /// The socket failed (such as an ICMP port unreachable on the connected socket).
    pub(super) fn drain(
        &mut self,
        first: std::io::Result<usize>,
        buf: &mut [u8],
        mut counted: impl FnMut(usize, bool),
    ) -> std::io::Result<()> {
        let mut next = first;
        for read in 1..=UDP_BATCH {
            let len = match next {
                Ok(len) => len,
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => return Ok(()),
                Err(error) => return Err(error),
            };
            if read == 1 {
                // Any datagram, even one dropped here, refreshes the relays' flows.
                self.traffic = Instant::now();
            }
            let resent = Packet::parse(&buf[..len]).is_some_and(|packet| self.insert(packet));
            counted(len, resent);
            if read == UDP_BATCH || self.poppable().is_some() {
                break;
            }
            next = self.socket.try_recv(buf);
        }
        Ok(())
    }

    /// Advance only through complete access units. A new complete keyframe
    /// makes earlier missing data irrelevant.
    pub(super) fn pop(&mut self) -> Option<Bytes> {
        let id = self.poppable()?;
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
            for range in part.interior() {
                let nack = Feedback::UdpNack {
                    session: self.session,
                    frame: id,
                    missing: Some(range),
                };
                if !visit(hold(part.seen(range[0]) + NACK_DELAY), nack) {
                    return;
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
        let keepalive = Some(self.traffic + KEEPALIVE);
        let deadline = [nack, repair, report, self.next_rebind(), keepalive]
            .into_iter()
            .flatten()
            .min();
        if let Some(deadline) = deadline {
            tokio::time::sleep_until(deadline).await;
        } else {
            std::future::pending().await
        }
    }

    /// NACK only observed gaps. An idle sender creates no deadline but the keepalive.
    pub(super) fn feedback(&mut self) -> (Vec<Feedback>, bool) {
        let now = Instant::now();
        if self.next_rebind().is_some_and(|at| now >= at) {
            self.rebinds += 1;
            // A lost bind is retried by the next deadline; there is nothing else to do.
            let _ = self.socket.try_send(&self.bind);
            self.traffic = now;
        }
        if now >= self.traffic + KEEPALIVE {
            // A lost keepalive is sent again after the next quiet stretch.
            let _ = self.socket.try_send(&self.bind);
            self.traffic = now;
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

    /// Overlapping gaps keep their own deadlines. Five fragments: 0 and 2 at 0 ms, 4 at 6 ms,
    /// 1 at 7 ms. At 8 ms only 3 is missing, seen 2 ms earlier: nothing is due. If 3 then
    /// arrives, no repair was asked for; if it stays missing, it is due at 14 ms.
    #[tokio::test(start_paused = true)]
    async fn each_gap_is_due_8_ms_after_it_was_seen() {
        for arrives in [true, false] {
            let mut rx = receiver().await;
            let bytes = vec![ScreenTag::DeltaFrame.byte(); 5 * PAYLOAD];
            let mut out = [0; screen_transport::MAX_PACKET];
            let start = Instant::now();
            let at = |ms: u64| start + Duration::from_millis(ms);
            let step =
                |ms: u64| tokio::time::advance(at(ms).saturating_duration_since(Instant::now()));
            rx.insert(packet(1, &bytes, 0, &mut out));
            rx.insert(packet(1, &bytes, 2, &mut out));
            step(6).await;
            rx.insert(packet(1, &bytes, 4, &mut out));
            step(7).await;
            rx.insert(packet(1, &bytes, 1, &mut out));
            step(8).await;
            assert!(nacks(&mut rx).is_empty(), "3 was seen 2 ms ago");
            if arrives {
                step(9).await;
                rx.insert(packet(1, &bytes, 3, &mut out));
                assert!(rx.pop().is_some(), "complete with no repair");
                step(30).await;
                assert!(nacks(&mut rx).is_empty());
            } else {
                step(13).await;
                assert!(nacks(&mut rx).is_empty(), "not due before 14 ms");
                step(14).await;
                assert_eq!(
                    nacks(&mut rx),
                    [Feedback::UdpNack {
                        session: 5,
                        frame: 1,
                        missing: Some([3, 3])
                    }]
                );
            }
        }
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
        let one = 1800 * PAYLOAD + 1800_usize.div_ceil(64) * 8 + 900 * 8;
        assert_eq!(
            rx.bytes, one,
            "the payload buffer, the bitset and the gap record"
        );
        let part = &rx.pending[&1];
        assert_eq!(
            part.buf.capacity() + part.have.capacity() * 8 + part.jumps.capacity() * 8,
            one
        );
        // Repeats charge nothing more, and a conflicting count is refused.
        rx.insert(packet(1, &big, 1799, &mut out));
        assert_eq!(rx.bytes, one);
        rx.insert(packet(1, &big[..PAYLOAD * 3], 0, &mut out));
        assert_eq!(rx.bytes, one);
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

    /// Two sparse frames whose payload buffers alone fit 24 MiB do not fit once their bitsets
    /// are counted: the second is refused.
    #[tokio::test(start_paused = true)]
    async fn the_bitsets_count_against_the_byte_budget() {
        const COUNT: u16 = 10_627;
        assert!(
            2 * usize::from(COUNT) * PAYLOAD <= MAX_BUFFER,
            "the buffers alone fit"
        );
        assert!(
            2 * Partial::capacity(COUNT) > MAX_BUFFER,
            "with the bitsets they do not"
        );
        let mut rx = receiver().await;
        let mut out = [0; screen_transport::MAX_PACKET];
        let frame_bytes = vec![ScreenTag::DeltaFrame.byte(); usize::from(COUNT) * PAYLOAD];
        rx.insert(packet(1, &frame_bytes, 5, &mut out));
        rx.insert(packet(2, &frame_bytes, 5, &mut out));
        assert_eq!(rx.pending.len(), 1, "the second sparse frame is refused");
        let part = &rx.pending[&1];
        assert_eq!(part.buf.capacity(), usize::from(COUNT) * PAYLOAD);
        assert_eq!(part.have.capacity(), usize::from(COUNT).div_ceil(64));
        assert_eq!(part.jumps.capacity(), usize::from(COUNT) / 2);
        assert_eq!(
            rx.bytes,
            part.buf.capacity() + part.have.capacity() * 8 + part.jumps.capacity() * 8
        );
        assert!(rx.bytes <= MAX_BUFFER);
    }

    /// A queued burst across the 64-datagram boundary: the first turn reads exactly 64, the
    /// next the rest, and the keyframe arrives whole with no repair asked for.
    #[tokio::test]
    async fn a_queued_burst_drains_64_a_turn_and_loses_nothing() {
        let peer = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let mut offer = Offer::new([0; 24]);
        offer.session = 5;
        let mut rx = Receiver::bind(peer.local_addr().unwrap(), offer)
            .await
            .unwrap();
        rx.epoch = Some(1);
        rx.record = true;
        rx.ready(Barrier::UdpReady { epoch: 1, first: 1 });
        let to = rx.socket.local_addr().unwrap();
        let mut bytes: Vec<u8> = (0..70 * PAYLOAD).map(|i| (i / PAYLOAD) as u8).collect();
        bytes[0] = ScreenTag::KeyFrame.byte();
        let mut out = [0; screen_transport::MAX_PACKET];
        for index in 0..70 {
            let wire = frame(1).packet(&bytes, index, false, &mut out).unwrap();
            peer.send_to(wire, to).await.unwrap();
        }
        // Every datagram is queued before the first read.
        std::thread::sleep(Duration::from_millis(50));
        let mut buf = [0; screen_transport::MAX_PACKET + 1];
        let mut turns = Vec::new();
        let mut assembled = None;
        while assembled.is_none() && turns.len() < 4 {
            let first = rx.socket.recv(&mut buf).await;
            let mut read = 0;
            rx.drain(first, &mut buf, |_, _| read += 1).unwrap();
            turns.push(read);
            assembled = rx.pop();
        }
        assert_eq!(turns, [64, 6], "64 a turn, none dropped at the boundary");
        assert_eq!(
            assembled.as_deref(),
            Some(bytes.as_slice()),
            "the keyframe arrives whole"
        );
        assert!(
            rx.feedback()
                .0
                .iter()
                .all(|f| !matches!(f, Feedback::UdpNack { .. }))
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

    /// A paused or still screen sends no media: the bind goes again after each 25 s without a
    /// datagram either way, so a relay's 60 s idle expiry never ends the flow, and media from
    /// the service postpones it.
    #[tokio::test(start_paused = true)]
    async fn a_quiet_carrier_repeats_the_bind_every_25_s_and_media_postpones_it() {
        let service = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
        service.set_nonblocking(true).unwrap();
        let offer = Offer::new([5; 24]);
        let expected = offer.bind();
        let mut rx = Receiver::bind(service.local_addr().unwrap(), offer)
            .await
            .unwrap();
        let mut buf = [0; 64];
        std::thread::sleep(Duration::from_millis(5));
        let (len, viewer) = service.recv_from(&mut buf).expect("the first bind");
        assert_eq!(buf[..len], expected);
        let binds = || {
            // Loopback delivery is not instant: give the kernel a moment outside Tokio's clock.
            std::thread::sleep(Duration::from_millis(5));
            let mut buf = [0; 64];
            let mut n = 0;
            while let Ok(len) = service.recv(&mut buf) {
                assert_eq!(buf[..len], expected, "the keepalive is the bind");
                n += 1;
            }
            n
        };
        rx.ready(Barrier::UdpReady { epoch: 9, first: 1 });

        tokio::time::advance(KEEPALIVE - Duration::from_secs(1)).await;
        rx.feedback();
        assert_eq!(binds(), 0, "not yet quiet for 25 s");
        // A five-minute pause: one keepalive per quiet stretch, none more than 25 s apart.
        let started = Instant::now();
        let mut keepalives = 0;
        while started.elapsed() < Duration::from_secs(300) {
            // The session loop wakes for the keepalive by itself.
            tokio::time::timeout(KEEPALIVE + Duration::from_millis(1), rx.wake())
                .await
                .expect("the keepalive is a deadline");
            rx.feedback();
            assert_eq!(binds(), 1, "one keepalive at {:?}", started.elapsed());
            keepalives += 1;
        }
        assert_eq!(keepalives, 13, "every 25 s for 5 minutes");

        // A datagram from the service refreshes the flow by itself: the keepalive waits for 25 s
        // after it.
        tokio::time::advance(KEEPALIVE - Duration::from_secs(5)).await;
        service.send_to(b"not media", viewer).unwrap();
        let mut packet = [0; 64];
        let first = rx.socket.recv(&mut packet).await;
        rx.drain(first, &mut packet, |_, _| {}).unwrap();
        tokio::time::advance(Duration::from_secs(10)).await;
        rx.feedback();
        assert_eq!(binds(), 0, "a datagram just arrived");
        tokio::time::advance(KEEPALIVE - Duration::from_secs(10)).await;
        rx.feedback();
        assert_eq!(binds(), 1, "25 s after the last datagram");
    }
}
