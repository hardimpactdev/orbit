#[allow(
    dead_code,
    reason = "Router authorization and fences are staged ahead of public admission"
)]
mod admission;
pub(in crate::families) use admission::lock_router;
#[allow(
    dead_code,
    reason = "Router publication snapshots are staged ahead of public admission"
)]
mod publication;
mod router_set;
#[allow(
    dead_code,
    reason = "Router workflow binding is staged ahead of public admission"
)]
mod workflow;

pub(super) const ENGINE_HANDLERS: &[super::EngineHandler] = &[router_set::HANDLER];
