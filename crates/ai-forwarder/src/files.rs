use std::net::Ipv4Addr;

use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use serde_json::{Map, Value, json};
use toml_edit::{DocumentMut, Item};

/// Orbit services and optional model forwarding for a development Instance's Conn Server.
/// Lives in the root-owned systemd drop-in directory so `agent` cannot replace it with a symlink;
/// systemd reads `EnvironmentFile=` as root before dropping privileges to `User=agent`.
pub const MODEL_ENV: &str = "/etc/systemd/system/conn-server.service.d/model.env";
/// Legacy location inside `/home/agent` removed during sync and snapshot creation.
pub const LEGACY_MODEL_ENV: &str = "/home/agent/.orbit-model.env";
const MODEL_DROP_IN: &str = "/etc/systemd/system/conn-server.service.d/90-orbit-model.conf";
/// Codex's system configuration layer, under the user's `~/.codex/config.toml`. It holds no secret.
pub const CODEX_CONFIG: &str = "/etc/codex/config.toml";

/// Codex's user configuration folder in a development container.
pub const CODEX_USER_DIR: &str = "/home/agent/.codex";
/// Codex's user configuration layer, which Codex merges over [`CODEX_CONFIG`] key by key.
pub const CODEX_USER_CONFIG: &str = "/home/agent/.codex/config.toml";

/// The Conn Server settings redaction marker for secrets stored in `<state_dir>/secrets/<name>.bin`.
pub const CONN_SETTINGS_REDACTION_MARKER: &str = "\u{2022}\u{2022}\u{2022}\u{2022}\u{2022}\u{2022}";
/// Conn's protected secret-store name for `providerInstances.antigravity.config.apiKey`:
/// `provider-config-<base64url(antigravity)>-<base64url(antigravity)>-<base64url(apiKey)>`.
pub const CONN_ANTIGRAVITY_API_KEY_SECRET: &str =
    "provider-config-YW50aWdyYXZpdHk-YW50aWdyYXZpdHk-YXBpS2V5";
/// The filename inside `<state_dir>/secrets/` holding Antigravity's scoped forwarding placeholder.
pub const CONN_ANTIGRAVITY_API_KEY_SECRET_FILE: &str =
    "provider-config-YW50aWdyYXZpdHk-YW50aWdyYXZpdHk-YXBpS2V5.bin";

/// Whether `container` is a development Instance container (`instance-<digits>`).
pub fn is_instance_container(container: &str) -> bool {
    container
        .strip_prefix("instance-")
        .is_some_and(|id| !id.is_empty() && id.bytes().all(|b| b.is_ascii_digit()))
}

/// Conn Server's `userdata` state folder for a development Instance (`--base-dir /home/agent/.conn/<container>`).
pub fn conn_userdata_dir(container: &str) -> Option<String> {
    is_instance_container(container).then(|| format!("/home/agent/.conn/{container}/userdata"))
}

/// Conn Server's `settings.json` path inside a development Instance.
pub fn conn_settings_path(container: &str) -> Option<String> {
    conn_userdata_dir(container).map(|dir| format!("{dir}/settings.json"))
}

/// Conn Server's protected `secrets` directory inside a development Instance.
pub fn conn_secrets_dir(container: &str) -> Option<String> {
    conn_userdata_dir(container).map(|dir| format!("{dir}/secrets"))
}

/// Conn Server's protected secret file for Antigravity's `apiKey` inside a development Instance.
pub fn conn_antigravity_secret_path(container: &str) -> Option<String> {
    conn_secrets_dir(container).map(|dir| format!("{dir}/{CONN_ANTIGRAVITY_API_KEY_SECRET_FILE}"))
}

/// The longest Orbit-managed model credential: `instance-<i64>.` and a 43-character tag. A larger file in a credential
/// slot is never Orbit's and is left to its owner.
pub const CREDENTIAL_MAX_LEN: usize = "instance-".len() + 19 + 1 + 43;

/// Whether `bytes` is an Orbit-managed model credential for `container`: a Hub-issued per-Instance credential
/// (`<container>.<base64url(32 random bytes)>`) or a macOS seed placeholder (`<container>.<base64url(hmac-sha256)>`).
/// Both have the same shape. A personal key never has it.
pub fn is_placeholder_for(bytes: &[u8], container: &str) -> bool {
    orbit_credential(bytes).is_some_and(|owner| owner == container)
}

/// Whether `bytes` is an Orbit-managed model credential for any development Instance
/// (`instance-<digits>.<43-character base64url tag of 32 bytes>`), Hub-issued or a seed placeholder. Used to tell
/// Orbit-managed Antigravity credentials, including one a copy carried from another Instance, from personal user keys
/// stored in the same slot.
pub fn is_orbit_placeholder(bytes: &[u8]) -> bool {
    orbit_credential(bytes).is_some()
}

