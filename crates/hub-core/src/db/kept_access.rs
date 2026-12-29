//! What strict access has to remember, for the time when the Hub did not keep it: before the upgrade that began to
//! (`2026_12_29_100000_firewall_exposures`), and while an earlier release served after it, which a failed rollout or a rollback
//! brings back. That one leaves the records of this module alone and knows nothing of them.
//!
//! `operations.listeners_kept` tells the two apart. The Hub notes there that it recorded an Operation ([`RECORDED`]) and that it
//! finished it ([`KEPT`]). An earlier release leaves it as it is. Each start takes in what is not kept ([`take_in`]).

use laravel::db::Transaction;

use super::{Result, listener_history, sql};

/// This Hub recorded the Operation.
pub(super) const RECORDED: i64 = 1;
/// It also finished it. This and everything above it is on record.
pub(super) const KEPT: i64 = 2;
/// An earlier release did all of it, and a start took it in.
pub(super) const TAKEN_IN: i64 = 3;
/// This release recorded it, an earlier one ended it, and a start took it in.
const ENDED_ELSEWHERE: i64 = 4;

/// The roles on record that ran before and are not known to have. The last Operation that says whether a role ran decides:
///
/// An install that succeeded, a converge that left the role in order on this node, a removal that says the role was
/// `active` before it, and a relocation to the node leave it there. A removal that succeeded and a relocation from the
/// node take it away. A role that is being removed ran before, unless all that is on record is an install that failed.
///
/// A converge of one node or of many names each node's outcome in `nodes`, by the name it had, also when another node
/// failed. A role is in `roles` when it was converged, and in `unchanged` when it was in order already.
const SERVED: &str = "INSERT INTO node_roles_served (node, role)
 SELECT r.node, r.role FROM node_roles r JOIN nodes n ON n.id = r.node
 WHERE r.status = 'active' OR COALESCE((
     SELECT CASE o.kind
     WHEN 'node.role_remove' THEN o.status <> 'succeeded'
     WHEN 'node.converge' THEN 1
     ELSE o.node = r.node END
     FROM operations o
     WHERE o.status = 'succeeded' AND o.kind = 'node.add' AND o.node = r.node
       AND EXISTS (SELECT 1 FROM json_each(o.params, '$.roles') j WHERE j.value = r.role)
        OR o.kind = 'node.converge' AND julianday(o.created_at) >= julianday(n.created_at) AND EXISTS (
       SELECT 1 FROM json_each(CASE WHEN json_valid(o.result) THEN o.result ELSE '{}' END, '$.nodes') e
       WHERE e.key = n.name AND e.type = 'object' AND (
           json_extract(e.value, '$.roles.\"' || r.role || '\".status') IN ('converged', 'unchanged')
           OR EXISTS (SELECT 1 FROM json_each(e.value, '$.unchanged') u WHERE u.value = 'role:' || r.role)))
        OR json_extract(o.params, '$.role') = r.role AND (
       o.status = 'succeeded' AND o.kind = 'node.role_add' AND o.node = r.node
       OR o.status = 'succeeded' AND o.kind = 'node.role_relocate'
          AND (o.node = r.node OR json_extract(o.params, '$.from') IN (r.node, n.name))
       OR o.kind = 'node.role_remove' AND o.node = r.node
          AND (o.status = 'succeeded' OR json_extract(o.params, '$.previous') = 'active'))
     ORDER BY julianday(o.created_at) DESC, o.rowid DESC LIMIT 1),
     r.status = 'removing' AND NOT EXISTS (
     SELECT 1 FROM operations o WHERE o.node = r.node AND o.status <> 'succeeded' AND (
         o.kind = 'node.role_add' AND json_extract(o.params, '$.role') = r.role
         OR o.kind = 'node.add'
            AND EXISTS (SELECT 1 FROM json_each(o.params, '$.roles') j WHERE j.value = r.role))))
 ON CONFLICT (node, role) DO NOTHING";

/// Takes in everything on record, for the upgrade that begins to keep it.
pub(crate) async fn begin(tx: &mut Transaction<'_>) -> Result<()> {
    tx.query(SERVED).statement().await?;
    listener_history::recover(tx, true).await?;
    settle(tx).await
}

/// Takes in what an earlier release did since this one served last. Runs at each start, before anything resumes: an Operation
/// that this Hub recorded and that still runs is its own to finish.
///
/// # Errors
///
/// When a record does not read.
pub(crate) async fn take_in() -> Result<()> {
    let keeps = "SELECT EXISTS (SELECT 1 FROM pragma_table_info('operations') WHERE name = 'listeners_kept')";
    if !sql(keeps)?.scalar::<bool>().await?.unwrap_or(false) {
        return Ok(());
    }
    super::transaction(async |tx| {
        let left = "SELECT EXISTS (SELECT 1 FROM operations WHERE listeners_kept < 2 AND (
                        status NOT IN ('queued', 'running') OR status = 'running' AND listeners_kept = 0))";
        if !tx.query(left).scalar::<bool>().await?.unwrap_or(false) {
            return Ok(());
        }
        tx.query(SERVED).statement().await?;
        listener_history::recover(tx, false).await?;
        settle(tx).await
    })
    .await
}

/// Everything that ended is taken in. What runs is this Hub's from here on, and so is what waits once it starts.
async fn settle(tx: &mut Transaction<'_>) -> Result<()> {
    tx.query(
        "UPDATE operations SET listeners_kept = CASE WHEN status = 'running' THEN ?1 WHEN listeners_kept = ?1 THEN ?2 ELSE ?3 END
         WHERE listeners_kept < ?4 AND status <> 'queued'",
    )
    .bind(RECORDED)
    .bind(ENDED_ELSEWHERE)
    .bind(TAKEN_IN)
    .bind(KEPT)
    .statement()
    .await
    .map(drop)
}
