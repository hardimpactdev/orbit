//! Which macOS Tool managers install an exact pinned version. The Gateway refuses a pin for any other macOS manager at
//! admission, and the macOS agent installs `<package>@<version>` for these.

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

/// Orbit Tools in dependency order. Homebrew supplies npm with Node and takes no exact pin.
pub fn device_tools() -> Vec<crate::state::DesiredTool> {
    [
        ("brew", "node", None),
        ("npm", "expo-device-hub", Some("0.22.1")),
        ("npm", "agent-device", Some("0.21.36")),
    ]
    .into_iter()
    .map(|(manager, package, version)| crate::state::DesiredTool {
        manager: manager.into(),
        package: package.into(),
        desired_version: version.map(str::to_owned),
        version_constraint: None,
    })
    .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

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
