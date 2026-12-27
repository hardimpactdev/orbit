//! Answers each websocket node the apps its server admits, and tells those nodes when they changed.
//!
//! The records are the only registry. A node asks for all of it when it connects, when the Hub came back and when it is told
//! that something changed, and it gets nothing unless it holds the `websocket` role then.

use orbit_bus_proto::Refusal;
use orbit_bus_proto::fleet::Notice;
use orbit_hub_core::asks::Failure;
use orbit_proto::{ask, websocket_apps as wire};

use crate::{
    AppState,
    db::{self, websockets as apps},
    locks::{Claim, Key, ResourceKind},
};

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

/// Answers the nodes from now on.
pub fn answer_nodes(state: &AppState) {
    state.asks.on(ask::WEBSOCKET_APPS, async |node: String, _| {
        if !authorized(&node).await? {
            let role = "the node does not hold the websocket role";
            return Err(Refusal::new("websocket.role_missing", role).into());
        }
        Ok::<_, Failure>(registry().await?)
    });
}

/// Every app but Orbit's reserved ones, with the revision of the records they were read at.
async fn registry() -> db::Result<wire::Registry> {
    db::transaction(async |_| {
        let limit = usize::try_from(apps::APP_LIMIT).unwrap_or(usize::MAX);
        let version = apps::version().await?;
        let apps = apps::list(None, limit).await?;
        Ok(wire::Registry {
            revision: version.revision,
            apps: apps
                .iter()
                .filter(|app| !app.reserved)
                .map(apps::App::registry_entry)
                .collect(),
        })
    })
    .await
}

/// Tells the websocket nodes that the apps changed, once the change is committed: a node that asked before would get the
/// apps as they were, and nobody would tell it again.
///
/// # Errors
/// The nodes could not be read.
pub async fn changed(state: &AppState) -> db::Result<()> {
    let state = state.clone();
    laravel::db::after_commit(move || async move {
        let nodes = db::sql(
            "SELECT node FROM node_roles WHERE role = 'websocket' AND status <> 'removing'",
        )?
        .select()
        .await?;
        for node in nodes {
            let node: String = node.try_get(0)?;
            state.bus.notify(&node, Notice::WebsocketApps).await;
        }
        Ok(())
    })
    .await
}

#[cfg(test)]
mod tests {
    use bytes::Bytes;
    use chrono::Utc;
    use laravel::Application;
    use orbit_bus_proto::Principal;

    use super::*;

    /// A node that just got the role needs no change of an app to get them all, and any other node gets none.
    #[laravel::test(app = crate::app::testing)]
    async fn only_a_websocket_node_gets_the_apps(app: Application) {
        let state = crate::api::tests::state(&app).await;
        answer_nodes(&state);
        let entry = wire::App {
            app_id: "chat".into(),
            key: "key".into(),
            secret: "first".into(),
            credential_generation: 1,
        };
        let version = apps::advance().await.unwrap();
        apps::insert("chat", &entry, Utc::now(), &version)
            .await
            .unwrap();
        for node in ["holder", "other"] {
            db::insert_node(node, "10.0.0.12", &[], Utc::now())
                .await
                .unwrap();
        }
        db::set_role("holder", "websocket", "pending", Utc::now())
            .await
            .unwrap();
        let ask = async |node: &str| {
            let from = Principal::Node(node.into());
            let subject = orbit_bus_proto::fleet::to_hub(ask::WEBSOCKET_APPS, node);
            let generation = orbit_bus_proto::directory::Generation::default();
            state
                .asks
                .answer(&subject, &from, generation, Bytes::new())
                .await
        };
        let answer: wire::Registry = serde_json::from_slice(&ask("holder").await.unwrap()).unwrap();
        assert_eq!(answer.revision, version.revision);
        assert!(answer.apps == [entry]);
        assert_eq!(
            ask("other").await.unwrap_err().code,
            "websocket.role_missing"
        );
        db::set_role("holder", "websocket", "removing", Utc::now())
            .await
            .unwrap();
        assert!(ask("holder").await.is_err());
    }
}
