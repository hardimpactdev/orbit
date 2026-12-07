//! Pinned versions, copied from Orbit so both run the same software.
//!
//! - Caddy: `apps/gateway/app/Infrastructure/Nodes/AgentCaddyPackage.php` (`RELEASE`, `AMD64_SHA256`).
//! - Static PHP with FrankenPHP and Composer: `instances.php` and `instances.runtime.composer` in
//!   `apps/gateway/resources/machine-software/core.yaml`.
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

pub const POSTGRES_IMAGE: &str = "postgres:18";

pub const REVERB_REPOSITORY: &str = "https://github.com/hardimpactdev/orbit-reverb.git";
pub const REVERB_REF: &str = "713bceace83d314cbafc707c341e4f8d5e19c3aa";
