use axum::{Json, body::Bytes, response::Response};
use laravel::container::Inject;
use orbit_extension::{Host, HostResult, Refusal};
use serde::Serialize;

use crate::{
    SLUG, reconcile,
    setup::{BwAdapter, Setup},
    store,
};

const LOCK: &str = "collection";

#[derive(Serialize)]
pub(super) struct Data<T> {
    data: T,
}

pub(super) async fn status(host: Inject<dyn Host>) -> HostResult<Json<Data<store::Status>>> {
    Ok(Json(Data {
        data: store::status(&host.database()?).await?,
    }))
}

pub(super) async fn setup(
    host: Inject<dyn Host>,
    adapter: Inject<dyn BwAdapter>,
    body: Bytes,
) -> HostResult<Response> {
    let setup = Setup::parse(&body)?;
    let lock = host.try_lock(SLUG, LOCK)?;
    let db = host.database()?;
    if let Some(current) = store::load(&db).await?
        && (current.url != setup.url || current.collection_id != setup.collection_id)
    {
        return Err(Refusal::conflict(
            "vault.target_changed",
            "Run vault:destroy before changing the Vaultwarden URL or collection.",
        ));
    }
    host.start_operation(
        "vault.setup",
        lock,
        Box::pin(async move {
            let (setup, ()) = setup.run(adapter, |_, _| Ok(())).await?;
            store::save(&db, setup).await
        }),
    )
    .await
}

pub(super) async fn sync(
    host: Inject<dyn Host>,
    adapter: Inject<dyn BwAdapter>,
) -> HostResult<Response> {
    let lock = host.try_lock(SLUG, LOCK)?;
    let db = host.database()?;
    let setup = store::load(&db).await?.ok_or_else(|| {
        Refusal::conflict(
            "vault.not_configured",
            "Run vault:setup before syncing Vault.",
        )
    })?;
    let job_host = host.clone();
    host.start_operation(
        "vault.sync",
        lock,
        Box::pin(async move {
            let result = async {
                let credentials = job_host.database_credentials().await?;
                let mapped = store::mappings(&db).await?;
                let (_, synced) = setup
                    .run(adapter, move |bw, collection| {
                        reconcile::sync(bw, collection, credentials, &mapped)
                    })
                    .await?;
                store::record_sync(&db, synced).await
            }
            .await;
            if let Err(error) = &result {
                store::record_error(&db, error.code).await?;
            }
            result
        }),
    )
    .await
}

pub(super) async fn destroy(
    host: Inject<dyn Host>,
    adapter: Inject<dyn BwAdapter>,
) -> HostResult<Response> {
    let lock = host.try_lock(SLUG, LOCK)?;
    let db = host.database()?;
    host.start_operation(
        "vault.teardown",
        lock,
        Box::pin(async move {
            if let Some(setup) = store::load(&db).await? {
                let mapped = store::mappings(&db).await?;
                setup
                    .run(adapter, move |bw, collection| {
                        reconcile::teardown(bw, collection, &mapped)
                    })
                    .await?;
                store::remove(&db).await?;
            }
            Ok(())
        }),
    )
    .await
}
