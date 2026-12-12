use std::net::Ipv4Addr;

/// Scoped model forwarding environment for a development Instance's Conn Server.
/// Lives in the root-owned systemd drop-in directory so `agent` cannot replace it with a symlink;
/// systemd reads `EnvironmentFile=` as root before dropping privileges to `User=agent`.
pub const MODEL_ENV: &str = "/etc/systemd/system/conn-server.service.d/model.env";
/// Legacy location inside `/home/agent` removed during sync and snapshot creation.
pub const LEGACY_MODEL_ENV: &str = "/home/agent/.orbit-model.env";
const MODEL_DROP_IN: &str = "/etc/systemd/system/conn-server.service.d/90-orbit-model.conf";
/// Codex's system configuration layer, under the user's `~/.codex/config.toml`. It holds no secret.
pub const CODEX_CONFIG: &str = "/etc/codex/config.toml";

/// Codex's provider for the bridge forwarder. Codex fetches a custom provider's model catalogue
/// (`/v1/models?client_version=`) only when the provider authenticates with `auth.command`; with `env_key` it shows its
/// built-in list. The command prints `ROUTER_TOKEN`, which Codex inherits from the Conn Server, so the token never
/// enters the file.
fn codex_config(gateway: Ipv4Addr) -> String {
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

    use super::{CODEX_CONFIG, LEGACY_MODEL_ENV, MODEL_DROP_IN, MODEL_ENV, model_files};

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