/// The container an Orbit-managed credential names.
fn orbit_credential(bytes: &[u8]) -> Option<&str> {
    if bytes.len() > CREDENTIAL_MAX_LEN {
        return None;
    }
    let (container, tag) = std::str::from_utf8(bytes).ok()?.rsplit_once('.')?;
    (is_instance_container(container) && is_placeholder_tag(tag)).then_some(container)
}

fn is_placeholder_tag(tag: &str) -> bool {
    tag.len() == 43
        && URL_SAFE_NO_PAD
            .decode(tag)
            .is_ok_and(|decoded| decoded.len() == 32)
}

/// Whether `settings_json` has Orbit's default Antigravity `gemini-api-key` slot enabled and backed by Conn's secret
/// store (redacted marker), rather than disabled, using another auth method, or using an external secret reference.
pub fn conn_antigravity_uses_managed_key(settings_json: &str) -> bool {
    let Ok(Value::Object(root)) = serde_json::from_str::<Value>(settings_json) else {
        return false;
    };
    let Some(entry) = root
        .get("providerInstances")
        .and_then(Value::as_object)
        .and_then(|instances| instances.get("antigravity"))
        .and_then(Value::as_object)
    else {
        return false;
    };
    if entry
        .get("driver")
        .and_then(Value::as_str)
        .is_some_and(|driver| driver != "antigravity")
    {
        return false;
    }
    let config = entry.get("config").and_then(Value::as_object);
    let enabled = entry
        .get("enabled")
        .and_then(Value::as_bool)
        .or_else(|| {
            config
                .and_then(|c| c.get("enabled"))
                .and_then(Value::as_bool)
        })
        .unwrap_or(false);
    if !enabled {
        return false;
    }
    let Some(config) = config else {
        return false;
    };
    config.get("authMethod").and_then(Value::as_str) == Some("gemini-api-key")
        && config.get("apiKey").and_then(Value::as_str) == Some(CONN_SETTINGS_REDACTION_MARKER)
}

/// Outcome of reconciling a development Instance's Conn `settings.json` for Orbit's default providers.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum ConnSettingsUpdate {
    /// The file was absent or needed Orbit's default Grok and Antigravity provider entries.
    Updated(String),
    /// The file already configures Grok and Antigravity (including explicit user opt-outs or custom auth).
    Unchanged,
    /// The existing file could not be parsed as the expected JSON shape and must be left untouched.
    Invalid,
}

/// Ensures Grok and Antigravity are enabled by default in a development Instance's Conn `settings.json` when their
/// slots are absent, without writing any credentials into the file and while preserving unrelated user settings, other
/// `providerInstances` entries, explicit user opt-outs (`enabled: false`), custom drivers, custom `authMethod`, and
/// custom `apiKey` / secret references on existing entries.
pub fn reconcile_conn_settings(existing: Option<&str>) -> ConnSettingsUpdate {
    let (mut root, mut changed) = match existing {
        None => (Map::new(), true),
        Some(raw) => match serde_json::from_str::<Value>(raw) {
            Ok(Value::Object(map)) => (map, false),
            _ => return ConnSettingsUpdate::Invalid,
        },
    };
    match root.get("providerInstances") {
        None | Some(Value::Null) => {
            root.insert("providerInstances".into(), Value::Object(Map::new()));
            changed = true;
        }
        Some(Value::Object(_)) => {}
        Some(_) => return ConnSettingsUpdate::Invalid,
    }
    let Some(instances) = root
        .get_mut("providerInstances")
        .and_then(Value::as_object_mut)
    else {
        return ConnSettingsUpdate::Invalid;
    };

    if ensure_default_provider(instances, "grok", "grok", &mut changed).is_none() {
        return ConnSettingsUpdate::Invalid;
    }
    let Some((antigravity_default_driver, antigravity_enabled, antigravity_config)) =
        ensure_default_provider(instances, "antigravity", "antigravity", &mut changed)
    else {
        return ConnSettingsUpdate::Invalid;
    };
    if antigravity_default_driver && antigravity_enabled {
        let auth_missing = matches!(
            antigravity_config.get("authMethod"),
            None | Some(Value::Null)
        ) || antigravity_config
            .get("authMethod")
            .and_then(Value::as_str)
            .is_some_and(|method| method.trim().is_empty());
        if auth_missing {
            antigravity_config.insert("authMethod".into(), Value::String("gemini-api-key".into()));
            changed = true;
        }
        if antigravity_config.get("authMethod").and_then(Value::as_str) == Some("gemini-api-key") {
            let api_key_missing =
                matches!(antigravity_config.get("apiKey"), None | Some(Value::Null))
                    || antigravity_config
                        .get("apiKey")
                        .and_then(Value::as_str)
                        .is_some_and(|key| key.trim().is_empty());
            if api_key_missing {
                antigravity_config.insert(
                    "apiKey".into(),
                    Value::String(CONN_SETTINGS_REDACTION_MARKER.into()),
                );
                changed = true;
            }
        }
    }

    if !changed {
        return ConnSettingsUpdate::Unchanged;
    }
    match serde_json::to_string_pretty(&Value::Object(root)) {
        Ok(mut rendered) => {
            rendered.push('\n');
            ConnSettingsUpdate::Updated(rendered)
        }
        Err(_) => ConnSettingsUpdate::Invalid,
    }
}

