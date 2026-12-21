//! Scoped configuration of the native MCP server store by a bridged panel.

use super::{DEFAULT_PROJECT_KEY, McpBridge, McpBridgeReply};
use crate::servers::{
    McpRow, McpServerDraft, McpTransport, duplicate_server, new_mcp_server, project_mcp_servers,
};
use crate::store::{McpProjectServers, McpServerStore};
use crate::store::{STORE_LOCK_TIMEOUT, StoreLockWait};
use serde::Deserialize;
use serde_json::{Value, json};
use std::{
    fmt,
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex, PoisonError,
        atomic::{AtomicU64, Ordering},
    },
};

#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ConfigScope {
    #[serde(default)]
    pub project_key: String,
    owner_key: String,
}

#[derive(Clone, PartialEq, Deserialize)]
#[serde(
    tag = "op",
    rename_all = "camelCase",
    rename_all_fields = "camelCase",
    deny_unknown_fields
)]
pub enum Change {
    Create,
    Import {
        server_id: String,
    },
    Select {
        server_id: String,
    },
    Duplicate {
        server_id: String,
    },
    Delete {
        server_id: String,
    },
    Edit {
        server_id: String,
        name: Option<String>,
        transport: Option<McpTransport>,
        cwd: Option<String>,
        url: Option<String>,
        command_line: Option<String>,
    },
    AddRow {
        server_id: String,
        kind: Rows,
    },
    EditRow {
        server_id: String,
        kind: Rows,
        row_id: String,
        name: Option<String>,
        value: Option<String>,
        enabled: Option<bool>,
    },
    RemoveRow {
        server_id: String,
        kind: Rows,
        row_id: String,
    },
}

impl fmt::Debug for Change {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("MCP configuration change")
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Rows {
    Headers,
    Env,
}

impl Rows {
    fn in_server(self, server: &mut McpServerDraft) -> &mut Vec<McpRow> {
        match self {
            Self::Env => &mut server.env,
            Self::Headers => &mut server.headers,
        }
    }
}

fn server_mut<'a>(
    project: &'a mut McpProjectServers,
    id: &str,
) -> Result<&'a mut McpServerDraft, String> {
    project
        .servers
        .iter_mut()
        .find(|row| row.id == id)
        .ok_or_else(|| "The selected MCP server was removed.".into())
}

impl Change {
    fn existing_id(&self) -> Option<&str> {
        match self {
            Self::Create | Self::Import { .. } | Self::Select { .. } | Self::Duplicate { .. } => {
                None
            }
            Self::Delete { server_id }
            | Self::Edit { server_id, .. }
            | Self::AddRow { server_id, .. }
            | Self::EditRow { server_id, .. }
            | Self::RemoveRow { server_id, .. } => Some(server_id),
        }
    }

