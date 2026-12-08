//! AI Router setup and its Gateway-owned snapshot storage.

mod lifecycle;

use laravel::db::Migrations;
use orbit_extension::{Api, EncryptedColumn, EncryptedTable, Extension, Registry};

const SLUG: &str = "ai-router";

#[derive(Debug)]
struct AiRouter;

impl Extension for AiRouter {
    fn slug(&self) -> &'static str {
        SLUG
    }

    fn description(&self) -> &'static str {
        "AI Router collects CLIProxyAPI provider and model data on the Gateway."
    }

    fn routes(&self, route: &mut Api<'_>) {
        route.post("ai-router:setup", "/ai-router", lifecycle::setup);
        route.delete("ai-router:destroy", "/ai-router", lifecycle::destroy);
    }

    fn migrations(&self) -> Migrations {
        laravel::db::migrations!("database/migrations")
    }

    fn encrypted_tables(&self) -> &'static [EncryptedTable] {
        const {
            &[EncryptedTable::new(
                "ai_router_setups",
                &[
                    EncryptedColumn::Text("management_key"),
                    EncryptedColumn::Text("client_key"),
                ],
            )]
        }
    }
}

/// Adds AI Router to the Gateway's extension registry.
pub fn register(registry: &mut Registry) {
    registry.register(AiRouter);
}
