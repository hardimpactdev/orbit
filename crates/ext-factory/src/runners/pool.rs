use futures::future::BoxFuture;
use orbit_extension::{Host, HostResult, StartProcess, ci_places::CiPlaces};
use uuid::Uuid;

use super::{
    disabled, ensure_running, lock_key, process, settle,
    store::{self, Place},
};
use crate::SLUG;

pub(crate) struct Pool;

impl CiPlaces for Pool {
    fn claim<'a>(
        &'a self,
        host: &'a dyn Host,
        node: &'a str,
        copy: Uuid,
    ) -> BoxFuture<'a, HostResult<Option<u32>>> {
        Box::pin(async move {
            let _lock = host.lock(SLUG, &lock_key(node)).await?;
            if !host.extension_enabled(SLUG).await? {
                return Err(disabled());
            }
            let db = host.database()?;
            let places = store::list(&db, Some(node)).await?;
            if let Some(place) = places.iter().find(|place| place.proof_copy == Some(copy)) {
                return Ok(Some(place.number));
            }
            if !host.node(node).await?.is_some_and(|node| node.online) {
                return Ok(None);
            }
            // Prefer a proof-only place so GitHub can still use every configured runner.
            let eligible = || {
                places
                    .iter()
                    .filter(|place| place.proof_copy.is_none() && !place.retiring)
            };
            for place in eligible()
                .filter(|place| place.runner.is_none())
                .chain(eligible().filter(|place| place.runner.is_some()))
            {
                if make_available(host, place).await? {
                    store::set_claim(&db, place, Some(copy)).await?;
                    return Ok(Some(place.number));
                }
            }
            Ok(None)
        })
    }

    fn release<'a>(
        &'a self,
        host: &'a dyn Host,
        node: &'a str,
        copy: Uuid,
    ) -> BoxFuture<'a, HostResult<()>> {
        Box::pin(async move {
            let _lock = host.lock(SLUG, &lock_key(node)).await?;
            let db = host.database()?;
            let places = store::list(&db, Some(node)).await?;
            if let Some(place) = places.iter().find(|place| place.proof_copy == Some(copy)) {
                if let Some(runner) = &place.runner
                    && host.extension_enabled(SLUG).await?
                {
                    ensure_running(host, place, runner).await?;
                }
                store::set_claim(&db, place, None).await?;
            }
            Ok(())
        })
    }
}

async fn make_available(host: &dyn Host, place: &Place) -> HostResult<bool> {
    let Some(runner) = &place.runner else {
        return Ok(true);
    };
    let Some(process) = process(host, place, runner).await? else {
        return Ok(true);
    };
    match host.docker_process_state(&process).await?.as_deref() {
        None | Some("created" | "exited" | "stopped" | "dead") => Ok(true),
        Some("running") => {
            if host
                .github_runner(&runner.repository, &runner.name)
                .await?
                .is_some_and(|runner| !runner.busy)
            {
                settle(
                    host,
                    host.docker_process_control(process.id, StartProcess::Stopped)
                        .await?,
                )
                .await?;
                Ok(true)
            } else {
                Ok(false)
            }
        }
        _ => Ok(false),
    }
}
