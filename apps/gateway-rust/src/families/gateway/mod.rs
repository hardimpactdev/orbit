pub(crate) mod release;
#[allow(
    dead_code,
    reason = "artifact provenance is staged ahead of public admission"
)]
mod release_artifact;
#[allow(
    dead_code,
    reason = "release layout is staged ahead of public admission"
)]
mod release_layout;
#[allow(
    dead_code,
    reason = "release request is staged ahead of public admission"
)]
mod release_request;

pub(super) const ENGINE_HANDLERS: &[super::EngineHandler] = &[release::HANDLER];
