//! `peerLinks.*`: the stored links of this environment (`crate::peers`). Only
//! `peerLinks.list` is served: it lists stored records and never changes them. Station creates
//! no peer link, so `peerLinks.link`, `peerLinks.unlink` and `peerLinks.answerRequest` stay
//! unregistered and answer "not supported" (`crate::table`). Orbit grants the access instead.

use serde_json::{Value, json};

use super::Deps;
use crate::table::{Failure, MethodTable};

pub(super) fn register(table: &mut MethodTable, deps: &Deps) {
    let Some(peers) = deps.peers.clone() else {
        return;
    };
    table.unary("peerLinks.list", move |_, _: Value| {
        let peers = peers.clone();
        async move {
            peers
                .list_links()
                .await
                .map(|links| json!({"links": links}))
                .map_err(|e| Failure::Fail(e.to_contract()))
        }
    });
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use conn_engine::Engine;

    use super::*;
    use crate::{environment::Environment, peers::PeerLinks};

    /// A deps with peer links on a fresh state folder, and nothing else.
    fn deps_with_peers() -> Deps {
        let dir = std::env::temp_dir().join(format!(
            "conn-peer-links-method-{}",
            conn_support::uuid_v4()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let environment = Arc::new(
            Environment::load(&dir, Some("Here".into()), dir.clone(), Default::default()).unwrap(),
        );
        let engine: Arc<dyn Engine> = Arc::new(
            conn_engine::SqliteEngine::open(conn_engine::EngineConfig::new(
                dir.join("engine.sqlite"),
            ))
            .unwrap(),
        );
        Deps {
            peers: Some(PeerLinks::new(environment, engine)),
            ..Deps::default()
        }
    }

    #[test]
    fn retired_peer_link_methods_are_not_served() {
        let mut table = MethodTable::new();
        register(&mut table, &deps_with_peers());
        assert!(
            table.get("peerLinks.list").is_some(),
            "peerLinks.list stays served"
        );
        for retired in [
            "peerLinks.link",
            "peerLinks.unlink",
            "peerLinks.answerRequest",
        ] {
            assert!(table.get(retired).is_none(), "{retired} must not be served");
        }
    }
}
