use std::{collections::BTreeSet, mem, sync::Mutex};

use laravel::{container::Inject, db::Connection};
use orbit_extension::{DatabaseUser, Host, HostResult};

use crate::{BwAdapter, LOCK, SLUG, reconcile, store};

/// A batch waiting for the collection lock or for the current batch to finish.
/// `None` means there is no worker. An empty set means a worker took the batch.
#[derive(Default)]
pub(super) struct PendingUsers(Mutex<Option<BTreeSet<DatabaseUser>>>);

pub(super) async fn enqueue(users: &[DatabaseUser]) -> HostResult<()> {
    let pending = laravel::resolve::<PendingUsers>()
        .await
        .map_err(store::database_error)?;
    let host = laravel::resolve::<dyn Host>()
        .await
        .map_err(store::database_error)?;
    let db = host.database()?;
    let adapter = laravel::resolve::<dyn BwAdapter>()
        .await
        .map_err(store::database_error)?;
    if pending.push(users) {
        laravel::task::spawn(async move {
            let _lock = match host.lock(SLUG, LOCK).await {
                Ok(lock) => lock,
                Err(error) => {
                    *pending.0.lock().expect("pending Vault users") = None;
                    record_failure(&db, error.code).await;
                    return;
                }
            };
            // Take the batch only after acquiring the collection lock. Changes arriving during
            // a session form the next batch, which reads committed credentials again.
            while let Some(users) = pending.take() {
                if let Err(error) = sync(&*host, &db, adapter.clone(), users).await {
                    record_failure(&db, error.code).await;
                }
            }
        });
    }
    Ok(())
}

impl PendingUsers {
    fn push(&self, users: &[DatabaseUser]) -> bool {
        let mut pending = self.0.lock().expect("pending Vault users");
        let start = pending.is_none();
        pending
            .get_or_insert_default()
            .extend(users.iter().cloned());
        start
    }

    fn take(&self) -> Option<BTreeSet<DatabaseUser>> {
        let mut pending = self.0.lock().expect("pending Vault users");
        let users = pending
            .as_mut()
            .map(mem::take)
            .filter(|users| !users.is_empty());
        if users.is_none() {
            *pending = None;
        }
        users
    }
}

async fn sync(
    host: &dyn Host,
    db: &Connection,
    adapter: Inject<dyn BwAdapter>,
    users: BTreeSet<DatabaseUser>,
) -> HostResult<()> {
    if !host.extension_enabled(SLUG).await? {
        return Ok(());
    }
    let Some(setup) = store::load(db).await? else {
        return Ok(());
    };
    let mut credentials = Vec::new();
    let mut targets = BTreeSet::new();
    for user in users {
        credentials.extend(host.database_user_credential(&user).await?);
        targets.insert(reconcile::user_source(user.connection_id, &user.username));
    }
    let mapped = store::mappings(db).await?;
    let (_, (targets, synced)) = setup
        .run(adapter, move |bw, collection| {
            let synced = reconcile::sync(bw, collection, credentials, &mapped, Some(&targets))?;
            Ok((targets, synced))
        })
        .await?;
    store::record_sync(db, synced, Some(targets)).await
}

async fn record_failure(db: &Connection, code: &'static str) {
    tracing::warn!(code, "database user Vault sync failed");
    if let Err(error) = store::record_error(db, code).await {
        tracing::error!(code = error.code, "could not record Vault sync failure");
    }
}
