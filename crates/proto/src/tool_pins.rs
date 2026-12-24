//! Which macOS Tool managers install an exact pinned version. The Gateway refuses a pin for any other macOS manager at
//! admission, and the macOS agent installs `<package>@<version>` for these.

/// A Tool a Mac with Simulators on needs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DeviceTool {
    pub manager: &'static str,
    pub package: &'static str,
    /// The exact version, or `None` for whatever the manager installs.
    pub version: Option<&'static str>,
}

/// The Tools behind a Mac's devices, in install order: Homebrew's Node carries the `npm` the others install with.
/// Homebrew installs no exact version, so only the npm packages are pinned.
pub const DEVICE_TOOLS: [DeviceTool; 3] = [
    DeviceTool {
        manager: "brew",
        package: "node",
        version: None,
    },
    // The engine that serves simulators and emulators.
    DeviceTool {
        manager: "npm",
        package: "expo-device-hub",
        version: Some("0.22.1"),
    },
    DeviceTool {
        manager: "npm",
        package: "agent-device",
        version: Some("0.21.36"),
    },
];

/// The macOS managers that install an exact `desired_version`.
pub const MACOS_EXACT_PIN_MANAGERS: [&str; 4] = ["npm", "pnpm", "bun", "vp"];

/// Whether the macOS manager `manager` installs an exact pinned version.
pub fn macos_pins_exact_version(manager: &str) -> bool {
    MACOS_EXACT_PIN_MANAGERS.contains(&manager)
}

/// An exact version a macOS manager can take after `@`: 1 to 64 letters, digits, `.`, `_`, `+` or `-`, starting with a
/// letter or digit. It never holds a range, a tag separator or shell syntax.
pub fn valid_exact_version(version: &str) -> bool {
    (1..=64).contains(&version.len())
        && version.starts_with(|c: char| c.is_ascii_alphanumeric())
        && version
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._+-".contains(&b))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn devices_tools_pin_exact_npm_versions_after_unpinned_node() {
        let [node, npm @ ..] = DEVICE_TOOLS;
        assert_eq!((node.manager, node.package), ("brew", "node"));
        assert_eq!(node.version, None);
        for tool in npm {
            assert!(macos_pins_exact_version(tool.manager));
            assert!(tool.version.is_some_and(valid_exact_version), "{tool:?}");
        }
    }

    #[test]
    fn only_registry_managers_pin_and_versions_stay_exact() {
        for manager in ["npm", "pnpm", "bun", "vp"] {
            assert!(macos_pins_exact_version(manager));
        }
        for manager in ["brew", "brew-cask", "mas", "composer", "uv", "cargo", "apt"] {
            assert!(!macos_pins_exact_version(manager));
        }
        for version in ["1.2.3", "2.0.0-beta.1", "1.0.0+build.5"] {
            assert!(valid_exact_version(version), "{version}");
        }
        for version in [
            "",
            "^1.2",
            ">=1",
            "1.x || 2",
            "-1",
            "1 2",
            "latest@next",
            "1;rm",
        ] {
            assert!(!valid_exact_version(version), "{version}");
        }
    }
}
