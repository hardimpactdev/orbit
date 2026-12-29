//! Publishes app changes to JetStream KV and serves sealed snapshots over Core NATS and the message bus. A node on the bus hears
//! only that the apps changed ([`announce`]), and asks for them again.

use std::collections::BTreeMap;

use async_nats::{HeaderMap, jetstream};
use futures::{StreamExt as _, TryStreamExt as _};
use orbit_hub_core::asks::{self, Failure};
use orbit_hub_core::bus_link::Notice;
use orbit_hub_core::node_requests::{NodeRequest, NodeRequests};
use orbit_proto::{ask, seal, websocket_apps as wire};

use crate::{
    AppState,
    db::{self, websockets as apps},
    locks::{Claim, Key, ResourceKind},
};

const PAGE_SIZE: usize = 128;
// Only Hub can open this copy. The relay can serve the current KV value even to a newly
// assigned role holder that did not have a node-sealed copy when the app was published.
const SNAPSHOT_APP: &str = "Orbit-Registry-App";

use orbit_hub_core::db::websockets::authorized;

pub async fn lock(state: &AppState) -> Claim {
    state
        .locks
        .claim(
            [Key::new(ResourceKind::WebsocketRegistry, "websocket")],
            None,
        )
        .await
        .expect("a registry lock without a timeout cannot expire")
}

pub use orbit_hub_core::operations::attach::lock_websocket_app as lock_app;

type Result<T> = anyhow::Result<T>;

fn database_error(err: laravel::Error) -> anyhow::Error {
    anyhow::anyhow!("{err}")
}

async fn bucket(state: &AppState) -> Result<jetstream::kv::Store> {
    let js = jetstream::new(state.nats.clone());
    let name = wire::bucket(&state.subject_prefix);
    Ok(js.get_key_value(&name).await?)
}

/// The seal key of each node that serves websocket apps, by who the node is on NATS. One that is nobody there right now gets
/// all of them when it asks.
async fn recipients() -> db::Result<BTreeMap<String, String>> {
    let rows = db::sql(
        "SELECT n.name, n.seal_key FROM nodes n JOIN node_roles r ON r.node = n.id
             WHERE r.role = 'websocket' AND r.status <> 'removing' AND n.seal_key IS NOT NULL",
    )?
    .select()
    .await?;
    let mut recipients = BTreeMap::new();
    for row in rows {
        if let Some(token) = db::node_wire::token(&row.try_get::<String>(0)?).await? {
            recipients.insert(token, row.try_get(1)?);
        }
    }
    Ok(recipients)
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
    let mut headers = headers(version);
    headers.insert(
        SNAPSHOT_APP,
        laravel::crypt::encrypt(app).map_err(database_error)?,
    );
    jetstream::new(state.nats.clone())
        .publish_with_headers(
            wire::subject(&state.subject_prefix, &app.app_id),
            headers,
            serde_json::to_vec(&sealed)?.into(),
        )
        .await?
        .await?;
    Ok(())
}

pub async fn upsert(state: &AppState, app: &wire::App, version: &apps::Version) -> Result<()> {
    #[cfg(any(test, feature = "test-fixtures"))]
    if state.bus.agent().is_some() {
        return Ok(());
    }
    put(
        state,
        app,
        version,
        &recipients().await.map_err(database_error)?,
    )
    .await?;
    announce(state).await;
    Ok(())
}

pub async fn delete(state: &AppState, app_id: &str, version: &apps::Version) -> Result<()> {
    #[cfg(any(test, feature = "test-fixtures"))]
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
    announce(state).await;
    Ok(())
}

/// Tells the nodes that serve websocket apps over the message bus that the apps changed.
async fn announce(state: &AppState) {
    let told = async {
        let nodes = db::sql(
            "SELECT n.id FROM nodes n JOIN node_roles r ON r.node = n.id
             WHERE r.role = 'websocket' AND r.status <> 'removing'",
        )?
        .select()
        .await?;
        for node in nodes {
            let node = orbit_hub_core::node_id::NodeId::read(&node, 0)?;
            state.bus_link.notify(node, Notice::WebsocketApps);
        }
        db::Result::Ok(())
    };
    if let Err(error) = told.await {
        tracing::warn!(%error, "cannot read whom to tell of the websocket apps");
    }
}

