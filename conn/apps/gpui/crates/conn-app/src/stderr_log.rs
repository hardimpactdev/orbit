//! Prints GPUI's warnings and errors to stderr. GPUI reports dropped frames, failed draws and
//! similar problems only through the `log` facade, which stays silent without a logger.
//! VM presentation stats and screen session events (connect, close, refusal, UDP fallback) go
//! to the handover log even when stderr is discarded, so a lag or drop can be lined up with the
//! Remote Control service's and helper's own logs.

const VM_STREAM_STATS: &str = "conn::vm_stream_stats";
/// The screen session's events, as `conn-panel-device` logs them.
const VM_STREAM: &str = "conn::vm_stream";

/// Info lines that belong in the handover log.
fn to_handover(target: &str) -> bool {
    target == VM_STREAM_STATS || target == VM_STREAM
}

struct StderrLog;

impl log::Log for StderrLog {
    fn enabled(&self, metadata: &log::Metadata<'_>) -> bool {
        if metadata.level() <= log::Level::Warn {
            return true;
        }
        if metadata.level() == log::Level::Info && to_handover(metadata.target()) {
            return true;
        }
        #[cfg(feature = "hot-reload")]
        if metadata.level() <= log::Level::Info && metadata.target().starts_with("gpui::hot_reload")
        {
            return true;
        }
        false
    }

    fn log(&self, record: &log::Record<'_>) {
        if !self.enabled(record.metadata()) {
            return;
        }
        if to_handover(record.target()) {
            crate::handover::note(record.args());
        } else {
            eprintln!("{} {}: {}", record.level(), record.target(), record.args());
        }
    }

    fn flush(&self) {}
}

static LOGGER: StderrLog = StderrLog;

/// Installs the logger once at startup. A second call (or another logger) is ignored.
pub(crate) fn install() {
    if log::set_logger(&LOGGER).is_ok() {
        log::set_max_level(log::LevelFilter::Info);
    }
}

#[cfg(test)]
mod tests {
    use log::{Level, Log as _, Metadata};

    use super::LOGGER;

    fn enabled(target: &str, level: Level) -> bool {
        LOGGER.enabled(&Metadata::builder().target(target).level(level).build())
    }

    #[test]
    fn vm_stats_and_session_events_are_enabled_at_info() {
        for target in ["conn::vm_stream_stats", "conn::vm_stream"] {
            assert!(enabled(target, Level::Info), "{target}");
            assert!(!enabled(target, Level::Debug), "{target}");
        }
    }

    #[test]
    fn other_targets_stay_at_warn() {
        for target in [
            "gpui",
            "conn::vm_stream_stats_extra",
            "conn::vm_stream_extra",
        ] {
            assert!(enabled(target, Level::Warn), "{target}");
            assert!(!enabled(target, Level::Info), "{target}");
            assert!(!enabled(target, Level::Debug), "{target}");
        }
    }
}
