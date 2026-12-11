use axum::{Json, body::Bytes, response::Response};
use laravel::container::Inject;
use orbit_extension::{Host, HostResult, Refusal};
use serde::{Deserialize, Serialize};

use crate::{
    LOCK, SLUG, reconcile,
    setup::{BwAdapter, Setup},
    store,
};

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
                        reconcile::sync(bw, collection, credentials, &mapped, None)
                    })
                    .await?;
                store::record_sync(&db, synced, None).await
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

/// Options for `vault:destroy`.
#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct Destroy {
    /// Remove the Gateway's Vault state even when Vaultwarden or the collection cannot be reached.
    #[serde(default)]
    force: bool,
}

impl Destroy {
    fn parse(body: &[u8]) -> HostResult<Self> {
        if body.iter().all(u8::is_ascii_whitespace) {
            return Ok(Self::default());
        }
        // A struct also reads from a JSON array, so only an object is accepted.
        serde_json::from_slice::<serde_json::Map<String, serde_json::Value>>(body)
            .and_then(|object| serde_json::from_value(object.into()))
            .map_err(|_| {
                Refusal::new(
                    422,
                    "validation.failed",
                    "Send no body, or a JSON object whose only field is the boolean force.",
                )
            })
    }
}

pub(super) async fn destroy(
    host: Inject<dyn Host>,
    adapter: Inject<dyn BwAdapter>,
    body: Bytes,
) -> HostResult<Response> {
    let Destroy { force } = Destroy::parse(&body)?;
    let lock = host.try_lock(SLUG, LOCK)?;
    let db = host.database()?;
    host.start_operation(
        "vault.teardown",
        lock,
        Box::pin(async move {
            if let Some(setup) = store::load(&db).await? {
                let mapped = store::mappings(&db).await?;
                let removed = setup
                    .run(adapter, move |bw, collection| {
                        reconcile::teardown(bw, collection, &mapped)
                    })
                    .await;
                match removed {
                    Ok(_) => {}
                    // A server or collection that is gone for good would otherwise keep the setup forever.
                    Err(error) if force => tracing::warn!(
                        code = error.code,
                        "Vault teardown could not remove the Vaultwarden items; force removes the Gateway state and leaves them"
                    ),
                    Err(error) => return Err(error),
                }
                store::remove(&db).await?;
            }
            Ok(())
        }),
    )
    .await
}

#[cfg(test)]
mod tests {
    use super::Destroy;

    #[test]
    fn destroy_takes_no_body_or_only_a_boolean_force() {
        for body in [&b""[..], b"  \n", b"{}", br#"{"force": false}"#] {
            assert!(!Destroy::parse(body).unwrap().force);
        }
        assert!(Destroy::parse(br#"{"force": true}"#).unwrap().force);
        for body in [
            &br#"{"force": "yes"}"#[..],
            br#"{"purge": true}"#,
            b"[true]",
            b"force",
        ] {
            assert_eq!(Destroy::parse(body).unwrap_err().code, "validation.failed");
        }
    }
}