/// Ensures `providerInstances[id]` exists with default `driver`, `enabled`, and `config` when absent, while preserving
/// any explicit user choice (`enabled: false`, custom `driver`, custom `config` fields) on an already-present entry.
/// Returns `(matches_default_driver, is_enabled, config_object)`.
fn ensure_default_provider<'a>(
    instances: &'a mut Map<String, Value>,
    id: &str,
    driver: &str,
    changed: &mut bool,
) -> Option<(bool, bool, &'a mut Map<String, Value>)> {
    match instances.get(id) {
        None | Some(Value::Null) => {
            instances.insert(
                id.into(),
                json!({
                    "driver": driver,
                    "enabled": true,
                    "config": {},
                }),
            );
            *changed = true;
        }
        Some(Value::Object(_)) => {}
        Some(_) => return None,
    }
    let entry = instances.get_mut(id).and_then(Value::as_object_mut)?;
    if matches!(entry.get("driver"), None | Some(Value::Null)) {
        entry.insert("driver".into(), Value::String(driver.into()));
        *changed = true;
    }
    let matches_driver = entry.get("driver").and_then(Value::as_str) == Some(driver);
    let legacy_disabled = entry
        .get("config")
        .and_then(Value::as_object)
        .and_then(|config| config.get("enabled"))
        .and_then(Value::as_bool)
        == Some(false);
    let enabled = match entry.get("enabled") {
        None | Some(Value::Null) if !legacy_disabled => {
            entry.insert("enabled".into(), Value::Bool(true));
            *changed = true;
            true
        }
        None | Some(Value::Null) => false,
        Some(Value::Bool(enabled)) => *enabled,
        Some(_) => return None,
    };
    match entry.get("config") {
        None | Some(Value::Null) => {
            entry.insert("config".into(), Value::Object(Map::new()));
            *changed = true;
        }
        Some(Value::Object(_)) => {}
        Some(_) => return None,
    }
    let config = entry.get_mut("config").and_then(Value::as_object_mut)?;
    Some((matches_driver, enabled, config))
}

/// Codex's provider for the bridge forwarder. Codex fetches a custom provider's model catalogue
/// (`/v1/models?client_version=`) only when the provider authenticates with `auth.command`; with `env_key` it shows its
/// built-in list. The command prints `ROUTER_TOKEN`, which Codex inherits from the Conn Server, so the token never
/// enters the file.
pub fn codex_config(gateway: Ipv4Addr) -> String {
    format!(
        concat!(
            "# Managed by Orbit.\n",
            "model_provider = \"orbit\"\n",
            "check_for_update_on_startup = false\n",
            "\n",
            "[model_providers.orbit]\n",
            "name = \"Orbit\"\n",
            "base_url = \"http://{gateway}:{port}/v1\"\n",
            "wire_api = \"responses\"\n",
            "supports_websockets = false\n",
            "\n",
            "[model_providers.orbit.auth]\n",
            "command = \"/bin/sh\"\n",
            "args = [\"-c\", 'printf %s \"$ROUTER_TOKEN\"']\n",
        ),
        gateway = gateway,
        port = crate::PORT,
    )
}

