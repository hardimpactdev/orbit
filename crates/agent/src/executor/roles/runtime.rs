//! The runtime folder `/opt/<prefix>-runtime`: static PHP (with FrankenPHP) and Bun per pinned minor, and Composer,
//! Phpactor, Node.js, Vite+ (`vp`), Claude Code, Codex, Antigravity (`agy`) and Grok Unified shared by every Instance.
//!
//! Layout, each tool in folders named by version, with live links that flip atomically:
//! - `php/<patch>/bin/{php,frankenphp}` and `php/<minor> -> <patch>`, for each PHP minor the node serves
//! - `bun/<patch>/bin/{bun,bunx}` and `bun/<minor> -> <patch>`, for each Bun minor the node serves
//! - `node/<patch>/...`, `node/<minor> -> <patch>` and `node/current -> <minor>`
//! - `composer/<version>/composer.phar`, `phpactor/<version>/phpactor.phar`, `vp/<version>/vp`,
//!   `claude/<version>/claude`, `codex/<version>/bin/codex` (the Codex package), `agy/<version>/agy`,
//!   `grok/<version>/grok`, each with `current`
//! - on `app-dev` only, `nats-server/<version>/nats-server` with `current`, the pinned `nats-server` release
//!   ([`orbit_proto::nats::ServerBinary::pinned`]) for development Instances' live NATS tests, never run as a broker,
//!   `actionlint/<version>/actionlint` with `current`, the [`ACTIONLINT`] release CI lints its workflows with, and
//!   `chrome-headless-shell/<version>/chrome-headless-shell` with `current`, the [`CHROME_HEADLESS_SHELL`] release
//!   development Instances' annotation overlay browser tests run (`CONN_OVERLAY_TEST_CHROME`); it runs from its own
//!   folder beside its libraries and resources, so `bin` has no link to it. `sccache/<version>/sccache` with `current`,
//!   the [`SCCACHE`] release, wraps `rustc` in development Instances and keeps what it compiles on the node
//! - `vite-plus/<vp-home-id>`, the read-only Vite+ home, and `vite-plus-home -> vite-plus/<vp-home-id>`
//! - `bin/{agy,claude,codex,composer,grok,node,npm,npx,vp}` and, when the node serves the default Bun minor,
//!   `bin/{bun,bunx}`, and on `app-dev` `bin/{actionlint,nats-server,mold,ld.mold,cargo-nextest,
//!   sccache}`
//! - `<view>/` (12 hex characters) holding the links the folder's earlier layout offered: `php/<minor>` for every served
//!   PHP minor, `bin`, `composer`, `phpactor`, `node/node-v<node>-linux-x64`, `vite-plus/vp` and `vite-plus-home`; and
//!   `current -> <view>`, so a unit or script that still names `/opt/<prefix>-runtime/current/...` keeps working.
//!
//! The node serves the minors the Hub sends ([`orbit_proto::runtimes::NodeRuntimes`]): the default PHP minor and
//! each minor an Instance selects. Every container, development and production, mounts the folder read-only at the
//! same path ([`super::instances::profile`]); a container's `PATH` names its own minors (`php/<minor>/bin`,
//! `bun/<minor>/bin`). A minor link moves to a new patch when Core YAML pins one; [`prune`] removes what nothing runs
//! or names any more.
//!
//! The Vite+ home comes from the pinned `vp` release archive alone: `vp` installs its `vite-plus` package from the
//! `vp-install-lock.yaml` inside that archive, with the pnpm version the binary pins and the pinned Node, and every
//! package is checked against the lock's integrity hash. No host npm and no lock file of our own.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io;
use std::os::unix::fs::PermissionsExt as _;
use std::path::{Component, Path};
use std::time::{Duration, Instant};

use orbit_host::System;
use orbit_proto::nats::ServerBinary;
use orbit_proto::role_settings::LinuxArchitecture;
use orbit_proto::runtimes::NodeRuntimes;
use serde::Deserialize;
use serde_json::Value;
use sha2::{Digest as _, Sha256};

use super::{Owned, Settings, Step, fetch, pins};

mod release;
pub(super) use orbit_agent::stage;
pub(crate) mod conn_server;
mod tools;

pub(super) use conn_server::install as install_conn_server;
pub(crate) use conn_server::{
    ActiveConnServer, ConnServerUse, active_conn_server, conn_server_installed,
    ensure_host_conn_server, inspect_active_conn_server,
};
pub use orbit_agent::provider_cli::AgentCli;
pub(super) use orbit_agent::provider_cli::install as install_agent_cli;
pub use release::Language;
pub(super) use release::{install as install_release, missing_pin_error};
pub use tools::Tool;
pub(super) use tools::{install as install_tool, install_in_batch};

/// The Phpactor release, installed as a PHAR and run with the Instance's PHP.
pub(in crate::executor) const PHPACTOR_VERSION: &str = "2026.11.22.0";
pub(in crate::executor) const PHPACTOR: pins::Artifact = pins::Artifact {
    url: "https://github.com/phpactor/phpactor/releases/download/2026.11.22.0/phpactor.phar",
    sha256: "1ae84e18348754a94ad28b14d3ec341aded0d2c082be61e155bc33fc42690659",
};

/// The `actionlint` release CI's tooling job lints every workflow with (`.github/workflows/ci.yml`), installed on
/// `app-dev` so a development Instance's task check runs the same lint.
pub(in crate::executor) const ACTIONLINT_VERSION: &str = "1.7.12";
pub(in crate::executor) const ACTIONLINT: pins::Artifact = pins::Artifact {
    url: "https://github.com/rhysd/actionlint/releases/download/v1.7.12/actionlint_1.7.12_linux_amd64.tar.gz",
    sha256: "8aca8db96f1b94770f1b0d72b6dddcb1ebb8123cb3712530b08cc387b349a3d8",
};
pub(in crate::executor) const ACTIONLINT_LINUX_ARM64: pins::Artifact = pins::Artifact {
    url: "https://github.com/rhysd/actionlint/releases/download/v1.7.12/actionlint_1.7.12_linux_arm64.tar.gz",
    sha256: "325e971b6ba9bfa504672e29be93c24981eeb1c07576d730e9f7c8805afff0c6",
};

/// Linux build and test tools for development Instances.
const MOLD_VERSION: &str = "3.0.0";
const MOLD: pins::Artifact = pins::Artifact {
    url: "https://github.com/rui314/mold/releases/download/v3.0.0/mold-3.0.0-x86_64-linux.tar.gz",
    sha256: "6c90d4a474c7c0409dfb575be03a5345878ac14fdba18de8b40fa58c60121189",
};
const MOLD_LINUX_ARM64: pins::Artifact = pins::Artifact {
    url: "https://github.com/rui314/mold/releases/download/v3.0.0/mold-3.0.0-aarch64-linux.tar.gz",
    sha256: "52c759d3689babaea4c42af2f31062a74ab83e17ffb5a8090232534c67b70577",
};
const CARGO_NEXTEST_VERSION: &str = "0.9.154";
const CARGO_NEXTEST: pins::Artifact = pins::Artifact {
    url: "https://github.com/nextest-rs/nextest/releases/download/cargo-nextest-0.9.154/cargo-nextest-0.9.154-x86_64-unknown-linux-gnu.tar.gz",
    sha256: "4168dffaa1d41dd9490c7027e4f59fe654d0a139cebcc96bf418d42c7c4b0e31",
};
const CARGO_NEXTEST_LINUX_ARM64: pins::Artifact = pins::Artifact {
    url: "https://github.com/nextest-rs/nextest/releases/download/cargo-nextest-0.9.154/cargo-nextest-0.9.154-aarch64-unknown-linux-gnu.tar.gz",
    sha256: "991bd6d0abb41769429936b95e3ae3f925e61a6098cc205d73aca3b1bffabe80",
};

const SCCACHE_VERSION: &str = "0.23.0";
const SCCACHE: pins::Artifact = pins::Artifact {
    url: "https://github.com/mozilla/sccache/releases/download/v0.23.0/sccache-v0.23.0-x86_64-unknown-linux-musl.tar.gz",
    sha256: "14a7dbbc66390341a5107c442d01e2c79b384d9730eaa5e480c7fbb75133fecb",
};
const SCCACHE_LINUX_ARM64: pins::Artifact = pins::Artifact {
    url: "https://github.com/mozilla/sccache/releases/download/v0.23.0/sccache-v0.23.0-aarch64-unknown-linux-musl.tar.gz",
    sha256: "1fbb6f1e11cd2ffff123b448c45d4b436f79f308a7134a9f1bfb3f1138109007",
};

