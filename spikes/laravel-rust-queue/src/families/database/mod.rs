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

// Host-backed admission refuses before creating Rust-owned work. Record-only destroy
// settles in its admission transaction and has no engine transition.
pub(super) const ENGINE_HANDLERS: &[super::EngineHandler] = &[];

#[cfg(test)]
mod tests {
    #[test]
    fn all_database_routes_can_boot_together() {
        let app = laravel::Application::configure()
            .replace_env(laravel::config::Env::default())
            .with_routing(|routing, _| super::register(routing))
            .try_create();
        assert!(app.is_ok(), "database family route registration failed: {:?}", app.err());
    }
}
