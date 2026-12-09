use std::{collections::BTreeSet, mem, sync::Mutex};

use laravel::{container::Inject, db::Connection};
use orbit_extension::{DatabaseCredentialTarget, Host, HostResult};

use crate::{BwAdapter, LOCK, SLUG, reconcile, store};

/// A batch waiting for the collection lock or for the current batch to finish.
/// `None` means there is no worker. An empty set means a worker took the batch.
#[derive(Default)]
pub(super) struct PendingCredentials(Mutex<Option<BTreeSet<DatabaseCredentialTarget>>>);

pub(super) async fn enqueue(targets: &[DatabaseCredentialTarget]) -> HostResult<()> {
    let pending = laravel::resolve::<PendingCredentials>()
        .await
        .map_err(store::database_error)?;
    let host = laravel::resolve::<dyn Host>()
        .await
        .map_err(store::database_error)?;
    let db = host.database()?;
    let adapter = laravel::resolve::<dyn BwAdapter>()
        .await
        .map_err(store::database_error)?;
    if pending.push(targets) {
        laravel::task::spawn(async move {
            let _lock = match host.lock(SLUG, LOCK).await {
                Ok(lock) => lock,
                Err(error) => {
                    *pending.0.lock().expect("pending Vault credentials") = None;
                    record_failure(&db, error.code).await;
                    return;
                }
            };
            // Take the batch only after acquiring the collection lock. Changes arriving during
            // a session form the next batch, which reads committed credentials again.
            while let Some(batch) = pending.take() {
                if let Err(error) = sync(&*host, &db, adapter.clone(), batch).await {
                    record_failure(&db, error.code).await;
                }
            }
        });
    }
    Ok(())
}

impl PendingCredentials {
    fn push(&self, targets: &[DatabaseCredentialTarget]) -> bool {
        let mut pending = self.0.lock().expect("pending Vault credentials");
        let start = pending.is_none();
        pending
            .get_or_insert_default()
            .extend(targets.iter().cloned());
        start
    }

    fn take(&self) -> Option<BTreeSet<DatabaseCredentialTarget>> {
        let mut pending = self.0.lock().expect("pending Vault credentials");
        let batch = pending
            .as_mut()
            .map(mem::take)
            .filter(|batch| !batch.is_empty());
        if batch.is_none() {
            *pending = None;
        }
        batch
    }
}

async fn sync(
    host: &dyn Host,
    db: &Connection,
    adapter: Inject<dyn BwAdapter>,
    batch: BTreeSet<DatabaseCredentialTarget>,
) -> HostResult<()> {
    if !host.extension_enabled(SLUG).await? {
        return Ok(());
    }
    let Some(setup) = store::load(db).await? else {
        return Ok(());
    };
    let mut credentials = Vec::new();
    let mut targets = BTreeSet::new();
    for target in batch {
        let source = match &target {
            DatabaseCredentialTarget::Owner { connection_id } => {
                reconcile::owner_source(*connection_id)
            }
            DatabaseCredentialTarget::User {
                connection_id,
                username,
            } => reconcile::user_source(*connection_id, username),
            _ => continue,
        };
        credentials.extend(host.database_credential(&target).await?);
        targets.insert(source);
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
    tracing::warn!(code, "database credential Vault sync failed");
    if let Err(error) = store::record_error(db, code).await {
        tracing::error!(code = error.code, "could not record Vault sync failure");
    }
}
