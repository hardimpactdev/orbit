//! One authenticated viewer owns the bind, resend history and loss timer.
//! All sends run inside the pump so closing it cancels even a paced keyframe.

use std::{collections::VecDeque, net::SocketAddr, sync::Arc, time::Duration};

use axum::{
    body::Bytes,
    extract::ws::{Message, WebSocket},
};
use futures_util::{SinkExt, stream::SplitSink};
use screen_transport::{BIND_BYTES, Barrier, Feedback, Frame, MAX_PACKET, Offer, PAYLOAD};
use tokio::{
    net::UdpSocket,
    sync::mpsc,
    time::{self, Instant},
};

use super::{Outbound, PeerFilter, ViewerHandle, now_ms};
use crate::hub::{KEYFRAME_RECOVERY_FAILED, KEYFRAME_RETRIES};
use screen_transport::CLOSE_HELPER_GONE;
use screen_transport::{ScreenServerMessage, ScreenTag};

const BIND_WINDOW: Duration = Duration::from_millis(300);
const REPORT_TIMEOUT: Duration = Duration::from_millis(500);
const HISTORY: usize = 32;
const HISTORY_BYTES: usize = 24 * 1024 * 1024;
/// How often the pump checks for an unanswered keyframe request to retry.
const RECOVERY_CHECK: Duration = Duration::from_millis(250);

/// The carrier's send buffer.
const SEND_BUFFER: usize = 4 * 1024 * 1024;

/// A 10+ MP keyframe is thousands of datagrams sent in four bursts; the default buffer drops
/// most of a burst before the kernel drains it.
pub(super) fn raise_send_buffer(socket: &UdpSocket) -> std::io::Result<()> {
    socket2::SockRef::from(socket).set_send_buffer_size(SEND_BUFFER)
}

pub(super) struct Endpoint {
    pub socket: UdpSocket,
    pub filter: Arc<PeerFilter>,
}

impl Endpoint {
    pub(super) async fn bind(
        &self,
        offer: &Offer,
        viewer: Option<std::net::IpAddr>,
    ) -> Option<SocketAddr> {
        let expected = offer.bind();
        let mut buf = [0; BIND_BYTES + 1];
        loop {
            let (len, peer) = self.socket.recv_from(&mut buf).await.ok()?;
            if buf[..len] == expected
                && viewer.is_none_or(|ip| ip == peer.ip().to_canonical())
                && self.filter.allows(peer.ip()).await
            {
                return Some(peer);
            }
        }
    }
}

struct Saved {
    frame: Frame,
    bytes: Bytes,
}

#[derive(Default)]
struct Stats {
    frames: u64,
    packets: u64,
    resent: u64,
}

impl Stats {
    /// The second's `screen_transport` line, or `None` for an idle second on an unchanged
    /// carrier: a still desktop sends nothing, so it logs nothing.
    fn report(&self, udp: bool, last: &mut Option<bool>) -> Option<String> {
        let changed = last.replace(udp).is_some_and(|was| was != udp);
        if self.frames == 0 && self.packets == 0 && self.resent == 0 && !changed {
            return None;
        }
        let carrier = if udp { "udp" } else { "ws" };
        Some(format!(
            "remote-control: screen_transport carrier={carrier} frames={} packets={} packets_resent={}",
            self.frames, self.packets, self.resent
        ))
    }
}

struct Sender {
    endpoint: Arc<Endpoint>,
    peer: SocketAddr,
    session: u64,
    first: u64,
    next: u64,
    history: VecDeque<Saved>,
    bytes: usize,
    outstanding: VecDeque<(u64, Instant)>,
    /// The viewer paused: frames still sent from before it are not awaited, until the resumed
    /// epoch's `config`.
    paused: bool,
}

impl Sender {
    fn new(endpoint: Arc<Endpoint>, peer: SocketAddr, session: u64) -> Self {
        Self {
            endpoint,
            peer,
            session,
            first: 1,
            next: 1,
            history: VecDeque::new(),
            bytes: 0,
            outstanding: VecDeque::new(),
            paused: false,
        }
    }

