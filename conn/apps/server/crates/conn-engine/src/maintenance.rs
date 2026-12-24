//! The scheduled sweep of `engine.sqlite` ([`crate::SqliteEngine::maintenance_sweep`]). Each step
//! is one bounded write (`store/maintenance.rs`); the store is let go and the runtime yields
//! between them, so live commands and streams get in.

use std::sync::Arc;

use crate::engine::Inner;
use crate::store::{
    INCREMENTAL_VACUUM_PAGES, MaintenanceReport, Reclaim, SUPERSEDED_EVENTS_KEEP, SupersededPass,
    plan_reclaim,
};

const MS_PER_DAY: u64 = 86_400_000;
/// Superseded-event windows one sweep inspects, about four million events.
const MAX_EVENT_WINDOWS: usize = 4096;
/// Expired threads one sweep cleans. More wait for the next sweep.
const MAX_THREADS: usize = 64;
/// Writes one sweep spends on old events of cleaned threads, and on old receipts.
const MAX_DRAIN_WRITES: usize = 256;
/// Incremental vacuum steps one sweep takes, 2048 pages each.
const MAX_VACUUM_STEPS: usize = 256;

/// Runs one sweep with `retention_days` (at least 1) as the window past which a settled thread
/// expires and a receipt goes.
pub(crate) async fn sweep(
    inner: &Arc<Inner>,
    retention_days: u64,
) -> Result<MaintenanceReport, String> {
    let mut report = MaintenanceReport {
        bytes_before: inner
            .db(|store| Ok::<_, String>(store.disk_bytes()))
            .await?,
        ..MaintenanceReport::default()
    };
    let now_ms = inner
        .db(|store| Ok::<_, String>(store.now_millis()))
        .await?;
    let cutoff_ms = now_ms.saturating_sub(retention_days.max(1).saturating_mul(MS_PER_DAY));

    // 1. Superseded events: on to where the pass catches up, then once more from the start,
    //    so the ones a past pass left behind as current go too.
    let mut pass = SupersededPass::default();
    for _ in 0..MAX_EVENT_WINDOWS {
        pass = inner
            .db(move |store| pass.step(store, SUPERSEDED_EVENTS_KEEP))
            .await?;
        if pass.done {
            break;
        }
        tokio::task::yield_now().await;
    }
    report.events_pruned = pass.deleted;

    // 2. Expired settled threads: their history rows go, their record and evidence stay.
    let expired = inner
        .db(move |store| store.expired_threads(cutoff_ms, MAX_THREADS))
        .await?;
    for thread_id in expired {
        if inner
            .db(move |store| store.clean_expired_thread(&thread_id, cutoff_ms, now_ms))
            .await?
        {
            report.threads_cleaned += 1;
        }
        tokio::task::yield_now().await;
    }
    for _ in 0..MAX_DRAIN_WRITES {
        let deleted = inner.db(|store| store.drain_cleaned_events()).await?;
        report.thread_events_deleted += deleted;
        if deleted < crate::store::CLEANUP_EVENT_BATCH as usize {
            break;
        }
        tokio::task::yield_now().await;
    }

    // 3. Receipts recorded before the retention window.
    for _ in 0..MAX_DRAIN_WRITES {
        let deleted = inner
            .db(move |store| store.prune_receipts_before(cutoff_ms))
            .await?;
        report.receipts_pruned += deleted;
        if deleted < crate::store::RECEIPT_PRUNE_BATCH as usize {
            break;
        }
        tokio::task::yield_now().await;
    }

    // 4. The space all that left: free pages and B-tree slack.
    let used = inner.read(|store| store.btree_used_bytes()).await?;
    let (stats, quiet) = inner
        .db(|store| Ok::<_, String>((store.page_stats()?, !store.has_open_runs()?)))
        .await?;
    match plan_reclaim(stats, used, quiet) {
        Reclaim::Vacuum => {
            inner.db(|store| store.vacuum()).await?;
            report.vacuumed = true;
        }
        Reclaim::Incremental => {
            for _ in 0..MAX_VACUUM_STEPS {
                let released = inner
                    .db(|store| store.incremental_vacuum(INCREMENTAL_VACUUM_PAGES))
                    .await?;
                report.pages_released += released;
                if released < u64::from(INCREMENTAL_VACUUM_PAGES) {
                    break;
                }
                tokio::task::yield_now().await;
            }
        }
        Reclaim::Defer => report.reclaim_deferred = true,
        Reclaim::Nothing => {}
    }
    report.checkpointed = inner.db(|store| store.checkpoint_truncate()).await?;
    report.bytes_after = inner
        .db(|store| Ok::<_, String>(store.disk_bytes()))
        .await?;
    Ok(report)
}
