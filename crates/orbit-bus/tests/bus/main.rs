//! The bus server with real clients over real QUIC on loopback.
#![expect(
    unreachable_pub,
    clippy::unwrap_used,
    reason = "test helpers that the modules of one test binary share: a panic is the assertion"
)]

mod binary;
mod directory;
mod fleet;
mod hub;
mod streams;
mod tickets;
mod transport;