/// The Chrome for Testing `chrome-headless-shell` release Conn Server's preview browser pins
/// (`conn/apps/server/crates/conn-preview/chrome.json`), installed on `app-dev` so a development Instance's task check
/// runs the annotation overlay browser tests. A test holds the pin to that file's.
pub(in crate::executor) const CHROME_HEADLESS_SHELL_VERSION: &str = "157.0.8103.78";
pub(in crate::executor) const CHROME_HEADLESS_SHELL: pins::Artifact = pins::Artifact {
    url: "https://storage.googleapis.com/chrome-for-testing-public/157.0.8103.78/linux64/chrome-headless-shell-linux64.zip",
    sha256: "f90329720fb61e5a76da9b6b509b6ad12a484c9c5df0359403e935177c6d153a",
};
pub(in crate::executor) const CHROME_HEADLESS_SHELL_LINUX_ARM64: pins::Artifact = pins::Artifact {
    url: "https://storage.googleapis.com/chrome-for-testing-public/157.0.8103.78/linux-arm64/chrome-headless-shell-linux-arm64.zip",
    sha256: "912fbf877e53de34d7b3cca5104f3b95607d41bd35412ccc6cd2a599ff0c0dbf",
};

fn actionlint_artifact(arch: LinuxArchitecture) -> pins::Artifact {
    match arch {
        LinuxArchitecture::X86_64 => ACTIONLINT,
        LinuxArchitecture::Aarch64 => ACTIONLINT_LINUX_ARM64,
    }
}

fn mold_artifact(arch: LinuxArchitecture) -> pins::Artifact {
    match arch {
        LinuxArchitecture::X86_64 => MOLD,
        LinuxArchitecture::Aarch64 => MOLD_LINUX_ARM64,
    }
}

fn cargo_nextest_artifact(arch: LinuxArchitecture) -> pins::Artifact {
    match arch {
        LinuxArchitecture::X86_64 => CARGO_NEXTEST,
        LinuxArchitecture::Aarch64 => CARGO_NEXTEST_LINUX_ARM64,
    }
}

fn sccache_artifact(arch: LinuxArchitecture) -> pins::Artifact {
    match arch {
        LinuxArchitecture::X86_64 => SCCACHE,
        LinuxArchitecture::Aarch64 => SCCACHE_LINUX_ARM64,
    }
}

fn chrome_headless_shell_artifact(arch: LinuxArchitecture) -> pins::Artifact {
    match arch {
        LinuxArchitecture::X86_64 => CHROME_HEADLESS_SHELL,
        LinuxArchitecture::Aarch64 => CHROME_HEADLESS_SHELL_LINUX_ARM64,
    }
}

/// The Incus config keys that record the PHP and Bun minors a container runs with (`off` for none).
pub const SELECTION_PHP_KEY: &str = "user.orbit.runtime.php";
pub const SELECTION_BUN_KEY: &str = "user.orbit.runtime.bun";

/// Development Instances (`app-dev`) or production releases (`app-prod`). Names the container host's project and pool;
/// both mount the same runtime folder.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Flavor {
    #[default]
    Development,
    Production,
}

/// `/opt/<prefix>-runtime`.
pub fn root(s: &Settings) -> String {
    root_for(&s.prefix)
}

/// `/opt/<prefix>-runtime`, where the node keeps the runtime folder and every container mounts it.
pub(in crate::executor) fn root_for(prefix: &str) -> String {
    format!("/opt/{prefix}-runtime")
}

/// The pinned `chrome-headless-shell` under the runtime folder `root`, through its `current` link (`app-dev` only).
pub(in crate::executor) fn chrome_headless_shell(root: &str) -> String {
    format!("{root}/chrome-headless-shell/current/chrome-headless-shell")
}

/// The pinned `sccache` under the runtime folder `root` (`app-dev` only).
pub(in crate::executor) fn sccache(root: &str) -> String {
    format!("{}/sccache", shared_bin(root))
}

/// `<root>/php/<minor>/bin`: PHP and FrankenPHP of one minor.
pub fn php_bin(root: &str, minor: &str) -> String {
    format!("{root}/php/{minor}/bin")
}

/// `<root>/bun/<minor>/bin`: Bun of one minor.
pub fn bun_bin(root: &str, minor: &str) -> String {
    format!("{root}/bun/{minor}/bin")
}

/// `<root>/bin`: Antigravity (`agy`), Claude Code, Codex, Composer, Grok, Node.js, npm, npx, Vite+ and the default
/// Bun.
pub fn shared_bin(root: &str) -> String {
    format!("{root}/bin")
}

/// Conn provider drivers whose managed CLI executables are currently exposed under `<root>/bin/`, each with the
/// version of its active release.
pub(crate) fn installed_agent_drivers(s: &Settings) -> Vec<orbit_agent::conn_guest::Driver> {
    orbit_agent::provider_cli::active_drivers(Path::new(&root(s)))
}

/// Whether any changed step description from an `app-dev` converge installed or relinked an agent CLI.
pub(crate) fn agent_cli_step_changed(s: &Settings, changed_steps: &[&str]) -> bool {
    let root = root(s);
    changed_steps.iter().any(|step| {
        *step == format!("file {root}/conn-login")
            || AgentCli::ALL.iter().any(|cli| {
                let cli = cli.folder();
                step.starts_with(&format!("runtime {cli} "))
                    || step.starts_with(&format!("link {root}/bin/{cli} -> "))
                    || step.starts_with(&format!("link {root}/{cli}/current -> "))
            })
    })
}

/// Whether any changed step description from an `app-dev` converge fetched, unpacked, or relinked the host Conn Server.
pub(crate) fn conn_server_step_changed(s: &Settings, changed_steps: &[&str]) -> bool {
    let root = root(s);
    changed_steps.iter().any(|step| {
        step.starts_with("fetch Conn Server ")
            || step.starts_with("runtime conn-server ")
            || step.starts_with(&format!("link {root}/conn-server/current -> "))
    })
}

fn short_digest(parts: &[&str]) -> String {
    let mut hash = Sha256::new();
    for part in parts {
        hash.update(part.as_bytes());
        hash.update(b"\n");
    }
    let digest = hash.finalize();
    digest[..6].iter().map(|b| format!("{b:02x}")).collect()
}

/// The name of the view `current` points at: 12 hex characters of what it holds, the PHP minors the node serves and
/// the Node.js release. A changed set builds a new view beside the old one, and `current` flips to it at once.
pub fn view<'a>(php_minors: impl IntoIterator<Item = &'a str>, node: &'a str) -> String {
    let mut parts = vec!["view-v2", node];
    parts.extend(php_minors);
    short_digest(&parts)
}

/// The Phpactor PHAR inside a container's read-only runtime mount.
pub(in crate::executor) fn phpactor(s: &Settings) -> String {
    format!("{}/phpactor/current/phpactor.phar", root(s))
}

/// The Vite+ home's folder name under `<root>/vite-plus/` for Linux x86_64.
#[cfg(test)]
pub fn vite_plus_home_id() -> String {
    vite_plus_home_id_for(LinuxArchitecture::X86_64)
}

/// The Vite+ home's folder name under `<root>/vite-plus/` for `arch`: 12 hex characters of the SHA-256 of the
/// architecture's `vp` release (which carries the lock of its `vite-plus` package) and Node release.
pub fn vite_plus_home_id_for(arch: LinuxArchitecture) -> String {
    short_digest(&[pins::vp_cli(arch).sha256, pins::node(arch).sha256])
}

/// `<root>/vite-plus-home`, the live link to the current Vite+ home that containers' writable homes point into.
pub fn vite_plus_home(s: &Settings) -> String {
    format!("{}/vite-plus-home", root(s))
}

/// The `major.minor` of the pinned Node.js release.
fn node_minor() -> &'static str {
    orbit_proto::runtimes::minor_of(pins::NODE_VERSION).unwrap_or(pins::NODE_VERSION)
}

