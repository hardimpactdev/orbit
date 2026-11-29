//! The docker family of the executor (ADR 0271 N3; docs/reference/executor.md#primitives): primitives on one Docker
//! container, through the Docker Engine API over its unix socket. No primitive here runs the `docker` command.
//!
//! - [`container_ensure`] (`docker.container.ensure`): one existing container, running, stopped or absent.
//! - [`container_restart`] (`docker.container.restart`): one restart of one container, at most once per order.
//! - [`container_read`] (`docker.container.read`): one container's run, status and image; it changes nothing.
//!
//! The Gateway sends every container name. The socket is the Docker default unless the input names another one. A
//! restart's record lives in the executor's journal, which hands it to the primitive, so this crate holds no other path.

mod api;
mod container;

#[cfg(test)]
mod tests;

pub use api::NodeSystem;
pub use container::{container_ensure, container_read, container_restart, Attempt, Container, Restart};

/// Why a primitive failed: a stable code, and a detail for the executor's log only.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Failure {
    /// The code the receipt carries.
    pub code: &'static str,
    /// What the executor logs, such as Docker's own message. Never sent to the Gateway.
    pub detail: String,
}

impl Failure {
    pub(crate) fn new(code: &'static str, detail: impl Into<String>) -> Self {
        Self {
            code,
            detail: detail.into(),
        }
    }
}