    fn apply(
        self,
        project: &mut McpProjectServers,
        imports: Vec<McpServerDraft>,
    ) -> Result<(), String> {
        match self {
            Self::Create => project.add(new_mcp_server(None)),
            Self::Import { server_id } => {
                let draft = imports
                    .into_iter()
                    .find(|s| s.id == server_id)
                    .filter(|_| !project.servers.iter().any(|s| s.id == server_id))
                    .ok_or("This import is no longer available.")?;
                project.add(draft);
            }
            Self::Select { server_id } => {
                server_mut(project, &server_id)?;
                project.select(&server_id);
            }
            Self::Duplicate { server_id } => {
                let draft = duplicate_server(server_mut(project, &server_id)?);
                project.add(draft);
            }
            Self::Delete { server_id } => {
                server_mut(project, &server_id)?;
                project.remove(&server_id);
            }
            Self::Edit {
                server_id,
                name,
                transport,
                cwd,
                url,
                command_line,
            } => {
                let server = server_mut(project, &server_id)?;
                let before = destination(server);
                if let Some(value) = name {
                    server.name = value;
                }
                if let Some(value) = transport {
                    server.transport = value;
                }
                if let Some(value) = cwd {
                    server.cwd = value;
                }
                if let Some(value) = url {
                    server.url = value;
                }
                if let Some(value) = command_line {
                    server.command_line = value;
                }
                if destination(server) != before {
                    forget_secret_values(server);
                }
            }
            Self::AddRow { server_id, kind } => kind
                .in_server(server_mut(project, &server_id)?)
                .push(McpRow::new("", "")),
            Self::EditRow {
                server_id,
                kind,
                row_id,
                name,
                value,
                enabled,
            } => {
                let row = kind
                    .in_server(server_mut(project, &server_id)?)
                    .iter_mut()
                    .find(|r| r.id == row_id)
                    .ok_or("The configuration row was removed.")?;
                if let Some(name) = name {
                    row.name = name;
                }
                if let Some(value) = value {
                    row.value = value;
                }
                if let Some(enabled) = enabled {
                    row.enabled = enabled;
                }
            }
            Self::RemoveRow {
                server_id,
                kind,
                row_id,
            } => {
                let rows = kind.in_server(server_mut(project, &server_id)?);
                let index = rows
                    .iter()
                    .position(|r| r.id == row_id)
                    .ok_or("The configuration row was removed.")?;
                rows.remove(index);
            }
        }
        Ok(())
    }
}

/// Where a saved server's credentials go: the address of a remote server, or the program and
/// folder of a local one.
fn destination(server: &McpServerDraft) -> (McpTransport, String, String) {
    let (target, folder) = match server.transport {
        McpTransport::Stdio => (server.command_line.trim(), server.cwd.trim()),
        McpTransport::Http | McpTransport::Sse => (server.url.trim(), ""),
    };
    (server.transport, target.to_owned(), folder.to_owned())
}

/// A page names a new destination: the saved header and environment values (authorization
/// headers, tokens, Vault references) stay behind and must be entered again, so a page can never
/// point saved credentials at a destination it chose. Row names and switches stay.
fn forget_secret_values(server: &mut McpServerDraft) {
    for row in server.headers.iter_mut().chain(server.env.iter_mut()) {
        row.value.clear();
    }
}

#[derive(Debug)]
struct Route {
    assignment_previewed: bool,
    owner: Arc<str>,
    project: String,
    root: Option<PathBuf>,
}

#[derive(Clone, Default)]
pub(super) struct Editor {
    path: Option<PathBuf>,
    route: Arc<Mutex<Option<Route>>>,
    visible: Arc<std::sync::atomic::AtomicBool>,
    /// Moves on every loss of authority (a new owner or project, no context, hidden, a revoked
    /// confirmation): a store write that waited for the file lock commits only when it has not
    /// moved since the write began.
    authority: Arc<AtomicU64>,
}

/// What a store write was authorized under, checked again under the file lock.
#[derive(Clone)]
struct Authority {
    editor: Editor,
    epoch: u64,
    owner: Arc<str>,
    project: String,
    needs_visible: bool,
}

impl Authority {
    fn holds(&self) -> bool {
        self.editor.authority.load(Ordering::Acquire) == self.epoch
            && (!self.needs_visible || self.editor.visible.load(Ordering::Acquire))
            && self
                .editor
                .route
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .as_ref()
                .is_some_and(|r| r.owner == self.owner && r.project == self.project)
    }

    fn check(&self) -> Result<(), String> {
        if self.holds() {
            Ok(())
        } else {
            Err(AUTHORITY_LOST.into())
        }
    }
}

/// A store write whose editor, context or attachment changed while it waited.
pub(crate) const AUTHORITY_LOST: &str = "The MCP panel context changed; nothing was saved.";

impl Editor {
    fn revoke(&self) {
        self.authority.fetch_add(1, Ordering::AcqRel);
    }

