use std::collections::{BTreeMap, BTreeSet};

use orbit_extension::{DatabaseCredential, DatabaseCredentialKind};
use uuid::Uuid;

use crate::{Collection, DatabaseItem, Error, Field, Item, Vaultwarden, store::Mappings};

const NOTES: &str = "Managed by Orbit. Orbit overwrites changes made here and deletes this item when the database or user is removed.";

pub(super) fn sync(
    bw: &mut dyn Vaultwarden,
    collection: Collection,
    credentials: Vec<DatabaseCredential>,
    mapped: &Mappings,
    targets: Option<&BTreeSet<String>>,
) -> Result<Mappings, Error> {
    let active = in_collection(bw.list(collection.id)?, collection);
    let trash = in_collection(bw.list_trash(collection.id)?, collection);
    let mapped_sources: BTreeMap<_, _> = mapped
        .iter()
        .map(|(source, id)| (*id, source.as_str()))
        .collect();
    let mut candidates = BTreeMap::new();
    for (id, item) in &active {
        if !mapped_sources.contains_key(id)
            && let Some(source) = item.source.as_deref().filter(|source| managed(source))
        {
            candidates.entry(source).or_insert(*id);
        }
    }

    let mut synced = Mappings::new();
    for credential in credentials {
        let Some((source, name)) = identity(&credential) else {
            continue;
        };
        let existing = mapped
            .get(&source)
            .copied()
            .filter(|id| active.contains_key(id))
            .or_else(|| candidates.remove(source.as_str()));
        let current = existing.and_then(|id| active.get(&id));
        let id = upsert(bw, collection, current, &credential, &source, &name)?;
        synced.insert(source, id);
    }

    let kept: BTreeSet<_> = synced.values().copied().collect();
    for (id, item) in active.into_iter().chain(trash) {
        let source = mapped_sources
            .get(&id)
            .copied()
            .or_else(|| item.source.as_deref().filter(|source| managed(source)));
        if !kept.contains(&id)
            && source.is_some_and(|source| targets.is_none_or(|targets| targets.contains(source)))
        {
            bw.delete(id)?;
        }
    }
    Ok(synced)
}

pub(super) fn teardown(
    bw: &mut dyn Vaultwarden,
    collection: Collection,
    mapped: &Mappings,
) -> Result<(), Error> {
    let active = in_collection(bw.list(collection.id)?, collection);
    let trash = in_collection(bw.list_trash(collection.id)?, collection);
    let mapped_ids: BTreeSet<_> = mapped.values().copied().collect();
    for (id, item) in active.into_iter().chain(trash) {
        if mapped_ids.contains(&id) || item.source.as_deref().is_some_and(managed) {
            bw.delete(id)?;
        }
    }
    Ok(())
}

fn in_collection(items: Vec<Item>, collection: Collection) -> BTreeMap<Uuid, Item> {
    items
        .into_iter()
        .filter(|item| {
            item.organization_id == Some(collection.organization_id)
                && item.collection_ids.contains(&collection.id)
        })
        .map(|item| (item.id, item))
        .collect()
}

fn identity(credential: &DatabaseCredential) -> Option<(String, String)> {
    let id = credential.connection_id;
    match credential.kind {
        DatabaseCredentialKind::Owner => Some((owner_source(id), credential.slug.clone())),
        DatabaseCredentialKind::User => Some((
            user_source(id, &credential.username),
            format!("{} ({})", credential.slug, credential.username),
        )),
        _ => None,
    }
}

pub(super) fn owner_source(connection_id: i64) -> String {
    format!("database-connection:{connection_id}")
}

pub(super) fn user_source(connection_id: i64, username: &str) -> String {
    format!("database-user:{connection_id}:{username}")
}

fn managed(source: &str) -> bool {
    let valid_id = |id: &str| id.parse::<i64>().is_ok_and(|id| id > 0);
    if let Some(id) = source.strip_prefix("database-connection:") {
        return valid_id(id);
    }
    source
        .strip_prefix("database-user:")
        .and_then(|user| user.split_once(':'))
        .is_some_and(|(id, username)| valid_id(id) && !username.is_empty())
}

fn upsert(
    bw: &mut dyn Vaultwarden,
    collection: Collection,
    existing: Option<&Item>,
    credential: &DatabaseCredential,
    source: &str,
    name: &str,
) -> Result<Uuid, Error> {
    let driver = if credential.driver == "pgsql" {
        "postgresql"
    } else {
        &credential.driver
    };
    let port = credential.port.to_string();
    let item = DatabaseItem {
        name,
        notes: NOTES,
        fields: &[
            Field::Text("vault.schema", "1"),
            Field::Text("type", "database"),
            Field::Text("driver", driver),
            Field::Text("host", &credential.host),
            Field::Text("port", &port),
            Field::Text("database", &credential.database),
            Field::Text("username", &credential.username),
            Field::Hidden("password", credential.password.expose()),
            Field::Text("tls", "disabled"),
            Field::Text("orbit.source", source),
        ],
    };
    let written = if let Some(existing) = existing {
        let id = existing.id;
        if existing.matches(&item) {
            return Ok(id);
        }
        let written = bw.edit(id, collection.organization_id, &item)?;
        if written.id != id {
            return Err(Error::InvalidOutput("edit"));
        }
        written
    } else {
        bw.create(collection, &item)?
    };
    if written.id.is_nil() {
        return Err(Error::InvalidOutput("item"));
    }
    Ok(written.id)
}