pub(crate) fn cache(s: &Settings) -> String {
    format!("{}/runtime-parts", s.cache())
}

/// A pinned input an installer downloads only once it needs it. Installers share those in `runtime-parts` until the
/// whole node order succeeds; Caddy's and Incus's packages go once they are installed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Download {
    url: String,
    pub(super) sha256: String,
    pub(super) dest: String,
}

impl Download {
    fn new(cache: &str, url: &str, sha256: &str) -> Self {
        Self::at(url, sha256, format!("{cache}/{sha256}"))
    }

    pub(super) fn at(url: &str, sha256: &str, dest: String) -> Self {
        Self {
            url: url.into(),
            sha256: sha256.into(),
            dest,
        }
    }

    fn pinned(cache: &str, pin: &pins::Artifact) -> Self {
        Self::new(cache, pin.url, pin.sha256)
    }

    pub(super) fn check_destination(&self) -> Result<(), String> {
        use std::os::unix::fs::MetadataExt as _;
        match fs::symlink_metadata(&self.dest) {
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
            Err(error) => Err(format!("stat {}: {error}", self.dest)),
            Ok(meta) if !meta.is_file() => Err(format!("{} is not a regular file", self.dest)),
            Ok(meta)
                if meta.uid() != rustix::process::geteuid().as_raw()
                    || meta.gid() != rustix::process::getegid().as_raw() =>
            {
                Err(format!("{} is not owned by the agent", self.dest))
            }
            Ok(_) => Ok(()),
        }
    }

    /// Called only after the installer has ruled out reusing the installed release.
    pub(super) fn obtain(&self) -> Result<&Path, String> {
        self.check_destination()?;
        let path = Path::new(&self.dest);
        super::runner::fetch(&self.url, &self.sha256, path)?;
        Ok(path)
    }
}

/// What the runtime folder holds after a converge: the served minors with their patches and every shared tool's
/// version. [`prune`] keeps it, and whatever a process runs or a container names besides.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Layout {
    /// PHP minor to patch.
    pub php: BTreeMap<String, String>,
    /// Bun minor to patch.
    pub bun: BTreeMap<String, String>,
    /// Node.js minor to patch.
    pub node: BTreeMap<String, String>,
    pub composer: String,
    pub phpactor: String,
    pub vp: String,
    /// The approved release of each agent CLI (Claude Code, Codex, Antigravity, Grok) every Instance's Conn Server
    /// runs, by tool folder. Empty until the Hub sends an approved set ([`Layout::with_providers`]).
    pub providers: BTreeMap<String, String>,
    /// The Conn Server (`conn-server`) release ID installed on `app-dev` nodes (`None` on `app-prod`).
    pub conn_server: Option<String>,
    /// The `nats-server` release development Instances' live NATS tests run, on `app-dev` nodes (`None` on `app-prod`).
    pub nats_server: Option<String>,
    /// The [`ACTIONLINT`] release development Instances' task checks lint workflows with, on `app-dev` nodes (`None` on
    /// `app-prod`).
    pub actionlint: Option<String>,
    /// Development-only Rust linker, test runner and compiler cache client.
    pub mold: Option<String>,
    pub cargo_nextest: Option<String>,
    pub sccache: Option<String>,
    /// The [`CHROME_HEADLESS_SHELL`] release development Instances' overlay browser tests run, on `app-dev` nodes
    /// (`None` on `app-prod`).
    pub chrome_headless_shell: Option<String>,
    pub vp_home_id: String,
    pub view: String,
}

impl Layout {
    /// The layout serving `runtimes` on Linux x86_64. A minor without a pin is left out: the converge that sent it was refused.
    #[cfg(test)]
    pub fn of(runtimes: &NodeRuntimes) -> Self {
        Self::of_for(runtimes, LinuxArchitecture::X86_64)
    }

    /// The layout serving `runtimes` on Linux `arch`.
    pub fn of_for(runtimes: &NodeRuntimes, arch: LinuxArchitecture) -> Self {
        let php: Vec<&pins::Minor> = runtimes.php.iter().filter_map(|m| pins::php(m)).collect();
        let bun: Vec<&pins::Minor> = runtimes.bun.iter().filter_map(|m| pins::bun(m)).collect();
        let pairs = |minors: &[&pins::Minor]| {
            minors
                .iter()
                .map(|m| (m.minor.to_owned(), m.version.to_owned()))
                .collect()
        };
        Self {
            php: pairs(&php),
            bun: pairs(&bun),
            node: BTreeMap::from([(node_minor().to_owned(), pins::NODE_VERSION.to_owned())]),
            composer: pins::COMPOSER_VERSION.to_owned(),
            phpactor: PHPACTOR_VERSION.to_owned(),
            vp: pins::VITE_PLUS_VERSION.to_owned(),
            providers: BTreeMap::new(),
            conn_server: None,
            nats_server: None,
            actionlint: None,
            mold: None,
            cargo_nextest: None,
            sccache: None,
            chrome_headless_shell: None,
            vp_home_id: vite_plus_home_id_for(arch),
            view: view(php.iter().map(|m| m.minor), pins::NODE_VERSION),
        }
    }

    /// The `app-dev` layout serving `runtimes` on Linux x86_64 plus the development test tools and
    /// the Conn Server `conn_server` pins (its archive digest folder).
    #[cfg(test)]
    pub fn of_dev(
        runtimes: &NodeRuntimes,
        conn_server: Option<&orbit_proto::conn_server::ConnServerIdentity>,
    ) -> Self {
        Self::of_dev_for(runtimes, conn_server, LinuxArchitecture::X86_64)
    }

    /// The `app-dev` layout serving `runtimes` on Linux `arch` plus the development test tools and
    /// the Conn Server `conn_server` pins (its archive digest folder).
    ///
    /// Hub pins only the approved Conn Server of its promoted release manifest. Without a pin the layout names no Conn Server:
    /// pruning still keeps `current`'s target and, failing that, every complete install, so an existing Instance keeps
    /// its active Conn Server ([`prune_runtime_tree`]).
    pub fn of_dev_for(
        runtimes: &NodeRuntimes,
        conn_server: Option<&orbit_proto::conn_server::ConnServerIdentity>,
        arch: LinuxArchitecture,
    ) -> Self {
        let mut layout = Self::of_for(runtimes, arch);
        layout.nats_server = Some(ServerBinary::pinned_for(arch).version);
        layout.actionlint = Some(ACTIONLINT_VERSION.to_owned());
        layout.mold = Some(MOLD_VERSION.to_owned());
        layout.cargo_nextest = Some(CARGO_NEXTEST_VERSION.to_owned());
        layout.sccache = Some(SCCACHE_VERSION.to_owned());
        layout.chrome_headless_shell = Some(CHROME_HEADLESS_SHELL_VERSION.to_owned());
        layout.conn_server = conn_server.map(|identity| identity.sha256.clone());
        layout
    }

    /// The layout with the approved agent CLI releases of `set`.
    pub fn with_providers(mut self, set: Option<&orbit_proto::provider_cli::ApprovedSet>) -> Self {
        self.providers = set.map(|set| set.versions()).unwrap_or_default();
        self
    }
}

fn link(path: String, target: impl Into<String>) -> Step {
    Step::Link {
        path,
        target: target.into(),
    }
}

/// Each CLI of the Hub's approved set becomes usable before starting the next download.
pub(crate) fn provider_steps(
    root: &str,
    cache: &str,
    pins: &[orbit_agent::provider_cli::Pin],
) -> Vec<Step> {
    pins.iter()
        .flat_map(|pin| {
            let cli = pin.cli;
            let name = cli.folder();
            [
                Step::RuntimeAgentCli {
                    cli,
                    root: root.into(),
                    version: pin.version.clone(),
                    archive: Download::new(cache, &pin.artifact.url, &pin.artifact.sha256),
                },
                link(format!("{root}/{name}/current"), pin.version.clone()),
                link(format!("{root}/bin/{name}"), cli.bin_target()),
            ]
        })
        .collect()
}

pub fn install(s: &Settings) -> Vec<Step> {
    install_for(s, Flavor::Production)
}

