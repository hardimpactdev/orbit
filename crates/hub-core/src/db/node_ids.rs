//! Node names and node identities ([`NodeId`]).
//!
//! The database holds identities: each foreign key to `nodes`, and each column and Operation input without one that names
//! a node. A query takes a node by its current name and answers with it: `(SELECT id FROM nodes WHERE name = ?1)` on the
//! way in, `(SELECT name FROM nodes WHERE id = node)` on the way out. A record that outlives its node, such as an
//! Operation, reads its name from the view `node_names`, which also has the nodes that are gone (`former_nodes`). A name
//! in such a record that is no identity is from before the identities, of a node that was gone by then.

use std::collections::{BTreeMap, BTreeSet};

use serde_json::Value;

use super::{Operation, Result, json_list, sql};
use crate::node_id::NodeId;
use crate::node_rename::outdated;
use crate::operations::kinds;

pub mod upgrade;

/// The node called `name` now. Within a request, none when another one had the name as it began ([`crate::node_rename`]).
pub async fn find(name: &str) -> Result<Option<NodeId>> {
    let found = sql("SELECT id FROM nodes WHERE name = ?1")?
        .bind(name)
        .select_one()
        .await?
        .map(|row| NodeId::read(&row, 0))
        .transpose()?;
    Ok(found.filter(|_| !outdated(name)))
}

/// The code of an Operation refused because it names a node that nobody has, or has any more: the node was renamed or removed
/// after the request found it.
pub const UNKNOWN: &str = "node.not_found";

/// [`find`], where a missing node is a fault of the caller.
pub async fn require(name: &str) -> Result<NodeId> {
    find(name)
        .await?
        .ok_or_else(|| laravel::Error::msg(format!("node {name} not found")))
}

/// [`require`] for each of `names`, in their order.
pub async fn require_all<T: AsRef<str>>(names: &[T]) -> Result<Vec<NodeId>> {
    let mut ids = Vec::with_capacity(names.len());
    for name in names {
        ids.push(require(name.as_ref()).await?);
    }
    Ok(ids)
}

/// Whether a node other than `except` is called `name`, in any spelling. One that had it as this request began still has it here.
pub async fn taken(name: &str, except: NodeId) -> Result<bool> {
    Ok(outdated(name)
        || sql("SELECT EXISTS (SELECT 1 FROM nodes WHERE lower(name) = lower(?1) AND id <> ?2)")?
            .bind(name)
            .bind(except.to_string())
            .scalar::<bool>()
            .await?
            .unwrap_or(false))
}

/// The current name of node `id`, unless it is gone.
pub async fn name(id: NodeId) -> Result<Option<String>> {
    sql("SELECT name FROM nodes WHERE id = ?1")?
        .bind(id.to_string())
        .scalar::<String>()
        .await
}

/// The idempotency scope node `id` had before nodes had identities: its address and the time it was recorded. Files outside
/// the database that recorded one still hold it.
pub(crate) async fn former_scope(id: NodeId) -> Result<Option<String>> {
    Ok(
        sql("SELECT wireguard_ip || ' ' || created_at FROM nodes WHERE id = ?1")?
            .bind(id.to_string())
            .scalar::<Option<String>>()
            .await?
            .flatten(),
    )
}

/// The members of an Operation's input that name a node whatever its kind.
const TARGETS: [&str; 6] = [
    "node",
    "nodes",
    "worker_node",
    "candidate_node",
    "consumer",
    "device_node",
];

/// The members that name a node only for this kind: elsewhere a `source` is an address or a file.
fn kind_targets(kind: &str) -> &'static [&'static str] {
    match kind {
        kinds::ROLE_RELOCATE => &["from"],
        orbit_proto::action::INSTANCE_REPLICA
        | kinds::INSTANCE_TRANSFER
        | kinds::databases::SERVER_TRANSFER => &["source", "destination"],
        _ => &[],
    }
}