/// Repairs the projection from the Hub's durable registry, then asks connected agents to resnapshot.
pub async fn sync(state: &AppState) -> Result<()> {
    #[cfg(any(test, feature = "test-fixtures"))]
    if state.bus.agent().is_some() {
        return Ok(());
    }
    let _held = lock(state).await;
    let store = bucket(state).await?;
    let version = apps::version().await.map_err(database_error)?;
    let mut live = apps::list(None, apps::APP_LIMIT as usize)
        .await
        .map_err(database_error)?;
    live.retain(|app| !app.reserved);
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
    announce(state).await;
    store.put(wire::REFRESH, Default::default()).await?;
    Ok(())
}

pub async fn start(state: &AppState) -> Result<NodeRequests> {
    let js = jetstream::new(state.nats.clone());
    let name = wire::bucket(&state.subject_prefix);
    if js.get_key_value(&name).await.is_err() {
        js.create_key_value(jetstream::kv::Config {
            bucket: name,
            ..Default::default()
        })
        .await?;
    }
    let requests = NodeRequests::subscribe(
        &state.nats,
        wire::snapshot_subject(&state.subject_prefix, "*"),
    )
    .await?;
    state.nats.flush().await?;
    Ok(requests)
}

pub async fn serve(state: AppState, mut requests: NodeRequests) {
    requests.serve(16, |request| answer(&state, request)).await;
}

/// Relay the latest-per-key KV snapshot using Hub authority. Node JWTs can subscribe to
/// live KV subjects, but cannot create or read a JetStream consumer.
async fn snapshot_page(state: &AppState, after: Option<&str>) -> Result<wire::Page> {
    let store = bucket(state).await?;
    let stream = &store.stream;
    let mut keys: Vec<String> = store.keys().await?.try_collect().await?;
    keys.retain(|key| key != wire::REFRESH && after.is_none_or(|after| key.as_str() > after));
    keys.sort_unstable();
    let next = keys.get(PAGE_SIZE).map(|_| keys[PAGE_SIZE - 1].clone());
    let apps = futures::stream::iter(keys.into_iter().take(PAGE_SIZE))
        .map(|key| async move {
            let message = stream
                .get_last_raw_message_by_subject(&wire::subject(&state.subject_prefix, &key))
                .await?;
            let encrypted = message
                .headers
                .get(SNAPSHOT_APP)
                .ok_or_else(|| anyhow::anyhow!("websocket KV snapshot is missing an app"))?;
            let app: wire::App =
                laravel::crypt::decrypt(encrypted.as_str()).map_err(database_error)?;
            anyhow::ensure!(app.app_id == key, "websocket KV entry names another app");
            Ok(app)
        })
        .buffered(16)
        .try_collect()
        .await?;
    let v = apps::version().await.map_err(database_error)?;
    Ok(wire::Page {
        epoch: v.epoch,
        revision: v.revision,
        apps,
        next,
    })
}

async fn answer(state: &AppState, msg: NodeRequest) -> Result<()> {
    match sealed_page(state, &msg.node, &msg.payload).await? {
        Some(page) => msg.reply.bytes(page.into()).await,
        None => Ok(()),
    }
}

/// Answers the nodes over the message bus from now on.
pub fn answer_nodes(state: &AppState) {
    let app = state.clone();
    state
        .asks
        .on_bytes(ask::WEBSOCKET_APPS, move |node, payload| {
            let state = app.clone();
            async move {
                let page = sealed_page(&state, &node, &payload).await?;
                let page = page.ok_or_else(|| {
                    let why = "the node does not serve websocket apps";
                    asks::Refusal::new(asks::DENIED, why)
                })?;
                Ok::<_, Failure>(page.into())
            }
        });
}

/// The page that `node` asks for with `payload`, sealed to it. None for a node that may not have it.
async fn sealed_page(state: &AppState, node: &str, payload: &[u8]) -> Result<Option<String>> {
    if !authorized(node).await.map_err(database_error)? {
        return Ok(None);
    }
    let Some(Some(public)) = db::node_seal_key(node).await.map_err(database_error)? else {
        return Ok(None);
    };
    let request: wire::PageRequest = asks::read(payload)?;
    // A KV event can reach an agent before its row is committed. A snapshot of that
    // revision must include the final row, or the agent could discard the event as seen.
    let page = {
        let _held = lock(state).await;
        snapshot_page(state, request.after.as_deref()).await?
    };
    let plaintext = zeroize::Zeroizing::new(serde_json::to_vec(&page)?);
    Ok(Some(seal::seal(&public, &plaintext)?))
}

