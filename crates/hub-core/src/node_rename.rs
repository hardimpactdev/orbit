//! A managed node's new name in a running Hub.
//!
//! The name is one column, `nodes.name`: every record, permission, subject and connection holds the node's identity. Only what the
//! Hub keeps in memory of a node is under its name, so that has to move with the column. [`Renaming`] does both, and nothing in
//! between is lost or lands on the name's next node: whoever finds a node by its identity, key or connection holds
//! [`crate::presence::Presence::names`] until what it learned is in memory.
//!
//! A request finds its nodes by name, and may wait for long between that and what it does: for its body, or for its turn. By then
//! the name can be another node's. So each name that a rename gives up is remembered ([`GivenUp`]), and a request that began
//! before that finds nobody by it any more ([`outdated`]). It never does to the next node what it was let in to do to the last.

use std::{
    collections::HashMap,
    sync::{Arc, Mutex, MutexGuard, PoisonError},
};

use tokio::sync::OwnedRwLockWriteGuard;

use crate::{
    AppState,
    db::{self, node_ids, node_settings},
    node_id::NodeId,
};

#[derive(Debug, Default)]
struct Log {
    /// Counts the renames.
    renames: u64,
    /// The rename that last took each name from a node.
    last: HashMap<String, u64>,
}

/// The names that nodes gave up since this Hub started. Nothing older matters: no request outlives the Hub.
#[derive(Clone, Debug, Default)]
pub struct GivenUp(Arc<Mutex<Log>>);

impl GivenUp {
    fn log(&self) -> MutexGuard<'_, Log> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Notes that a rename takes `name` from its node, before the records say so. Dropped unkept, that did not happen.
    fn note(&self, name: &str) -> Noted {
        let mut log = self.log();
        log.renames += 1;
        let now = log.renames;
        Noted {
            before: log.last.insert(name.to_owned(), now),
            names: self.clone(),
            name: name.to_owned(),
            kept: false,
        }
    }
}

struct Noted {
    names: GivenUp,
    name: String,
    before: Option<u64>,
    kept: bool,
}

impl Noted {
    /// The rename was saved.
    fn keep(mut self) {
        self.kept = true;
    }
}

impl Drop for Noted {
    fn drop(&mut self) {
        if self.kept {
            return;
        }
        let mut log = self.names.log();
        match self.before {
            Some(before) => log.last.insert(std::mem::take(&mut self.name), before),
            None => log.last.remove(&self.name),
        };
    }
}

/// A request, and how many renames there were when it began.
#[derive(Clone, Debug)]
struct Began {
    names: GivenUp,
    after: u64,
}

tokio::task_local! {
    static REQUEST: Began;
}

/// Handles a request that begins now, before it is authorized. Within it a name is only who had it all the time since.
pub async fn request<F: Future>(state: &AppState, handler: F) -> F::Output {
    let names = state.presence.given_up().clone();
    let after = names.log().renames;
    REQUEST.scope(Began { names, after }, handler).await
}

/// `work` of the request that this task handles, for a task of its own.
pub fn carried<F: Future>(work: F) -> impl Future<Output = F::Output> {
    let request = REQUEST.try_with(Began::clone).ok();
    async move {
        match request {
            Some(request) => REQUEST.scope(request, work).await,
            None => work.await,
        }
    }
}

/// Whether a node gave `name` up since the request that this task handles began: whoever has it now is not whom it means. False
/// outside a request.
#[must_use]
pub fn outdated(name: &str) -> bool {
    REQUEST
        .try_with(|request| {
            let log = request.names.log();
            log.last.get(name).is_some_and(|at| *at > request.after)
        })
        .unwrap_or(false)
}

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
        let noted = self.state.presence.given_up().note(&old);
        // Before the rename queues its events: the clients' view of the node is read from memory under the new name.
        laravel::db::after_commit(move || async move {
            noted.keep();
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