/// The user configuration without the obsolete Orbit provider that earlier Instance images carried, or `None` when it
/// holds none. That provider, `[model_providers.orbit]` with `env_key = "ORBIT_MODEL_KEY"` and a forwarder `base_url`,
/// merges into the system layer's `orbit` provider, and Codex then refuses to load its configuration (`provider auth
/// cannot be combined with env_key`). Only that exact table goes, with the top-level `model_provider = "orbit"` that
/// selected it, since the system layer selects the same provider. Every other key, table, profile and comment stays as
/// written. A file Codex could not parse is left alone.
pub fn without_obsolete_codex_provider(config: &str) -> Option<String> {
    let mut doc: DocumentMut = config.parse().ok()?;
    let providers = doc.get_mut("model_providers")?.as_table_like_mut()?;
    if !providers.get("orbit").is_some_and(is_obsolete_provider) {
        return None;
    }
    providers.remove("orbit");
    if providers.is_empty() {
        doc.remove("model_providers");
    }
    if doc.get("model_provider").and_then(Item::as_str) == Some("orbit") {
        doc.remove("model_provider");
    }
    Some(doc.to_string())
}

/// The provider earlier Instance images wrote: the forwarder authenticated by `ORBIT_MODEL_KEY`, with nothing else.
fn is_obsolete_provider(provider: &Item) -> bool {
    let Some(table) = provider.as_table_like() else {
        return false;
    };
    let forwarder = |url: &str| {
        url.strip_prefix("http://")
            .and_then(|rest| rest.strip_suffix(&format!(":{}/v1", crate::PORT)))
            .is_some_and(|host| host.parse::<Ipv4Addr>().is_ok())
    };
    table.contains_key("env_key")
        && table.contains_key("base_url")
        && table.iter().all(|(key, value)| match key {
            "env_key" => value.as_str() == Some("ORBIT_MODEL_KEY"),
            "base_url" => value.as_str().is_some_and(forwarder),
            "name" => value.as_str() == Some("Orbit"),
            "wire_api" => value.as_str() == Some("responses"),
            "supports_websockets" => value.as_bool() == Some(false),
            _ => false,
        })
}

