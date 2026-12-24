//! Remote Control's optional UDP carrier. Only the bind and tagged access units
//! are datagrams. All other messages use the authenticated screen WebSocket.
//!
//! These extensions are Rust-only: the helper never sees them. The service strips feedback
//! before relaying and adds the offer and barriers itself.

use serde::{Deserialize, Serialize};

use crate::{MAX_SCREEN_FRAME_BYTES, ScreenClientMessage, ScreenServerMessage};

/// Leaves room for the header, UDP and IPv6 inside a 1280-byte tunnel MTU.
pub const PAYLOAD: usize = 1184;
/// The fixed video datagram header. `sent_ms` is bytes 36 to 39.
pub const HEADER: usize = 44;
/// Version marker, session number and one-time capability.
pub const BIND_BYTES: usize = 28;
/// Receive into one extra byte to detect truncated datagrams.
pub const MAX_PACKET: usize = HEADER + PAYLOAD;

/// A capability for one bind. The independent session number fences late data
/// without copying the capability into video packets or feedback.
#[derive(Serialize, Deserialize, PartialEq, Eq)]
pub struct Offer {
    /// Public stream identifier.
    pub session: u64,
    token: [u8; 16],
}

impl std::fmt::Debug for Offer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Offer([redacted])")
    }
}

impl Offer {
    /// Use fresh OS randomness for each viewer.
    #[must_use]
    pub fn new(random: [u8; 24]) -> Self {
        let (session, token) = random.split_first_chunk::<8>().expect("24 bytes");
        Self {
            session: u64::from_be_bytes(*session),
            token: token.try_into().expect("16 bytes"),
        }
    }

    /// Extend only the outgoing viewer hello, never the helper cache.
    #[must_use]
    pub fn hello(&self, text: &str) -> Option<String> {
        let mut value: serde_json::Value = serde_json::from_str(text).ok()?;
        if value.get("type")? != "hello" {
            return None;
        }
        value["udp_v1"] = serde_json::to_value(self).ok()?;
        Some(value.to_string())
    }

    /// Ignore missing, malformed and unsupported offers.
    #[must_use]
    pub fn parse_hello(payload: &[u8]) -> Option<Self> {
        #[derive(Deserialize)]
        struct Hello {
            r#type: String,
            udp_v1: Offer,
        }
        let hello: Hello = serde_json::from_slice(payload).ok()?;
        (hello.r#type == "hello").then_some(hello.udp_v1)
    }

    /// First datagram from the viewer, and its keepalive: the viewer sends it again whenever
    /// the carrier has been quiet for a while, so relays that expire idle flows (VMPal after
    /// 60 s) keep this one through a paused or still screen. The service ignores repeats.
    #[must_use]
    pub fn bind(&self) -> [u8; BIND_BYTES] {
        let mut packet = [0; BIND_BYTES];
        packet[..4].copy_from_slice(b"RCB1");
        packet[4..12].copy_from_slice(&self.session.to_be_bytes());
        packet[12..].copy_from_slice(&self.token);
        packet
    }
}

/// Ordered WebSocket barriers. A record is identified by the first UDP frame
/// that can use it, even when the helper repeats a record in the same epoch.
#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Barrier {
    /// Sent after binding and after each subsequent decoder record.
    UdpReady {
        /// Config that owns this record.
        epoch: u64,
        /// First frame using this record.
        first: u64,
    },
    /// Discard in-flight media and wait for a WebSocket keyframe.
    UdpStop,
}

/// Viewer feedback travels on the WebSocket that received the offer.
#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Feedback {
    /// Highest contiguous complete frame or a new independent keyframe.
    UdpReport {
        /// Stream from the offer.
        session: u64,
        /// Last completed frame.
        frame: u64,
    },
    /// Request one missing range.
    UdpNack {
        /// Stream from the offer.
        session: u64,
        /// Missing or incomplete frame.
        frame: u64,
        /// Inclusive fragment range, or the whole frame when no fragment arrived.
        missing: Option<[u16; 2]>,
    },
}

/// A text message from the viewer, parsed once: UDP feedback for the service or a message
/// for the helper.
#[derive(Clone, Debug, PartialEq, Deserialize)]
#[serde(untagged)]
pub enum ViewerText {
    /// Consumed by the service.
    Feedback(Feedback),
    /// Relayed to the helper.
    Client(ScreenClientMessage),
}

