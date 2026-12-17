//! The Claude provider: runs Claude through the official Claude Agent SDK in a small Node
//! SDK host (`helpers/sdk-host`), as the T3 server does, and implements
//! [`conn_provider::Provider`].
//!
//! - [`helper`]: the shared helper process and its JSON-lines protocol.
//! - [`launch`]: the `query()` option object and environment, as `ClaudeAdapterV2` builds them.
//! - [`protocol`]: typed SDK messages with a raw-JSON fallback.
//! - [`mapper`]: SDK messages → `ProviderEvent`s and callback answers (pure, replay-tested).
//! - [`session`]: the `Session` implementation. The helper child and ids come from
//!   `conn-provider-support`.
//!
//! Reference behaviour: `ClaudeAdapterV2.ts` in `apps/server/src/orchestration-v2/Adapters`.
//! See `README.md` in this crate for the event mapping and its known differences.

pub mod attachments;
mod auto_memory_rollback;
pub mod catalog;
pub mod helper;
pub mod launch;
pub mod launch_args;
pub mod mapper;
pub mod ordered;
pub mod protocol;
pub mod session;
mod skills;
pub mod status;
mod tail;
pub mod text_generation;
mod transcript;

/// Locks a std mutex. A poisoned lock means a thread panicked while it held the lock: a bug.
/// With `panic = "abort"` a release build stops at the panic itself.
pub(crate) fn lock<T>(mutex: &std::sync::Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().expect("conn-provider-claude lock poisoned")
}

#[cfg(test)]
mod folder_cwd;
#[cfg(test)]
mod interrupt_tests;
#[cfg(test)]
mod live_tests;
#[cfg(test)]
mod replay_tests;
#[cfg(test)]
pub(crate) mod testdata;

use conn_contract::{ProviderCapabilities, ProviderInstanceId, from_json};
use conn_provider::{
    BoxFuture, OpenSessionInput, OpenedSession, Provider, ProviderError, ProviderResult,
};
use serde_json::{Value, json};
use tokio::sync::mpsc;

pub use conn_provider_support::ids;
pub use helper::{Helper, HelperCommand};
pub use launch::ClaudeConfig;
pub use session::ClaudeSession;

/// The contract's `ProviderDriverKind` for Claude.
pub const DRIVER: &str = "claudeAgent";

pub struct ClaudeProvider {
    instance_id: ProviderInstanceId,
    config: ClaudeConfig,
    /// One SDK host for all sessions; it runs only while a query is open.
    helper: Helper,
    /// The entry the last status probe built; `None` before the first one.
    status: std::sync::Mutex<Option<Value>>,
    applied_titles: session::AppliedTitles,
    model_ledgers: session::ModelLedgers,
    missing_sessions: session::MissingSessions,
    text_only_models: text_generation::TextOnlyModels,
}

impl std::fmt::Debug for ClaudeProvider {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ClaudeProvider")
            .field("instance_id", &self.instance_id)
            .finish_non_exhaustive()
    }
}

impl ClaudeProvider {
    pub fn new(instance_id: ProviderInstanceId, config: ClaudeConfig) -> Self {
        let helper = helper::claude_host(config.helper.clone(), instance_id.as_str());
        Self {
            instance_id,
            config,
            helper,
            status: std::sync::Mutex::new(None),
            applied_titles: Default::default(),
            model_ledgers: Default::default(),
            missing_sessions: Default::default(),
            text_only_models: Default::default(),
        }
    }

    /// The provider for one `providerInstances` entry (`None`: the default instance with no
    /// entry), over the server's base configuration. Until the first status probe its entry
    /// is T3's pending snapshot for these settings (`makePendingClaudeProvider` with
    /// `withInstanceIdentity`), disabled when the instance is.
    ///
    /// `helper` is the server's one SDK host; this instance's messages carry its id.
    pub fn for_instance(
        instance_id: ProviderInstanceId,
        base: ClaudeConfig,
        entry: Option<&Value>,
        helper: &Helper,
    ) -> Self {
        let config = base.with_instance(entry);
        let settings = status::StatusSettings::from_instance(entry);
        let pending = pending_entry_for(
            instance_id.as_str(),
            &settings,
            &config,
            &conn_support::time::now_iso(),
        );
        let helper = helper.for_instance(instance_id.as_str());
        Self {
            instance_id,
            config,
            helper,
            status: std::sync::Mutex::new(Some(pending)),
            applied_titles: Default::default(),
            model_ledgers: Default::default(),
            missing_sessions: Default::default(),
            text_only_models: Default::default(),
        }
    }

    /// The instance settings for the status probe: the stored `providerInstances` entry, and
    /// this provider's own launch configuration where the entry says nothing.
    fn status_settings(&self, instance: Option<&Value>) -> status::StatusSettings {
        let mut settings = status::StatusSettings::from_instance(instance);
        let config = instance.and_then(|i| i.get("config"));
        if config
            .and_then(|c| c["binaryPath"].as_str())
            .is_none_or(|b| b.trim().is_empty())
        {
            settings.binary_path = self.config.binary.to_string_lossy().into_owned();
        }
        if settings.home_path.is_empty()
            && let Some(home) = &self.config.home_path
        {
            settings.home_path = home.to_string_lossy().into_owned();
        }
        if config.and_then(|c| c.get("customModels")).is_none() {
            settings.custom_models = self.config.custom_models.clone();
        }
        if settings.environment.is_empty() {
            settings.environment = self.config.instance_env.clone();
        }
        settings
    }

    pub fn config(&self) -> &ClaudeConfig {
        &self.config
    }

    pub fn helper(&self) -> &Helper {
        &self.helper
    }
}

impl Provider for ClaudeProvider {
    fn instance_id(&self) -> &ProviderInstanceId {
        &self.instance_id
    }

    fn driver(&self) -> &str {
        DRIVER
    }

