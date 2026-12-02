use laravel::routing::Routing;
#[cfg(test)]
mod conn;
#[cfg(test)]
mod project;

pub(super) fn register(_routing: &mut Routing) {}

pub(super) const ENGINE_HANDLERS: &[super::EngineHandler] = &[];
