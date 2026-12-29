//! Who may use the message bus. The bus decides alone, from the directory in its memory, and the Hub gives it that.
//!
//! The directory is always read whole from SQLite, so it cannot drift from the records. A new connection of the Hub gets all
//! of it ([`Access::connected`]). Every later change sends the difference ([`Access::sync`]), and that returns only once the
//! bus cut off everybody it revokes. While the bus is away nothing is lost: it starts empty, and lets nobody in until the
//! Hub gave it the directory as it is then.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Mutex as Lock, PoisonError};

use data_encoding::HEXLOWER;
use orbit_bus_client::{Client, Error, client::Synced};
use orbit_bus_proto::directory::{Acl, Changes, Directory, Generation, Update};
use orbit_bus_proto::{Endpoint, Id, Principal, fleet};
use tokio::sync::{Mutex, Notify};

use crate::db::{self, bus_access::User};
use crate::node_id::NodeId;

/// What the bus holds from this run of the Hub.
#[derive(Debug, Default)]
pub struct Access {
    /// The Hub's own host. Whoever has a grant to it may hear the Hub's notices.
    serving: Option<String>,
    held: Mutex<Held>,
    /// The connection over which the bus holds what the records say; none before it took them, and after it did not take a
    /// change. Read without waiting for a change that is on its way.
    serving_over: Lock<Option<Id>>,
    /// Nodes that no bus lets in while their credentials change or they are removed, whatever the records still say.
    barred: Lock<BTreeMap<NodeId, Barred>>,
    /// The records changed, or the bus did not confirm it. [`Self::retry`] says when to give them to it again.
    unconfirmed: Notify,
}

/// A node that is kept off.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Barred {
    /// Its name when it was barred. The claims on its change or removal go by that.
    pub name: String,
    /// Its own: the node may be barred anew while someone looks whether the time before is over.
    number: u64,
}

#[derive(Debug, Default)]
struct Held {
    /// The newest version that was sent. The bus may hold it although its answer was lost, so none is used twice.
    version: u64,
    /// Where the bus is that was told last.
    at: Option<Endpoint>,
    /// What that bus confirmed last; none while that is not certain.
    directory: Option<Directory>,
    /// The connection the bus took a whole directory over.
    connection: Option<Id>,
}

/// Why the bus does not hold the newest directory.
#[derive(Debug)]
pub enum SyncError {
    /// The records could not be read.
    Records(String),
    /// The bus did not take it.
    Bus(Error),
}

impl std::fmt::Display for SyncError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Records(why) => write!(f, "read who may use the bus: {why}"),
            Self::Bus(error) => error.fmt(f),
        }
    }
}

impl std::error::Error for SyncError {}

impl From<Error> for SyncError {
    fn from(error: Error) -> Self {
        Self::Bus(error)
    }
}

fn records(error: impl std::fmt::Display) -> SyncError {
    SyncError::Records(error.to_string())
}

/// What leads from `held` to `wanted`; none when nothing does.
fn changes(held: &Directory, wanted: &Directory) -> Option<Changes> {
    let changes = Changes {
        base: held.stamp(),
        set: wanted
            .principals
            .iter()
            .filter(|(principal, acl)| held.principals.get(*principal) != Some(*acl))
            .map(|(principal, acl)| (principal.clone(), acl.clone()))
            .collect(),
        remove: held
            .principals
            .keys()
            .filter(|principal| !wanted.principals.contains_key(*principal))
            .cloned()
            .collect(),
        hub_keys: (held.hub_keys != wanted.hub_keys).then(|| wanted.hub_keys.clone()),
    };
    let nothing = changes.set.is_empty() && changes.remove.is_empty() && changes.hub_keys.is_none();
    (!nothing).then_some(changes)
}

fn tickets(directory: &Directory, user: NodeId) -> Option<&Generation> {
    let user = Principal::ConnUser(user.to_string());
    directory.principals.get(&user).map(|acl| &acl.generation)
}

/// Forgets the tickets that ended with the `directory` which the bus `at` confirmed. Those of a `barred` node may count again:
/// what barred it can fail, and leave the node as it was.
async fn settle(at: &Endpoint, directory: &Directory, barred: &BTreeMap<NodeId, Barred>) {
    let settled = db::bus_access::confirmed(at, |node, generation| {
        barred.contains_key(&node)
            || tickets(directory, node).is_some_and(|own| HEXLOWER.encode(own) == generation)
    });
    if let Err(error) = settled.await {
        // They end by themselves. A revocation may wait for that while the Hub is away from the bus.
        tracing::warn!(%error, "cannot forget the tickets the message bus takes no more");
    }
}

