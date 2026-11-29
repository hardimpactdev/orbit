//! A production module that `#[path]` loads from outside the crate.

#[path = "../../../shared/extra.rs"]
mod extra;
