//! Test fixtures: an application with the extension's own tables on an in-memory database, and a fake [`Host`] that
//! records every core request and answers it as the core families would.

use std::collections::{BTreeMap, HashMap};
use std::sync::Mutex;

use futures::future::BoxFuture;
use laravel::config::{Env, database::ConnectionConfig};
use orbit_extension::{
    DatabaseConnection, FirewallRuleFacts, Host, HostResult, NodeFacts, OperationFacts,
    ProcessFacts, Refusal, RouteFacts, Secret,
};
use serde_json::{Value, json};

/// An application whose in-memory database each test migrates with the extension's migrations, with a fresh
/// `APP_KEY`.
pub(crate) fn app() -> laravel::Application {
    use laravel::crypt::{Cipher, Encrypter};
    laravel::Application::configure()
        .replace_env(Env::from_iter([
            ("APP_ENV", "testing".to_owned()),
            ("APP_KEY", Encrypter::generate_key(Cipher::Aes256Cbc)),
        ]))
        .with_config(|config, _| {
            config
                .database
                .add_connection("test", ConnectionConfig::new("sqlite::memory:"));
            config.database.default = "test".into();
        })
        .with_migrations(crate::migrations())
        .refresh_database()
        .create()
}

/// One core request the fake took: `(kind, node, body)`.
pub(crate) type Call = (String, String, Value);

#[derive(Default)]
pub(crate) struct State {
    pub nodes: BTreeMap<String, NodeFacts>,
    pub connections: BTreeMap<String, DatabaseConnection>,
    pub processes: BTreeMap<i64, ProcessFacts>,
    pub routes: BTreeMap<i64, RouteFacts>,
    pub rules: BTreeMap<i64, FirewallRuleFacts>,
    pub operations: BTreeMap<String, OperationFacts>,
    /// The status the next Operation of a kind ends in; `succeeded` when a kind has none.
    pub outcomes: HashMap<&'static str, &'static str>,
    /// Ports on which an allow is Orbit's own access, so it records no rule.
    pub protected_ports: Vec<String>,
    pub dependents: Vec<String>,
    pub calls: Vec<Call>,
    next: i64,
}

/// A fake core: nodes, connections and the records the families make.
#[derive(Default)]
pub(crate) struct FakeHost(pub Mutex<State>);

pub(crate) fn node(name: &str, address: &str, roles: &[&str]) -> NodeFacts {
    NodeFacts {
        name: name.into(),
        platform: "linux".into(),
        online: true,
        private_address: Some(address.into()),
        roles: roles.iter().map(|r| (*r).to_owned()).collect(),
    }
}

pub(crate) fn valkey(slug: &str, node: &str, host: &str, port: u16) -> DatabaseConnection {
    DatabaseConnection {
        slug: slug.into(),
        driver: "redis".into(),
        status: "active".into(),
        node: node.into(),
        host: Some(host.into()),
        port,
        username: "collector".into(),
        password: Secret::new("cache-secret"),
    }
}

impl FakeHost {
    /// Beast runs the collector; Shark runs Valkey on 6379 as `cache`.
    pub(crate) fn fleet() -> Self {
        let host = Self::default();
        {
            let mut s = host.state();
            s.nodes
                .insert("beast".into(), node("beast", "192.168.6.10", &["app-dev"]));
            s.nodes
                .insert("shark".into(), node("shark", "192.168.6.40", &["database"]));
            s.connections.insert(
                "cache".into(),
                valkey("cache", "shark", "192.168.6.40", 6379),
            );
        }
        host
    }

    pub(crate) fn state(&self) -> std::sync::MutexGuard<'_, State> {
        self.0.lock().expect("not poisoned")
    }

    /// The kinds of the core requests, in order.
    pub(crate) fn kinds(&self) -> Vec<String> {
        self.state().calls.iter().map(|c| c.0.clone()).collect()
    }
}

