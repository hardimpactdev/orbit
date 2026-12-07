//! The `ai-router` extension: CLIProxyAPI's account quota and model lists, collected into shared Valkey.
//!
//! Two halves live here:
//!
//! - **The collector** ([`collector_main`], the `orbit-ai-router-collector` program). Every minute it converges
//!   CLIProxyAPI's model aliases, reads CLIProxyAPI's auth files and each due account's quota, and writes the snapshot to
//!   Valkey under [`keys::SNAPSHOT`]. It serves that snapshot on `127.0.0.1:8787` for the collector Route. It is Orbit's
//!   collector, unchanged.
//! - **The Gateway side** ([`register`]). `ai-router:setup` checks the Valkey connection and the target node, then
//!   creates the collector's firewall rule, Process and Route (`collector.ai-router.<suffix>`) through the core
//!   families; `ai-router:destroy` removes them. [`setup`] holds the stored setup and [`reader`] reads the snapshot: the
//!   Gateway reads only that snapshot, never CLIProxyAPI.
//!
//! Turning the switch on deploys nothing and turning it off removes nothing: setup and destroy own the collector.

mod aliases;
mod api;
mod collector;
mod grpc;
mod quota;
pub mod reader;
mod service;
pub mod setup;
mod snapshot;
mod store;
mod valkey;

use laravel::db::Migrations;
use laravel::routing::Router;
use orbit_extension::{Extension, Registry, Tool};

/// The switch slug.
pub const SLUG: &str = "ai-router";

/// The Valkey keys the collector writes. They are Orbit's: a collector of either Gateway writes the same snapshot.
pub mod keys {
    pub use crate::collector::{
        ACCOUNT_PREFIX, BACKOFF_PREFIX, LOCK_KEY as LOCK, MODEL_FILE_IDS_KEY as MODEL_FILE_IDS,
        MODEL_FILES_KEY as MODEL_FILES, RAW_KEY as RAW, SNAPSHOT_KEY as SNAPSHOT,
    };
}

/// The snapshot views the collector serves, for the Gateway's reads: provider pools from accounts, the CodexBar
/// plugin's camelCase view, and the quota-stats view.
pub mod views {
    pub use crate::snapshot::{codexbar, fresh, pools, quota_stats};
}

/// Runs the collector program with its arguments (none). Its exit code: 0 after a clean end, 1 after a failure.
pub fn collector_main(arguments: &[String]) -> i32 {
    service::run(arguments)
}

#[derive(Debug)]
struct AiRouter {
    timing: setup::Timing,
}

impl Extension for AiRouter {
    fn slug(&self) -> &'static str {
        SLUG
    }

    fn description(&self) -> &'static str {
        "Collect CLIProxyAPI quota and model lists into shared Valkey and publish the collector."
    }

    fn routes(&self, route: &mut Router) {
        api::routes(route, self.timing);
    }

    fn tools(&self) -> Vec<Tool> {
        api::tools(self.timing)
    }

    fn migrations(&self) -> Migrations {
        migrations()
    }
}

/// The extension's own tables.
fn migrations() -> Migrations {
    laravel::db::migrations!("database/migrations")
}

/// Adds AI Router to the Gateway's registry.
pub fn register(registry: &mut Registry) {
    registry.register(AiRouter {
        timing: setup::Timing::DEFAULT,
    });
}

#[cfg(test)]
mod testing;
