//! Per-stream counts and latency from decoded-frame storage to the first surface paint.

use conn_client::screen::{ScreenCodec, ScreenTransportStats};
use std::fmt::Write as _;
use std::time::{Duration, Instant};

use super::vm_stream::VmConfig;

pub(super) const REPORT_INTERVAL: Duration = Duration::from_secs(1);

#[derive(Clone, Copy, Debug)]
pub(super) struct FrameStamp {
    pub(super) sequence: u64,
    pub(super) decoded_at: Instant,
}

pub(super) struct VmStreamStats {
    since: Instant,
    last_presented: u64,
    skipped: u64,
    samples: Vec<Duration>,
}

impl VmStreamStats {
    pub(super) fn new(now: Instant) -> Self {
        Self {
            since: now,
            last_presented: 0,
            skipped: 0,
            samples: Vec::new(),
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
    }

    /// The report for the interval that ended at `now`, with the stream's geometry and codec
    /// from `config` (the newest `config`, `None` before the first).
    pub(super) fn flush(
        &mut self,
        now: Instant,
        transport: ScreenTransportStats,
        config: Option<&VmConfig>,
    ) -> Option<String> {
        let elapsed = now.duration_since(self.since);
        if elapsed < REPORT_INTERVAL {
            return None;
        }
        self.since = now;
        let count = self.samples.len();
        if count == 0 {
            return None;
        }
        self.samples.sort_unstable();
        let percentile_ms =
            |p: usize| self.samples[(count * p).div_ceil(100) - 1].as_secs_f64() * 1000.0;
        let fps = count as f64 / elapsed.as_secs_f64();
        let mut line = format!(
            "vm_stream_stats fps={fps:.1} decode_to_present_p50_ms={:.2} decode_to_present_p95_ms={:.2} skipped={} carrier={} packets_resent={} frames_needing_keyframe={}",
            percentile_ms(50),
            percentile_ms(95),
            self.skipped,
            if transport.udp { "udp" } else { "ws" },
            transport.packets_resent,
            transport.frames_needing_keyframe,
        );
        line.push(' ');
        line.push_str(&shape(config));
        self.samples.clear();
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

    #[test]
    fn reports_nearest_rank_percentiles_and_fps_over_elapsed_time() {
        let start = Instant::now();
        let mut stats = VmStreamStats::new(start);
        for sequence in 1..=20 {
            let decoded_at = start + Duration::from_millis(sequence * 50);
            let delay = Duration::from_millis(21 - sequence);
            stats.present(
                FrameStamp {
                    sequence,
                    decoded_at,
                },
                decoded_at + delay,
            );
        }
        assert_eq!(
            stats
                .flush(
                    start + Duration::from_millis(1250),
                    ScreenTransportStats {
                        udp: true,
                        packets_resent: 12,
                        frames_needing_keyframe: 2
                    },
                    Some(&config((1644, 1500), (3288, 3000), ScreenCodec::Hevc)),
                )
                .as_deref(),
            Some(
                "vm_stream_stats fps=16.0 decode_to_present_p50_ms=10.00 decode_to_present_p95_ms=19.00 skipped=0 carrier=udp packets_resent=12 frames_needing_keyframe=2 logical=1644x1500 encoded=3288x3000 scale=2.000 codec=hevc"
            )
        );
    }

    #[test]
    fn empty_intervals_are_silent() {
        let start = Instant::now();
        let mut stats = VmStreamStats::new(start);
        assert_eq!(
            stats.flush(
                start + REPORT_INTERVAL,
                ScreenTransportStats::default(),
                None
            ),
            None
        );
        let decoded_at = start + REPORT_INTERVAL;
        stats.present(
            FrameStamp {
                sequence: 1,
                decoded_at,
            },
            decoded_at,
        );
        assert_eq!(
            stats
                .flush(
                    decoded_at + REPORT_INTERVAL,
                    ScreenTransportStats::default(),
                    None,
                )
                .as_deref(),
            Some(
                "vm_stream_stats fps=1.0 decode_to_present_p50_ms=0.00 decode_to_present_p95_ms=0.00 skipped=0 carrier=ws packets_resent=0 frames_needing_keyframe=0 logical=none encoded=none scale=none codec=none"
            )
        );
    }

    #[test]
    fn replacements_count_as_skips_instead_of_samples() {
        let start = Instant::now();
        let mut stats = VmStreamStats::new(start);
        for sequence in [3, 6] {
            let decoded_at = start + Duration::from_millis(sequence * 10);
            stats.present(
                FrameStamp {
                    sequence,
                    decoded_at,
                },
                decoded_at + Duration::from_millis(4),
            );
        }
        assert_eq!(
            stats
                .flush(
                    start + REPORT_INTERVAL,
                    ScreenTransportStats::default(),
                    None
                )
                .as_deref(),
            Some(
                "vm_stream_stats fps=2.0 decode_to_present_p50_ms=4.00 decode_to_present_p95_ms=4.00 skipped=4 carrier=ws packets_resent=0 frames_needing_keyframe=0 logical=none encoded=none scale=none codec=none"
            )
        );
    }

    #[test]
    fn repaints_never_resample_a_frame_even_across_reports() {
        let start = Instant::now();
        let mut stats = VmStreamStats::new(start);
        let stamp = FrameStamp {
            sequence: 1,
            decoded_at: start,
        };
        stats.present(stamp, start + Duration::from_millis(3));
        stats.present(stamp, start + Duration::from_millis(500));
        assert_eq!(
            stats.flush(
                start + Duration::from_millis(999),
                ScreenTransportStats::default(),
                None,
            ),
            None
        );
        assert_eq!(
            stats
                .flush(
                    start + REPORT_INTERVAL,
                    ScreenTransportStats::default(),
                    None
                )
                .as_deref(),
            Some(
                "vm_stream_stats fps=1.0 decode_to_present_p50_ms=3.00 decode_to_present_p95_ms=3.00 skipped=0 carrier=ws packets_resent=0 frames_needing_keyframe=0 logical=none encoded=none scale=none codec=none"
            )
        );
        stats.present(stamp, start + REPORT_INTERVAL);
        assert_eq!(
            stats.flush(
                start + REPORT_INTERVAL * 2,
                ScreenTransportStats::default(),
                None
            ),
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
