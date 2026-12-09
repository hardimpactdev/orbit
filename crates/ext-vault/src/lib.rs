//! Gateway-side Vaultwarden access through the pinned official Bitwarden CLI.
//!
//! The CLI owns authentication and encryption. Each synchronous run gets a private
//! RAM-backed directory and ends with logout and directory removal. Call the runner
//! on a blocking worker when integrating it with an async service.

mod api;
mod credential_sync;
mod item;
mod process;
mod ram;
mod reconcile;
mod runner;
mod setup;
mod store;

pub use item::{ApiKey, Collection, DatabaseItem, Field, Item};
pub use runner::{BwRunner, Error, Vaultwarden};
pub use setup::BwAdapter;

use std::sync::Arc;

use futures::future::BoxFuture;
use laravel::{container::Registrar, db::Migrations};
use orbit_extension::{
    Api, DatabaseCredentialTarget, EncryptedColumn, EncryptedTable, Extension, HostResult, Registry,
};

const SLUG: &str = "vault";
const LOCK: &str = "collection";

laravel::db::migrations!(fn vault_migrations = "database/migrations");

struct Vault;

impl Extension for Vault {
    fn slug(&self) -> &'static str {
        SLUG
    }

    fn description(&self) -> &'static str {
        "Vault publishes managed SQL database credentials to Vaultwarden."
    }

    fn routes(&self, route: &mut Api<'_>) {
        route.put("vault:setup", "/vault", api::setup);
        route.get("vault:status", "/vault", api::status);
        route.post("vault:sync", "/vault/sync", api::sync);
        route.delete("vault:destroy", "/vault", api::destroy);
    }

    fn services(&self, services: &mut Registrar) {
        services.instance_as::<dyn BwAdapter>(Arc::new(setup::SystemBw));
        services.instance(credential_sync::PendingCredentials::default());
    }

    fn database_credentials_changed<'a>(
        &'a self,
        targets: &'a [DatabaseCredentialTarget],
    ) -> BoxFuture<'a, HostResult<()>> {
        Box::pin(credential_sync::enqueue(targets))
    }

    fn migrations(&self) -> Migrations {
        vault_migrations()
    }

    fn encrypted_tables(&self) -> &'static [EncryptedTable] {
        const {
            &[EncryptedTable::new(
                "vault_setups",
                &[
                    EncryptedColumn::Text("url"),
                    EncryptedColumn::Text("account"),
                    EncryptedColumn::Text("client_id"),
                    EncryptedColumn::Text("client_secret"),
                    EncryptedColumn::Text("master_password"),
                    EncryptedColumn::Text("collection_id"),
                ],
            )]
        }
    }
}

/// Adds Vault to the Gateway's extension registry.
pub fn register(registry: &mut Registry) {
    registry.register(Vault);
}
