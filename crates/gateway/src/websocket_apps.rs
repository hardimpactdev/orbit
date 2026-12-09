//! Publishes app changes to JetStream KV and serves sealed snapshots over Core NATS.

use std::collections::BTreeMap;

use async_nats::{HeaderMap, Message, jetstream};
use futures::{StreamExt as _, TryStreamExt as _};
use orbit_proto::{seal, websocket_apps as wire};

use crate::{
    AppState,
    db::{self, websockets as apps},
    locks::{Claim, Key, ResourceKind},
};

const PAGE_SIZE: usize = 128;
// Only Gateway can open this copy. The relay can serve the current KV value even to a newly
// assigned role holder that did not have a node-sealed copy when the app was published.
const SNAPSHOT_APP: &str = "Orbit-Registry-App";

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

/// Relay the latest-per-key KV snapshot using Gateway authority. Node JWTs can subscribe to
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

async fn answer(state: &AppState, msg: Message) -> Result<()> {
    let Some(node) = wire::request_node(&state.subject_prefix, msg.subject.as_str()) else {
        return Ok(());
    };
    let Some(reply) = msg
        .reply
        .as_ref()
        .filter(|reply| orbit_proto::subject::own_inbox(node, reply))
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
        snapshot_page(state, request.after.as_deref()).await?
    };
    let plaintext = zeroize::Zeroizing::new(serde_json::to_vec(&page)?);
    let payload = seal::seal(&public, &plaintext)?;
    state.nats.publish(reply.clone(), payload.into()).await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use laravel::Application;

    #[laravel::test(app = crate::app::testing)]
    async fn websocket_snapshot_uses_the_latest_live_kv_entry(app: Application) {
        if std::env::var_os("ORBIT_TEST_NATS_SERVER").is_none() {
            return;
        }
        let Some(nats) = crate::bus::test_nats::Nats::start().await else {
            eprintln!("skipped: no nats-server (set NATS_SERVER or put it on the PATH)");
            return;
        };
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
        let inbox = "_INBOX.destination.relocation";
        let mut replies = state.nats.subscribe(inbox).await.unwrap();
        state
            .nats
            .publish_with_reply(
                wire::snapshot_subject(&state.subject_prefix, "destination"),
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
        delete(&state, &app.app_id, &version).await.unwrap();
        assert!(snapshot_page(&state, None).await.unwrap().apps.is_empty());
        relay.abort();
    }
}
