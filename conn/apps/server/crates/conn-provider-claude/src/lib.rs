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
    /// The entry the last status probe built, with the models Claude Code reported and the
    /// instance's own; `None` before the first one.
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
        let config = ClaudeConfig {
            effort_caps: Default::default(),
            ..config
        };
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
    /// Refused here, before the thread stores it: an explicit effort the instance does not
    /// offer for the model now, because the Hub does not list it or a settings cap removed it.
    fn plan_selection_transition(
        &self,
        input: &conn_provider::SelectionTransitionInput,
    ) -> conn_provider::SelectionTransitionPlan {
        let target = conn_contract::to_json(&input.target);
        let current = conn_contract::to_json(&input.current);
        let refusal = self
            .server_provider_entry("")
            .and_then(|entry| effort_refusal(self.instance_id.as_str(), &entry, &current, &target));
        match refusal {
            Some(reason) => conn_provider::SelectionTransitionPlan::Reject { reason },
            None => conn_provider::SelectionTransitionPlan::ApplyOnNextTurn,
        }
    }

    fn context_window(&self, model: &str) -> Option<u64> {
        let hub = self.config.model_manifest.model(DRIVER, model)?;
        hub.context_window
    }

    fn server_provider_entry(&self, checked_at: &str) -> Option<Value> {
        let (probed, caps) = {
            let status = lock(&self.status);
            (status.clone(), lock(&self.config.effort_caps).clone())
        };
        let mut entry = self.config.model_manifest.classify(
            probed.unwrap_or_else(|| pending_entry(self.instance_id.as_str(), checked_at)),
        );
        if let Some(models) = entry["models"].as_array_mut() {
            *models = status::finish_models(std::mem::take(models), &caps);
        }
        Some(entry)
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

    fn text_route(&self) -> BoxFuture<'_, conn_provider::TextRoute> {
        Box::pin(async move {
            let config = &self.config;
            let config_dir = launch::config_dir(config, &serde_json::Map::new());
            let from_settings = tokio::task::spawn_blocking(move || {
                launch::settings_env_value(&config_dir, "ANTHROPIC_BASE_URL")
            })
            .await
            .unwrap_or_default();
            let env =
                launch::process_environment(config, conn_support::login_env::child_env(), None);
            let get = |name: &str| {
                env.iter()
                    .rev()
                    .find(|(key, _)| key == name)
                    .map(|(_, value)| value.trim().to_owned())
                    .filter(|value| !value.is_empty())
            };
            let elsewhere = ["CLAUDE_CODE_USE_BEDROCK", "CLAUDE_CODE_USE_VERTEX"]
                .iter()
                .any(|name| get(name).is_some_and(|v| v != "0" && v != "false"));
            conn_provider::TextRoute {
                own_setup: if config.binary.as_os_str() != "claude" {
                    Some("uses its own executable")
                } else if config.instance_env.get("PATH").is_some() {
                    Some("sets its own PATH")
                } else if !config.launch_args.trim().is_empty() {
                    Some("uses its own launch arguments")
                } else if elsewhere {
                    Some("uses a cloud account")
                } else {
                    None
                },
                endpoint: from_settings
                    .or_else(|| get("ANTHROPIC_BASE_URL"))
                    .and_then(|url| conn_provider_support::endpoint::origin(&url)),
            }
        })
    }

    /// `checkClaudeProviderStatus` with this instance's settings: `claude --version`, then
    /// the capabilities probe in the SDK host (which starts for it and stops again).
    fn refresh_status(&self, instance: Option<Value>) -> BoxFuture<'_, ()> {
        Box::pin(async move {
            let settings = self.status_settings(instance.as_ref());
            // A disabled instance spawns nothing, so its entry is built even with the probe off.
            if !self.config.status_probe && settings.enabled {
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
            };
            let helper = &self.helper;
            let (mut entry, caps) = status::check(input, |options, extra, timeout| async move {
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
            *lock(&self.config.effort_caps) = caps;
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
            let mut config = self.config.clone();
            config.cli_models = lock(&self.status)
                .as_ref()
                .and_then(|entry| entry["models"].as_array())
                .into_iter()
                .flatten()
                .filter(|model| model["isCustom"] != true)
                .map(|model| json!({"slug": model["slug"], "aliases": model["aliases"]}))
                .collect();
            let session = ClaudeSession::open_with_ledgers(
                input.provider_session_id,
                self.instance_id.as_str(),
                config,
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
        "models": [],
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
    entry["models"] = Value::Array(settings.custom_models.display(vec![]));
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

/// The refusal for an explicit effort that `entry` does not offer for the target model.
/// Ultracode, as the retired level or as the toggle, runs at `xhigh`, so the model must offer
/// that and its `maxEffortLevel` allow it. A model without an effort list, or on no list any
/// more, refuses only what its cap forbids, and an Ultracode or Ultrathink the `current`
/// selection does not have. The request is never clamped or replaced.
fn effort_refusal(
    instance_id: &str,
    entry: &Value,
    current: &Value,
    target: &Value,
) -> Option<String> {
    let option = |selection: &Value, id: &str| {
        let options = selection["options"].as_array()?;
        Some(options.iter().find(|o| o["id"] == id)?["value"].clone())
    };
    let effort = |selection: &Value| {
        let effort = option(selection, "effort")?.as_str()?.trim().to_owned();
        (!effort.is_empty()).then_some(effort)
    };
    let ultracode = |selection: &Value| option(selection, "ultracode") == Some(json!(true));
    let keeps = |mode: &str| {
        current["model"] == target["model"]
            && (effort(current).as_deref() == Some(mode)
                || (mode == "ultracode" && ultracode(current)))
    };
    let requested = target["model"].as_str()?;
    let unlisted = json!({"slug": requested});
    let model = catalog::catalog_model(entry["models"].as_array()?, requested).unwrap_or(&unlisted);
    let offered: Vec<&str> = model["capabilities"]["optionDescriptors"]
        .as_array()
        .into_iter()
        .flatten()
        .find(|d| d["id"] == "effort" && d["type"] == "select")
        .and_then(|d| d["options"].as_array())
        .into_iter()
        .flatten()
        .filter_map(|o| o["id"].as_str())
        .collect();
    let cap = model["maxEffortLevel"]
        .as_str()
        .and_then(status::effort_rank);
    let refused = |level: &String| {
        let ultra = level == "ultracode";
        let runs = if ultra { "xhigh" } else { level.as_str() };
        let capped = cap.is_some_and(|cap| status::effort_rank(runs).is_some_and(|r| r > cap));
        let listed = if offered.is_empty() {
            !(ultra || level == "ultrathink") || keeps(level)
        } else {
            offered.contains(&level.as_str()) || (ultra && offered.contains(&runs))
        };
        capped || !listed
    };
    let effort = effort(target).filter(refused).or_else(|| {
        ultracode(target)
            .then(|| "ultracode".to_owned())
            .filter(refused)
    })?;
    let slug = model["slug"].as_str()?;
    let alias = if requested == slug {
        String::new()
    } else {
        format!(" (requested as `{requested}`)")
    };
    Some(format!(
        "Claude instance `{instance_id}` does not offer effort `{effort}` for model \
         `{slug}`{alias}. {} An effort limit in this instance's Claude settings also removes \
         choices. The current selection is unchanged.",
        if offered.is_empty() {
            "It lists no effort choices for this model.".to_owned()
        } else {
            format!(
                "Its current effort choices for this model are: {}. Choose one of them.",
                offered.join(", ")
            )
        }
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use conn_provider::{SelectionTransitionInput, SelectionTransitionPlan};

    const INSTANCE: &str = "claude_work";
    const OPUS: &str = "claude-opus-5-5";

    #[test]
    fn registers_as_a_dyn_provider() {
        let provider: Box<dyn Provider> = Box::new(ClaudeProvider::new(
            "claudeAgent".into(),
            ClaudeConfig::default(),
        ));
        assert_eq!(provider.driver(), DRIVER);
        assert_eq!(provider.instance_id().as_str(), "claudeAgent");
    }

    /// An instance whose Claude Code reports only `cli-only`, with the Hub's catalog.
    fn provider() -> ClaudeProvider {
        let config = ClaudeConfig {
            status_probe: false,
            model_manifest: catalog::tests::hub(),
            ..ClaudeConfig::default()
        };
        let host = helper::claude_host(config.helper.clone(), DRIVER);
        let settings = json!({"driver": "claudeAgent", "config": {"customModels": [
            "local-free",
            {"slug": "max-only", "name": "Max Only", "capabilities": {"optionDescriptors": [
                {"id": "effort", "label": "Reasoning", "type": "select",
                    "options": [{"id": "max", "label": "Max", "isDefault": true}]}]}}]}});
        let provider =
            ClaudeProvider::for_instance(INSTANCE.into(), config, Some(&settings), &host);
        let mut entry = lock(&provider.status).clone().unwrap();
        entry["installed"] = json!(true);
        entry["status"] = json!("ready");
        entry["models"]
            .as_array_mut()
            .unwrap()
            .push(json!({"slug": "cli-only",
            "name": "CLI only", "isCustom": false, "capabilities": {"optionDescriptors": []}}));
        *lock(&provider.status) = Some(entry);
        provider
    }

    fn efforts(provider: &ClaudeProvider, slug: &str) -> Vec<String> {
        let entry = provider.server_provider_entry("").unwrap();
        let model = catalog::catalog_model(entry["models"].as_array().unwrap(), slug).unwrap();
        model["capabilities"]["optionDescriptors"][0]["options"]
            .as_array()
            .unwrap()
            .iter()
            .map(|o| o["id"].as_str().unwrap().to_owned())
            .collect()
    }

    fn plan(provider: &ClaudeProvider, model: &str, effort: &str) -> SelectionTransitionPlan {
        let selection = |model: &str, effort: &str| {
            from_json(json!({"instanceId": INSTANCE, "model": model,
                "options": [{"id": "effort", "value": effort}]}))
            .unwrap()
        };
        provider.plan_selection_transition(&SelectionTransitionInput {
            current: selection("claude-sonnet-4-6", "high"),
            target: selection(model, effort),
            session_capabilities: capabilities(),
        })
    }

    fn refusal(provider: &ClaudeProvider, model: &str, effort: &str) -> String {
        match plan(provider, model, effort) {
            SelectionTransitionPlan::Reject { reason } => reason,
            other => panic!("{model} at {effort} is refused, not saved: {other:?}"),
        }
    }

    /// Claude Code does not report Opus 5.5 here: the Hub's entry alone makes it usable, with
    /// the Hub's effort levels.
    #[test]
    fn a_hub_model_the_cli_does_not_report_is_offered_with_its_efforts() {
        let provider = provider();
        let entry = provider
            .server_provider_entry("2026-12-24T00:00:00.000Z")
            .unwrap();
        let _: conn_contract::ServerProvidersItemItem = from_json(entry).unwrap();
        assert_eq!(
            efforts(&provider, OPUS),
            [
                "default",
                "low",
                "medium",
                "high",
                "xhigh",
                "max",
                "ultrathink"
            ]
        );
        for effort in ["low", "max", "ultrathink", "ultracode", "default"] {
            assert_eq!(
                plan(&provider, OPUS, effort),
                SelectionTransitionPlan::ApplyOnNextTurn,
                "{effort}"
            );
        }
        let reason = refusal(&provider, OPUS, "minimal");
        for needle in [
            "`claude_work`",
            OPUS,
            "`minimal`",
            "low, medium",
            "unchanged",
        ] {
            assert!(reason.contains(needle), "{needle}: {reason}");
        }
    }

    #[test]
    fn a_model_without_an_effort_list_is_not_judged() {
        let provider = provider();
        for model in ["local-free", "cli-only", "claude-gone-1"] {
            assert_eq!(
                plan(&provider, model, "minimal"),
                SelectionTransitionPlan::ApplyOnNextTurn,
                "{model}"
            );
        }
        // On no list any more: a mode the thread has stays, and a new one is refused.
        let entry = provider.server_provider_entry("").unwrap();
        let with = |option: Value| json!({"model": "claude-gone-1", "options": [option]});
        for mode in [
            json!({"id": "effort", "value": "ultrathink"}),
            json!({"id": "effort", "value": "ultracode"}),
            json!({"id": "ultracode", "value": true}),
        ] {
            let (plain, moded) = (with(json!({"id": "effort", "value": "high"})), with(mode));
            assert!(effort_refusal(INSTANCE, &entry, &plain, &moded).is_some());
            assert_eq!(effort_refusal(INSTANCE, &entry, &moded, &moded), None);
        }
        assert_eq!(
            plan(&provider, "max-only", "max"),
            SelectionTransitionPlan::ApplyOnNextTurn
        );
        assert!(refusal(&provider, "max-only", "low").contains("max-only"));
    }

    /// A settings entry for a model the Hub lists gives it a name. Fast Mode comes from what
    /// Claude Code reports, not from the options that entry declares.
    #[test]
    fn a_custom_entry_for_a_hub_model_does_not_add_fast_mode() {
        let provider = provider();
        let custom = catalog::CustomModels::parse(&json!([{"slug": OPUS, "name": "Mine",
            "capabilities": {"optionDescriptors": [
                {"id": "fastMode", "label": "Fast Mode", "type": "boolean"}]}}]));
        let report = |fast: bool| {
            json!({"value": "opus", "resolvedModel": OPUS, "supportsEffort": true,
                "supportsFastMode": fast, "supportedEffortLevels": ["low", "high"]})
        };
        for (reported, expected) in [
            (vec![], false),
            (vec![report(false)], false),
            (vec![report(true)], true),
        ] {
            let models = custom.display(status::reported_models(&reported));
            lock(&provider.status).as_mut().unwrap()["models"] = json!(models);
            let entry = provider.server_provider_entry("").unwrap();
            let opus = catalog::catalog_model(entry["models"].as_array().unwrap(), OPUS).unwrap();
            assert_eq!(opus["name"], "Mine");
            let capabilities = opus["capabilities"].to_string();
            assert_eq!(
                capabilities.contains("\"fastMode\""),
                expected,
                "{reported:?}"
            );
            assert!(efforts(&provider, OPUS).contains(&"max".to_owned()));
        }
    }

    /// `maxEffortLevel` holds for the Hub's levels too, until a probe reads no cap.
    #[test]
    fn a_settings_cap_applies_to_a_hub_model() {
        let provider = provider();
        *lock(&provider.config.effort_caps) = vec![status::EffortCap {
            max: Some("medium".into()),
            per_model: vec![],
        }];
        assert_eq!(
            efforts(&provider, OPUS),
            ["default", "low", "medium", "ultrathink"]
        );
        assert_eq!(
            plan(&provider, OPUS, "medium"),
            SelectionTransitionPlan::ApplyOnNextTurn
        );
        assert!(refusal(&provider, OPUS, "high").contains("effort limit"));
        // Ultracode runs at `xhigh`, above the cap: the toggle goes, and neither form passes.
        assert!(refusal(&provider, OPUS, "ultracode").contains("`ultracode`"));
        let entry = provider.server_provider_entry("").unwrap();
        let toggled = json!({"model": OPUS, "options": [
            {"id": "effort", "value": "low"}, {"id": "ultracode", "value": true}]});
        assert!(effort_refusal(INSTANCE, &entry, &json!({}), &toggled).is_some());
        let models = entry["models"].as_array().unwrap();
        let opus = catalog::catalog_model(models, OPUS).unwrap();
        assert!(!opus["capabilities"].to_string().contains("\"ultracode\""));
        // A model without an effort list: the cap holds, and Ultracode is not a new choice.
        assert!(refusal(&provider, "cli-only", "max").contains("no effort choices"));
        lock(&provider.config.effort_caps).clear();
        assert_eq!(
            plan(&provider, "cli-only", "max"),
            SelectionTransitionPlan::ApplyOnNextTurn
        );
        assert!(refusal(&provider, "cli-only", "ultracode").contains("`ultracode`"));
        let entry = provider.server_provider_entry("").unwrap();
        let own = json!({"model": "cli-only", "options": [{"id": "ultracode", "value": true}]});
        assert!(effort_refusal(INSTANCE, &entry, &json!({}), &own).is_some());
        assert_eq!(effort_refusal(INSTANCE, &entry, &own, &own), None);
        assert_eq!(
            plan(&provider, OPUS, "high"),
            SelectionTransitionPlan::ApplyOnNextTurn
        );
    }
}
