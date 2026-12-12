//! instance:promote: a staged nested default becomes its Project's default, or the default a promotion replaced comes
//! back (the rollback). Gateway records only, in one transaction: no node action, no Operation.
//!
//! The Project's current default is renamed `default-<id>` and kept as the previous default with its seed, so its copies
//! keep their source and a rollback promotes it again. The promoted Instance is renamed `default`; new copies come from
//! its seed, which its create or deploy took after the fleet phase proved its fleet.

use axum::extract::Path;
use chrono::Utc;

use super::{find, project_of, record};
use crate::{
    api::{ApiError, ApiResult, data},
    db::{
        self,
        instances::{self as idb, DEFAULT, status},
    },
    operations::instances as ops,
};

pub fn routes(route: &mut crate::api::Api<'_>) {
    route.post("instance:promote", "/instances/{instance}/promote", promote);
}

async fn promote(Path(id): Path<String>) -> ApiResult {
    let promoted = crate::api::transaction(async || {
        let i = find(&id).await?;
        let p = project_of(&i).await?;
        let staged = db::nested_fleets::instance(i.id).await? == Some(true);
        let previous = db::nested_fleets::previous_default(p.id).await? == Some(i.id);
        if i.is_production() || !(staged || previous) {
            return Err(ApiError::conflict(
                "instance.promote_unsupported",
                "Only a staged default or the default a promotion replaced becomes the default.",
            ));
        }
        if i.status != status::ACTIVE || i.seed_snapshot.is_none() {
            return Err(ApiError::conflict(
                "instance.default_seed_in_flight",
                "The Instance has no seed yet; promote it once its create or deploy took one.",
            ));
        }
        if i.branch != p.default_branch {
            return Err(ApiError::conflict(
                "instance.promote_branch_mismatch",
                "The Instance does not follow the Project's default branch.",
            ));
        }
        let current = idb::by_name(p.id, DEFAULT).await?;
        for held in std::iter::once(&i).chain(current.as_ref()) {
            if ops::busy(held.id, &ops::busy_kinds()).await {
                return Err(ApiError::conflict(
                    "operation.target_busy",
                    format!("instance {} is busy", held.id),
                ));
            }
        }
        // The replaced default keeps its record as `default-<id>`; a name another Instance already has is refused,
        // never overwritten.
        if let Some(c) = &current {
            let kept = format!("{DEFAULT}-{}", c.id);
            if let Some(other) = idb::by_name(p.id, &kept).await? {
                return Err(ApiError::conflict(
                    "instance.promote_name_conflict",
                    format!(
                        "Instance {} is named {kept}, the name the replaced default takes; rename or destroy it first",
                        other.id
                    ),
                ));
            }
        }
        db::nested_fleets::promote(p.id, i.id, current.map(|c| c.id), Utc::now()).await?;
        // Once the swap commits, copy admission for the Project may have reopened: the default whose seed gate held new
        // copies (a failed refresh, say) is no longer the default. Waiting task starts recheck through normal admission.
        orbit_gateway_core::extensions::copy_admission_may_reopen(i.id).await?;
        Ok(i.id)
    })
    .await?;
    Ok(data(record(&promoted.to_string()).await?))
}
