# Provenance

This repository defines `screen-transport` for the [Remote Control service](../../apps/remote-control/src/server/udp.rs) and [Commander’s screen client](../../conn/crates/conn-client/src/screen/client/udp.rs). It extends the viewer hello and transports the existing tagged keyframes and deltas from the [screen protocol](../../apps/remote-control/src/protocol.rs). The crate contains original Rust wire definitions and validation. It depends only on Serde and serde_json.