/// Keep the same Instance credential and services URL without configuring
/// any model provider or overriding personal provider credentials.
pub fn annotation_files(gateway: Ipv4Addr, token: &str) -> [(&'static str, Option<String>); 3] {
    [
        (
            MODEL_ENV,
            Some(format!(
                "ORBIT_MODEL_KEY={token}\n{}",
                services_url(gateway)
            )),
        ),
        (
            MODEL_DROP_IN,
            Some(format!("[Service]\nEnvironmentFile=-{MODEL_ENV}\n")),
        ),
        (CODEX_CONFIG, None),
    ]
}

fn services_url(gateway: Ipv4Addr) -> String {
    format!("ORBIT_SERVICES_URL=http://{gateway}:{}\n", crate::PORT)
}

/// Desired files for Conn model routing. Absent contents remove the file, including from copied seeds.
pub fn model_files(config: Option<(Ipv4Addr, &str)>) -> [(&'static str, Option<String>); 3] {
    [
        (
            MODEL_ENV,
            config.map(|(gateway, token)| {
                crate::http::model_environment(gateway, token, &services_url(gateway))
            }),
        ),
        (
            MODEL_DROP_IN,
            config.map(|_| {
                format!(
                    "[Service]\nEnvironmentFile=-{MODEL_ENV}\nUnsetEnvironment=XAI_API_KEY ANTHROPIC_API_KEY OPENAI_API_KEY GEMINI_API_KEY GOOGLE_API_KEY\n"
                )
            }),
        ),
        (CODEX_CONFIG, config.map(|(gateway, _)| codex_config(gateway))),
    ]
}

#[cfg(test)]
mod tests {
    use std::{collections::BTreeMap, net::Ipv4Addr};

    use super::{
        CODEX_CONFIG, CONN_ANTIGRAVITY_API_KEY_SECRET, CONN_SETTINGS_REDACTION_MARKER,
        ConnSettingsUpdate, LEGACY_MODEL_ENV, MODEL_DROP_IN, MODEL_ENV,
        conn_antigravity_secret_path, conn_antigravity_uses_managed_key, conn_secrets_dir,
        conn_settings_path, conn_userdata_dir, is_instance_container, is_orbit_placeholder,
        is_placeholder_for, model_files, reconcile_conn_settings, without_obsolete_codex_provider,
    };

    /// The user layer earlier Instance images carried, with a user's own settings around it.
    const IMAGE_USER_CONFIG: &str = concat!(
        "# my settings\n",
        "check_for_update_on_startup = false\n",
        "model_provider = \"orbit\"\n",
        "model = \"gpt-6.2-sol\"\n",
        "\n",
        "[model_providers.orbit]\n",
        "name = \"Orbit\"\n",
        "base_url = \"http://10.253.0.1:8319/v1\"\n",
        "env_key = \"ORBIT_MODEL_KEY\"\n",
        "wire_api = \"responses\"\n",
        "supports_websockets = false\n",
        "\n",
        "[model_providers.mine]\n",
        "base_url = \"http://127.0.0.1:9000/v1\"\n",
        "\n",
        "[profiles.fast]\n",
        "model_provider = \"orbit\"\n",
        "\n",
        "[projects.\"/srv/workspace\"]\n",
        "trust_level = \"trusted\"\n",
    );

    #[test]
    fn migration_drops_only_the_obsolete_orbit_provider_and_its_selector() {
        assert_eq!(
            without_obsolete_codex_provider(IMAGE_USER_CONFIG).as_deref(),
            Some(concat!(
                "# my settings\n",
                "check_for_update_on_startup = false\n",
                "model = \"gpt-6.2-sol\"\n",
                "\n",
                "[model_providers.mine]\n",
                "base_url = \"http://127.0.0.1:9000/v1\"\n",
                "\n",
                "[profiles.fast]\n",
                "model_provider = \"orbit\"\n",
                "\n",
                "[projects.\"/srv/workspace\"]\n",
                "trust_level = \"trusted\"\n",
            ))
        );
        // The image's own file: nothing but trust remains.
        let image = IMAGE_USER_CONFIG
            .replace("# my settings\n", "")
            .replace("model = \"gpt-6.2-sol\"\n", "")
            .replace(
                "[model_providers.mine]\nbase_url = \"http://127.0.0.1:9000/v1\"\n\n",
                "",
            )
            .replace("[profiles.fast]\nmodel_provider = \"orbit\"\n\n", "");
        assert_eq!(
            without_obsolete_codex_provider(&image).as_deref(),
            Some(
                "check_for_update_on_startup = false\n\n[projects.\"/srv/workspace\"]\ntrust_level = \"trusted\"\n"
            )
        );
    }

    #[test]
    fn migration_leaves_any_other_orbit_provider_alone() {
        let migrated = without_obsolete_codex_provider(IMAGE_USER_CONFIG).unwrap();
        assert_eq!(without_obsolete_codex_provider(&migrated), None, "once");
        for (from, to) in [
            ("env_key = \"ORBIT_MODEL_KEY\"", "env_key = \"MY_KEY\""),
            ("http://10.253.0.1:8319/v1", "https://example.test/v1"),
            (
                "supports_websockets = false\n",
                "supports_websockets = false\nrequest_max_retries = 9\n",
            ),
            ("env_key = \"ORBIT_MODEL_KEY\"\n", ""),
        ] {
            let custom = IMAGE_USER_CONFIG.replace(from, to);
            assert_ne!(custom, IMAGE_USER_CONFIG);
            assert_eq!(without_obsolete_codex_provider(&custom), None, "{to}");
        }
        assert_eq!(
            without_obsolete_codex_provider("model_provider = \"orbit\"\n"),
            None
        );
        assert_eq!(
            without_obsolete_codex_provider("[model_providers.orbit\n"),
            None
        );
    }

    #[test]
    fn services_route_model_env_has_services_url() {
        let gateway = Ipv4Addr::new(10, 253, 7, 1);
        let [(_, env), _, _] = model_files(Some((gateway, "fixture")));
        let env = env.unwrap();
        assert_eq!(
            env.lines()
                .filter(|line| line.starts_with("ORBIT_"))
                .collect::<Vec<_>>(),
            [
                "ORBIT_MODEL_KEY=fixture",
                "ORBIT_SERVICES_URL=http://10.253.7.1:8319"
            ]
        );
        assert_eq!(
            env.strip_suffix("ORBIT_SERVICES_URL=http://10.253.7.1:8319\n")
                .unwrap(),
            crate::container_environment(gateway, "fixture")
        );
    }

    #[test]
    fn services_route_services_lines_without_model_forwarding() {
        assert_eq!(
            super::annotation_files(Ipv4Addr::new(10, 253, 7, 1), "fixture"),
            [
                (
                    MODEL_ENV,
                    Some(
                        "ORBIT_MODEL_KEY=fixture\nORBIT_SERVICES_URL=http://10.253.7.1:8319\n"
                            .into()
                    )
                ),
                (
                    MODEL_DROP_IN,
                    Some(format!("[Service]\nEnvironmentFile=-{MODEL_ENV}\n"))
                ),
                (CODEX_CONFIG, None),
            ]
        );
    }

    #[test]
    fn switching_model_forwarding_removes_every_conn_file() {
        assert_eq!(
            MODEL_ENV,
            "/etc/systemd/system/conn-server.service.d/model.env"
        );
        assert_eq!(LEGACY_MODEL_ENV, "/home/agent/.orbit-model.env");
        assert!(!MODEL_ENV.starts_with("/home/agent"));

        let mut files = BTreeMap::new();
        let mut apply = |config| {
            for (path, contents) in model_files(config) {
                if let Some(contents) = contents {
                    files.insert(path, contents);
                } else {
                    files.remove(path);
                }
            }
            files.clone()
        };
        assert!(apply(None).is_empty());
        let enabled = apply(Some((Ipv4Addr::new(10, 253, 7, 1), "fixture")));
        assert!(enabled[MODEL_ENV].contains("ANTHROPIC_BASE_URL=http://10.253.7.1:8319\n"));
        assert!(enabled[MODEL_ENV].contains("ANTHROPIC_AUTH_TOKEN=fixture\n"));
        assert!(enabled[MODEL_ENV].contains("CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC=1\n"));
        assert!(enabled[MODEL_ENV].contains("ORBIT_MODEL_KEY=fixture\n"));
        assert!(enabled[MODEL_ENV].contains("GOOGLE_GEMINI_BASE_URL=http://10.253.7.1:8319\n"));
        assert!(enabled[MODEL_ENV].contains("GROK_MODELS_BASE_URL=http://10.253.7.1:8319/v1"));
        assert!(enabled[MODEL_ENV].contains("GROK_AUTH_PROVIDER_COMMAND="));
        assert!(enabled[MODEL_ENV].contains("ROUTER_TOKEN=fixture"));
        assert!(enabled[MODEL_DROP_IN].contains(&format!("EnvironmentFile=-{MODEL_ENV}\n")));
        assert!(enabled[MODEL_DROP_IN].contains(
            "UnsetEnvironment=XAI_API_KEY ANTHROPIC_API_KEY OPENAI_API_KEY GEMINI_API_KEY GOOGLE_API_KEY"
        ));
        let codex = &enabled[CODEX_CONFIG];
        assert!(codex.contains("model_provider = \"orbit\"\n"));
        assert!(codex.contains("base_url = \"http://10.253.7.1:8319/v1\"\n"));
        assert!(codex.contains("[model_providers.orbit.auth]\n"));
        assert!(
            !codex.contains("env_key"),
            "env_key hides the router's catalogue"
        );
        assert!(
            !codex.contains("fixture"),
            "the token stays out of the file"
        );
        let command = codex
            .lines()
            .find_map(|line| line.strip_prefix("args = [\"-c\", '"))
            .and_then(|rest| rest.strip_suffix("']"))
            .expect("the auth command's script");
        let printed = std::process::Command::new("/bin/sh")
            .args(["-c", command])
            .env_clear()
            .env("ROUTER_TOKEN", "fixture")
            .output()
            .expect("run the auth command");
        assert!(printed.status.success());
        assert_eq!(printed.stdout, b"fixture");
        assert!(apply(None).is_empty());
    }

    #[test]
    fn conn_provider_paths_and_secret_name_match_conn_schema() {
        use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};

        let expected_secret = format!(
            "provider-config-{}-{}-{}",
            URL_SAFE_NO_PAD.encode("antigravity"),
            URL_SAFE_NO_PAD.encode("antigravity"),
            URL_SAFE_NO_PAD.encode("apiKey"),
        );
        assert_eq!(CONN_ANTIGRAVITY_API_KEY_SECRET, expected_secret);

        assert!(is_instance_container("instance-190"));
        assert_eq!(
            conn_userdata_dir("instance-190").as_deref(),
            Some("/home/agent/.conn/instance-190/userdata")
        );
        assert_eq!(
            conn_settings_path("instance-190").as_deref(),
            Some("/home/agent/.conn/instance-190/userdata/settings.json")
        );
        assert_eq!(
            conn_secrets_dir("instance-190").as_deref(),
            Some("/home/agent/.conn/instance-190/userdata/secrets")
        );
        assert_eq!(
            conn_antigravity_secret_path("instance-190").as_deref(),
            Some(
                "/home/agent/.conn/instance-190/userdata/secrets/provider-config-YW50aWdyYXZpdHk-YW50aWdyYXZpdHk-YXBpS2V5.bin"
            )
        );
        for non_instance in [
            "demo",
            "task-7",
            "instance-",
            "instance-1a",
            "../instance-1",
        ] {
            assert!(!is_instance_container(non_instance), "{non_instance}");
            assert_eq!(conn_settings_path(non_instance), None, "{non_instance}");
            assert_eq!(
                conn_antigravity_secret_path(non_instance),
                None,
                "{non_instance}"
            );
        }
    }

    #[test]
    fn reconcile_conn_settings_provisions_fresh_and_is_idempotent() {
        let ConnSettingsUpdate::Updated(fresh) = reconcile_conn_settings(None) else {
            panic!("fresh settings must be created");
        };
        let parsed: serde_json::Value = serde_json::from_str(&fresh).expect("valid json");
        assert_eq!(parsed["providerInstances"]["grok"]["driver"], "grok");
        assert_eq!(parsed["providerInstances"]["grok"]["enabled"], true);
        assert!(parsed["providerInstances"]["grok"]["config"].is_object());
        assert_eq!(
            parsed["providerInstances"]["antigravity"]["driver"],
            "antigravity"
        );
        assert_eq!(parsed["providerInstances"]["antigravity"]["enabled"], true);
        assert_eq!(
            parsed["providerInstances"]["antigravity"]["config"]["authMethod"],
            "gemini-api-key"
        );
        assert_eq!(
            parsed["providerInstances"]["antigravity"]["config"]["apiKey"],
            CONN_SETTINGS_REDACTION_MARKER
        );
        assert_eq!(
            reconcile_conn_settings(Some(&fresh)),
            ConnSettingsUpdate::Unchanged
        );

        let ConnSettingsUpdate::Updated(from_empty) = reconcile_conn_settings(Some("{}")) else {
            panic!("empty object must be populated");
        };
        assert_eq!(from_empty, fresh);
    }

    #[test]
    fn reconcile_conn_settings_preserves_unrelated_settings_opt_outs_and_custom_auth() {
        // Explicit disables and custom auth choices survive reconcile without rewriting or restarting Conn.
        let opted_out = serde_json::json!({
            "defaultThreadEnvMode": "worktree",
            "theme": "midnight",
            "providerInstances": {
                "claudeAgent": {
                    "driver": "claudeAgent",
                    "enabled": true,
                    "displayName": "Work Claude",
                    "config": {"customModels": ["claude-opus-custom"]}
                },
                "codex": {
                    "driver": "codex",
                    "enabled": true,
                    "config": {"binaryPath": "/custom/codex"}
                },
                "personalAgy": {
                    "driver": "antigravity",
                    "enabled": false,
                    "config": {"authMethod": "oauth-personal"}
                },
                "grok": {
                    "driver": "grok",
                    "enabled": false,
                    "displayName": "Team Grok",
                    "accentColor": "#ff6600",
                    "environment": [{"name": "EXTRA_FLAG", "value": "1", "sensitive": false}],
                    "config": {"customModels": [{"slug": "grok-custom"}]}
                },
                "antigravity": {
                    "driver": "antigravity",
                    "enabled": true,
                    "displayName": "Personal OAuth Antigravity",
                    "config": {
                        "authMethod": "oauth-personal",
                        "binaryPath": "/custom/agy"
                    }
                }
            }
        });
        let raw_opted_out = serde_json::to_string_pretty(&opted_out).unwrap();
        assert_eq!(
            reconcile_conn_settings(Some(&raw_opted_out)),
            ConnSettingsUpdate::Unchanged,
            "explicit opt-outs and custom auth must never be overwritten"
        );
        assert!(!conn_antigravity_uses_managed_key(&raw_opted_out));

        // Explicit disable on Antigravity (including legacy config.enabled: false) and secret references also stay.
        for preserved in [
            serde_json::json!({
                "providerInstances": {
                    "grok": {"driver": "grok", "enabled": true, "config": {}},
                    "antigravity": {"driver": "antigravity", "enabled": false, "config": {}}
                }
            }),
            serde_json::json!({
                "providerInstances": {
                    "grok": {"driver": "grok", "config": {"enabled": false}},
                    "antigravity": {"driver": "antigravity", "config": {"enabled": false}}
                }
            }),
            serde_json::json!({
                "providerInstances": {
                    "grok": {"driver": "grok", "enabled": true, "config": {}},
                    "antigravity": {
                        "driver": "antigravity",
                        "enabled": true,
                        "config": {
                            "authMethod": "gemini-api-key",
                            "apiKey": {"provider": "1password", "reference": "op://dev/gemini/key"}
                        }
                    }
                }
            }),
        ] {
            let raw = serde_json::to_string_pretty(&preserved).unwrap();
            assert_eq!(
                reconcile_conn_settings(Some(&raw)),
                ConnSettingsUpdate::Unchanged,
                "{raw}"
            );
            assert!(!conn_antigravity_uses_managed_key(&raw), "{raw}");
        }

        // Existing instance with unrelated settings/providers and missing grok/antigravity gets defaults added cleanly.
        let existing = serde_json::json!({
            "defaultThreadEnvMode": "worktree",
            "theme": "midnight",
            "providerInstances": {
                "claudeAgent": {
                    "driver": "claudeAgent",
                    "enabled": true,
                    "displayName": "Work Claude",
                    "config": {"customModels": ["claude-opus-custom"]}
                },
                "codex": {
                    "driver": "codex",
                    "enabled": true,
                    "config": {"binaryPath": "/custom/codex"}
                }
            }
        });
        let raw = serde_json::to_string_pretty(&existing).unwrap();
        let ConnSettingsUpdate::Updated(updated) = reconcile_conn_settings(Some(&raw)) else {
            panic!("missing default providers must be populated");
        };
        let parsed: serde_json::Value = serde_json::from_str(&updated).unwrap();
        assert_eq!(parsed["defaultThreadEnvMode"], "worktree");
        assert_eq!(parsed["theme"], "midnight");
        assert_eq!(
            parsed["providerInstances"]["claudeAgent"],
            existing["providerInstances"]["claudeAgent"]
        );
        assert_eq!(
            parsed["providerInstances"]["codex"],
            existing["providerInstances"]["codex"]
        );
        assert_eq!(parsed["providerInstances"]["grok"]["enabled"], true);
        assert_eq!(parsed["providerInstances"]["antigravity"]["enabled"], true);
        assert_eq!(
            parsed["providerInstances"]["antigravity"]["config"]["authMethod"],
            "gemini-api-key"
        );
        assert_eq!(
            parsed["providerInstances"]["antigravity"]["config"]["apiKey"],
            CONN_SETTINGS_REDACTION_MARKER
        );
        assert!(conn_antigravity_uses_managed_key(&updated));
        assert_eq!(
            reconcile_conn_settings(Some(&updated)),
            ConnSettingsUpdate::Unchanged
        );
    }

    #[test]
    fn reconcile_conn_settings_leaves_invalid_json_untouched_and_placeholder_check_is_scoped() {
        for bad in [
            "",
            "{not json",
            "[]",
            r#"{"providerInstances": "bad"}"#,
            r#"{"providerInstances": {"grok": 42}}"#,
            r#"{"providerInstances": {"antigravity": {"config": "bad"}}}"#,
        ] {
            assert_eq!(
                reconcile_conn_settings(Some(bad)),
                ConnSettingsUpdate::Invalid,
                "{bad}"
            );
        }

        let token = crate::placeholder("seed-a", "instance-7");
        assert!(is_placeholder_for(token.as_bytes(), "instance-7"));
        assert!(is_orbit_placeholder(token.as_bytes()));
        assert!(!is_placeholder_for(token.as_bytes(), "instance-8"));
        assert!(!is_placeholder_for(
            b"user-personal-gemini-key",
            "instance-7"
        ));
        assert!(!is_orbit_placeholder(b"user-personal-gemini-key"));
        assert!(!is_orbit_placeholder(
            b"demo.AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA"
        ));
        assert!(!is_placeholder_for(b"instance-7.short", "instance-7"));
    }

    /// A Hub-issued credential (32 random bytes, never a seed HMAC) is Orbit-managed exactly like a seed placeholder,
    /// whichever Instance it names; a personal key, a near miss or anything longer than a credential is not.
    #[test]
    fn hub_issued_credentials_are_orbit_managed_and_personal_keys_are_not() {
        use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};

        let issued =
            |id: i64, fill: u8| format!("instance-{id}.{}", URL_SAFE_NO_PAD.encode([fill; 32]));
        let own = issued(7, 0x5a);
        let borrowed = issued(8, 0xa5);
        assert!(is_placeholder_for(own.as_bytes(), "instance-7"));
        assert!(is_orbit_placeholder(own.as_bytes()));
        assert!(!is_placeholder_for(borrowed.as_bytes(), "instance-7"));
        assert!(is_orbit_placeholder(borrowed.as_bytes()));
        let widest = issued(i64::MAX, 1);
        assert_eq!(widest.len(), super::CREDENTIAL_MAX_LEN);
        assert!(is_orbit_placeholder(widest.as_bytes()));
        for personal in [
            format!("{own}\n"),
            format!("{own}x"),
            format!("x{own}"),
            format!("instance-7.{}", URL_SAFE_NO_PAD.encode([1_u8; 33])),
            format!("instance-7.{}", "A".repeat(super::CREDENTIAL_MAX_LEN)),
            "AIzaSyPersonalGeminiKey0000000000000000".to_owned(),
        ] {
            assert!(!is_orbit_placeholder(personal.as_bytes()), "{personal}");
            assert!(
                !is_placeholder_for(personal.as_bytes(), "instance-7"),
                "{personal}"
            );
        }
    }
}
