//! The persistent web-panel service (`conn-panel-service`).
//!
//! Commander's web panels reach the desktop through a loopback HTTP bridge per panel: a
//! `127.0.0.1` port, a 256-bit bearer token, the panel's static files and its API relays. This
//! service owns those bridges, so they outlive a Commander restart: a page pinned to its bridge's
//! origin by its Content-Security-Policy keeps working, and the next Commander attaches to the
//! same port and token.
//!
//! - [`daemon`]: the service process. It holds its socket directory's `host.lock`, accepts
//!   Commander on an authenticated Unix socket, fences every shell by [`state::ShellGeneration`],
//!   expires sessions no shell attached within the disconnect grace, and exits when it has had no
//!   session for the idle timeout.
//! - [`http`]: one session's hand-rolled HTTP/1.1 bridge: `OPTIONS` preflights, static files
//!   under `/panels/<id>/`, the authenticated `/health`, and the relays: `/api/send`,
//!   `/api/requests` ([`requests`]), the `/conn/events` stream, and `/conn/rpc`,
//!   `/conn/pull-requests/diff` and `/conn/host-action`, which the shell performs
//!   ([`relay`]), `POST /mcp` (each session's MCP host) and the desktop Nodes relay
//!   ([`nodes`]), whose stdio servers and broker connections outlive Commander too.
//! - [`overrides`]: the test overrides a development build takes and a release build refuses.
//! - [`client`]: Commander's side: [`client::PanelServiceClient::connect_or_start`] attaches to
//!   the running service, or starts one, replacing a service of another protocol or build.
//! - [`channel`]: the build channel and the socket directory it implies.
//! - [`lifelog`]: the service's own lifecycle log (`--log-file`), with no URL, token or error
//!   text in it.
//!
//! The crate links no GPUI and no Chromium, and holds no `unsafe`: the socket, peer
//! authentication, lock and process spawning are `conn-web`'s.

#![forbid(unsafe_code)]

#[cfg(target_os = "macos")]
pub mod channel;
#[cfg(target_os = "macos")]
pub mod client;
#[cfg(target_os = "macos")]
pub mod daemon;
#[cfg(target_os = "macos")]
pub mod http;
#[cfg(target_os = "macos")]
pub mod lifelog;
#[cfg(target_os = "macos")]
mod mcp;
#[cfg(target_os = "macos")]
pub mod nodes;
#[cfg(target_os = "macos")]
pub mod overrides;
#[cfg(target_os = "macos")]
pub mod relay;
#[cfg(target_os = "macos")]
pub mod requests;
#[cfg(target_os = "macos")]
mod routes;
#[cfg(target_os = "macos")]
mod sse;
#[cfg(target_os = "macos")]
pub mod state;
#[cfg(target_os = "macos")]
mod static_files;

/// The service's exit status when another service already holds its socket directory's lock
/// (`EX_TEMPFAIL`): the launcher should attach to that service instead.
pub const EXIT_ALREADY_RUNNING: u8 = 75;
/// The service's exit status for every other failure before `READY`.
pub const EXIT_FAILURE: u8 = 2;
/// The line the service prints on `stdout` once it accepts shells.
pub const READY_LINE: &str = "READY";

/// The `/api/send` refusal list checked against the Hub's API document and route table.
#[cfg(test)]
#[path = "api_send_guard_tests.rs"]
mod api_send_guard_tests;
