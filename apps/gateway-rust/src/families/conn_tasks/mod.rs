use laravel::routing::Routing;
mod conn;
mod conn_launch_receipts;
mod environment_renew;
pub(crate) mod environment_restart;
pub(crate) mod executor;
pub mod instance_admission;
pub(crate) mod project;
pub(crate) mod proof;
pub mod proof_warm_pool;
pub mod task_copy_cancel;
pub mod task_copy_complete;
pub mod task_copy_completion;
pub mod task_copy_host;
pub mod task_copy_placement;
pub mod task_copy_removal;
pub mod task_copy_runtime;
pub mod task_copy_schedules;
pub mod task_copy_seed;
mod task_execution_lock;
pub mod task_operation_stop;
pub(crate) mod task_sync_admission;
pub(crate) mod tasks_check;
pub(crate) mod tasks_copy_turn;
mod tasks_maintenance_finish;
pub(crate) mod tasks_publish;
pub(crate) mod tasks_pull_request;
mod tasks_sync;
mod tasks_sync_plan;

pub(super) fn register(routing: &mut Routing) {
    task_sync_admission::register(routing);
}

pub(super) fn register_conn_provider(routing: &mut Routing) {
    conn::register(routing);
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
