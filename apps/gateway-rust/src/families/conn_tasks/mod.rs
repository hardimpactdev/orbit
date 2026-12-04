use laravel::routing::Routing;
pub(crate) mod conn;
pub(crate) use conn::public::enabled as conn_enabled;
#[allow(
    unused_imports,
    reason = "The dependent Instance sleep worker calls this interface"
)]
pub(crate) use conn::thread_refresh::before_sleep as refresh_conn_threads_before_sleep;
mod conn_launch_receipts;
mod environment_renew;
pub(crate) mod environment_restart;
pub(crate) mod executor;
pub(crate) mod project;
pub(crate) mod proof;
mod task_copy_completion;
pub(crate) mod tasks_check;
pub(crate) mod tasks_copy_turn;
mod tasks_maintenance_finish;
pub(crate) mod tasks_publish;
pub(crate) mod tasks_pull_request;
mod tasks_sync;
mod tasks_sync_plan;

pub(super) fn register(routing: &mut Routing) {
    project::register(routing);
    conn::public::register(routing);
}

pub(super) fn register_conn_provider(routing: &mut Routing) {
    conn::register(routing);
}

pub(crate) fn register_conn_worker(routing: &mut Routing) {
    conn::register_worker(routing);
}

pub(super) const ENGINE_HANDLERS: &[super::EngineHandler] = &[
    project::ENGINE_HANDLER,
    tasks_sync::ENGINE_HANDLER,
    conn_launch_receipts::ENGINE_HANDLER,
    tasks_pull_request::ENGINE_HANDLER,
    tasks_check::ENGINE_HANDLER,
    tasks_copy_turn::ENGINE_HANDLER,
    tasks_publish::ENGINE_HANDLER,
    environment_renew::ENGINE_HANDLER,
    environment_restart::ENGINE_HANDLER,
];
