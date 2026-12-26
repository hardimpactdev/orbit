//! Runs the periodic jobs extensions declare for the serving Gateway.

use laravel::context::Context;
use laravel_core::context::Internals as _;
use orbit_extension::{HostResult, ScheduledWork};
use tokio::time::{Instant, MissedTickBehavior};

pub(crate) fn start() -> laravel::Result<()> {
    let context = Context::expect("extension scheduled work starts at Gateway boot");
    for (slug, work) in super::registry().iter().flat_map(|extension| {
        extension
            .scheduled_work()
            .iter()
            .map(|work| (extension.slug(), work))
    }) {
        let shutdown = context.shutdown();
        let mut ticks = tokio::time::interval_at(Instant::now() + work.period, work.period);
        ticks.set_missed_tick_behavior(MissedTickBehavior::Skip);
        laravel::task::background(async move {
            tokio::pin!(shutdown);
            tokio::select! {
                biased;
                () = &mut shutdown => (),
                () = async {
                    loop {
                        ticks.tick().await;
                        if let Err(error) = tick(slug, work).await {
                            tracing::warn!(extension = slug, code = error.code, "extension scheduled work failed");
                        }
                    }
                } => (),
            }
            Ok(())
        })?;
    }
    Ok(())
}

pub(crate) async fn tick(slug: &str, work: &ScheduledWork) -> HostResult<()> {
    if work.while_disabled
        || crate::db::extensions::is_enabled(slug)
            .await
            .map_err(crate::api::ApiError::from)?
    {
        (work.tick)().await?;
    }
    Ok(())
}