impl Access {
    /// The access list of a Hub on the host `serving`. The bus holds none of it yet.
    #[must_use]
    pub fn new(serving: Option<String>) -> Self {
        Self {
            serving,
            held: Mutex::default(),
            serving_over: Lock::default(),
            barred: Lock::default(),
            unconfirmed: Notify::new(),
        }
    }

    /// Gives the bus `at`, which the Hub just connected to, the whole directory. Nobody else gets in before.
    ///
    /// # Errors
    /// The records cannot be read, or the bus did not take it.
    pub async fn connected(
        &self,
        bus: &Client,
        at: &Endpoint,
        connection: Id,
    ) -> Result<(), SyncError> {
        self.serves_over(None);
        let mut held = self.held.lock().await;
        held.connection = None;
        self.whole(bus, at, &mut held).await?;
        held.connection = Some(connection);
        self.serves_over(held.connection);
        Ok(())
    }

    /// Everybody who may use the bus `at` now: each node that holds a key, and each node whose person's app may read the Hub.
    /// None of them is `barred`.
    async fn principals(
        &self,
        at: &Endpoint,
        barred: &BTreeMap<NodeId, Barred>,
    ) -> Result<BTreeMap<Principal, Acl>, SyncError> {
        let mut all = BTreeMap::new();
        let mut nodes = db::bus_access::nodes().await.map_err(records)?;
        nodes.retain(|node, _| !barred.contains_key(node));
        for (node, generation) in nodes {
            let node = node.to_string();
            // An identity is always one token of a subject.
            if let Some(acl) = fleet::node_acl(&node) {
                all.insert(Principal::Node(node), Acl { generation, ..acl });
            }
        }
        let users = db::bus_access::users(self.serving.as_deref());
        let mut users = users.await.map_err(records)?;
        users.retain(|node, _| !barred.contains_key(node));
        for (node, user) in users {
            let generation = user.tickets(at);
            let acl = fleet::user_acl();
            let user = Principal::ConnUser(node.to_string());
            all.insert(user, Acl { generation, ..acl });
        }
        Ok(all)
    }

    async fn directory(
        &self,
        at: &Endpoint,
        version: u64,
        barred: &BTreeMap<NodeId, Barred>,
    ) -> Result<Directory, SyncError> {
        let key = db::hub_key::signing_key().await.map_err(records)?;
        Ok(Directory {
            version,
            principals: self.principals(at, barred).await?,
            hub_keys: BTreeSet::from([key.verifying_key().to_bytes()]),
        })
    }

    /// Keeps `node`, called `name`, off every bus from the next list on, so that a change of who it is finds nobody there. It
    /// ends with the claim that the caller holds ([`crate::bus_link`]).
    pub fn bar(&self, node: NodeId, name: &str) {
        let mut barred = self.lock_barred();
        let last = barred.values().map(|barred| barred.number).max();
        let entry = Barred {
            name: name.to_owned(),
            number: last.map_or(0, |last| last + 1),
        };
        barred.insert(node, entry);
        drop(barred);
        // Whoever barred it may be gone before it ends that.
        self.unconfirmed();
    }

    /// Lets the node that was barred as `name` in again, as the records have it by now. It may be gone. Someone has to tell the
    /// bus.
    pub fn unbar(&self, name: &str) {
        self.lock_barred().retain(|_, barred| barred.name != name);
    }

    /// Lets `node` in again, unless it was barred again since [`Self::barred`] answered `since`.
    pub fn unbar_since(&self, node: NodeId, since: &Barred) {
        let mut barred = self.lock_barred();
        if barred.get(&node) == Some(since) {
            barred.remove(&node);
        }
    }

    /// The nodes that are kept off.
    pub fn barred(&self) -> BTreeMap<NodeId, Barred> {
        self.lock_barred().clone()
    }

    fn lock_barred(&self) -> std::sync::MutexGuard<'_, BTreeMap<NodeId, Barred>> {
        self.barred.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn serves_over(&self, connection: Option<Id>) {
        *self
            .serving_over
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = connection;
    }

    /// Whose tickets count for the app of the node called `node`: none, when it may not hear the Hub's notices.
    ///
    /// # Errors
    /// The records cannot be read.
    pub async fn user(&self, node: &str) -> db::Result<Option<User>> {
        let Some(id) = db::node_ids::find(node).await? else {
            return Ok(None);
        };
        let mut users = db::bus_access::users(self.serving.as_deref()).await?;
        Ok(users.remove(&id))
    }

    /// Whether the bus `at` confirmed that tickets of `user` with `generation` count.
    pub async fn admits(&self, at: &Endpoint, user: NodeId, generation: &Generation) -> bool {
        let held = self.held.lock().await;
        let directory = held
            .directory
            .as_ref()
            .filter(|_| held.at.as_ref() == Some(at));
        directory.and_then(|held| tickets(held, user)) == Some(generation)
    }

