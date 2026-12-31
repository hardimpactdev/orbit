//! Fleet Plausible stack, API credentials, and production Instance tracking and stats.

mod api;
mod image;
mod plausible;
mod stack;
mod stats;
mod store;
mod tracking;
mod visitors;
mod workload;

use futures::future::BoxFuture;
use laravel::{container::Registrar, db::Migrations};
use orbit_extension::{Api, EncryptedColumn, EncryptedTable, Extension, HostResult, Registry};

const SLUG: &str = "analytics";
const STACK_LOCK: &str = "stack";
const TRACKING_PATH: &str = "/instances/{instance}/analytics";
const CREDENTIALS_PATH: &str = "/analytics/credentials";

laravel::db::migrations!(fn analytics_migrations = "database/migrations");

struct Analytics;

impl Extension for Analytics {
    fn slug(&self) -> &'static str {
        SLUG
    }

    fn description(&self) -> &'static str {
        "Analytics manages the fleet's Plausible stack, API key, and production Instance tracking."
    }

    fn routes(&self, route: &mut Api<'_>) {
        route.get("analytics:credentials", CREDENTIALS_PATH, api::credentials);
        route.put(
            "analytics:credentials:set",
            CREDENTIALS_PATH,
            api::set_credentials,
        );
        route.delete(
            "analytics:credentials:unset",
            CREDENTIALS_PATH,
            api::unset_credentials,
        );
        route.post("analytics:enable", "/analytics", api::enable);
        route.delete("analytics:disable", "/analytics", api::disable);
        route.post("analytics:update", "/analytics/update", api::update);
        route.get("instance:analytics:show", TRACKING_PATH, tracking::show);
        route.get(
            "instance:analytics:stats",
            "/instances/{instance}/analytics/stats",
            stats::show,
        );
        route.post("instance:analytics:enable", TRACKING_PATH, tracking::enable);
        route.delete(
            "instance:analytics:disable",
            TRACKING_PATH,
            tracking::disable,
        );
    }

    fn teardown_instance(&self, instance_id: i64) -> BoxFuture<'_, HostResult<()>> {
        Box::pin(tracking::teardown(instance_id))
    }

    fn reserved_route_labels(&self) -> &'static [&'static str] {
        &[SLUG]
    }

    fn services(&self, services: &mut Registrar) {
        services.instance_as::<dyn orbit_extension::insights::VisitorsSource>(std::sync::Arc::new(
            visitors::Source,
        ));
    }

    fn migrations(&self) -> Migrations {
        analytics_migrations()
    }

    fn encrypted_tables(&self) -> &'static [EncryptedTable] {
        const {
            &[
                EncryptedTable::new("analytics_credentials", &[EncryptedColumn::Text("api_key")]),
                EncryptedTable::new(
                    "analytics_runtime",
                    &[
                        EncryptedColumn::Text("secret_key_base"),
                        EncryptedColumn::Text("postgres_password"),
                        EncryptedColumn::Text("clickhouse_password"),
                    ],
                ),
            ]
        }
    }
}

/// Adds Analytics to the Hub's extension registry.
pub fn register(registry: &mut Registry) {
    registry.register(Analytics);
}
