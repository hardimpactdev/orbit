//! The bus server with real clients over real QUIC and WSS on loopback.
#![expect(
    unreachable_pub,
    clippy::unwrap_used,
    clippy::as_conversions,
    clippy::cast_possible_truncation,
    clippy::unused_self,
    reason = "test helpers that the modules of one test binary share: a panic is the assertion"
)]

mod binary;
mod directory;
mod fleet;
mod hub;
mod relay;
mod streams;
mod tickets;
mod transport;
