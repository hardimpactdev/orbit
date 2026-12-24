//! Per-stream counts and latency, from decode to the first surface paint, reported once a second
//! to `handover.log` as `vm_stream_stats`.
//!
//! An interval with presented frames always reports. An interval without frames reports only
//! when something is wrong or changing: media arrived but nothing was shown, a resend, a lost
//! frame, a UDP fallback, a carrier change or an active recovery (deltas dropped or a keyframe
//! awaited by the socket, the relay or the decoder). A healthy idle desktop, with at most control
//! traffic such as a `pong`, stays quiet.

use conn_client::screen::{ScreenCodec, ScreenTransportStats};
use std::fmt::Write as _;
use std::time::{Duration, Instant};

use super::vm_stream::VmConfig;

pub(super) const REPORT_INTERVAL: Duration = Duration::from_secs(1);

#[derive(Clone, Copy, Debug)]
pub(super) struct FrameStamp {
    pub(super) sequence: u64,
    pub(super) decoded_at: Instant,
    /// How long VideoToolbox took to decode the frame.
    pub(super) decode: Duration,
}

/// What the session observed in an interval besides presented frames.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) struct VmStreamSample {
    pub(super) transport: ScreenTransportStats,
    /// The newest WebSocket ping round trip on this socket, `None` before the first `pong`.
    pub(super) rtt_ms: Option<u64>,
    /// Deltas are being dropped or the decoder waits for a keyframe.
    pub(super) recovering: bool,
}

pub(super) struct VmStreamStats {
    /// The target's log label (`instance:<id>` or `node:<name>`).
    target: String,
    since: Instant,
    last_presented: u64,
    skipped: u64,
    /// Decode to present.
    samples: Vec<Duration>,
    /// VideoToolbox decode durations of the presented frames.
    decode: Vec<Duration>,
    /// The carrier at the previous report: `true` for UDP.
    carrier: Option<bool>,
}

/// Nearest-rank p50 and p95 in milliseconds, or `none` for both without samples.
fn percentiles(samples: &mut [Duration]) -> (String, String) {
    if samples.is_empty() {
        return ("none".to_owned(), "none".to_owned());
    }
    samples.sort_unstable();
    let count = samples.len();
    let at = |p: usize| {
        let ms = samples[(count * p).div_ceil(100) - 1].as_secs_f64() * 1000.0;
        format!("{ms:.2}")
    };
    (at(50), at(95))
}

impl VmStreamStats {
    pub(super) fn new(now: Instant, target: impl Into<String>) -> Self {
        Self {
            target: target.into(),
            since: now,
            last_presented: 0,
            skipped: 0,
            samples: Vec::new(),
            decode: Vec::new(),
            carrier: None,
        }
    }

    pub(super) fn present(&mut self, stamp: FrameStamp, now: Instant) {
        if stamp.sequence <= self.last_presented {
            return;
        }
        // Gaps include replacements both in the decoder slot and before the panel paints.
        self.skipped += stamp.sequence - self.last_presented - 1;
        self.last_presented = stamp.sequence;
        self.samples.push(now.duration_since(stamp.decoded_at));
        self.decode.push(stamp.decode);
    }

    /// The report for the interval that ended at `now`, with the stream's geometry and codec
    /// from `config` (the newest `config`, `None` before the first).
    pub(super) fn flush(
        &mut self,
        now: Instant,
        sample: VmStreamSample,
        config: Option<&VmConfig>,
    ) -> Option<String> {
        let elapsed = now.duration_since(self.since);
        if elapsed < REPORT_INTERVAL {
            return None;
        }
        self.since = now;
        let transport = sample.transport;
        let carrier_changed = self.carrier.is_some_and(|udp| udp != transport.udp);
        self.carrier = Some(transport.udp);
        let count = self.samples.len();
        let eventful = transport.video_bytes > 0
            || transport.packets_resent > 0
            || transport.frames_needing_keyframe > 0
            || transport.udp_fallbacks > 0
            || carrier_changed
            || sample.recovering;
        if count == 0 && !eventful {
            return None;
        }
        let seconds = elapsed.as_secs_f64();
        let fps = count as f64 / seconds;
        let mbps = transport.bytes_received as f64 * 8.0 / seconds / 1_000_000.0;
        let (decode_p50, decode_p95) = percentiles(&mut self.decode);
        let (present_p50, present_p95) = percentiles(&mut self.samples);
        let rtt = sample
            .rtt_ms
            .map_or_else(|| "none".to_owned(), |ms| ms.to_string());
        let mut line = format!(
            "vm_stream_stats target={} fps={fps:.1} mbps={mbps:.2} decode_p50_ms={decode_p50} decode_p95_ms={decode_p95} decode_to_present_p50_ms={present_p50} decode_to_present_p95_ms={present_p95} rtt_ms={rtt} skipped={} carrier={} packets_resent={} frames_needing_keyframe={} udp_fallbacks={} recovering={}",
            self.target,
            self.skipped,
            if transport.udp { "udp" } else { "ws" },
            transport.packets_resent,
            transport.frames_needing_keyframe,
            transport.udp_fallbacks,
            sample.recovering,
        );
        line.push(' ');
        line.push_str(&shape(config));
        self.samples.clear();
        self.decode.clear();
        self.skipped = 0;
        Some(line)
    }
}

