//! How `codex app-server` starts and what the requests that shape a turn carry. Mirrors
//! `codexLaunchArgs.ts`, `codexAppServerEnvironment`, `buildCodexInitializeParams`,
//! `codexThreadRuntimeParams` and `buildCodexTurnStartParams`; see `PROTOCOL.md`.
//!
//! No auth is set here. In an Orbit container the inherited environment and `config.toml`
//! point Codex at the AI router.

use std::path::{Path, PathBuf};

use conn_contract::{ChatAttachment, ModelSelection, to_json};
use conn_provider::{McpServer, RuntimePolicy};
use conn_provider_support::instance::{self, InstanceEnv, InstanceEnvelope};
use conn_provider_support::{attachments, process::LaunchSpec};

use crate::context::{ToolAvailability, additional_context};
use serde_json::{Value, json};

/// `clientInfo.name` and `clientInfo.title` in `initialize`.
pub const CLIENT_NAME: &str = "Conn";
/// Tells the Codex backend which client this is. Codex keeps a separate model catalog cache for some
/// names (`models_cache_path`); this one is not among them.
pub const ORIGINATOR_ENV: &str = "CODEX_INTERNAL_ORIGINATOR_OVERRIDE";
/// [`ORIGINATOR_ENV`]'s value.
pub const ORIGINATOR: &str = CLIENT_NAME;
/// Launch args from the environment win over the instance setting (`resolveCodexLaunchArgs`).
pub const LAUNCH_ARGS_ENV: &str = "CONN_CODEX_LAUNCH_ARGS";
/// `PortScanner.AGENT_THREAD_ENV`, set per thread through shell config, not the process env.
pub const AGENT_THREAD_ENV: &str = "CONN_THREAD_ID";
/// The `version` sent in `initialize`: the upstream server sends its own package version, so this is
/// the pinned `apps/server` version, the one Conn Server reports as its server version.
pub const CLIENT_VERSION: &str = conn_contract::CONTRACT_SERVER_VERSION;

/// Upstream's `CODEX_STOP_CONFIRM_TIMEOUT_MS`.
pub const STOP_CONFIRM_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);
/// Upstream's `CODEX_GOAL_CONTINUATION_GRACE`: Codex starts the next goal turn milliseconds after
/// the last one completes.
pub const GOAL_CONTINUATION_GRACE: std::time::Duration = std::time::Duration::from_secs(5);

/// How often a closed session's silent subagent is checked with Codex.
pub const CHILD_CHECK_INTERVAL: std::time::Duration = std::time::Duration::from_secs(60);

/// The Codex instance's settings that shape a launch (`CodexSettings` in contracts).
#[derive(Clone, Debug)]
pub struct CodexConfig {
    /// `binaryPath`. Default `codex`, resolved on PATH.
    pub binary: PathBuf,
    /// A managed runtime uses its own search path (`setupMode: "managed"`).
    pub managed: bool,
    /// `homePath`: a custom `CODEX_HOME`. `None` keeps the inherited one.
    pub home_path: Option<PathBuf>,
    /// `launchArgs`, split like a shell.
    pub launch_args: String,
    /// The provider instance's own environment entries. Values may be secrets; its `Debug`
    /// prints names only.
    pub instance_env: InstanceEnv,
    /// Upstream's attachment store (`<state>/attachments`): attachments are read from
    /// `<dir>/<id><ext>`. `None`: attachments are listed as unavailable.
    pub attachments_dir: Option<PathBuf>,
    /// How long Stop waits for Codex to end the turn before it reports an interrupt timeout
    /// (upstream's `CODEX_STOP_CONFIRM_TIMEOUT_MS`, 10 s). Tests shorten it.
    pub stop_confirm_timeout: std::time::Duration,
    /// How long the session waits for the answer to a `turn/start` that Stop abandoned after
    /// it was written (the request's own limit, 60 s). Tests shorten it.
    pub abandoned_start_timeout: std::time::Duration,
    /// After a close on a shared app-server, how often a subagent that sends nothing is
    /// checked with Codex (`thread/read`). Tests shorten it.
    pub child_check_interval: std::time::Duration,
    /// How long a completed goal turn's run waits for Codex to continue the goal before it
    /// pauses the goal and settles (upstream's `CODEX_GOAL_CONTINUATION_GRACE`, 5 s). Tests shorten it.
    pub goal_continuation_grace: std::time::Duration,
    /// How long a voice call may take to its SDP answer. Tests shorten it.
    pub call_setup_timeout: std::time::Duration,
    /// How long ending a voice call waits for Codex to confirm it. Tests shorten it.
    pub call_stop_timeout: std::time::Duration,
    /// How much longer text, or the session's close, waits for the last words of a call that
    /// Codex is slow to end. Tests shorten it.
    pub call_tail_timeout: std::time::Duration,
    /// Whether the status probe runs (`checkCodexProviderStatus`). Checks turn it off, so no
    /// check runs this machine's `codex`; the entry then stays upstream's pending one.
    pub status_probe: bool,
    /// The folder the probe runs in: the server's working folder (upstream's `process.cwd()`).
    /// `None`: this process's working folder.
    pub status_cwd: Option<PathBuf>,
    /// The model manifest the server accepted last; the probe classifies models with it.
    pub model_manifest: conn_provider::LiveManifest,
}

impl Default for CodexConfig {
    fn default() -> Self {
        Self {
            binary: PathBuf::from("codex"),
            managed: false,
            home_path: None,
            launch_args: String::new(),
            instance_env: InstanceEnv::default(),
            attachments_dir: None,
            stop_confirm_timeout: STOP_CONFIRM_TIMEOUT,
            abandoned_start_timeout: crate::client::REQUEST_TIMEOUT,
            child_check_interval: CHILD_CHECK_INTERVAL,
            goal_continuation_grace: GOAL_CONTINUATION_GRACE,
            call_setup_timeout: crate::session::realtime::SETUP_TIMEOUT,
            call_stop_timeout: crate::session::realtime::STOP_TIMEOUT,
            call_tail_timeout: crate::session::realtime::TAIL_TIMEOUT,
            status_probe: true,
            status_cwd: None,
            model_manifest: conn_provider::LiveManifest::default(),
        }
    }
}

impl CodexConfig {
    /// This configuration with the instance's `providerInstances[id]` entry applied, as the
    /// Upstream server's Codex driver builds its adapter (`CodexDriver.ts` 188-221,
    /// `resolveCodexHomeLayout`): `binaryPath` trimmed with `~` expanded (`codex` when empty);
    /// `homePath`, or else a `CODEX_HOME` the instance or the server sets, expanded and made
    /// absolute; the instance environment; `launchArgs` trimmed. `None`: the defaults.
    #[must_use]
    pub fn with_instance(mut self, entry: Option<&Value>) -> Self {
        let envelope = InstanceEnvelope::parse(entry, true);
        self.managed = envelope.config["setupMode"] == "managed";
        self.binary = envelope.config_str("binaryPath").map_or_else(
            || PathBuf::from("codex"),
            |b| PathBuf::from(instance::expand_home(&b)),
        );
        let home = envelope.config_str("homePath").or_else(|| {
            envelope
                .environment
                .get("CODEX_HOME")
                .map(str::to_owned)
                .or_else(|| {
                    conn_support::login_env::var_os("CODEX_HOME")
                        .map(|h| h.to_string_lossy().into_owned())
                })
                .filter(|h| !h.trim().is_empty())
        });
        self.home_path = home.map(|h| absolute(&instance::expand_home(&h)));
        self.launch_args = envelope.config_str("launchArgs").unwrap_or_default();
        self.instance_env = envelope.environment;
        self
    }

