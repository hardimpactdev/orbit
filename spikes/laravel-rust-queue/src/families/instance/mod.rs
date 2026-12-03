pub(crate) mod clone;
pub(crate) mod restore;
pub(crate) mod seed_copy;
pub(crate) mod transfer;

pub(super) const ENGINE_HANDLERS: &[super::EngineHandler] = &[
    seed_copy::HANDLER, clone::HANDLER, restore::HANDLER, transfer::HANDLER,
];
