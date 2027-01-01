//! The identity a node has on NATS, on the bulk lane and in its forwarding proof: its wire token.
//!
//! It is `nodes.id`. Only an agent from before that knows itself by the name its node had then, `legacy_wire_name`, until it
//! moved. The move goes one way, and every step is in the records before anything acts on it, so a restart of the Hub finds
//! it where it stopped:
//!
//! | `legacy_wire_name` | `wire_cutover_phase` | The token | New orders |
//! | --- | --- | --- | --- |
//! | a name | none | the name | yes |
//! | a name | `migrating`: the Hub told the agent its identity | the name | wait |
//! | a name | `cutting_over`: the agent came as its identity | none | wait |
//! | none | none | the identity | yes |
//!
//! So a node never has two tokens, and its display name is never one. A name that was given up never comes back: a trigger
//! refuses it. The message bus knows no names: there a node is its identity from the start.

use std::collections::BTreeMap;

use laravel::db::{Query, Row, Transaction};

use super::{Result, sql};
use crate::node_id::NodeId;

/// The migration's name in `migrations`.
pub const MIGRATION: &str = "2026_12_29_000000_node_wire_names";

macro_rules! select {
    ($which:literal) => {
        concat!(
            "SELECT id, name, legacy_wire_name, wire_cutover_phase FROM nodes",
            $which
        )
    };
}

const UP: [&str; 5] = [
    "ALTER TABLE nodes ADD COLUMN legacy_wire_name TEXT",
    "ALTER TABLE nodes ADD COLUMN wire_cutover_phase TEXT CHECK (wire_cutover_phase IS NULL
        OR (legacy_wire_name IS NOT NULL AND wire_cutover_phase IN ('migrating', 'cutting_over')))",
    // The nodes whose agent may know itself by the name.
    "UPDATE nodes SET legacy_wire_name = name
     WHERE agent = 1 AND (nats_key IS NOT NULL OR seal_key IS NOT NULL OR version IS NOT NULL)",
    "CREATE UNIQUE INDEX nodes_legacy_wire_name ON nodes (legacy_wire_name) WHERE legacy_wire_name IS NOT NULL",
    "CREATE TRIGGER nodes_legacy_wire_name_ratchet BEFORE UPDATE OF legacy_wire_name ON nodes
     WHEN OLD.legacy_wire_name IS NULL AND NEW.legacy_wire_name IS NOT NULL
     BEGIN SELECT RAISE(ABORT, 'node.wire_name_retired'); END",
];

const DOWN: [&str; 4] = [
    "DROP TRIGGER nodes_legacy_wire_name_ratchet",
    "DROP INDEX nodes_legacy_wire_name",
    "ALTER TABLE nodes DROP COLUMN wire_cutover_phase",
    "ALTER TABLE nodes DROP COLUMN legacy_wire_name",
];

pub(crate) async fn migrate(tx: &mut Transaction<'_>) -> Result<()> {
    for statement in UP {
        tx.query(statement).statement().await?;
    }
    Ok(())
}

/// Takes the migration back, for a release that does not stay (`hub_release::candidate`).
pub async fn undo(tx: &mut Transaction<'_>) -> Result<()> {
    for statement in DOWN {
        tx.query(statement).statement().await?;
    }
    Ok(())
}

/// How far the move of an agent from its name to its identity is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Phase {
    /// The agent learned its identity, or is about to. No new order goes to its name.
    Migrating,
    /// The agent came as its identity. Its name is worth nothing any more, and the identity nothing yet: what the name had
    /// is taken away first.
    CuttingOver,
}

/// Who a node is on the wire.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Wire {
    pub id: NodeId,
    /// What people call the node now.
    pub name: String,
    pub legacy: Option<String>,
    pub phase: Option<Phase>,
}

impl Wire {
    fn read(row: &Row) -> Result<Self> {
        let phase: Option<String> = row.try_get(3)?;
        Ok(Self {
            id: NodeId::read(row, 0)?,
            name: row.try_get(1)?,
            legacy: row.try_get(2)?,
            // The column takes no other text.
            phase: phase.map(|phase| match phase.as_str() {
                "migrating" => Phase::Migrating,
                _ => Phase::CuttingOver,
            }),
        })
    }

    /// The one token the node has now; none while its name is worth nothing any more and its identity nothing yet.
    #[must_use]
    pub fn token(&self) -> Option<String> {
        match (&self.legacy, self.phase) {
            (None, _) => Some(self.id.to_string()),
            (Some(_), Some(Phase::CuttingOver)) => None,
            (Some(legacy), _) => Some(legacy.clone()),
        }
    }

    /// The token a new order goes to; none while the agent moves.
    #[must_use]
    pub fn for_orders(&self) -> Option<String> {
        self.token().filter(|_| self.phase.is_none())
    }

    /// What the node's agent knows itself as, on whichever transport.
    #[must_use]
    pub fn agent(&self) -> String {
        self.legacy.clone().unwrap_or_else(|| self.id.to_string())
    }

    /// Every token the node has or may get. For what ends connections, never for what admits one.
    #[must_use]
    pub fn ever(&self) -> Vec<String> {
        let id = self.id.to_string();
        self.legacy.iter().cloned().chain([id]).collect()
    }
}

async fn one(query: Query<'_>) -> Result<Option<Wire>> {
    query
        .select_one()
        .await?
        .as_ref()
        .map(Wire::read)
        .transpose()
}