    fn capabilities(&self) -> BoxFuture<'_, ProviderResult<ProviderCapabilities>> {
        Box::pin(async {
            from_json(capabilities()).map_err(|e| ProviderError::Protocol {
                detail: e.to_string(),
            })
        })
    }

    /// A Claude selection takes effect at the next turn (`turnScopedSelectionTransition`).
    /// Refused here, before the thread stores it, in this order:
    /// - a model the instance's last status names as needing a newer Claude Code (the turn
    ///   would fail); only on a change of model;
    /// - an explicit effort the chosen model does not offer in the catalog (the turn would run
    ///   at the model's default instead);
    /// - an explicit ranked effort the instance's last status no longer offers for the model,
    ///   because a settings ceiling removed it from the advertised choices.
    fn plan_selection_transition(
        &self,
        input: &conn_provider::SelectionTransitionInput,
    ) -> conn_provider::SelectionTransitionPlan {
        let target = conn_contract::to_json(&input.target);
        // One status snapshot for every decision of this plan.
        let status = lock(&self.status);
        // Only a change of model is checked: an effort change keeps the thread's model.
        let model_changes = conn_contract::to_json(&input.current)["model"] != target["model"];
        let update_required = if model_changes {
            status.as_ref().and_then(|entry| {
                update_required_refusal(self.instance_id.as_str(), entry, &target["model"])
            })
        } else {
            None
        };
        let refusal = update_required
            .or_else(|| {
                self.config
                    .custom_models
                    .unsupported_effort(&target, &self.config.model_manifest)
            })
            .or_else(|| {
                status.as_ref().and_then(|entry| {
                    capped_effort_refusal(self.instance_id.as_str(), entry, &target)
                })
            });
        match refusal {
            Some(reason) => conn_provider::SelectionTransitionPlan::Reject { reason },
            None => conn_provider::SelectionTransitionPlan::ApplyOnNextTurn,
        }
    }

    fn server_provider_entry(&self, checked_at: &str) -> Option<Value> {
        let probed = lock(&self.status).clone();
        Some(probed.unwrap_or_else(|| pending_entry(self.instance_id.as_str(), checked_at)))
    }

    fn refresh_workspace(&self, cwd: String) -> BoxFuture<'_, ()> {
        Box::pin(async move {
            let discovered = skills::list(self.config.clone(), Some(cwd.clone())).await;
            let now = conn_support::time::iso_from_ms(conn_support::time::now_ms());
            let mut status = lock(&self.status);
            let entry =
                status.get_or_insert_with(|| pending_entry(self.instance_id.as_str(), &now));
            let commands = entry["slashCommands"].clone();
            if !entry["workspaceSnapshots"].is_array() {
                entry["workspaceSnapshots"] = json!([]);
            }
            if let Some(snapshots) = entry["workspaceSnapshots"].as_array_mut() {
                snapshots.retain(|snapshot| snapshot["cwd"] != cwd);
                if snapshots.len() >= 64 {
                    snapshots.remove(0);
                }
                snapshots.push(
                    json!({"cwd":cwd,"checkedAt":now,"slashCommands":commands,"skills":discovered}),
                );
            }
        })
    }

    /// `ClaudeTextGeneration`: the `claude` CLI directly, outside any session and the SDK
    /// host (see [`text_generation`]).
    fn generate_text(
        &self,
        request: conn_provider::TextGenerationRequest,
    ) -> BoxFuture<'_, ProviderResult<Value>> {
        Box::pin(async move {
            let config_dir = launch::config_dir(&self.config, &serde_json::Map::new());
            let entrypoint =
                tokio::task::spawn_blocking(move || launch::settings_entrypoint(&config_dir))
                    .await
                    .unwrap_or_default();
            let env = launch::process_environment(
                &self.config,
                conn_support::login_env::child_env(),
                entrypoint,
            );
            let managed = tokio::task::spawn_blocking(status::managed_mcp_config)
                .await
                .unwrap_or(false);
            let program = self.config.binary.to_string_lossy().into_owned();
            text_generation::generate(
                &program,
                &env,
                &self.config,
                &self.text_only_models,
                managed,
                request,
            )
            .await
        })
    }

    /// `checkClaudeProviderStatus` with this instance's settings: `claude --version`, then
    /// the capabilities probe in the SDK host (which starts for it and stops again).
    fn refresh_status(&self, instance: Option<Value>) -> BoxFuture<'_, ()> {
        Box::pin(async move {
            let settings = self.status_settings(instance.as_ref());
            // A disabled instance spawns nothing, so its entry is built even with the probe off.
            // With the probe off the entry stays pending, with the current catalog's models.
            if !self.config.status_probe && settings.enabled {
                let now = i64::try_from(conn_support::time::now_ms()).unwrap_or(i64::MAX);
                if let Some(entry) = lock(&self.status).as_mut() {
                    entry["models"] = Value::Array(catalog::current_provider_models(
                        &self.config.model_manifest,
                        now,
                    ));
                }
                return;
            }
            let config_dir = launch::config_dir(
                &ClaudeConfig {
                    home_path: (!settings.home_path.is_empty())
                        .then(|| launch::expand_home(&settings.home_path)),
                    ..ClaudeConfig::default()
                },
                &serde_json::Map::new(),
            );
            // Claude's user and managed settings: only the entrypoint and the API base URL.
            let (entrypoint, base_url) = tokio::task::spawn_blocking(move || {
                (
                    launch::settings_entrypoint(&config_dir),
                    launch::settings_env_value(&config_dir, "ANTHROPIC_BASE_URL"),
                )
            })
            .await
            .unwrap_or_default();
            let input = status::ProbeInput {
                instance_id: self.instance_id.as_str(),
                settings: &settings,
                host_env: conn_support::login_env::child_env(),
                settings_entrypoint: entrypoint,
                settings_base_url: base_url,
                cwd: self.config.status_cwd.clone(),
                checked_at: conn_support::time::now_iso(),
                manifest: &self.config.model_manifest,
            };
            let helper = &self.helper;
            let mut entry = status::check(input, |options, extra, timeout| async move {
                helper
                    .function("probeCapabilities", json!([options, extra]), None, timeout)
                    .await
                    .map_err(|e| e.to_string())
            })
            .await;
            if settings.enabled {
                entry["skills"] = json!(skills::list(self.config.clone(), None).await);
            }
            let mut status = lock(&self.status);
            if let Some(workspaces) = status.as_ref().and_then(|s| s.get("workspaceSnapshots")) {
                entry["workspaceSnapshots"] = workspaces.clone();
            }
            *status = Some(entry);
        })
    }

    fn set_client_presence(&self, present: bool) {
        self.helper.set_client_presence(present);
    }

    fn open_session(
        &self,
        input: OpenSessionInput,
    ) -> BoxFuture<'_, ProviderResult<OpenedSession>> {
        Box::pin(async move {
            let (tx, events) = mpsc::channel(session::EVENT_CAPACITY);
            let now = ids::Env::now(&mut ids::SystemEnv);
            let model = conn_contract::to_json(&input.model_selection)["model"].clone();
            let provider_session = json!({
                "id": input.provider_session_id.as_str(),
                "driver": DRIVER,
                "providerInstanceId": self.instance_id.as_str(),
                "status": "ready",
                "cwd": input.runtime_policy.cwd,
                "model": model,
                "capabilities": capabilities(),
                "createdAt": now,
                "updatedAt": now,
                "lastError": null,
            });
            let provider_session =
                from_json(provider_session).map_err(|e| ProviderError::Protocol {
                    detail: e.to_string(),
                })?;
            let session = ClaudeSession::open_with_ledgers(
                input.provider_session_id,
                self.instance_id.as_str(),
                self.config.clone(),
                self.helper.clone(),
                tx,
                input.mcp_servers,
                self.applied_titles.clone(),
                self.model_ledgers.clone(),
                self.missing_sessions.clone(),
            );
            Ok(OpenedSession {
                session: Box::new(session),
                events,
                provider_session,
                // `backgroundTasksEndWithProcess: true` in ClaudeAdapterV2.
                background_tasks_end_with_process: true,
            })
        })
    }
}