    /// `resolveCodexLaunchArgs`: `CONN_CODEX_LAUNCH_ARGS` from the instance's environment
    /// over the server's (`mergeProviderInstanceEnvironment`), else the setting.
    pub fn launch_args_env(&self) -> Option<String> {
        self.instance_env
            .get(LAUNCH_ARGS_ENV)
            .map(str::to_owned)
            .or_else(|| std::env::var(LAUNCH_ARGS_ENV).ok())
    }

    /// As in upstream's unmanaged driver, look in the vendor install folder last. An empty PATH
    /// entry means the current directory, while an absent PATH leaves lookup to the OS.
    pub(crate) fn search_path(
        &self,
        host_path: Option<&str>,
        host_home: Option<&str>,
    ) -> Option<String> {
        let path = self.instance_env.get("PATH").or(host_path)?;
        if self.managed {
            return Some(path.to_owned());
        }
        let home = self
            .instance_env
            .get("HOME")
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let Some(home) = home.or_else(|| host_home.map(str::trim).filter(|s| !s.is_empty())) else {
            return Some(path.to_owned());
        };
        let bin = format!("{home}/.local/bin");
        if path
            .split(':')
            .any(|dir| dir.trim_end_matches(['/', '\\']) == bin)
        {
            Some(path.to_owned())
        } else {
            Some(format!("{path}:{bin}"))
        }
    }

    fn cli_path(&self) -> Option<String> {
        let path = conn_support::login_env::var_os("PATH");
        let home = std::env::var("HOME").ok();
        self.search_path(
            path.as_ref().map(|p| p.to_string_lossy()).as_deref(),
            home.as_deref(),
        )
    }

    /// The configured binary when it exists: a path is checked as is, a bare name on `PATH`.
    pub fn find_binary(&self) -> Option<PathBuf> {
        find_executable(
            &self.binary,
            self.cli_path().as_deref().map(std::ffi::OsStr::new),
        )
    }

    /// `CODEX_HOME` as the CLI will see it: the setting, the inherited variable, `~/.codex`.
    pub fn effective_home(&self) -> Option<PathBuf> {
        self.home_path
            .clone()
            .or_else(|| {
                self.instance_env
                    .iter()
                    .find(|(k, _)| k == "CODEX_HOME")
                    .map(|(_, v)| PathBuf::from(v))
            })
            .or_else(|| std::env::var_os("CODEX_HOME").map(PathBuf::from))
            .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".codex")))
    }
}

/// `path.resolve` against the server's working folder.
fn absolute(path: &str) -> PathBuf {
    let joined = std::env::current_dir().unwrap_or_default().join(path);
    let mut out = PathBuf::new();
    for part in joined.components() {
        match part {
            std::path::Component::ParentDir => {
                out.pop();
            }
            std::path::Component::CurDir => {}
            other => out.push(other),
        }
    }
    out
}

pub fn find_executable(binary: &Path, path_var: Option<&std::ffi::OsStr>) -> Option<PathBuf> {
    let binary = expand_home(binary);
    if binary.components().count() > 1 {
        return is_executable(&binary).then_some(binary);
    }
    std::env::split_paths(path_var?)
        .map(|dir| dir.join(&binary))
        .find(|candidate| is_executable(candidate))
}

/// A file the process may run: on Unix, a file with an execute bit, as a `PATH` search
/// skips the rest.
fn is_executable(path: &Path) -> bool {
    let Ok(metadata) = std::fs::metadata(path) else {
        return false;
    };
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        metadata.is_file() && metadata.permissions().mode() & 0o111 != 0
    }
    #[cfg(not(unix))]
    {
        metadata.is_file()
    }
}

pub(crate) fn expand_home(path: &Path) -> PathBuf {
    match (path.strip_prefix("~"), std::env::var_os("HOME")) {
        (Ok(rest), Some(home)) => PathBuf::from(home).join(rest),
        _ => path.to_path_buf(),
    }
}

/// Static environment overrides. The network gate also uses these before first launch.
pub(crate) fn instance_env(
    config: &CodexConfig,
    host_has_originator: bool,
) -> Vec<(String, String)> {
    // `codexAppServerEnvironment`: the originator comes first, so the host or instance
    // environment can override it.
    let mut env_set = Vec::new();
    if !host_has_originator {
        env_set.push((ORIGINATOR_ENV.to_owned(), ORIGINATOR.to_owned()));
    }
    env_set.extend(config.instance_env.iter().cloned());
    if let Some(home) = &config.home_path {
        env_set.push((
            "CODEX_HOME".to_owned(),
            expand_home(home).to_string_lossy().into_owned(),
        ));
    }
    env_set
}

/// Resolve the login variables as a group. A refresh may replace PATH and __MISE_DIFF
/// together while a provider is idle or while a previous command is running.
pub(crate) fn cli_env(config: &CodexConfig, host_has_originator: bool) -> Vec<(String, String)> {
    let overlay = conn_support::login_env::vars();
    let host = |name: &str| {
        overlay
            .iter()
            .find(|(key, _)| *key == name)
            .map(|(_, v)| v.to_string_lossy().into_owned())
            .or_else(|| std::env::var_os(name).map(|v| v.to_string_lossy().into_owned()))
    };
    env_with_login(config, host_has_originator, host)
}

pub(crate) fn env_with_login(
    config: &CodexConfig,
    host_has_originator: bool,
    host: impl Fn(&str) -> Option<String>,
) -> Vec<(String, String)> {
    let mut env = instance_env(config, host_has_originator);
    for name in conn_support::login_env::NAMES {
        let value = if name == "PATH" {
            config.search_path(host("PATH").as_deref(), host("HOME").as_deref())
        } else if config.instance_env.get(name).is_some() {
            continue;
        } else {
            host(name)
        };
        if let Some(value) = value {
            env.retain(|(key, _)| key != name);
            env.push((name.to_owned(), value));
        }
    }
    env
}

/// argv and environment for one app-server, given the launch-args variable as read from the
/// host environment.
pub fn launch_spec(
    config: &CodexConfig,
    launch_args_env: Option<&str>,
    host_has_originator: bool,
) -> LaunchSpec {
    app_server_spec(
        config,
        launch_args_env,
        cli_env(config, host_has_originator),
    )
}

pub(crate) fn app_server_spec(
    config: &CodexConfig,
    launch_args_env: Option<&str>,
    env_set: Vec<(String, String)>,
) -> LaunchSpec {
    let launch_args = launch_args_env
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(config.launch_args.trim());
    let mut args: Vec<String> = ["app-server", "-c", "thread_unload_delay_secs=0"]
        .map(String::from)
        .into();
    args.extend(tokenize_cli_args(launch_args));
    // Process applies its own login overlay. Pin absent variables too, so a refresh
    // during scope resolution cannot mix a new mise diff with the selected PATH.
    let mut env_remove = conn_support::login_env::SCRUBBED_SERVER_ENV
        .map(String::from)
        .to_vec();
    env_remove.extend(
        conn_support::login_env::NAMES
            .into_iter()
            .filter(|name| !env_set.iter().any(|(key, _)| key == name))
            .map(String::from),
    );
    LaunchSpec {
        program: expand_home(&config.binary),
        args,
        cwd: None,
        env_remove,
        env_set,
    }
}

pub use conn_provider_support::cli_args::tokenize_cli_args;

pub fn initialize_params() -> Value {
    json!({
        "clientInfo": {"name": CLIENT_NAME, "title": CLIENT_NAME, "version": CLIENT_VERSION},
        "capabilities": {
            "experimentalApi": true,
            "optOutNotificationMethods": ["turn/diff/updated"],
            "extensions": {
                "io.modelcontextprotocol/ui": {"mimeTypes": ["text/html;profile=mcp-app"]}
            },
        },
    })
}

/// Upstream waits can block for an hour; Codex's own MCP timeout must stay above that.
const MCP_TOOL_TIMEOUT_SECS: u64 = 65 * 60;