    /// Whether the bus holds what the records say over `connection`, but for a change that is on its way.
    pub fn holds(&self, connection: Id) -> bool {
        *self
            .serving_over
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            == Some(connection)
    }

    /// Waits until the bus may not hold what the records say. Whoever changed them may be gone, so the Hub sees to it itself.
    pub async fn retry(&self) {
        self.unconfirmed.notified().await;
    }

    /// Notes that the bus may not hold what the records say.
    pub fn unconfirmed(&self) {
        self.unconfirmed.notify_one();
    }

    /// Notes that the bus did not take a change: until it does, it serves nobody new.
    pub fn failed(&self) {
        self.serves_over(None);
        self.unconfirmed();
    }

    async fn whole(&self, bus: &Client, at: &Endpoint, held: &mut Held) -> Result<(), SyncError> {
        held.directory = None;
        held.at = Some(at.clone());
        db::bus_access::listed(at).await.map_err(records)?;
        let barred = self.barred();
        let wanted = self.directory(at, held.version + 1, &barred).await?;
        held.version = wanted.version;
        let update = Update::Snapshot(wanted.clone());
        match bus.sync_directory(wanted.stamp(), &update).await? {
            Synced::Holds(_) => {
                settle(at, &wanted, &barred).await;
                held.directory = Some(wanted);
                Ok(())
            }
            Synced::Resync(_) => {
                Err(Error::Lost("the bus did not take a whole directory".into()).into())
            }
        }
    }

    /// Makes the records count on the bus, after a change of them was committed. Once it returns, whoever they no longer
    /// name is cut off, with its streams and calls.
    ///
    /// # Errors
    /// As [`Self::connected`]. What the bus holds is not known then, so the next one sends all of it, as a newer version.
    pub async fn sync(&self, bus: &Client, at: &Endpoint) -> Result<(), SyncError> {
        // One at a time, and the records are read within: a later change is never overtaken by an earlier one.
        let mut held = self.held.lock().await;
        self.bring_up(bus, at, &mut held).await?;
        self.serves_over(held.connection);
        Ok(())
    }

    async fn bring_up(
        &self,
        bus: &Client,
        at: &Endpoint,
        held: &mut Held,
    ) -> Result<(), SyncError> {
        let current = held.directory.clone();
        let Some(current) = current.filter(|_| held.at.as_ref() == Some(at)) else {
            return self.whole(bus, at, held).await;
        };
        let barred = self.barred();
        let wanted = self.directory(at, current.version, &barred).await?;
        let Some(changes) = changes(&current, &wanted) else {
            return Ok(());
        };
        let next = current.with(changes.clone());
        // Before the bus is told, so that a lost answer, or a caller that gives up, leaves nothing that counts as held.
        held.directory = None;
        held.version = next.version;
        match bus
            .sync_directory(next.stamp(), &Update::Changes(changes))
            .await?
        {
            Synced::Holds(_) => {
                settle(at, &next, &barred).await;
                held.directory = Some(next);
                Ok(())
            }
            Synced::Resync(_) => self.whole(bus, at, held).await,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn directory_of(nodes: &[&str]) -> Directory {
        Directory {
            version: 3,
            principals: nodes
                .iter()
                .map(|node| {
                    let acl = fleet::node_acl(node).unwrap();
                    (Principal::Node((*node).to_owned()), acl)
                })
                .collect(),
            hub_keys: BTreeSet::from([[1; 32]]),
        }
    }

    #[test]
    fn the_difference_leads_to_what_the_records_say() {
        let held = directory_of(&["a", "b"]);
        assert_eq!(changes(&held, &held.clone()), None);
        let mut wanted = directory_of(&["b", "c"]);
        wanted
            .principals
            .get_mut(&Principal::Node("b".into()))
            .unwrap()
            .generation = [9; 16];
        wanted.hub_keys = BTreeSet::from([[2; 32]]);
        let next = held.with(changes(&held, &wanted).unwrap());
        assert_eq!(next.version, 4);
        assert_eq!(next.principals, wanted.principals);
        assert_eq!(next.hub_keys, wanted.hub_keys);
    }

    #[test]
    fn a_right_that_shrinks_is_a_change() {
        let mut held = directory_of(&["a"]);
        let node = Principal::Node("a".into());
        held.principals
            .get_mut(&node)
            .unwrap()
            .publish
            .push(">".into());
        let wanted = directory_of(&["a"]);
        let next = held.with(changes(&held, &wanted).unwrap());
        assert_eq!(next.principals, wanted.principals);
    }
}