/// Plans the shared runtime folder for `app-dev`, including the host-shared `conn-server` Conn Server
/// under `<runtime_root>/conn-server/<id>` with `<runtime_root>/conn-server/current -> <id>`.
pub fn install_dev(s: &Settings) -> Vec<Step> {
    install_for(s, Flavor::Development)
}

fn install_for(s: &Settings, flavor: Flavor) -> Vec<Step> {
    let arch = s.effective().linux_arch();
    let root = root(s);
    let runtimes = s.runtimes();
    let vp_home_id = vite_plus_home_id_for(arch);
    let layout = match flavor {
        Flavor::Development => Layout::of_dev_for(&runtimes, s.conn_server.as_ref(), arch),
        Flavor::Production => Layout::of_for(&runtimes, arch),
    }
    .with_providers(s.provider_clis.as_ref());
    let cache_dir = cache(s);
    let node_pin = pins::node(arch);
    let vp_pin = pins::vp_cli(arch);
    let node = Download::pinned(&cache_dir, &node_pin);
    let mut steps = vec![
        Step::Packages(vec!["ca-certificates".into(), "curl".into()]),
        Step::Dir(Owned::root(root.clone(), 0o755)),
        Step::Dir(Owned::root(cache_dir.clone(), 0o755)),
        Step::RuntimeTool(Tool::Composer {
            root: root.clone(),
            version: pins::COMPOSER_VERSION.into(),
            phar: Download::pinned(&cache_dir, &pins::COMPOSER),
        }),
        Step::RuntimeTool(Tool::Node {
            root: root.clone(),
            version: pins::NODE_VERSION.into(),
            arch,
            archive: node.clone(),
        }),
        Step::RuntimeTool(Tool::Vp {
            root: root.clone(),
            version: pins::VITE_PLUS_VERSION.into(),
            archive: Download::pinned(&cache_dir, &vp_pin),
        }),
        Step::RuntimeTool(Tool::ViteHome {
            root: root.clone(),
            id: vp_home_id.clone(),
            node_version: pins::NODE_VERSION.into(),
            arch,
            node_archive: node,
            vp_version: pins::VITE_PLUS_VERSION.into(),
        }),
        fetch(
            &PHPACTOR,
            format!("{root}/phpactor/{PHPACTOR_VERSION}/phpactor.phar"),
        ),
        Step::Dir(Owned::root(shared_bin(&root), 0o755)),
    ];
    // Only the Hub's approved set: without one (or without artifacts for this Linux architecture)
    // the node keeps the CLIs it has and never substitutes another architecture's binaries.
    if let Some(set) = &s.provider_clis {
        match orbit_agent::provider_cli::Target::from_linux_arch(arch).try_pins(set) {
            Ok(pins) => steps.extend(provider_steps(&root, &cache_dir, &pins)),
            Err(error) => {
                tracing::warn!(%error, "approved provider CLI set lacks artifacts for this Linux architecture");
            }
        }
    }
    // Each served minor: its patch unpacked and checked, then its live link.
    let served = [
        (
            Language::Php,
            runtimes
                .php
                .iter()
                .filter_map(|m| pins::php(m))
                .collect::<Vec<_>>(),
        ),
        (
            Language::Bun,
            runtimes.bun.iter().filter_map(|m| pins::bun(m)).collect(),
        ),
    ];
    for (language, minors) in served {
        let folder = language.folder();
        for minor in minors {
            steps.push(Step::RuntimeRelease {
                language,
                root: root.clone(),
                minor: minor.minor.into(),
                version: minor.version.into(),
                arch,
                archive: minor
                    .for_arch(arch)
                    .map(|pin| Download::pinned(&cache_dir, &pin)),
            });
            steps.push(link(
                format!("{root}/{folder}/{}", minor.minor),
                minor.version,
            ));
        }
    }
    let node_minor = node_minor();
    steps.extend([
        link(format!("{root}/node/{node_minor}"), pins::NODE_VERSION),
        link(format!("{root}/node/current"), node_minor),
        link(format!("{root}/composer/current"), pins::COMPOSER_VERSION),
        link(format!("{root}/phpactor/current"), PHPACTOR_VERSION),
        link(format!("{root}/vp/current"), pins::VITE_PLUS_VERSION),
        link(vite_plus_home(s), format!("vite-plus/{vp_home_id}")),
    ]);
    let bin = |name: &str| format!("{root}/bin/{name}");
    steps.push(link(bin("composer"), "../composer/current/composer.phar"));
    for name in ["node", "npm", "npx"] {
        steps.push(link(bin(name), format!("../node/current/bin/{name}")));
    }
    steps.push(link(bin("vp"), "../vite-plus-home/bin/vp"));
    let default_bun = runtimes.bun.contains(pins::BUN_DEFAULT);
    for name in ["bun", "bunx"] {
        steps.push(if default_bun {
            link(
                bin(name),
                format!("../bun/{}/bin/{name}", pins::BUN_DEFAULT),
            )
        } else {
            Step::Remove { path: bin(name) }
        });
    }
    // The view the earlier layout's `current` paths resolve through.
    let view_dir = format!("{root}/{}", layout.view);
    steps.extend([
        Step::Dir(Owned::root(view_dir.clone(), 0o755)),
        Step::Dir(Owned::root(format!("{view_dir}/php"), 0o755)),
        Step::Dir(Owned::root(format!("{view_dir}/node"), 0o755)),
        Step::Dir(Owned::root(format!("{view_dir}/vite-plus"), 0o755)),
    ]);
    // Every served PHP minor, so a later default minor never takes `current/php/<minor>` from a unit that names it.
    for minor in layout.php.keys() {
        steps.push(link(
            format!("{view_dir}/php/{minor}"),
            format!("../../php/{minor}"),
        ));
    }
    steps.extend([
        link(
            format!(
                "{view_dir}/node/{}",
                tools::node_top(pins::NODE_VERSION, arch)
            ),
            format!("../../node/{}", pins::NODE_VERSION),
        ),
        link(format!("{view_dir}/vite-plus/vp"), "../../vp/current/vp"),
        link(format!("{view_dir}/bin"), "../bin"),
        link(format!("{view_dir}/composer"), "../composer/current"),
        link(format!("{view_dir}/phpactor"), "../phpactor/current"),
        link(format!("{view_dir}/vite-plus-home"), "../vite-plus-home"),
        link(format!("{root}/current"), layout.view.clone()),
    ]);
    if flavor == Flavor::Development {
        steps.push(Step::File {
            owned: Owned::root(format!("{root}/conn-login"), 0o755),
            content: crate::executor::providers::LOGIN.into(),
            check: None,
        });
        let nats = ServerBinary::pinned_for(arch);
        let actionlint = actionlint_artifact(arch);
        let mold = mold_artifact(arch);
        let nextest = cargo_nextest_artifact(arch);
        let sccache_pin = sccache_artifact(arch);
        let chrome = chrome_headless_shell_artifact(arch);
        steps.extend([
            Step::RuntimeTool(Tool::NatsServer {
                root: root.clone(),
                version: nats.version.clone(),
                arch,
                archive: Download::new(&cache_dir, &nats.url, &nats.sha256),
            }),
            link(format!("{root}/nats-server/current"), nats.version),
            link(bin("nats-server"), "../nats-server/current/nats-server"),
        ]);
        steps.extend([
            Step::RuntimeTool(Tool::Actionlint {
                root: root.clone(),
                version: ACTIONLINT_VERSION.into(),
                archive: Download::pinned(&cache_dir, &actionlint),
            }),
            link(format!("{root}/actionlint/current"), ACTIONLINT_VERSION),
            link(bin("actionlint"), "../actionlint/current/actionlint"),
        ]);
        steps.extend([
            Step::RuntimeTool(Tool::Mold {
                root: root.clone(),
                version: MOLD_VERSION.into(),
                arch,
                archive: Download::pinned(&cache_dir, &mold),
            }),
            link(format!("{root}/mold/current"), MOLD_VERSION),
            link(bin("mold"), "../mold/current/bin/mold"),
            link(bin("ld.mold"), "../mold/current/bin/ld.mold"),
            Step::RuntimeTool(Tool::CargoNextest {
                root: root.clone(),
                version: CARGO_NEXTEST_VERSION.into(),
                archive: Download::pinned(&cache_dir, &nextest),
            }),
            link(
                format!("{root}/cargo-nextest/current"),
                CARGO_NEXTEST_VERSION,
            ),
            link(
                bin("cargo-nextest"),
                "../cargo-nextest/current/cargo-nextest",
            ),
            Step::RuntimeTool(Tool::Sccache {
                root: root.clone(),
                version: SCCACHE_VERSION.into(),
                arch,
                archive: Download::pinned(&cache_dir, &sccache_pin),
            }),
            link(format!("{root}/sccache/current"), SCCACHE_VERSION),
            link(sccache(&root), "../sccache/current/sccache"),
        ]);
        steps.extend([
            Step::RuntimeTool(Tool::ChromeHeadlessShell {
                root: root.clone(),
                version: CHROME_HEADLESS_SHELL_VERSION.into(),
                arch,
                archive: Download::pinned(&cache_dir, &chrome),
            }),
            link(
                format!("{root}/chrome-headless-shell/current"),
                CHROME_HEADLESS_SHELL_VERSION,
            ),
        ]);
        // Keyed by the verified archive digest: two builds that share a version never share a folder. Without a
        // verified Hub release nothing is planned: an existing Instance keeps its active install, and a new Instance
        // fails with `conn.conn_server_release_missing` ([`conn_server::require_verified_conn_server`]).
        if let Some(identity) = &s.conn_server {
            let archive = format!("{cache_dir}/{}", identity.sha256);
            steps.push(Step::FetchConnServer {
                root: root.clone(),
                id: identity.sha256.clone(),
                sha256: identity.sha256.clone(),
                bytes: identity.bytes,
                url: s.conn_server_url.clone(),
                dest: archive.clone(),
            });
            steps.push(Step::RuntimeConnServer {
                root: root.clone(),
                id: identity.sha256.clone(),
                archive,
            });
            steps.push(link(
                format!("{root}/{}/current", conn_server::DIR_NAME),
                identity.sha256.clone(),
            ));
        }
    }
    steps.push(Step::RuntimePrune {
        root,
        keep: Box::new(layout),
    });
    steps
}

