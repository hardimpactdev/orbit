//! Pinned versions, copied from Orbit so both run the same software.
//!
//! - Caddy: `apps/gateway/app/Infrastructure/Nodes/AgentCaddyPackage.php` (`RELEASE`, `AMD64_SHA256`).
//! - Static PHP with FrankenPHP: Orbit's build (`instances.php` in `core.yaml`), ported to `tools/static-php/` with
//!   mbregex and published as a release of this repository.
//! - Composer: `instances.runtime.composer` in `apps/gateway/resources/machine-software/core.yaml`.
//! - PostgreSQL: `DatabaseDriver::Pgsql => '18'` in `StoreDatabaseServerRequest.php`.
//! - Reverb: `websocket.repository` and `websocket.ref` in `apps/gateway/config/orbit.php`.

/// One downloadable file and its SHA-256.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Artifact {
    pub url: &'static str,
    pub sha256: &'static str,
}

pub const CADDY_VERSION: &str = "2.11.7";
pub const CADDY_DEB: Artifact = Artifact {
    url: "https://github.com/caddyserver/caddy/releases/download/v2.11.7/caddy_2.11.7_linux_amd64.deb",
    sha256: "a22b914ffd1958da42bc7ab13b7b62c6100634e0798ab594891d2d61d53ba749",
};

/// PHP minor version, as the runtime folder names its part (`php/8.5`).
pub const PHP_VERSION: &str = "8.5";
/// The static glibc PHP 8.5.13 build with FrankenPHP 1.13.5 and mbstring's regex functions (`bin/php`,
/// `bin/frankenphp`, `modules/pcov.so`): the release of `tools/static-php/definition.json`.
pub const STATIC_PHP: Artifact = Artifact {
    url: "https://github.com/hardimpactdev/orbit-omega/releases/download/static-php-8.5.13-92bbfbb4cb2b/static-php-8.5.13-92bbfbb4cb2b-linux-x86_64.tar.gz",
    sha256: "2fce2fdae7021d3a441b544e9c9bfec33183ab3db023b2564e4d7d34006faa57",
};

/// Composer 2.9.5.
pub const COMPOSER: Artifact = Artifact {
    url: "https://getcomposer.org/download/2.9.5/composer.phar",
    sha256: "c86ce603fe836bf0861a38c93ac566c8f1e69ac44b2445d9b7a6a17ea2e9972a",
};

/// PostgreSQL 18 (`postgres:18`), pinned to its multi-platform index digest.
pub const POSTGRES_IMAGE: &str =
    "postgres@sha256:64c8b0d31e4ab6ea665e8426ea406a94bf52de3c05b3a4a8bf713704eefa9328";
/// The major version [`POSTGRES_IMAGE`] runs.
pub const POSTGRES_MAJOR: &str = "18";

pub const REVERB_REPOSITORY: &str = "https://github.com/hardimpactdev/orbit-reverb.git";
pub const REVERB_REF: &str = "713bceace83d314cbafc707c341e4f8d5e19c3aa";

/// Incus 7.0.2 (LTS 7.0), the daemon and the client: Orbit's `incus-base` and `incus-client` pins in `core.yaml`, the
/// packages its Instance fleet Nodes install (the metapackage `incus` only adds the VM tools a container host does not need).
/// The URLs are Orbit's `artifact_mirror`, which Orbit tries first; upstream no longer serves this build.
pub const INCUS_VERSION: &str = "7.0.2";
pub const INCUS_BASE_DEB: Artifact = Artifact {
    url: "https://github.com/hardimpactdev/orbit/releases/download/php-build-mirror/incus-base_a64fcd5215ae336785dd762b29dbf2e49f0db8ec4023c95d772158c1403a4b2c.deb",
    sha256: "a64fcd5215ae336785dd762b29dbf2e49f0db8ec4023c95d772158c1403a4b2c",
};
pub const INCUS_CLIENT_DEB: Artifact = Artifact {
    url: "https://github.com/hardimpactdev/orbit/releases/download/php-build-mirror/incus-client_4b0c96d519e443b8d782558d5100483f434c85a3712fcf46d2d00c6b5b128128.deb",
    sha256: "4b0c96d519e443b8d782558d5100483f434c85a3712fcf46d2d00c6b5b128128",
};

/// The Debian packages the role steps fetch and install from a pinned `.deb`, by artifact. A Tool never writes them.
pub const DEB_PACKAGES: &[(&Artifact, &str)] = &[
    (&CADDY_DEB, "caddy"),
    (&INCUS_BASE_DEB, "incus-base"),
    (&INCUS_CLIENT_DEB, "incus-client"),
];

/// Mailpit 1.34.1, the development mail catcher on every app-dev node. Orbit ran it as a node Docker Process named
/// `mailpit` (`instances.mailpit`) without a pin; Omega installs the upstream release tarball as a release Tool.
pub const MAILPIT_VERSION: &str = "1.34.1";
pub const MAILPIT_TARBALL: Artifact = Artifact {
    url: "https://github.com/axllent/mailpit/releases/download/v1.34.1/mailpit-linux-amd64.tar.gz",
    sha256: "018fb5d931f8d3725ea46839622fcb89ab2440a104186c7f410a74ada04895cc",
};

#[cfg(test)]
mod tests {
    use super::*;

    const DEFINITION: &str = include_str!("../../../../../tools/static-php/definition.json");

    #[test]
    fn static_php_is_the_published_build_of_the_definition() {
        let definition: serde_json::Value =
            serde_json::from_str(DEFINITION).expect("definition.json");
        let version = &definition["versions"][PHP_VERSION];
        let url = version["url"]
            .as_str()
            .expect("the definition records its release URL");
        assert_eq!(STATIC_PHP.url, url);
        let build = version["build"]
            .as_str()
            .expect("the definition records its build id");
        let tag = format!(
            "static-php-{}-{}",
            version["php_version"].as_str().expect("php_version"),
            &build[..12]
        );
        assert_eq!(
            STATIC_PHP.url,
            format!(
                "https://github.com/hardimpactdev/orbit-omega/releases/download/{tag}/{tag}-linux-x86_64.tar.gz"
            )
        );
        assert_eq!(STATIC_PHP.sha256.len(), 64);
        assert!(
            STATIC_PHP
                .sha256
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
        );
    }
}
