//! Build-time pins from the Core YAML machine recipe.

/// One downloadable file and its SHA-256.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Artifact {
    pub url: &'static str,
    pub sha256: &'static str,
}

/// One pinned minor of a versioned runtime: the patch release a node installs for it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Minor {
    /// `major.minor`, the name of the live link (`php/8.5`).
    pub minor: &'static str,
    /// The patch release, the name of its folder (`php/8.5.13`).
    pub version: &'static str,
    pub artifact: Artifact,
}

include!(concat!(env!("OUT_DIR"), "/core_pins.rs"));

/// The pinned PHP minor `minor`.
pub fn php(minor: &str) -> Option<&'static Minor> {
    PHP_MINORS.iter().find(|m| m.minor == minor)
}

/// The pinned Bun minor `minor`.
pub fn bun(minor: &str) -> Option<&'static Minor> {
    BUN_MINORS.iter().find(|m| m.minor == minor)
}

/// The Debian packages the role steps fetch and install from a pinned `.deb`, by artifact. A Tool never writes them.
pub const DEB_PACKAGES: &[(&Artifact, &str)] = &[
    (&CADDY_DEB, "caddy"),
    (&INCUS_DEB, "incus"),
    (&INCUS_BASE_DEB, "incus-base"),
    (&INCUS_CLIENT_DEB, "incus-client"),
];

#[cfg(test)]
mod tests {
    use crate::provider_cli::{AgentCli, Target};

    /// The approved AI Router and models are records for the rollout. The agent compiles in only
    /// the machine pins, and of the providers it installs exactly the four CLIs.
    #[test]
    fn no_machine_installs_the_approved_router_or_models() {
        let generated = include_str!(concat!(env!("OUT_DIR"), "/core_pins.rs"));
        let approved = &orbit_core_yaml::recipe().approved;
        let router = &approved.ai_router;
        for value in [&router.url, &router.sha256] {
            assert!(!generated.contains(value.as_str()), "{value}");
        }
        assert!(!generated.contains("CLIProxyAPI"));
        for id in approved.models.values().flat_map(|models| models.values()) {
            assert!(!generated.contains(id.as_str()), "{id}");
        }
        for target in [Target::LinuxX64, Target::DarwinArm64] {
            assert_eq!(
                target
                    .pins(&orbit_proto::provider_cli::ApprovedSet::core())
                    .map(|pin| pin.cli),
                [
                    AgentCli::Claude,
                    AgentCli::Codex,
                    AgentCli::Agy,
                    AgentCli::Grok
                ]
            );
        }
    }
}
