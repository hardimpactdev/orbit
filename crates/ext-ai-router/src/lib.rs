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
mod node_access;
mod quota;
mod router_keys;
mod runtime;
mod snapshot;
#[cfg(test)]
mod snapshot_tests;
mod store;
mod takeover;
pub use catalog::{resolve_model_family, task_model_family};
pub use credentials::InstanceCredentials;
#[cfg(feature = "test-fixtures")]
pub use orbit_hub_core::testing::SnapshotFixture;

use std::time::Duration;

use futures::future::BoxFuture;
use laravel::{
    container::{Inject, Registrar},
    db::Migrations,
};
use orbit_extension::{
    Api, ApprovedModel, ApprovedModels, CleanupExposure, EncryptedColumn, EncryptedTable,
    Extension, Host, HostResult, NewModel, NodeExposure, NodeFacts, Registry, ScheduledWork,
};

const SLUG: &str = "ai-router";

laravel::db::migrations!(fn ai_router_migrations = "database/migrations");

async fn host() -> HostResult<Inject<dyn Host>> {
    laravel::resolve::<dyn Host>()
        .await
        .map_err(lifecycle::database_error)
}

async fn node_access() -> HostResult<Inject<node_access::NodeAccess>> {
    laravel::resolve::<node_access::NodeAccess>()
        .await
        .map_err(lifecycle::database_error)
}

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

    fn instance_removal_changed(&self, instance_id: i64) -> BoxFuture<'_, HostResult<()>> {
        Box::pin(async move { node_access::removal_changed(&*host().await?, instance_id).await })
    }

    fn teardown_instance(&self, instance_id: i64) -> BoxFuture<'_, HostResult<()>> {
        Box::pin(credentials::teardown(instance_id))
    }

    fn node_removed<'a>(&'a self, _node: &'a str) -> BoxFuture<'a, HostResult<()>> {
        // Deleting the node's record already took its key from it. The router deletes the key next.
        Box::pin(async {
            node_access::refresh_keys(node_access().await?, host().await?);
            Ok(())
        })
    }

    fn node_converged<'a>(&'a self, node: &'a str) -> BoxFuture<'a, HostResult<()>> {
        Box::pin(async move {
            node_access::converged(&*node_access().await?, &*host().await?, node).await
        })
    }

    fn node_exposures<'a>(
        &'a self,
        nodes: &'a [NodeFacts],
    ) -> BoxFuture<'a, HostResult<Vec<NodeExposure>>> {
        Box::pin(async { node_access::exposures(&*host().await?, nodes).await })
    }

    fn cleanup_exposures(&self) -> BoxFuture<'_, HostResult<Vec<CleanupExposure>>> {
        Box::pin(async { router_keys::cleanup_exposures(&*host().await?).await })
    }

    fn scheduled_work(&self) -> &'static [ScheduledWork] {
        // A key the router could not take or delete when it changed, or that someone changed there.
        static WORK: [ScheduledWork; 1] = [ScheduledWork {
            period: Duration::from_mins(5),
            tick: || {
                Box::pin(async {
                    node_access::reconcile_keys(&*node_access().await?, &*host().await?).await
                })
            },
            // A node can leave while the switch is off and the router is away. Its key still has to end.
            while_disabled: true,
        }];
        &WORK
    }

    fn services(&self, services: &mut Registrar) {
        services.instance(runtime::Collector::default());
        services.instance(node_access::NodeAccess::default());
        services.instance(forwarding::ForwardingResponder::default());
        services.instance_as::<dyn orbit_extension::insights::AiLimitsSource>(std::sync::Arc::new(
            compatibility::Limits,
        ));
        #[cfg(feature = "test-fixtures")]
        services.instance(orbit_hub_core::testing::NodeAccessFixture {
            state: |host, node| Box::pin(node_access::current_state(host, node)),
            ensure_key: |host, node| {
                Box::pin(async move { router_keys::ensure(host, node).await.map(drop) })
            },
        });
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
            let host = host().await?;
            let collector = laravel::resolve::<runtime::Collector>()
                .await
                .map_err(lifecycle::database_error)?;
            if takeover::start(&host, &collector).await.is_err() {
                tracing::warn!("the takeover of the AI Router snapshot could not start");
            }
            let responder = laravel::resolve::<forwarding::ForwardingResponder>()
                .await
                .map_err(lifecycle::database_error)?;
            let forwarding = responder.reconcile(host.clone()).await;
            let nodes = node_access::reconcile(&node_access().await?, &host).await;
            forwarding.and(nodes).and(collector.reconcile(&*host).await)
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
                EncryptedTable::new(
                    "ai_router_node_keys",
                    &[
                        EncryptedColumn::Text("router_key"),
                        EncryptedColumn::Text("management_key"),
                    ],
                ),
            ]
        }
    }
}

/// Adds AI Router to the Hub's extension registry.
pub fn register(registry: &mut Registry) {
    registry.register(AiRouter);
}