/// `ClaudeProviderCapabilitiesV2`, with what this crate does not do switched off: system,
/// developer and summary context, queued messages, dynamic tool callbacks, nested checkpoint
/// scopes. Provider switches carry the history inline (the engine's `provider_handoff.rs`).
pub fn capabilities() -> Value {
    json!({
        "sessions": {
            "supportsMultipleProviderThreadsPerSession": false,
            "supportsModelSwitchInSession": true,
            "supportsProviderSwitchingViaHandoff": true,
            "supportsRuntimeModeSwitchInSession": false,
            "pendingRequestsSurviveRestart": false,
        },
        "threads": {
            "canCreateEmptyThread": true,
            "canReadThreadSnapshot": false,
            "canRollbackThread": true,
            "canForkThread": true,
            "canForkFromTurn": true,
            "canForkFromSubagentThread": false,
            "exposesNativeThreadId": true,
        },
        "turns": {
            "exposesNativeTurnId": false,
            "emitsTurnStarted": true,
            "emitsTurnCompleted": true,
            "supportsInterrupt": true,
            "supportsNativeResume": true,
            "supportsActiveSteering": true,
            "activeSteeringInterruptsTools": false,
            // A "next" steer waits in Claude Code until the compaction ends, then joins the same turn.
            "activeSteeringDuringCompaction": true,
            "supportsSteeringByInterruptRestart": false,
            "supportsQueuedMessages": false,
            "terminalStatusQuality": "strong",
        },
        "streaming": {
            "streamsAssistantText": true,
            "streamsReasoning": true,
            "streamsToolOutput": false,
            "streamsPlanText": false,
            "emitsMessageCompleted": true,
        },
        "tools": {
            "exposesToolItemIds": true,
            "emitsToolStarted": true,
            "emitsToolCompleted": true,
            "emitsToolOutput": true,
            "supportsMcpTools": true,
            "supportsDynamicToolCallbacks": false,
        },
        "approvals": {
            "supportsCommandApproval": true,
            "supportsFileReadApproval": true,
            "supportsFileChangeApproval": true,
            "supportsApplyPatchApproval": false,
            "approvalsHaveNativeRequestIds": true,
            "approvalCallbacksAreLiveOnly": true,
            "approvalsCanOriginateFromSubagents": false,
        },
        "planning": {
            "emitsPlanUpdated": true,
            "emitsTodoList": true,
            "emitsProposedPlan": true,
            "supportsStructuredQuestions": true,
            "planDeltasHaveItemIds": false,
        },
        "subagents": {
            "supportsSubagents": true,
            "exposesSubagentThreadIds": false,
            "emitsSubagentLifecycle": true,
            "canWaitForSubagents": false,
            "canCloseSubagents": false,
            "canForkSubagentThread": false,
        },
        "context": {
            "acceptsSystemContext": false,
            "acceptsDeveloperContext": false,
            "acceptsSyntheticUserContext": true,
            "canGenerateSummaries": false,
            "canConsumeHandoffSummaries": true,
            "supportsDeltaHandoff": true,
            "supportsFullThreadHandoff": true,
            "maxRecommendedHandoffChars": null,
        },
        "checkpointing": {
            "appCanCheckpointFilesystem": true,
            "supportsNestedCheckpointScopes": false,
            "providerCanRollbackConversation": true,
            "providerRollbackReturnsSnapshot": true,
            "providerCanReadConversationSnapshot": false,
        },
        "identity": {
            "nativeThreadIds": "strong",
            "nativeTurnIds": "weak",
            "nativeItemIds": "strong",
            "nativeRequestIds": "strong",
        },
        "runtimePolicy": {"enforcement": "native"},
    })
}

/// `makePendingClaudeProvider`: the entry before the first status probe finished.
pub fn pending_entry(instance_id: &str, checked_at: &str) -> Value {
    json!({
        "displayName": "Claude",
        "showInteractionModeToggle": true,
        "reportsContextWindow": true,
        "enabled": true,
        "installed": false,
        "version": null,
        "status": "warning",
        "auth": {"status": "unknown"},
        "setup": {"canAuthenticate": false, "canInstall": false},
        "checkedAt": checked_at,
        "message": "Claude provider status has not been checked in this session yet.",
        "models": catalog::provider_models(),
        "slashCommands": [],
        "skills": [],
        "instanceId": instance_id,
        "driver": DRIVER,
        "continuation": {"groupKey": format!(
            "claude:home:{}",
            launch::config_dir(&ClaudeConfig::default(), &serde_json::Map::new()).to_string_lossy()
        )},
    })
}

/// [`pending_entry`] for an instance's settings: its config folder as the continuation
/// group, `displayName` and `accentColor` when set, and T3's disabled snapshot when off.
pub fn pending_entry_for(
    instance_id: &str,
    settings: &status::StatusSettings,
    config: &ClaudeConfig,
    checked_at: &str,
) -> Value {
    let mut entry = pending_entry(instance_id, checked_at);
    let now = conn_support::time::millis_from_iso(checked_at).unwrap_or(0);
    entry["models"] = Value::Array(settings.custom_models.display(
        catalog::current_provider_models(&config.model_manifest, now),
    ));
    let env = launch::query_env(
        config,
        "",
        false,
        conn_support::login_env::child_env(),
        None,
    );
    entry["continuation"] = json!({"groupKey": format!(
        "claude:home:{}",
        launch::config_dir(config, &env).to_string_lossy()
    )});
    if !settings.enabled {
        entry["enabled"] = json!(false);
        entry["status"] = json!("disabled");
        entry["message"] = json!("Claude is disabled in Conn settings.");
    }
    if let Some(name) = &settings.display_name {
        entry["displayName"] = json!(name);
    }
    if let Some(color) = &settings.accent_color {
        entry["accentColor"] = json!(color);
    }
    entry
}

/// The refusal for a switch to `model` when the instance's status entry gives explicit
/// evidence that its Claude Code is too old for it: no exact `models` entry for the slug, and
/// every exact `updateRequiredModels` entry for it names the same nonblank `minVersion`.
/// Anything less (an alias, an unlisted model, missing, blank or conflicting minimums, an
/// entry without the list) is not refused here. Versions are not compared: the status probe
/// did that.
fn update_required_refusal(instance_id: &str, entry: &Value, model: &Value) -> Option<String> {
    let slug = model.as_str().filter(|s| !s.trim().is_empty())?;
    let listed = |key: &str| {
        entry[key]
            .as_array()
            .map_or(&[][..], Vec::as_slice)
            .iter()
            .filter(move |m| m["slug"].as_str() == Some(slug))
    };
    if listed("models").next().is_some() {
        return None;
    }
    let mut minimum = None;
    for required in listed("updateRequiredModels") {
        let min = required["minVersion"]
            .as_str()
            .map(str::trim)
            .filter(|m| !m.is_empty())?;
        if minimum.is_some_and(|known| known != min) {
            return None;
        }
        minimum = Some(min);
    }
    let minimum = minimum?;
    let installed = entry["version"]
        .as_str()
        .map(str::trim)
        .filter(|v| !v.is_empty())
        .map(|v| format!(" This instance reports Claude Code {v}."))
        .unwrap_or_default();
    Some(format!(
        "Claude instance `{instance_id}` cannot switch to model `{slug}`: it requires Claude Code \
         {minimum} or newer.{installed} Update Claude Code for this instance (for example with \
         `claude update`) and refresh its provider status, or choose a model the instance lists \
         as available. The current selection is unchanged."
    ))
}

