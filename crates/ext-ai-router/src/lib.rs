//! AI Router setup and its Hub-owned snapshot storage.

mod aliases;
mod api;
mod catalog;
mod collector;
mod command;
mod compatibility;
mod credentials;
mod discovery;
mod forwarding;
mod grpc;
mod lifecycle;
mod quota;
mod runtime;
mod snapshot;
mod task_guard;
pub use catalog::{resolve_model_family, task_model_family};
pub use credentials::InstanceCredentials;
#[cfg(feature = "test-fixtures")]
pub use orbit_hub_core::testing::SnapshotFixture;
pub use task_guard::TaskPolicy;

use futures::future::BoxFuture;
use laravel::{container::Registrar, db::Migrations};
use orbit_extension::{
    Api, ApprovedModel, ApprovedModels, EncryptedColumn, EncryptedTable, Extension, Host,
    HostResult, NewModel, Registry,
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
        "AI Router collects CLIProxyAPI provider and model data on the Hub."
    }

    fn offline_command(&self) -> Option<orbit_extension::OfflineCommand> {
        Some(orbit_extension::OfflineCommand {
            name: "ai-router-models",
            run: |_, args| Box::pin(command::run(args)),
        })
    }

    fn routes(&self, route: &mut Api<'_>) {
        route.get("ai-router:status", "/ai-router", api::status);
        route.post("ai-router:setup", "/ai-router", lifecycle::setup);
        route.delete("ai-router:destroy", "/ai-router", lifecycle::destroy);
        route.get(
            "ai-router:provider:list",
            "/ai-router/providers",
            api::providers,
        );
        route.get(
            "ai-router:provider:show",
            "/ai-router/providers/{provider}",
            api::provider,
        );
        route.get("ai-router:model:list", "/ai-router/models", api::models);
        route.patch("ai-router:model:pin", "/ai-router/models", api::pin);
        route.http_only("ai-router:model:pin");
        route.post(
            "ai-router:model:release",
            "/ai-router/models/release",
            api::release,
        );
        route.http_only("ai-router:model:release");
        route.post(
            "ai-router:task-guard",
            "/ai-router/task-guard",
            task_guard::route,
        );
        route.post(
            "ai-router:account:enable",
            "/ai-router/accounts/{account}/enable",
            api::enable,
        );
        route.post(
            "ai-router:account:disable",
            "/ai-router/accounts/{account}/disable",
            api::disable,
        );
        route.get(
            "ai-router:collector:snapshot",
            "/usage",
            compatibility::usage,
        );
        route.http_only("ai-router:collector:snapshot");
    }

    fn node_routes(&self, router: &mut laravel::routing::Router) {
        forwarding::routes(router);
    }

    fn teardown_instance(&self, instance_id: i64) -> BoxFuture<'_, HostResult<()>> {
        Box::pin(task_guard::teardown(instance_id))
    }

    fn services(&self, services: &mut Registrar) {
        services.instance(runtime::Collector::default());
        services.instance(forwarding::Relay::default());
        services.instance(forwarding::GuardResponder::default());
        #[cfg(feature = "test-fixtures")]
        services.instance(orbit_hub_core::testing::CredentialFixture {
            answer: |host, node, payload| {
                Box::pin(forwarding::credential_decision(
                    host,
                    node,
                    payload,
                    forwarding::CredentialScope::All,
                ))
            },
            reissue: |host, id| Box::pin(InstanceCredentials::reissue(host, id)),
        });
    }

    fn unreleased_models<'a>(
        &'a self,
        models: &'a ApprovedModels,
    ) -> BoxFuture<'a, HostResult<Option<Vec<ApprovedModel>>>> {
        Box::pin(api::unreleased(models))
    }

    fn new_models(&self) -> BoxFuture<'_, HostResult<Option<Vec<NewModel>>>> {
        Box::pin(discovery::new_models())
    }

    fn ai_router_url(&self) -> BoxFuture<'_, HostResult<Option<String>>> {
        Box::pin(api::router_url())
    }

    fn release_model<'a>(&'a self, model: &'a ApprovedModel) -> BoxFuture<'a, HostResult<bool>> {
        Box::pin(api::release_approved(model))
    }

    fn reconcile_runtime(&self) -> BoxFuture<'_, HostResult<()>> {
        Box::pin(async {
            let host = laravel::resolve::<dyn Host>()
                .await
                .map_err(lifecycle::database_error)?;
            let collector = laravel::resolve::<runtime::Collector>()
                .await
                .map_err(lifecycle::database_error)?;
            let responder = laravel::resolve::<forwarding::GuardResponder>()
                .await
                .map_err(lifecycle::database_error)?;
            let forwarding = responder.reconcile(host.clone()).await;
            forwarding.and(collector.reconcile(&*host).await)
        })
    }

    fn migrations(&self) -> Migrations {
        ai_router_migrations()
    }

    fn encrypted_tables(&self) -> &'static [EncryptedTable] {
        const {
            &[
                EncryptedTable::new(
                    "ai_router_setups",
                    &[
                        EncryptedColumn::Text("management_key"),
                        EncryptedColumn::Text("client_key"),
                    ],
                ),
                EncryptedTable::new(
                    "ai_router_instance_credentials",
                    &[EncryptedColumn::Text("credential")],
                ),
            ]
        }
    }
}

/// Adds AI Router to the Hub's extension registry.
pub fn register(registry: &mut Registry) {
    registry.register(AiRouter);
}