#[cfg(test)]
mod tests {
    use super::*;
    use laravel::Application;

    #[laravel::test(app = crate::app::testing)]
    #[ignore = "requires ORBIT_TEST_NATS_SERVER"]
    async fn live_nats_websocket_snapshot_uses_the_latest_live_kv_entry(app: Application) {
        let nats = crate::bus::test_nats::Nats::start().await;
        let mut state = (*app.resolve::<AppState>().await).clone();
        state.nats = nats.connect().await;
        let requests = start(&state).await.unwrap();
        let relay = laravel::task::spawn(serve(state.clone(), requests));
        let version = apps::version().await.unwrap();
        let mut app = wire::App {
            app_id: "chat".into(),
            key: "key".into(),
            secret: "first".into(),
            credential_generation: 1,
        };
        upsert(&state, &app, &version).await.unwrap();
        app.secret = "second".into();
        app.credential_generation = 2;
        upsert(&state, &app, &version).await.unwrap();
        // The destination is assigned after the last KV publication. Its first
        // snapshot needs no app change and is sealed exclusively to the destination.
        let now = chrono::Utc::now();
        db::insert_node("destination", "10.0.0.12", &[], now)
            .await
            .unwrap();
        db::set_role("destination", "websocket", "pending", now)
            .await
            .unwrap();
        let seal = seal::SealKey::generate();
        db::record_seal_key("destination", &seal.public())
            .await
            .unwrap();
        let destination = orbit_hub_core::testing::wire("destination").await;
        let inbox = format!("_INBOX.{destination}.relocation");
        let mut replies = state.nats.subscribe(inbox.clone()).await.unwrap();
        state
            .nats
            .publish_with_reply(
                wire::snapshot_subject(&state.subject_prefix, &destination),
                inbox,
                serde_json::to_vec(&wire::PageRequest::default())
                    .unwrap()
                    .into(),
            )
            .await
            .unwrap();
        let response = tokio::time::timeout(std::time::Duration::from_secs(2), replies.next())
            .await
            .unwrap()
            .unwrap();
        let encrypted = std::str::from_utf8(&response.payload).unwrap();
        assert!(seal::SealKey::generate().open_sealed(encrypted).is_err());
        let body = seal.open_sealed(encrypted).unwrap();
        let page: wire::Page = serde_json::from_slice(&body).unwrap();
        assert_eq!(page.apps.len(), 1);
        assert!(page.apps[0] == app);

        // Over the message bus: the same page for the same node, and nothing for one without the role.
        answer_nodes(&state);
        db::insert_node("plain", "10.0.0.13", &[], now)
            .await
            .unwrap();
        for node in ["destination", "plain"] {
            db::set_nats_key(node, node).await.unwrap();
        }
        // A new key ends the seal key of the one before.
        db::record_seal_key("destination", &seal.public())
            .await
            .unwrap();
        let ask = async |node: &str, payload: &'static str| {
            let answer = state.asks.test_ask(ask::WEBSOCKET_APPS, node, payload);
            answer.await.map_err(|refusal| refusal.code)
        };
        let sealed = ask("destination", "{}").await.unwrap();
        let body = seal
            .open_sealed(std::str::from_utf8(&sealed).unwrap())
            .unwrap();
        let over_bus: wire::Page = serde_json::from_slice(&body).unwrap();
        assert!(over_bus.apps == page.apps && over_bus.revision == page.revision);
        assert_eq!(ask("plain", "{}").await, Err(asks::DENIED.into()));
        let malformed = ask("destination", "synthetic-secret").await;
        assert_eq!(malformed, Err(asks::INVALID.into()));
        delete(&state, &app.app_id, &version).await.unwrap();
        assert!(snapshot_page(&state, None).await.unwrap().apps.is_empty());
        relay.abort();
    }
}
