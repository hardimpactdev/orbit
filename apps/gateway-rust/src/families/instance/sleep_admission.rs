//! Thread refresh before the sleep worker issues the hibernation order.

use std::{future::Future, time::Duration};

/// Conn implements this hook and owns its extension and thread-index settings.
pub(crate) trait BeforeSleep {
    fn refresh_threads(&self, instance: i64) -> impl Future<Output = laravel::Result<()>> + Send;
}

/// Adapter for the key-holding worker. Conn owns lookup and request policy.
pub(crate) struct ConnBeforeSleep;

impl BeforeSleep for ConnBeforeSleep {
    async fn refresh_threads(&self, instance: i64) -> laravel::Result<()> {
        crate::families::conn_tasks::refresh_conn_threads_before_sleep(instance).await;
        Ok(())
    }
}

/// Call outside the writer reservation. Recheck the queued Operation and its
/// runtime identity before issuing the hibernation order.
#[allow(
    dead_code,
    reason = "The public sleep route awaits the Conn implementation"
)]
pub(crate) async fn refresh_before_hibernation(instance: i64, conn: &impl BeforeSleep) {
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
        refresh_before_hibernation(31, &conn).await;
        assert_eq!(conn.0.load(Ordering::Relaxed), 31);
    }
}