/// `CODEX_THREAD_CONFIG`, the per-thread shell variables, and the session's MCP servers.
fn thread_config(app_thread_id: Option<&str>, mcp: &[McpServer]) -> Value {
    let mut config = json!({
        "tools.update_plan.enabled": true,
        "mcp_optional_startup_grace_ms": 10_000,
        "features.concurrent_reasoning_summaries": true,
    });
    if let Some(thread_id) = app_thread_id {
        config[format!("shell_environment_policy.set.{AGENT_THREAD_ENV}")] = json!(thread_id);
    }
    if let Some(credential) = conn_provider::session_device_credential(mcp) {
        let name = conn_provider::DEVICE_CREDENTIAL_ENV;
        config[format!("shell_environment_policy.set.{name}")] = json!(credential);
    }
    for (key, value) in mcp.iter().flat_map(mcp_server_config) {
        config[key] = value;
    }
    config
}

/// Code Mode runs a blocking wait or delegate wait as a nested
/// call, and the model keeps polling it; the direct-only server makes it a plain tool call.
const DIRECT_ONLY_TOOLS: [&str; 2] = ["conn_thread_wait", "delegate_task"];

/// `mcp_servers.<name>` overrides for one server, as `codexThreadRuntimeParams` builds them.
/// Upstream's own server (`conn`) splits in two: [`DIRECT_ONLY_TOOLS`] go on a direct-only
/// server, out of code mode, so a wait never runs inside a script.
fn mcp_server_config(server: &McpServer) -> Vec<(String, Value)> {
    let entry = |extra: Value| {
        let mut entry = json!({
            "url": server.url,
            "tool_timeout_sec": MCP_TOOL_TIMEOUT_SECS,
            "http_headers": server
                .headers
                .iter()
                .map(|(k, v)| (k.clone(), json!(v)))
                .collect::<serde_json::Map<String, Value>>(),
        });
        if let (Some(entry), Value::Object(extra)) = (entry.as_object_mut(), extra) {
            entry.extend(extra);
        }
        entry
    };
    let name = &server.name;
    if name != "conn" {
        return vec![(format!("mcp_servers.{name}"), entry(json!({})))];
    }
    let mut direct = entry(json!({
        "enabled_tools": DIRECT_ONLY_TOOLS,
        "omit_tools_from": ["code_mode", "deferred"],
    }));
    direct["http_headers"]["conn-direct-tools"] = json!("1");
    vec![
        (
            format!("mcp_servers.{name}"),
            entry(json!({ "disabled_tools": DIRECT_ONLY_TOOLS })),
        ),
        (format!("mcp_servers.{name}-direct"), direct),
    ]
}

/// The model and reasoning effort a thread loads with (`codexThreadRuntimeParams`' `model`
/// and `reasoningEffort`). Both absent: Codex uses the thread's saved model and config.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ThreadModel {
    pub model: Option<String>,
    pub effort: Option<String>,
}

impl ThreadModel {
    /// The selection's model at its effort ([`reasoning_effort`]).
    pub fn of(catalog: &Value, selection: &ModelSelection) -> Self {
        Self {
            model: Some(selection_model(selection)),
            effort: reasoning_effort(catalog, selection),
        }
    }

    /// Only the effort: a reload that keeps the thread's saved model.
    pub fn effort_only(catalog: &Value, selection: &ModelSelection) -> Self {
        Self {
            model: None,
            effort: reasoning_effort(catalog, selection),
        }
    }
}

/// `thread/start`, `thread/resume` and `thread/fork` share these (`codexThreadRuntimeParams`).
/// A loaded thread runs at its load effort and ignores a higher `turn/start` effort, so the
/// effort goes in the thread's config as `model_reasoning_effort`.
pub fn thread_params(
    app_thread_id: Option<&str>,
    cwd: Option<&str>,
    model: &ThreadModel,
    mcp: &[McpServer],
) -> Value {
    let mut config = thread_config(app_thread_id, mcp);
    if let Some(effort) = &model.effort {
        config["model_reasoning_effort"] = json!(effort);
    }
    let mut params = json!({ "config": config });
    if app_thread_id.is_some_and(conn_provider::task_review) {
        params["sandbox"] = json!("read-only");
        params["approvalPolicy"] = json!("never");
        for feature in [
            "shell_tool",
            "unified_exec",
            "multi_agent",
            "js_repl",
            "apps",
            "apply_patch_freeform",
        ] {
            params["config"][format!("features.{feature}")] = json!(false);
        }
        params["config"]["tools.shell"] = json!(false);
        let config = &mut params["config"];
        if let Some(conn) = config["mcp_servers.conn"].as_object_mut() {
            conn.remove("disabled_tools");
            conn.insert("enabled_tools".into(), json!(conn_provider::REVIEW_TOOLS));
            let tools: serde_json::Map<String, Value> = conn_provider::REVIEW_TOOLS
                .iter()
                .map(|tool| ((*tool).to_owned(), json!({ "approval_mode": "approve" })))
                .collect();
            conn.insert("tools".into(), Value::Object(tools));
        }
        if let Some(config) = config.as_object_mut() {
            config
                .retain(|name, _| !name.starts_with("mcp_servers.") || name == "mcp_servers.conn");
        }
    }
    if let Some(cwd) = cwd {
        params["cwd"] = json!(cwd);
    }
    if let Some(model) = &model.model {
        params["model"] = json!(model);
    }
    params
}

/// `codexReasoningEffort`: the selection's effort, else the listing's default for the model,
/// else `codexDefaultReasoningEffortOverride` when the listing offers it. Without one Codex
/// falls back to config.toml. `catalog` is the listing clients choose from, so a level the Hub
/// leaves out is never filled in.
pub fn reasoning_effort(catalog: &Value, selection: &ModelSelection) -> Option<String> {
    if let Some(chosen) = selection_option(selection, "reasoningEffort") {
        return Some(chosen);
    }
    let model = selection_model(selection);
    let select = catalog["models"]
        .as_array()
        .into_iter()
        .flatten()
        .find(|m| m["slug"] == model.as_str())
        .and_then(|m| m["capabilities"]["optionDescriptors"].as_array())
        .into_iter()
        .flatten()
        .find(|d| d["id"] == "reasoningEffort" && d["type"] == "select");
    if let Some(default) = select.and_then(|d| d["currentValue"].as_str()) {
        return Some(default.to_owned());
    }
    default_effort_override(&model)
        .filter(|level| {
            select
                .and_then(|d| d["options"].as_array())
                .is_none_or(|levels| levels.is_empty() || levels.iter().any(|o| o["id"] == *level))
        })
        .map(str::to_owned)
}

/// `codexDefaultReasoningEffortOverride`: `medium` for the `gpt-6-astra` family only, which
/// includes Bedrock's `openai.gpt-6-astra` but not variants such as `gpt-6-astra-mini`.
fn default_effort_override(model: &str) -> Option<&'static str> {
    (crate::model_family(model) == "gpt-6-astra").then_some("medium")
}

/// `codexRuntimeModeTurnDefaults`: approval policy, reviewer, sandbox.
pub fn runtime_mode_defaults(runtime_mode: &str) -> (Value, &'static str, Value) {
    match runtime_mode {
        "approval-required" => (json!("untrusted"), "user", json!({"type": "readOnly"})),
        "auto-accept-edits" => (
            json!("on-request"),
            "user",
            json!({"type": "workspaceWrite"}),
        ),
        "auto" => (
            json!("on-request"),
            "auto_review",
            json!({"type": "workspaceWrite"}),
        ),
        // `never` also rejects browser and app access prompts before the client sees them.
        _ => (
            json!({"granular": {
                "mcp_elicitations": true,
                "request_permissions": false,
                "rules": false,
                "sandbox_approval": false,
                "skill_approval": false,
            }}),
            "user",
            json!({"type": "dangerFullAccess"}),
        ),
    }
}