/// The node called `name` now, as [`super::node_ids::find`] finds it.
///
/// # Errors
/// The records cannot be read.
pub async fn of(name: &str) -> Result<Option<Wire>> {
    let found = one(sql(select!(" WHERE name = ?1"))?.bind(name)).await?;
    Ok(found.filter(|_| !crate::node_rename::outdated(name)))
}

/// The node `id`.
///
/// # Errors
/// The records cannot be read.
pub async fn of_id(id: NodeId) -> Result<Option<Wire>> {
    one(sql(select!(" WHERE id = ?1"))?.bind(id.to_string())).await
}

/// The node the Hub issued `nats_key` to.
///
/// # Errors
/// The records cannot be read.
pub async fn of_key(nats_key: &str) -> Result<Option<Wire>> {
    one(sql(select!(" WHERE nats_key = ?1"))?.bind(nats_key)).await
}

/// The node whose token is `token` now. A display name, a name that was given up, and the identity of a node that still has
/// its name are nobody's.
///
/// # Errors
/// The records cannot be read.
pub async fn named(token: &str) -> Result<Option<Wire>> {
    one(sql(select!(
        " WHERE (id = ?1 AND legacy_wire_name IS NULL)
            OR (legacy_wire_name = ?1 AND wire_cutover_phase IS NOT 'cutting_over')"
    ))?
    .bind(token))
    .await
}

/// The token of the node called `name`; none for an unknown one, or while it has none.
///
/// # Errors
/// The records cannot be read.
pub async fn token(name: &str) -> Result<Option<String>> {
    Ok(of(name).await?.and_then(|wire| wire.token()))
}

/// Every node by its name.
///
/// # Errors
/// The records cannot be read.
pub async fn all() -> Result<BTreeMap<String, Wire>> {
    let rows = sql(select!(""))?.select().await?;
    rows.iter()
        .map(|row| Wire::read(row).map(|wire| (wire.name.clone(), wire)))
        .collect()
}

/// Sends no more new orders to the node's name `legacy`. False when the node does not have it any more, or gives it up.
///
/// # Errors
/// The records cannot be written.
pub async fn begin_migration(id: NodeId, legacy: &str) -> Result<bool> {
    let began = sql("UPDATE nodes SET wire_cutover_phase = 'migrating'
         WHERE id = ?1 AND legacy_wire_name = ?2 AND wire_cutover_phase IS NOT 'cutting_over'")?
    .bind(id.to_string())
    .bind(legacy)
    .update()
    .await?;
    Ok(began > 0)
}

/// Sends orders to the node's name again: its agent did not keep its identity, or an order is still open. A node that came
/// as its identity stays on its way.
///
/// # Errors
/// The records cannot be written.
pub async fn abandon_migration(id: NodeId) -> Result<()> {
    sql("UPDATE nodes SET wire_cutover_phase = NULL WHERE id = ?1 AND wire_cutover_phase = 'migrating'")?
        .bind(id.to_string())
        .update()
        .await?;
    Ok(())
}

/// Takes the node's name its worth for good, as its agent came as its identity.
///
/// # Errors
/// The records cannot be written.
pub async fn begin_cutover(id: NodeId) -> Result<()> {
    sql("UPDATE nodes SET wire_cutover_phase = 'cutting_over'
         WHERE id = ?1 AND legacy_wire_name IS NOT NULL")?
    .bind(id.to_string())
    .update()
    .await?;
    Ok(())
}

/// Makes the identity the node's token, once nothing is left of its name `legacy`. False when another one did, or the
/// records say something else by now.
///
/// # Errors
/// The records cannot be written.
pub async fn finish_cutover(id: NodeId, legacy: &str) -> Result<bool> {
    let finished = sql(
        "UPDATE nodes SET legacy_wire_name = NULL, wire_cutover_phase = NULL
         WHERE id = ?1 AND legacy_wire_name = ?2 AND wire_cutover_phase = 'cutting_over'",
    )?
    .bind(id.to_string())
    .bind(legacy)
    .update()
    .await?;
    Ok(finished > 0)
}

/// Tests: makes the node called `name` one whose agent is from before the identities, at `phase` of its move. No Hub can:
/// the trigger refuses it.
#[cfg(any(test, feature = "test-fixtures"))]
pub async fn test_legacy(name: &str, phase: Option<Phase>) {
    let phase = phase.map(|phase| match phase {
        Phase::Migrating => "migrating",
        Phase::CuttingOver => "cutting_over",
    });
    let run = async {
        sql(DOWN[0])?.statement().await?;
        sql("UPDATE nodes SET legacy_wire_name = name, wire_cutover_phase = ?2 WHERE name = ?1")?
            .bind(name)
            .bind(phase)
            .statement()
            .await?;
        sql(UP[4])?.statement().await
    };
    run.await.expect("a node from before the identities");
}

/// Tests: the agent of the node called `name` finished its move to the identity, by the steps that the Hub records. Only then is it
/// certified for the message bus.
#[cfg(any(test, feature = "test-fixtures"))]
pub async fn test_moved(name: &str) {
    let wire = of(name).await.expect("read the node").expect("a node");
    let legacy = wire.legacy.expect("its agent has yet to move");
    begin_cutover(wire.id).await.expect("begin the move");
    let finished = finish_cutover(wire.id, &legacy).await;
    assert!(finished.expect("finish the move"), "the node changed");
}

#[cfg(test)]
mod tests;
