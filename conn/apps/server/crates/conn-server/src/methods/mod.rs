//! Handler registration, one file per contract area. Each file has one owner (see README).
//! A method no file registers answers "not supported".

use std::sync::Arc;

use crate::environment::Environment;
use conn_engine::Engine;

use crate::table::MethodTable;

mod annotations;
mod checkout_guard;
pub(crate) mod files;
#[cfg(test)]
pub(crate) mod folder_binding_fixture;
mod git;
mod git_message;
pub(crate) mod local_servers;
mod mcp_apps;
pub(crate) mod orchestration;
mod panels;
mod preview;
mod projects;
pub mod provider;
pub mod provider_auth;
pub(crate) mod pull_requests;
#[cfg(test)]
mod rowless_files_vcs_guard_tests;
#[cfg(test)]
pub(crate) mod rowless_fixture_tests;
mod scheduled;
mod secrets;
pub mod server;
pub(crate) mod source_control;
pub mod terminal;
mod test_logins;
mod text_generation;
pub mod vcs;
mod voice_calls;

/// Services handlers may use. `None` until the owning track wires it in `main.rs`.
#[derive(Clone, Default)]
pub struct Deps {
    /// The feature services, built in `feature_services` (`serve.rs`); the engine host holds
    /// the same struct, and `/mcp` receives its port adapters. Without one, its methods are not
    /// served.
    pub features: crate::feature_ports::ServerFeatures,
    pub engine: Option<Arc<dyn Engine>>,
    /// The provider instances; `instances` changes them as the settings change.
    pub providers: conn_provider::ProviderSet,
    /// Builds Claude and Codex instances from `providerInstances` (`crate::instances`).
    pub instances: Option<Arc<crate::instances::Instances>>,
    /// Set by `main.rs`; without it the server config streams are not registered.
    pub environment: Option<Arc<Environment>>,
    /// `/mcp`; `serve.rs` builds it with `routes::mcp::service`.
    pub mcp: Option<Arc<conn_mcp::McpService>>,
    /// Local multiplexed Unix Domain Socket path for `acp-mcp-bridge` (Unix only).
    pub mcp_uds_path: Option<Arc<str>>,
    pub vcs: vcs::VcsShared,
    /// One PR service for RPC reads, refreshes and HTTP diffs.
    pub pull_requests: pull_requests::Shared,
    /// Shared with the engine host, so a thread's terminals close with it.
    pub terminals: Option<conn_terminal::TerminalManager>,
    /// The engine's per-checkout lease ([`conn_engine::SqliteEngine::workspace_locks`]): a
    /// terminal starts under it, so worktree cleanup never removes a folder a shell opens in.
    pub workspace_locks: Option<Arc<conn_vcs::locks::WorkspaceLocks>>,
    /// Files, assets and attachments; without it those methods and routes are not served.
    pub files: Option<Arc<conn_files::Files>>,
    /// Text generators (`crate::text_generation`); without it `listTextGeneratorModels` is not
    /// served.
    pub text_generators: Option<Arc<crate::text_generation::TextGenerators>>,
    /// Bumped when a provider's `ServerProvider` entry changes (`provider::ProviderStatus`).
    pub provider_status: provider::ProviderStatus,
    pub model_manifest: conn_provider::LiveManifest,
    pub catalog_writer: Arc<std::sync::Mutex<()>>,
    /// MCP OAuth for outside agents and peer links (`crate::oauth`).
    pub oauth: Option<Arc<crate::oauth::McpOAuth>>,
    /// Links to other environments through Orbit (`crate::peers`), for `/mcp`.
    pub peers: Option<Arc<crate::peers::PeerLinks>>,
    /// The Orbit Hub's thread filings (`crate::thread_filings`), for `/mcp`'s
    /// `file_project`, `unfile_project` and the `orbitProject` of thread lists and reads, and
    /// for the owner of an Orbit task (`bind_orbit_task`).
    pub thread_filings: Option<Arc<dyn conn_mcp::ThreadFilings>>,
    /// The port scanner (`crate::local_servers`), shared with the engine host's idle reaper.
    /// Without one, `local_servers` builds its own.
    pub local_servers: Option<crate::local_servers::LocalServers>,
    /// `provider.auth.*` flows (`provider_auth`).
    pub provider_auth: provider_auth::AuthFlows,
    /// Embedded `laravel-rust` application backed by `<state-dir>/app.sqlite`.
    pub laravel_app: Option<crate::laravel_app::AppHandle>,
    /// Optional QUIC listener discovery metadata advertised in `/.well-known/conn/environment`.
    pub quic: Option<conn_proto::QuicEndpointInfo>,
    /// M2.3 serialized `ThreadActor` + 4-table turn-blob SQLite hub (`turns-v3.sqlite`).
    pub turn_hub: Option<Arc<conn_engine::ThreadActorHub>>,
    /// Graceful shutdown coordinator that signals active WebSockets to send Close `1012`
    /// (`"service restart"`) and lets `serve.rs` wait briefly for close frames to flush.
    pub shutdown: Option<crate::session::Shutdown>,
    /// Admits voice calls from clients (`voice_calls`). The one switch, off in production until
    /// ORB-1004 tracks the turns a spoken request starts; tests turn it on.
    pub voice_calls: bool,
}

impl std::fmt::Debug for Deps {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Deps")
            .field("providers", &self.providers.len())
            .field("environment", &self.environment)
            .finish_non_exhaustive()
    }
}

pub fn register_all(table: &mut MethodTable, deps: &Deps) {
    server::register(table, deps);
    orchestration::register(table, deps);
    voice_calls::register(table, deps);
    projects::register(table, deps);
    preview::register(table, deps);
    local_servers::register(table, deps);
    provider::register(table, deps);
    vcs::register(table, deps);
    git::register(table, deps);
    files::register(table, deps);
    mcp_apps::register(table, deps);
    terminal::register(table, deps);
    scheduled::register(table, deps);
    secrets::register(table, deps);
    test_logins::register(table, deps);
    panels::register(table, deps);
    annotations::register(table, deps);
    source_control::register(table, deps);
    pull_requests::register(table, deps);
    text_generation::register(table, deps);
}
