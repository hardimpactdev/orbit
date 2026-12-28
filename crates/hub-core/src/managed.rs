//! Serves each node its Hub-managed (adopted) Tools and Processes over Core NATS Request/Reply and the message bus.

use orbit_proto::{ask, managed};

use crate::node_requests::NodeRequests;
use crate::{AppState, db};

/// Subscribes to `<prefix>.agent.*.managed` so agents can query their adopted inventory on connect.
///
/// # Errors
///
/// Returns an error if the NATS subscription or initial flush fails.
pub async fn start(state: &AppState) -> anyhow::Result<NodeRequests> {
    let requests =
        NodeRequests::subscribe(&state.nats, managed::subject(&state.subject_prefix, "*")).await?;
    state.nats.flush().await?;
    Ok(requests)
}

/// Answers managed-inventory requests until the NATS subscription closes.
pub async fn serve(mut requests: NodeRequests) {
    requests
        .serve(1, |request| async move {
            let inventory = inventory(&request.node)
                .await
                .map_err(|error| anyhow::anyhow!("{error}"))?;
            request.reply.json(&inventory).await
        })
        .await;
}

/// Answers managed-inventory requests over the message bus from now on.
pub fn answer_nodes(state: &AppState) {
    state.asks.on(ask::MANAGED, async |node: String, _| {
        Ok::<_, crate::asks::Failure>(inventory(&node).await?)
    });
}

/// Builds the node's adopted/managed Tools and Processes from the Hub database.
///
/// Only owned, non-core, non-removing Tools and node-scoped Processes are returned.
///
/// # Errors
///
/// Returns a database error if reading the node's tools or processes fails.
pub async fn inventory(node: &str) -> db::Result<managed::Inventory> {
    let tools = db::tools::list(node)
        .await?
        .into_iter()
        .filter(|t| t.owned && !t.is_core() && !t.is_removing())
        .map(|t| managed::Tool {
            id: t.id,
            manager: t.manager,
            package: t.package,
            display_name: t.display_name,
            pinned: t.pinned,
            installed_version: t.installed_version,
            status: Some(t.status),
            failed_operation: t.failed_operation,
        })
        .collect();

    let mut processes = Vec::new();
    let mut after = None;
    loop {
        let page = db::processes::list_all(Some(node), after, 200).await?;
        let done = page.len() < 200;
        for p in page {
            after = Some(p.id);
            if p.instance_id.is_none() {
                processes.push(managed::Process {
                    id: p.id,
                    name: p.name,
                    runtime: p.runtime,
                });
            }
        }
        if done {
            break;
        }
    }

    Ok(managed::Inventory { tools, processes })
}

#[cfg(test)]
mod tests {
    use chrono::Utc;

    use super::*;
    use crate::db::tools as tdb;

    #[laravel::test(app = crate::testing::testing)]
    async fn inventory_carries_orbit_app_install_state() {
        let now = Utc::now();
        db::insert_node("mac-apps", "10.44.0.23", &[], now)
            .await
            .unwrap();
        let commit = "1111111111111111111111111111111111111111";
        let mut ids = Vec::new();
        for package in ["orbit-agent", "installed", "failed", "removing", "unowned"] {
            let tool = tdb::ensure_orbit_app_enrolled("mac-apps", package, None, now)
                .await
                .unwrap();
            ids.push(tool.id);
        }
        tdb::mark_orbit_app_installed(ids[1], commit, None, false, now)
            .await
            .unwrap();
        tdb::mark_orbit_app_failed(ids[2], commit, "install", "test.failed", now)
            .await
            .unwrap();
        tdb::set_status(ids[3], "removing", now).await.unwrap();
        tdb::relinquish(ids[4]).await.unwrap();

        let tool =
            |id, package: &str, version: Option<&str>, status: &str, failed: Option<&str>| {
                managed::Tool {
                    id,
                    manager: "orbit".into(),
                    package: package.into(),
                    installed_version: version.map(str::to_owned),
                    status: Some(status.into()),
                    failed_operation: failed.map(str::to_owned),
                    ..Default::default()
                }
            };
        assert_eq!(
            inventory("mac-apps").await.unwrap().tools,
            [
                tool(ids[1], "installed", Some(commit), "installed", None),
                tool(ids[2], "failed", None, "failed", Some("install")),
            ]
        );
    }
}
