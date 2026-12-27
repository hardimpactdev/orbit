//! AI Router setup and its Hub-owned snapshot storage.

mod aliases;
mod api;
mod catalog;
mod collector;
mod command;
mod compatibility;
mod credentials;
mod discovery;
mod grpc;
mod lifecycle;
mod node_access;
mod quota;
mod router_keys;
mod runtime;
mod snapshot;
pub mod store;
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
    Api, ApprovedModel, ApprovedModels, EncryptedColumn, EncryptedTable, Extension, Host,
    HostResult, NewModel, Registry, ScheduledWork,
};

const SLUG: &str = "ai-router";

laravel::db::migrations!(fn ai_router_migrations = "database/migrations");

/// Puts back what an earlier release reads to decide which Instances need a model guard: the restricted task Instances.
/// Their guards themselves were never deleted from the broker. The nodes' own router keys stay valid at the router until
/// its operator removes them, since the earlier release knows no node keys.
const GUARDED_INSTANCES: [&str; 5] = [
    "ALTER TABLE ai_router_instance_credentials
     ADD COLUMN guarded INTEGER NOT NULL DEFAULT 0 CHECK (guarded IN (0, 1))",
    "UPDATE ai_router_instance_credentials SET guarded = 1
     WHERE instance_id IN (SELECT instance_id FROM instance_restricted_guests)",
    "CREATE TABLE ai_router_guarded_instances (instance_id INTEGER PRIMARY KEY)",
    "INSERT INTO ai_router_guarded_instances (instance_id) SELECT instance_id FROM instance_restricted_guests",
    "DROP TABLE ai_router_node_keys",
];

async fn host() -> HostResult<Inject<dyn Host>> {
    laravel::resolve::<dyn Host>()
        .await
        .map_err(lifecycle::database_error)
}

/// Brings the router's node keys up to date in the background: the router can take seconds to answer, or be away, and
/// nothing waits for it.
async fn reconcile_keys(host: Inject<dyn Host>) -> HostResult<()> {
    if node_access::configured(&*host).await? {
        laravel::task::spawn(async move {
            if let Err(error) = node_access::reconcile_routers(&*host).await {
                tracing::warn!(code = error.code, "AI Router node keys not up to date");
            }
        });
    }
    Ok(())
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

    fn teardown_instance(&self, instance_id: i64) -> BoxFuture<'_, HostResult<()>> {
        Box::pin(async move {
            let host = host().await?;
            InstanceCredentials::revoke(&*host, instance_id).await
        })
    }

    fn node_removed<'a>(&'a self, _node: &'a str) -> BoxFuture<'a, HostResult<()>> {
        // Deleting the node's record already took its key from it. The router deletes the key next.
        Box::pin(async { reconcile_keys(host().await?).await })
    }

    fn node_converged<'a>(&'a self, _node: &'a str) -> BoxFuture<'a, HostResult<()>> {
        // A node that got or lost `app-dev` starts or stops running Instances.
        Box::pin(async { node_access::announce(&*host().await?).await })
    }

    fn scheduled_work(&self) -> &'static [ScheduledWork] {
        // A key the router could not take or delete when it changed, or that someone changed there.
        const {
            &[ScheduledWork {
                period: Duration::from_mins(5),
                tick: || Box::pin(async { node_access::reconcile_routers(&*host().await?).await }),
                // A node can leave while the switch is off and the router is away. Its key still has to end.
                while_disabled: true,
            }]
        }
    }

    fn services(&self, services: &mut Registrar) {
        services.instance(runtime::Collector::default());
        services.instance(node_access::Responder::default());
        #[cfg(feature = "test-fixtures")]
        services.instance(orbit_hub_core::testing::AiRouterFixture {
            credential: |host, node, payload| {
                Box::pin(node_access::credential_decision(host, node, payload))
            },
            state: |host, node| Box::pin(node_access::current_state(host, node)),
            ensure_key: |host, node| {
                Box::pin(async move { router_keys::ensure(host, node).await.map(drop) })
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
            let responder = laravel::resolve::<node_access::Responder>()
                .await
                .map_err(lifecycle::database_error)?;
            let nodes = async {
                responder.start(&host).await?;
                node_access::announce(&*host).await?;
                reconcile_keys(host.clone()).await
            }
            .await;
            nodes.and(collector.reconcile(&*host).await)
        })
    }

    fn migrations(&self) -> Migrations {
        ai_router_migrations()
    }

    fn undo_migrations(&self) -> &'static [(&'static str, &'static [&'static str])] {
        &[("2026_12_26_160000_node_router_keys", &GUARDED_INSTANCES)]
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
                    &[EncryptedColumn::Text("router_key")],
                ),
            ]
        }
    }
}

/// Adds AI Router to the Hub's extension registry.
pub fn register(registry: &mut Registry) {
    registry.register(AiRouter);
}