impl ViewerText {
    /// `None` for text that is neither.
    #[must_use]
    pub fn parse(text: &str) -> Option<Self> {
        serde_json::from_str(text).ok()
    }
}

/// A text message from the service, parsed once: a UDP barrier or a helper message.
#[derive(Clone, Debug, PartialEq, Deserialize)]
#[serde(untagged)]
pub enum ServiceText {
    /// Consumed by the viewer's UDP receiver.
    Barrier(Barrier),
    /// A message the helper sent.
    Server(ScreenServerMessage),
}

impl ServiceText {
    /// The message in `payload`.
    ///
    /// # Errors
    /// The JSON is neither a [`Barrier`] nor a [`ScreenServerMessage`].
    pub fn parse(payload: &[u8]) -> Result<Self, serde_json::Error> {
        serde_json::from_slice(payload)
    }
}

/// Metadata common to all fragments of one tagged access unit.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Frame {
    /// Stream from the offer.
    pub session: u64,
    /// Config epoch.
    pub epoch: u64,
    /// First frame for the decoder record.
    pub first: u64,
    /// Monotonic across the entire viewer session, starting at one.
    pub id: u64,
    /// Milliseconds at the sender modulo 2^32.
    pub sent_ms: u32,
}

/// A borrowed, length-checked video datagram.
#[derive(Debug, PartialEq, Eq)]
pub struct Packet<'a> {
    /// Frame identity.
    pub frame: Frame,
    /// Zero-based fragment number.
    pub index: u16,
    /// Number of fragments.
    pub count: u16,
    /// Whether this packet answers a NACK.
    pub resent: bool,
    /// A slice of the tagged binary message.
    pub data: &'a [u8],
}

impl Frame {
    /// Encode a fragment into reusable scratch space. All numbers are big endian.
    pub fn packet<'a>(
        &self,
        bytes: &[u8],
        index: u16,
        resent: bool,
        out: &'a mut [u8; MAX_PACKET],
    ) -> Option<&'a [u8]> {
        if bytes.len() > MAX_SCREEN_FRAME_BYTES {
            return None;
        }
        let start = usize::from(index) * PAYLOAD;
        let data = bytes.get(start..bytes.len().min(start + PAYLOAD))?;
        if data.is_empty() {
            return None;
        }
        let count = u16::try_from(bytes.len().div_ceil(PAYLOAD)).ok()?;
        out[..3].copy_from_slice(b"RC1");
        out[3] = u8::from(resent);
        out[4..12].copy_from_slice(&self.session.to_be_bytes());
        out[12..20].copy_from_slice(&self.epoch.to_be_bytes());
        out[20..28].copy_from_slice(&self.first.to_be_bytes());
        out[28..36].copy_from_slice(&self.id.to_be_bytes());
        out[36..40].copy_from_slice(&self.sent_ms.to_be_bytes());
        out[40..42].copy_from_slice(&index.to_be_bytes());
        out[42..44].copy_from_slice(&count.to_be_bytes());
        out[HEADER..HEADER + data.len()].copy_from_slice(data);
        Some(&out[..HEADER + data.len()])
    }
}

