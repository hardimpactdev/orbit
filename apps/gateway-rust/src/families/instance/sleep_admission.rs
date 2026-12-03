//! Thread refresh between sleep preflight and the admission write transaction.

use std::{future::Future, time::Duration};

/// Conn implements this hook and owns its extension and thread-index settings.
pub(crate) trait BeforeSleep {
    fn refresh_threads(&self, instance: i64) -> impl Future<Output = laravel::Result<()>> + Send;
}

/// Call after the unlocked sleep checks find no open managed sleep. Recheck
/// admissibility under the write reservation after this returns.
#[allow(
    dead_code,
    reason = "The public sleep route awaits the Conn implementation"
)]
pub(crate) async fn refresh_before_admission(instance: i64, conn: &impl BeforeSleep) {
    match tokio::time::timeout(Duration::from_secs(3), conn.refresh_threads(instance)).await {
        Ok(Ok(())) => {}
        Ok(Err(_)) => tracing::warn!(instance_id = instance, "Pre-sleep thread refresh failed"),
        Err(_) => tracing::warn!(instance_id = instance, "Pre-sleep thread refresh timed out"),
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicI64, Ordering};

    use super::*;

    #[derive(Default)]
    struct FailingRefresh(AtomicI64);

    impl BeforeSleep for FailingRefresh {
        async fn refresh_threads(&self, instance: i64) -> laravel::Result<()> {
            self.0.store(instance, Ordering::Relaxed);
            Err(laravel::abort_with(503, "conn.thread_refresh_unavailable"))
        }
    }

    #[tokio::test]
    async fn a_failed_refresh_leaves_sleep_admission_free_to_proceed() {
        let conn = FailingRefresh::default();
        refresh_before_admission(31, &conn).await;
        assert_eq!(conn.0.load(Ordering::Relaxed), 31);
    }
}