/// `V2TurnStartParams__SandboxPolicy` as the TS adapter decodes an override: the fields of
/// the policy's own type, the rest dropped. An unknown type passes as is (Codex rejects it).
fn decode_sandbox_policy(policy: &Value) -> Value {
    let keys: &[&str] = match policy["type"].as_str() {
        Some("dangerFullAccess") => &["type"],
        Some("readOnly") | Some("externalSandbox") => &["networkAccess", "type"],
        Some("workspaceWrite") => &[
            "excludeSlashTmp",
            "excludeTmpdirEnvVar",
            "networkAccess",
            "type",
            "writableRoots",
        ],
        _ => return policy.clone(),
    };
    let Some(object) = policy.as_object() else {
        return policy.clone();
    };
    Value::Object(
        object
            .iter()
            .filter(|(k, _)| keys.contains(&k.as_str()))
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect(),
    )
}

/// A string option on a model selection (`getModelSelectionStringOptionValue`).
pub fn selection_option(selection: &ModelSelection, id: &str) -> Option<String> {
    to_json(selection)["options"]
        .as_array()?
        .iter()
        .find(|o| o["id"] == id)
        .and_then(|o| o["value"].as_str())
        .filter(|v| !v.trim().is_empty())
        .map(str::to_owned)
}

fn selection_bool(selection: &ModelSelection, id: &str) -> Option<bool> {
    to_json(selection)["options"]
        .as_array()?
        .iter()
        .find(|o| o["id"] == id)
        .and_then(|o| o["value"].as_bool())
}

pub fn service_tier(selection: &ModelSelection) -> Option<String> {
    selection_option(selection, "serviceTier").or_else(|| {
        (selection_bool(selection, "fastMode") == Some(true)).then(|| "fast".to_owned())
    })
}

pub fn selection_model(selection: &ModelSelection) -> String {
    to_json(selection)["model"]
        .as_str()
        .unwrap_or_default()
        .to_owned()
}

/// `normalizeCodexThreadLoadModelSelection`: Codex applies the effort on `turn/start`, so an
/// effort change alone does not reload the thread. The other options stay; none left drops
/// `options`.
pub fn thread_load_selection(selection: &ModelSelection) -> ModelSelection {
    let mut value = to_json(selection);
    if let Some(object) = value.as_object_mut() {
        let kept: Option<Vec<Value>> = object.get("options").and_then(Value::as_array).map(|o| {
            o.iter()
                .filter(|option| option["id"] != "reasoningEffort")
                .cloned()
                .collect()
        });
        match kept {
            Some(kept) if !kept.is_empty() => {
                object.insert("options".into(), Value::Array(kept));
            }
            _ => {
                object.remove("options");
            }
        }
    }
    conn_contract::from_json(value).unwrap_or_else(|_| selection.clone())
}

/// `turn/start` params (`buildCodexTurnStartParams`), without Cyber Access and app context.
/// `conn_tools` is set when the thread has Conn's MCP server: the turn then carries Conn's
/// `additionalContext`. `catalog` is the live model catalog, for the default effort.
/// `codexLoadPermissions`: a run's permissions as `thread/resume` takes them. Codex continues an
/// active goal on load with the thread's last permissions, before the run's turn can set them. A
/// load takes a sandbox mode only, so any sandbox other than full access loads `read-only`.
pub fn load_permissions(policy: &RuntimePolicy) -> serde_json::Map<String, Value> {
    let runtime_mode = to_json(&policy.runtime_mode);
    let (approval, reviewer, sandbox) =
        runtime_mode_defaults(runtime_mode.as_str().unwrap_or("full-access"));
    let approval = policy.approval_policy.clone().unwrap_or(approval);
    let sandbox = policy
        .sandbox_policy
        .as_ref()
        .map(decode_sandbox_policy)
        .unwrap_or(sandbox);
    let mut map = serde_json::Map::new();
    map.insert("approvalsReviewer".into(), json!(reviewer));
    if !approval.is_null() {
        map.insert("approvalPolicy".into(), approval);
    }
    if !sandbox.is_null() {
        let mode = if sandbox["type"] == "dangerFullAccess" {
            "danger-full-access"
        } else {
            "read-only"
        };
        map.insert("sandbox".into(), json!(mode));
    }
    map
}

#[expect(
    clippy::too_many_arguments,
    reason = "the turn/start inputs of buildCodexTurnStartParams"
)]
pub fn turn_start_params(
    native_thread_id: &str,
    input: Value,
    policy: &RuntimePolicy,
    selection: &ModelSelection,
    catalog: &Value,
    configured_summary: Option<&str>,
    conn_tools: Option<ToolAvailability>,
    app_context: &[conn_provider::AppContextEntry],
) -> Value {
    let runtime_mode = to_json(&policy.runtime_mode);
    let interaction_mode = to_json(&policy.interaction_mode);
    let (approval, reviewer, sandbox) =
        runtime_mode_defaults(runtime_mode.as_str().unwrap_or("full-access"));
    let approval = policy.approval_policy.clone().unwrap_or(approval);
    let sandbox = policy
        .sandbox_policy
        .as_ref()
        .map(decode_sandbox_policy)
        .unwrap_or(sandbox);
    let model = selection_model(selection);
    let effort = reasoning_effort(catalog, selection);
    let service_tier = service_tier(selection);
    let mut settings = json!({ "model": model });
    if let Some(effort) = &effort {
        settings["reasoning_effort"] = json!(effort);
    }
    let mut params = json!({
        "threadId": native_thread_id,
        "input": input,
        "cwd": policy.cwd,
        "model": model,
        "summary": configured_summary.unwrap_or("auto"),
        "approvalsReviewer": reviewer,
        "approvalPolicy": approval,
        "sandboxPolicy": sandbox,
        "collaborationMode": {"mode": interaction_mode, "settings": settings},
    });
    // Upstream's context, then MCP app context as quoted user input (`kind: untrusted`).
    let mut context = conn_tools
        .map(|tools| additional_context(&model, effort.as_deref(), tools))
        .and_then(|c| c.as_object().cloned())
        .unwrap_or_default();
    for entry in app_context {
        context.insert(
            entry.key.clone(),
            json!({"kind": "untrusted", "value": entry.text}),
        );
    }
    if !context.is_empty() {
        params["additionalContext"] = Value::Object(context);
    }
    if let Some(effort) = effort {
        params["effort"] = json!(effort);
    }
    if let Some(tier) = service_tier {
        params["serviceTier"] = json!(tier);
    }
    params
}

/// `thread/settings/update` with what [`turn_start_params`] sets for a turn, for the turns that Codex
/// starts itself.
pub fn thread_settings(
    native_thread_id: &str,
    policy: &RuntimePolicy,
    selection: &ModelSelection,
    catalog: &Value,
) -> Value {
    let mut settings = turn_start_params(
        native_thread_id,
        Value::Null,
        policy,
        selection,
        catalog,
        None,
        None,
        &[],
    );
    if let Some(fields) = settings.as_object_mut() {
        // Only a turn has input, and its summary is read from Codex's own configuration.
        fields
            .retain(|key, value| !matches!(key.as_str(), "input" | "summary") && !value.is_null());
    }
    settings
}

/// The program for a model whose entry in `listing` offers one: the selection's, else the
/// default. A model that `reported`, Codex's own list, does not have (it left the list, or there
/// is no list yet) runs with the program the thread saved: admission took it while the model
/// offered it.
pub fn cyber_program(
    listing: &Value,
    reported: &Value,
    selection: &conn_contract::ModelSelection,
) -> Option<String> {
    let slug = selection_model(selection);
    let find = |entry: &Value| {
        let models = entry["models"].as_array()?;
        models.iter().find(|m| m["slug"] == slug).cloned()
    };
    let offered = find(listing).and_then(|model| {
        let descriptors = model["capabilities"]["optionDescriptors"].as_array()?;
        descriptors
            .iter()
            .find(|d| d["id"] == "cyberAccessProgram" && d["type"] == "select")
            .cloned()
    });
    if offered.is_none() && find(reported).is_some_and(|model| model["isCustom"] != true) {
        return None;
    }
    [
        selection_option(selection, "cyberAccessProgram"),
        offered.and_then(|d| d["currentValue"].as_str().map(str::to_owned)),
    ]
    .into_iter()
    .flatten()
    .find(|s| matches!(s.as_str(), "standard" | "daybreakBlue" | "daybreakRed"))
}