impl<'a> Packet<'a> {
    /// Reject bad versions, lengths and fragment coordinates before allocating.
    #[must_use]
    pub fn parse(bytes: &'a [u8]) -> Option<Self> {
        let data = bytes.get(HEADER..)?;
        if &bytes[..3] != b"RC1" || bytes[3] > 1 || data.is_empty() || data.len() > PAYLOAD {
            return None;
        }
        let frame = Frame {
            session: u64::from_be_bytes(bytes[4..12].try_into().ok()?),
            epoch: u64::from_be_bytes(bytes[12..20].try_into().ok()?),
            first: u64::from_be_bytes(bytes[20..28].try_into().ok()?),
            id: u64::from_be_bytes(bytes[28..36].try_into().ok()?),
            sent_ms: u32::from_be_bytes(bytes[36..40].try_into().ok()?),
        };
        let index = u16::from_be_bytes(bytes[40..42].try_into().ok()?);
        let count = u16::from_be_bytes(bytes[42..44].try_into().ok()?);
        if frame.first == 0
            || frame.id < frame.first
            || frame.id == u64::MAX
            || index >= count
            || usize::from(count) > MAX_SCREEN_FRAME_BYTES.div_ceil(PAYLOAD)
            || (index + 1 < count && data.len() != PAYLOAD)
            || usize::from(index) * PAYLOAD + data.len() > MAX_SCREEN_FRAME_BYTES
        {
            return None;
        }
        Some(Self {
            frame,
            index,
            count,
            resent: bytes[3] == 1,
            data,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn viewer_and_service_text_parse_once_into_the_right_kind() {
        assert_eq!(
            ViewerText::parse(r#"{"type":"udp_report","session":1,"frame":2}"#),
            Some(ViewerText::Feedback(Feedback::UdpReport {
                session: 1,
                frame: 2
            }))
        );
        assert_eq!(
            ViewerText::parse(r#"{"type":"udp_nack","session":1,"frame":2,"missing":[0,3]}"#),
            Some(ViewerText::Feedback(Feedback::UdpNack {
                session: 1,
                frame: 2,
                missing: Some([0, 3])
            }))
        );
        assert_eq!(
            ViewerText::parse(r#"{"type":"claim_control"}"#),
            Some(ViewerText::Client(ScreenClientMessage::ClaimControl)),
            "the legacy claim still parses, as a no-op for the service"
        );
        for invalid in [
            r#"{"type":"udp_report","session":1}"#,
            r#"{"type":"nope"}"#,
            "not json",
        ] {
            assert_eq!(ViewerText::parse(invalid), None, "{invalid}");
        }
        assert_eq!(
            ServiceText::parse(br#"{"type":"udp_ready","epoch":3,"first":9}"#).unwrap(),
            ServiceText::Barrier(Barrier::UdpReady { epoch: 3, first: 9 })
        );
        assert_eq!(
            ServiceText::parse(br#"{"type":"udp_stop"}"#).unwrap(),
            ServiceText::Barrier(Barrier::UdpStop)
        );
        assert_eq!(
            ServiceText::parse(br#"{"type":"pong","ts":5}"#).unwrap(),
            ServiceText::Server(ScreenServerMessage::Pong { ts: Some(5) })
        );
        assert!(ServiceText::parse(br#"{"type":"udp_ready","epoch":3}"#).is_err());
    }

    #[test]
    fn sent_ms_stays_at_bytes_36_to_39_of_the_44_byte_header() {
        let frame = Frame {
            session: 1,
            epoch: 2,
            first: 3,
            id: 4,
            sent_ms: 0xA1B2_C3D4,
        };
        let mut out = [0; MAX_PACKET];
        let packet = frame.packet(&[7; 5], 0, false, &mut out).unwrap();
        assert_eq!(HEADER, 44);
        assert_eq!(&packet[36..40], &[0xA1, 0xB2, 0xC3, 0xD4]);
        assert_eq!(Packet::parse(packet).unwrap().frame.sent_ms, 0xA1B2_C3D4);
    }

    #[test]
    fn udp_offer_is_optional_and_redacted() {
        let offer = Offer::new([173; 24]);
        let plain = r#"{"type":"hello","control_granted":true}"#;
        assert_eq!(Offer::parse_hello(plain.as_bytes()), None);
        let hello = offer.hello(plain).unwrap();
        assert_eq!(Offer::parse_hello(hello.as_bytes()), Some(offer));
        assert_eq!(
            format!("{:?}", Offer::parse_hello(hello.as_bytes())),
            "Some(Offer([redacted]))"
        );
        assert!(Offer::parse_hello(hello.replace("hello", "clipboard").as_bytes()).is_none());
        assert!(Offer::parse_hello(hello.replace("173", "999").as_bytes()).is_none());
    }

    #[test]
    fn udp_fixed_wire_and_malformed_fragments() {
        let frame = Frame {
            session: 8,
            epoch: 5,
            first: 3,
            id: 4,
            sent_ms: 9,
        };
        let mut out = [0; MAX_PACKET];
        let bytes = [2; PAYLOAD + 1];
        let first = frame.packet(&bytes, 0, false, &mut out).unwrap();
        assert_eq!(first.len(), MAX_PACKET);
        for n in 0..MAX_PACKET {
            assert!(Packet::parse(&first[..n]).is_none());
        }
        let last = frame.packet(&bytes, 1, true, &mut out).unwrap();
        assert_eq!(
            Packet::parse(last),
            Some(Packet {
                frame,
                index: 1,
                count: 2,
                resent: true,
                data: &[2]
            })
        );
        out[42..].fill(0);
        assert!(Packet::parse(&out).is_none());
    }
}
