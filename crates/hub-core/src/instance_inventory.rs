//! Answers each node with every Instance the Hub records on it, so that the node knows what it may delete.

use orbit_proto::{ask, instance_inventory};

use crate::{
    AppState,
    asks::{Failure, read},
    db,
};

/// Answers the nodes from now on.
pub fn answer(state: &AppState) {
    state
        .asks
        .on(ask::INSTANCES, async |node: String, payload| {
            let request: instance_inventory::Request = read(&payload)?;
            let ids = db::instances::inventory_ids(&node).await?;
            Ok::<_, Failure>(request.complete(&node, ids))
        });
}
