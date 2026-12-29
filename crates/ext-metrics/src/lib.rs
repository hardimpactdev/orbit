//! Orbit’s Prometheus and Grafana stack and exporter discovery.

mod api;
mod exporters;
mod grafana;
mod stack;
mod store;
mod task_insights;
mod workload;

use std::{future::Future, pin::Pin};

use futures::future::BoxFuture;
use laravel::db::Migrations;
use orbit_extension::{
    Api, EncryptedColumn, EncryptedTable, Extension, Host, HostResult, NodeExposure, NodeFacts,
    Refusal, Registry,
};

const SLUG: &str = "metrics";
const DISCOVERY_PATH: &str = "/metrics/discovery";
const TASK_INSIGHTS_PATH: &str = "/metrics/task-insights";
const AUTHORIZE_PATH: &str = "/metrics/grafana/authorize";

laravel::db::migrations!(fn metrics_migrations = "database/migrations");

struct Metrics;

impl Extension for Metrics {
    fn slug(&self) -> &'static str {
        SLUG
    }

    fn description(&self) -> &'static str {
        "Metrics manages Prometheus, Grafana, and exporter discovery."
    }

    fn routes(&self, route: &mut Api<'_>) {
        route.post("metrics:enable", "/metrics", api::enable);
        route.delete("metrics:disable", "/metrics", api::disable);
        route.put(
            "metrics:exporter:enable",
            "/metrics/exporters/{node}",
            exporters::enable,
        );
        route.delete(
            "metrics:exporter:disable",
            "/metrics/exporters/{node}",
            exporters::disable,
        );
        route.get("metrics:status", "/metrics/status", api::status);
        route.peer_get("metrics:discovery", DISCOVERY_PATH, api::discovery);
        route.peer_get(
            "metrics:task-insights",
            TASK_INSIGHTS_PATH,
            api::task_insights,
        );
        route.get(
            "metrics:credentials",
            "/metrics/credentials",
            api::credentials,
        );
        route.http_only("metrics:credentials");
        route.post(
            "metrics:credentials:reset",
            "/metrics/credentials/reset",
            api::reset,
        );
        route.private_route_authorization(
            "metrics:grafana:authorize",
            AUTHORIZE_PATH,
            api::authorize,
        );
    }

    fn node_converged<'a>(
        &'a self,
        node: &'a str,
    ) -> Pin<Box<dyn Future<Output = HostResult<()>> + Send + 'a>> {
        Box::pin(async move {
            let host = laravel::resolve::<dyn Host>().await.map_err(|_| {
                Refusal::new(
                    500,
                    "metrics.host_unavailable",
                    "The Metrics host is unavailable.",
                )
            })?;
            exporters::auto_enroll(&*host, node).await
        })
    }

    fn node_exposures<'a>(
        &'a self,
        _nodes: &'a [NodeFacts],
    ) -> BoxFuture<'a, HostResult<Vec<NodeExposure>>> {
        Box::pin(async {
            let host = laravel::resolve::<dyn Host>().await.map_err(|_| {
                Refusal::new(
                    500,
                    "metrics.host_unavailable",
                    "The Metrics host is unavailable.",
                )
            })?;
            exporters::exposures(&*host, &host.database()?).await
        })
    }

    fn reserved_route_labels(&self) -> &'static [&'static str] {
        &[SLUG]
    }

    fn private_route_authorization(&self, label: &str) -> Option<&'static str> {
        (label == SLUG).then_some(AUTHORIZE_PATH)
    }

    fn migrations(&self) -> Migrations {
        metrics_migrations()
    }

    fn encrypted_tables(&self) -> &'static [EncryptedTable] {
        const {
            &[
                EncryptedTable::new(
                    "metrics_credentials",
                    &[
                        EncryptedColumn::Text("username"),
                        EncryptedColumn::Text("password"),
                    ],
                ),
                EncryptedTable::new(
                    "metrics_pending_password",
                    &[EncryptedColumn::Text("password")],
                ),
            ]
        }
    }
}

/// Adds Metrics to the Hub's extension registry.
pub fn register(registry: &mut Registry) {
    registry.register(Metrics);
}
