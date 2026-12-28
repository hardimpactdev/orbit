use std::error::Error as _;

use async_nats::jetstream::{
    self, ErrorCode,
    context::{DeleteStreamError, DeleteStreamErrorKind, KeyValueError},
};
use axum::{Json, body::Bytes};
use laravel::{container::Inject, crypt::Encrypted, model::FillValue};
use orbit_extension::{Host, HostResult, Refusal, Secret};
use serde::Deserialize;
use url::Url;

use crate::{
    api::{Data, Status},
    collector::{Config, router_origin},
    forwarding::ForwardingResponder,
    node_access::{self, NodeAccess},
    router_keys,
    runtime::{Collector, load_config},
    snapshot::BUCKET,
};

pub(crate) const LOCK_KEY: &str = "setup";
const MAX_FIELD_LENGTH: usize = 512;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SetupInput {
    #[serde(rename = "cliproxy_url")]
    url: String,
    #[serde(rename = "cliproxy_management_key")]
    management_key: String,
    #[serde(rename = "cliproxy_client_key")]
    client_key: Option<String>,
}

impl SetupInput {
    fn parse(body: &[u8]) -> HostResult<Self> {
        let input: Self = serde_json::from_slice(body).map_err(|_| {
            invalid("Send a JSON object with cliproxy_url, cliproxy_management_key, and an optional cliproxy_client_key.")
        })?;
        validate_field(&input.url, "cliproxy_url")?;
        validate_field(&input.management_key, "cliproxy_management_key")?;
        if let Some(key) = &input.client_key {
            validate_field(key, "cliproxy_client_key")?;
        }
        if !Url::parse(&input.url).is_ok_and(|url| {
            matches!(url.scheme(), "http" | "https")
                && url.host_str().is_some()
                && url.username().is_empty()
                && url.password().is_none()
                && url.query().is_none()
                && url.fragment().is_none()
        }) {
            return Err(invalid(
                "cliproxy_url must be an HTTP or HTTPS URL with a host and without credentials, a query, or a fragment.",
            ));
        }
        Ok(input)
    }
}

fn validate_field(value: &str, name: &str) -> HostResult<()> {
    if value.is_empty()
        || value.chars().count() > MAX_FIELD_LENGTH
        || value.contains(['\n', '\r', '\0'])
    {
        return Err(invalid(format!(
            "{name} must be a string of 1 to {MAX_FIELD_LENGTH} characters without line breaks or NUL characters."
        )));
    }
    Ok(())
}

fn invalid(message: impl Into<String>) -> Refusal {
    Refusal::new(422, "validation_failed", message)
}

pub(super) async fn setup(
    host: Inject<dyn Host>,
    collector: Inject<Collector>,
    responder: Inject<ForwardingResponder>,
    access: Inject<NodeAccess>,
    body: Bytes,
) -> HostResult<Json<Data<Status>>> {
    let input = SetupInput::parse(&body)?;
    let _lock = host.try_lock(super::SLUG, LOCK_KEY)?;
    // A record this Hub cannot read refuses the setup: its node keys must not reach another router. `ai-router:destroy`
    // still removes it.
    let previous = load_config(&*host).await?;
    let moves = previous
        .as_ref()
        .is_none_or(|previous| router_origin(&previous.url) != router_origin(&input.url));
    let present = Config {
        url: input.url.clone(),
        management_key: Secret::new(input.management_key.clone()),
    };
    let new_client_key = input.client_key.clone().map(Secret::new);
    let management_key = encrypt(input.management_key).await?;
    let client_key = match input.client_key {
        Some(key) => Some(encrypt(key).await?),
        None => None,
    };

    // With the same config, JetStream create also succeeds for an existing bucket and keeps its entries.
    jetstream::new(host.nats()?)
        .create_key_value(jetstream::kv::Config {
            bucket: BUCKET.to_owned(),
            ..Default::default()
        })
        .await
        .map_err(|_| snapshot_unavailable())?;

    let save = async {
        host.database()?.query(
            "INSERT INTO ai_router_setups (id, router_url, management_key, client_key, created_at, updated_at)
             VALUES (1, ?1, ?2, ?3, strftime('%Y-%m-%dT%H:%M:%fZ', 'now'), strftime('%Y-%m-%dT%H:%M:%fZ', 'now'))
             ON CONFLICT (id) DO UPDATE SET router_url = excluded.router_url, management_key = excluded.management_key,
                client_key = coalesce(excluded.client_key, ai_router_setups.client_key), updated_at = excluded.updated_at",
        )
        .bind(input.url.trim_end_matches('/'))
        .bind(management_key)
        .bind(client_key)
        .statement()
        .await
        .map_err(database_error)?;
        Ok(())
    };
    // The nodes' keys belong to one router. The next one gives each node its own again.
    if moves {
        router_keys::leave(&*host, previous.as_ref(), save).await?;
    } else if let Some(new) = &new_client_key {
        let saved = router_keys::succeed_own(&*host, &present, new, save).await;
        if saved.is_err() {
            // The router can have the key of the setup that was not saved.
            node_access::refresh_keys(access.clone(), host.clone());
        }
        saved?;
    } else {
        save.await?;
    }

    responder.reconcile(host.clone()).await?;
    node_access::reconcile(&access, &host).await?;
    collector.reconcile(&*host).await?;
    Ok(Data::json(Status::configured(&*host, None)))
}

