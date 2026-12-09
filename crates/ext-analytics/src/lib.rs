//! Fleet Plausible credentials and Docker stack.

mod api;
mod image;
mod stack;
mod store;
mod workload;

use laravel::db::Migrations;
use orbit_extension::{Api, EncryptedColumn, EncryptedTable, Extension, Registry};

const SLUG: &str = "analytics";
const CREDENTIALS_PATH: &str = "/analytics/credentials";

laravel::db::migrations!(fn analytics_migrations = "database/migrations");

struct Analytics;

impl Extension for Analytics {
    fn slug(&self) -> &'static str {
        SLUG
    }

    fn description(&self) -> &'static str {
        "Analytics manages the fleet's Plausible Community Edition stack and its Stats API key."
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
    }

    fn reserved_route_labels(&self) -> &'static [&'static str] {
        &[SLUG]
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

/// Adds Analytics to the Gateway's extension registry.
pub fn register(registry: &mut Registry) {
    registry.register(Analytics);
}
