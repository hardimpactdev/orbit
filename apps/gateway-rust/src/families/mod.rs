use std::future::Future;
use std::pin::Pin;

use laravel::routing::Routing;
use serde_json::Value;

pub(crate) mod cluster;
pub(crate) mod conn_tasks;
pub(crate) mod core_ops;
pub(crate) mod database;
pub(crate) mod fleet;
pub(crate) mod gateway;
pub(crate) mod instance;
pub(crate) mod instance_fleet;
pub(crate) mod node_tool;
mod receipt_plan;
pub(crate) mod tool;

pub(crate) fn register(routing: &mut Routing) {
    cluster::register(routing);
    core_ops::register(routing);
    database::register(routing);
    conn_tasks::register(routing);
    instance_fleet::register(routing);
    tool::register_public(routing);
    gateway::register(routing);
    fleet::register(routing);
}

pub(crate) fn register_conn_provider(routing: &mut Routing) {
    conn_tasks::register_conn_provider(routing);
}

type Transition = Pin<Box<dyn Future<Output = laravel::Result<()>> + Send>>;

pub(super) struct EngineHandler {
    pub supports: fn(&str) -> bool,
    pub advance: fn(i64, bool) -> Transition,
    pub on_receipt: fn(i64, Value) -> Transition,
}

fn handler(kind: &str) -> laravel::Result<&'static EngineHandler> {
    [
        core_ops::ENGINE_HANDLERS,
        database::ENGINE_HANDLERS,
        fleet::ENGINE_HANDLERS,
        gateway::ENGINE_HANDLERS,
        node_tool::ENGINE_HANDLERS,
        conn_tasks::ENGINE_HANDLERS,
        instance_fleet::ENGINE_HANDLERS,
        instance::ENGINE_HANDLERS,
        tool::ENGINE_HANDLERS,
        cluster::ENGINE_HANDLERS,
    ]
    .into_iter()
    .flatten()
    .find(|handler| (handler.supports)(kind))
    .ok_or_else(|| laravel::abort_with(503, "engine.kind_unregistered"))
}

pub(crate) async fn advance(kind: &str, id: i64, deadline: bool) -> laravel::Result<()> {
    (handler(kind)?.advance)(id, deadline).await
}

pub(crate) async fn on_receipt(kind: &str, node: i64, line: Value) -> laravel::Result<()> {
    (handler(kind)?.on_receipt)(node, line).await
}