pub(super) async fn destroy(
    host: Inject<dyn Host>,
    collector: Inject<Collector>,
    responder: Inject<ForwardingResponder>,
    access: Inject<NodeAccess>,
) -> HostResult<Json<Data<Status>>> {
    let _lock = host.try_lock(super::SLUG, LOCK_KEY)?;
    if let Some(dependent) = host.enabled_dependents(super::SLUG).await?.first() {
        return Err(Refusal::conflict(
            "extension.required",
            format!("The {dependent} extension needs ai-router. Disable it first."),
        ));
    }
    // A record this Hub cannot read goes too, with every node key it holds.
    let previous = load_config(&*host).await.unwrap_or_else(|_| {
        tracing::warn!(
            "the AI Router setup is unreadable; remove the orbit-node keys at the router"
        );
        None
    });
    let result = collector
        .while_stopped(async {
            delete_snapshot(&*host).await?;
            let forget = async {
                host.database()?
                    .query("DELETE FROM ai_router_setups WHERE id = 1")
                    .statement()
                    .await
                    .map_err(database_error)?;
                Ok(())
            };
            router_keys::leave(&*host, previous.as_ref(), forget).await
        })
        .await;
    if result.is_err() {
        // A failed destroy can leave the setup configured. Resume it if the switch is still on.
        let _ = collector.reconcile(&*host).await;
    }
    result?;
    responder.reconcile(host.clone()).await?;
    node_access::reconcile(&access, &host).await?;
    Ok(Data::json(Status::unconfigured(&*host)))
}

async fn delete_snapshot(host: &dyn Host) -> HostResult<()> {
    // Clean up even without a row, in case a prior setup stopped after JetStream created the bucket.
    match jetstream::new(host.nats()?).delete_key_value(BUCKET).await {
        Ok(result) if result.success => Ok(()),
        Err(error) if bucket_missing(&error) => Ok(()),
        _ => Err(snapshot_unavailable()),
    }
}

pub(crate) async fn encrypt(plain: String) -> HostResult<Encrypted<String>> {
    FillValue::<Encrypted<String>>::fill(plain)
        .await
        .map_err(database_error)
}

pub(crate) fn database_error(_: laravel::Error) -> Refusal {
    Refusal::new(
        500,
        "internal",
        "The AI Router setup could not be stored or removed.",
    )
}

fn bucket_missing(error: &KeyValueError) -> bool {
    error
        .source()
        .and_then(|source| source.downcast_ref::<DeleteStreamError>())
        .is_some_and(|source| {
            matches!(source.kind(), DeleteStreamErrorKind::JetStream(err) if err.error_code() == ErrorCode::STREAM_NOT_FOUND)
        })
}

fn snapshot_unavailable() -> Refusal {
    Refusal::new(
        503,
        "ai_router.snapshot_unavailable",
        "The AI Router snapshot bucket could not be changed.",
    )
}

#[cfg(test)]
mod tests {
    use super::SetupInput;

    #[test]
    fn setup_accepts_a_hub_reachable_url_and_an_optional_client_key() {
        let input = SetupInput::parse(
            br#"{
            "cliproxy_url": "https://router.example.test/cli-proxy",
            "cliproxy_management_key": "fixture-key",
            "cliproxy_client_key": null
        }"#,
        )
        .expect("valid setup");
        assert_eq!(input.url, "https://router.example.test/cli-proxy");
        assert!(input.client_key.is_none());
    }

    #[test]
    fn setup_rejects_embedded_credentials_and_invalid_keys_without_echoing_them() {
        for body in [
            r#"{"cliproxy_url":"https://user:fixture-secret@router.example.test","cliproxy_management_key":"fixture-secret"}"#,
            r#"{"cliproxy_url":"https://router.example.test","cliproxy_management_key":"fixture-secret\n"}"#,
        ] {
            let error = SetupInput::parse(body.as_bytes())
                .err()
                .expect("refused input");
            assert_eq!(error.status, 422);
            assert!(!error.message.contains("fixture-secret"));
        }
    }
}
