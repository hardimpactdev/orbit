//! The Gateway's [`Host`]: what extensions build on. Each create and destroy calls the family's own request function,
//! so an extension's call is checked, refused and run exactly as the API request is. Reads return the records an
//! extension needs, never more.

use chrono::Utc;
use futures::future::BoxFuture;
use orbit_extension::{
    DatabaseConnection, FirewallRuleFacts, Host, HostResult, NodeFacts, OperationFacts,
    ProcessFacts, Refusal, RouteFacts, Secret,
};
use serde_json::Value;

use crate::{
    AppState,
    api::{self, ApiError},
    db::{self, databases as ddb, firewall as fdb, processes as pdb, routes as rdb},
    operations::is_online,
};

/// The core families, for extensions, on the state this Gateway serves with.
pub struct GatewayHost {
    state: AppState,
}

impl GatewayHost {
    pub fn new(state: AppState) -> Self {
        Self { state }
    }
}

fn refusal(err: impl Into<ApiError>) -> Refusal {
    let err: ApiError = err.into();
    err.into()
}

fn facts(op: db::Operation) -> OperationFacts {
    OperationFacts {
        id: op.id.to_string(),
        kind: op.kind,
        node: op.node,
        input: op.input,
        status: op.status.as_str().to_owned(),
        result: op.result,
        error: op.error,
    }
}

impl Host for GatewayHost {
    fn domain_suffix(&self) -> String {
        self.state.domain_suffix.to_string()
    }

    fn node<'a>(&'a self, name: &'a str) -> BoxFuture<'a, HostResult<Option<NodeFacts>>> {
        Box::pin(async move {
            let Some(n) = db::get_node(name).await.map_err(refusal)? else {
                return Ok(None);
            };
            Ok(Some(NodeFacts {
                online: is_online(n.last_seen, Utc::now()),
                private_address: api::private_address(&n).ok().map(|a| a.to_string()),
                roles: n
                    .roles
                    .iter()
                    .filter(|r| r.status == "active")
                    .map(|r| r.role.clone())
                    .collect(),
                platform: n.platform,
                name: n.name,
            }))
        })
    }

    fn database_connection<'a>(
        &'a self,
        slug: &'a str,
    ) -> BoxFuture<'a, HostResult<Option<DatabaseConnection>>> {
        Box::pin(async move {
            let Some(d) = ddb::get_database(slug).await.map_err(refusal)? else {
                return Ok(None);
            };
            let server = ddb::get_server_by_id(d.server_id)
                .await
                .map_err(refusal)?
                .ok_or_else(|| {
                    Refusal::new(
                        500,
                        "internal",
                        format!("database {slug} names a missing server"),
                    )
                })?;
            Ok(Some(DatabaseConnection {
                slug: d.slug,
                driver: d.driver,
                status: d.status,
                node: server.node,
                host: server.address,
                port: u16::try_from(server.port).unwrap_or_default(),
                username: d.username,
                password: Secret::new(d.password.into_inner()),
            }))
        })
    }

    fn process<'a>(
        &'a self,
        node: &'a str,
        name: &'a str,
    ) -> BoxFuture<'a, HostResult<Option<ProcessFacts>>> {
        Box::pin(async move {
            let owner = pdb::Owner::Node(node.to_owned());
            Ok(pdb::find_by_name(&owner, name)
                .await
                .map_err(refusal)?
                .map(|p| ProcessFacts {
                    id: p.id,
                    node: p.node,
                    name: p.name,
                    status: p.status,
                }))
        })
    }

    fn process_create(&self, body: Value) -> BoxFuture<'_, HostResult<OperationFacts>> {
        Box::pin(async move {
            api::processes::create_op(&self.state, body)
                .await
                .map(facts)
                .map_err(refusal)
        })
    }

    fn process_destroy(&self, id: i64) -> BoxFuture<'_, HostResult<OperationFacts>> {
        Box::pin(async move {
            api::processes::destroy_op(&self.state, &id.to_string(), None)
                .await
                .map(facts)
                .map_err(refusal)
        })
    }

    fn route<'a>(&'a self, domain: &'a str) -> BoxFuture<'a, HostResult<Option<RouteFacts>>> {
        Box::pin(async move {
            Ok(rdb::by_domain(domain)
                .await
                .map_err(refusal)?
                .map(|r| RouteFacts {
                    id: r.id,
                    domain: r.domain,
                    node: r.node,
                    upstream: r.upstream,
                    status: r.status,
                }))
        })
    }

    fn route_create(&self, body: Value) -> BoxFuture<'_, HostResult<OperationFacts>> {
        Box::pin(async move {
            api::routes::create_value(&self.state, body)
                .await
                .map(facts)
                .map_err(refusal)
        })
    }

    fn route_destroy(&self, id: i64) -> BoxFuture<'_, HostResult<OperationFacts>> {
        Box::pin(async move {
            api::routes::destroy_op(&self.state, &id.to_string(), false)
                .await
                .map(facts)
                .map_err(refusal)
        })
    }

    fn firewall_rule<'a>(
        &'a self,
        node: &'a str,
        id: i64,
    ) -> BoxFuture<'a, HostResult<Option<FirewallRuleFacts>>> {
        Box::pin(async move {
            Ok(fdb::get(node, id)
                .await
                .map_err(refusal)?
                .map(|r| FirewallRuleFacts {
                    id: r.id,
                    node: r.node,
                    action: r.action,
                    port: r.port,
                    protocol: r.protocol,
                    source: r.source,
                    status: r.status,
                }))
        })
    }

    fn firewall_rule_create<'a>(
        &'a self,
        node: &'a str,
        body: Value,
    ) -> BoxFuture<'a, HostResult<OperationFacts>> {
        Box::pin(async move {
            api::firewall_rules::create_op(&self.state, node, body.to_string().as_bytes())
                .await
                .map(facts)
                .map_err(refusal)
        })
    }

    fn firewall_rule_destroy<'a>(
        &'a self,
        node: &'a str,
        id: i64,
    ) -> BoxFuture<'a, HostResult<OperationFacts>> {
        Box::pin(async move {
            api::firewall_rules::destroy_op(&self.state, node, &id.to_string())
                .await
                .map(facts)
                .map_err(refusal)
        })
    }

    fn operation<'a>(&'a self, id: &'a str) -> BoxFuture<'a, HostResult<Option<OperationFacts>>> {
        Box::pin(async move {
            let Ok(id) = id.parse() else {
                return Ok(None);
            };
            Ok(db::get_operation(id).await.map_err(refusal)?.map(facts))
        })
    }

    fn enabled_dependents<'a>(&'a self, slug: &'a str) -> BoxFuture<'a, HostResult<Vec<String>>> {
        Box::pin(async move {
            let enabled = db::extensions::enabled().await.map_err(refusal)?;
            Ok(crate::extensions::registry()
                .iter()
                .filter(|e| e.dependencies().contains(&slug))
                .map(|e| e.slug().to_owned())
                .filter(|s| enabled.contains(s))
                .collect())
        })
    }
}
