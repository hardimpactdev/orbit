// Conn maintains this file by hand. Cover changes with a regression test.

pub(super) const MAX_SESSIONS: usize = 256;
pub(super) const MAX_RESULTS: usize = 10;
pub(super) const DIRECT: &[&str] = &[
    "orchestrator_capabilities",
    "delegate_task",
    "task_status",
    "tool_search",
];
