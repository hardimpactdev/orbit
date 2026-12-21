//! One session's MCP host for `POST /mcp` (the rules of `conn-panel-browser`'s `web_bridge.rs`,
//! hosted by the service so MCP servers outlive Commander).
//!
//! - **Grant.** A host exists while the session holds the bridge switch (`api.send`) and a
//!   saved-servers file is known ([`crate::overrides::mcp_store_path`]). Its sessions are its own;
//!   the saved servers are re-read from the file on every action.
//! - **Blocking work.** An action may read the file or wait (bounded) for another writer's lock,
//!   so it runs on Tokio's blocking pool, never on a worker the bridges need.
//! - **Editor authority.** The shell binds the owner's context ([`McpHost::bind`]) and says
//!   whether the editor is on screen. When no shell holds the session ([`McpHost::detached`])
//!   the editor is hidden and a previewed legacy assignment is forgotten at once, so a write that
//!   waits for the file lock commits nothing.
//! - **Teardown.** [`McpHost::teardown`] fences the host first (no new action starts, actions in
//!   flight end, a late connect registers nothing) and then stops every server it started, in
//!   parallel, each within a bounded `SIGTERM` → `SIGKILL` → wait.

use conn_mcp_client::McpSessions;
use conn_mcp_client::bridge::{McpBridge, McpBridgeAction, McpBridgeReply};
use conn_mcp_client::store::McpServerStore;
use conn_panel_service_proto::{McpContextConfig, McpEditorScope};
use serde_json::Value;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use tokio::sync::watch;

/// Why an action was not run.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Refusal {
    /// The host was torn down (the session closed, or lost the bridge switch).
    Revoked,
}

/// One session's MCP host. Clones share it.
#[derive(Clone)]
pub(crate) struct McpHost {
    bridge: McpBridge,
    revoked: Arc<watch::Sender<bool>>,
    torn_down: Arc<AtomicBool>,
}

impl std::fmt::Debug for McpHost {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("McpHost")
            .field("revoked", &*self.revoked.borrow())
            .finish_non_exhaustive()
    }
}

impl McpHost {
    /// A host over the saved servers at `store`. Call inside a Tokio runtime: the sessions'
    /// events are drained on it.
    pub(crate) fn start(store: PathBuf) -> Self {
        let (sessions, mut events) = McpSessions::new();
        let read_path = store.clone();
        let bridge = McpBridge::new(
            sessions,
            Arc::new(move || McpServerStore::load_from_file(&read_path).unwrap_or_default()),
        )
        .with_config_file(store);
        // The channel is bounded, so it is always drained: tool-list changes and closes reach
        // the bridge. The observer holds no session, so the loop ends with the host.
        let observe = bridge.event_observer();
        tokio::spawn(async move {
            while let Some(event) = events.recv().await {
                observe(&event);
            }
        });
        Self {
            bridge,
            revoked: Arc::new(watch::Sender::new(false)),
            torn_down: Arc::new(AtomicBool::new(false)),
        }
    }

    /// Binds the editor to the owner's context, or to none, and shows or hides it.
    pub(crate) fn bind(&self, context: Option<&McpContextConfig>, visible: bool) {
        bind_context(&self.bridge, context);
        // Only a change: hiding revokes writes in flight, which an unrelated update must not.
        if self.bridge.config_visible() != visible {
            self.bridge.set_config_visible(visible);
        }
    }

    /// No shell holds the session: the editor is hidden and a previewed assignment forgotten.
    pub(crate) fn detached(&self) {
        self.bridge.set_config_visible(false);
        self.bridge.clear_pending_assignment();
    }

    /// Whether the editor is on screen now.
    #[cfg(test)]
    pub(crate) fn visible(&self) -> bool {
        self.bridge.config_visible()
    }

    /// Whether a previewed legacy assignment awaits its confirmation.
    #[cfg(test)]
    pub(crate) fn assignment_pending(&self) -> bool {
        self.bridge.assignment_pending()
    }

    /// Runs `action` on the blocking pool; ends early, with [`Refusal::Revoked`], when the host
    /// is torn down first.
    pub(crate) async fn dispatch(
        &self,
        action: McpBridgeAction,
    ) -> Result<McpBridgeReply, Refusal> {
        let mut revoked = self.revoked.subscribe();
        if *revoked.borrow_and_update() {
            return Err(Refusal::Revoked);
        }
        let bridge = self.bridge.clone();
        let runtime = tokio::runtime::Handle::current();
        let mut done = revoked.clone();
        let run = tokio::task::spawn_blocking(move || {
            runtime.block_on(async move {
                tokio::select! {
                    biased;
                    _ = done.wait_for(|revoked| *revoked) => None,
                    reply = bridge.dispatch(action) => Some(reply),
                }
            })
        });
        tokio::select! {
            biased;
            _ = revoked.wait_for(|revoked| *revoked) => Err(Refusal::Revoked),
            reply = run => reply.ok().flatten().ok_or(Refusal::Revoked),
        }
    }

    /// Fences the host: no action starts or finishes after it, and a store write still waiting
    /// for the file lock gives up.
    pub(crate) fn revoke(&self) {
        self.revoked.send_replace(true);
        self.bridge.set_config_visible(false);
        self.bridge.clear_pending_assignment();
        self.bridge.clear_config_context();
    }

    /// [`Self::revoke`], then stops every server this host started, in parallel. Runs once;
    /// later calls return at once.
    pub(crate) async fn teardown(&self) {
        self.revoke();
        if self.torn_down.swap(true, Ordering::AcqRel) {
            return;
        }
        self.bridge.disconnect_all().await;
    }
}

/// Binds `bridge`'s editor to `context` (`web_bridge.rs`'s `set_mcp_context`): no context or an
/// unresolved scope binds none; General binds the owner's `default` bucket without a folder; a
/// project or scratch key binds that bucket, a linked one only under its own environment, and a
/// folder only for an unlinked project whose folder the shell bound.
pub(crate) fn bind_context(bridge: &McpBridge, context: Option<&McpContextConfig>) {
    let Some(context) = context else {
        bridge.clear_config_context();
        return;
    };
    match &context.scope {
        McpEditorScope::Unresolved => bridge.clear_config_context(),
        McpEditorScope::General => bridge.set_config_context(&context.owner_key, None, None),
        scope @ (McpEditorScope::Project(key) | McpEditorScope::Scratch(key)) => {
            if context.linked
                && !context.owner_environment.as_deref().is_some_and(|env| {
                    key.strip_prefix(env)
                        .is_some_and(|rest| rest.starts_with(':'))
                })
            {
                bridge.clear_config_context();
                return;
            }
            let root = context
                .workspace_root
                .as_deref()
                .filter(|_| {
                    context.folder_bound
                        && !context.linked
                        && matches!(scope, McpEditorScope::Project(_))
                })
                .map(Path::new);
            bridge.set_config_context(&context.owner_key, Some(key.as_str()), root);
        }
    }
}

/// A failed action's reply, shaped as the bridge shapes its own.
pub(crate) fn failed(error: &str) -> McpBridgeReply {
    McpBridgeReply {
        error: Some(error.to_owned()),
        result: Value::Null,
        duration_ms: 0.0,
        generation: None,
    }
}