/// The refusal for an explicit ranked effort that the instance's status entry does not
/// advertise for the target model, for example because a `maxEffortLevel` ceiling removed it.
/// Only clear evidence counts: exactly one `models` entry with the target's exact slug, exactly
/// one `effort` descriptor on it, a `select` whose options all have string ids, and at least
/// one ranked choice among them. Anything else (an omitted, blank or prompt effort, an alias,
/// an unlisted model, a missing, empty, duplicated or malformed selector) is not refused here.
/// The request is never clamped or replaced.
fn capped_effort_refusal(instance_id: &str, entry: &Value, target: &Value) -> Option<String> {
    let effort = target["options"]
        .as_array()?
        .iter()
        .find(|o| o["id"] == "effort")?["value"]
        .as_str()
        .map(str::trim)
        .filter(|e| !e.is_empty())?;
    status::effort_rank(effort)?;
    let slug = target["model"].as_str()?;
    let mut listed = entry["models"]
        .as_array()?
        .iter()
        .filter(|m| m["slug"].as_str() == Some(slug));
    let model = listed.next()?;
    if listed.next().is_some() {
        return None;
    }
    let mut selectors = model["capabilities"]["optionDescriptors"]
        .as_array()?
        .iter()
        .filter(|d| d["id"] == "effort");
    let selector = selectors.next()?;
    if selectors.next().is_some() || selector["type"] != "select" {
        return None;
    }
    let choices: Vec<&str> = selector["options"]
        .as_array()?
        .iter()
        .map(|o| o["id"].as_str())
        .collect::<Option<_>>()?;
    let ranked: Vec<&str> = choices
        .into_iter()
        .filter(|c| status::effort_rank(c).is_some())
        .collect();
    if ranked.is_empty() || ranked.contains(&effort) {
        return None;
    }
    Some(format!(
        "Claude instance `{instance_id}` does not currently offer effort `{effort}` for model \
         `{slug}`. Its current effort choices for this model are: {}. Choose one of them, or \
         raise the effort limit in this instance's Claude settings and refresh its provider \
         status. The current selection is unchanged.",
        ranked.join(", ")
    ))
}