    fn record(&mut self, epoch: u64) -> Message {
        self.history.clear();
        self.bytes = 0;
        // The viewer reports only frames of the new record: earlier frames never will be.
        self.outstanding.clear();
        self.first = self.next;
        barrier(Barrier::UdpReady {
            epoch,
            first: self.first,
        })
    }

    async fn frame(&mut self, epoch: u64, bytes: Bytes, stats: &mut Stats) {
        let frame = Frame {
            session: self.session,
            id: self.next,
            first: self.first,
            epoch,
            sent_ms: now_ms() as u32,
        };
        self.next += 1;
        if !self.paused {
            self.outstanding.push_back((frame.id, Instant::now()));
        }
        let saved = Saved { frame, bytes };
        self.transmit(&saved, None, false, stats).await;
        self.bytes += saved.bytes.len();
        self.history.push_back(saved);
        while self.history.len() > HISTORY || self.bytes > HISTORY_BYTES {
            self.evict();
        }
    }

    /// A new `config` epoch: the viewer drops frames of the old one without reporting them, so
    /// they must not hold the report deadline. After a pause it is the resumed epoch, whose
    /// frames are awaited again.
    fn epoch_changed(&mut self) {
        self.paused = false;
        self.outstanding.clear();
    }

    /// The viewer paused. Its last frame before the pause, lost, would show as a gap only once
    /// a later frame arrives, and none does until the resumed epoch: neither it nor a frame the
    /// helper sent before it paused may end UDP. Their history stays for repairs.
    fn pause(&mut self) {
        self.paused = true;
        self.outstanding.clear();
    }

    /// Why the oldest unacknowledged frame ended UDP, for the fallback log line.
    fn overdue(&self) -> String {
        self.outstanding
            .front()
            .map_or_else(String::new, |(id, at)| {
                format!(
                    "frame {id} unacknowledged for {} ms",
                    at.elapsed().as_millis()
                )
            })
    }

    fn evict(&mut self) {
        if let Some(old) = self.history.pop_front() {
            self.bytes -= old.bytes.len();
        }
    }

    async fn feedback(&mut self, feedback: Feedback, stats: &mut Stats) {
        match feedback {
            Feedback::UdpReport { session, frame }
                if session == self.session && frame < self.next =>
            {
                while self.outstanding.front().is_some_and(|(id, _)| *id <= frame) {
                    self.outstanding.pop_front();
                }
                // A delayed NACK cannot revive media the viewer already completed.
                while self
                    .history
                    .front()
                    .is_some_and(|saved| saved.frame.id <= frame)
                {
                    self.evict();
                }
            }
            Feedback::UdpNack {
                session,
                frame,
                missing,
            } if session == self.session => {
                if let Some(saved) = self.history.iter().find(|f| f.frame.id == frame) {
                    self.transmit(saved, missing, true, stats).await;
                }
            }
            _ => {}
        }
    }

    async fn transmit(
        &self,
        saved: &Saved,
        missing: Option<[u16; 2]>,
        resend: bool,
        stats: &mut Stats,
    ) {
        let count = saved.bytes.len().div_ceil(PAYLOAD) as u16;
        let [start, end] = missing.unwrap_or([0, count - 1]);
        if end >= count || start > end {
            return;
        }
        let mut out = [0; MAX_PACKET];
        // Spread large keyframes over four batches, including whole-frame repairs.
        let batch = (end - start + 1).div_ceil(4);
        let paced = saved.bytes[0] == ScreenTag::KeyFrame.byte() && batch > 1;
        for index in start..=end {
            if paced && index > start && (index - start).is_multiple_of(batch) {
                time::sleep(Duration::from_millis(1)).await;
            }
            let Some(packet) = saved.frame.packet(&saved.bytes, index, resend, &mut out) else {
                break;
            };
            if self
                .endpoint
                .socket
                .send_to(packet, self.peer)
                .await
                .is_ok()
            {
                stats.packets += 1;
                stats.resent += u64::from(resend);
            }
        }
    }
}

