//! Compile the machine recipe into the agent's typed role constants.

use std::{env, fmt::Write as _, fs, path::PathBuf};

use orbit_core_yaml::{Recipe, SOURCE};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    println!("cargo:rerun-if-changed=../core-yaml/core.yaml");
    let recipe = Recipe::parse(SOURCE)?;
    let mut constants = String::new();
    for (name, identifier) in [
        ("caddy", "CADDY_VERSION"),
        ("node", "NODE_VERSION"),
        ("php-data-bridge", "PHP_DATA_BRIDGE_VERSION"),
        ("composer", "COMPOSER_VERSION"),
        ("vp", "VITE_PLUS_VERSION"),
        ("claude-code", "CLAUDE_CODE_VERSION"),
        ("codex", "CODEX_VERSION"),
        ("agy", "AGY_VERSION"),
        ("grok", "GROK_VERSION"),
        ("incus", "INCUS_VERSION"),
        ("mailpit", "MAILPIT_VERSION"),
    ] {
        let version = recipe.packages[name].version.as_deref().ok_or(name)?;
        writeln!(constants, "pub const {identifier}: &str = {version:?};")?;
    }
    let image = recipe.packages["reverb"]
        .image
        .as_deref()
        .ok_or("reverb image")?;
    writeln!(constants, "pub const REVERB_IMAGE: &str = {image:?};")?;
    for (name, identifier) in [("php", "PHP"), ("bun", "BUN")] {
        let catalog = recipe
            .catalog(name)
            .ok_or_else(|| format!("Core YAML pins no {name} minors"))?;
        writeln!(
            constants,
            "pub const {identifier}_DEFAULT: &str = {:?};",
            catalog.default
        )?;
        writeln!(constants, "pub const {identifier}_MINORS: &[Minor] = &[")?;
        for (minor, pin) in catalog.minors {
            let linux_arm64 = match &pin.linux_arm64 {
                Some(arm64) => format!(
                    "Some(Artifact {{ url: {:?}, sha256: {:?} }})",
                    arm64.url, arm64.sha256
                ),
                None => "None".to_owned(),
            };
            writeln!(
                constants,
                "    Minor {{ minor: {minor:?}, version: {:?}, artifact: Artifact {{ url: {:?}, sha256: {:?} }}, linux_arm64: {linux_arm64} }},",
                pin.version, pin.url, pin.sha256
            )?;
        }
        writeln!(constants, "];")?;
    }
    for (identifier, pin) in recipe
        .packages
        .values()
        .flat_map(|package| &package.artifacts)
    {
        if identifier.is_empty()
            || !identifier.as_bytes()[0].is_ascii_uppercase()
            || !identifier
                .bytes()
                .all(|byte| byte.is_ascii_uppercase() || byte.is_ascii_digit() || byte == b'_')
        {
            return Err(format!("invalid Core YAML artifact identifier {identifier:?}").into());
        }
        writeln!(
            constants,
            "pub const {identifier}: Artifact = Artifact {{ url: {:?}, sha256: {:?} }};",
            pin.url, pin.sha256
        )?;
    }
    fs::write(
        PathBuf::from(env::var("OUT_DIR")?).join("core_pins.rs"),
        constants,
    )?;
    Ok(())
}
