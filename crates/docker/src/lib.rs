//! Docker primitives on one container, one image or one volume, through the Docker Engine API over its unix socket. No
//! primitive here runs the `docker` command.
//!
//! - [`container_ensure`]: one container, running, stopped or absent. With `create` it can create a missing container from
//!   a pinned image.
//! - [`container_update`]: as `container_ensure` with `create`, but a replaced container stays parked until the caller
//!   commits the replacement or restores the previous container.
//! - [`container_restart`]: one restart of one container, read back as a newer run.
//! - [`container_names`]: the containers that carry a set of labels.
//! - [`container_read`]: one container's run, status and image. With `labels`, also the named labels and the networks it
//!   is attached to, when that answer fits one reply. It changes nothing.
//! - [`image_ensure`]: one image at a named digest, present or absent.
//! - [`volume_ensure`]: one named volume, present or absent.
//!
//! The caller sends every container, image and volume name. The socket is the Docker default unless the input names
//! another one.

mod api;
mod container;
mod create;
mod image;
mod volume;

#[cfg(test)]
mod tests;

pub use api::NodeSystem;
pub use container::{
    container_ensure, container_names, container_read, container_restart, Container,
};
pub use create::{
    container_meta, container_rename, env_names as container_env_names, restored_as_before,
    update as container_update, ContainerMeta, Held, Update,
};
pub use image::image_ensure;
pub use volume::{volume_ensure, volume_names, volume_path};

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

/// The largest answer an action may return, in bytes of its JSON string encoding: 60 KiB, which keeps the whole reply
/// within 64 KiB.
pub(crate) const MAX_OUTPUT_BYTES: usize = 60 * 1024;

/// Whether `stdout` fits a reply: its JSON string encoding, escapes included, is at most [`MAX_OUTPUT_BYTES`].
pub(crate) fn output_fits(stdout: &str) -> bool {
    serde_json::to_string(stdout).is_ok_and(|encoded| encoded.len() <= MAX_OUTPUT_BYTES)
}