/// `logical`, `encoded`, the effective `scale` (encoded over logical width) and `codec`, so a
/// stream that is not at exact 2× shows in the log.
fn shape(config: Option<&VmConfig>) -> String {
    let Some(config) = config else {
        return "logical=none encoded=none scale=none codec=none".to_owned();
    };
    let mut out = format!(
        "logical={}x{} encoded={}x{} scale=",
        config.logical_width, config.logical_height, config.encoded_width, config.encoded_height
    );
    if config.logical_width == 0 {
        out.push_str("none");
    } else {
        let scale = f64::from(config.encoded_width) / f64::from(config.logical_width);
        let _ = write!(out, "{scale:.3}");
    }
    out.push_str(match config.codec {
        ScreenCodec::H264 => " codec=h264",
        ScreenCodec::Hevc => " codec=hevc",
    });
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use conn_client::screen::ScreenDisplayMode;

    const TAIL: &str = "logical=none encoded=none scale=none codec=none";

    fn config(logical: (u32, u32), encoded: (u32, u32), codec: ScreenCodec) -> VmConfig {
        VmConfig {
            epoch: 1,
            logical_width: logical.0,
            logical_height: logical.1,
            encoded_width: encoded.0,
            encoded_height: encoded.1,
            mode: Some(ScreenDisplayMode::Dynamic),
            codec,
        }
    }

    fn stamp(sequence: u64, decoded_at: Instant, decode_ms: u64) -> FrameStamp {
        FrameStamp {
            sequence,
            decoded_at,
            decode: Duration::from_millis(decode_ms),
        }
    }

    fn stats(start: Instant) -> VmStreamStats {
        VmStreamStats::new(start, "instance:263")
    }

    #[test]
    fn reports_target_mbps_decode_and_present_percentiles_and_rtt() {
        let start = Instant::now();
        let mut stats = stats(start);
        for sequence in 1..=20 {
            let decoded_at = start + Duration::from_millis(sequence * 50);
            let delay = Duration::from_millis(21 - sequence);
            stats.present(stamp(sequence, decoded_at, sequence), decoded_at + delay);
        }
        assert_eq!(
            stats
                .flush(
                    start + Duration::from_millis(1250),
                    VmStreamSample {
                        transport: ScreenTransportStats {
                            udp: true,
                            packets_resent: 12,
                            frames_needing_keyframe: 2,
                            // 2.5 MB over 1.25 s is 16 Mbit/s.
                            bytes_received: 2_500_000,
                            video_bytes: 2_499_000,
                            udp_fallbacks: 0,
                            udp_fallback_reason: None,
                            recovering: false,
                        },
                        rtt_ms: Some(7),
                        recovering: false,
                    },
                    Some(&config((1644, 1500), (3288, 3000), ScreenCodec::Hevc)),
                )
                .as_deref(),
            Some(
                "vm_stream_stats target=instance:263 fps=16.0 mbps=16.00 decode_p50_ms=10.00 decode_p95_ms=19.00 decode_to_present_p50_ms=10.00 decode_to_present_p95_ms=19.00 rtt_ms=7 skipped=0 carrier=udp packets_resent=12 frames_needing_keyframe=2 udp_fallbacks=0 recovering=false logical=1644x1500 encoded=3288x3000 scale=2.000 codec=hevc"
            )
        );
    }

    #[test]
    fn decode_time_is_reported_apart_from_decode_to_present() {
        let start = Instant::now();
        let mut stats = stats(start);
        stats.present(stamp(1, start, 3), start + Duration::from_millis(9));
        let line = stats
            .flush(start + REPORT_INTERVAL, VmStreamSample::default(), None)
            .unwrap();
        assert!(
            line.contains(" decode_p50_ms=3.00 decode_p95_ms=3.00 decode_to_present_p50_ms=9.00 decode_to_present_p95_ms=9.00 "),
            "{line}"
        );
        assert!(line.contains(" rtt_ms=none "), "no pong yet: {line}");
    }

    #[test]
    fn healthy_idle_intervals_are_silent() {
        let start = Instant::now();
        let mut stats = stats(start);
        let idle = VmStreamSample {
            // A pong or two of control traffic is not a stream problem.
            transport: ScreenTransportStats {
                bytes_received: 40,
                ..ScreenTransportStats::default()
            },
            rtt_ms: Some(4),
            recovering: false,
        };
        for second in 1..=3 {
            assert_eq!(
                stats.flush(start + REPORT_INTERVAL * second, idle, None),
                None
            );
        }
        let decoded_at = start + REPORT_INTERVAL * 3;
        stats.present(stamp(1, decoded_at, 0), decoded_at);
        assert_eq!(
            stats
                .flush(
                    decoded_at + REPORT_INTERVAL,
                    VmStreamSample::default(),
                    None
                )
                .as_deref(),
            Some(&*format!(
                "vm_stream_stats target=instance:263 fps=1.0 mbps=0.00 decode_p50_ms=0.00 decode_p95_ms=0.00 decode_to_present_p50_ms=0.00 decode_to_present_p95_ms=0.00 rtt_ms=none skipped=0 carrier=ws packets_resent=0 frames_needing_keyframe=0 udp_fallbacks=0 recovering=false {TAIL}"
            ))
        );
    }

    #[test]
    fn zero_frame_recovery_intervals_report_with_no_sample_percentiles_then_go_quiet() {
        let start = Instant::now();
        let mut stats = stats(start);
        // On UDP before the freeze.
        let udp = VmStreamSample {
            transport: ScreenTransportStats {
                udp: true,
                ..ScreenTransportStats::default()
            },
            ..VmStreamSample::default()
        };
        assert_eq!(stats.flush(start + REPORT_INTERVAL, udp, None), None);
        let frozen = [
            // Losses exhaust the repair window: a keyframe is asked for.
            VmStreamSample {
                transport: ScreenTransportStats {
                    udp: true,
                    frames_needing_keyframe: 3,
                    packets_resent: 5,
                    bytes_received: 250_000,
                    ..ScreenTransportStats::default()
                },
                rtt_ms: Some(11),
                recovering: true,
            },
            // Still no frame: deltas are dropped until the keyframe comes.
            VmStreamSample {
                transport: ScreenTransportStats {
                    udp: true,
                    ..ScreenTransportStats::default()
                },
                rtt_ms: Some(11),
                recovering: true,
            },
            // The service falls back to the WebSocket.
            VmStreamSample {
                transport: ScreenTransportStats {
                    udp_fallbacks: 1,
                    ..ScreenTransportStats::default()
                },
                rtt_ms: Some(11),
                recovering: false,
            },
        ];
        let mut lines = Vec::new();
        for (n, sample) in frozen.into_iter().enumerate() {
            let at = start + REPORT_INTERVAL * (u32::try_from(n).unwrap() + 2);
            lines.push(
                stats
                    .flush(at, sample, None)
                    .expect("a frozen interval reports"),
            );
        }
        assert_eq!(
            lines[0],
            format!(
                "vm_stream_stats target=instance:263 fps=0.0 mbps=2.00 decode_p50_ms=none decode_p95_ms=none decode_to_present_p50_ms=none decode_to_present_p95_ms=none rtt_ms=11 skipped=0 carrier=udp packets_resent=5 frames_needing_keyframe=3 udp_fallbacks=0 recovering=true {TAIL}"
            )
        );
        assert!(lines[1].contains(" fps=0.0 mbps=0.00 ") && lines[1].contains(" recovering=true "));
        assert!(
            lines[2].contains(" carrier=ws ") && lines[2].contains(" udp_fallbacks=1 "),
            "{}",
            lines[2]
        );
        // Healthy and idle on the WebSocket again: silence.
        assert_eq!(
            stats.flush(start + REPORT_INTERVAL * 5, VmStreamSample::default(), None),
            None
        );
    }

    #[test]
    fn a_socket_keyframe_wait_reports_every_frozen_interval_then_idle_is_quiet() {
        let start = Instant::now();
        let mut stats = stats(start);
        let waiting = |video_bytes, frames_needing_keyframe| VmStreamSample {
            transport: ScreenTransportStats {
                udp: true,
                bytes_received: video_bytes,
                video_bytes,
                frames_needing_keyframe,
                recovering: true,
                ..ScreenTransportStats::default()
            },
            rtt_ms: None,
            // As `VmStreamHandle::take_sample` folds the socket's wait in.
            recovering: true,
        };
        // The loss, then blocked deltas still arriving, then nothing but the wait.
        let frozen = [
            waiting(60_000, 1),
            waiting(30_000, 0),
            waiting(0, 0),
            waiting(0, 0),
        ];
        for (n, sample) in frozen.into_iter().enumerate() {
            let at = start + REPORT_INTERVAL * (u32::try_from(n).unwrap() + 1);
            let line = stats
                .flush(at, sample, None)
                .expect("every frozen interval reports");
            assert!(
                line.contains(" fps=0.0 ")
                    && line.contains(" decode_p50_ms=none ")
                    && line.contains(" recovering=true "),
                "{line}"
            );
        }
        // Media that shows nothing is reported even without a recovery flag.
        let unshown = VmStreamSample {
            transport: ScreenTransportStats {
                udp: true,
                video_bytes: 4_000,
                bytes_received: 4_000,
                ..ScreenTransportStats::default()
            },
            ..VmStreamSample::default()
        };
        assert!(
            stats
                .flush(start + REPORT_INTERVAL * 5, unshown, None)
                .is_some()
        );
        // Recovered and idle on the same carrier: quiet.
        let idle = VmStreamSample {
            transport: ScreenTransportStats {
                udp: true,
                bytes_received: 30,
                ..ScreenTransportStats::default()
            },
            ..VmStreamSample::default()
        };
        assert_eq!(stats.flush(start + REPORT_INTERVAL * 6, idle, None), None);
        assert_eq!(stats.flush(start + REPORT_INTERVAL * 7, idle, None), None);
    }

    #[test]
    fn a_carrier_change_alone_reports() {
        let start = Instant::now();
        let mut stats = stats(start);
        assert_eq!(
            stats.flush(start + REPORT_INTERVAL, VmStreamSample::default(), None),
            None
        );
        let udp = VmStreamSample {
            transport: ScreenTransportStats {
                udp: true,
                ..ScreenTransportStats::default()
            },
            ..VmStreamSample::default()
        };
        let line = stats.flush(start + REPORT_INTERVAL * 2, udp, None).unwrap();
        assert!(line.contains(" carrier=udp "), "{line}");
        assert_eq!(stats.flush(start + REPORT_INTERVAL * 3, udp, None), None);
    }

    #[test]
    fn replacements_count_as_skips_instead_of_samples() {
        let start = Instant::now();
        let mut stats = stats(start);
        for sequence in [3, 6] {
            let decoded_at = start + Duration::from_millis(sequence * 10);
            stats.present(
                stamp(sequence, decoded_at, 1),
                decoded_at + Duration::from_millis(4),
            );
        }
        let line = stats
            .flush(start + REPORT_INTERVAL, VmStreamSample::default(), None)
            .unwrap();
        assert!(
            line.contains(" fps=2.0 ")
                && line.contains(" decode_to_present_p50_ms=4.00 ")
                && line.contains(" skipped=4 "),
            "{line}"
        );
    }

    #[test]
    fn repaints_never_resample_a_frame_even_across_reports() {
        let start = Instant::now();
        let mut stats = stats(start);
        let stamp = stamp(1, start, 2);
        stats.present(stamp, start + Duration::from_millis(3));
        stats.present(stamp, start + Duration::from_millis(500));
        assert_eq!(
            stats.flush(
                start + Duration::from_millis(999),
                VmStreamSample::default(),
                None,
            ),
            None
        );
        let line = stats
            .flush(start + REPORT_INTERVAL, VmStreamSample::default(), None)
            .unwrap();
        assert!(
            line.contains(" fps=1.0 ") && line.contains(" decode_to_present_p50_ms=3.00 "),
            "{line}"
        );
        stats.present(stamp, start + REPORT_INTERVAL);
        assert_eq!(
            stats.flush(start + REPORT_INTERVAL * 2, VmStreamSample::default(), None),
            None
        );
    }

    #[test]
    fn reports_stream_shape_so_resampling_shows() {
        assert_eq!(
            shape(Some(&config((1644, 1500), (3288, 3000), ScreenCodec::Hevc))),
            "logical=1644x1500 encoded=3288x3000 scale=2.000 codec=hevc",
            "exact 2x over HEVC"
        );
        assert_eq!(
            shape(Some(&config((1608, 1466), (3216, 2932), ScreenCodec::H264))),
            "logical=1608x1466 encoded=3216x2932 scale=2.000 codec=h264",
            "an H.264 fallback display, shrunk to stay at 2x"
        );
        assert_eq!(
            shape(Some(&config((1644, 1500), (3216, 2934), ScreenCodec::H264))),
            "logical=1644x1500 encoded=3216x2934 scale=1.956 codec=h264",
            "a downscaled stream shows its fractional scale"
        );
        assert_eq!(
            shape(Some(&config((0, 0), (0, 0), ScreenCodec::H264))),
            "logical=0x0 encoded=0x0 scale=none codec=h264",
            "no logical size has no scale"
        );
        assert_eq!(
            shape(None),
            "logical=none encoded=none scale=none codec=none",
            "before the first config"
        );
    }
}
