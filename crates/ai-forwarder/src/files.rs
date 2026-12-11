use std::net::Ipv4Addr;

/// Scoped model forwarding environment for a development Instance's Conn Server.
/// Lives in the root-owned systemd drop-in directory so `agent` cannot replace it with a symlink;
/// systemd reads `EnvironmentFile=` as root before dropping privileges to `User=agent`.
pub const MODEL_ENV: &str = "/etc/systemd/system/conn-server.service.d/model.env";
/// Legacy location inside `/home/agent` removed during sync and snapshot creation.
pub const LEGACY_MODEL_ENV: &str = "/home/agent/.orbit-model.env";
const MODEL_DROP_IN: &str = "/etc/systemd/system/conn-server.service.d/90-orbit-model.conf";

/// Desired files for Conn model routing. Absent contents remove the file, including from copied seeds.
pub fn model_files(config: Option<(Ipv4Addr, &str)>) -> [(&'static str, Option<String>); 2] {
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
    ]
}

#[cfg(test)]
mod tests {
    use std::{collections::BTreeMap, net::Ipv4Addr};

    use super::{LEGACY_MODEL_ENV, MODEL_DROP_IN, MODEL_ENV, model_files};

    #[test]
    fn switching_model_forwarding_removes_both_conn_files() {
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
        assert!(apply(None).is_empty());
    }
}
