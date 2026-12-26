//! Shared Hub test fixtures available to resource crates.

#![cfg_attr(
    not(test),
    deny(
        clippy::unwrap_used,
        clippy::dbg_macro,
        clippy::todo,
        clippy::undocumented_unsafe_blocks,
        clippy::panic_in_result_fn
    )
)]

pub use orbit_hub_core::testing::*;

pub mod databases;
pub mod nodes;
pub mod routes;

pub mod github;
pub mod instances;

pub use nodes::online_node;
