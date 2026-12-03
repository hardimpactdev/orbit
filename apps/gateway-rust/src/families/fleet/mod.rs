pub(crate) mod cli_converge;
pub(crate) mod conn_server_rollout;
pub(crate) mod rollout;

pub(super) const ENGINE_HANDLERS: &[super::EngineHandler] = &[
    rollout::HANDLER,
    cli_converge::HANDLER,
    conn_server_rollout::HANDLER,
];
