//! Optional Hub ownership of the `UpCloud` Public & Utility Firewall.

mod api;
mod policy;
mod provider;
mod store;
mod sync;

use std::time::Duration;

use futures::future::BoxFuture;
use laravel::db::Migrations;
use orbit_extension::{
    Api, EncryptedColumn, EncryptedTable, Extension, HostResult, Refusal, Registry, ScheduledWork,
};

const SLUG: &str = "upcloud";
laravel::db::migrations!(fn migrations = "database/migrations");

struct UpCloud;

impl Extension for UpCloud {
    fn slug(&self) -> &'static str {
        SLUG
    }

    fn description(&self) -> &'static str {
        "Manage UpCloud public firewalls for explicitly selected Nodes."
    }

    fn routes(&self, route: &mut Api<'_>) {
        const NODE: &str = "/upcloud/firewalls/{node}";
        route.get("upcloud:settings", "/upcloud", api::settings);
        route.put("upcloud:configure", "/upcloud", api::configure);
        route.get("upcloud:firewall:show", NODE, api::show);
        route.post(
            "upcloud:firewall:preview",
            "/upcloud/firewalls/{node}/preview",
            api::preview,
        );
        route.put("upcloud:firewall:select", NODE, api::select);
        route.delete("upcloud:firewall:deselect", NODE, api::deselect);
    }

    fn migrations(&self) -> Migrations {
        migrations()
    }

    fn encrypted_tables(&self) -> &'static [EncryptedTable] {
        const {
            &[
                EncryptedTable::new("upcloud_settings", &[EncryptedColumn::Text("token")]),
                EncryptedTable::new("upcloud_changes", &[EncryptedColumn::Json("snapshot")]),
            ]
        }
    }

    fn disable(&self) -> BoxFuture<'_, HostResult<()>> {
        Box::pin(store::pause())
    }

    fn scheduled_work(&self) -> &'static [ScheduledWork] {
        static WORK: [ScheduledWork; 1] = [ScheduledWork {
            period: Duration::from_secs(180),
            tick: || Box::pin(sync::check(None)),
            while_disabled: false,
        }];
        &WORK
    }

    fn reconcile_runtime(&self) -> BoxFuture<'_, HostResult<()>> {
        Box::pin(sync::enqueue(None))
    }

    fn node_converged<'a>(&'a self, node: &'a str) -> BoxFuture<'a, HostResult<()>> {
        Box::pin(sync::enqueue(Some(node.to_owned())))
    }

    fn prepare_vpn_endpoint<'a>(
        &'a self,
        endpoint: Option<&'a str>,
        listen_port: u16,
    ) -> BoxFuture<'a, HostResult<()>> {
        Box::pin(sync::prepare_vpn(endpoint, listen_port))
    }

    fn firewall_changed<'a>(&'a self, node: &'a str) -> BoxFuture<'a, HostResult<()>> {
        Box::pin(sync::check(Some(node)))
    }

    fn ufw_retirement_ready<'a>(
        &'a self,
        node: &'a str,
        allows: &'a [i64],
    ) -> BoxFuture<'a, HostResult<()>> {
        Box::pin(sync::ufw_retirement_ready(node, allows))
    }

    fn ufw_retired<'a>(&'a self, node: &'a str) -> BoxFuture<'a, HostResult<()>> {
        Box::pin(store::enforce(node))
    }
}

/// Registers `UpCloud` with the Hub.
pub fn register(registry: &mut Registry) {
    registry.register(UpCloud);
}

fn storage(_: laravel::Error) -> Refusal {
    Refusal::new(
        500,
        "upcloud.storage",
        "Could not read or save UpCloud state.",
    )
}

fn invalid() -> Refusal {
    Refusal::new(
        422,
        "validation.failed",
        "Check the UpCloud request fields and types.",
    )
}

fn stale() -> Refusal {
    Refusal::conflict(
        "upcloud.stale",
        "The preview expired or the policy changed. Preview again.",
    )
}

fn paused() -> Refusal {
    Refusal::conflict(
        "upcloud.paused",
        "UpCloud firewall management is off or this selection ended.",
    )
}
