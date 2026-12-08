//! AI Router setup and its Gateway-owned snapshot storage.

mod aliases;
mod collector;
mod grpc;
mod lifecycle;
mod quota;
mod runtime;
mod snapshot;

use futures::future::BoxFuture;
use laravel::{container::Registrar, db::Migrations};
use orbit_extension::{
    Api, EncryptedColumn, EncryptedTable, Extension, Host, HostResult, Registry,
};

const SLUG: &str = "ai-router";

laravel::db::migrations!(fn ai_router_migrations = "database/migrations");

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

    fn services(&self, services: &mut Registrar) {
        services.instance(runtime::Collector::default());
    }

    fn reconcile_runtime(&self) -> BoxFuture<'_, HostResult<()>> {
        Box::pin(async {
            let host = laravel::resolve::<dyn Host>()
                .await
                .map_err(lifecycle::database_error)?;
            let collector = laravel::resolve::<runtime::Collector>()
                .await
                .map_err(lifecycle::database_error)?;
            collector.reconcile(&*host).await
        })
    }

    fn migrations(&self) -> Migrations {
        ai_router_migrations()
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
