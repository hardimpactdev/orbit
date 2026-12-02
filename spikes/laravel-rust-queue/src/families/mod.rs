use laravel::routing::Routing;

pub(crate) mod core_ops;
mod database;
mod node_tool;
mod conn_tasks;
mod instance_fleet;

pub(crate) fn register(routing: &mut Routing) {
    core_ops::register(routing);
    database::register(routing);
    node_tool::register(routing);
    conn_tasks::register(routing);
    instance_fleet::register(routing);
}