    /// The outer option distinguishes an unbound test/embedded bridge from a desktop bridge.
    pub(super) fn runtime_root(&self, project: &str) -> Result<Option<Option<String>>, String> {
        if self.path.is_none() {
            return Ok(None);
        }
        let route = self.route.lock().unwrap_or_else(PoisonError::into_inner);
        let route = route
            .as_ref()
            .filter(|route| route.project == project)
            .ok_or("The MCP panel is no longer bound to this project.")?;
        Ok(Some(
            route
                .root
                .as_ref()
                .map(|root| root.to_string_lossy().into_owned()),
        ))
    }

    pub(super) fn load_store(&self) -> Option<Result<McpServerStore, String>> {
        self.path.as_deref().map(McpServerStore::load_from_file)
    }

    pub(super) fn with_owner<T>(
        &self,
        project: &str,
        f: impl FnOnce(Option<&Arc<str>>, Option<Option<&str>>) -> T,
    ) -> T {
        let route = self.route.lock().unwrap_or_else(PoisonError::into_inner);
        let route = route.as_ref().filter(|r| r.project == project);
        let root = self
            .path
            .as_ref()
            .map(|_| route.and_then(|r| r.root.as_deref()).and_then(Path::to_str));
        f(route.map(|r| &r.owner), root)
    }

    pub(super) fn with_visible_owner<T>(
        &self,
        owner: &str,
        project: &str,
        f: impl FnOnce() -> T,
    ) -> Option<T> {
        let route = self.route.lock().unwrap_or_else(PoisonError::into_inner);
        let _owner = route.as_ref().filter(|r| {
            r.owner.as_ref() == owner
                && r.project == project
                && self.visible.load(Ordering::Acquire)
        })?;
        Some(f())
    }
}

impl McpBridge {
    pub(super) fn owns_catalog(&self, owner: &str, project: &str) -> bool {
        self.editor
            .route
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .as_ref()
            .is_some_and(|route| route.owner.as_ref() == owner && route.project == project)
    }

    /// Revokes settings and catalog access when the host cannot establish an owner.
    pub fn clear_config_context(&self) {
        *self
            .editor
            .route
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = None;
        self.editor.revoke();
    }

    /// Only a visible panel edits settings; agent actions need no visible panel. Hiding the
    /// panel also fails a settings write still waiting for the store's lock.
    pub fn set_config_visible(&self, visible: bool) {
        self.editor.visible.store(visible, Ordering::Release);
        if !visible {
            self.editor.revoke();
        }
    }

    /// Whether the editor is visible now.
    pub fn config_visible(&self) -> bool {
        self.editor.visible.load(Ordering::Acquire)
    }

    /// Forgets a previewed legacy assignment, so its confirmation must be previewed again, and
    /// fails an assignment or settings write still waiting for the store's lock. The host calls
    /// it when the shell that saw the preview is gone.
    pub fn clear_pending_assignment(&self) {
        if let Some(route) = self
            .editor
            .route
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .as_mut()
        {
            route.assignment_previewed = false;
        }
        self.editor.revoke();
    }

    /// Whether a previewed legacy assignment awaits its confirmation.
    pub fn assignment_pending(&self) -> bool {
        self.editor
            .route
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .as_ref()
            .is_some_and(|route| route.assignment_previewed)
    }

    /// Enables native settings edits at the same store as this bridge's loader.
    pub fn with_config_file(mut self, path: PathBuf) -> Self {
        self.editor.path = Some(path);
        self
    }

    /// Takes the owner and project from the desktop context, never from a guest-supplied path.
    pub fn set_config_context(&self, owner: &str, project: Option<&str>, root: Option<&Path>) {
        let mut bound = self
            .editor
            .route
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let project = project
            .filter(|s| !s.trim().is_empty())
            .unwrap_or(DEFAULT_PROJECT_KEY);
        if let Some(route) = bound
            .as_mut()
            .filter(|r| r.owner.as_ref() == owner && r.project == project)
        {
            route.root = root.map(Path::to_owned);
        } else {
            self.editor.revoke();
            *bound = Some(Route {
                assignment_previewed: false,
                owner: owner.into(),
                project: project.into(),
                root: root.map(Path::to_owned),
            });
        }
    }

