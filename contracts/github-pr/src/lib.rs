//! Pure GitHub pull request GraphQL documents, normalizers, diff patch builders, and Hub wire DTOs.
//!
//! This crate intentionally contains **no I/O, no HTTP stack, and no credential discovery**, so both
//! Orbit Hub (`crates/*`) and Conn (`conn/*`) can share one canonical PR normalization and wire
//! contract across Cargo workspace boundaries.

pub mod diff;
pub mod graphql;
pub mod normalize;
pub mod wire;