fn barrier(value: Barrier) -> Message {
    Message::Text(
        serde_json::to_string(&value)
            .expect("fixed barrier fields")
            .into(),
    )
}

async fn deadline(sender: Option<&Sender>) {
    if let Some((_, at)) = sender.and_then(|s| s.outstanding.front()) {
        time::sleep_until(*at + REPORT_TIMEOUT).await;
    } else {
        std::future::pending().await
    }
}

pub(super) async fn send(
    ws: &mut SplitSink<WebSocket, Message>,
    handle: &ViewerHandle,
    endpoint: Option<Arc<Endpoint>>,
    mut feedback: mpsc::Receiver<Feedback>,
    viewer: Option<std::net::IpAddr>,
) -> Option<(u16, &'static str)> {
    let offer = endpoint.as_ref().and_then(|_| {
        let mut random = [0; 24];
        getrandom::fill(&mut random).ok()?;
        Some(Offer::new(random))
    });
    let bind = async {
        let endpoint = endpoint?;
        let offer = offer.as_ref()?;
        let peer = time::timeout(BIND_WINDOW, endpoint.bind(offer, viewer))
            .await
            .ok()??;
        Some(Sender::new(endpoint, peer, offer.session))
    };
    tokio::pin!(bind);
    let mut offered = false;
    let mut binding = false;
    let mut sender: Option<Sender> = None;
    let mut epoch = None;
    let mut record = false;
    let mut need_key = false;
    let mut stats = Stats::default();
    let mut last_carrier = None;
    let mut log = time::interval(Duration::from_secs(1));
    log.tick().await;
    let mut recovery = time::interval(RECOVERY_CHECK);
    recovery.set_missed_tick_behavior(time::MissedTickBehavior::Delay);
    loop {
        let message = tokio::select! {
            _ = recovery.tick() => {
                if !handle.retry_keyframe() {
                    crate::log!("remote-control: {KEYFRAME_RECOVERY_FAILED} after {KEYFRAME_RETRIES} retries; closing the viewer");
                    return Some((CLOSE_HELPER_GONE, KEYFRAME_RECOVERY_FAILED));
                }
                continue;
            }
            _ = log.tick() => {
                if let Some(line) = stats.report(sender.is_some(), &mut last_carrier) {
                    crate::log!("{line}");
                }
                stats = Stats::default();
                continue;
            }
            _ = deadline(sender.as_ref()) => {
                if let Some(s) = &sender {
                    crate::log!("remote-control: UDP fallback to WebSocket: {}", s.overdue());
                }
                sender = None;
                need_key = true;
                handle.fallback_keyframe();
                barrier(Barrier::UdpStop)
            }
            bound = &mut bind, if binding => {
                binding = false;
                sender = bound;
                if sender.is_none() {
                    crate::log!("remote-control: UDP not used: no valid bind within {} ms", BIND_WINDOW.as_millis());
                }
                if let (Some(s), Some(epoch), true) = (&mut sender, epoch, record) {
                    s.record(epoch)
                } else { continue; }
            }
            Some(report) = feedback.recv() => {
                if let Some(s) = &mut sender { s.feedback(report, &mut stats).await; }
                continue;
            }
            item = handle.next() => match item {
                Err(close) => return Some(close),
                Ok(Outbound::Text(text)) => {
                    // The first hello carries the offer; the helper sends more as its state changes.
                    if !offered && let Some(hello) = offer.as_ref().and_then(|o| o.hello(&text)) {
                        offered = true;
                        binding = true;
                        Message::Text(hello.into())
                    } else {
                        if let Ok(ScreenServerMessage::Config { epoch: next, .. }) = serde_json::from_str(&text) {
                            if epoch != Some(next) && let Some(s) = &mut sender {
                                s.epoch_changed();
                            }
                            epoch = Some(next);
                            record = false;
                        }
                        Message::Text(text)
                    }
                }
                Ok(Outbound::Video {tag: ScreenTag::AvcConfig, frame}) => {
                    record = true;
                    ws.send(Message::Binary(frame)).await.ok()?;
                    if let (Some(s), Some(epoch)) = (&mut sender, epoch) {
                        s.record(epoch)
                    } else { continue; }
                }
                Ok(Outbound::Video {tag: tag @ (ScreenTag::KeyFrame | ScreenTag::DeltaFrame), frame}) => {
                    if !record || (need_key && tag != ScreenTag::KeyFrame) { continue; }
                    need_key = false;
                    stats.frames += 1;
                    if let (Some(s), Some(epoch)) = (&mut sender, epoch) {
                        s.frame(epoch, frame, &mut stats).await;
                        continue;
                    }
                    Message::Binary(frame)
                }
                Ok(Outbound::Video {tag: ScreenTag::Json, ..}) => continue,
                Ok(Outbound::Paused) => {
                    if let Some(s) = &mut sender { s.pause(); }
                    continue;
                }
            }
        };
        ws.send(message).await.ok()?;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn sender() -> Sender {
        let socket = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let peer = socket.local_addr().unwrap();
        let endpoint = Arc::new(Endpoint {
            socket,
            filter: Arc::new(PeerFilter::Host("127.0.0.0/8".parse().unwrap())),
        });
        Sender::new(endpoint, peer, 7)
    }

    fn delta() -> Bytes {
        Bytes::from(vec![ScreenTag::DeltaFrame.byte(); 64])
    }

    #[tokio::test]
    async fn the_send_buffer_holds_a_keyframe_burst() {
        let socket = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        raise_send_buffer(&socket).unwrap();
        let size = socket2::SockRef::from(&socket).send_buffer_size().unwrap();
        assert!((2 << 20..=8 << 20).contains(&size), "{size}");
    }

    /// Frames of an earlier record or epoch are never reported, so neither may arm the
    /// 500 ms report deadline that ends UDP.
    #[tokio::test(start_paused = true)]
    async fn config_and_decoder_record_clear_outstanding_frames() {
        let mut stats = Stats::default();
        let mut s = sender().await;
        s.record(1);
        s.frame(1, delta(), &mut stats).await;
        s.frame(1, delta(), &mut stats).await;
        assert_eq!(s.outstanding.len(), 2);
        s.epoch_changed();
        assert!(s.outstanding.is_empty(), "a resize's new epoch");
        assert!(
            time::timeout(REPORT_TIMEOUT * 2, deadline(Some(&s)))
                .await
                .is_err(),
            "no false fallback after a config"
        );

        s.frame(1, delta(), &mut stats).await;
        assert_eq!(s.outstanding.len(), 1);
        s.record(2);
        assert!(s.outstanding.is_empty(), "a new decoder record");
        assert!(s.history.is_empty());
        assert!(
            time::timeout(REPORT_TIMEOUT * 2, deadline(Some(&s)))
                .await
                .is_err()
        );

        // A frame of the current record still falls back when it goes unreported.
        s.frame(2, delta(), &mut stats).await;
        assert!(
            time::timeout(REPORT_TIMEOUT * 2, deadline(Some(&s)))
                .await
                .is_ok()
        );
        assert!(
            s.overdue().starts_with("frame 4 unacknowledged for "),
            "{}",
            s.overdue()
        );
    }

    #[test]
    fn idle_seconds_log_nothing_until_video_or_the_carrier_changes() {
        let mut last = None;
        let idle = Stats::default();
        assert_eq!(idle.report(false, &mut last), None, "the first idle second");
        assert_eq!(idle.report(false, &mut last), None, "idle stays quiet");
        let busy = Stats {
            frames: 3,
            packets: 9,
            resent: 1,
        };
        assert_eq!(
            busy.report(true, &mut last).as_deref(),
            Some(
                "remote-control: screen_transport carrier=udp frames=3 packets=9 packets_resent=1"
            )
        );
        assert_eq!(idle.report(true, &mut last), None, "idle on UDP");
        assert_eq!(
            idle.report(false, &mut last).as_deref(),
            Some("remote-control: screen_transport carrier=ws frames=0 packets=0 packets_resent=0"),
            "a fallback shows even without frames"
        );
        assert_eq!(idle.report(false, &mut last), None);
    }
}
