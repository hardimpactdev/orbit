//! The persistent CEF host daemon.
//!
//! Commander (`conn-app`) and other clients attach to pages that live here, in a process of their
//! own, over `conn-web`'s authenticated socket and shared-memory frame rings, speaking
//! `conn-web-proto`. Pages outlive their clients: a client that detaches or disconnects leaves
//! its pages running for the next one to attach.
//!
//! - [`registry`]: the Persistent Page Registry: page, document and controller identities, the
//!   connection-and-epoch check on every mutating command, per-document secrets, and dialog and
//!   picker routing.
//! - [`backend`]: [`backend::PageBackend`], the engine the registry drives.
//! - [`stub`]: a deterministic backend for offline proof.
//! - [`chromium`]: the backend on real Chromium (pinned CEF), with renderer-bound `ExecuteJs`.
//! - [`daemon`]: the socket, reader threads and registry loop.
//! - [`panel`]: web panel isolation, validated and derived by the host from two origins.
//! - [`launch`]: the host's identity check and the CEF install before Chromium starts.
//! - [`lifelog`]: the sanitized lifecycle log (`--log-file`).
//! - [`bounds`]: page-made payloads bounded to one IPC message before they are sent.
//!
//! This crate holds no `unsafe`: the socket, descriptor passing and shared memory live in
//! `conn-web`'s `ipc` module. It depends on no GPUI, Commander, web-panel bridge, MCP or Nodes
//! crate (`tests/dependency_allow_list.rs`).

#![forbid(unsafe_code)]

#[cfg(target_os = "macos")]
pub mod backend;
#[cfg(target_os = "macos")]
pub mod bounds;
#[cfg(target_os = "macos")]
pub mod chromium;
#[cfg(target_os = "macos")]
pub mod daemon;
#[cfg(target_os = "macos")]
pub mod launch;
#[cfg(target_os = "macos")]
pub mod lifelog;
#[cfg(target_os = "macos")]
pub mod panel;
#[cfg(target_os = "macos")]
pub mod registry;
#[cfg(target_os = "macos")]
pub mod stub;
