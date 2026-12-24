//! Reorder within a decoder record, retaining packets that beat its WebSocket
//! barrier. A frame gap blocks every dependent frame until repair or an IDR.

use std::{collections::BTreeMap, net::SocketAddr, time::Duration};

use bytes::Bytes;
use screen_transport::{Barrier, Feedback, Frame, Offer, Packet};
use tokio::{net::UdpSocket, time::Instant};

use super::{ScreenClientEvent, ScreenServerMessage, ScreenTag};

const REPAIR: Duration = Duration::from_millis(120);
const NACK_DELAY: Duration = Duration::from_millis(8);
const NACK_RETRY: Duration = Duration::from_millis(22);
const REPORT: Duration = Duration::from_millis(125);
const MAX_PENDING: usize = 32;
const MAX_BUFFER: usize = 24 * 1024 * 1024;

struct Partial {
    frame: Frame,
    since: Instant,
    parts: Vec<Option<Bytes>>,
    received: usize,
    size: usize,
}

impl Partial {
    fn complete(&self) -> bool {
        self.received == self.parts.len()
    }

    fn key(&self) -> bool {
        self.parts[0]
            .as_ref()
            .is_some_and(|p| p[0] == ScreenTag::KeyFrame.byte())
    }

    fn assemble(self) -> Bytes {
        let mut bytes = Vec::with_capacity(self.size);
        for part in self.parts.into_iter().flatten() {
            bytes.extend_from_slice(&part);
        }
        bytes.into()
    }

    fn missing(&self) -> impl Iterator<Item = [u16; 2]> + '_ {
        let mut indices = self
            .parts
            .iter()
            .enumerate()
            .filter_map(|(i, part)| part.is_none().then_some(i as u16))
            .peekable();
        std::iter::from_fn(move || {
            let start = indices.next()?;
            let mut end = start;
            while indices.next_if_eq(&(end + 1)).is_some() {
                end += 1;
            }
            Some([start, end])
        })
    }
}

pub(super) struct Receiver {
    pub(super) socket: UdpSocket,
    session: u64,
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
        socket.connect(addr).await?;
        socket.send(&offer.bind()).await?;
        Ok(Self {
            socket,
            session: offer.session,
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
                self.bytes -= part.size;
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
            || (self.pending.len() >= MAX_PENDING && !self.pending.contains_key(&frame.id))
            || self.bytes + packet.data.len() > MAX_BUFFER
        {
            return false;
        }
        let part = self.pending.entry(frame.id).or_insert_with(|| Partial {
            frame,
            since: Instant::now(),
            parts: vec![None; usize::from(packet.count)],
            received: 0,
            size: 0,
        });
        if part.frame != frame || part.parts.len() != usize::from(packet.count) {
            return false;
        }
        let slot = &mut part.parts[usize::from(packet.index)];
        if slot.is_none() {
            *slot = Some(Bytes::copy_from_slice(packet.data));
            part.received += 1;
            part.size += packet.data.len();
            self.bytes += packet.data.len();
        }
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
        self.bytes -= part.size;
        self.waiting_key = false;
        self.next = id + 1;
        self.report = Some(id);
        self.discard_old();
        if self.pending.is_empty() {
            self.nack_at = None;
        }
        Some(part.assemble())
    }

    fn gap(&self) -> Option<Instant> {
        self.current().map(|(_, p)| p.since).min()
    }

    fn next_nack(&self, since: Instant) -> Instant {
        (since + NACK_DELAY).max(self.nack_at.unwrap_or(since))
    }

    pub(super) async fn wake(&self) {
        let repair = self.gap().map(|since| {
            let nack = self.next_nack(since);
            if self.waiting_key {
                nack
            } else {
                nack.min(since + REPAIR)
            }
        });
        let report = self.report.map(|_| self.report_at);
        if let Some(deadline) = repair.into_iter().chain(report).min() {
            tokio::time::sleep_until(deadline).await;
        } else {
            std::future::pending().await
        }
    }

    /// NACK only observed gaps. An idle sender creates no deadline.
    pub(super) fn feedback(&mut self) -> (Vec<Feedback>, bool) {
        let now = Instant::now();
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
        let Some(since) = self.gap() else {
            return (messages, false);
        };
        if !self.waiting_key && now >= since + REPAIR {
            self.waiting_key = true;
            if let Some(last) = self.current().map(|(&id, _)| id).max() {
                self.next = last + 1;
            }
            self.discard_old();
            self.nack_at = None;
            return (messages, true);
        }
        if now >= self.next_nack(since) {
            self.nack_at = Some(now + NACK_RETRY);
            let mut expected = self.next;
            for (&id, part) in self.current() {
                // A new record always starts with a keyframe. Repair that
                // frame even if it is the answer to an earlier loss.
                if !self.waiting_key || self.first == Some(expected) {
                    for frame in expected..id {
                        messages.push(Feedback::UdpNack {
                            session: self.session,
                            frame,
                            missing: None,
                        });
                        if messages.len() >= MAX_PENDING {
                            return (messages, false);
                        }
                    }
                }
                expected = id + 1;
                if now >= part.since + NACK_DELAY
                    && (!self.waiting_key || part.parts[0].is_none() || part.key())
                {
                    for range in part.missing() {
                        messages.push(Feedback::UdpNack {
                            session: self.session,
                            frame: id,
                            missing: Some(range),
                        });
                        if messages.len() >= MAX_PENDING {
                            return (messages, false);
                        }
                    }
                }
            }
        }
        (messages, false)
    }
}
