---
title: "ADR 0275: Share NATS types and events in orbit-nats"
sidebarTitle: "0275 Shared NATS contracts"
description: "In progress. Slice 1 moves the executor's machine bus contracts to orbit-nats and defines the realtime contracts for Conn."
---

# ADR 0275: Share NATS types and events in orbit-nats

Slice 1 wires `orbit-executor-core` and `orbit-executor` to `apps/agent/crates/orbit-nats`. The PHP Gateway continues to use the wire-compatible `EngineBus.php`. The Rust Gateway, Conn Server and Conn GPUI/iOS will adopt the shared JetStream contracts.

## Status

In progress.

Principle: [One way, one name](/mission#principles). Each subject, wire type and signature format has one Rust definition.

## Context

The [Gateway state machine](/decisions/0271-run-operations-on-a-gateway-state-machine-over-nats) delivers signed orders to executors and consumes their receipts. Conn also needs ordered record updates and replay after a disconnect.

## Decision

`orbit-nats`, `orbit-executor-core`, `orbit-executor` and `orbit-agent` declare Rust 1.89 as their minimum version. The crate uses edition 2021, workspace lints and `#![forbid(unsafe_code)]`. Consumers select the capabilities they need.

| Feature | Contract |
| --- | --- |
| Default (empty) | Validated IDs, machine orders, outcomes, receipts, capabilities, record events, target notices and canonical bus names. The only direct dependencies are serde, serde_json, sha2 and thiserror. |
| `crypto` | Ed25519 signing, pinned-key verification and Curve25519 sealed boxes compatible with the PHP Gateway. |
| `nats` | JetStream helpers over async-nats. The crate requests Tokio sync and time and supports Conn Server's single-threaded runtime. |
| `ws` | Native WebSockets through async-nats. Apple clients supply a custom TLS configuration using rustls-platform-verifier for the iOS trust store. |

As the shared transport crate, `orbit-nats` owns NATS subjects, streams, buckets and event names, including `orbit.*`. Host primitives belong in the `orbit-executor*` crates, where the [executor literal check](/reference/executor#no-orbit-literal) enforces explicit input.

The Gateway's `orbit_bus_guard` in `NodeBusAccess.php` keeps raw TCP NATS on port 4222 restricted to root on Nodes. The executor retains its action allowlist, local target checks, journal and caller checks. In slice 2, Conn connects to the built-in WebSocket listener in `nats-server` using TLS under the Orbit root CA. In that slice the Gateway auth callout grants separate least-privilege permissions to the `executor`, `conn-target` and `conn-client` roles.

## Rejected alternatives

Duplicating the contracts in each Rust application lets signers, verifiers and clients disagree about a field or subject. Requiring the NATS client in every build brings an async runtime into applications that only decode records.

## Consequences

The rollout has three slices.

1. Add the crate and use it in executor-core and the executor. The PHP Gateway keeps its existing signed bytes, subjects, reports and receipts.
2. Provision the EVENTS and TARGET_NOTICES streams, the TLS WebSocket listener and callout roles. Move Conn from Reverb and polling to JetStream delivery and replay. Clients open and pull their consumers on the `nats.*` service subjects; the Gateway also serves `relay.*`, the names `conn-server 0.6.6` uses, until no Node runs `conn-server 0.6.6`.
3. Share Conn and Orbit DTOs as Gateway endpoints move to Rust. Add NATS request/reply where those endpoints need it.

## Affects

- Components: apps/agent, apps/docs, apps/gateway
- ADRs: [Gateway state machine over NATS](/decisions/0271-run-operations-on-a-gateway-state-machine-over-nats)
- Detail: [Executor](/reference/executor) and [Events](/reference/events)
- Verify: The agent workspace tests, orbit-nats feature matrix, shared Gateway fixtures and executor action contract check.
