pub(crate) mod cli_converge;
pub(crate) mod conn_server_rollout;
#[allow(
    dead_code,
    reason = "Fleet membership is staged ahead of public admission"
)]
mod membership;
pub(crate) mod rollout;

pub(super) const ENGINE_HANDLERS: &[super::EngineHandler] = &[
    rollout::HANDLER,
    cli_converge::HANDLER,
    conn_server_rollout::HANDLER,
];
