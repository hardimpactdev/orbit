//! Shared CI capacity for proof-copy admission and teardown.

use futures::future::BoxFuture;
use uuid::Uuid;

use crate::{Host, HostResult};

/// The fleet's Tasks-owned pool of CI places.
pub trait CiPlaces: Send + Sync {
    /// Claims one place for this proof copy before creating it. Returns its place number, or
    /// `None` if the node has no free place. Retrying the same copy returns the same place.
    fn claim<'a>(
        &'a self,
        host: &'a dyn Host,
        node: &'a str,
        copy: Uuid,
    ) -> BoxFuture<'a, HostResult<Option<u32>>>;

    /// Releases the claim after the proof copy has been removed. Safe to repeat.
    fn release<'a>(
        &'a self,
        host: &'a dyn Host,
        node: &'a str,
        copy: Uuid,
    ) -> BoxFuture<'a, HostResult<()>>;

    /// The GitHub runners that Tasks registered, each from the node of its place.
    fn runners<'a>(&'a self, host: &'a dyn Host) -> BoxFuture<'a, HostResult<Vec<PlacedRunner>>>;
}

/// A GitHub runner that Tasks registered.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlacedRunner {
    /// What GitHub calls it.
    pub name: String,
    /// `owner/name`.
    pub repository: String,
    /// The name of the node it runs on.
    pub node: String,
}
