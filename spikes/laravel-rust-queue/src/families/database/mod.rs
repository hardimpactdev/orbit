use laravel::routing::Routing;

mod create;
mod destroy;
mod import;
mod read;
mod server_close;
mod server_create;
mod server_destroy;
mod update;
mod user_create;
mod write;

pub(super) fn register(routing: &mut Routing) {
    create::register(routing);
    destroy::register(routing);
    import::register(routing);
    read::register(routing);
    server_close::register(routing);
    server_create::register(routing);
    server_destroy::register(routing);
    update::register(routing);
    user_create::register(routing);
    write::register(routing);
}

pub(super) const ENGINE_HANDLERS: &[super::EngineHandler] = &[];
