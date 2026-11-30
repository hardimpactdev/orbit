//! One Orbit literal in executor code: bin/check-executor-actions fails it.
//! Its test CheckExecutorActionsTest places this file in an executor crate's src/.

/// Where the executor would read its Node's name, if it codified Orbit's layout.
pub(crate) fn node_name() -> std::io::Result<String> {
    std::fs::read_to_string("/etc/orbit/node-name")
}