/// Each place in the `input` of an Operation of `kind` that names a node.
fn targets<'a>(kind: &str, input: &'a mut Value) -> Vec<&'a mut String> {
    let own = kind_targets(kind);
    let Some(members) = input.as_object_mut() else {
        return Vec::new();
    };
    members
        .iter_mut()
        .filter(|(key, _)| TARGETS.contains(&key.as_str()) || own.contains(&key.as_str()))
        .flat_map(|(_, value)| match value {
            Value::Array(items) => items.iter_mut().collect(),
            one => vec![one],
        })
        .filter_map(|value| match value {
            Value::String(name) => Some(name),
            _ => None,
        })
        .collect()
}

/// The identity an Operation holds for the node it calls `name`. It is read in the transaction that records the Operation, so
/// one that was admitted under a name its node just gave up is refused ([`UNKNOWN`]) and never finds the name's next node.
async fn recorded(name: &str) -> Result<String> {
    match find(name).await? {
        Some(id) => Ok(id.to_string()),
        None => Err(laravel::Error::msg(format!(
            "{UNKNOWN}: node {name} not found"
        ))),
    }
}

/// What `operations.node` holds for `node`: its identity, or [`kinds::CONVERGE_MANY`] as it is.
async fn stored(node: &str) -> Result<String> {
    if node == kinds::CONVERGE_MANY {
        return Ok(node.to_owned());
    }
    recorded(node).await
}

/// `op`'s node and input as the database holds them. An Operation on a node nobody has is refused: its name could be
/// another node's by the time the Operation runs.
pub(super) async fn store(op: &Operation) -> Result<(String, Value)> {
    let mut input = op.input.clone();
    for target in targets(&op.kind, &mut input) {
        *target = recorded(target).await?;
    }
    Ok((stored(&op.node).await?, input))
}

/// Which name a stored Operation shows for a node that is gone.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Gone {
    /// The last one it had, for people.
    Named,
    /// None: the identity stays, which is no node's name. What acts on the Operation then never finds another node that
    /// has the name now.
    Unnamed,
}

/// Gives the nodes in stored Operations their current names.
pub(super) async fn load<'a>(
    operations: impl IntoIterator<Item = &'a mut Operation>,
    gone: Gone,
) -> Result<()> {
    let mut places: Vec<&mut String> = Vec::new();
    for op in operations {
        places.push(&mut op.node);
        places.extend(targets(&op.kind, &mut op.input));
    }
    let ids: BTreeSet<&str> = places
        .iter()
        .map(|place| place.as_str())
        .filter(|place| place.parse::<NodeId>().is_ok())
        .collect();
    if ids.is_empty() {
        return Ok(());
    }
    let names: BTreeMap<String, String> = sql(match gone {
        Gone::Named => {
            "SELECT id, name FROM node_names WHERE id IN (SELECT value FROM json_each(?1))"
        }
        Gone::Unnamed => "SELECT id, name FROM nodes WHERE id IN (SELECT value FROM json_each(?1))",
    })?
    .bind(json_list(&ids)?)
    .select()
    .await?
    .iter()
    .map(|row| Ok((row.try_get(0)?, row.try_get(1)?)))
    .collect::<Result<_>>()?;
    for place in places {
        if let Some(name) = names.get(place) {
            place.clone_from(name);
        }
    }
    Ok(())
}

/// The identities of the nodes an open Operation names, for its locks. One that [`Gone::Unnamed`] left as an identity
/// is that node.
pub(crate) async fn locked(names: &[String]) -> Result<Vec<NodeId>> {
    let mut ids = Vec::with_capacity(names.len());
    for name in names {
        ids.push(match (find(name).await?, name.parse()) {
            (Some(id), _) | (None, Ok(id)) => id,
            (None, Err(_)) => require(name).await?,
        });
    }
    Ok(ids)
}

#[cfg(test)]
mod tests;
