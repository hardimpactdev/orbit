mod package;
mod release;
mod repository;

pub(super) const ENGINE_HANDLERS: &[super::EngineHandler] =
    &[repository::HANDLER, release::HANDLER, package::HANDLER];
