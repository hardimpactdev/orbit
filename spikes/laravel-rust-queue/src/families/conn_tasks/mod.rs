use laravel::routing::Routing;
mod conn;
pub(crate) mod executor;
pub(crate) mod proof;
mod conn_launch_receipts;
mod environment_renew;
pub(crate) mod environment_restart;
pub(crate) mod project;
mod tasks_sync;
mod tasks_sync_plan;

pub(super) fn register(_routing: &mut Routing) {}

pub(super) fn register_conn_provider(routing: &mut Routing) {
    conn::register(routing);
}

pub(super) const ENGINE_HANDLERS: &[super::EngineHandler] = &[
    project::ENGINE_HANDLER,
    tasks_sync::ENGINE_HANDLER,
    conn_launch_receipts::ENGINE_HANDLER,
    environment_renew::ENGINE_HANDLER,
    environment_restart::ENGINE_HANDLER,
];