const PHP_DEFINITION: &str = include_str!("../../../../../tools/static-php/definition.json");
const MBREGEX_PROBE: &str =
    r#"exit(function_exists('mb_split') && mb_split('\s+', 'a  b') === ['a', 'b'] ? 0 : 1);"#;

#[derive(Deserialize)]
struct PhpBuild {
    without: Vec<String>,
    cli_extensions: Vec<String>,
    versions: BTreeMap<String, PhpRelease>,
}

#[derive(Deserialize)]
struct PhpRelease {
    extensions: Vec<String>,
    #[cfg(test)]
    php_version: String,
    #[cfg(test)]
    url: String,
}

enum RuntimeFile {
    Executable,
    Data,
}

fn check_regular(path: &Path, file: RuntimeFile) -> Result<(), String> {
    let metadata = fs::symlink_metadata(path)
        .map_err(|error| format!("runtime layout: {}: {error}", path.display()))?;
    if !metadata.is_file()
        || (matches!(file, RuntimeFile::Executable) && metadata.permissions().mode() & 0o111 == 0)
    {
        return Err(format!(
            "runtime layout: {} is not a usable file",
            path.display()
        ));
    }
    Ok(())
}

fn modules(output: &str) -> BTreeSet<String> {
    output
        .lines()
        .map(str::trim)
        .map(str::to_ascii_lowercase)
        .collect()
}

/// Checks one unpacked PHP build (`<root>/php/<patch>` or its staging folder) of `minor`: PHP and FrankenPHP, and the
/// modules the static PHP definition requires.
pub(super) fn verify_php(php_root: &Path, minor: &str, system: &impl System) -> Result<(), String> {
    let build: PhpBuild = serde_json::from_str(PHP_DEFINITION)
        .map_err(|error| format!("static PHP definition: {error}"))?;
    let release = build
        .versions
        .get(minor)
        .ok_or_else(|| format!("PHP {minor} has no static PHP definition"))?;
    let php = php_root.join("bin/php");
    check_regular(&php, RuntimeFile::Executable)?;
    check_regular(&php_root.join("bin/frankenphp"), RuntimeFile::Executable)?;
    let php = php.to_string_lossy();
    let run = |args: &[&str]| {
        let argv = std::iter::once(php.as_ref())
            .chain(args.iter().copied())
            .map(str::to_owned)
            .collect::<Vec<_>>();
        let output = system
            .exec(30, &argv, None)
            .map_err(|_| "cannot run the pinned PHP binary")?;
        if !output.success() {
            return Err("pinned PHP runtime check failed");
        }
        Ok(output.stdout())
    };

    let static_modules = modules(&run(&["-n", "-m"])?);
    let excluded =
        |module: &String| build.without.contains(module) || build.cli_extensions.contains(module);
    let mismatched = release
        .extensions
        .iter()
        .filter(|module| static_modules.contains(*module) == excluded(module))
        .collect::<Vec<_>>();
    if !mismatched.is_empty() {
        return Err(format!(
            "runtime PHP static module mismatch: {mismatched:?}"
        ));
    }
    for extension in &build.cli_extensions {
        let module = php_root.join("modules").join(format!("{extension}.so"));
        check_regular(&module, RuntimeFile::Data)?;
        let option = format!("extension={}", module.display());
        if !modules(&run(&["-n", "-d", &option, "-m"])?).contains(extension) {
            return Err(format!("runtime PHP cannot load CLI extension {extension}"));
        }
    }
    run(&["-n", "-r", MBREGEX_PROBE]).map_err(|_| "runtime PHP lacks working mb_split")?;
    Ok(())
}

pub fn uninstall(s: &Settings) -> Vec<Step> {
    vec![Step::Remove { path: root(s) }]
}

/// Removes the downloaded parts, once no runtime folder needs them.
pub fn uninstall_cache(s: &Settings) -> Vec<Step> {
    vec![Step::Remove { path: cache(s) }]
}

/// The tool folders whose entries are named by version.
const TOOL_DIRS: [&str; 17] = [
    "php",
    "bun",
    "node",
    "composer",
    "phpactor",
    "vp",
    "claude",
    "codex",
    "agy",
    "grok",
    "nats-server",
    "actionlint",
    "mold",
    "cargo-nextest",
    "sccache",
    "chrome-headless-shell",
    "conn-server",
];

/// What running processes and containers still use in the runtime folder.
#[derive(Debug, Default, PartialEq, Eq)]
struct RuntimeRefs {
    /// 12-hex top-level folders: views and the earlier layout's whole versions.
    views: BTreeSet<String>,
    /// Entries named under each tool folder: a minor link or a version folder.
    tools: BTreeMap<String, BTreeSet<String>>,
    vp_home_ids: BTreeSet<String>,
}

impl RuntimeRefs {
    fn extend(&mut self, other: Self) {
        self.views.extend(other.views);
        for (tool, names) in other.tools {
            self.tools.entry(tool).or_default().extend(names);
        }
        self.vp_home_ids.extend(other.vp_home_ids);
    }

    fn tool(&self, tool: &str) -> BTreeSet<String> {
        self.tools.get(tool).cloned().unwrap_or_default()
    }

    fn record_path(&mut self, root: &Path, raw: &str) {
        let cleaned = raw.strip_suffix(" (deleted)").unwrap_or(raw);
        let Ok(rel) = Path::new(cleaned).strip_prefix(root) else {
            return;
        };
        let mut parts = rel.components().filter_map(|c| match c {
            Component::Normal(s) => s.to_str(),
            _ => None,
        });
        let Some(first) = parts.next() else {
            return;
        };
        let second = parts.next().filter(|name| !name.starts_with('.'));
        if first == "vite-plus" {
            if let Some(id) = second {
                self.vp_home_ids.insert(id.to_owned());
            }
        } else if TOOL_DIRS.contains(&first) {
            if let Some(name) = second {
                self.tools
                    .entry(first.to_owned())
                    .or_default()
                    .insert(name.to_owned());
            }
        } else if super::is_lower_hex_12(first) {
            self.views.insert(first.to_owned());
        }
    }