impl State {
    fn id(&mut self) -> i64 {
        self.next += 1;
        self.next
    }

    fn operation(&mut self, kind: &'static str, node: &str, input: Value) -> OperationFacts {
        let status = self.outcomes.get(kind).copied().unwrap_or("succeeded");
        let id = format!("op-{}", self.id());
        let op = OperationFacts {
            id: id.clone(),
            kind: kind.into(),
            node: node.into(),
            input,
            status: status.into(),
            result: None,
            error: (status == "failed").then(|| format!("{kind} failed")),
        };
        self.operations.insert(id, op.clone());
        op
    }
}

fn record<T>(state: &mut State, kind: &str, node: &str, body: Value, answer: T) -> T {
    state.calls.push((kind.into(), node.into(), body));
    answer
}

impl Host for FakeHost {
    fn domain_suffix(&self) -> String {
        "orbit".into()
    }

    fn node<'a>(&'a self, name: &'a str) -> BoxFuture<'a, HostResult<Option<NodeFacts>>> {
        let found = self.state().nodes.get(name).cloned();
        Box::pin(async move { Ok(found) })
    }

    fn database_connection<'a>(
        &'a self,
        slug: &'a str,
    ) -> BoxFuture<'a, HostResult<Option<DatabaseConnection>>> {
        let found = self.state().connections.get(slug).cloned();
        Box::pin(async move { Ok(found) })
    }

    fn process<'a>(
        &'a self,
        node: &'a str,
        name: &'a str,
    ) -> BoxFuture<'a, HostResult<Option<ProcessFacts>>> {
        let found = self
            .state()
            .processes
            .values()
            .find(|p| p.node == node && p.name == name)
            .cloned();
        Box::pin(async move { Ok(found) })
    }

    fn process_create(&self, body: Value) -> BoxFuture<'_, HostResult<OperationFacts>> {
        let mut s = self.state();
        let node = body["target_id"].as_str().unwrap_or_default().to_owned();
        let name = body["name"].as_str().unwrap_or_default().to_owned();
        let answer = if s
            .processes
            .values()
            .any(|p| p.node == node && p.name == name)
        {
            Err(Refusal::conflict("process.name_taken", "taken"))
        } else {
            let id = s.id();
            let op = s.operation(
                "process.create",
                &node,
                json!({"process": id, "name": name}),
            );
            let status = match op.status.as_str() {
                "succeeded" => "active",
                "running" => "creating",
                _ => "failed",
            };
            s.processes.insert(
                id,
                ProcessFacts {
                    id,
                    node: node.clone(),
                    name,
                    status: status.into(),
                },
            );
            Ok(op)
        };
        let answer = record(&mut s, "process.create", &node, body, answer);
        Box::pin(async move { answer })
    }

    fn process_destroy(&self, id: i64) -> BoxFuture<'_, HostResult<OperationFacts>> {
        let mut s = self.state();
        let answer = match s.processes.get(&id).cloned() {
            None => Err(Refusal::new(404, "not_found", "no process")),
            Some(p) => {
                let op = s.operation("process.destroy", &p.node, json!({"process": id}));
                if op.succeeded() {
                    s.processes.remove(&id);
                }
                Ok(op)
            }
        };
        let answer = record(
            &mut s,
            "process.destroy",
            "",
            json!({"process": id}),
            answer,
        );
        Box::pin(async move { answer })
    }

    fn route<'a>(&'a self, domain: &'a str) -> BoxFuture<'a, HostResult<Option<RouteFacts>>> {
        let found = self
            .state()
            .routes
            .values()
            .find(|r| r.domain == domain)
            .cloned();
        Box::pin(async move { Ok(found) })
    }

    fn route_create(&self, body: Value) -> BoxFuture<'_, HostResult<OperationFacts>> {
        let mut s = self.state();
        let node = body["node"].as_str().unwrap_or_default().to_owned();
        let domain = body["domain"].as_str().unwrap_or_default().to_owned();
        let answer = if s.routes.values().any(|r| r.domain == domain) {
            Err(Refusal::conflict("route.target_conflict", "taken"))
        } else {
            let id = s.id();
            let op = s.operation(
                "route.create",
                &node,
                json!({"route_id": id, "domain": domain}),
            );
            let status = match op.status.as_str() {
                "succeeded" => "active",
                "running" => "pending",
                _ => "failed",
            };
            s.routes.insert(
                id,
                RouteFacts {
                    id,
                    domain,
                    node: node.clone(),
                    upstream: body["upstream"].as_str().map(str::to_owned),
                    status: status.into(),
                },
            );
            Ok(op)
        };
        let answer = record(&mut s, "route.create", &node, body, answer);
        Box::pin(async move { answer })
    }

    fn route_destroy(&self, id: i64) -> BoxFuture<'_, HostResult<OperationFacts>> {
        let mut s = self.state();
        let answer = match s.routes.get(&id).cloned() {
            None => Err(Refusal::new(404, "not_found", "no route")),
            Some(r) => {
                let op = s.operation("route.destroy", &r.node, json!({"route_id": id}));
                if op.succeeded() {
                    s.routes.remove(&id);
                }
                Ok(op)
            }
        };
        let answer = record(&mut s, "route.destroy", "", json!({"route_id": id}), answer);
        Box::pin(async move { answer })
    }

    fn firewall_rule<'a>(
        &'a self,
        node: &'a str,
        id: i64,
    ) -> BoxFuture<'a, HostResult<Option<FirewallRuleFacts>>> {
        let found = self
            .state()
            .rules
            .get(&id)
            .filter(|r| r.node == node)
            .cloned();
        Box::pin(async move { Ok(found) })
    }

    fn firewall_rule_create<'a>(
        &'a self,
        node: &'a str,
        body: Value,
    ) -> BoxFuture<'a, HostResult<OperationFacts>> {
        let mut s = self.state();
        let port = body["port"].as_str().unwrap_or_default().to_owned();
        let op = if s.protected_ports.contains(&port) {
            s.operation(
                "firewall.allow",
                node,
                json!({"action": "allow", "port": port}),
            )
        } else {
            let id = s.id();
            let op = s.operation(
                "firewall.allow",
                node,
                json!({"rule_id": id, "action": "allow", "port": port}),
            );
            s.rules.insert(
                id,
                FirewallRuleFacts {
                    id,
                    node: node.into(),
                    action: "allow".into(),
                    port,
                    protocol: body["protocol"].as_str().unwrap_or("any").into(),
                    source: body["source"].as_str().unwrap_or("any").into(),
                    status: if op.succeeded() { "active" } else { "failed" }.into(),
                },
            );
            op
        };
        let answer = record(&mut s, "firewall.allow", node, body, Ok(op));
        Box::pin(async move { answer })
    }

    fn firewall_rule_destroy<'a>(
        &'a self,
        node: &'a str,
        id: i64,
    ) -> BoxFuture<'a, HostResult<OperationFacts>> {
        let mut s = self.state();
        let op = s.operation("firewall.remove", node, json!({"rule_id": id}));
        if op.succeeded() {
            s.rules.remove(&id);
        }
        let answer = record(
            &mut s,
            "firewall.remove",
            node,
            json!({"rule_id": id}),
            Ok(op),
        );
        Box::pin(async move { answer })
    }

    fn operation<'a>(&'a self, id: &'a str) -> BoxFuture<'a, HostResult<Option<OperationFacts>>> {
        let found = self.state().operations.get(id).cloned();
        Box::pin(async move { Ok(found) })
    }

    fn enabled_dependents<'a>(&'a self, _slug: &'a str) -> BoxFuture<'a, HostResult<Vec<String>>> {
        let found = self.state().dependents.clone();
        Box::pin(async move { Ok(found) })
    }
}