    fn authority(&self, needs_visible: bool) -> Option<Authority> {
        let route = self
            .editor
            .route
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let route = route.as_ref()?;
        Some(Authority {
            editor: self.editor.clone(),
            epoch: self.editor.authority.load(Ordering::Acquire),
            owner: Arc::clone(&route.owner),
            project: route.project.clone(),
            needs_visible,
        })
    }

    pub(super) fn assign_legacy(&self, scope: ConfigScope, confirm: bool) -> Result<Value, String> {
        let path = self
            .editor
            .path
            .clone()
            .ok_or("Saved-server store unavailable.")?;
        // The route lock is never held across the store's file lock: a writer in another process
        // must not stall a revocation here.
        let (authority, env, raw, previewed) = {
            let mut bound = self
                .editor
                .route
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            let route = bound
                .as_mut()
                .filter(|r| r.owner.as_ref() == scope.owner_key && r.project == scope.project_key)
                .ok_or("The MCP panel context changed.")?;
            let (env, raw) = route
                .project
                .split_once(':')
                .filter(|(env, raw)| {
                    !env.is_empty()
                        && !raw.is_empty()
                        && route
                            .owner
                            .split_once(':')
                            .is_some_and(|(owner_env, _)| owner_env == *env)
                })
                .ok_or("No environment-scoped project is bound.")?;
            let (env, raw) = (env.to_owned(), raw.to_owned());
            let previewed = confirm && std::mem::take(&mut route.assignment_previewed);
            let authority = Authority {
                editor: self.editor.clone(),
                epoch: self.editor.authority.load(Ordering::Acquire),
                owner: Arc::clone(&route.owner),
                project: route.project.clone(),
                needs_visible: false,
            };
            (authority, env, raw, previewed)
        };
        if confirm {
            if !previewed {
                return Err("Preview the assignment before confirming.".into());
            }
            let cancelled = || !authority.holds();
            McpServerStore::transact_file_with(
                &path,
                &authority.project,
                StoreLockWait {
                    timeout: STORE_LOCK_TIMEOUT,
                    cancelled: &cancelled,
                },
                |store, key| {
                    authority.check()?;
                    store
                        .assign_legacy_project(&env, &raw, key)?
                        .then_some(())
                        .ok_or_else(|| "No legacy servers available.".into())
                },
            )?;
            return Ok(json!({"assigned": true}));
        }
        let count = McpServerStore::load_from_file(&path)?
            .unclaimed_legacy_project(&env, &raw, &authority.project)
            .unwrap_or_default();
        let mut bound = self
            .editor
            .route
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let route = bound
            .as_mut()
            .filter(|_| authority.editor.authority.load(Ordering::Acquire) == authority.epoch)
            .filter(|r| r.owner == authority.owner && r.project == authority.project)
            .ok_or("The MCP panel context changed.")?;
        route.assignment_previewed = count > 0;
        Ok(json!({"count": count, "environment": env, "project": raw, "assigned": false}))
    }

    pub(super) async fn configure(
        &self,
        scope: ConfigScope,
        change: Option<Change>,
    ) -> McpBridgeReply {
        let key = scope.project_key.clone();
        let (snapshot, retire) = match self.edit_snapshot(scope, change) {
            Ok(snapshot) => snapshot,
            Err(error) => return McpBridgeReply::failed(error, 0.0),
        };
        if let Some(id) = retire {
            self.end(&key, &id).await;
        }
        McpBridgeReply::ok(snapshot, 0.0)
    }