pub async fn prepare_input(
    text: &str,
    attachments: &[ChatAttachment],
    directory: Option<&Path>,
) -> Result<Value, String> {
    if attachments.is_empty() {
        return user_input(text, attachments, directory);
    }
    let text = text.to_owned();
    let attachments = attachments.to_vec();
    let directory = directory.map(Path::to_owned);
    tokio::task::spawn_blocking(move || user_input(&text, &attachments, directory.as_deref()))
        .await
        .map_err(|e| format!("Could not prepare attachments: {e}"))?
}

/// The user input for `turn/start` and `turn/steer` (`toCodexInput`): the text, with a skill
/// typed with any currency sigil rewritten to `$name` (`codexSkillMentionText`) and a line per
/// attachment with its saved path; then each image a provider takes inline, as a data URL.
/// Errors are the TS adapter's protocol errors, safe to show.
pub fn user_input(
    text: &str,
    attachments: &[ChatAttachment],
    attachments_dir: Option<&Path>,
) -> Result<Value, String> {
    let attachments: Vec<Value> = attachments.iter().map(to_json).collect();
    let text = attachments::prompt_text(&skill_mention_text(text), &attachments, attachments_dir);
    let mut items = Vec::new();
    if !text.is_empty() {
        items.push(json!({ "type": "text", "text": text }));
    }
    for attachment in attachments
        .iter()
        .filter(|a| attachments::is_native_image(a))
    {
        let id = attachment["id"].as_str().unwrap_or_default();
        let path = attachments::saved_path(attachments_dir, attachment)
            .ok_or_else(|| format!("Invalid attachment id '{id}'"))?;
        let bytes =
            std::fs::read(&path).map_err(|_| format!("Failed to read attachment '{id}'."))?;
        let mime = attachments::image_mime_type_from_bytes(&bytes)
            .unwrap_or_else(|| attachment["mimeType"].as_str().unwrap_or_default());
        items.push(json!({
            "type": "image",
            "url": format!("data:{mime};base64,{}", conn_support::base64::encode(&bytes)),
        }));
    }
    if items.is_empty() {
        return Err("Turn requires non-empty text or attachments.".into());
    }
    Ok(Value::Array(items))
}

