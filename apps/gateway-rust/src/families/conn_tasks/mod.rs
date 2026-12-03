use laravel::routing::Routing;
mod conn;
#[allow(
    unused_imports,
    reason = "The dependent Instance sleep worker calls this interface"
)]
pub(crate) use conn::thread_refresh::before_sleep as refresh_conn_threads_before_sleep;
mod conn_launch_receipts;
mod environment_renew;
pub(crate) mod environment_restart;
pub(crate) mod executor;
pub mod instance_admission;
pub(crate) mod project;
pub(crate) mod proof;
pub(crate) mod proof_pool_drain_admission;
pub(crate) mod proof_verify_admission;
pub mod proof_warm_pool;
mod task_cancel_admission;
mod task_complete_admission;
pub(crate) mod task_complete_worker;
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
pub(crate) mod task_group_cancel;
mod task_live_cancel;
pub mod task_operation_stop;
pub(crate) mod task_pr_admission;
pub(crate) mod task_publish_check_admission;
pub(crate) mod task_subtask_cancel;
pub(crate) mod task_sync_admission;
pub(crate) mod task_turn_admission;
pub(crate) mod tasks_check;
pub(crate) mod tasks_copy_turn;
mod tasks_maintenance_finish;
pub(crate) mod tasks_publish;
pub(crate) mod tasks_pull_request;
mod tasks_sync;
mod tasks_sync_plan;

pub(super) fn register(routing: &mut Routing) {
    proof_pool_drain_admission::register(routing);
    proof_verify_admission::register(routing);
    task_cancel_admission::register(routing);
    task_complete_admission::register(routing);
    task_pr_admission::register(routing);
    task_publish_check_admission::register(routing);
    task_sync_admission::register(routing);
    task_turn_admission::register(routing);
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