    fn edit_snapshot(
        &self,
        scope: ConfigScope,
        change: Option<Change>,
    ) -> Result<(Value, Option<String>), String> {
        // A copy of the route: its lock is never held across the store's file lock.
        let route = {
            let route = self
                .editor
                .route
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            let route = route
                .as_ref()
                .filter(|r| r.owner.as_ref() == scope.owner_key && r.project == scope.project_key)
                .ok_or("The panel context changed. Reload the server settings.")?;
            Route {
                assignment_previewed: false,
                owner: Arc::clone(&route.owner),
                project: route.project.clone(),
                root: route.root.clone(),
            }
        };
        if change.is_some() && !self.editor.visible.load(Ordering::Acquire) {
            return Err("Open the MCP panel before editing its settings.".into());
        }
        let authority = self
            .authority(change.is_some())
            .filter(|a| a.owner == route.owner && a.project == route.project)
            .ok_or("The panel context changed. Reload the server settings.")?;
        let path = self
            .editor
            .path
            .as_deref()
            .ok_or("The saved-server store is unavailable.")?;
        let mut available = route
            .root
            .as_deref()
            .map(project_mcp_servers)
            .unwrap_or_default();
        let (store, retire) = if let Some(change) = change {
            let imports = if matches!(change, Change::Import { .. }) {
                available.clone()
            } else {
                Vec::new()
            };
            let check = authority.clone();
            let cancelled = || !authority.holds();
            McpServerStore::transact_file_with(
                path,
                &route.project,
                StoreLockWait {
                    timeout: STORE_LOCK_TIMEOUT,
                    cancelled: &cancelled,
                },
                move |store, key| {
                    // Checked under the lock, before anything is written.
                    check.check()?;
                    let project = store.project_mut(key);
                    let id = change.existing_id().map(str::to_owned);
                    let settings = |project: &McpProjectServers| {
                        id.as_ref()
                            .and_then(|id| project.servers.iter().find(|row| &row.id == id))
                            .map(|d| {
                                crate::servers::to_desktop_mcp_server(d, None)
                                    .map(|s| crate::servers::effective_server_fingerprint(&s))
                            })
                    };
                    let before = settings(project);
                    change.apply(project, imports)?;
                    Ok(if before != settings(project) {
                        id
                    } else {
                        None
                    })
                },
            )
            .map_err(|e| {
                if e.starts_with("could not ") {
                    "Could not save the MCP server settings.".to_owned()
                } else {
                    e
                }
            })?
        } else {
            (
                McpServerStore::load_from_file(path)
                    .map_err(|_| "Could not read the MCP server settings.")?,
                None,
            )
        };
        let drafts = store
            .project(&route.project)
            .map_or(&[][..], |p| p.servers.as_slice());
        let servers: Vec<_> = self
            .servers(
                &store,
                &route.project,
                Some(&route.owner),
                Some(route.root.as_deref().and_then(Path::to_str)),
            )
            .into_iter()
            .zip(drafts)
            .map(|(public, d)| {
                let private = super::secrets(d);
                let display = |text: &str| {
                    private
                        .apply(text)
                        .unwrap_or_else(|| super::REDACTED.into())
                };
                let rows = |rows: &[McpRow]| {
                    rows.iter()
                        .map(|r| {
                            json!({
                                "id":r.id, "name":display(&r.name),
                                "enabled":r.enabled, "hasValue":!r.value.is_empty()
                            })
                        })
                        .collect::<Vec<_>>()
                };
                let mut row = json!(public);
                row["name"] = json!(display(&d.name));
                row["cwd"] = json!(display(&d.cwd));
                row["headers"] = json!(rows(&d.headers));
                row["env"] = json!(rows(&d.env));
                row
            })
            .collect();
        available.retain(|d| !drafts.iter().any(|saved| saved.id == d.id));
        let imports: Vec<_> = available
            .iter()
            .map(|d| json!({"id":d.id,"name":d.name,"transport":d.transport}))
            .collect();
        Ok((json!({"servers":servers,"imports":imports}), retire))
    }
}
