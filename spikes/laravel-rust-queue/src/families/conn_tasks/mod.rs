use laravel::routing::Routing;
mod conn;
pub(crate) mod executor;
pub(crate) mod proof;
pub(crate) mod project;
mod tasks_sync;
mod tasks_sync_plan;

pub(super) fn register(_routing: &mut Routing) {}

pub(super) fn register_conn_provider(routing: &mut Routing) {
    conn::register(routing);
}

pub(super) const ENGINE_HANDLERS: &[super::EngineHandler] = &[project::ENGINE_HANDLER, tasks_sync::ENGINE_HANDLER];
