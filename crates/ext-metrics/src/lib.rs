//! Orbit's Prometheus and Grafana stack.

mod api;
mod stack;
mod store;
mod workload;

use laravel::db::Migrations;
use orbit_extension::{Api, EncryptedColumn, EncryptedTable, Extension, Registry};

const SLUG: &str = "metrics";
const DISCOVERY_PATH: &str = "/metrics/discovery";

laravel::db::migrations!(fn metrics_migrations = "database/migrations");

struct Metrics;

impl Extension for Metrics {
    fn slug(&self) -> &'static str {
        SLUG
    }

    fn description(&self) -> &'static str {
        "Metrics runs Prometheus and Grafana on a selected node."
    }

    fn routes(&self, route: &mut Api<'_>) {
        route.post("metrics:enable", "/metrics", api::enable);
        route.delete("metrics:disable", "/metrics", api::disable);
        route.peer_get("metrics:discovery", DISCOVERY_PATH, api::discovery);
    }

    fn reserved_route_labels(&self) -> &'static [&'static str] {
        &[SLUG]
    }

    fn migrations(&self) -> Migrations {
        metrics_migrations()
    }

    fn encrypted_tables(&self) -> &'static [EncryptedTable] {
        const {
            &[EncryptedTable::new(
                "metrics_credentials",
                &[
                    EncryptedColumn::Text("username"),
                    EncryptedColumn::Text("password"),
                ],
            )]
        }
    }
}

/// Adds Metrics to the Gateway's extension registry.
pub fn register(registry: &mut Registry) {
    registry.register(Metrics);
}
