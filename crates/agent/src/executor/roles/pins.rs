//! Pinned versions, copied from Orbit so both run the same software.
//!
//! - Caddy: `apps/gateway/app/Infrastructure/Nodes/AgentCaddyPackage.php` (`RELEASE`, `AMD64_SHA256`).
//! - Static PHP with FrankenPHP, Composer, Node and Vite+: `instances.php`, `instances.runtime.{composer,node,vite-plus}`
//!   and `tools.{node,vp,vp-cli}` in `apps/gateway/resources/machine-software/core.yaml`, with
//!   `vite-plus-package-lock.json` (`node/runtime/vite-plus-package-lock.json`).
//! - PostgreSQL: `DatabaseDriver::Pgsql => '18'` in `StoreDatabaseServerRequest.php`.
//! - Reverb: `websocket.repository` and `websocket.ref` in `apps/gateway/config/orbit.php`.
//! - Conn Server: the newest `linux_x64` release in `apps/gateway/resources/machine-software/conn-server-releases.yaml`.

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
/// The static glibc PHP 8.5.13 build with FrankenPHP 1.13.5 (`bin/php`, `bin/frankenphp`).
pub const STATIC_PHP: Artifact = Artifact {
    url: "https://github.com/hardimpactdev/orbit/releases/download/static-php-8.5.13-d69ff4238198/static-php-8.5.13-d69ff4238198-linux-x86_64.tar.gz",
    sha256: "d164b4031250e4d08fef5be9d94da22ff72d65b9f21e84c9450a713140dac450",
};

/// Composer 2.9.5.
pub const COMPOSER: Artifact = Artifact {
    url: "https://getcomposer.org/download/2.9.5/composer.phar",
    sha256: "c86ce603fe836bf0861a38c93ac566c8f1e69ac44b2445d9b7a6a17ea2e9972a",
};

/// Node.js 24.22.1 (`tools.node` and `instances.runtime.node` in Orbit's `core.yaml`).
pub const NODE_VERSION: &str = "24.22.1";
pub const NODE: Artifact = Artifact {
    url: "https://nodejs.org/dist/v24.22.1/node-v24.22.1-linux-x64.tar.xz",
    sha256: "6c172a9ab6718f7b801fb5a7bd486af2ee5e32758086a04b84fcce2aa77095e6",
};

/// Vite+ 1.4.0 (`tools.vp-cli`, `tools.vp` and `instances.runtime.vite-plus` in Orbit's `core.yaml`).
pub const VITE_PLUS_VERSION: &str = "1.4.0";
pub const VP_CLI: Artifact = Artifact {
    url: "https://github.com/voidzero-dev/vite-plus/releases/download/v1.4.0/vp-x86_64-unknown-linux-gnu.tar.gz",
    sha256: "992558abc9621384434a22d80e06e117615680f14a3e17a58eb287fd30a07694",
};
/// SHA-256 of `node/runtime/vite-plus-package-lock.json` (`tools.vp.lock_sha256` in Orbit's `core.yaml`).
pub const VITE_PLUS_LOCK_SHA256: &str =
    "e7f3f6faaf20a62d2860fe195d3a6fac894f53038b1d096fb45824b0656a054a";

/// PostgreSQL 18 (`postgres:18`), pinned to its multi-platform index digest.
pub const POSTGRES_IMAGE: &str =
    "postgres@sha256:64c8b0d31e4ab6ea665e8426ea406a94bf52de3c05b3a4a8bf713704eefa9328";
/// The major version [`POSTGRES_IMAGE`] runs.
pub const POSTGRES_MAJOR: &str = "18";

/// MySQL 8.4 (`mysql:8.4`), pinned to its multi-platform index digest.
pub const MYSQL_IMAGE: &str =
    "mysql@sha256:dda33f32f0a2dce4cdbf3ffc3ea4db2a99d8f3fa4f22ad41986995f5b9fa46e5";
/// The release tag [`MYSQL_IMAGE`] runs.
pub const MYSQL_TAG: &str = "8.4";

/// Valkey 8.1 (`valkey/valkey:8.1`), pinned to its multi-platform index digest.
pub const VALKEY_IMAGE: &str =
    "valkey/valkey@sha256:640c5e62cea04b6d6f2084232651d0cc70362d31f4f805e7be94dbed6855e8f2";
/// The release tag [`VALKEY_IMAGE`] runs.
pub const VALKEY_TAG: &str = "8.1";

/// The Conn Server every development Instance runs: its release archive holds `conn-server-<version>-linux-x64/` with the
/// `conn-server` binary and the `sdk-host` it runs Claude's Agent SDK with.
pub const CONN_SERVER_VERSION: &str = "0.7.2";
pub const CONN_SERVER: Artifact = Artifact {
    url: "https://github.com/nckrtl/conn/releases/download/conn-server-v0.7.2/conn-server-0.7.2-linux-x64.tar.gz",
    sha256: "4e6861f8d0da90e5795b207f5c3cc9daef6881752cf9d97e50b02cf2d68118ab",
};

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
