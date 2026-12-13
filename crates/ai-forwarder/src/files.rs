use std::net::Ipv4Addr;

use toml_edit::{DocumentMut, Item};

/// Scoped model forwarding environment for a development Instance's Conn Server.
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

/// Desired files for Conn model routing. Absent contents remove the file, including from copied seeds.
pub fn model_files(config: Option<(Ipv4Addr, &str)>) -> [(&'static str, Option<String>); 3] {
    [
        (
            MODEL_ENV,
            config.map(|(gateway, token)| crate::container_environment(gateway, token)),
        ),
        (
            MODEL_DROP_IN,
            config.map(|_| {
                format!(
                    "[Service]\nEnvironmentFile=-{MODEL_ENV}\nUnsetEnvironment=XAI_API_KEY ANTHROPIC_API_KEY OPENAI_API_KEY\n"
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
        CODEX_CONFIG, LEGACY_MODEL_ENV, MODEL_DROP_IN, MODEL_ENV, model_files,
        without_obsolete_codex_provider,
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
        assert!(enabled[MODEL_ENV].contains("GROK_MODELS_BASE_URL=http://10.253.7.1:8319/v1"));
        assert!(enabled[MODEL_ENV].contains("GROK_AUTH_PROVIDER_COMMAND="));
        assert!(enabled[MODEL_ENV].contains("ROUTER_TOKEN=fixture"));
        assert!(enabled[MODEL_DROP_IN].contains(&format!("EnvironmentFile=-{MODEL_ENV}\n")));
        assert!(
            enabled[MODEL_DROP_IN]
                .contains("UnsetEnvironment=XAI_API_KEY ANTHROPIC_API_KEY OPENAI_API_KEY")
        );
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
}