/// `SKILL_MENTION_PATTERN` (`composerInlineTokens.ts`): a whole word made of a currency sigil
/// and a skill name that holds a letter and is not an amount such as `5k`.
fn skill_mention_text(text: &str) -> String {
    use conn_provider_support::skill_mentions::{is_currency, is_skill_name};
    let mut out = String::with_capacity(text.len());
    let mut word_start = 0;
    for (i, c) in text.char_indices().chain([(text.len(), ' ')]) {
        if !c.is_whitespace() {
            continue;
        }
        let word = &text[word_start..i];
        match word.chars().next() {
            Some(sigil) if is_currency(sigil) && is_skill_name(&word[sigil.len_utf8()..]) => {
                out.push('$');
                out.push_str(&word[sigil.len_utf8()..]);
            }
            _ => out.push_str(word),
        }
        if i < text.len() {
            out.push(c);
        }
        word_start = i + c.len_utf8();
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    // The login overlay is process-wide. Refresh it in an isolated copy of this test.
    #[cfg(unix)]
    #[tokio::test]
    async fn app_server_uses_the_login_path_at_each_spawn() {
        use conn_support::login_env;

        const CHILD: &str = "CONN_TEST_CODEX_LOGIN_CHILD";
        if std::env::var_os(CHILD).is_none() {
            let output = std::process::Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "launch::tests::app_server_uses_the_login_path_at_each_spawn",
                    "--nocapture",
                ])
                .env(CHILD, "1")
                .env("PATH", "/usr/bin:/bin")
                .env_remove("CODEX_HOME")
                .env_remove("__MISE_DIFF")
                .output()
                .unwrap();
            assert!(
                output.status.success()
                    && String::from_utf8_lossy(&output.stdout).contains("1 passed"),
                "{}{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
            return;
        }

        let dir = std::env::temp_dir().join(format!("codex-login-{}", conn_support::uuid_v4()));
        let bin = dir.join(".local/bin");
        let login = dir.join("login");
        for folder in [&bin, &login] {
            std::fs::create_dir_all(folder).unwrap();
            conn_support::test_util::executable(
                &folder.join("codex"),
                r#"#!/bin/sh
echo "$0 $PATH $__MISE_DIFF" >> "$HOME/launches"
read -r line
exit 1
"#,
            )
            .unwrap();
        }
        let config = CodexConfig::default().with_instance(Some(&json!({
            "environment":[
                {"name":"HOME","value":dir},
                {"name":"CODEX_HOME","value":dir.join(".codex")},
            ]
        })));
        let provider = crate::CodexProvider::new("codex".into(), config);
        let (inbox, _events) = tokio::sync::mpsc::channel(8);
        provider.server.add_session("test", inbox);
        login_env::apply(&[
            ("PATH", login.display().to_string()),
            ("__MISE_DIFF", "fresh".into()),
        ]);
        assert_eq!(provider.config().find_binary(), Some(login.join("codex")));
        // The stub exits during initialize, so the next start needs a fresh process.
        assert!(provider.server.ensure_started().await.is_err());
        login_env::clear();
        assert!(provider.server.ensure_started().await.is_err());
        let launches = std::fs::read_to_string(dir.join("launches")).unwrap();
        std::fs::remove_dir_all(&dir).unwrap();
        let login = login.display();
        let bin = bin.display();
        assert_eq!(
            launches,
            format!(
                "{login}/codex {login}:/usr/bin:/bin:{bin} fresh\n{bin}/codex /usr/bin:/bin:{bin} \n"
            )
        );
    }

    #[test]
    fn the_effort_override_matches_the_astra_family_only() {
        assert_eq!(default_effort_override("gpt-6-astra"), Some("medium"));
        assert_eq!(
            default_effort_override("openai.gpt-6-astra"),
            Some("medium")
        );
        for other in [
            "gpt-6-astra-mini",
            "openai.gpt-6-astra-mini",
            "gpt-6-luna",
            "openai.gpt-6-luna",
            "openai.other",
            "other",
            "",
        ] {
            assert_eq!(default_effort_override(other), None, "{other}");
        }
    }

    #[test]
    fn absent_path_stays_absent_and_instance_login_values_win() {
        let config = CodexConfig::default().with_instance(Some(&json!({
            "environment":[
                {"name":"HOME","value":"/work"},
                {"name":"__MISE_DIFF","value":"instance"}
            ]
        })));
        let env = env_with_login(&config, false, |name| match name {
            "__MISE_DIFF" | "JAVA_HOME" => Some("login".into()),
            _ => None,
        });
        let spec = app_server_spec(&config, None, env);
        assert!(spec.env_remove.iter().any(|key| key == "PATH"));
        assert!(!spec.env_set.iter().any(|(key, _)| key == "PATH"));
        assert!(
            spec.env_set
                .contains(&("__MISE_DIFF".into(), "instance".into()))
        );
        assert!(spec.env_set.contains(&("JAVA_HOME".into(), "login".into())));
    }

    #[test]
    fn unmanaged_path_follows_instance_home_and_keeps_user_entries_first() {
        let default = CodexConfig::default();
        assert_eq!(default.search_path(None, Some("/home")), None);
        assert_eq!(
            default.search_path(Some("/bin"), None).as_deref(),
            Some("/bin")
        );
        assert_eq!(
            default
                .search_path(Some("/login:/bin"), Some("/home/ada"))
                .as_deref(),
            Some("/login:/bin:/home/ada/.local/bin")
        );
        for (setup, path, expected) in [
            ("existing", "/bin", "/bin:/work/.local/bin"),
            ("existing", "", ":/work/.local/bin"),
            (
                "existing",
                "/work/.local/bin//:/bin",
                "/work/.local/bin//:/bin",
            ),
            ("managed", "/bin", "/bin"),
        ] {
            let config = CodexConfig::default().with_instance(Some(&json!({
                "config":{"setupMode":setup,"binaryPath":"/custom/codex","homePath":"/codex-home"},
                "environment":[
                    {"name":"HOME","value":" /work "},
                    {"name":"PATH","value":"/ignored"},
                    {"name":"PATH","value":path},
                ]
            })));
            let spec = launch_spec(&config, None, false);
            assert_eq!(spec.program, Path::new("/custom/codex"));
            assert_eq!(
                spec.env_set
                    .iter()
                    .rev()
                    .find(|(k, _)| k == "PATH")
                    .unwrap()
                    .1,
                expected,
                "{setup} {path:?}"
            );
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn lookup_and_probe_find_a_bare_cli_in_the_instance_home() {
        use conn_provider::Provider;

        let dir = std::env::temp_dir().join(format!("codex-path-{}", conn_support::uuid_v4()));
        let bin = dir.join(".local/bin");
        std::fs::create_dir_all(&bin).unwrap();
        let stub = bin.join("codex");
        // Fail initialize so the probe also has to find the CLI for --version.
        conn_support::test_util::executable(
            &stub,
            r#"#!/bin/sh
echo "$1 $PATH" >> "$HOME/launches"
if [ "$1" = --version ]; then echo 'codex-cli 0.177.4'; else read -r line; exit 1; fi
"#,
        )
        .unwrap();
        let entry = json!({"environment":[
            {"name":"HOME","value":dir},
            {"name":"CODEX_HOME","value":dir.join(".codex")},
            {"name":"PATH","value":"/missing"},
        ]});
        let config = CodexConfig::default().with_instance(Some(&entry));
        assert_eq!(config.find_binary(), Some(stub));
        let provider = crate::CodexProvider::new("codex".into(), config);
        provider.refresh_status(None).await;
        let launches = std::fs::read_to_string(dir.join("launches")).unwrap();
        let path = format!("/missing:{}", bin.display());
        assert_eq!(launches, format!("app-server {path}\n--version {path}\n"));
        let mut managed = entry;
        managed["config"] = json!({"setupMode":"managed"});
        assert_eq!(
            CodexConfig::default()
                .with_instance(Some(&managed))
                .find_binary(),
            None
        );
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn an_instance_entry_shapes_the_launch() {
        let home = std::env::var("HOME").unwrap_or_default();
        let entry = json!({
            "driver": "codex",
            "config": {"binaryPath": "  ~/bin/codex ", "homePath": "~/codex-work/./x/..", "launchArgs": " --enable a "},
            "environment": [
                {"name": "SECRET", "value": "s3cret", "sensitive": true},
                {"name": "CONN_CODEX_LAUNCH_ARGS", "value": "--enable b"},
            ],
        });
        let config = CodexConfig::default().with_instance(Some(&entry));
        assert_eq!(config.binary, PathBuf::from(format!("{home}/bin/codex")));
        assert_eq!(
            config.home_path,
            Some(PathBuf::from(format!("{home}/codex-work")))
        );
        assert_eq!(config.launch_args, "--enable a");
        assert_eq!(config.launch_args_env().as_deref(), Some("--enable b"));
        assert!(!format!("{config:?}").contains("s3cret"));
        // No homePath: the instance's CODEX_HOME, expanded.
        let entry = json!({"environment": [{"name": "CODEX_HOME", "value": "~/ch"}]});
        let config = CodexConfig::default().with_instance(Some(&entry));
        assert_eq!(config.home_path, Some(PathBuf::from(format!("{home}/ch"))));
        assert_eq!(
            CodexConfig::default().with_instance(None).binary,
            PathBuf::from("codex")
        );
    }
    use conn_contract::from_json;

    /// A `PATH` search skips a file without an execute bit, as the shell does (review
    /// finding 10), and finds the runnable one after it.
    #[cfg(unix)]
    #[test]
    fn find_executable_skips_a_file_that_cannot_run() {
        use std::os::unix::fs::PermissionsExt;
        let root = std::env::temp_dir().join(format!("conn-codex-exec-{}", std::process::id()));
        let (plain, runnable) = (root.join("a"), root.join("b"));
        for dir in [&plain, &runnable] {
            std::fs::create_dir_all(dir).unwrap();
        }
        std::fs::write(plain.join("codex"), "").unwrap();
        std::fs::write(runnable.join("codex"), "#!/bin/sh\n").unwrap();
        std::fs::set_permissions(
            runnable.join("codex"),
            std::fs::Permissions::from_mode(0o755),
        )
        .unwrap();
        let path = std::env::join_paths([&plain, &runnable]).unwrap();
        assert_eq!(
            find_executable(Path::new("codex"), Some(&path)),
            Some(runnable.join("codex"))
        );
        assert_eq!(
            find_executable(&plain.join("codex"), None),
            None,
            "a path too"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    /// Threads share one app-server, so each one's shells get their own credential from its
    /// thread config.
    #[test]
    fn device_command_credential_is_set_per_thread() {
        let name = "shell_environment_policy.set.CONN_DEVICE_CREDENTIAL";
        let config = |bearer: &str, device_tools| {
            let server = McpServer {
                desktop: Default::default(),
                device_tools,
                name: "conn".into(),
                url: "http://127.0.0.1:3773/mcp".into(),
                headers: vec![("Authorization".into(), format!("Bearer {bearer}"))],
            };
            thread_params(Some("t1"), None, &ThreadModel::default(), &[server])["config"].take()
        };
        for bearer in ["one", "two"] {
            let expected = conn_provider::device_credential(bearer);
            assert_eq!(config(bearer, true)[name], expected);
        }
        assert!(config("one", false).get(name).is_none());
    }

    #[test]
    fn conn_splits_its_wait_tool_onto_a_direct_server() {
        let server = McpServer {
            desktop: Default::default(),
            device_tools: false,
            name: "conn".into(),
            url: "http://127.0.0.1:3773/mcp".into(),
            headers: vec![("Authorization".into(), "Bearer abc".into())],
        };
        let other = McpServer {
            name: "other".into(),
            ..server.clone()
        };
        let config =
            &thread_params(Some("t1"), None, &ThreadModel::default(), &[server, other])["config"];
        let main = &config["mcp_servers.conn"];
        let direct = &config["mcp_servers.conn-direct"];
        assert_eq!(
            main["disabled_tools"],
            json!(["conn_thread_wait", "delegate_task"])
        );
        assert_eq!(
            direct["enabled_tools"],
            json!(["conn_thread_wait", "delegate_task"])
        );
        assert_eq!(main["http_headers"], json!({"Authorization":"Bearer abc"}));
        assert_eq!(
            config["mcp_servers.other"]["http_headers"],
            main["http_headers"]
        );
        assert!(config.get("mcp_servers.other-direct").is_none());
        assert_eq!(
            direct["http_headers"],
            json!({"Authorization":"Bearer abc", "conn-direct-tools":"1"})
        );
        assert_eq!(direct["omit_tools_from"], json!(["code_mode", "deferred"]));
        assert_eq!(direct["url"], main["url"]);
        assert_eq!(direct["tool_timeout_sec"], 3900);
        assert_eq!(main["tool_timeout_sec"], MCP_TOOL_TIMEOUT_SECS);
    }

    /// Upstream #45953 and #47811 (`codexReasoningEffort`): a thread loads at the selected effort,
    /// else at the catalog's default for its model, else at the model's override; never at
    /// config.toml's. `turn/start` uses the same effort.
    #[test]
    fn threads_and_turns_run_at_the_selected_or_catalog_default_effort() {
        let catalog = json!({"models": [{"slug": "gpt-6-luna", "capabilities": {
            "optionDescriptors": [{"id": "reasoningEffort", "label": "Reasoning", "type": "select",
                "options": [{"id": "low", "label": "Low"},
                    {"id": "medium", "label": "Medium", "isDefault": true},
                    {"id": "high", "label": "High"}],
                "currentValue": "medium"}]}}]});
        let select = |value: Value| -> ModelSelection { from_json(value).unwrap() };
        let unselected = select(json!({"instanceId": "codex", "model": "gpt-6-luna"}));
        let high = select(json!({"instanceId": "codex", "model": "gpt-6-luna",
            "options": [{"id": "reasoningEffort", "value": "high"}]}));
        let astra = select(json!({"instanceId": "codex", "model": "gpt-6-astra"}));
        let unknown = select(json!({"instanceId": "codex", "model": "other"}));

        let load = |model: &ThreadModel| thread_params(Some("t1"), Some("/w"), model, &[]);
        let start = load(&ThreadModel::of(&catalog, &unselected));
        assert_eq!(start["model"], "gpt-6-luna");
        assert_eq!(start["config"]["model_reasoning_effort"], "medium");
        let resumed = load(&ThreadModel::of(&catalog, &high));
        assert_eq!(resumed["config"]["model_reasoning_effort"], "high");
        assert_eq!(
            load(&ThreadModel::of(&catalog, &astra))["config"]["model_reasoning_effort"],
            "medium"
        );
        let none = load(&ThreadModel::of(&catalog, &unknown));
        assert!(
            none["config"].get("model_reasoning_effort").is_none(),
            "{none}"
        );
        let saved = load(&ThreadModel::default());
        assert!(saved.get("model").is_none());
        assert!(saved["config"].get("model_reasoning_effort").is_none());
        let reload = load(&ThreadModel::effort_only(&catalog, &high));
        assert!(reload.get("model").is_none());
        assert_eq!(reload["config"]["model_reasoning_effort"], "high");

        let policy: RuntimePolicy = from_json(
            json!({"runtimeMode": "full-access", "interactionMode": "default", "cwd": "/w"}),
        )
        .unwrap();
        let turn = |selection: &ModelSelection| {
            turn_start_params(
                "th",
                json!([]),
                &policy,
                selection,
                &catalog,
                None,
                None,
                &[],
            )
        };
        let params = turn(&unselected);
        assert_eq!(params["effort"], "medium");
        assert_eq!(
            params["collaborationMode"]["settings"]["reasoning_effort"],
            "medium"
        );
        assert_eq!(turn(&high)["effort"], "high");
        assert!(turn(&unknown).get("effort").is_none());
    }

    /// The Hub offers Astra without `medium`, its default in Codex and here: neither is sent.
    #[test]
    fn a_default_effort_the_hub_leaves_out_is_not_filled_in() {
        let live = conn_provider::LiveManifest::default();
        let entry = json!({"driver": "codex", "status": "ready", "models": [
            {"slug": "gpt-6-astra", "capabilities": {"optionDescriptors": [
                {"id": "reasoningEffort", "label": "Reasoning", "type": "select",
                 "options": [{"id": "medium", "label": "Medium", "isDefault": true}],
                 "currentValue": "medium"}]}}]});
        let astra: ModelSelection =
            from_json(json!({"instanceId": "codex", "model": "gpt-6-astra"})).unwrap();
        let effort = |live: &conn_provider::LiveManifest| {
            reasoning_effort(&live.classify(entry.clone()), &astra)
        };
        assert_eq!(effort(&live).as_deref(), Some("medium"));
        for (levels, expected) in [(["low", "high"], None), (["low", "medium"], Some("medium"))] {
            live.replace(
                from_json(
                    json!({"schema_version": 1, "revision": 1, "families": [], "models": [
                    {"provider": "codex", "id": "gpt-6-astra", "legacy": true,
                     "effort_levels": levels}]}),
                )
                .unwrap(),
            );
            assert_eq!(effort(&live).as_deref(), expected, "{levels:?}");
        }
    }

    #[test]
    fn the_thread_load_selection_drops_only_the_effort() {
        let selection: ModelSelection = conn_contract::from_json(json!({
            "instanceId": "codex",
            "model": "gpt-6-luna",
            "options": [
                {"id": "reasoningEffort", "value": "high"},
                {"id": "fastMode", "value": true}
            ]
        }))
        .unwrap();
        assert_eq!(
            to_json(&thread_load_selection(&selection)),
            json!({"instanceId": "codex", "model": "gpt-6-luna", "options": [{"id": "fastMode", "value": true}]})
        );
        let effort_only: ModelSelection = conn_contract::from_json(json!({
            "model": "gpt-6-luna",
            "options": [{"id": "reasoningEffort", "value": "low"}]
        }))
        .unwrap();
        assert_eq!(
            to_json(&thread_load_selection(&effort_only)),
            json!({"model": "gpt-6-luna"})
        );
    }

    #[test]
    fn argv_and_environment_match_the_ts_launch() {
        let config = CodexConfig {
            launch_args: "--enable foo -c 'model=\"x y\"'".into(),
            instance_env: vec![("OPENAI_BASE_URL".into(), "http://router".into())].into(),
            ..CodexConfig::default()
        };
        let expected_path = "/usr/bin:/bin:/home/ada/.local/bin".to_owned();
        let host_without_java = |name: &str| match name {
            "PATH" => Some("/usr/bin:/bin".into()),
            "HOME" => Some("/home/ada".into()),
            _ => None,
        };
        let spec = app_server_spec(
            &config,
            None,
            env_with_login(&config, false, host_without_java),
        );
        assert_eq!(spec.program, PathBuf::from("codex"));
        assert_eq!(
            spec.args,
            [
                "app-server",
                "-c",
                "thread_unload_delay_secs=0",
                "--enable",
                "foo",
                "-c",
                "model=\"x y\""
            ]
        );
        assert_eq!(
            spec.env_set,
            [
                ("CODEX_INTERNAL_ORIGINATOR_OVERRIDE".into(), "Conn".into()),
                ("OPENAI_BASE_URL".into(), "http://router".into()),
                ("PATH".into(), expected_path.clone()),
            ]
        );
        assert_eq!(
            spec.env_remove,
            [
                "CONN_LARAVEL_APP_KEY",
                "CONN_LARAVEL_APP_PREVIOUS_KEYS",
                "__MISE_DIFF",
                "JAVA_HOME"
            ]
        );
        let from_env = app_server_spec(
            &config,
            Some("--disable bar"),
            env_with_login(&config, true, host_without_java),
        );
        assert_eq!(
            from_env.env_set,
            [
                ("OPENAI_BASE_URL".into(), "http://router".into()),
                ("PATH".into(), expected_path.clone())
            ],
            "a host originator wins, as the TS spread lets it"
        );
        assert_eq!(&from_env.args[3..], ["--disable", "bar"]);

        let host_with_java = |name: &str| match name {
            "PATH" => Some("/usr/bin:/bin".into()),
            "HOME" => Some("/home/ada".into()),
            "JAVA_HOME" => Some("/usr/lib/jvm/temurin-17-jdk-amd64".into()),
            _ => None,
        };
        let with_java = app_server_spec(
            &config,
            None,
            env_with_login(&config, false, host_with_java),
        );
        assert_eq!(
            with_java.env_set,
            [
                ("CODEX_INTERNAL_ORIGINATOR_OVERRIDE".into(), "Conn".into()),
                ("OPENAI_BASE_URL".into(), "http://router".into()),
                ("PATH".into(), expected_path),
                (
                    "JAVA_HOME".into(),
                    "/usr/lib/jvm/temurin-17-jdk-amd64".into()
                ),
            ]
        );
        assert_eq!(
            with_java.env_remove,
            [
                "CONN_LARAVEL_APP_KEY",
                "CONN_LARAVEL_APP_PREVIOUS_KEYS",
                "__MISE_DIFF"
            ]
        );
    }

    /// `buildCodexTurnStartParams`: MCP app context goes in `additionalContext` as quoted user
    /// input, beside upstream's own entries.
    #[test]
    fn app_context_is_untrusted_additional_context() {
        let policy: RuntimePolicy = from_json(
            json!({"runtimeMode": "full-access", "interactionMode": "default", "cwd": "/w"}),
        )
        .unwrap();
        let selection: ModelSelection =
            from_json(json!({"instanceId": "codex", "model": "gpt-6-luna"})).unwrap();
        let entry = conn_provider::AppContextEntry {
            key: "mcp_app_item_1".into(),
            text: "chart shows 3".into(),
        };
        let params = turn_start_params(
            "th",
            json!([]),
            &policy,
            &selection,
            &Value::Null,
            None,
            None,
            &[entry],
        );
        assert_eq!(
            params["additionalContext"],
            json!({"mcp_app_item_1": {"kind": "untrusted", "value": "chart shows 3"}})
        );
        let params = turn_start_params(
            "th",
            json!([]),
            &policy,
            &selection,
            &Value::Null,
            None,
            None,
            &[],
        );
        assert!(params.get("additionalContext").is_none());
    }

    #[test]
    fn task_review_boundary_codex_load_and_turn() {
        let id = "mcp:review:round";
        let conn_server = McpServer {
            desktop: Default::default(),
            device_tools: false,
            name: "conn".into(),
            url: "http://localhost/mcp".into(),
            headers: vec![],
        };
        let other_server = McpServer {
            name: "other".into(),
            ..conn_server.clone()
        };
        let load = thread_params(
            Some(id),
            Some("/w"),
            &ThreadModel::default(),
            &[conn_server.clone(), other_server.clone()],
        );
        assert!(load["config"].get("mcp_servers.conn-direct").is_none());
        assert!(load["config"].get("mcp_servers.other").is_none());
        assert_eq!(
            load["config"]["mcp_servers.conn"]["enabled_tools"],
            json!(["orbit_review_receipt", "orbit_review_read"])
        );
        assert_eq!(
            load["config"]["mcp_servers.conn"]["tools"],
            json!({
                "orbit_review_receipt": { "approval_mode": "approve" },
                "orbit_review_read": { "approval_mode": "approve" },
            })
        );
        assert!(
            load["config"]["mcp_servers.conn"]
                .get("default_tools_approval_mode")
                .is_none()
        );
        assert!(
            load["config"]["mcp_servers.conn"]
                .get("disabled_tools")
                .is_none()
        );
        assert_eq!(load["sandbox"], "read-only");
        assert_eq!(load["approvalPolicy"], "never");
        assert_eq!(load["config"]["tools.shell"], false);
        for feature in [
            "shell_tool",
            "unified_exec",
            "multi_agent",
            "js_repl",
            "apps",
            "apply_patch_freeform",
        ] {
            assert_eq!(load["config"][format!("features.{feature}")], false);
        }

        // Non-review threads must not pre-approve MCP tools or apply review sandbox overrides.
        let normal = thread_params(
            Some("thread-normal"),
            Some("/w"),
            &ThreadModel::default(),
            &[conn_server, other_server],
        );
        assert!(normal["config"]["mcp_servers.conn"].get("tools").is_none());
        assert!(
            normal["config"]["mcp_servers.conn"]
                .get("default_tools_approval_mode")
                .is_none()
        );
        assert!(normal["config"].get("mcp_servers.conn-direct").is_some());
        assert!(normal["config"].get("mcp_servers.other").is_some());
        assert!(normal.get("sandbox").is_none());
        assert!(normal.get("approvalPolicy").is_none());

        let mut policy: RuntimePolicy =
            from_json(json!({"runtimeMode":"full-access","interactionMode":"default"})).unwrap();
        policy.bind_task_review(id);
        let selection = from_json(json!({"instanceId":"codex","model":"gpt-6-luna"})).unwrap();
        let turn = turn_start_params(
            "native",
            json!([]),
            &policy,
            &selection,
            &Value::Null,
            None,
            None,
            &[],
        );
        assert_eq!(
            turn["sandboxPolicy"],
            json!({"type":"readOnly","networkAccess":false})
        );
        assert_eq!(turn["approvalPolicy"], "never");
        assert_eq!(load_permissions(&policy)["sandbox"], "read-only");
    }

    #[test]
    fn turn_start_matches_the_recorded_frame() {
        let policy: RuntimePolicy = from_json(
            json!({"runtimeMode": "full-access", "interactionMode": "default", "cwd": "<workspace>"}),
        )
        .unwrap();
        let selection: ModelSelection =
            from_json(json!({"instanceId": "codex", "model": "gpt-6-luna"})).unwrap();
        let params = turn_start_params(
            "01a0d5eb-f0c0",
            user_input(
                "Respond with the following text: fixture simple ok",
                &[],
                None,
            )
            .unwrap(),
            &policy,
            &selection,
            &Value::Null,
            None,
            None,
            &[],
        );
        assert_eq!(
            params,
            json!({
                "approvalPolicy": {"granular": {"mcp_elicitations": true, "request_permissions": false,
                    "rules": false, "sandbox_approval": false, "skill_approval": false}},
                "approvalsReviewer": "user", "cwd": "<workspace>",
                "input": [{"text": "Respond with the following text: fixture simple ok", "type": "text"}],
                "model": "gpt-6-luna", "sandboxPolicy": {"type": "dangerFullAccess"},
                "summary": "auto", "threadId": "01a0d5eb-f0c0",
                "collaborationMode": {"mode": "default", "settings": {"model": "gpt-6-luna"}},
            })
        );
    }

    #[test]
    fn tokenizer_follows_the_shared_one() {
        assert_eq!(
            tokenize_cli_args(r#"a "b c" 'd e' f\ g "" "x\"y""#),
            ["a", "b c", "d e", "f g", "", "x\"y"]
        );
        assert!(tokenize_cli_args("   ").is_empty());
    }

    #[test]
    fn skill_mentions_use_the_dollar_sigil() {
        assert_eq!(skill_mention_text("run €review now"), "run $review now");
        assert_eq!(skill_mention_text("£plan:fast\tok"), "$plan:fast\tok");
        assert_eq!(
            skill_mention_text("costs €5k or 5€ or €"),
            "costs €5k or 5€ or €"
        );
        assert_eq!(skill_mention_text("a €1e3 b"), "a €1e3 b");
    }

    #[test]
    fn image_attachments_use_sniffed_mime_type_from_bytes() {
        let dir =
            std::env::temp_dir().join(format!("conn-codex-sniff-{}", conn_support::uuid_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let png_bytes = [0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a, 0x00];
        std::fs::write(dir.join("img-1.jpg"), png_bytes).unwrap();
        let attachments: Vec<ChatAttachment> = from_json(json!([
            {"type": "image", "id": "img-1", "name": "screen.jpg", "mimeType": "image/jpeg", "sizeBytes": png_bytes.len()}
        ]))
        .unwrap();
        let items = user_input("Explain", &attachments, Some(&dir)).unwrap();
        let _ = std::fs::remove_dir_all(&dir);
        let url = items[1]["url"].as_str().unwrap();
        assert!(
            url.starts_with("data:image/png;base64,"),
            "expected sniffed image/png data URL, got {url}"
        );
    }
}
