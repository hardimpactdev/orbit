pub(crate) mod clone;
pub(crate) mod create;
pub(crate) mod migrate;
pub(crate) mod restore;
pub(crate) mod seed_copy;
pub(crate) mod transfer;

pub(super) const ENGINE_HANDLERS: &[super::EngineHandler] = &[
    seed_copy::HANDLER, clone::HANDLER, create::HANDLER, migrate::HANDLER, restore::HANDLER, transfer::HANDLER,
];
