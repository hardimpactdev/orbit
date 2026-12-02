use laravel::routing::Routing;

mod read;
mod update;
mod write;

pub(super) fn register(routing: &mut Routing) {
    read::register(routing);
    update::register(routing);
    write::register(routing);
}
