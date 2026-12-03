//! Commit a release and its Operation in the same writer transaction.
use laravel::{axum::http::StatusCode, db::AnyTransaction};
use serde_json::{Value, json};

use crate::{
    activity_http::{Answer, error},
    engine,
    firewall::now,
};

use super::release::KIND;

macro_rules! waiting {
    () => {
        "trigger = 'auto' and outcome = 'queued' and
        coalesce(json_extract(phases,'$.publication.outcome') = 'waiting' and
        json_type(phases,'$.publication.since') = 'text' and
        json_type(phases,'$.publication.alerted') in ('true','false'), 0)"
    };
}

pub(super) async fn idle(tx: &mut AnyTransaction<'_>) -> laravel::Result<Result<(), Answer>> {
    let reboot = tx
        .query("select 1 from operations where kind = 'fleet.reboot' and status in ('queued','running','waiting') limit 1")
        .select_one_as::<(i64,)>()
        .await?;
    if reboot.is_some() {
        return Ok(Err(conflict("A fleet reboot pass is running.")));
    }
    let release = tx
        .query(concat!(
            "select 1 from gateway_releases where outcome in ('running','queued') and not (",
            waiting!(),
            ") limit 1"
        ))
        .select_one_as::<(i64,)>()
        .await?;
    if release.is_some() {
        return Ok(Err(conflict(
            "Another Gateway release is queued or running.",
        )));
    }
    Ok(Ok(()))
}

fn conflict(message: &str) -> Answer {
    error(
        StatusCode::CONFLICT,
        "gateway.release_in_progress",
        message,
        Value::Null,
    )
}

pub(super) struct NativeRelease<'a> {
    pub(super) commit: &'a str,
    pub(super) trigger: &'static str,
    pub(super) force: bool,
    pub(super) swamp: i64,
    pub(super) input: &'a Value,
    pub(super) workflow: &'static str,
    pub(super) receipt_node: Option<i64>,
}

pub(super) async fn admit(
    tx: &mut AnyTransaction<'_>,
    release: NativeRelease<'_>,
) -> laravel::Result<(i64, Value)> {
    let at = now();
    tx.query(concat!(
        "update gateway_releases set outcome = 'superseded', updated_at = ?
        where id = (select id from gateway_releases where ",
        waiting!(),
        " order by id desc limit 1)"
    ))
    .bind(&at)
    .statement()
    .await?;
    let id = tx
        .query("insert into gateway_releases (requested, trigger, outcome, force, phases, duration_ms, created_at, updated_at)
            values (?, ?, 'running', ?, '[]', 0, ?, ?) returning id")
        .bind(release.commit)
        .bind(release.trigger)
        .bind(release.force)
        .bind(&at)
        .bind(&at)
        .insert_returning_id().await?
        .ok_or_else(|| engine::fail("Gateway release record was not returned"))?;
    let operation = tx
        .query("insert into operations
            (operation_version, child_versions, kind, target_type, target_id, node_id, lock_key, input, state,
             status, sequence, attempts, triggered_by, created_at, updated_at)
            values (1,'[]',?,'gateway_release',?,?,'gateway-release',?,'[]','queued',1,0,'gateway-release',?,?) returning id")
        .bind(KIND)
        .bind(id)
        .bind(release.receipt_node.unwrap_or(release.swamp))
        .bind(release.input.to_string())
        .bind(&at)
        .bind(&at)
        .insert_returning_id().await?
        .ok_or_else(|| engine::fail("Gateway release Operation was not returned"))?;
    let short = release
        .commit
        .get(..12)
        .ok_or_else(|| engine::fail("Gateway release commit is incomplete"))?;
    let phases = json!({"run": {"operation_id": operation}});
    tx.query("update gateway_releases set release_id = ?, sha = ?, phases = ? where id = ?")
        .bind(short)
        .bind(release.commit)
        .bind(phases.to_string())
        .bind(id)
        .statement()
        .await?;
    crate::firewall_notices::operation(tx, operation, true, true).await?;
    if let Some(node) = release.receipt_node {
        super::release_retained::bind(tx, operation, id, node, release.input, &at).await?;
    } else {
        crate::firewall_swamp::start(tx, operation, release.swamp, Some(release.workflow)).await?;
    }
    let at = format!("{}+00:00", at.replace(' ', "T"));
    Ok((
        operation,
        json!({
            "id": id, "release": short, "sha": release.commit, "requested": release.commit,
            "trigger": release.trigger, "force": release.force, "outcome": "running", "finished": false,
            "migrations_ran": false, "retryable": false, "cleanup_paused": false, "snapshot": null,
            "previous": null, "phases": phases, "error_code": null, "message": null, "duration_ms": 0,
            "alert": null, "created_at": at, "updated_at": at,
        }),
    ))
}