    /// A container's recorded selection (`user.orbit.runtime.{php,bun}`) names a minor it runs with.
    fn record_selection(&mut self, key: &str, value: &str) {
        let tool = match key {
            SELECTION_PHP_KEY => "php",
            SELECTION_BUN_KEY => "bun",
            _ => return,
        };
        if orbit_proto::runtimes::is_minor(value) {
            self.tools
                .entry(tool.to_owned())
                .or_default()
                .insert(value.to_owned());
        }
    }
}

/// What running processes use: every path they name ([`super::proc_paths`]).
fn refs_from_processes(root: &Path, paths: &[String]) -> RuntimeRefs {
    let mut refs = RuntimeRefs::default();
    for path in paths {
        refs.record_path(root, path);
    }
    refs
}

fn refs_from_instances_json(root: &Path, instances: &[Value]) -> RuntimeRefs {
    let mut refs = RuntimeRefs::default();
    for instance in instances {
        for key in ["devices", "expanded_devices"] {
            let Some(devices) = instance.get(key).and_then(Value::as_object) else {
                continue;
            };
            for device in devices.values() {
                if device.get("type").and_then(Value::as_str) != Some("disk") {
                    continue;
                }
                if let Some(source) = device.get("source").and_then(Value::as_str) {
                    refs.record_path(root, source);
                }
            }
        }
        for key in ["config", "expanded_config"] {
            let Some(config) = instance.get(key).and_then(Value::as_object) else {
                continue;
            };
            for (name, value) in config {
                let Some(value) = value.as_str() else {
                    continue;
                };
                refs.record_selection(name, value);
                for segment in value.split(':') {
                    refs.record_path(root, segment);
                }
            }
        }
    }
    refs
}

/// What Incus containers name. A node without Incus has none; one whose Incus folder exists without its socket (the
/// daemon is down) cannot be read, so it fails closed.
fn refs_from_incus_at(socket: &Path, incus_dir: &Path, root: &Path) -> Result<RuntimeRefs, String> {
    if !socket.try_exists().map_err(|e| e.to_string())? {
        if incus_dir.try_exists().map_err(|e| e.to_string())? {
            return Err(format!(
                "{} exists but the incus socket {} does not",
                incus_dir.display(),
                socket.display()
            ));
        }
        return Ok(RuntimeRefs::default());
    }
    let Some(socket_str) = socket.to_str() else {
        return Err(format!(
            "incus socket path {} is not UTF-8",
            socket.display()
        ));
    };
    let deadline = Instant::now() + Duration::from_secs(30);
    let value = orbit_incus::Local::at(socket_str)
        .query::<Value>("/1.0/instances?all-projects=true&recursion=1", deadline)
        .map_err(|error| format!("{}: {}", error.code, error.detail))?;
    let instances = value
        .as_array()
        .ok_or_else(|| "unexpected non-array instances response from Incus".to_owned())?;
    for instance in instances {
        let mut inspected = false;
        for key in ["devices", "expanded_devices", "config", "expanded_config"] {
            if let Some(fields) = instance.get(key) {
                let fields = fields.as_object().ok_or("invalid Incus instance fields")?;
                for value in fields.values() {
                    if key.ends_with("devices") {
                        if !value["type"].is_string()
                            || value.get("source").is_some_and(|s| !s.is_string())
                        {
                            return Err("invalid Incus device".into());
                        }
                    } else if !value.is_string() {
                        return Err("invalid Incus configuration".into());
                    }
                }
                inspected = true;
            }
        }
        if !inspected {
            return Err("missing Incus instance references".into());
        }
    }
    Ok(refs_from_instances_json(root, instances))
}

/// The name of the entry a link in the same folder points at (`8.5.13` for `php/8.5 -> 8.5.13`).
fn sibling_target(link: &Path) -> Option<String> {
    let target = fs::read_link(link).ok()?;
    let mut components = target.components();
    match (components.next(), components.next()) {
        (Some(Component::Normal(name)), None) => name.to_str().map(str::to_owned),
        _ => None,
    }
}

/// The Vite+ home a view or the root's `vite-plus-home` link names (`.../vite-plus/<id>`).
fn linked_vp_home_id(link: &Path) -> Option<String> {
    let target = fs::read_link(link).ok()?;
    if target.parent()?.file_name()?.to_str()? != "vite-plus" {
        return None;
    }
    target.file_name()?.to_str().map(str::to_owned)
}

/// The Node.js versions a Vite+ home's bundled Node links to (`js_runtime/node/<v> -> ../../../../node/<v>`).
fn linked_node_versions(vp_home: &Path) -> BTreeSet<String> {
    fs::read_dir(vp_home.join("js_runtime/node"))
        .into_iter()
        .flatten()
        .filter_map(|entry| {
            let target = fs::read_link(entry.ok()?.path()).ok()?;
            if target.parent()?.file_name()?.to_str()? != "node" {
                return None;
            }
            target.file_name()?.to_str().map(str::to_owned)
        })
        .collect()
}

/// A version folder's name: three or four dot-separated decimal parts (`8.5.13`, `2026.11.22.0`).
fn is_release(name: &str) -> bool {
    let parts: Vec<&str> = name.split('.').collect();
    (3..=4).contains(&parts.len())
        && parts
            .iter()
            .all(|p| !p.is_empty() && p.len() <= 8 && p.bytes().all(|b| b.is_ascii_digit()))
}

/// Whether `name` is a version folder under `tool`: `conn-server` recognizes 64-char lowercase hex archive
/// digests, 40-char lowercase hex commit SHAs and semver releases (`0.7.3`, `1.0.0-rc.1`); other tools use
/// [`is_release`].
fn is_release_for(tool: &str, name: &str) -> bool {
    if tool == conn_server::DIR_NAME {
        conn_server::is_conn_server_id(name)
    } else {
        is_release(name)
    }
}

/// The entries of a tool folder, by kind. Never follows a link.
#[derive(Default)]
struct Entries {
    /// Minor links (`8.5`) and the sibling each points at.
    minor_links: BTreeMap<String, Option<String>>,
    /// Version folders (`8.5.13`, or archive digest / commit SHA / semver for `conn-server`).
    releases: BTreeSet<String>,
    /// `current`'s sibling target, when `current` is a link.
    current: Option<String>,
    previous: Option<String>,
}

fn read_entries(dir: &Path, tool: &str) -> Option<Entries> {
    if !fs::symlink_metadata(dir).ok()?.is_dir() {
        return None;
    }
    let entries = match fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return None,
        Err(error) => {
            tracing::warn!(dir = %dir.display(), %error, "failed to read runtime folder for pruning");
            return None;
        }
    };
    let mut out = Entries::default();
    for entry in entries {
        let entry = match entry {
            Ok(e) => e,
            Err(error) => {
                tracing::warn!(dir = %dir.display(), %error, "failed reading runtime folder entry");
                return None;
            }
        };
        let name = entry.file_name().to_string_lossy().into_owned();
        let path = entry.path();
        let meta = fs::symlink_metadata(&path).ok()?;
        if meta.file_type().is_symlink() {
            if name == "current" {
                out.current = Some(sibling_target(&path)?);
            } else if name == "previous" {
                out.previous = Some(sibling_target(&path)?);
            } else if orbit_proto::runtimes::is_minor(&name) {
                out.minor_links.insert(name, sibling_target(&path));
            }
        } else if meta.is_dir() && is_release_for(tool, &name) {
            out.releases.insert(name);
        }
    }
    Some(out)
}

