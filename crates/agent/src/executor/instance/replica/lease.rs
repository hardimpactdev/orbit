//! One generation at a time uses a default's shared inner source stage: from its staging, over the offer, until
//! Incus ends the migration. Linux refuses a second freeze of the same volume, and Incus waits only 10 seconds for
//! the exclusive lock a refresh needs. A lease can outlive the order that took it. An agent restart drops it
//! together with the relay that carried the transfer.
//!
//! Lock order: take a lease before an Instance hold and before the host-wide ZFS volume lock.
use super::{ActionError, Plan, Store};
use std::{
    collections::BTreeMap,
    sync::{Condvar, Mutex, MutexGuard, PoisonError},
    time::{Duration, Instant},
};
use uuid::Uuid;

/// How long an order waits for another generation. The Hub already serializes them, so only the transfer of an
/// earlier Hub process is waited for, until that Hub's cleanup cancels it.
pub(super) const WAIT: Duration = Duration::from_secs(600);

/// The Incus socket, when it is not the default one, and the source Instance.
type Key = (Option<String>, u64);

struct Held {
    generation: Uuid,
    /// The Incus migration that reads the stage, once the offer is out.
    sending: Option<String>,
}

static HELD: Mutex<BTreeMap<Key, Held>> = Mutex::new(BTreeMap::new());
static FREED: Condvar = Condvar::new();

fn held() -> MutexGuard<'static, BTreeMap<Key, Held>> {
    HELD.lock().unwrap_or_else(PoisonError::into_inner)
}

pub(super) fn busy() -> ActionError {
    ActionError::coded(
        "instance.replica_busy",
        "Another replica transfer still uses the source stage.",
    )
}

/// Frees the stage when it drops, unless the generation keeps it for its next order or its migration.
#[must_use = "the stage is free again as soon as the lease drops"]
pub(super) struct Lease {
    key: Key,
    generation: Uuid,
    kept: bool,
}

impl Lease {
    /// Waits up to `wait` until no other generation and no migration uses the stage of `plan`'s source.
    pub(super) fn take(store: &Store, plan: &Plan, wait: Duration) -> Result<Self, ActionError> {
        let key = (store.socket.clone(), plan.instance_id);
        let until = Instant::now() + wait;
        let mut leases = held();
        while leases
            .get(&key)
            .is_some_and(|h| h.generation != plan.generation || h.sending.is_some())
        {
            let left = until
                .checked_duration_since(Instant::now())
                .filter(|left| !left.is_zero())
                .ok_or_else(busy)?;
            leases = FREED
                .wait_timeout(leases, left)
                .unwrap_or_else(PoisonError::into_inner)
                .0;
        }
        leases.insert(
            key.clone(),
            Held {
                generation: plan.generation,
                sending: None,
            },
        );
        Ok(Self {
            key,
            generation: plan.generation,
            kept: false,
        })
    }

    /// Holds the stage for the generation's next order.
    pub(super) fn keep(mut self) {
        self.kept = true;
    }

    /// Holds the stage until [`Sending::end`], or until [`end`] names this generation.
    pub(super) fn send(mut self, operation: &str) -> Sending {
        self.kept = true;
        if let Some(lease) = held().get_mut(&self.key) {
            lease.sending = Some(operation.into());
        }
        Sending(self.key.clone(), self.generation)
    }
}

impl Drop for Lease {
    fn drop(&mut self) {
        if !self.kept {
            free(&self.key, self.generation);
        }
    }
}

/// Dropping it frees nothing: a migration whose wait could not start still reads the stage.
pub(super) struct Sending(Key, Uuid);

impl Sending {
    pub(super) fn end(self) {
        free(&self.0, self.1);
    }
}

fn free(key: &Key, generation: Uuid) {
    let mut leases = held();
    if leases.get(key).is_some_and(|h| h.generation == generation) {
        leases.remove(key);
        FREED.notify_all();
    }
}

/// Frees the stage if `plan`'s generation holds it.
pub(super) fn end(store: &Store, plan: &Plan) {
    free(&(store.socket.clone(), plan.instance_id), plan.generation);
}

/// The migration with which `plan`'s generation holds the stage.
pub(super) fn sending(store: &Store, plan: &Plan) -> Option<String> {
    held()
        .get(&(store.socket.clone(), plan.instance_id))
        .filter(|h| h.generation == plan.generation)
        .and_then(|h| h.sending.clone())
}
