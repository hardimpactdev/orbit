//! A managed node's new name in a running Hub.
//!
//! The name is one column, `nodes.name`: every record, permission, subject and connection holds the node's identity. Only what the
//! Hub keeps in memory of a node is under its name, so that has to move with the column. [`Renaming`] does both, and nothing in
//! between is lost or lands on the name's next node: whoever finds a node by its identity, key or connection holds
//! [`crate::presence::Presence::names`] until what it learned is in memory.

use tokio::sync::OwnedRwLockWriteGuard;

use crate::{
    AppState,
    db::{self, node_ids, node_settings},
    node_id::NodeId,
};

/// The right to rename a node. No event of any node is taken in while it lives.
pub struct Renaming {
    state: AppState,
    _names: OwnedRwLockWriteGuard<()>,
}

impl Renaming {
    /// Waits until each event that found its node by now is in memory. Never call it inside a transaction.
    pub async fn begin(state: &AppState) -> Self {
        assert!(
            !crate::locks::in_transaction(),
            "events need the database to end, which the transaction holds"
        );
        Self {
            state: state.clone(),
            _names: state.presence.renaming().await,
        }
    }

    /// Gives node `id` the name `new` in the caller's transaction. What is in memory moves once that committed, before clients
    /// hear of it, also when the caller is gone by then. After a rollback nothing happened.
    ///
    /// # Errors
    /// The node is gone, or the records cannot be written.
    pub async fn rename(self, id: NodeId, new: &str) -> db::Result<()> {
        let old = node_ids::name(id)
            .await?
            .ok_or_else(|| laravel::Error::msg("the node to rename is gone"))?;
        let name = new.to_owned();
        // Before the rename queues its events: the clients' view of the node is read from memory under the new name.
        laravel::db::after_commit(move || async move {
            self.moved(&old, &name);
            Ok(())
        })
        .await?;
        node_settings::rename(id, new).await
    }

    fn moved(self, old: &str, new: &str) {
        let state = &self.state;
        state.node_states.rename(old, new);
        state.firewall_attempts.rename(old, new);
        state.catalog_ready.rename(old, new);
        // Last: it wakes whoever waits for a change of the node.
        state.presence.rename(old, new);
    }
}
