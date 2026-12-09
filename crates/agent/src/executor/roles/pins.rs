//! Build-time pins from the Core YAML machine recipe.

/// One downloadable file and its SHA-256.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Artifact {
    pub url: &'static str,
    pub sha256: &'static str,
}

include!(concat!(env!("OUT_DIR"), "/core_pins.rs"));

/// PHP minor version, as the runtime folder names its part.
pub const PHP_VERSION: &str = orbit_proto::DEV_PHP_VERSION;

/// The Debian packages the role steps fetch and install from a pinned `.deb`, by artifact. A Tool never writes them.
pub const DEB_PACKAGES: &[(&Artifact, &str)] = &[
    (&CADDY_DEB, "caddy"),
    (&INCUS_BASE_DEB, "incus-base"),
    (&INCUS_CLIENT_DEB, "incus-client"),
];
