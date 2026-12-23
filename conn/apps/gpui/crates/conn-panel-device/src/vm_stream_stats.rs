//! Per-stream counts and latency from decoded-frame storage to the first surface paint.

use conn_client::screen::ScreenTransportStats;
use std::time::{Duration, Instant};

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

    pub(super) fn flush(
        &mut self,
        now: Instant,
        transport: ScreenTransportStats,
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
        let line = format!(
            "vm_stream_stats fps={fps:.1} decode_to_present_p50_ms={:.2} decode_to_present_p95_ms={:.2} skipped={} carrier={} packets_resent={} frames_needing_keyframe={}",
            percentile_ms(50),
            percentile_ms(95),
            self.skipped,
            if transport.udp { "udp" } else { "ws" },
            transport.packets_resent,
            transport.frames_needing_keyframe,
        );
        self.samples.clear();
        self.skipped = 0;
        Some(line)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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
                    }
                )
                .as_deref(),
            Some(
                "vm_stream_stats fps=16.0 decode_to_present_p50_ms=10.00 decode_to_present_p95_ms=19.00 skipped=0 carrier=udp packets_resent=12 frames_needing_keyframe=2"
            )
        );
    }

    #[test]
    fn empty_intervals_are_silent() {
        let start = Instant::now();
        let mut stats = VmStreamStats::new(start);
        assert_eq!(
            stats.flush(start + REPORT_INTERVAL, ScreenTransportStats::default()),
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
                    ScreenTransportStats::default()
                )
                .as_deref(),
            Some(
                "vm_stream_stats fps=1.0 decode_to_present_p50_ms=0.00 decode_to_present_p95_ms=0.00 skipped=0 carrier=ws packets_resent=0 frames_needing_keyframe=0"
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
                .flush(start + REPORT_INTERVAL, ScreenTransportStats::default())
                .as_deref(),
            Some(
                "vm_stream_stats fps=2.0 decode_to_present_p50_ms=4.00 decode_to_present_p95_ms=4.00 skipped=4 carrier=ws packets_resent=0 frames_needing_keyframe=0"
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
                ScreenTransportStats::default()
            ),
            None
        );
        assert_eq!(
            stats
                .flush(start + REPORT_INTERVAL, ScreenTransportStats::default())
                .as_deref(),
            Some(
                "vm_stream_stats fps=1.0 decode_to_present_p50_ms=3.00 decode_to_present_p95_ms=3.00 skipped=0 carrier=ws packets_resent=0 frames_needing_keyframe=0"
            )
        );
        stats.present(stamp, start + REPORT_INTERVAL);
        assert_eq!(
            stats.flush(start + REPORT_INTERVAL * 2, ScreenTransportStats::default()),
            None
        );
    }
}