fn remove_link(path: &Path) -> bool {
    match fs::remove_file(path) {
        Ok(()) => {
            tracing::info!(path = %path.display(), "pruned unserved runtime link");
            true
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => false,
        Err(error) => {
            tracing::warn!(path = %path.display(), %error, "failed to prune runtime link");
            false
        }
    }
}

fn remove_tree(path: &Path) -> bool {
    match fs::remove_dir_all(path) {
        Ok(()) => {
            tracing::info!(path = %path.display(), "pruned unused runtime folder");
            true
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => false,
        Err(error) => {
            tracing::warn!(path = %path.display(), %error, "failed to prune runtime folder");
            false
        }
    }
}

/// Prunes one tool folder. Keeps the `desired` minor links and versions, `current` and its target, every name in
/// `refs`, every version in `extra`, and the version each kept minor link points at. A link that is no minor and a
/// folder that is no version are never touched.
fn prune_tool(
    dir: &Path,
    tool: &str,
    desired: &BTreeMap<String, String>,
    refs: &BTreeSet<String>,
    extra: &BTreeSet<String>,
) -> bool {
    let Some(entries) = read_entries(dir, tool) else {
        return false;
    };
    let mut keep_links: BTreeSet<&String> = desired.keys().collect();
    keep_links.extend(entries.minor_links.keys().filter(|m| refs.contains(*m)));
    if let Some(current) = &entries.current {
        keep_links.extend(entries.minor_links.keys().filter(|m| *m == current));
    }
    let mut keep_releases: BTreeSet<String> = desired.values().cloned().collect();
    keep_releases.extend(refs.iter().cloned());
    keep_releases.extend(extra.iter().cloned());
    keep_releases.extend(entries.current.clone());
    keep_releases.extend(entries.previous);
    for (minor, target) in &entries.minor_links {
        if keep_links.contains(minor) {
            keep_releases.extend(target.clone());
        }
    }
    let mut changed = false;
    for minor in entries.minor_links.keys() {
        if !keep_links.contains(minor) {
            changed |= remove_link(&dir.join(minor));
        }
    }
    for release in &entries.releases {
        if !keep_releases.contains(release) && remove_tree(&dir.join(release)) {
            changed = true;
            if matches!(tool, "claude" | "codex" | "agy" | "grok") {
                remove_link(&dir.join(format!(".{release}.verified")));
            }
        }
    }
    changed
}

fn prune_runtime_tree(root: &Path, keep: &Layout, refs: &RuntimeRefs) -> bool {
    let mut changed = false;

    // Views and the earlier layout's whole versions: the view, `current`'s target and what is still used.
    let mut keep_views = refs.views.clone();
    keep_views.insert(keep.view.clone());
    keep_views.extend(sibling_target(&root.join("current")));
    let mut retained_views = Vec::new();
    match fs::read_dir(root) {
        Ok(entries) => {
            for entry in entries {
                let entry = match entry {
                    Ok(e) => e,
                    Err(error) => {
                        tracing::warn!(root = %root.display(), %error, "failed reading runtime directory entry");
                        continue;
                    }
                };
                let name = entry.file_name().to_string_lossy().into_owned();
                if !super::is_lower_hex_12(&name) {
                    continue;
                }
                let path = entry.path();
                let Ok(meta) = fs::symlink_metadata(&path) else {
                    continue;
                };
                if !meta.is_dir() {
                    continue;
                }
                if keep_views.contains(&name) || !remove_tree(&path) {
                    retained_views.push(path);
                } else {
                    changed = true;
                }
            }
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => return false,
        Err(error) => {
            tracing::warn!(root = %root.display(), %error, "failed to read runtime root for pruning");
            return false;
        }
    }

    // Vite+ homes: the current one, the root link's, each retained view's, and what is still used.
    let mut keep_vp_ids = refs.vp_home_ids.clone();
    keep_vp_ids.insert(keep.vp_home_id.clone());
    keep_vp_ids.extend(linked_vp_home_id(&root.join("vite-plus-home")));
    for dir in &retained_views {
        keep_vp_ids.extend(linked_vp_home_id(&dir.join("vite-plus-home")));
    }
    let vp_root = root.join("vite-plus");
    match fs::read_dir(&vp_root) {
        Ok(entries) => {
            for entry in entries {
                let entry = match entry {
                    Ok(e) => e,
                    Err(error) => {
                        tracing::warn!(root = %vp_root.display(), %error, "failed reading vite-plus directory entry");
                        continue;
                    }
                };
                let name = entry.file_name().to_string_lossy().into_owned();
                if !super::is_lower_hex_12(&name) || keep_vp_ids.contains(&name) {
                    continue;
                }
                let path = entry.path();
                if fs::symlink_metadata(&path).is_ok_and(|m| m.is_dir()) {
                    changed |= remove_tree(&path);
                }
            }
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => {
            tracing::warn!(root = %vp_root.display(), %error, "failed to read vite-plus root for pruning");
        }
    }
    // The Node.js each kept Vite+ home links its bundled Node to.
    let home_nodes: BTreeSet<String> = keep_vp_ids
        .iter()
        .flat_map(|id| linked_node_versions(&vp_root.join(id)))
        .collect();

    let none = BTreeSet::new();
    let single = |version: &str| BTreeMap::from([(String::new(), version.to_owned())]);
    let cli = |name: &str| {
        keep.providers
            .get(name)
            .map(|v| single(v))
            .unwrap_or_default()
    };
    // On a co-located app-prod host, or an `app-dev` node without a pinned Conn Server, `keep.conn_server` is `None`;
    // `prune_tool` still preserves `conn-server/current` (and its target) plus every running process ref in `/proc`.
    let conn_server_desired = keep.conn_server.as_deref().map(single).unwrap_or_default();
    let last_conn_servers = last_usable_conn_servers(root, keep.conn_server.as_deref());
    let nats_server_desired = keep.nats_server.as_deref().map(single).unwrap_or_default();
    let actionlint_desired = keep.actionlint.as_deref().map(single).unwrap_or_default();
    let mold_desired = keep.mold.as_deref().map(single).unwrap_or_default();
    let nextest_desired = keep
        .cargo_nextest
        .as_deref()
        .map(single)
        .unwrap_or_default();
    let sccache_desired = keep.sccache.as_deref().map(single).unwrap_or_default();
    let chrome_desired = keep
        .chrome_headless_shell
        .as_deref()
        .map(single)
        .unwrap_or_default();
    for (tool, desired, extra) in [
        ("php", keep.php.clone(), &none),
        ("bun", keep.bun.clone(), &none),
        ("node", keep.node.clone(), &home_nodes),
        ("composer", single(&keep.composer), &none),
        ("phpactor", single(&keep.phpactor), &none),
        ("vp", single(&keep.vp), &none),
        ("claude", cli("claude"), &none),
        ("codex", cli("codex"), &none),
        ("agy", cli("agy"), &none),
        ("grok", cli("grok"), &none),
        ("nats-server", nats_server_desired, &none),
        ("actionlint", actionlint_desired, &none),
        ("mold", mold_desired, &none),
        ("cargo-nextest", nextest_desired, &none),
        ("sccache", sccache_desired, &none),
        ("chrome-headless-shell", chrome_desired, &none),
        (
            conn_server::DIR_NAME,
            conn_server_desired,
            &last_conn_servers,
        ),
    ] {
        changed |= prune_tool(&root.join(tool), tool, &desired, &refs.tool(tool), extra);
    }
    changed
}

/// The complete Conn Server installs pruning must keep because neither the pinned `desired` folder nor `current`'s target
/// is a complete install: all of them, so the last usable Conn Server serving existing Instances is never deleted. Empty
/// when either of those is complete, so superseded installs are reclaimed as usual.
fn last_usable_conn_servers(root: &Path, desired: Option<&str>) -> BTreeSet<String> {
    let conn_server_root = root.join(conn_server::DIR_NAME);
    if desired.is_some_and(|id| conn_server::conn_server_installed(root, id))
        || conn_server::active_conn_server(root).is_some()
    {
        return BTreeSet::new();
    }
    let Ok(entries) = fs::read_dir(&conn_server_root) else {
        return BTreeSet::new();
    };
    entries
        .filter_map(Result::ok)
        .filter_map(|entry| entry.file_name().into_string().ok())
        .filter(|id| conn_server::conn_server_installed(root, id))
        .collect()
}

/// The observer and the locked cleanup use the same definition of disposable work.
/// Conn Server may have no download URL on a retry, so keep its seed until publication.
pub(crate) fn disposable_parts<'a>(
    root: &'a Path,
    cache: &Path,
    conn_servers: &'a [Option<&orbit_proto::conn_server::ConnServerIdentity>],
) -> impl Iterator<Item = std::path::PathBuf> + 'a {
    use std::os::unix::fs::MetadataExt as _;
    let entries = fs::symlink_metadata(cache)
        .ok()
        .filter(|m| {
            m.is_dir() && m.uid() == rustix::process::geteuid().as_raw() && m.mode() & 0o022 == 0
        })
        .and_then(|_| fs::read_dir(cache).ok());
    entries.into_iter().flatten().filter_map(move |entry| {
        let entry = entry.ok()?;
        let filename = entry.file_name();
        let name = filename.to_str()?;
        let temporary = name
            .strip_prefix(".download-")
            .is_some_and(|id| uuid::Uuid::try_parse(id).is_ok_and(|uuid| uuid.to_string() == id));
        if !(temporary || orbit_proto::conn_server::is_valid_sha256(name))
            || !entry.file_type().ok()?.is_file()
            || (conn_servers.iter().flatten().any(|pin| pin.sha256 == name)
                && !conn_server_installed(root, name))
        {
            return None;
        }
        Some(entry.path())
    })
}

/// Call once under the role lock after every consumer has succeeded. All writers
/// take that lock, so any temporary downloads still here have been abandoned.
pub(crate) fn reclaim_parts(
    root: &Path,
    cache: &Path,
    conn_servers: &[Option<&orbit_proto::conn_server::ConnServerIdentity>],
) {
    for path in disposable_parts(root, cache, conn_servers) {
        match fs::remove_file(&path) {
            Ok(()) => tracing::info!(path = %path.display(), "reclaimed runtime download"),
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => {
                tracing::warn!(path = %path.display(), %error, "failed to reclaim runtime download")
            }
        }
    }
}

/// Where the node's running processes and Incus containers are read from.
#[derive(Debug, Clone)]
pub(crate) struct Inspect {
    pub(crate) proc_root: std::path::PathBuf,
    pub(crate) incus_socket: std::path::PathBuf,
    pub(crate) incus_dir: std::path::PathBuf,
}

impl Inspect {
    /// The node itself: `/proc` and the default Incus socket.
    pub(crate) fn system() -> Self {
        Self {
            proc_root: "/proc".into(),
            incus_socket: orbit_incus::DEFAULT_SOCKET.into(),
            incus_dir: "/var/lib/incus".into(),
        }
    }
}

/// What still needs the Vite+ home `<root>/vite-plus/<id>`, by the rules [`prune`] keeps a home by: the root's
/// `vite-plus-home` link, a view folder's `vite-plus-home` link, or a path a running process or Incus container
/// names. `None` when nothing does. A folder, process or Incus that cannot be read counts as a use, so a home is never
/// taken for unused on an inspection error.
pub(super) fn vp_home_use(root: &Path, id: &str, inspect: &Inspect) -> Option<String> {
    let names = |link: &Path| linked_vp_home_id(link).is_some_and(|linked| linked == id);
    if names(&root.join("vite-plus-home")) {
        return Some("the vite-plus-home link names it".into());
    }
    match fs::read_dir(root) {
        Ok(entries) => {
            for entry in entries {
                let Ok(entry) = entry else {
                    return Some(format!("cannot read {}", root.display()));
                };
                let name = entry.file_name().to_string_lossy().into_owned();
                if super::is_lower_hex_12(&name)
                    && fs::symlink_metadata(entry.path()).is_ok_and(|meta| meta.is_dir())
                    && names(&entry.path().join("vite-plus-home"))
                {
                    return Some(format!("the view {name} names it"));
                }
            }
        }
        Err(error) => return Some(format!("cannot read {}: {error}", root.display())),
    }
    let mut refs = match super::proc_paths(&inspect.proc_root, root) {
        Ok(paths) => refs_from_processes(root, &paths),
        Err(error) => return Some(format!("cannot read running processes: {error}")),
    };
    match refs_from_incus_at(&inspect.incus_socket, &inspect.incus_dir, root) {
        Ok(incus) => refs.extend(incus),
        Err(error) => return Some(format!("cannot inspect Incus containers: {error}")),
    }
    refs.vp_home_ids
        .contains(id)
        .then(|| "a running process or container names it".into())
}

/// Best-effort post-reconciliation runtime prune pass after idle containers restart onto a new
/// Conn Server release, so unreferenced `<old_id>` directories are reclaimed promptly. Acquires the
/// node role lock so it never races with a concurrent role operation.
pub(crate) fn prune_after_reconcile(s: &Settings) {
    let _lock = match crate::executor::role::lock(s) {
        Ok(lock) => lock,
        Err(error) => {
            tracing::warn!(%error, "skipping post-reconcile runtime prune: role lock unavailable");
            return;
        }
    };
    let effective = s.effective();
    let keep = Layout::of_dev_for(
        &effective.runtimes(),
        effective.conn_server.as_ref(),
        effective.linux_arch(),
    )
    .with_providers(effective.provider_clis.as_ref());
    if let Err(error) = prune(Path::new(&root(&effective)), &keep) {
        tracing::warn!(%error, "post-reconcile runtime prune failed");
    }
}

/// Best-effort pruning of what the runtime folder no longer serves: minor links and patches of minors the node no
/// longer serves, superseded patches and tool versions, the earlier layout's whole versions, and unreferenced Vite+ homes.
/// Whatever a running process's executable (`/proc/<pid>/exe`) or any Incus container's
/// configuration or disks name stays. Fails closed (skips pruning with a warning) if `/proc` or Incus instance
/// references cannot be read, so a live runtime is never deleted on an inspection error. Never follows a link.
pub(super) fn prune(root: &Path, keep: &Layout) -> Result<bool, String> {
    prune_with(
        root,
        keep,
        Path::new("/proc"),
        Path::new(orbit_incus::DEFAULT_SOCKET),
        Path::new("/var/lib/incus"),
    )
}

// A standalone host owns only stamped releases, never another program's
// cache or a pre-existing, unmarked installation.
pub(crate) fn prune_providers(
    root: &Path,
    inspect: &Inspect,
    pins: &[orbit_agent::provider_cli::Pin],
) {
    let Some(refs) = inspect_references(
        root,
        &inspect.proc_root,
        &inspect.incus_socket,
        &inspect.incus_dir,
    ) else {
        return;
    };
    for pin in pins {
        let name = pin.cli.folder();
        let dir = root.join(name);
        let Some(entries) = read_entries(&dir, name) else {
            continue;
        };
        let live = refs.tool(name);
        for release in entries.releases {
            let proof = dir.join(format!(".{release}.verified"));
            if release != pin.version
                && !live.contains(&release)
                && entries.current.as_ref() != Some(&release)
                && entries.previous.as_ref() != Some(&release)
                && fs::symlink_metadata(&proof).is_ok_and(|m| m.is_file())
                && remove_tree(&dir.join(&release))
            {
                remove_link(&proof);
            }
        }
    }
}

fn inspect_references(
    root: &Path,
    proc_root: &Path,
    incus_socket: &Path,
    incus_dir: &Path,
) -> Option<RuntimeRefs> {
    let paths = match super::proc_paths(proc_root, root) {
        Ok(paths) => paths,
        Err(error) => {
            tracing::warn!(
                proc_root = %proc_root.display(),
                %error,
                "skipping runtime prune: cannot read running processes"
            );
            return None;
        }
    };
    let incus_refs = match refs_from_incus_at(incus_socket, incus_dir, root) {
        Ok(refs) => refs,
        Err(error) => {
            tracing::warn!(
                socket = %incus_socket.display(),
                %error,
                "skipping runtime prune: cannot inspect incus instances"
            );
            return None;
        }
    };
    let mut refs = refs_from_processes(root, &paths);
    refs.extend(incus_refs);
    Some(refs)
}

fn prune_with(
    root: &Path,
    keep: &Layout,
    proc_root: &Path,
    incus_socket: &Path,
    incus_dir: &Path,
) -> Result<bool, String> {
    let Some(refs) = inspect_references(root, proc_root, incus_socket, incus_dir) else {
        return Ok(false);
    };
    Ok(prune_runtime_tree(root, keep, &refs))
}

/// Serializes the tests that write stub executables and run them. A stub a test is still writing is open for writing in
/// every child another test forks meanwhile, and running it then fails with `ETXTBSY`.
#[cfg(test)]
pub(super) fn stub_runs() -> std::sync::MutexGuard<'static, ()> {
    static STUBS: std::sync::Mutex<()> = std::sync::Mutex::new(());
    // The tests check the modes the steps leave, which follow the umask.
    crate::standard_test_umask();
    // A test that panicked while holding the lock leaves nothing for the next one to repair.
    STUBS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

#[cfg(test)]
pub(crate) mod tests;
