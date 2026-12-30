//! Build-time pins from the Core YAML machine recipe.

use orbit_proto::role_settings::LinuxArchitecture;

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
    /// The Linux x86_64 artifact.
    pub artifact: Artifact,
    /// The Linux ARM64 artifact, when published and pinned in Core YAML.
    pub linux_arm64: Option<Artifact>,
}

impl Minor {
    /// The artifact for `arch`, or `None` when no verified build is pinned for `arch` yet.
    #[must_use]
    pub const fn for_arch(&self, arch: LinuxArchitecture) -> Option<Artifact> {
        match arch {
            LinuxArchitecture::X86_64 => Some(self.artifact),
            LinuxArchitecture::Aarch64 => self.linux_arm64,
        }
    }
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

/// The pinned Caddy Debian package for `arch`.
#[must_use]
pub const fn caddy_deb(arch: LinuxArchitecture) -> Artifact {
    match arch {
        LinuxArchitecture::X86_64 => CADDY_DEB,
        LinuxArchitecture::Aarch64 => CADDY_DEB_LINUX_ARM64,
    }
}

/// The pinned Node.js archive for `arch`.
#[must_use]
pub const fn node(arch: LinuxArchitecture) -> Artifact {
    match arch {
        LinuxArchitecture::X86_64 => NODE,
        LinuxArchitecture::Aarch64 => NODE_LINUX_ARM64,
    }
}

/// The pinned Vite+ (`vp`) archive for `arch`.
#[must_use]
pub const fn vp_cli(arch: LinuxArchitecture) -> Artifact {
    match arch {
        LinuxArchitecture::X86_64 => VP_CLI,
        LinuxArchitecture::Aarch64 => VP_CLI_LINUX_ARM64,
    }
}

/// The pinned Mailpit release tarball for `arch`.
#[must_use]
pub const fn mailpit_tarball(arch: LinuxArchitecture) -> Artifact {
    match arch {
        LinuxArchitecture::X86_64 => MAILPIT_TARBALL,
        LinuxArchitecture::Aarch64 => MAILPIT_TARBALL_LINUX_ARM64,
    }
}

/// The native Incus metapackage, base and client.
#[must_use]
pub const fn incus_debs(arch: LinuxArchitecture) -> (Artifact, Artifact, Artifact) {
    match arch {
        LinuxArchitecture::X86_64 => (INCUS_DEB, INCUS_BASE_DEB, INCUS_CLIENT_DEB),
        LinuxArchitecture::Aarch64 => (
            INCUS_DEB_LINUX_ARM64,
            INCUS_BASE_DEB_LINUX_ARM64,
            INCUS_CLIENT_DEB_LINUX_ARM64,
        ),
    }
}

/// The Debian packages the role steps install from a pinned `.deb`, by artifact. A Tool never writes them.
pub const DEB_PACKAGES: &[(&Artifact, &str)] = &[
    (&CADDY_DEB, "caddy"),
    (&CADDY_DEB_LINUX_ARM64, "caddy"),
    (&INCUS_DEB_LINUX_ARM64, "incus"),
    (&INCUS_BASE_DEB_LINUX_ARM64, "incus-base"),
    (&INCUS_CLIENT_DEB_LINUX_ARM64, "incus-client"),
    (&INCUS_DEB, "incus"),
    (&INCUS_BASE_DEB, "incus-base"),
    (&INCUS_CLIENT_DEB, "incus-client"),
];

#[cfg(test)]
mod tests {
    use orbit_proto::role_settings::LinuxArchitecture;

    use super::{
        BUN_DEFAULT, PHP_DEFAULT, bun, caddy_deb, incus_debs, mailpit_tarball, node, php, vp_cli,
    };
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
        for target in [Target::LinuxX64, Target::LinuxArm64, Target::DarwinArm64] {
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

    #[test]
    fn linux_arm64_pins_are_distinct_from_x86_64_and_never_fake_missing_releases() {
        let x64 = LinuxArchitecture::X86_64;
        let arm64 = LinuxArchitecture::Aarch64;
        assert_ne!(caddy_deb(x64), caddy_deb(arm64));
        assert!(caddy_deb(arm64).url.ends_with("_linux_arm64.deb"));
        assert_ne!(node(x64), node(arm64));
        assert!(node(arm64).url.ends_with("-linux-arm64.tar.xz"));
        assert_ne!(vp_cli(x64), vp_cli(arm64));
        assert!(
            vp_cli(arm64)
                .url
                .ends_with("vp-aarch64-unknown-linux-gnu.tar.gz")
        );
        assert_ne!(mailpit_tarball(x64), mailpit_tarball(arm64));
        assert!(
            mailpit_tarball(arm64)
                .url
                .ends_with("mailpit-linux-arm64.tar.gz")
        );

        let bun_default = bun(BUN_DEFAULT).unwrap();
        let bun_arm64 = bun_default.for_arch(arm64).unwrap();
        assert_ne!(bun_arm64, bun_default.for_arch(x64).unwrap());
        assert!(bun_arm64.url.ends_with("/bun-linux-aarch64.zip"));

        let php_default = php(PHP_DEFAULT).unwrap();
        let php_arm64 = php_default.for_arch(arm64).unwrap();
        assert_ne!(php_arm64, php_default.for_arch(x64).unwrap());
        assert!(php_arm64.url.ends_with("-linux-aarch64.tar.gz"));
        assert_ne!(incus_debs(x64), incus_debs(arm64));
        let (vm, base, client) = incus_debs(arm64);
        for pin in [vm, base, client] {
            assert!(pin.url.ends_with("_arm64.deb"));
        }
    }
}
