use std::collections::{BTreeMap, BTreeSet};

use laravel::{crypt::Encrypted, db::Connection, model::FillValue};
use orbit_extension::{HostResult, Refusal};
use serde::Serialize;
use uuid::Uuid;

use crate::setup::Setup;

pub(super) type Mappings = BTreeMap<String, Uuid>;

#[derive(Serialize)]
pub(super) struct Status {
    configured: bool,
    items: i64,
    last_synced_at: Option<String>,
    last_error: Option<String>,
}

pub(super) async fn status(db: &Connection) -> HostResult<Status> {
    let row = db
        .query(
            "SELECT EXISTS(SELECT 1 FROM vault_setups), (SELECT COUNT(*) FROM vault_items),
                (SELECT last_synced_at FROM vault_setups), (SELECT last_error FROM vault_setups)",
        )
        .select_one()
        .await
        .map_err(database_error)?
        .ok_or_else(storage_error)?;
    Ok(Status {
        configured: row.try_get(0).map_err(database_error)?,
        items: row.try_get(1).map_err(database_error)?,
        last_synced_at: row.try_get(2).map_err(database_error)?,
        last_error: row.try_get(3).map_err(database_error)?,
    })
}

pub(super) async fn load(db: &Connection) -> HostResult<Option<Setup>> {
    let row = db
        .query("SELECT url, account, client_id, client_secret, master_password, collection_id FROM vault_setups WHERE id = 1")
        .select_one()
        .await
        .map_err(database_error)?;
    row.map(|row| {
        let field = |index| {
            row.try_get::<Encrypted<String>>(index)
                .map(Encrypted::into_inner)
                .map_err(database_error)
        };
        Ok(Setup {
            url: field(0)?,
            account: field(1)?,
            client_id: field(2)?,
            client_secret: field(3)?,
            master_password: field(4)?,
            collection_id: field(5)?.parse().map_err(|_| storage_error())?,
        })
    })
    .transpose()
}

pub(super) async fn save(db: &Connection, setup: Setup) -> HostResult<()> {
    db.query(
        "INSERT INTO vault_setups (id, url, account, client_id, client_secret, master_password, collection_id)
         VALUES (1, ?1, ?2, ?3, ?4, ?5, ?6)
         ON CONFLICT (id) DO UPDATE SET url = excluded.url, account = excluded.account, client_id = excluded.client_id,
             client_secret = excluded.client_secret, master_password = excluded.master_password,
             collection_id = excluded.collection_id, last_error = NULL",
    )
    .bind(encrypt(setup.url).await?)
    .bind(encrypt(setup.account).await?)
    .bind(encrypt(setup.client_id).await?)
    .bind(encrypt(setup.client_secret).await?)
    .bind(encrypt(setup.master_password).await?)
    .bind(encrypt(setup.collection_id.to_string()).await?)
    .statement()
    .await
    .map_err(database_error)?;
    Ok(())
}

pub(super) async fn mappings(db: &Connection) -> HostResult<Mappings> {
    db.query("SELECT source, item_id FROM vault_items")
        .select()
        .await
        .map_err(database_error)?
        .into_iter()
        .map(|row| {
            let id: String = row.try_get(1).map_err(database_error)?;
            Ok((
                row.try_get(0).map_err(database_error)?,
                id.parse().map_err(|_| storage_error())?,
            ))
        })
        .collect()
}

pub(super) async fn record_sync(
    db: &Connection,
    mappings: Mappings,
    targets: Option<BTreeSet<String>>,
) -> HostResult<()> {
    orbit_extension::transaction(database_error, async {
        let full = targets.is_none();
        if let Some(targets) = targets {
            for source in targets {
                db.query("DELETE FROM vault_items WHERE source = ?1")
                    .bind(source)
                    .statement()
                    .await
                    .map_err(database_error)?;
            }
        } else {
            db.query("DELETE FROM vault_items")
                .statement()
                .await
                .map_err(database_error)?;
        }
        for (source, id) in mappings {
            db.query("INSERT INTO vault_items (source, item_id) VALUES (?1, ?2)")
                .bind(source)
                .bind(id.to_string())
                .statement()
                .await
                .map_err(database_error)?;
        }
        // A targeted success does not resolve a failure for another source. Full sync repairs the collection.
        db.query(
            "UPDATE vault_setups SET last_synced_at = strftime('%Y-%m-%dT%H:%M:%fZ', 'now'),
                  last_error = CASE WHEN ?1 THEN NULL ELSE last_error END WHERE id = 1",
        )
        .bind(full)
        .statement()
        .await
        .map_err(database_error)?;
        Ok(())
    })
    .await
}

pub(super) async fn record_error(db: &Connection, code: &'static str) -> HostResult<()> {
    db.query("UPDATE vault_setups SET last_error = ?1 WHERE id = 1")
        .bind(code)
        .statement()
        .await
        .map_err(database_error)?;
    Ok(())
}

pub(super) async fn remove(db: &Connection) -> HostResult<()> {
    db.query("DELETE FROM vault_setups WHERE id = 1")
        .statement()
        .await
        .map_err(database_error)?;
    Ok(())
}

async fn encrypt(value: String) -> HostResult<Encrypted<String>> {
    FillValue::<Encrypted<String>>::fill(value)
        .await
        .map_err(database_error)
}

pub(super) fn database_error(_: laravel::Error) -> Refusal {
    storage_error()
}

fn storage_error() -> Refusal {
    Refusal::new(
        500,
        "vault.storage_failed",
        "The Gateway could not read or write Vault state.",
    )
}
