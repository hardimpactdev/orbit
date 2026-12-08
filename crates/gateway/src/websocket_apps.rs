//! Publishes app changes to JetStream KV and serves sealed snapshots over Core NATS.

use std::collections::BTreeMap;

use async_nats::{HeaderMap, Message, jetstream};
use futures::StreamExt as _;
use orbit_proto::{seal, websocket_apps as wire};

use crate::{
    AppState,
    db::{self, websockets as apps},
    locks::{Claim, Key, ResourceKind},
};

const PAGE_SIZE: usize = 128;

/// Pending and failed installations still belong to the role. Removal cuts off new secrets.
pub(crate) async fn authorized(node: &str) -> db::Result<bool> {
    Ok(db::get_role(node, "websocket")
        .await?
        .is_some_and(|role| role.status != "removing"))
}

pub(crate) async fn lock(state: &AppState) -> Claim {
    state
        .locks
        .claim(
            [Key::new(ResourceKind::WebsocketRegistry, "websocket")],
            None,
        )
        .await
        .expect("a registry lock without a timeout cannot expire")
}

/// Holds one app name through its attachment or credential change.
pub(crate) async fn lock_app(state: &AppState, name: &str) -> Claim {
    state
        .locks
        .claim([Key::new(ResourceKind::WebsocketApp, name)], None)
        .await
        .expect("an app lock without a timeout cannot expire")
}

type Result<T> = anyhow::Result<T>;

fn database_error(err: laravel::Error) -> anyhow::Error {
    anyhow::anyhow!("{err}")
}

async fn bucket(state: &AppState) -> Result<jetstream::kv::Store> {
    let js = jetstream::new(state.nats.clone());
    let name = wire::bucket(&state.subject_prefix);
    Ok(js.get_key_value(&name).await?)
}

async fn recipients() -> db::Result<BTreeMap<String, String>> {
    db::sql(
        "SELECT n.name, n.seal_key FROM nodes n JOIN node_roles r ON r.node = n.name
             WHERE r.role = 'websocket' AND r.status <> 'removing' AND n.seal_key IS NOT NULL",
    )?
    .select()
    .await?
    .iter()
    .map(|r| Ok((r.try_get(0)?, r.try_get(1)?)))
    .collect()
}

fn headers(version: &apps::Version) -> HeaderMap {
    let mut headers = HeaderMap::new();
    headers.insert(wire::EPOCH, version.epoch.as_str());
    headers.insert(wire::REVISION, version.revision.to_string().as_str());
    headers
}

async fn put(
    state: &AppState,
    app: &wire::App,
    version: &apps::Version,
    recipients: &BTreeMap<String, String>,
) -> Result<()> {
    let plaintext = zeroize::Zeroizing::new(serde_json::to_vec(app)?);
    let sealed: wire::SealedApps = recipients
        .iter()
        .map(|(node, public)| Ok((node.clone(), seal::seal(public, &plaintext)?)))
        .collect::<Result<_>>()?;
    jetstream::new(state.nats.clone())
        .publish_with_headers(
            wire::subject(&state.subject_prefix, &app.app_id),
            headers(version),
            serde_json::to_vec(&sealed)?.into(),
        )
        .await?
        .await?;
    Ok(())
}

pub(crate) async fn upsert(
    state: &AppState,
    app: &wire::App,
    version: &apps::Version,
) -> Result<()> {
    #[cfg(test)]
    if state.bus.agent().is_some() {
        return Ok(());
    }
    put(
        state,
        app,
        version,
        &recipients().await.map_err(database_error)?,
    )
    .await
}

pub(crate) async fn delete(state: &AppState, app_id: &str, version: &apps::Version) -> Result<()> {
    #[cfg(test)]
    if state.bus.agent().is_some() {
        return Ok(());
    }
    let mut headers = headers(version);
    headers.insert("KV-Operation", "PURGE");
    headers.insert("Nats-Rollup", "sub");
    jetstream::new(state.nats.clone())
        .publish_with_headers(
            wire::subject(&state.subject_prefix, app_id),
            headers,
            Default::default(),
        )
        .await?
        .await?;
    Ok(())
}

/// Repairs the projection from the Gateway's durable registry, then asks connected agents to resnapshot.
pub(crate) async fn sync(state: &AppState) -> Result<()> {
    #[cfg(test)]
    if state.bus.agent().is_some() {
        return Ok(());
    }
    let _held = lock(state).await;
    let store = bucket(state).await?;
    let version = apps::version().await.map_err(database_error)?;
    let mut live = apps::list(None, apps::APP_LIMIT as usize)
        .await
        .map_err(database_error)?;
    live.retain(|app| app.name != apps::GATEWAY_APP);
    let ids: std::collections::HashSet<_> = live.iter().map(|app| app.app_id.as_str()).collect();
    let mut keys = store.keys().await?;
    while let Some(key) = keys.next().await {
        let key = key?;
        if key != wire::REFRESH && !ids.contains(key.as_str()) {
            store.purge(key).await?;
        }
    }
    let recipients = recipients().await.map_err(database_error)?;
    for app in &live {
        put(state, &app.registry_entry(), &version, &recipients).await?;
    }
    store.put(wire::REFRESH, Default::default()).await?;
    Ok(())
}

pub(crate) async fn start(state: &AppState) -> Result<async_nats::Subscriber> {
    let js = jetstream::new(state.nats.clone());
    let name = wire::bucket(&state.subject_prefix);
    if js.get_key_value(&name).await.is_err() {
        js.create_key_value(jetstream::kv::Config {
            bucket: name,
            ..Default::default()
        })
        .await?;
    }
    let requests = state
        .nats
        .subscribe(wire::snapshot_subject(&state.subject_prefix, "*"))
        .await?;
    state.nats.flush().await?;
    Ok(requests)
}

pub(crate) async fn serve(state: AppState, requests: async_nats::Subscriber) {
    requests
        .for_each_concurrent(16, |msg| async {
            if let Err(err) = answer(&state, msg).await {
                tracing::warn!(%err, "answer websocket registry snapshot");
            }
        })
        .await;
}

async fn answer(state: &AppState, msg: Message) -> Result<()> {
    let Some(node) = wire::request_node(&state.subject_prefix, msg.subject.as_str()) else {
        return Ok(());
    };
    let Some(reply) = msg
        .reply
        .as_ref()
        .filter(|reply| crate::objects::own_inbox(node, reply))
    else {
        return Ok(());
    };
    if !authorized(node).await.map_err(database_error)? {
        return Ok(());
    }
    let Some(Some(public)) = db::node_seal_key(node).await.map_err(database_error)? else {
        return Ok(());
    };
    let request: wire::PageRequest = serde_json::from_slice(&msg.payload)?;
    // A KV event can reach an agent before its row is committed. A snapshot of that
    // revision must include the final row, or the agent could discard the event as seen.
    let page = {
        let _held = lock(state).await;
        apps::snapshot_page(request.after.as_deref(), PAGE_SIZE)
            .await
            .map_err(database_error)?
    };
    let plaintext = zeroize::Zeroizing::new(serde_json::to_vec(&page)?);
    let payload = seal::seal(&public, &plaintext)?;
    state.nats.publish(reply.clone(), payload.into()).await?;
    Ok(())
}