/// The `ServerProvider` entry (`packages/contracts/src/server.ts`) a client needs to offer
/// Claude in its model picker and enable Send: enabled, installed, `status: "ready"`.
/// It belongs in `ServerConfig.providers`, which `subscribeServerConfig` delivers.
pub fn server_provider_entry(instance_id: &str, checked_at: &str) -> Value {
    json!({
        "instanceId": instance_id,
        "driver": DRIVER,
        "displayName": "Claude",
        "enabled": true,
        "installed": true,
        "version": null,
        "status": "ready",
        "auth": {"status": "unknown"},
        "checkedAt": checked_at,
        // T3 filters its catalog by the CLI's version; this server offers every model in it.
        "models": catalog::provider_models(),
        "slashCommands": [],
        "skills": [],
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn registers_as_a_dyn_provider() {
        let provider: Box<dyn Provider> = Box::new(ClaudeProvider::new(
            "claudeAgent".into(),
            ClaudeConfig::default(),
        ));
        assert_eq!(provider.driver(), DRIVER);
        assert_eq!(provider.instance_id().as_str(), "claudeAgent");
    }

    /// The picker offers what the T3 server offers: every model of its bundled catalog, with
    /// the option descriptors that give the effort menu, and the legacy models.
    #[test]
    fn the_provider_entry_offers_t3s_catalog_models() {
        let entry = server_provider_entry("claudeAgent", "2026-11-14T00:00:00.000Z");
        let models = entry["models"].as_array().expect("models is a list");
        let slugs: Vec<&str> = models.iter().filter_map(|m| m["slug"].as_str()).collect();
        assert!(slugs.contains(&"claude-haiku-5-5"), "{slugs:?}");
        assert!(
            slugs.contains(&"claude-haiku-4-5"),
            "the legacy Haiku is offered: {slugs:?}"
        );
        let haiku = models
            .iter()
            .find(|m| m["slug"] == "claude-haiku-5-5")
            .expect("Haiku 5.5 is listed");
        assert_eq!(haiku["name"], "Claude Haiku 5.5");
        assert_eq!(haiku["isCustom"], false);
        let effort = haiku["capabilities"]["optionDescriptors"]
            .as_array()
            .and_then(|d| d.iter().find(|d| d["id"] == "effort"))
            .expect("Haiku 5.5 has an effort selector");
        assert_eq!(effort["type"], "select");
        let decoded: Result<conn_contract::ServerProvidersItemItem, _> =
            conn_contract::from_json(entry);
        assert!(
            decoded.is_ok(),
            "the entry decodes as a ServerProvider: {decoded:?}"
        );
    }

    /// A configured instance with the status probe off: the bundled catalog, no process.
    fn probe_free_provider(instance: &str, entry: Option<&Value>) -> ClaudeProvider {
        let config = ClaudeConfig {
            status_probe: false,
            ..ClaudeConfig::default()
        };
        let host = helper::claude_host(config.helper.clone(), DRIVER);
        ClaudeProvider::for_instance(instance.into(), config, entry, &host)
    }

    /// The effort choices the instance's entry offers for `slug`.
    fn offered_efforts(provider: &ClaudeProvider, slug: &str) -> Vec<String> {
        let entry = provider
            .server_provider_entry("2026-11-23T00:00:00.000Z")
            .unwrap();
        let model = entry["models"]
            .as_array()
            .unwrap()
            .iter()
            .find(|m| m["slug"] == slug)
            .cloned()
            .unwrap_or_else(|| panic!("{slug} is listed"));
        model["capabilities"]["optionDescriptors"]
            .as_array()
            .unwrap()
            .iter()
            .find(|d| d["id"] == "effort")
            .and_then(|d| d["options"].as_array())
            .map(|options| {
                options
                    .iter()
                    .filter_map(|o| o["id"].as_str().map(str::to_owned))
                    .collect()
            })
            .unwrap_or_default()
    }

    /// A change of the next turn's model or effort on an existing session of one instance.
    /// Claude has no other transition than the next turn, so it refuses only an explicit
    /// effort the chosen model does not offer, before the thread stores it.
    #[test]
    fn rejects_unsupported_claude_effort_on_correction() {
        use conn_provider::{SelectionTransitionInput, SelectionTransitionPlan};
        const INSTANCE: &str = "claude_work";
        let entry = json!({"driver": "claudeAgent", "config": {"customModels": [
            "local-free",
            {"slug": "max-only", "name": "Max Only", "capabilities": {"optionDescriptors": [
                {"id": "effort", "label": "Reasoning", "type": "select",
                    "options": [{"id": "max", "label": "Max", "isDefault": true}]}]}}]}});
        let provider = probe_free_provider(INSTANCE, Some(&entry));
        assert_eq!(provider.instance_id().as_str(), INSTANCE);

        // The fixture's choices are model-specific.
        let opus = offered_efforts(&provider, "claude-opus-5-5");
        let sonnet = offered_efforts(&provider, "claude-sonnet-4-6");
        for effort in ["medium", "high", "xhigh", "ultrathink"] {
            assert!(opus.iter().any(|e| e == effort), "{effort}: {opus:?}");
        }
        assert!(!opus.iter().any(|e| e == "minimal"), "{opus:?}");
        assert!(sonnet.iter().any(|e| e == "high"), "{sonnet:?}");
        assert!(!sonnet.iter().any(|e| e == "xhigh"), "{sonnet:?}");

        let selection = |model: &str, options: Value| -> conn_contract::ModelSelection {
            from_json(json!({"instanceId": INSTANCE, "model": model, "options": options})).unwrap()
        };
        let effort = |value: &str| json!([{"id": "effort", "value": value}]);
        let plan = |current: &conn_contract::ModelSelection,
                    target: conn_contract::ModelSelection| {
            provider.plan_selection_transition(&SelectionTransitionInput {
                current: current.clone(),
                target,
                session_capabilities: capabilities(),
            })
        };
        let high = selection("claude-opus-5-5", effort("high"));

        // The refused correction names the model, the value and what the caller can choose.
        let refused = plan(&high, selection("claude-opus-5-5", effort("minimal")));
        let SelectionTransitionPlan::Reject { reason } = &refused else {
            panic!("an unsupported effort is refused, not saved: {refused:?}");
        };
        assert!(reason.contains("claude-opus-5-5"), "{reason}");
        assert!(reason.contains("minimal"), "{reason}");
        assert!(reason.contains("medium"), "{reason}");

        // A supported correction against the same stored selection takes the next turn.
        assert_eq!(
            plan(&high, selection("claude-opus-5-5", effort("medium"))),
            SelectionTransitionPlan::ApplyOnNextTurn
        );
        let medium = selection("claude-opus-5-5", effort("medium"));
        assert_eq!(
            plan(&medium, selection("claude-opus-5-5", effort("high"))),
            SelectionTransitionPlan::ApplyOnNextTurn
        );

        // Model-specific: xhigh is Opus 5.5's, not Sonnet 4.6's.
        assert_eq!(
            plan(&high, selection("claude-opus-5-5", effort("xhigh"))),
            SelectionTransitionPlan::ApplyOnNextTurn
        );
        let refused = plan(&high, selection("claude-sonnet-4-6", effort("xhigh")));
        let SelectionTransitionPlan::Reject { reason } = &refused else {
            panic!("Sonnet 4.6 has no xhigh: {refused:?}");
        };
        assert!(reason.contains("claude-sonnet-4-6"), "{reason}");
        assert!(reason.contains("xhigh"), "{reason}");
        assert!(reason.contains("high"), "{reason}");

        // A recognized alias resolves to its catalog model.
        assert_eq!(
            plan(&high, selection("opus", effort("high"))),
            SelectionTransitionPlan::ApplyOnNextTurn
        );
        let refused = plan(&high, selection("opus", effort("minimal")));
        assert!(
            matches!(&refused, SelectionTransitionPlan::Reject { reason }
                if reason.contains("opus") && reason.contains("claude-opus-5-5")),
            "{refused:?}"
        );

        // Omitted effort, the prompt-injected ultrathink and Ultracode keep their behavior.
        for target in [
            selection("claude-opus-5-5", json!([])),
            selection("claude-sonnet-4-6", json!([])),
            from_json(json!({"instanceId": INSTANCE, "model": "claude-sonnet-4-6"})).unwrap(),
            selection("claude-opus-5-5", json!([{"id": "effort", "value": null}])),
            selection("claude-opus-5-5", effort("ultrathink")),
            selection("claude-sonnet-4-6", effort("ultrathink")),
            selection("claude-opus-5-5", effort("ultracode")),
            selection(
                "claude-opus-5-5",
                json!([{"id": "effort", "value": "high"}, {"id": "ultracode", "value": true}]),
            ),
            selection(
                "claude-opus-5-5",
                json!([{"id": "ultracode", "value": true}]),
            ),
        ] {
            assert_eq!(
                plan(&high, target.clone()),
                SelectionTransitionPlan::ApplyOnNextTurn,
                "{target:?}"
            );
        }

        // The legacy Ultracode effort needs the model's Ultracode toggle.
        let refused = plan(&high, selection("claude-sonnet-4-6", effort("ultracode")));
        assert!(
            matches!(&refused, SelectionTransitionPlan::Reject { reason }
                if reason.contains("claude-sonnet-4-6") && reason.contains("ultracode")),
            "{refused:?}"
        );

        // Models without an authoritative list: unresolved, custom without capabilities,
        // and a catalog model with no effort selector.
        for model in ["claude-next-unknown", "local-free", "claude-haiku-4-5"] {
            assert_eq!(
                plan(&high, selection(model, effort("minimal"))),
                SelectionTransitionPlan::ApplyOnNextTurn,
                "{model}"
            );
        }

        // A custom model's own choices are authoritative.
        assert_eq!(
            plan(&high, selection("max-only", effort("max"))),
            SelectionTransitionPlan::ApplyOnNextTurn
        );
        let refused = plan(&high, selection("max-only", effort("low")));
        assert!(
            matches!(&refused, SelectionTransitionPlan::Reject { reason }
                if reason.contains("max-only") && reason.contains("low") && reason.contains("max")),
            "{refused:?}"
        );
    }

    /// The status a Claude Code 2.1.200 discovery leaves: `models` without the catalog models
    /// that need a newer CLI (custom overlays then applied, as `status::check` does), and
    /// `updateRequiredModels` naming each with its catalog minimum.
    fn stale_status(provider: &ClaudeProvider, update_required: Value) -> Value {
        let mut entry = provider
            .server_provider_entry("2026-12-15T00:00:00.000Z")
            .unwrap();
        let dropped: Vec<&str> = update_required
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|m| m["slug"].as_str())
            .collect();
        let models: Vec<Value> = entry["models"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|m| !m["slug"].as_str().is_some_and(|s| dropped.contains(&s)))
            .cloned()
            .collect();
        entry["models"] = Value::Array(provider.config.custom_models.display(models));
        entry["version"] = json!("2.1.200");
        entry["status"] = json!("ready");
        entry["updateRequiredModels"] = update_required;
        entry
    }

    fn listed(provider: &ClaudeProvider, slug: &str) -> Option<Value> {
        let entry = provider
            .server_provider_entry("2026-12-15T00:00:00.000Z")
            .unwrap();
        entry["models"]
            .as_array()
            .unwrap()
            .iter()
            .find(|m| m["slug"] == slug)
            .cloned()
    }

    /// A next-turn switch to a model the instance's CLI is explicitly too old for is refused
    /// before the thread stores it; a supported correction and, once the instance offers the
    /// model again, the original target are accepted.
    #[test]
    fn rejects_update_required_claude_model_on_correction() {
        use conn_provider::{SelectionTransitionInput, SelectionTransitionPlan};
        const INSTANCE: &str = "claude_work";
        const OPUS: &str = "claude-opus-5-5";
        let provider = probe_free_provider(INSTANCE, Some(&json!({"driver": "claudeAgent"})));

        // The catalog's minimum for Opus 5.5.
        let catalog = catalog::current(&provider.config.model_manifest, 0);
        let minimum = catalog["compatibility"]
            .as_array()
            .unwrap()
            .iter()
            .find(|b| b["slug"] == OPUS)
            .and_then(|b| b["minVersion"].as_str())
            .map(str::to_owned);
        assert_eq!(minimum.as_deref(), Some("2.1.280"));

        let selection = |model: &str, options: Value| -> conn_contract::ModelSelection {
            from_json(json!({"instanceId": INSTANCE, "model": model, "options": options})).unwrap()
        };
        let effort = |value: &str| json!([{"id": "effort", "value": value}]);
        let plan_on = |provider: &ClaudeProvider,
                       current: &conn_contract::ModelSelection,
                       target: conn_contract::ModelSelection| {
            provider.plan_selection_transition(&SelectionTransitionInput {
                current: current.clone(),
                target,
                session_capabilities: capabilities(),
            })
        };
        let plan = |current: &conn_contract::ModelSelection,
                    target: conn_contract::ModelSelection| {
            plan_on(&provider, current, target)
        };
        let sonnet = selection("claude-sonnet-4-6", effort("high"));
        let opus_high = || selection(OPUS, effort("high"));

        // While the instance offers Opus 5.5, the switch takes the next turn.
        assert!(listed(&provider, OPUS).is_some());
        assert_eq!(
            plan(&sonnet, opus_high()),
            SelectionTransitionPlan::ApplyOnNextTurn
        );

        // The same provider's status now reports CLI 2.1.200: Sonnet available, Opus 5.5
        // explicitly needing 2.1.280.
        let opus_needs =
            json!([{"slug": OPUS, "name": "Claude Opus 5.5", "minVersion": "2.1.280"}]);
        *lock(&provider.status) = Some(stale_status(&provider, opus_needs.clone()));
        assert!(listed(&provider, "claude-sonnet-4-6").is_some());
        assert!(listed(&provider, OPUS).is_none());
        let entry = provider
            .server_provider_entry("2026-12-15T00:00:00.000Z")
            .unwrap();
        assert_eq!(entry["updateRequiredModels"], opus_needs);

        for target in [opus_high(), selection(OPUS, json!([]))] {
            let refused = plan(&sonnet, target.clone());
            let SelectionTransitionPlan::Reject { reason } = &refused else {
                panic!("a model the CLI is too old for is refused, not saved: {refused:?}");
            };
            for needle in [
                "`claude_work`",
                "`claude-opus-5-5`",
                "2.1.280",
                "2.1.200",
                "Update Claude Code",
                "choose a model",
            ] {
                assert!(reason.contains(needle), "{needle}: {reason}");
            }
        }

        // An effort-only change on a thread already on Opus 5.5 is not a model switch: it keeps
        // the existing behavior, including the effort refusal.
        let opus_medium = selection(OPUS, effort("medium"));
        assert_eq!(
            plan(&opus_medium, opus_high()),
            SelectionTransitionPlan::ApplyOnNextTurn
        );
        assert_eq!(
            plan(&opus_medium, selection(OPUS, json!([]))),
            SelectionTransitionPlan::ApplyOnNextTurn
        );
        let refused = plan(&opus_medium, selection(OPUS, effort("minimal")));
        assert!(
            matches!(&refused, SelectionTransitionPlan::Reject { reason }
                if reason.contains("minimal") && !reason.contains("Update Claude Code")),
            "{refused:?}"
        );

        // A supported correction from the original selection still takes the next turn.
        assert_eq!(
            plan(&sonnet, selection("claude-sonnet-4-6", effort("medium"))),
            SelectionTransitionPlan::ApplyOnNextTurn
        );
        // The #75 effort refusal still applies when the model is not refused for an upgrade.
        let refused = plan(&sonnet, selection("claude-sonnet-4-6", effort("xhigh")));
        assert!(
            matches!(&refused, SelectionTransitionPlan::Reject { reason }
                if reason.contains("claude-sonnet-4-6") && reason.contains("xhigh")
                    && !reason.contains("Update Claude Code")),
            "{refused:?}"
        );

        // Without exact upgrade evidence nothing new is refused: an alias, an unknown model,
        // and a catalog model absent from the list but not named as update-required.
        let mut without_haiku = stale_status(&provider, opus_needs.clone());
        without_haiku["models"]
            .as_array_mut()
            .unwrap()
            .retain(|m| m["slug"] != "claude-haiku-5-5");
        *lock(&provider.status) = Some(without_haiku);
        assert!(listed(&provider, "claude-haiku-5-5").is_none());
        for model in ["opus", "claude-next-unknown", "claude-haiku-5-5"] {
            assert_eq!(
                plan(&sonnet, selection(model, json!([]))),
                SelectionTransitionPlan::ApplyOnNextTurn,
                "{model}"
            );
        }
        // The alias keeps the effort check of the model it resolves to.
        let refused = plan(&sonnet, selection("opus", effort("minimal")));
        assert!(
            matches!(&refused, SelectionTransitionPlan::Reject { reason }
                if reason.contains("minimal") && !reason.contains("Update Claude Code")),
            "{refused:?}"
        );

        // Missing, blank or conflicting minimums, and no upgrade list at all: not refused.
        for update_required in [
            json!([{"slug": OPUS, "name": "Claude Opus 5.5"}]),
            json!([{"slug": OPUS, "minVersion": "  "}]),
            json!([{"slug": OPUS, "minVersion": 2280}]),
            json!([{"slug": OPUS, "minVersion": "2.1.280"}, {"slug": OPUS, "minVersion": "2.1.300"}]),
            json!([{"slug": OPUS, "minVersion": "2.1.280"}, {"slug": OPUS}]),
            json!({"slug": OPUS, "minVersion": "2.1.280"}),
        ] {
            *lock(&provider.status) = Some(stale_status(&provider, json!([])));
            lock(&provider.status).as_mut().unwrap()["updateRequiredModels"] =
                update_required.clone();
            assert_eq!(
                plan(&sonnet, opus_high()),
                SelectionTransitionPlan::ApplyOnNextTurn,
                "{update_required}"
            );
        }
        let mut older = stale_status(&provider, json!([]));
        older
            .as_object_mut()
            .unwrap()
            .remove("updateRequiredModels");
        *lock(&provider.status) = Some(older);
        assert_eq!(
            plan(&sonnet, opus_high()),
            SelectionTransitionPlan::ApplyOnNextTurn
        );
        // Matching entries that agree on the minimum are still explicit.
        *lock(&provider.status) = Some(stale_status(
            &provider,
            json!([{"slug": OPUS, "minVersion": "2.1.280"}, {"slug": OPUS, "minVersion": "2.1.280"}]),
        ));
        assert!(matches!(
            plan(&sonnet, opus_high()),
            SelectionTransitionPlan::Reject { .. }
        ));

        // Once the instance offers Opus 5.5 again, the original target is accepted.
        *lock(&provider.status) = Some(pending_entry_for(
            INSTANCE,
            &status::StatusSettings::from_instance(Some(&json!({"driver": "claudeAgent"}))),
            &provider.config,
            "2026-12-15T00:00:00.000Z",
        ));
        assert!(listed(&provider, OPUS).is_some());
        assert_eq!(
            plan(&sonnet, opus_high()),
            SelectionTransitionPlan::ApplyOnNextTurn
        );

        // A configured custom model in the available list wins over a conflicting upgrade
        // entry for the same slug.
        let custom = probe_free_provider(
            INSTANCE,
            Some(
                &json!({"driver": "claudeAgent", "config": {"customModels": [
                {"slug": OPUS, "name": "Work Opus"}]}}),
            ),
        );
        *lock(&custom.status) = Some(stale_status(&custom, opus_needs.clone()));
        let overlay = listed(&custom, OPUS).expect("the custom overlay is listed");
        assert_eq!(overlay["isCustom"], true);
        assert_eq!(
            plan_on(&custom, &sonnet, opus_high()),
            SelectionTransitionPlan::ApplyOnNextTurn
        );

        // The default instance gets the same check under its own id.
        let default = probe_free_provider(DRIVER, None);
        *lock(&default.status) = Some(stale_status(&default, opus_needs));
        let current: conn_contract::ModelSelection =
            from_json(json!({"instanceId": DRIVER, "model": "claude-sonnet-4-6"})).unwrap();
        let target: conn_contract::ModelSelection =
            from_json(json!({"instanceId": DRIVER, "model": OPUS})).unwrap();
        let refused = plan_on(&default, &current, target);
        assert!(
            matches!(&refused, SelectionTransitionPlan::Reject { reason }
                if reason.contains("`claudeAgent`") && reason.contains("2.1.280")),
            "{refused:?}"
        );
    }

    /// The status a discovery leaves when a settings ceiling caps `slug` at `ceiling`: the
    /// ranked choices above it gone from the model's `effort` select, prompt values and every
    /// other descriptor kept, as `status::check` advertises it.
    fn capped_status(provider: &ClaudeProvider, slug: &str, ceiling: &str) -> Value {
        const LEVELS: [&str; 5] = ["low", "medium", "high", "xhigh", "max"];
        let limit = LEVELS.iter().position(|l| *l == ceiling).unwrap();
        let mut entry = provider
            .server_provider_entry("2026-12-15T00:00:00.000Z")
            .unwrap();
        let model = entry["models"]
            .as_array_mut()
            .unwrap()
            .iter_mut()
            .find(|m| m["slug"] == slug)
            .unwrap();
        let descriptor = model["capabilities"]["optionDescriptors"]
            .as_array_mut()
            .unwrap()
            .iter_mut()
            .find(|d| d["id"] == "effort")
            .unwrap();
        descriptor["options"].as_array_mut().unwrap().retain(|o| {
            LEVELS
                .iter()
                .position(|l| o["id"] == *l)
                .is_none_or(|rank| rank <= limit)
        });
        entry["status"] = json!("ready");
        entry
    }

    /// The selection's `effort` descriptor on the instance's entry for `slug`, if any.
    fn effort_selector(provider: &ClaudeProvider, slug: &str) -> Option<Value> {
        listed(provider, slug)?["capabilities"]["optionDescriptors"]
            .as_array()?
            .iter()
            .find(|d| d["id"] == "effort")
            .cloned()
    }

    /// An effort change on a thread of the custom `claudeReview` instance is refused when the
    /// instance's current status no longer offers that ranked effort for the model, even
    /// though the catalog does. A supported correction applies, and the original effort
    /// applies again once the instance offers it.
    #[test]
    fn rejects_capped_effort_on_correction() {
        use conn_provider::{SelectionTransitionInput, SelectionTransitionPlan};
        const INSTANCE: &str = "claudeReview";
        const OPUS: &str = "claude-opus-5-5";
        let provider = probe_free_provider(
            INSTANCE,
            Some(
                &json!({"driver": "claudeAgent", "config": {"customModels": [
                {"slug": OPUS, "name": "Review Opus"},
                {"slug": "review-model", "name": "Review Model", "capabilities": {
                    "optionDescriptors": [{"id": "effort", "label": "Reasoning",
                        "type": "select", "options": [{"id": "low", "label": "Low"},
                        {"id": "max", "label": "Max", "isDefault": true}]}]}}]}}),
            ),
        );
        assert_eq!(provider.instance_id().as_str(), INSTANCE);
        let selection = |model: &str, options: Value| -> conn_contract::ModelSelection {
            from_json(json!({"instanceId": INSTANCE, "model": model, "options": options})).unwrap()
        };
        let effort = |value: &str| json!([{"id": "effort", "value": value}]);
        let with_fast = |value: &str, fast: bool| json!([{"id": "effort", "value": value}, {"id": "fastMode", "value": fast}]);
        let plan = |current: &conn_contract::ModelSelection,
                    target: conn_contract::ModelSelection| {
            provider.plan_selection_transition(&SelectionTransitionInput {
                current: current.clone(),
                target,
                session_capabilities: capabilities(),
            })
        };
        let low = selection(OPUS, effort("low"));

        // Uncapped: the catalog's choices, and low to high applies.
        assert!(offered_efforts(&provider, OPUS).iter().any(|e| e == "high"));
        assert_eq!(
            plan(&low, selection(OPUS, effort("high"))),
            SelectionTransitionPlan::ApplyOnNextTurn
        );

        // The same provider's status now caps Opus 5.5 at medium.
        let uncapped_entry = lock(&provider.status).clone();
        let capped = capped_status(&provider, OPUS, "medium");
        *lock(&provider.status) = Some(capped.clone());
        let offered = offered_efforts(&provider, OPUS);
        let ranked: Vec<&str> = offered
            .iter()
            .map(String::as_str)
            .filter(|e| ["low", "medium", "high", "xhigh", "max"].contains(e))
            .collect();
        assert_eq!(ranked, ["low", "medium"]);
        assert_eq!(listed(&provider, OPUS).unwrap()["name"], "Review Opus");

        // Low to high is refused with the instance, model, value and alternatives.
        let refused = plan(&low, selection(OPUS, effort("high")));
        let SelectionTransitionPlan::Reject { reason } = &refused else {
            panic!("a capped effort is refused, not saved: {refused:?}");
        };
        for needle in [
            "`claudeReview`",
            "`claude-opus-5-5`",
            "`high`",
            "low, medium",
            "Choose one of them",
            "unchanged",
        ] {
            assert!(reason.contains(needle), "{needle}: {reason}");
        }
        // Every ranked level above the ceiling is refused the same way.
        for level in ["xhigh", "max"] {
            assert!(
                matches!(
                    plan(&low, selection(OPUS, effort(level))),
                    SelectionTransitionPlan::Reject { .. }
                ),
                "{level}"
            );
        }
        // A supported correction from the original selection applies.
        assert_eq!(
            plan(&low, selection(OPUS, effort("medium"))),
            SelectionTransitionPlan::ApplyOnNextTurn
        );

        // Saved high, then capped: changing only another option while keeping high is refused;
        // the same change with a supported effort applies.
        let high = selection(OPUS, with_fast("high", false));
        let refused = plan(&high, selection(OPUS, with_fast("high", true)));
        assert!(
            matches!(&refused, SelectionTransitionPlan::Reject { reason }
                if reason.contains("`high`") && reason.contains("low, medium")),
            "{refused:?}"
        );
        assert_eq!(
            plan(&high, selection(OPUS, with_fast("medium", true))),
            SelectionTransitionPlan::ApplyOnNextTurn
        );
        // An omitted effort is not inferred from the saved one.
        assert_eq!(
            plan(
                &high,
                selection(OPUS, json!([{"id": "fastMode", "value": true}]))
            ),
            SelectionTransitionPlan::ApplyOnNextTurn
        );

        // A switch to the capped model from another model is refused the same way; the peer is
        // unaffected.
        let sonnet = selection("claude-sonnet-5-5", effort("high"));
        let refused = plan(&sonnet, selection(OPUS, effort("high")));
        assert!(
            matches!(&refused, SelectionTransitionPlan::Reject { reason }
                if reason.contains("`claude-opus-5-5`") && reason.contains("low, medium")),
            "{refused:?}"
        );
        assert_eq!(
            plan(&sonnet, selection(OPUS, effort("medium"))),
            SelectionTransitionPlan::ApplyOnNextTurn
        );
        assert_eq!(
            plan(&low, selection("claude-sonnet-5-5", effort("high"))),
            SelectionTransitionPlan::ApplyOnNextTurn
        );
        assert_eq!(
            plan(&low, selection("review-model", effort("max"))),
            SelectionTransitionPlan::ApplyOnNextTurn
        );

        // Prompt, special, omitted and blank efforts keep their behavior; an alias has no exact
        // match in the status and keeps the catalog check only.
        for target in [
            selection(OPUS, effort("ultrathink")),
            selection(OPUS, json!([])),
            selection(OPUS, json!([{"id": "effort", "value": null}])),
            selection(OPUS, effort("  ")),
            selection(OPUS, json!([{"id": "ultracode", "value": true}])),
            selection(OPUS, effort("ultracode")),
            selection("opus", effort("high")),
        ] {
            assert_eq!(
                plan(&low, target.clone()),
                SelectionTransitionPlan::ApplyOnNextTurn,
                "{target:?}"
            );
        }
        // #75: the catalog refusal still applies, with or without a status restriction.
        let refused = plan(&low, selection(OPUS, effort("minimal")));
        assert!(
            matches!(&refused, SelectionTransitionPlan::Reject { reason }
                if reason.contains("does not offer effort `minimal`")),
            "{refused:?}"
        );

        // Missing, empty, ambiguous or malformed evidence refuses nothing new.
        let evidence = |edit: &dyn Fn(&mut Value)| {
            let mut entry = capped.clone();
            let model = entry["models"]
                .as_array_mut()
                .unwrap()
                .iter_mut()
                .find(|m| m["slug"] == OPUS)
                .unwrap();
            edit(model);
            entry
        };
        let effort_at = |m: &mut Value| -> usize {
            m["capabilities"]["optionDescriptors"]
                .as_array()
                .unwrap()
                .iter()
                .position(|d| d["id"] == "effort")
                .unwrap()
        };
        let variants: Vec<Value> = vec![
            evidence(&|m| {
                let i = effort_at(m);
                m["capabilities"]["optionDescriptors"]
                    .as_array_mut()
                    .unwrap()
                    .remove(i);
            }),
            evidence(&|m| {
                let i = effort_at(m);
                m["capabilities"]["optionDescriptors"][i]["options"] = json!([]);
            }),
            evidence(&|m| {
                let i = effort_at(m);
                m["capabilities"]["optionDescriptors"][i]["options"] =
                    json!([{"id": "ultrathink", "label": "Ultrathink"}]);
            }),
            evidence(&|m| {
                let i = effort_at(m);
                m["capabilities"]["optionDescriptors"][i]["options"] =
                    json!([{"id": "low"}, {"label": "no id"}]);
            }),
            evidence(&|m| {
                let i = effort_at(m);
                m["capabilities"]["optionDescriptors"][i]["type"] = json!("boolean");
            }),
            evidence(&|m| {
                let i = effort_at(m);
                let copy = m["capabilities"]["optionDescriptors"][i].clone();
                m["capabilities"]["optionDescriptors"]
                    .as_array_mut()
                    .unwrap()
                    .push(copy);
            }),
            evidence(&|m| m["capabilities"] = Value::Null),
            {
                let mut entry = capped.clone();
                let copy = capped["models"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .find(|m| m["slug"] == OPUS)
                    .cloned()
                    .unwrap();
                entry["models"].as_array_mut().unwrap().push(copy);
                entry
            },
            {
                let mut entry = capped.clone();
                entry["models"] = json!({});
                entry
            },
        ];
        for variant in variants {
            *lock(&provider.status) = Some(variant.clone());
            assert_eq!(
                plan(&low, selection(OPUS, effort("high"))),
                SelectionTransitionPlan::ApplyOnNextTurn,
                "{:?}",
                effort_selector(&provider, OPUS)
            );
        }

        // #81: on a model change, the upgrade refusal wins over the effort checks.
        let mut needs_upgrade = capped.clone();
        needs_upgrade["models"]
            .as_array_mut()
            .unwrap()
            .retain(|m| m["slug"] != OPUS);
        needs_upgrade["version"] = json!("2.1.200");
        needs_upgrade["updateRequiredModels"] =
            json!([{"slug": OPUS, "name": "Claude Opus 5.5", "minVersion": "2.1.280"}]);
        *lock(&provider.status) = Some(needs_upgrade);
        let refused = plan(&sonnet, selection(OPUS, effort("high")));
        assert!(
            matches!(&refused, SelectionTransitionPlan::Reject { reason }
                if reason.contains("2.1.280") && reason.contains("Update Claude Code")),
            "{refused:?}"
        );

        // Once the instance offers high again, the original change applies.
        *lock(&provider.status) = uncapped_entry;
        assert!(offered_efforts(&provider, OPUS).iter().any(|e| e == "high"));
        assert_eq!(
            plan(&low, selection(OPUS, effort("high"))),
            SelectionTransitionPlan::ApplyOnNextTurn
        );
        assert_eq!(
            plan(&high, selection(OPUS, with_fast("high", true))),
            SelectionTransitionPlan::ApplyOnNextTurn
        );
    }

    /// T3's Claude driver lists `resolveClaudeModelCatalog(ModelCatalog.current)`: a fetched
    /// manifest's Claude default reaches the instance's entry at the next check.
    #[tokio::test(flavor = "current_thread")]
    async fn a_fetched_manifest_reaches_the_claude_entry() {
        let live = conn_provider::LiveManifest::default();
        let config = ClaudeConfig {
            status_probe: false,
            model_manifest: live.clone(),
            ..ClaudeConfig::default()
        };
        let host = helper::claude_host(config.helper.clone(), DRIVER);
        let provider = ClaudeProvider::for_instance("claudeAgent".into(), config, None, &host);
        let default_slug = |provider: &ClaudeProvider| {
            let entry = provider
                .server_provider_entry("2026-11-23T00:00:00.000Z")
                .unwrap();
            entry["models"]
                .as_array()
                .unwrap()
                .iter()
                .find(|m| m["isDefault"] == true)
                .map(|m| m["slug"].clone())
        };
        assert_eq!(default_slug(&provider), Some(json!("claude-opus-5-5")));
        let path = concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../conn-server/src/model_manifest/bundled.json"
        );
        let mut manifest: Value =
            serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap();
        manifest["providers"]["claudeAgent"]["defaults"]["chat"] = json!("claude-sonnet-5-5");
        live.set(manifest);
        provider.refresh_status(None).await;
        assert_eq!(default_slug(&provider), Some(json!("claude-sonnet-5-5")));
    }
}
