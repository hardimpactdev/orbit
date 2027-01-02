//! The Instance container host: Incus, its pool (ZFS dataset on a real node, btrfs on a nested
//! node), ZFS ARC cap, bridge, egress proxy (`orbit-agent proxy`), guard NIC ACL, project, default
//! profile, and the Instance image, as Orbit's app-dev convergence prepares a Node.
//!
//! Orbit installs pinned Incus packages and upgrades only older upstream versions. A node with
//! `zfs_parent_dataset` configured makes `<zfs_parent_dataset>/<pool>` as a ZFS Incus pool tagged
//! with [`pool_owner`], and caps the ZFS ARC (`zfs_arc_max`). A nested node without
//! `zfs_parent_dataset` gets a btrfs pool in [`nested_pool_source`], which the role makes on the
//! node's btrfs root and removes with the role. Every container, development and production, gets
//! the node's runtime folder read-only at the same path, so all of them share one copy of each
//! runtime's executable pages; a container's `PATH` names the PHP and Bun minors it selects
//! ([`Selection`]). Containers reach the internet only through the node's egress proxy on the
//! bridge's gateway address.
//!
//! The pool, bridge, project and profile go through `orbit-incus` ([`converge`]), and so does the
//! image build ([`build_image`]). The removal stays a script.

use std::collections::{BTreeMap, BTreeSet};
use std::os::unix::fs::DirBuilderExt;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use orbit_incus::{
    FileKind, FileOwner, FilePath, Local, NetworkRequest, PoolQuery, PoolRequest, ProfileRequest,
    ProjectRequest, RemoteImage, VolumeRequest,
};
use orbit_proto::role_settings::LinuxArchitecture;
use serde_json::{Value, json};

use super::instance_image::{self, Definition, GuestStep, Pace};
use super::{Settings, Step, access, egress, pins, runner, runtime};
use crate::executor::{instance_lock, schedules::reporter};
use runtime::{Download, Flavor};

pub(crate) mod pkg_cache;

/// The stock image the Instance image starts from (Orbit's `ubuntu-26.04-instance-stock`).
pub const STOCK_IMAGE: &str = "images:ubuntu/26.04";

/// The workspace inside every Instance container, owned by `agent` (Orbit's `InstanceHostIntent::Workspace`).
pub const WORKSPACE: &str = "/srv/workspace";

/// Where eligible containers mount the node-level shared package cache volume.
pub const PKG_CACHE_MOUNT: &str = "/srv/orbit-cache";

/// The Incus disk device name for the shared package cache volume.
pub const PKG_CACHE_DEVICE: &str = "pkg-cache";

/// The dedicated Incus profile in production (`<prefix>-releases`) that holds ONLY the shared
/// package cache disk device, attached exclusively to `prepare-instance-<id>` containers.
pub const PREPARE_PROFILE: &str = "prepare";

/// Quota applied to `<prefix>-pkg-cache` on ZFS pools so shared caches stay bounded without
/// deleting files inside active extracted Bun/pnpm/npm trees.
pub const PKG_CACHE_SIZE: &str = "20GiB";

/// Package manager cache subdirectories inside [`PKG_CACHE_MOUNT`].
pub const PKG_CACHE_SUBDIRS: [&str; 4] = ["composer", "npm", "bun", "pnpm"];

/// Environment variables pointing Composer, npm, Bun, and pnpm at [`PKG_CACHE_MOUNT`].
/// Exported only where [`PKG_CACHE_MOUNT`] is mounted (development containers on idmapped-capable
/// hosts and production preparation builds — never live production release containers).
pub const PKG_CACHE_ENV: [(&str, &str); 4] = [
    ("COMPOSER_CACHE_DIR", "/srv/orbit-cache/composer"),
    ("NPM_CONFIG_CACHE", "/srv/orbit-cache/npm"),
    ("BUN_INSTALL_CACHE_DIR", "/srv/orbit-cache/bun"),
    ("pnpm_config_store_dir", "/srv/orbit-cache/pnpm"),
];

/// Maximum age in days for files retained in the shared package cache.
const PKG_CACHE_MAX_AGE_DAYS: u32 = 30;

/// Minimum interval in minutes between best-effort shared cache prune walks (24 hours).
const PKG_CACHE_TRIM_INTERVAL_MINS: u32 = 1440;

/// The node-level custom Incus storage volume holding shared Composer/Node/Bun/pnpm package caches
/// (`<prefix>-pkg-cache`, e.g. `orbit-pkg-cache`).
pub fn pkg_cache_volume(s: &Settings) -> String {
    format!("{}-pkg-cache", s.prefix)
}

/// Orbit's minimum default ZFS ARC cap: 1 GiB (`task-container-host-system.yml`).
pub const MIN_DEFAULT_ARC_MAX: u64 = 1_073_741_824;

/// `instances` for development Instances, `releases` for production release containers (Orbit's `orbit-instances` and
/// `orbit-releases`).
fn kind(flavor: Flavor) -> &'static str {
    match flavor {
        Flavor::Development => "instances",
        Flavor::Production => "releases",
    }
}

/// The Incus project of the flavor's containers. For development Instances, honors the node's
/// `instance_project` setting (for example `alt-instances`) when set.
pub fn project(s: &Settings, flavor: Flavor) -> String {
    let s = s.effective();
    match flavor {
        Flavor::Development => s
            .instance_project
            .unwrap_or_else(|| format!("{}-{}", s.prefix, kind(flavor))),
        Flavor::Production => format!("{}-{}", s.prefix, kind(flavor)),
    }
}

/// Whether the node's settings name `nested_fleet`.
pub fn hosts_nested(s: &Settings) -> bool {
    // The persisted Hub settings, as [`project`] reads them: an action's settings may not carry them loaded.
    let read;
    let rs = match &s.role_settings {
        Some(rs) => Some(rs),
        None => {
            read = s.effective().role_settings;
            read.as_ref()
        }
    };
    rs.is_some_and(orbit_proto::RoleSettings::hosts_nested_fleet)
}

/// The Incus project of the node's nested-fleet Instances: `<prefix>-nested`, its own name so it never meets the
/// fan-out tooling's `<prefix>-instances-nested` or the shared Instance project.
pub fn nested_project(s: &Settings) -> String {
    format!("{}-nested", s.prefix)
}

/// The Incus storage pool the flavor's containers and their snapshots live on. For development
/// Instances, honors `instance_pool`, else `instance_project`, else `<prefix>-instances`.
pub fn pool(s: &Settings, flavor: Flavor) -> String {
    let s = s.effective();
    match flavor {
        Flavor::Development => s
            .instance_pool
            .or(s.instance_project)
            .unwrap_or_else(|| format!("{}-{}", s.prefix, kind(flavor))),
        Flavor::Production => format!("{}-{}", s.prefix, kind(flavor)),
    }
}

/// The modprobe.d file keeping the ZFS ARC cap across reboots (prefixed so a shared node never
/// overwrites another Orbit's `/etc/modprobe.d/orbit-instances-zfs.conf`).
pub fn zfs_arc_conf(s: &Settings) -> String {
    format!("/etc/modprobe.d/{}-instances-zfs.conf", s.prefix)
}

/// The APT preferences file that pinned an older Incus build at a priority that allows downgrades. The role no longer
/// writes it, so converging removes it.
pub fn legacy_incus_apt_pin(s: &Settings) -> String {
    format!("/etc/apt/preferences.d/{}-incus", s.prefix)
}

/// The bridge name for `prefix`: the prefix without hyphens, cut to fit Linux's 15-character
/// interface names, then `inst0` (`orbitinst0` with the plain prefix, as in Orbit).
pub fn bridge_for_prefix(prefix: &str) -> String {
    let base: String = prefix.chars().filter(|c| *c != '-').take(10).collect();
    format!("{base}inst0")
}

/// The bridge every container of the node joins: the prefix without hyphens, cut to fit Linux's 15-character interface
/// names, then `inst0` (`orbitinst0` with the plain prefix, as in Orbit).
pub fn bridge(s: &Settings) -> String {
    bridge_for_prefix(&s.prefix)
}

/// The folder a nested node's pool of the flavor lives in, on the node's btrfs root. The role makes it.
pub fn nested_pool_source(s: &Settings, flavor: Flavor) -> String {
    format!(
        "{}/{}-pool",
        s.lib(),
        &kind(flavor)[..kind(flavor).len() - 1]
    )
}

/// The `user.*` key on a pool the role made, so its removal deletes only that pool and never an operator's (Orbit's
/// `user.orbit.ci-runner`).
pub fn pool_owner(s: &Settings) -> String {
    format!("user.{}.instance-host", s.prefix)
}

/// The Incus drop-in that runs Incus without AppArmor on a nested node (Orbit's `50-orbit-nested.conf`, named with the
/// prefix as every name the role makes).
pub fn nested_conf(s: &Settings) -> String {
    format!(
        "/etc/systemd/system/incus.service.d/{}-nested.conf",
        s.prefix
    )
}

/// The alias creates start from; it points at the newest build of the image definition.
pub fn image(s: &Settings) -> String {
    format!("{}-instance", s.prefix)
}

pub use orbit_proto::runtimes::Selection;

/// The system part of every container's `PATH`, after the runtime folder's.
const SYSTEM_PATH: &str = "/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin";

/// The minors a new container records unless its Instance names others: the default PHP minor and no Bun.
pub fn default_selection() -> Selection {
    Selection {
        php: Some(pins::PHP_DEFAULT.to_owned()),
        bun: None,
    }
}

/// The runtime a container runs, as its Incus configuration records it ([`selection_config`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Runtime {
    /// A container that records no selection: one made before containers recorded their minors, or the project's
    /// default profile and image before a container records its own. It runs the default PHP minor through the runtime
    /// folder's `current/...` paths, which both the earlier whole-version layout and the view of the versioned layout
    /// serve, so it keeps working between an agent upgrade and the converge that builds the new layout.
    Legacy,
    /// A container that records its PHP and Bun minors.
    Selected(Selection),
}

impl Runtime {
    /// The runtime `config` records: [`Runtime::Legacy`] when it holds neither selection key.
    pub fn of(config: &BTreeMap<String, String>) -> Self {
        let php = config.get(runtime::SELECTION_PHP_KEY);
        let bun = config.get(runtime::SELECTION_BUN_KEY);
        if php.is_none() && bun.is_none() {
            return Self::Legacy;
        }
        let minor = |value: Option<&String>| value.filter(|v| *v != "off").cloned();
        Self::Selected(Selection {
            php: minor(php),
            bun: minor(bun),
        })
    }

    /// The runtime folder's part of the container's `PATH`, under `root`: the PHP minor, the Bun minor, then the shared
    /// programs.
    pub fn dirs(&self, root: &str) -> Vec<String> {
        match self {
            Self::Legacy => vec![
                format!("{root}/current/php/{}/bin", pins::PHP_DEFAULT),
                format!("{root}/current/bin"),
            ],
            Self::Selected(selection) => selection
                .php
                .iter()
                .map(|minor| runtime::php_bin(root, minor))
                .chain(
                    selection
                        .bun
                        .iter()
                        .map(|minor| runtime::bun_bin(root, minor)),
                )
                .chain([runtime::shared_bin(root)])
                .collect(),
        }
    }

    /// The folder holding the FrankenPHP the container serves with: its PHP minor's, else the default minor's, which
    /// the node always serves.
    pub fn web_bin(&self, root: &str) -> String {
        match self {
            Self::Legacy => format!("{root}/current/php/{}/bin", pins::PHP_DEFAULT),
            Self::Selected(selection) => runtime::php_bin(root, selection.web_php()),
        }
    }

    /// The PHP minor on the container's `PATH` and the folder of its binaries, when it runs PHP.
    pub fn php(&self, root: &str) -> Option<(&str, String)> {
        match self {
            Self::Legacy => Some((pins::PHP_DEFAULT, self.web_bin(root))),
            Self::Selected(selection) => selection
                .php
                .as_deref()
                .map(|minor| (minor, runtime::php_bin(root, minor))),
        }
    }
}

/// The Incus configuration that records `selection` on a container and gives every process it runs (Incus sessions,
/// lifecycle steps) the selection's `PATH`.
pub fn selection_config(s: &Settings, selection: &Selection) -> BTreeMap<String, String> {
    let minor = |m: &Option<String>| m.clone().unwrap_or_else(|| "off".to_owned());
    BTreeMap::from([
        (runtime::SELECTION_PHP_KEY.to_owned(), minor(&selection.php)),
        (runtime::SELECTION_BUN_KEY.to_owned(), minor(&selection.bun)),
        (
            "environment.PATH".to_owned(),
            path_for(s, &Runtime::Selected(selection.clone())),
        ),
    ])
}

/// The runtime folder's part of a container's `PATH` ([`Runtime::dirs`]).
pub fn runtime_dirs(s: &Settings, rt: &Runtime) -> Vec<String> {
    rt.dirs(&runtime::root(s))
}

/// The `PATH` of every process in a container that runs `rt`: its runtime folder parts first.
pub fn path_for(s: &Settings, rt: &Runtime) -> String {
    format!("{}:{SYSTEM_PATH}", runtime_dirs(s, rt).join(":"))
}

/// The folder holding the FrankenPHP a container that runs `rt` serves with ([`Runtime::web_bin`]).
pub fn web_bin(s: &Settings, rt: &Runtime) -> String {
    rt.web_bin(&runtime::root(s))
}

/// The `PATH` the project's default profile and the image give a container until it records its own selection.
pub fn path(s: &Settings) -> String {
    path_for(s, &Runtime::Legacy)
}

/// Incus's pinned Debian packages, in the cache folder [`incus_install`] empties of them. `vm` is the metapackage only
/// hosts that already have it upgrade.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IncusDebs {
    pub(super) vm: Download,
    pub(super) base: Download,
    pub(super) client: Download,
}

impl IncusDebs {
    fn of(s: &Settings) -> Self {
        let (vm, base, client) = pins::incus_debs(s.effective().linux_arch());
        let deb = |name: &str, pin: pins::Artifact| {
            let dest = format!("{}/debs/{name}_{}.deb", s.cache(), pins::INCUS_VERSION);
            Download::at(pin.url, pin.sha256, dest)
        };
        Self {
            vm: deb("incus", vm),
            base: deb("incus-base", base),
            client: deb("incus-client", client),
        }
    }
}

/// The writable Vite+ home inside every Instance container (Orbit's `/var/lib/orbit/vite-plus-home`).
/// Links `bin`, `current`, the `vp` version folder, `config.json`, and the bundled Node.js release under
/// `js_runtime/node/<version>` to the read-only runtime folder's `vite-plus-home`, keeping `cache`,
/// `package_manager`, and `js_runtime/node` writable by `agent` and `www-data` so `vp` can install project-pinned
/// Node.js versions when they differ from the bundled runtime.
pub fn vp_home(s: &Settings) -> String {
    format!("{}/vite-plus-home", s.lib())
}

/// The apt configuration drop-in that points apt in Instance containers at the egress proxy, so
/// `sudo apt-get` works even though `sudo` resets proxy environment variables (Orbit's
/// `/etc/apt/apt.conf.d/90orbit-egress`).
pub fn apt_egress_conf(s: &Settings) -> String {
    format!("/etc/apt/apt.conf.d/90{}-egress", s.prefix)
}

/// The container's egress proxy when it is a plain HTTP relay (`http://<host>:<port>`).
fn container_proxy(proxy: Option<&str>) -> Option<&str> {
    proxy.filter(|p| orbit_host::plain_proxy(p))
}

/// The environment every process in a container gets besides its `PATH`: Vite+'s home, optional
/// shared package cache paths (only when `/srv/orbit-cache` is mounted in that container class),
/// and, when the node sets an egress proxy, lower/upper-case proxy variables and
/// `NODE_USE_ENV_PROXY=1` (Orbit's `InstanceImage::environment` and `InstanceEgress::environment`).
fn environment(vp_home: &str, proxy: Option<&str>, pkg_cache: bool) -> Vec<(&'static str, String)> {
    let mut vars = vec![
        ("VP_HOME", vp_home.to_owned()),
        ("VP_NO_UPDATE_CHECK", "1".to_owned()),
    ];
    if pkg_cache {
        for (key, value) in PKG_CACHE_ENV {
            vars.push((key, value.to_owned()));
        }
    }
    if let Some(proxy) = container_proxy(proxy)
        && let Some(host) = egress::proxy_host(proxy)
    {
        let no_proxy = egress::no_proxy(host);
        for key in ["HTTP_PROXY", "HTTPS_PROXY"] {
            vars.push((key, proxy.to_owned()));
        }
        vars.push(("NO_PROXY", no_proxy.clone()));
        for key in ["http_proxy", "https_proxy"] {
            vars.push((key, proxy.to_owned()));
        }
        vars.push(("no_proxy", no_proxy));
        vars.push(("NODE_USE_ENV_PROXY", "1".to_owned()));
    }
    vars
}

fn systemd_assignments(path: &str, env: &[(&str, String)]) -> String {
    let mut parts = Vec::with_capacity(env.len() + 1);
    parts.push(format!("PATH={path}"));
    for (key, value) in env {
        if value.contains([' ', '\t', '"', '\\']) {
            let escaped = value.replace('\\', "\\\\").replace('"', "\\\"");
            parts.push(format!("\"{key}={escaped}\""));
        } else {
            parts.push(format!("{key}={value}"));
        }
    }
    parts.join(" ")
}

fn shell_assignments(path: &str, env: &[(&str, String)]) -> String {
    let mut parts = Vec::with_capacity(env.len() + 1);
    parts.push(format!("PATH={path}"));
    for (key, value) in env {
        if value.contains([' ', '\t', '\'', '"', '\\']) {
            let escaped = value.replace('\'', "'\\''");
            parts.push(format!("{key}='{escaped}'"));
        } else {
            parts.push(format!("{key}={value}"));
        }
    }
    parts.join(" ")
}

/// Guarded shell exports for [`PKG_CACHE_ENV`] in `/etc/profile.d/90-<prefix>-runtime.sh`:
/// only exports package cache variables when [`PKG_CACHE_MOUNT`] is actually mounted so
/// interactive commands never fail if the mount is absent.
fn pkg_cache_shell_guard(pkg_cache: bool) -> String {
    if !pkg_cache {
        return String::new();
    }
    let exports = PKG_CACHE_ENV
        .iter()
        .map(|(key, value)| format!("{key}={value}"))
        .collect::<Vec<_>>()
        .join(" ");
    format!("if [ -d {PKG_CACHE_MOUNT} ]; then\n    export {exports}\nfi\n")
}

/// Puts `dirs` in front of a development login shell's `PATH`, each named once: an entry of `dirs` that `PATH` already
/// holds, as a shell started from a systemd unit with [`runtime_env_files`]'s environment or a nested login shell does,
/// moves to the front instead of repeating. An empty `PATH` becomes `dirs` alone. Plain POSIX `sh`, with no field
/// splitting or globbing of `PATH`.
fn shell_path_prepend(dirs: &str) -> String {
    format!(
        "_orbit_rest=$PATH:\n_orbit_path=\nwhile [ -n \"$_orbit_rest\" ]; do\n    _orbit_dir=${{_orbit_rest%%:*}}\n    \
         _orbit_rest=${{_orbit_rest#*:}}\n    case \":{dirs}:\" in\n        *\":$_orbit_dir:\"*) ;;\n        \
         *) _orbit_path=${{_orbit_path:+$_orbit_path:}}$_orbit_dir ;;\n    esac\ndone\n\
         PATH={dirs}${{_orbit_path:+:$_orbit_path}}\nunset _orbit_rest _orbit_path _orbit_dir\n"
    )
}

/// The variable that names the `nats-server` binary the live NATS tests start (`monorepo/check.py`, CI).
const TEST_NATS_SERVER_ENV: &str = "ORBIT_TEST_NATS_SERVER";

/// The runtime folder's pinned `nats-server` in a container whose runtime part of the `PATH` is `dirs`: inside its
/// shared programs, the last of `dirs` ([`Runtime::dirs`]), which `runtime::install_dev` links it into.
fn test_nats_server(dirs: &str) -> String {
    let shared_bin = dirs.rsplit(':').next().unwrap_or(dirs);
    format!("{shared_bin}/nats-server")
}

/// The variable that names the browser the annotation overlay browser tests run (`monorepo/check.py`,
/// `conn/apps/gpui/crates/conn-panel-browser/run-overlay-browser-tests.sh`).
const OVERLAY_TEST_CHROME_ENV: &str = "CONN_OVERLAY_TEST_CHROME";

/// Disables Cargo's incremental compilation cache in development containers, matching `dev/cargo.sh` and CI.
const CARGO_INCREMENTAL_ENV: &str = "CARGO_INCREMENTAL";

/// Target-scoped Linux GNU `mold` linker flags matching `runtime::MOLD` / `runtime::MOLD_LINUX_ARM64`
/// (Orbit's Linux `app-dev` container runtime tools), so raw `cargo`, `dev/cargo.sh`, and `monorepo/task-check.sh`
/// share identical Cargo build fingerprints without affecting `musl` or cross-target builds.
const CARGO_X86_64_LINUX_GNU_RUSTFLAGS_ENV: &str =
    "CARGO_TARGET_X86_64_UNKNOWN_LINUX_GNU_RUSTFLAGS";
const CARGO_AARCH64_LINUX_GNU_RUSTFLAGS_ENV: &str =
    "CARGO_TARGET_AARCH64_UNKNOWN_LINUX_GNU_RUSTFLAGS";

fn cargo_linux_gnu_rustflags_env(arch: LinuxArchitecture) -> &'static str {
    match arch {
        LinuxArchitecture::X86_64 => CARGO_X86_64_LINUX_GNU_RUSTFLAGS_ENV,
        LinuxArchitecture::Aarch64 => CARGO_AARCH64_LINUX_GNU_RUSTFLAGS_ENV,
    }
}

pub(crate) fn runtime_conf_path(prefix: &str) -> String {
    format!("/etc/systemd/system.conf.d/90-{prefix}-runtime.conf")
}

/// Names the compiler Cargo wraps `rustc` with: the runtime folder's `sccache` ([`runtime::sccache`]).
const RUSTC_WRAPPER_ENV: &str = "RUSTC_WRAPPER";
/// Where that `sccache` listens for its own clients.
const SCCACHE_SERVER_UDS_ENV: &str = "SCCACHE_SERVER_UDS";

/// Which development variables a container's runtime environment holds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Toolset {
    /// None: a production container.
    Production,
    /// The test tools and Cargo's build parity.
    Development {
        /// And the node's compiler cache on the services door. All of its variables or none.
        sccache: bool,
    },
}

impl Toolset {
    /// What a container of `flavor` gets from the runtime folder `root`. A restricted clone gets the same as any other
    /// development container: the services door decides whose compiled code each of them shares. A runtime folder from
    /// before `sccache` has no wrapper to name, and Cargo fails without it.
    pub(crate) fn of(root: &str, flavor: Flavor) -> Self {
        match flavor {
            Flavor::Production => Self::Production,
            Flavor::Development => Self::Development {
                sccache: Path::new(&runtime::sccache(root)).exists(),
            },
        }
    }
}

/// The variables that send a container's Rust builds to the node's compiler cache, without the socket of `sccache`'s
/// own server, which depends on the user. The check of the cache at the server's start is off: a build that starts
/// while the agent restarts must not fail on it, and a cache that stays away is only a miss.
fn sccache_environment(root: &str, bridge: &str) -> [(&'static str, String); 4] {
    [
        (RUSTC_WRAPPER_ENV, runtime::sccache(root)),
        (
            "SCCACHE_WEBDAV_ENDPOINT",
            format!("http://{bridge}:{}/sccache", orbit_ai_forwarder::PORT),
        ),
        ("SCCACHE_WEBDAV_DISABLE_CREATE_DIR", "true".to_owned()),
        ("SCCACHE_SKIP_CACHE_CHECK", "true".to_owned()),
    ]
}

/// `sccache`'s socket in the runtime folder `run` of its user. Unlike the default port and `HOME`, it is the same for
/// every shell and unit of one user and for no other.
fn sccache_socket(prefix: &str, run: &str) -> String {
    format!("{run}/{prefix}-sccache.sock")
}

/// The login shell's part of [`sccache_environment`]. A user without a runtime folder of their own, such as
/// `www-data`, gets none of it, also when a unit passed it on.
fn sccache_shell(prefix: &str, env: &[(&str, String)]) -> String {
    let exports: String = env
        .iter()
        .map(|(key, value)| format!(" {key}={value}"))
        .collect();
    let names: String = env.iter().map(|(key, _)| format!(" {key}")).collect();
    format!(
        "_orbit_run=/run/user/$(id -u)\nif [ -w \"$_orbit_run\" ]; then\n    \
         export{exports} {SCCACHE_SERVER_UDS_ENV}={}\nelse\n    \
         unset{names} {SCCACHE_SERVER_UDS_ENV}\nfi\nunset _orbit_run\n",
        sccache_socket(prefix, "$_orbit_run")
    )
}

/// Linker flags pairing the `runtime::MOLD` binary in `root/bin` with Cargo's native Linux GNU target.
fn cargo_linux_gnu_rustflags(root: &str) -> String {
    format!(
        "-C link-arg=-fuse-ld=mold -C link-arg=-B{}",
        runtime::shared_bin(root)
    )
}

/// The runtime environment files written for systemd units and login shells inside a container. `dirs` is the runtime
/// folder's part of its `PATH` ([`runtime_dirs`]). Only a `development` container's login profile names each runtime
/// folder once ([`shell_path_prepend`]); a production one keeps its plain prepend, so its image stays as it was. A
/// `development` container's units and shells also get [`TEST_NATS_SERVER_ENV`] naming the runtime folder's pinned
/// `nats-server` ([`test_nats_server`]), [`OVERLAY_TEST_CHROME_ENV`] naming its pinned `chrome-headless-shell`
/// ([`runtime::chrome_headless_shell`]), and target-scoped Cargo build parity flags ([`CARGO_INCREMENTAL_ENV`] and
/// [`cargo_linux_gnu_rustflags_env`]) matching the `app-dev` `mold` toolchain for `arch` so raw `cargo`,
/// `dev/cargo.sh`, and `monorepo/task-check.sh` share one build fingerprint without affecting `musl` or production
/// builds. With `sccache` in its [`Toolset`] and an egress proxy, whose host is the bridge address, they also get
/// [`sccache_environment`].
fn runtime_env_files(
    prefix: &str,
    dirs: &str,
    vp_home: &str,
    proxy: Option<&str>,
    pkg_cache: bool,
    toolset: Toolset,
    arch: LinuxArchitecture,
) -> [(String, String); 2] {
    let mut systemd_env = environment(vp_home, proxy, pkg_cache);
    let mut shell_env = environment(vp_home, proxy, false);
    let mut sccache = String::new();
    let development = toolset != Toolset::Production;
    if development {
        let root = runtime::root_for(prefix);
        let chrome = runtime::chrome_headless_shell(&root);
        for dev_env in [
            (TEST_NATS_SERVER_ENV, test_nats_server(dirs)),
            (OVERLAY_TEST_CHROME_ENV, chrome),
            (CARGO_INCREMENTAL_ENV, "0".to_owned()),
            (
                cargo_linux_gnu_rustflags_env(arch),
                cargo_linux_gnu_rustflags(&root),
            ),
        ] {
            systemd_env.push(dev_env.clone());
            shell_env.push(dev_env);
        }
        if toolset == (Toolset::Development { sccache: true })
            && let Some(bridge) = container_proxy(proxy).and_then(egress::proxy_host)
        {
            let env = sccache_environment(&root, bridge);
            sccache = sccache_shell(prefix, &env);
            systemd_env.extend(env);
            let run = format!("/run/user/{}", crate::executor::instance::AGENT_UID);
            systemd_env.push((SCCACHE_SERVER_UDS_ENV, sccache_socket(prefix, &run)));
        }
    }
    let path = format!("{dirs}:{SYSTEM_PATH}");
    let path = path.as_str();
    let profile = if development {
        format!(
            "# Managed by Orbit.\n{}export {}\n{}{sccache}",
            shell_path_prepend(dirs),
            shell_assignments("$PATH", &shell_env),
            pkg_cache_shell_guard(pkg_cache)
        )
    } else {
        format!(
            "# Managed by Orbit.\nexport {}\n{}",
            shell_assignments(&format!("{dirs}:$PATH"), &shell_env),
            pkg_cache_shell_guard(pkg_cache)
        )
    };
    [
        (
            runtime_conf_path(prefix),
            format!(
                "# Managed by Orbit.\n[Manager]\nDefaultEnvironment={}\n",
                systemd_assignments(path, &systemd_env)
            ),
        ),
        (format!("/etc/profile.d/90-{prefix}-runtime.sh"), profile),
    ]
}

/// The container files that name the node's egress proxy (`http://<gateway>:3128`) and the container's runtime
/// selection: the runtime environment of systemd units and login shells, and apt's proxy. The image recipe writes the
/// same files for the default selection when the image is built on a node; `instance.transfer_import` writes them for the
/// destination node, whose bridge gateway may differ.
pub fn node_bound_files(
    s: &Settings,
    rt: &Runtime,
    proxy: &str,
    pkg_cache: bool,
    toolset: Toolset,
) -> Vec<(String, String)> {
    let arch = s.effective().linux_arch();
    proxy_bound_files(
        &s.prefix,
        &runtime_dirs(s, rt).join(":"),
        &vp_home(s),
        &apt_egress_conf(s),
        proxy,
        pkg_cache,
        toolset,
        arch,
    )
}

/// [`node_bound_files`] from its parts: `dirs` is the runtime folder's part of the `PATH`, `apt_conf` apt's drop-in.
#[allow(clippy::too_many_arguments)]
fn proxy_bound_files(
    prefix: &str,
    dirs: &str,
    vp_home: &str,
    apt_conf: &str,
    proxy: &str,
    pkg_cache: bool,
    toolset: Toolset,
    arch: LinuxArchitecture,
) -> Vec<(String, String)> {
    let mut files =
        runtime_env_files(prefix, dirs, vp_home, Some(proxy), pkg_cache, toolset, arch).to_vec();
    if let Some(proxy) = container_proxy(Some(proxy)) {
        files.push((
            apt_conf.to_owned(),
            format!(
                "// Managed by Orbit.\nAcquire::http::Proxy \"{proxy}\";\nAcquire::https::Proxy \"{proxy}\";\n"
            ),
        ));
    }
    files
}

/// Where an Instance image keeps the Fleet Root CA certificate, which `update-ca-certificates` adds to the system
/// trust store, so every container trusts the fleet's private sites (its Routes, Reverb's listener) out of the box.
pub fn fleet_root_file(prefix: &str) -> String {
    format!("/usr/local/share/ca-certificates/{prefix}-fleet-root.crt")
}

/// The packages every Instance image installs.
const IMAGE_PACKAGES: [&str; 8] = [
    "ca-certificates",
    "acl",
    "curl",
    "git",
    "sudo",
    "gcc",
    "libc6-dev",
    "binutils",
];

/// The development tools include `gh` so checkout can skip apt on a new Instance. `pkgconf`
/// provides `pkg-config`; `fd-find` names its command `fdfind`, which [`FD_LINK`] also makes `fd`. `python3` runs the
/// task instance's `orbit-receipt`, which needs only Python 3.9's standard library: the image names it rather than
/// relying on the stock Ubuntu image to carry it. `musl-tools` provides `musl-gcc`, which Conn Server's x86_64 musl
/// production build links with in a task check (`monorepo/check.py`), as CI's does. The rest are what the runtime
/// folder's pinned `chrome-headless-shell` (`CONN_OVERLAY_TEST_CHROME`) needs for the annotation overlay browser tests:
/// the libraries it links that a stock image lacks, and `fonts-liberation`, without which it has no font and aborts as
/// soon as a page lays out a form field.
const DEV_PACKAGES: [&str; 22] = [
    "gh",
    "jq",
    "ripgrep",
    "fd-find",
    "make",
    "pkgconf",
    "file",
    "python3",
    "musl-tools",
    "libnss3",
    "libnspr4",
    "libatk1.0-0t64",
    "libatk-bridge2.0-0t64",
    "libatspi2.0-0t64",
    "libxcomposite1",
    "libxdamage1",
    "libxfixes3",
    "libxrandr2",
    "libgbm1",
    "libxkbcommon0",
    "libasound2t64",
    "fonts-liberation",
];

/// `fd` for `fd-find`'s `fdfind`, as upstream names it.
const FD_LINK: (&str, &str) = ("/usr/local/bin/fd", "/usr/bin/fdfind");

/// The units of Ubuntu's automatic package upgrades, masked in a development Instance image: its container is
/// disposable and rebuilt from a new image, and an upgrade running in it holds apt's lock while setup steps install.
const UNATTENDED_UNITS: [&str; 3] = [
    "apt-daily.timer",
    "apt-daily-upgrade.timer",
    "unattended-upgrades.service",
];

/// The `/etc/fstab` line that hides other users' processes in `/proc`.
const PROC_HIDEPID: &str = "proc /proc proc defaults,hidepid=invisible 0 0";

/// The default ACL that keeps a shared folder writable by `agent` and `www-data` and closed to others.
const SHARED_ACL: [&str; 4] = [
    "-m",
    "g:www-data:rwX",
    "-m",
    "d:u::rwX,d:g::rwX,d:g:www-data:rwX,d:o::---",
];

fn owner(uid: u32, gid: u32, mode: u32) -> orbit_incus::FileOwner {
    orbit_incus::FileOwner { uid, gid, mode }
}

fn file(path: impl Into<String>, mode: u32, content: impl Into<Vec<u8>>) -> GuestStep {
    GuestStep::File {
        path: path.into(),
        owner: owner(0, 0, mode),
        content: content.into(),
    }
}

/// A folder `agent` owns with the group `www-data`, setgid, closed to others.
fn shared_dir(path: &str) -> GuestStep {
    use crate::executor::instance::{AGENT_UID, APP_GID};
    GuestStep::Dir {
        path: path.to_owned(),
        owner: owner(AGENT_UID, APP_GID, 0o2770),
    }
}

/// [`SHARED_ACL`] on `path`.
fn shared_acl(path: &str) -> GuestStep {
    let mut argv = vec!["setfacl"];
    argv.extend(SHARED_ACL);
    argv.push(path);
    GuestStep::run(&argv)
}

/// The parts of one Instance image's guest recipe that differ by node and image. `dirs` is the runtime folder's part of
/// the default `PATH` ([`runtime_dirs`]); `proxy` the container egress proxy (`http://<gateway>:3128`).
#[derive(Debug, Clone, Copy)]
struct RecipeInputs<'a> {
    prefix: &'a str,
    shared_vp_home: &'a str,
    dirs: &'a str,
    vp_home: &'a str,
    apt_egress_conf: &'a str,
    proxy: &'a str,
    fleet_root: Option<&'a str>,
    pkg_cache: bool,
    /// A development image: adds [`DEV_PACKAGES`] and masks [`UNATTENDED_UNITS`].
    development: bool,
    arch: LinuxArchitecture,
}

/// The Instance image's guest recipe, as root in the build container in order: packages, the Fleet Root CA in the system
/// trust store, the accounts, the workspace, the writable Vite+ home, apt's egress proxy and the container environment.
/// `www-data` (33) runs FrankenPHP and the Processes; `agent` (2750) owns the workspace and runs the setup steps, with
/// passwordless sudo. The build has read the package index through the proxy first.
fn image_recipe(inputs: &RecipeInputs<'_>) -> Vec<GuestStep> {
    use crate::executor::instance::AGENT_UID;
    let RecipeInputs {
        prefix,
        shared_vp_home,
        dirs,
        vp_home,
        apt_egress_conf,
        proxy,
        fleet_root,
        pkg_cache,
        development,
        arch,
    } = *inputs;
    let root_dir = |path: &str| GuestStep::Dir {
        path: path.to_owned(),
        owner: owner(0, 0, 0o755),
    };
    let apt = |args: &[&str]| {
        let mut argv = vec!["env", "DEBIAN_FRONTEND=noninteractive", "apt-get"];
        argv.extend_from_slice(args);
        GuestStep::run(&argv)
    };
    let mut install = vec!["install", "--yes", "-q", "--no-install-recommends"];
    install.extend(IMAGE_PACKAGES);
    if development {
        install.extend(DEV_PACKAGES);
    }
    let mut steps = vec![apt(&install)];
    if development {
        steps.push(GuestStep::run(&["/usr/bin/gh", "--version"]));
        steps.push(GuestStep::Link {
            path: FD_LINK.0.into(),
            target: FD_LINK.1.into(),
        });
        for unit in UNATTENDED_UNITS {
            steps.push(GuestStep::Link {
                path: format!("/etc/systemd/system/{unit}"),
                target: "/dev/null".into(),
            });
        }
    }
    if let Some(pem) = fleet_root {
        steps.extend([
            root_dir("/usr/local/share/ca-certificates"),
            file(fleet_root_file(prefix), 0o644, pem),
            GuestStep::run(&["update-ca-certificates"]),
        ]);
    }
    let agent = AGENT_UID.to_string();
    steps.extend([
        file("/etc/cloud/cloud-init.disabled", 0o644, ""),
        // `userdel` and `groupdel` exit 6 for a name that does not exist.
        GuestStep::run_ok(&["userdel", "--remove", "ubuntu"], &[0, 6]),
        GuestStep::run_ok(&["groupdel", "lxd"], &[0, 6]),
        GuestStep::run(&["groupadd", "--gid", &agent, "agent"]),
        GuestStep::run(&[
            "useradd",
            "--uid",
            &agent,
            "--gid",
            "agent",
            "--create-home",
            "--shell",
            "/bin/bash",
            "agent",
        ]),
        GuestStep::run(&["usermod", "--append", "--groups", "www-data", "agent"]),
        GuestStep::Dir {
            path: "/var/www".into(),
            owner: owner(33, 33, 0o750),
        },
        GuestStep::run(&["passwd", "--lock", "agent"]),
        GuestStep::Dir {
            path: "/home/agent".into(),
            owner: owner(AGENT_UID, AGENT_UID, 0o700),
        },
        GuestStep::run(&[
            "find",
            "/etc/sudoers.d",
            "-mindepth",
            "1",
            "!",
            "-name",
            "README",
            "-delete",
        ]),
        file(
            format!("/etc/sudoers.d/{prefix}-agent"),
            0o440,
            "agent ALL=(ALL) NOPASSWD:ALL\n",
        ),
        root_dir(&format!("/etc/{prefix}")),
        root_dir(&format!("/var/lib/{prefix}")),
        shared_dir(WORKSPACE),
        shared_acl(WORKSPACE),
        shared_dir(vp_home),
        shared_acl(vp_home),
    ]);
    // Made after the ACL so they inherit its defaults.
    let node_dir = format!("{vp_home}/js_runtime/node");
    for dir in [
        format!("{vp_home}/cache"),
        format!("{vp_home}/js_runtime"),
        node_dir.clone(),
    ] {
        steps.push(shared_dir(&dir));
    }
    steps.push(GuestStep::Link {
        path: format!("{node_dir}/{}", pins::NODE_VERSION),
        target: format!("{shared_vp_home}/js_runtime/node/{}", pins::NODE_VERSION),
    });
    for part in ["bin", "current", pins::VITE_PLUS_VERSION, "config.json"] {
        steps.push(GuestStep::Link {
            path: format!("{vp_home}/{part}"),
            target: format!("{shared_vp_home}/{part}"),
        });
    }
    for (path, mode, content) in container_no_dns_files(prefix) {
        steps.push(file(path, mode, content));
    }
    steps.extend([
        GuestStep::Line {
            path: "/etc/fstab".into(),
            line: PROC_HIDEPID.into(),
        },
        file(
            format!("/etc/sysctl.d/90-{prefix}-no-userns.conf"),
            0o644,
            "# Managed by Orbit.\nuser.max_user_namespaces = 0\n",
        ),
    ]);
    for (path, content) in proxy_bound_files(
        prefix,
        dirs,
        vp_home,
        apt_egress_conf,
        proxy,
        pkg_cache,
        if development {
            // The node installs the runtime folder before it builds an image.
            Toolset::Development { sccache: true }
        } else {
            Toolset::Production
        },
        arch,
    ) {
        steps.push(file(path, 0o644, content));
    }
    if development {
        // Interactive non-login bash shells (e.g. PTYs or `bash -ic`) read `/etc/bash.bashrc`, not `/etc/profile.d/`.
        // `90-<prefix>-runtime.sh` deduplicates PATH via `shell_path_prepend`, so sourcing it here stays idempotent
        // when `/etc/profile` also sources `/etc/bash.bashrc` and `/etc/profile.d/*.sh`.
        steps.push(GuestStep::Line {
            path: "/etc/bash.bashrc".into(),
            line: format!(
                "if [ -r /etc/profile.d/90-{prefix}-runtime.sh ]; then . /etc/profile.d/90-{prefix}-runtime.sh; fi"
            ),
        });
    }
    steps.extend([
        GuestStep::MaskWaitOnline,
        apt(&["clean"]),
        GuestStep::run(&["find", "/var/lib/apt/lists", "-mindepth", "1", "-delete"]),
        // D-Bus links its copy to /etc/machine-id; a copy that is a file of its own would keep the build's id. The
        // booted container cannot write /etc/machine-id itself: the build empties it after the container stops.
        GuestStep::RemoveFile {
            path: "/var/lib/dbus/machine-id".into(),
        },
        GuestStep::RemoveFile {
            path: "/etc/ld.so.cache".into(),
        },
    ]);
    steps
}

/// The recipe as text, one step per line and file contents in full, for assertions about what it writes.
#[cfg(test)]
pub(super) fn recipe_text(recipe: &[GuestStep]) -> String {
    recipe
        .iter()
        .map(|step| match step {
            GuestStep::Run { argv, .. } => format!("run {}\n", argv.join(" ")),
            GuestStep::Dir { path, owner } => {
                format!("dir {path} {}:{} {:o}\n", owner.uid, owner.gid, owner.mode)
            }
            GuestStep::File {
                path,
                owner,
                content,
            } => format!(
                "file {path} {}:{} {:o}\n{}\n",
                owner.uid,
                owner.gid,
                owner.mode,
                String::from_utf8_lossy(content)
            ),
            GuestStep::Line { path, line } => format!("line {path} {line}\n"),
            GuestStep::Link { path, target } => format!("link {path} -> {target}\n"),
            GuestStep::MaskWaitOnline => "mask wait-online\n".to_owned(),
            GuestStep::RemoveFile { path } => format!("remove {path}\n"),
        })
        .collect()
}

/// The files `recipe` writes, by path: their owner and content.
#[cfg(test)]
fn recipe_files(recipe: &[GuestStep]) -> BTreeMap<String, (orbit_incus::FileOwner, String)> {
    recipe
        .iter()
        .filter_map(|step| match step {
            GuestStep::File {
                path,
                owner,
                content,
            } => Some((
                path.clone(),
                (*owner, String::from_utf8_lossy(content).into_owned()),
            )),
            _ => None,
        })
        .collect()
}

#[cfg(test)]
pub(super) fn recipe(s: &Settings, flavor: Flavor) -> Vec<GuestStep> {
    ImageBuild::from_settings(s, flavor).recipe(
        s.instance_proxy.as_deref().unwrap_or(""),
        flavor == Flavor::Development,
    )
}

/// The two container no-DNS files written into the Instance image and converged onto existing
/// containers (Orbit's `InstanceImage::egress`): netplan ignores DHCP DNS/domains on `eth0` and
/// `systemd-resolved` clears global and fallback resolvers so direct lookups fail at once instead
/// of waiting for a server the bridge does not answer for. Each comes with its permission bits; netplan
/// refuses a configuration others can read.
pub fn container_no_dns_files(prefix: &str) -> [(String, u32, &'static str); 2] {
    [
        (
            format!("/etc/netplan/90-{prefix}-no-dns.yaml"),
            0o600,
            "# Managed by Orbit.\nnetwork:\n  version: 2\n  ethernets:\n    eth0:\n      dhcp4: true\n      dhcp4-overrides:\n        use-dns: false\n        use-domains: false\n",
        ),
        (
            format!("/etc/systemd/resolved.conf.d/90-{prefix}-no-dns.conf"),
            0o644,
            "# Managed by Orbit.\n[Resolve]\nDNS=\nFallbackDNS=\n",
        ),
    ]
}

/// What [`Step::InstanceImage`] needs to build the node's Instance image once the bridge (and
/// therefore the node's egress proxy address `http://<gateway>:3128`) exists. Carries the identity of its recipe for a
/// representative proxy so `check::plan_digest` changes whenever the image definition changes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ImageBuild {
    pub project: String,
    pub pool: String,
    pub bridge: String,
    pub image: String,
    pub stock: String,
    pub prefix: String,
    pub flavor: Flavor,
    pub arch: LinuxArchitecture,
    /// The proxy the build container fetches through.
    pub egress: egress::Config,
    /// The runtime folder's live Vite+ home, which the image's writable home links into.
    pub shared_vp_home: String,
    /// The runtime folder's part of the image's default `PATH` ([`Runtime::Legacy`]).
    pub runtime_dirs: String,
    pub vp_home: String,
    pub apt_egress_conf: String,
    /// The Fleet Root CA certificate (PEM) the image trusts, from the node's PKI. It is a file of the recipe, so a new
    /// root names a new image.
    pub fleet_root: Option<String>,
    /// [`instance_image::recipe_identity`] of the recipe with [`PLAN_PROXY`] and the shared package cache.
    pub recipe_digest: String,
}

/// The proxy the plan's recipe identity is taken with; the build takes it with the bridge's own.
const PLAN_PROXY: &str = "http://192.0.2.1:3128";

impl ImageBuild {
    pub fn from_settings(s: &Settings, flavor: Flavor) -> Self {
        let effective = s.effective();
        let mut build = Self {
            project: project(s, flavor),
            pool: pool(s, flavor),
            bridge: bridge(s),
            image: image(s),
            stock: STOCK_IMAGE.to_owned(),
            prefix: s.prefix.clone(),
            flavor,
            arch: effective.linux_arch(),
            egress: egress::Config::from_settings(s),
            shared_vp_home: format!("{}/current/vite-plus-home", runtime::root(s)),
            runtime_dirs: runtime_dirs(s, &Runtime::Legacy).join(":"),
            vp_home: vp_home(s),
            apt_egress_conf: apt_egress_conf(s),
            fleet_root: effective.pki.map(|p| p.root),
            recipe_digest: String::new(),
        };
        build.recipe_digest =
            instance_image::recipe_identity(&build.stock, &build.recipe(PLAN_PROXY, true));
        build
    }

    /// The image's guest recipe with `proxy` (`http://<gateway>:3128`). Package cache environment variables are
    /// written only for development images when the node supports idmapped mounts (`pkg_cache == true`).
    pub(super) fn recipe(&self, proxy: &str, pkg_cache: bool) -> Vec<GuestStep> {
        image_recipe(&RecipeInputs {
            prefix: &self.prefix,
            shared_vp_home: &self.shared_vp_home,
            dirs: &self.runtime_dirs,
            vp_home: &self.vp_home,
            apt_egress_conf: &self.apt_egress_conf,
            proxy,
            fleet_root: self.fleet_root.as_deref(),
            pkg_cache: self.flavor == Flavor::Development && pkg_cache,
            development: self.flavor == Flavor::Development,
            arch: self.arch,
        })
    }
}

/// Builds the Instance image using the bridge's egress proxy (`http://<gateway>:3128`)
/// ([`instance_image::converge`]), then best-effort prunes superseded `<stable>-<12hex>` images in
/// the same project not aliased as `stable`, and the stock image Incus cached for the build, that no
/// container's `volatile.base_image` references.
pub fn build_image(build: &ImageBuild) -> Result<bool, String> {
    let gateway = crate::executor::instance::incus::bridge_address(&build.bridge)?
        .ok_or_else(|| format!("bridge {} has no IPv4 address", build.bridge))?;
    let proxy = egress::origin(&gateway);
    let local = Local::default();
    let dev_pkg_cache = build.flavor == Flavor::Development
        && dev_pkg_cache_supported(&local, in_container(), &build.pool)?;
    let recipe = build.recipe(&proxy, dev_pkg_cache);
    let pace = Pace::node();
    converge_image(&local, build, &recipe, &pace, |builder, alias| {
        egress::owners::admit(&build.egress, &build.project, builder, alias, pace.deadline)
    })
}

/// Builds or keeps the image of `build` with `recipe` and points its stable alias at it; prunes only once the stable
/// alias reads back at the current image.
fn converge_image<A>(
    local: &Local,
    build: &ImageBuild,
    recipe: &[GuestStep],
    pace: &Pace,
    admit: impl FnOnce(&str, &str) -> Result<A, String>,
) -> Result<bool, String> {
    let changed = instance_image::converge(local, &image_definition(build, recipe), pace, admit)?;
    let stock = RemoteImage::parse(&build.stock).ok();
    let pruned = prune_old_images(local, &build.project, &build.image, stock.as_ref());
    Ok(changed || !pruned.is_empty())
}

/// What names and makes the image of `build` with `recipe`.
fn image_definition<'a>(build: &'a ImageBuild, recipe: &'a [GuestStep]) -> Definition<'a> {
    Definition {
        project: &build.project,
        stable: &build.image,
        stock: &build.stock,
        recipe,
    }
}

/// The Incus packages of any version in the cache folder `dir`, which other packages share.
fn cached_debs(dir: &Path) -> Vec<PathBuf> {
    let entries = match std::fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Vec::new(),
        Err(error) => {
            tracing::warn!(dir = %dir.display(), error = %error, "failed reading deb cache directory for pruning");
            return Vec::new();
        }
    };
    let mut debs = Vec::new();
    for entry in entries {
        let entry = match entry {
            Ok(e) => e,
            Err(error) => {
                tracing::warn!(dir = %dir.display(), error = %error, "failed reading deb cache directory entry");
                continue;
            }
        };
        let name = entry.file_name().to_string_lossy().into_owned();
        let incus = name
            .strip_suffix(".deb")
            .and_then(|n| n.split_once('_'))
            .is_some_and(|(package, _)| matches!(package, "incus" | "incus-base" | "incus-client"));
        if incus && entry.file_type().is_ok_and(|kind| !kind.is_dir()) {
            debs.push(entry.path());
        }
    }
    debs
}

/// Best-effort deletion of the cached packages `debs`, once Incus is installed and ready.
fn prune_debs(debs: &[PathBuf]) -> bool {
    let mut changed = false;
    for path in debs {
        match std::fs::remove_file(path) {
            Ok(()) => {
                tracing::info!(path = %path.display(), "pruned cached incus deb");
                changed = true;
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => {
                tracing::warn!(path = %path.display(), error = %error, "failed to prune cached incus deb");
            }
        }
    }
    changed
}

/// Whether `value` is an image fingerprint as Incus writes it.
fn is_fingerprint(value: &str) -> bool {
    !value.is_empty() && value.bytes().all(|b| b.is_ascii_hexdigit())
}

/// The fingerprint of every image the listed `instances` were made from. `None` when one of them cannot be inspected:
/// Incus lists an instance it failed to read without its configuration, and any image may be that one's. A readable
/// configuration is never empty, since Incus keeps `volatile.*` keys of its own in it.
fn images_in_use(instances: &[Value]) -> Option<BTreeSet<String>> {
    let mut in_use = BTreeSet::new();
    for instance in instances {
        let mut readable = false;
        for field in ["config", "expanded_config"] {
            let config = match instance.get(field) {
                None | Some(Value::Null) => continue,
                Some(config) => config.as_object()?,
            };
            readable |= !config.is_empty();
            if let Some(image) = config.get("volatile.base_image") {
                in_use.insert(image.as_str().filter(|f| is_fingerprint(f))?.to_owned());
            }
        }
        if !readable {
            return None;
        }
    }
    Some(in_use)
}

/// Best-effort pruning of older `<stable_alias>-*` images in `project` not aliased as `stable_alias`, and of the
/// downloads of `stock` Incus cached for a build ([`RemoteImage::is_cached_as`]), which the next build downloads again.
/// An image any container's `volatile.base_image` names stays, and every image stays while a container cannot be
/// inspected ([`images_in_use`]). Returns the fingerprints deleted.
fn prune_old_images(
    local: &Local,
    project: &str,
    stable_alias: &str,
    stock: Option<&RemoteImage>,
) -> Vec<String> {
    let deadline = Instant::now() + Duration::from_secs(60);
    let images_path = format!("/1.0/images?project={project}&recursion=1");
    let images = match local.query::<Value>(&images_path, deadline) {
        Ok(value) => value,
        Err(error) => {
            tracing::warn!(
                %project,
                code = error.code,
                detail = %error.detail,
                "cannot list incus images for pruning"
            );
            return Vec::new();
        }
    };
    let Some(images) = images.as_array() else {
        return Vec::new();
    };
    let instances_path = format!("/1.0/instances?project={project}&recursion=1");
    let instances = match local.query::<Value>(&instances_path, deadline) {
        Ok(value) => value,
        Err(error) => {
            tracing::warn!(
                %project,
                code = error.code,
                detail = %error.detail,
                "cannot list incus instances before pruning images"
            );
            return Vec::new();
        }
    };
    let Some(instances) = instances.as_array() else {
        tracing::warn!(
            %project,
            "unexpected non-array incus instances response before pruning images"
        );
        return Vec::new();
    };
    let Some(in_use) = images_in_use(instances) else {
        tracing::warn!(
            %project,
            "an incus instance has no readable configuration; pruning no images"
        );
        return Vec::new();
    };
    let versioned_prefix = format!("{stable_alias}-");
    let is_versioned = |name: &str| {
        name.strip_prefix(&versioned_prefix)
            .is_some_and(super::is_lower_hex_12)
    };
    let mut pruned = Vec::new();
    for image in images {
        let Some(fingerprint) = image
            .get("fingerprint")
            .and_then(Value::as_str)
            .filter(|f| is_fingerprint(f))
        else {
            continue;
        };
        let aliases: Vec<&str> = image
            .get("aliases")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(|alias| alias.get("name").and_then(Value::as_str))
            .collect();
        let superseded = !aliases.is_empty() && aliases.iter().all(|name| is_versioned(name));
        let cached_stock = stock.is_some_and(|stock| stock.is_cached_as(image));
        if !(superseded || cached_stock) || in_use.contains(fingerprint) {
            continue;
        }
        let target = format!("/1.0/images/{fingerprint}?project={project}");
        match local.change::<Value>("DELETE", &target, None, None, deadline) {
            Ok(()) => {
                tracing::info!(%project, %fingerprint, "pruned unused instance image");
                pruned.push(fingerprint.to_owned());
            }
            Err(error) => {
                tracing::warn!(
                    %project,
                    %fingerprint,
                    code = error.code,
                    detail = %error.detail,
                    "failed to prune unused instance image"
                );
            }
        }
    }
    pruned
}

pub fn install(s: &Settings, flavor: Flavor) -> Vec<Step> {
    let mut steps = vec![
        Step::Packages(vec!["ca-certificates".into(), "curl".into()]),
        Step::Remove {
            path: legacy_incus_apt_pin(s),
        },
        Step::IncusInstall {
            packages: Box::new(IncusDebs::of(s)),
            nested_conf: nested_conf(s),
        },
        // The Incus btrfs driver needs the btrfs tools; a ZFS node has its own. Git keeps each Instance's mirror on the node.
        // Incus runs `zstd` to pack and unpack an Instance transfer's export.
        Step::Packages(vec!["btrfs-progs".into(), "git".into(), "zstd".into()]),
    ];
    steps.extend(egress::prerequisites(s));
    steps.push(Step::InstanceHost(Box::new(Host {
        project: project(s, flavor),
        bridge: bridge(s),
        wireguard: s.wireguard_interface().to_owned(),
        pool: pool(s, flavor),
        pool_owner: pool_owner(s),
        pkg_cache_volume: pkg_cache_volume(s),
        nested_source: nested_pool_source(s, flavor),
        zfs_parent_dataset: s.zfs_parent_dataset.clone(),
        zfs_arc_max: s.zfs_arc_max,
        zfs_arc_conf: zfs_arc_conf(s),
        release_pool_size: (flavor == Flavor::Production)
            .then_some(s.release_pool_size)
            .flatten(),
        runtime: runtime::root(s),
        path: path(s),
        vp_home: vp_home(s),
        egress: egress::Config::from_settings(s),
        guard_acl: access::guard_acl(&s.prefix, flavor),
        allowed_bridge_ports: access::bridge_ports(flavor),
        mail: access::mail_files(s, flavor),
        isolated: flavor == Flavor::Development,
        nested_project: (flavor == Flavor::Development && hosts_nested(s))
            .then(|| nested_project(s)),
        address_problems: s.address_problems(),
        zram_helper: super::zram_unit::Helper::new(&s.agent_folder()),
        arch: s.effective().linux_arch(),
    })));
    steps.push(Step::InstanceImage(Box::new(ImageBuild::from_settings(
        s, flavor,
    ))));
    steps
}

/// Removes the flavor's project once it holds no container, the bridge once no project uses it, and the pool and its
/// folder when the role made them ([`pool_owner`]) and nothing uses the pool. An operator's pool and Incus stay.
/// Whether this node runs inside a container (a nested node). Cached once per agent process.
pub(crate) fn in_container() -> bool {
    static NESTED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *NESTED.get_or_init(|| {
        host_command("systemd-detect-virt", &["--container", "--quiet"])
            .is_ok_and(|out| out.success())
    })
}

/// Whether Incus server metadata (`GET /1.0`) and the storage pool driver support idmapped mounts
/// (`security.shifted = "true"`) for sharing a custom volume across isolated development
/// containers.
///
/// Nested nodes (`nested == true`) always return `false`. Real hosts require:
/// - `api_extensions` to include `"storage_shifted"` when `api_extensions` is reported,
/// - kernel idmapped-mount support: `environment.kernel_features.idmapped_mounts == "true"` when
///   Incus populates that key (Incus 6.x), or Linux `>= 5.12` from `environment.kernel_version`
///   when `kernel_features.idmapped_mounts` is omitted (Incus 7.x),
/// - and a supported pool driver (`btrfs`, or `zfs` with OpenZFS >= 2.2 when version info is
///   reported).
pub(crate) fn supports_idmapped_mounts(
    nested: bool,
    server_info: Option<&Value>,
    pool_driver: Option<&str>,
) -> bool {
    if nested {
        return false;
    }
    let Some(server) = server_info else {
        return false;
    };
    if let Some(extensions) = server.get("api_extensions").and_then(Value::as_array)
        && !extensions
            .iter()
            .any(|ext| ext.as_str() == Some("storage_shifted"))
    {
        return false;
    }
    let kernel_ok = match server
        .pointer("/environment/kernel_features/idmapped_mounts")
        .and_then(Value::as_str)
    {
        Some(value) => value == "true",
        None => server
            .pointer("/environment/kernel_version")
            .and_then(Value::as_str)
            .and_then(parse_major_minor)
            .is_some_and(|version| version >= (5, 12)),
    };
    if !kernel_ok {
        return false;
    }
    match pool_driver {
        Some("btrfs") => true,
        Some("zfs") => zfs_supports_idmapped(server),
        _ => false,
    }
}

fn zfs_supports_idmapped(server: &Value) -> bool {
    let Some(drivers) = server
        .pointer("/environment/storage_supported_drivers")
        .and_then(Value::as_array)
    else {
        return true;
    };
    let Some(zfs) = drivers.iter().find(|entry| {
        entry
            .get("Name")
            .or_else(|| entry.get("name"))
            .and_then(Value::as_str)
            == Some("zfs")
    }) else {
        return false;
    };
    let Some(version) = zfs
        .get("Version")
        .or_else(|| zfs.get("version"))
        .and_then(Value::as_str)
    else {
        return false;
    };
    parse_major_minor(version).is_some_and(|(major, minor)| (major, minor) >= (2, 2))
}

fn parse_major_minor(version: &str) -> Option<(u32, u32)> {
    let core = version.split(['-', ' ', '+']).next()?;
    let mut parts = core.split('.');
    let major: u32 = parts.next()?.parse().ok()?;
    let minor: u32 = parts.next()?.parse().ok()?;
    Some((major, minor))
}

/// Queries Incus `GET /1.0` to determine whether isolated development containers on a pool with
/// `pool_driver` can safely mount a `security.shifted = "true"` package cache volume.
///
/// Fails closed with `Err` if Incus `GET /1.0` cannot be read, so transient socket/timeout errors
/// never masquerade as "unsupported" and tear down the shared cache on running dev containers.
pub(crate) fn dev_pkg_cache_supported_for_driver(
    local: &Local,
    nested: bool,
    pool_driver: Option<&str>,
) -> Result<bool, String> {
    if nested {
        return Ok(false);
    }
    let deadline = Instant::now() + Duration::from_secs(5);
    let server = local
        .query::<Value>("/1.0", deadline)
        .map_err(|error| format!("read Incus server capabilities: {error}"))?;
    Ok(supports_idmapped_mounts(nested, Some(&server), pool_driver))
}

/// Queries Incus `GET /1.0` and `/1.0/storage-pools/<pool>` to determine whether isolated
/// development containers on `pool` can safely mount a `security.shifted = "true"` package cache
/// volume.
///
/// Fails closed with `Err` if Incus `GET /1.0` or storage-pool inspection fails.
pub(crate) fn dev_pkg_cache_supported(
    local: &Local,
    nested: bool,
    pool: &str,
) -> Result<bool, String> {
    if nested {
        return Ok(false);
    }
    let deadline = Instant::now() + Duration::from_secs(5);
    let server = local
        .query::<Value>("/1.0", deadline)
        .map_err(|error| format!("read Incus server capabilities: {error}"))?;
    let driver = local
        .query_optional::<Value>(&format!("/1.0/storage-pools/{pool}"), deadline)
        .map_err(|error| format!("read Incus storage pool {pool}: {error}"))?
        .and_then(|doc| doc.get("driver").and_then(Value::as_str).map(str::to_owned));
    Ok(supports_idmapped_mounts(
        nested,
        Some(&server),
        driver.as_deref(),
    ))
}

/// The drop-in [`nested_conf`] holds on a nested node: Incus without AppArmor, which cannot load a profile there.
pub const NESTED_CONF: &str = "[Service]\nEnvironment=INCUS_SECURITY_APPARMOR=false\n";

/// Compare upstream versions only. Zabbly omits a zero patch and appends the Ubuntu build.
fn incus_version(version: &str) -> Option<(u64, u64, u64)> {
    let upstream = version.split(['-', '+', '~']).next()?;
    let upstream = match upstream.split_once(':') {
        Some((epoch, rest)) => {
            epoch.parse::<u64>().ok()?;
            rest
        }
        None => upstream,
    };
    let mut parts = upstream.split('.');
    let major = parts.next()?.parse().ok()?;
    let minor = parts.next()?.parse().ok()?;
    let patch = parts.next().unwrap_or("0").parse().ok()?;
    parts.next().is_none().then_some((major, minor, patch))
}

#[derive(Debug, PartialEq, Eq)]
enum IncusPackages {
    BaseAndClient,
    WithVm,
}

/// Incus database changes are one-way. An unknown installed version must never trigger apt.
fn incus_plan(installed: &BTreeMap<String, String>, pin: &str) -> Option<IncusPackages> {
    let Some(base) = installed.get("incus-base") else {
        return Some(IncusPackages::BaseAndClient);
    };
    if incus_version(base)? >= incus_version(pin)? {
        return None;
    }
    Some(if installed.contains_key("incus") {
        IncusPackages::WithVm
    } else {
        IncusPackages::BaseAndClient
    })
}

/// The VM metapackage requires the exact base build, which requires the exact client build.
/// Pass all selected files to apt together, even when dpkg marks them held.
fn incus_apt<'a>(vm: Option<&'a str>, base: &'a str, client: &'a str) -> Vec<&'a str> {
    let mut argv = vec![
        "apt-get",
        "-o",
        "DPkg::Lock::Timeout=300",
        "-o",
        "Dpkg::Options::=--force-confdef",
        "-o",
        "Dpkg::Options::=--force-confold",
        "install",
        "--yes",
        "-q",
        "--no-install-recommends",
        "--no-remove",
        "--allow-change-held-packages",
        "--",
    ];
    argv.extend(vm);
    argv.extend([base, client]);
    argv
}

/// Install or upgrade Incus and wait for its database to be ready before configuring the host.
/// A nested node gets [`NESTED_CONF`] before first start. Restart a running daemon for a new drop-in.
///
/// # Errors
///
/// A write, verified download, package operation, restart or readiness check fails.
pub fn incus_install(debs: &IncusDebs, nested_conf: &str) -> Result<bool, String> {
    let mut dropin = false;
    if in_container() && std::fs::read_to_string(nested_conf).ok().as_deref() != Some(NESTED_CONF) {
        if let Some(folder) = Path::new(nested_conf).parent() {
            std::fs::create_dir_all(folder)
                .map_err(|e| format!("create {}: {e}", folder.display()))?;
        }
        runner::write_file(
            &super::Owned::root(nested_conf, 0o644),
            NESTED_CONF.as_bytes(),
            None,
        )?;
        runner::manager()?;
        dropin = true;
    }
    let plan = incus_plan(&crate::observer::packages::installed(), pins::INCUS_VERSION);
    incus_apply(plan, dropin, debs, |argv, env| {
        runner::command_env(argv, env).map(drop)
    })
}

/// Carries `plan` out through `run`: downloads its packages, installs them in one apt transaction and waits for Incus.
/// Then no cached Incus package stays. A failure keeps the verified ones, so the next run installs them without a
/// download, or, when they are installed by then, waits for Incus again before it deletes them.
fn incus_apply(
    plan: Option<IncusPackages>,
    dropin: bool,
    debs: &IncusDebs,
    mut run: impl FnMut(&[&str], &[(&str, &str)]) -> Result<(), String>,
) -> Result<bool, String> {
    let installs = plan.is_some();
    if let Some(plan) = plan {
        let vm = (plan == IncusPackages::WithVm).then_some(&debs.vm);
        for deb in vm.into_iter().chain([&debs.base, &debs.client]) {
            deb.obtain()?;
        }
        let env = [
            ("DEBIAN_FRONTEND", "noninteractive"),
            ("NEEDRESTART_MODE", "l"),
        ];
        run(
            &["apt-get", "-o", "DPkg::Lock::Timeout=300", "update", "-q"],
            &env,
        )?;
        let vm = vm.map(|deb| deb.dest.as_str());
        run(&incus_apt(vm, &debs.base.dest, &debs.client.dest), &env)?;
    } else if dropin {
        // An Incus that started before the drop-in takes it now.
        run(&["systemctl", "try-restart", "incus.service"], &[])?;
    }
    let cached = Path::new(&debs.base.dest)
        .parent()
        .map(cached_debs)
        .unwrap_or_default();
    if installs || dropin || !cached.is_empty() {
        run(&["incus", "admin", "waitready", "--timeout", "60"], &[])?;
    }
    let pruned = prune_debs(&cached);
    Ok(installs || dropin || pruned)
}

/// What a container host's removal acts on: its project, bridge, the pool and the role's owner key on it, the shared
/// package cache volume, the folder a nested node's pool lives in, and the guard ACL.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Removal {
    pub project: String,
    pub bridge: String,
    /// The node's WireGuard interface, which an external UFW forwards the bridge to.
    pub wireguard: String,
    pub pool: String,
    pub owner: String,
    pub pkg_cache_volume: String,
    pub folder: String,
    pub guard_acl: String,
}

fn removal(s: &Settings, flavor: Flavor) -> Removal {
    Removal {
        project: project(s, flavor),
        bridge: bridge(s),
        wireguard: s.wireguard_interface().to_owned(),
        pool: pool(s, flavor),
        owner: pool_owner(s),
        pkg_cache_volume: pkg_cache_volume(s),
        folder: nested_pool_source(s, flavor),
        guard_acl: access::guard_acl(&s.prefix, flavor),
    }
}

/// The step that refuses the container host's removal (`instance.host_busy`) while an Instance container or anything
/// outside the project still uses it ([`host_free`]). It changes nothing; [`super::uninstall`] runs it before any part of
/// a role goes.
pub fn removal_check(s: &Settings, flavor: Flavor) -> Step {
    Step::InstanceHostFree(Box::new(removal(s, flavor)))
}

/// Removes the container host and its ZFS ARC modprobe file ([`host_remove`]). The check runs again right before
/// removal, so the host is still free when it goes.
pub fn uninstall(s: &Settings, flavor: Flavor) -> Vec<Step> {
    let mut steps = vec![
        removal_check(s, flavor),
        Step::Remove {
            path: zfs_arc_conf(s),
        },
        Step::InstanceHostRemove(Box::new(removal(s, flavor))),
    ];
    if flavor == Flavor::Development {
        steps.push(Step::Remove {
            path: crate::executor::instance::php_bridge::cache_dir(&s.prefix),
        });
    }
    steps
}

/// How long a removal's Incus calls may take together.
const REMOVAL_SECS: u64 = 300;

/// Refuses with `instance.host_busy` while the project holds an Instance container, or while anything but the project's
/// own images and profiles uses a pool that carries the role's owner key. It changes nothing.
///
/// # Errors
///
/// `instance.host_busy`, or an Incus read that fails.
pub fn host_free(local: &orbit_incus::Local, r: &Removal) -> Result<(), String> {
    let deadline = Instant::now() + Duration::from_secs(REMOVAL_SECS);
    let read = |path: &str| {
        local
            .query_optional::<Value>(path, deadline)
            .map_err(crate::executor::instance::incus::incus_error)
    };
    if read(&format!("/1.0/projects/{}", r.project))?.is_some() {
        let containers = read(&format!("/1.0/instances?project={}", r.project))?;
        if containers
            .as_ref()
            .and_then(Value::as_array)
            .is_some_and(|list| !list.is_empty())
        {
            return Err(format!(
                "instance.host_busy: Incus project {} still holds Instance containers; destroy the Instances first",
                r.project
            ));
        }
    }
    let Some(pool) = read(&format!("/1.0/storage-pools/{}", r.pool))? else {
        return Ok(());
    };
    if pool["config"][&r.owner] != "true" {
        return Ok(());
    }
    // The project's images, profiles and shared package cache volume go with the project; anything else keeps the pool.
    let pkg_cache_path = format!(
        "/1.0/storage-pools/{}/volumes/custom/{}",
        r.pool, r.pkg_cache_volume
    );
    let own = |user: &str| {
        let Some((path, query)) = user.split_once('?') else {
            return false;
        };
        query == format!("project={}", r.project)
            && (path == pkg_cache_path
                || ["/1.0/images/", "/1.0/profiles/"].iter().any(|collection| {
                    path.strip_prefix(collection)
                        .is_some_and(|name| !name.is_empty())
                }))
    };
    let other = pool["used_by"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .any(|user| !own(user));
    if other {
        return Err(format!(
            "instance.host_busy: Incus pool {} is still in use; remove what uses it first",
            r.pool
        ));
    }
    Ok(())
}

/// Removes the project (its images and default profile with it), the pool when it carries the role's owner key, the
/// pool's folder `<folder>/pool` and `<folder>` unless the node mounts it, the guard ACL and the bridge once nothing uses
/// them, and (on shared hosts with an active external UFW) the bridge's static coexistence rules. An operator's pool,
/// its folder and Incus stay. Incus itself refuses to delete a project or pool still in use. Answers whether anything
/// changed.
///
/// # Errors
///
/// An Incus call or a folder removal that fails.
pub fn host_remove(local: &orbit_incus::Local, r: &Removal) -> Result<bool, String> {
    host_remove_with(local, r, orbit_firewall::ufw_shim::remove_bridge)
}

fn host_remove_with(
    local: &orbit_incus::Local,
    r: &Removal,
    remove_ufw_bridge: impl FnOnce(&str, &str) -> Result<bool, String>,
) -> Result<bool, String> {
    let deadline = Instant::now() + Duration::from_secs(REMOVAL_SECS);
    let read = |path: &str| {
        local
            .query_optional::<Value>(path, deadline)
            .map_err(crate::executor::instance::incus::incus_error)
    };
    let change = |method: &str, path: &str, body: Option<&Value>| {
        local
            .change(method, path, body, None, deadline)
            .map_err(crate::executor::instance::incus::incus_error)
    };
    let mut changed = false;
    if read(&format!("/1.0/projects/{}", r.project))?.is_some() {
        let images = read(&format!("/1.0/images?project={}", r.project))?;
        for image in images
            .as_ref()
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
        {
            let Some(fingerprint) = image
                .as_str()
                .and_then(|url| url.split('?').next())
                .and_then(|path| path.strip_prefix("/1.0/images/"))
                .filter(|f| is_fingerprint(f))
            else {
                return Err(format!("incus listed image {image} in {}", r.project));
            };
            change(
                "DELETE",
                &format!("/1.0/images/{fingerprint}?project={}", r.project),
                None,
            )?;
        }
        // Delete the dedicated `prepare` profile (production hosts) before deleting the shared
        // package cache volume and project so nothing still references the volume or project.
        let prepare = format!("/1.0/profiles/{PREPARE_PROFILE}?project={}", r.project);
        if read(&prepare)?.is_some() {
            change("DELETE", &prepare, None)?;
        }
        // The default profile cannot be deleted; emptying it, under the ETag of its read, lets the project go.
        let profile = format!("/1.0/profiles/default?project={}", r.project);
        if let Some((_, etag)) = local
            .query_tagged::<Value>(&profile, deadline)
            .map_err(crate::executor::instance::incus::incus_error)?
        {
            local
                .change(
                    "PUT",
                    &profile,
                    Some(&json!({"config": {}, "devices": {}})),
                    etag.as_deref(),
                    deadline,
                )
                .map_err(crate::executor::instance::incus::incus_error)?;
        }
        // Once no profile references the shared package cache volume, delete it (if present) before the project.
        let pkg_cache = format!(
            "/1.0/storage-pools/{}/volumes/custom/{}?project={}",
            r.pool, r.pkg_cache_volume, r.project
        );
        if read(&pkg_cache)?.is_some() {
            change("DELETE", &pkg_cache, None)?;
        }
        change("DELETE", &format!("/1.0/projects/{}", r.project), None)?;
        changed = true;
    }
    let pool_path = format!("/1.0/storage-pools/{}", r.pool);
    if read(&pool_path)?.is_some_and(|pool| pool["config"][&r.owner] == "true") {
        change("DELETE", &pool_path, None)?;
        changed = true;
    }
    // Without the pool, its `<folder>/pool` goes, and the folder too unless it is a mount the node provides. A run that
    // stopped after the pool went finishes here on the next one; a leftover `<folder>/pool` would block the next pool.
    if read(&pool_path)?.is_none() {
        let inner = Path::new(&r.folder).join("pool");
        if inner.is_dir() {
            std::fs::remove_dir(&inner).map_err(|e| format!("remove {}: {e}", inner.display()))?;
            changed = true;
        }
        let folder = Path::new(&r.folder);
        if folder.is_dir() && !mounted(folder)? {
            std::fs::remove_dir(folder).map_err(|e| format!("remove {}: {e}", folder.display()))?;
            changed = true;
        }
    }
    let unused = |doc: &Value| doc["used_by"].as_array().is_some_and(Vec::is_empty);
    if !r.guard_acl.is_empty() {
        let acl = format!("/1.0/network-acls/{}?project=default", r.guard_acl);
        if read(&acl)?.is_some_and(|doc| unused(&doc)) {
            change("DELETE", &acl, None)?;
            changed = true;
        }
    }
    let network = format!("/1.0/networks/{}", r.bridge);
    if read(&network)?.is_some_and(|doc| unused(&doc)) {
        change("DELETE", &network, None)?;
        changed = true;
    }
    if read(&network)?.is_none() && remove_ufw_bridge(&r.bridge, &r.wireguard)? {
        changed = true;
    }
    Ok(changed)
}

/// Whether the node mounts something at `folder`, by `/proc/self/mountinfo`.
fn mounted(folder: &Path) -> Result<bool, String> {
    let info = std::fs::read_to_string("/proc/self/mountinfo")
        .map_err(|e| format!("read /proc/self/mountinfo: {e}"))?;
    Ok(mount_point_in(&info, folder))
}

/// The mount points in `mountinfo`, each with its per-mount options. The kernel writes a space, tab, newline or
/// backslash in a path as its octal escape.
fn mount_points(mountinfo: &str) -> impl Iterator<Item = (String, &str)> {
    let unescape = |field: &str| {
        field
            .replace("\\040", " ")
            .replace("\\011", "\t")
            .replace("\\012", "\n")
            .replace("\\134", "\\")
    };
    mountinfo.lines().filter_map(move |line| {
        let mut fields = line.split(' ').skip(4);
        Some((unescape(fields.next()?), fields.next()?))
    })
}

/// Whether `mountinfo` names `folder` as a mount point.
fn mount_point_in(mountinfo: &str, folder: &Path) -> bool {
    mount_points(mountinfo).any(|(point, _)| Path::new(&point) == folder)
}

/// Whether `mountinfo` (a container's init process's `/proc/<pid>/mountinfo`, read from the node) mounts `folder`
/// read-only.
pub(crate) fn read_only_mount_in(mountinfo: &str, folder: &Path) -> bool {
    mount_points(mountinfo).any(|(point, options)| {
        Path::new(&point) == folder && options.split(',').any(|option| option == "ro")
    })
}

/// Each running or frozen container in `items` that does not mount `runtime` read-only, as a problem naming it. Incus
/// saves a profile even when hot-plugging its new disk into one running container fails, so a later converge finds the
/// profile in place while that container lacks the mount. `mountinfo` reads a container's init process's
/// `/proc/<pid>/mountinfo` from the node, which needs no exec into a frozen container; `None` means the container has
/// no init process any more.
fn runtime_mount_problems(
    items: &[Value],
    project: &str,
    runtime: &str,
    mut mountinfo: impl FnMut(&str) -> Result<Option<String>, String>,
) -> Vec<String> {
    let mut problems = Vec::new();
    for item in items {
        let Some(name) = item.get("name").and_then(Value::as_str) else {
            continue;
        };
        if !matches!(
            item.get("status").and_then(Value::as_str),
            Some("Running" | "Frozen")
        ) {
            continue;
        }
        match mountinfo(name) {
            Ok(Some(info)) if read_only_mount_in(&info, Path::new(runtime)) => {}
            Ok(Some(_)) => problems.push(format!(
                "{project}/{name}: instance.runtime_unmounted: the runtime folder {runtime} is not mounted read-only; restart the container to mount it"
            )),
            Ok(None) => {}
            Err(error) => problems.push(format!(
                "{project}/{name}: read the runtime folder's mount: {error}"
            )),
        }
    }
    problems
}

/// A container's init process's mount table, read from the node: its `pid` from Incus, then `/proc/<pid>/mountinfo`.
fn container_mountinfo(local: &Local, project: &str, name: &str) -> Result<Option<String>, String> {
    let Some(pid) = container_pid(local, project, name)? else {
        return Ok(None);
    };
    match std::fs::read_to_string(format!("/proc/{pid}/mountinfo")) {
        Ok(info) => Ok(Some(info)),
        Err(error)
            if error.kind() == std::io::ErrorKind::NotFound || error.raw_os_error() == Some(3) =>
        {
            Ok(None)
        }
        Err(error) => Err(format!("read /proc/{pid}/mountinfo: {error}")),
    }
}

/// The node's pid of a container's init process from Incus, or `None` when the container is missing or stopped.
fn container_pid(local: &Local, project: &str, name: &str) -> Result<Option<u64>, String> {
    let deadline = Instant::now() + Duration::from_secs(30);
    let Some(state) = local
        .query_optional::<Value>(
            &format!("/1.0/instances/{name}/state?project={project}"),
            deadline,
        )
        .map_err(|f| format!("{}: {}", f.code, f.detail))?
    else {
        return Ok(None);
    };
    Ok(state
        .get("pid")
        .and_then(Value::as_u64)
        .filter(|pid| *pid > 0))
}

/// The Incus side of a container host, as Orbit's `instance-host.yml`, `instance-egress.yml`,
/// `task-container-host-system.yml`, and `task-container-host-prepare.yml` prepare it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Host {
    pub project: String,
    pub bridge: String,
    /// The node's WireGuard interface, which an external UFW forwards the bridge to.
    pub wireguard: String,
    pub pool: String,
    /// The `user.*` key a pool the role makes carries ([`pool_owner`]).
    pub pool_owner: String,
    /// The node-level custom storage volume for shared package caches ([`pkg_cache_volume`]).
    pub pkg_cache_volume: String,
    /// The folder on the node's btrfs root a nested node's pool lives in.
    pub nested_source: String,
    /// Parent ZFS dataset from the Hub on which a missing pool creates `<parent>/<pool>`.
    pub zfs_parent_dataset: Option<String>,
    /// Explicit ZFS ARC cap in bytes; when `None`, Orbit's default applies on ZFS pools.
    pub zfs_arc_max: Option<u64>,
    /// `/etc/modprobe.d/<prefix>-instances-zfs.conf`.
    pub zfs_arc_conf: String,
    /// Configured size in bytes for an `app-prod` file-backed Btrfs release pool; when `None`,
    /// Orbit defaults to 5 GiB when creating a missing pool and leaves an existing pool's size
    /// unchanged. Always `None` for `app-dev`.
    pub release_pool_size: Option<u64>,
    /// The runtime folder every container, development and production, mounts read-only at its own path.
    pub runtime: String,
    /// The `PATH` of every process a container session starts.
    pub path: String,
    /// The writable Vite+ home inside every container ([`vp_home`]).
    pub vp_home: String,
    /// The node's `orbit-proxy` egress proxy configuration.
    pub egress: egress::Config,
    /// The guard ACL every container NIC carries ([`access`]).
    pub guard_acl: String,
    /// The bridge gateway TCP ports the guard ACL admits (the egress proxy, and on app-dev the services door).
    pub allowed_bridge_ports: BTreeSet<u16>,
    /// What decides the mail listener the guard ACL admits; none on app-prod. Read when the step runs, so a new target
    /// is no change of the role's plan.
    pub mail: Option<super::mailpit::Files>,
    /// Admit only containers with an isolated ID map (development). Release containers share the default unprivileged
    /// map instead, as Orbit's do: every release of an Instance mounts its one shared volume, which Incus maps to a
    /// single ID map.
    pub isolated: bool,
    /// The node's nested project for nested-fleet Instances (the node's `nested_fleet` setting, development only), made
    /// beside [`Host::project`] with its own default profile; none on a node that hosts no nested fleet.
    pub nested_project: Option<String>,
    /// Where the agent records development containers it could not pin ([`crate::executor::roles::Settings::address_problems`]):
    /// the drift check names each, and converge retries it.
    pub address_problems: String,
    /// The executable in the agent folder that `zram-swap.service` runs ([`super::zram_unit`]).
    pub zram_helper: super::zram_unit::Helper,
    /// The Linux architecture of this node, which selects target-scoped development container environment variables.
    pub arch: LinuxArchitecture,
}

impl Host {
    /// The guard ACL of the node's development containers, which production containers carried too before each flavor
    /// had its own.
    pub(super) fn development_guard(&self) -> String {
        access::guard_acl(&self.egress.prefix, Flavor::Development)
    }
}

/// Orbit's Instance restrictions on the project: only this bridge, only isolated unprivileged containers, no VMs. Backups
/// are allowed: an Instance transfer moves the container as its `incus export`, which a restricted project refuses
/// otherwise.
pub fn project_config(host: &Host) -> BTreeMap<String, String> {
    [
        ("features.images", "true"),
        ("features.profiles", "true"),
        ("features.storage.volumes", "true"),
        ("features.networks", "false"),
        ("restricted", "true"),
        ("restricted.networks.access", host.bridge.as_str()),
        (
            "restricted.containers.privilege",
            if host.isolated {
                "isolated"
            } else {
                "unprivileged"
            },
        ),
        ("restricted.devices.disk", "allow"),
        ("restricted.devices.proxy", "allow"),
        ("restricted.snapshots", "allow"),
        ("restricted.backups", "allow"),
        ("limits.virtual-machines", "0"),
    ]
    .into_iter()
    .map(|(k, v)| (k.to_owned(), v.to_owned()))
    .collect()
}

/// The node's nested project ([`nested_project`]): Orbit's Instance restrictions, plus what a container that runs its
/// own Incus needs (nesting, the system call interceptions, and the low-level limits such as `limits.memory.swap`). Only
/// nested-fleet Instances live there; the shared Instance project stays as [`project_config`] makes it.
pub fn nested_project_config(host: &Host) -> BTreeMap<String, String> {
    let mut config = project_config(host);
    for key in [
        "restricted.containers.nesting",
        "restricted.containers.interception",
        "restricted.containers.lowlevel",
    ] {
        config.insert(key.to_owned(), "allow".to_owned());
    }
    config
}

/// Builds the [`VolumeRequest`] for the shared package cache custom volume.
/// Isolated development containers (`shifted = true`) use `security.shifted = "true"` so multiple
/// containers with disjoint isolated ID maps can share the volume concurrently via kernel idmapped
/// mounts. Production preparation containers (`shifted = false`) share the default unprivileged
/// ID map and omit `security.shifted`, matching each Instance's own `shared` volume.
/// On ZFS pools, `quota` (`Some(PKG_CACHE_SIZE)`) bounds the shared volume cleanly via ZFS
/// refquota; btrfs pools omit `size`.
pub(crate) fn pkg_cache_volume_request(
    socket: Option<&str>,
    project: &str,
    pool: &str,
    volume: &str,
    shifted: bool,
    quota: Option<&str>,
) -> VolumeRequest {
    let mut config = BTreeMap::new();
    if shifted {
        config.insert("security.shifted".into(), "true".into());
    }
    if let Some(size) = quota {
        config.insert("size".into(), size.into());
    }
    VolumeRequest {
        socket: socket.map(str::to_owned),
        project: project.into(),
        pool: pool.into(),
        name: volume.into(),
        timeout_ms: 120_000,
        config,
        ..VolumeRequest::default()
    }
}

/// Ensures the node-level shared package cache custom storage volume exists in `project` on `pool`.
pub(crate) fn ensure_pkg_cache_volume(
    socket: Option<&str>,
    project: &str,
    pool: &str,
    volume: &str,
    shifted: bool,
    quota: Option<&str>,
) -> Result<u32, String> {
    let request = pkg_cache_volume_request(socket, project, pool, volume, shifted, quota);
    orbit_incus::volume_ensure(&request).map_err(|f| format!("{}: {}", f.code, f.detail))
}

/// Ensures the node-level shared package cache custom storage volume exists in `project` on `pool`,
/// reading `pool`'s driver so ZFS pools receive [`PKG_CACHE_SIZE`] while btrfs pools omit `size`.
pub(crate) fn ensure_pkg_cache_volume_for_pool(
    socket: Option<&str>,
    project: &str,
    pool: &str,
    volume: &str,
    shifted: bool,
) -> Result<u32, String> {
    let driver = orbit_incus::pool_read(&PoolQuery {
        pool: pool.into(),
        timeout_ms: 30_000,
        socket: socket.map(str::to_owned),
    })
    .map_err(|f| format!("{}: {}", f.code, f.detail))?
    .driver;
    let quota = (driver == "zfs").then_some(PKG_CACHE_SIZE);
    ensure_pkg_cache_volume(socket, project, pool, volume, shifted, quota)
}

/// Builds the dedicated production `prepare` Incus profile holding ONLY the shared `pkg-cache`
/// disk device (`/srv/orbit-cache` -> `<prefix>-pkg-cache`).
pub(crate) fn prepare_profile_request(
    socket: Option<&str>,
    project: &str,
    pool: &str,
    volume: &str,
) -> ProfileRequest {
    let mut devices = BTreeMap::new();
    devices.insert(
        PKG_CACHE_DEVICE.into(),
        BTreeMap::from([
            ("type".into(), "disk".into()),
            ("pool".into(), pool.into()),
            ("source".into(), volume.into()),
            ("path".into(), PKG_CACHE_MOUNT.into()),
        ]),
    );
    ProfileRequest {
        socket: socket.map(str::to_owned),
        project: project.into(),
        name: PREPARE_PROFILE.into(),
        timeout_ms: 60_000,
        devices,
        ..ProfileRequest::default()
    }
}

/// The production `prepare` profile for `host`: holds ONLY `pkg-cache` (`/srv/orbit-cache`),
/// attached solely to `prepare-instance-<id>` containers so live release containers (`["default"]`)
/// structurally never mount the shared package cache.
pub fn prepare_profile(host: &Host) -> ProfileRequest {
    prepare_profile_request(None, &host.project, &host.pool, &host.pkg_cache_volume)
}

/// Ensures the dedicated production `prepare` profile exists in `project`.
pub(crate) fn ensure_prepare_profile(
    socket: Option<&str>,
    project: &str,
    pool: &str,
    volume: &str,
) -> Result<u32, String> {
    let request = prepare_profile_request(socket, project, pool, volume);
    orbit_incus::profile_ensure(&request).map_err(|f| format!("{}: {}", f.code, f.detail))
}

/// Best-effort preparation of `/srv/orbit-cache/{composer,npm,bun,pnpm}` inside a running
/// container, with its detached throttled Composer archive prune ([`pkg_cache`]). Never fails the
/// caller: errors are logged with `tracing::warn!` and ignored.
pub(crate) fn prepare_pkg_cache(project: &str, name: &str) {
    if let Err(error) = pkg_cache::prepare(project, name) {
        tracing::warn!(
            %project,
            container = %name,
            %error,
            "failed to prepare shared package cache; continuing"
        );
    }
}

/// The project's default profile: the root disk on the pool, `eth0` on the bridge isolated from the
/// other ports behind the guard ACL ([`access`]) with IPv4/MAC filtering, and, for development and
/// production containers alike, the runtime folder read-only at its own path without an idmap
/// (`shift: false`, never `security.shifted`, so it works on nested nodes and pools without
/// idmapped mounts): its files are root's and world-readable, so the container reads them as
/// `nobody`, and every container shares the node's page cache of each runtime binary, plus — when
/// `pkg_cache` is true on an idmapped-capable development host — the shared package cache volume at
/// `/srv/orbit-cache` and its tool cache environment variables. Production release hosts and
/// nested/non-idmapped development hosts never mount the shared cache volume or export its
/// environment variables in the default profile (on production, only the dedicated `prepare`
/// profile carries `pkg-cache`, attached solely to `prepare-instance-<id>`). Every container mounts
/// the agent's Schedule run report folder read-only at its own path
/// ([`crate::executor::schedules::reporter`]). Every session gets the runtime folder's `PATH`,
/// Vite+ home, and `proxy` (`http://<gateway>:3128`) as its egress proxy.
pub fn profile(host: &Host, proxy: Option<&str>, pkg_cache: bool) -> ProfileRequest {
    let mount_pkg_cache = host.isolated && pkg_cache;
    let mut config = BTreeMap::from([("environment.PATH".to_owned(), host.path.clone())]);
    for (key, value) in environment(&host.vp_home, proxy, mount_pkg_cache) {
        config.insert(format!("environment.{key}"), value);
    }
    let device = |properties: &[(&str, &str)]| -> BTreeMap<String, String> {
        properties
            .iter()
            .map(|(key, value)| ((*key).into(), (*value).into()))
            .collect()
    };
    let mut devices = BTreeMap::from([
        (
            "root".into(),
            device(&[("type", "disk"), ("path", "/"), ("pool", &host.pool)]),
        ),
        ("eth0".into(), access::nic(&host.bridge, &host.guard_acl)),
    ]);
    devices.insert(RUNTIME_DEVICE.into(), runtime_device(&host.runtime));
    let mut host_sources = vec![host.runtime.clone()];
    let mut remove_config = Vec::new();
    let mut remove_devices = Vec::new();
    if mount_pkg_cache {
        devices.insert(
            PKG_CACHE_DEVICE.into(),
            device(&[
                ("type", "disk"),
                ("pool", &host.pool),
                ("source", &host.pkg_cache_volume),
                ("path", PKG_CACHE_MOUNT),
            ]),
        );
    } else {
        remove_devices.push(PKG_CACHE_DEVICE.into());
        for (key, _) in PKG_CACHE_ENV {
            remove_config.push(format!("environment.{key}"));
        }
    }
    let reports = reporter::socket_folder(&host.egress.prefix);
    devices.insert(
        "schedule-reports".into(),
        device(&[
            ("type", "disk"),
            ("source", &reports),
            ("path", &reports),
            ("readonly", "true"),
            ("shift", "false"),
        ]),
    );
    host_sources.push(reports);
    ProfileRequest {
        project: host.project.clone(),
        name: "default".into(),
        timeout_ms: 60_000,
        config,
        devices,
        host_sources,
        remove_config,
        remove_devices,
        ..ProfileRequest::default()
    }
}

/// The default profile's disk device of the runtime folder.
pub const RUNTIME_DEVICE: &str = "runtime";

/// The runtime folder's disk device: read-only at its own path, without an idmap.
pub fn runtime_device(runtime: &str) -> BTreeMap<String, String> {
    [
        ("type", "disk"),
        ("source", runtime),
        ("path", runtime),
        ("readonly", "true"),
        ("shift", "false"),
    ]
    .into_iter()
    .map(|(key, value)| (key.to_owned(), value.to_owned()))
    .collect()
}

/// The first `/24` of `10.253.0.0/16` that no address or route of the node touches, as `10.253.<n>`.
pub fn free_subnet(used: &str) -> Option<String> {
    (0..=254)
        .map(|n| format!("10.253.{n}"))
        .find(|subnet| !used.contains(&format!("{subnet}.")))
}

/// Computes the network CIDR of an IPv4 interface address (for example `10.253.2.1/24` ->
/// `10.253.2.0/24`), for `orbit-proxy --cidr`.
pub fn network_cidr(address: &str) -> Result<String, String> {
    let (ip_str, prefix_str) = address
        .split_once('/')
        .ok_or_else(|| format!("the bridge address {address} has no prefix length"))?;
    let ip: std::net::Ipv4Addr = ip_str
        .parse()
        .map_err(|_| format!("the bridge address {address} is not IPv4"))?;
    let prefix: u32 = prefix_str
        .parse()
        .ok()
        .filter(|p| *p <= 32)
        .ok_or_else(|| format!("the bridge address {address} has an invalid prefix length"))?;
    let mask = if prefix == 0 {
        0
    } else {
        u32::MAX << (32 - prefix)
    };
    let net = std::net::Ipv4Addr::from(u32::from(ip) & mask);
    Ok(format!("{net}/{prefix}"))
}

/// Sizes the ZFS ARC maximum in bytes (`task-container-host-system.yml`):
/// - When the node sets an explicit `override_bytes`, uses it verbatim.
/// - Otherwise: one eighth of host RAM (`MemTotal` from `/proc/meminfo`), at least 1 GiB, and
///   never above a non-zero `running` ARC cap already configured on the host.
pub fn size_arc_cap(
    meminfo: &str,
    running: Option<u64>,
    override_bytes: Option<u64>,
) -> Result<u64, String> {
    if let Some(cap) = override_bytes {
        return Ok(cap);
    }
    let kib: u64 = meminfo
        .lines()
        .find_map(|line| line.strip_prefix("MemTotal:"))
        .and_then(|rest| rest.split_whitespace().next())
        .and_then(|n| n.parse().ok())
        .ok_or_else(|| "cannot read MemTotal from /proc/meminfo".to_owned())?;
    let budget = MIN_DEFAULT_ARC_MAX.max(kib.saturating_mul(1024) / 8);
    Ok(match running {
        Some(r) if r > 0 => budget.min(r),
        _ => budget,
    })
}

/// Writes the ZFS ARC cap modprobe file (`conf_path`) and updates the live kernel parameter
/// (`sys_path`) when present.
pub fn converge_zfs_arc(
    conf_path: &str,
    sys_path: &Path,
    meminfo_path: &Path,
    override_bytes: Option<u64>,
    nested: bool,
) -> Result<bool, String> {
    let meminfo = std::fs::read_to_string(meminfo_path)
        .map_err(|e| format!("read {}: {e}", meminfo_path.display()))?;
    let running = std::fs::read_to_string(sys_path)
        .ok()
        .and_then(|s| s.trim().parse::<u64>().ok());
    let cap = size_arc_cap(&meminfo, running, override_bytes)?;
    let content = format!(
        "# Orbit Instance container host: reserve RAM for host services.\n\
         options zfs zfs_arc_max={cap}\n"
    );
    let mut changed = runner::write_file(
        &super::Owned::root(conf_path, 0o644),
        content.as_bytes(),
        None,
    )?;
    if sys_path.exists() && running != Some(cap) {
        match std::fs::write(sys_path, format!("{cap}\n")) {
            Ok(()) => changed = true,
            Err(e)
                if nested
                    && matches!(
                        e.kind(),
                        std::io::ErrorKind::PermissionDenied
                            | std::io::ErrorKind::ReadOnlyFilesystem
                    ) =>
            {
                tracing::warn!(
                    path = %sys_path.display(),
                    cap,
                    error = %e,
                    "cannot write live zfs_arc_max inside nested container; modprobe file written"
                );
            }
            Err(e) => {
                return Err(format!("write {}: {e}", sys_path.display()));
            }
        }
    }
    Ok(changed)
}

/// Converges the pool ([`pool_order`]), the ZFS ARC cap (on ZFS pools), the bridge, the egress
/// proxy, the guard ACL, the project, its default profile, and the existing containers
/// ([`converge_existing_instances`]). Answers whether anything changed.
/// `dev_addresses` are the Hub's recorded development container addresses by container name;
/// with them, each running container whose NIC reserves no address is pinned
/// ([`pin_running_addresses`]). Answers whether anything changed and each container left unpinned, as a problem that
/// names it.
/// The shared project keeps its own restrictions: an `instance_project` named like the nested project would get the
/// nested project's allowances, so the node refuses to host nested fleets with it, before it changes anything.
fn nested_project_apart(host: &Host) -> Result<(), String> {
    match &host.nested_project {
        Some(nested) if *nested == host.project => Err(format!(
            "instance_project {nested} is the nested project's name; choose another instance_project or turn nested_fleet off"
        )),
        _ => Ok(()),
    }
}

pub fn converge(
    host: &Host,
    dev_addresses: Option<&BTreeMap<String, String>>,
) -> Result<(bool, Vec<String>), String> {
    nested_project_apart(host)?;
    let incus = |f: orbit_incus::Failure| format!("{}: {}", f.code, f.detail);
    let nested = in_container();
    let mut changes = 0;

    let (pool_changes, pool_now) =
        converge_pool(host, None, nested, filesystem, zfs_dataset_exists)?;
    changes += pool_changes;
    if pool_now.driver == "zfs"
        && converge_zfs_arc(
            &host.zfs_arc_conf,
            Path::new("/sys/module/zfs/parameters/zfs_arc_max"),
            Path::new("/proc/meminfo"),
            host.zfs_arc_max,
            nested,
        )?
    {
        changes += 1;
    }
    if !host.isolated && converge_zram_swap(nested, &host.zram_helper)? {
        changes += 1;
    }

    let node = orbit_incus::Inner::node(None).map_err(incus)?;
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
    let address = match node
        .network_address(&host.bridge, deadline)
        .map_err(incus)?
    {
        Some(address) => address,
        None => {
            let used = [
                &["-4", "-o", "addr", "show"][..],
                &["-4", "route", "show"][..],
            ]
            .iter()
            .map(|args| {
                host_command("ip", args)
                    .map(|o| o.stdout_lossy())
                    .map_err(|e| format!("ip: {e}"))
            })
            .collect::<Result<Vec<_>, _>>()?
            .join("\n");
            let subnet = free_subnet(&used).ok_or_else(|| {
                format!(
                    "instance.host_unavailable: no free /24 in 10.253.0.0/16 for {}",
                    host.bridge
                )
            })?;
            format!("{subnet}.1/24")
        }
    };
    changes += orbit_incus::network_ensure(&bridge_order(&host.bridge, &address)).map_err(incus)?;
    let gateway = address.split('/').next().unwrap_or_default();
    let cidr = network_cidr(&address)?;
    if orbit_firewall::ufw_shim::ensure_bridge(&host.bridge, &host.wireguard)? {
        changes += 1;
    }
    if egress::converge(&host.egress, gateway, &cidr)? {
        changes += 1;
    }
    let gateway_ip = gateway
        .parse()
        .map_err(|_| format!("the bridge address {address} is not IPv4"))?;
    // The profile's NICs name the guard ACL, so it exists first.
    changes += access::guard_ensure(
        &host.guard_acl,
        &host.allowed_bridge_ports,
        host.mail.as_ref(),
        gateway_ip,
    )?;

    changes += orbit_incus::project_ensure(&ProjectRequest {
        name: host.project.clone(),
        timeout_ms: 60_000,
        config: project_config(host),
        ..ProjectRequest::default()
    })
    .map_err(incus)?;
    let local = Local::default();
    let dev_pkg_cache = host.isolated
        && dev_pkg_cache_supported_for_driver(&local, nested, Some(pool_now.driver.as_str()))?;
    let pkg_cache_quota = (pool_now.driver == "zfs").then_some(PKG_CACHE_SIZE);
    if !host.isolated {
        changes += ensure_pkg_cache_volume(
            None,
            &host.project,
            &host.pool,
            &host.pkg_cache_volume,
            false,
            pkg_cache_quota,
        )?;
        changes += orbit_incus::profile_ensure(&prepare_profile(host)).map_err(incus)?;
    } else if dev_pkg_cache {
        changes += ensure_pkg_cache_volume(
            None,
            &host.project,
            &host.pool,
            &host.pkg_cache_volume,
            true,
            pkg_cache_quota,
        )?;
    } else {
        tracing::info!(
            project = %host.project,
            pool = %host.pool,
            nested,
            driver = %pool_now.driver,
            "skipping shared dev package cache: host or pool does not support idmapped mounts"
        );
    }
    let proxy = egress::origin(gateway);
    let reports = reporter::socket_folder(&host.egress.prefix);
    std::fs::create_dir_all(&reports).map_err(|e| format!("create {reports}: {e}"))?;
    changes +=
        orbit_incus::profile_ensure(&profile(host, Some(&proxy), dev_pkg_cache)).map_err(incus)?;
    // The nested project beside it: its own restrictions and the same default profile, without the shared package cache
    // volume, which lives in the shared project.
    if let Some(nested) = &host.nested_project {
        changes += orbit_incus::project_ensure(&ProjectRequest {
            name: nested.clone(),
            timeout_ms: 60_000,
            config: nested_project_config(host),
            ..ProjectRequest::default()
        })
        .map_err(incus)?;
        changes +=
            orbit_incus::profile_ensure(&nested_profile(host, nested, &proxy)).map_err(incus)?;
    }
    let (existing, mut problems) =
        converge_existing_instances(&local, host, &proxy, dev_pkg_cache, dev_addresses, false)?;
    if existing {
        changes += 1;
    }
    // Nested Instances get the same container convergence in their own project (without the shared package cache).
    if let Some(nested) = &host.nested_project {
        let mut nested_host = host.clone();
        nested_host.project.clone_from(nested);
        let (existing, more) =
            converge_existing_instances(&local, &nested_host, &proxy, false, dev_addresses, true)?;
        if existing {
            changes += 1;
        }
        problems.extend(more);
    }
    Ok((changes > 0, problems))
}

/// The default profile of the nested project `nested`: the shared project's [`profile`] (the read-only runtime folder,
/// whose `bin` gives a nested default and its copies Claude Code and Codex, and its `PATH`) without the shared package
/// cache volume, which lives in the shared project.
fn nested_profile(host: &Host, nested: &str, proxy: &str) -> ProfileRequest {
    let mut nested_host = host.clone();
    nested_host.project = nested.to_owned();
    profile(&nested_host, Some(proxy), false)
}

/// One project's maintenance in one run. A busy container stays off limits for the
/// remaining passes even if its order finishes between them.
#[derive(Default)]
pub(crate) struct Maintenance {
    development: bool,
    pub busy: BTreeMap<String, String>,
    // Keep an earlier deferral if this run could not complete eligible work.
    pub skipped: BTreeSet<String>,
}

impl Maintenance {
    pub fn development() -> Self {
        Self {
            development: true,
            ..Self::default()
        }
    }

    pub fn hold(&mut self, project: &str, name: &str, id: u64) -> Option<instance_lock::Guard> {
        if !self.development {
            return Some(instance_lock::hold_preserving_activity(id));
        }
        if self.busy.contains_key(name) {
            return None;
        }
        let guard = instance_lock::try_hold_preserving_activity(id);
        if guard.is_none() {
            self.busy.insert(
                name.into(),
                format!("{project}/{name}: instance.busy: maintenance deferred"),
            );
        }
        guard
    }

    pub fn record(&self, root: &Path, project: &str) -> Result<(), String> {
        if self.development {
            record_problems(root, project, &self.busy, &self.skipped)?;
        }
        Ok(())
    }
}

/// Maintain this project's existing containers. A busy development Instance or
/// a NIC we could not pin is a nonfatal problem and persists as app-dev drift.
fn converge_existing_instances(
    local: &Local,
    host: &Host,
    proxy: &str,
    dev_pkg_cache: bool,
    dev_addresses: Option<&BTreeMap<String, String>>,
    is_nested: bool,
) -> Result<(bool, Vec<String>), String> {
    let incus_err = |f: orbit_incus::Failure| format!("{}: {}", f.code, f.detail);
    let deadline = Instant::now() + Duration::from_secs(30);
    let list_path = format!("/1.0/instances?project={}&recursion=1", host.project);
    let list = local
        .query::<Value>(&list_path, deadline)
        .map_err(incus_err)?;
    let Some(items) = list.as_array() else {
        return Ok((false, Vec::new()));
    };
    let mut maintenance = Maintenance {
        development: host.isolated,
        ..Maintenance::default()
    };
    let mut problems = Vec::new();
    let mut guarded = false;
    if !host.isolated {
        use crate::executor::instance::incus;
        let (changed, issues) = converge_guards(
            &mut maintenance,
            items,
            host,
            |name| Ok(incus::instance(&host.project, name)?.map(|present| present.status)),
            |request| orbit_incus::device_ensure(request).map_err(incus_err),
        );
        guarded = changed;
        problems.extend(issues);
    }
    // First: Conn's reconciliation reads the limit after this converge.
    let mut limited = false;
    if is_nested {
        use crate::executor::instance::{host_nested_cpus, incus, nested};
        let cpus = host_nested_cpus()?;
        let (changed, issues) = converge_nested_cpus(
            &mut maintenance,
            items,
            &host.project,
            &cpus,
            |name| Ok(incus::instance(&host.project, name)?.map(|present| present.status)),
            |name| nested::ensure_cpus(None, &host.project, name, &cpus),
        );
        limited = changed;
        problems.extend(issues);
    }
    let no_dns = converge_existing_containers(
        &mut maintenance,
        items,
        &host.project,
        "no-dns/wait-online",
        is_nested,
        |name, running| {
            converge_container_no_dns(&host.egress.prefix, &host.project, name, running)
        },
    );
    let vp_homes = converge_existing_containers(
        &mut maintenance,
        items,
        &host.project,
        "Vite+ home",
        is_nested,
        |name, _| converge_vp_home(&host.egress.prefix, &host.project, name),
    );
    let runtime_env = if host.isolated {
        let mut prepare_cache = dev_pkg_cache;
        let runtimes: BTreeMap<&str, Runtime> = items
            .iter()
            .filter_map(|item| {
                let name = item.get("name").and_then(Value::as_str)?;
                let config = item
                    .get("config")
                    .and_then(Value::as_object)
                    .map(|config| {
                        config
                            .iter()
                            .filter_map(|(k, v)| Some((k.clone(), v.as_str()?.to_owned())))
                            .collect()
                    })
                    .unwrap_or_default();
                Some((name, Runtime::of(&config)))
            })
            .collect();
        converge_existing_containers(
            &mut maintenance,
            items,
            &host.project,
            "runtime environment",
            is_nested,
            |name, running| {
                // Use the first available running guest under the same guard and live check.
                if prepare_cache && running && container_instance(name).is_some() {
                    prepare_pkg_cache(&host.project, name);
                    prepare_cache = false;
                }
                let rt = runtimes.get(name).cloned().unwrap_or(Runtime::Legacy);
                let changed =
                    converge_container_runtime_env(host, &rt, proxy, dev_pkg_cache, name, running)?;
                let bridge = crate::executor::instance::php_bridge::existing(
                    &host.egress.prefix,
                    &host.project,
                    name,
                    running,
                )?;
                Ok(changed || bridge)
            },
        )
    } else {
        Ok((false, Vec::new()))
    };
    // Every running or frozen container got the read-only runtime folder from the profile.
    let mount_problems = runtime_mount_problems(items, &host.project, &host.runtime, |name| {
        if host.isolated && name.ends_with("-build") {
            return Ok(None);
        }
        let _guard = if host.isolated
            && let Some(id) = container_instance(name)
        {
            let Some(guard) = maintenance.hold(&host.project, name, id) else {
                return Ok(None);
            };
            Some(guard)
        } else {
            None
        };
        container_mountinfo(local, &host.project, name)
    });
    for problem in &mount_problems {
        tracing::warn!(%problem, "container without the runtime folder");
    }
    let reporters = converge_existing_containers(
        &mut maintenance,
        items,
        &host.project,
        "Schedule run reporter",
        is_nested,
        |name, running| {
            if !running {
                return Ok(false);
            }
            crate::executor::schedules::converge_reporter(&host.egress.prefix, &host.project, name)
        },
    );
    let mut changed = limited || guarded;
    for pass in [no_dns, vp_homes, runtime_env, reporters] {
        let (updated, issues) = pass?;
        changed |= updated;
        problems.extend(issues);
    }
    if let Some(recorded) = dev_addresses {
        use crate::executor::instance::incus;
        let pins = pin_running_addresses(
            &mut maintenance,
            items,
            &host.project,
            recorded,
            |name| incus::address(&host.project, name),
            |name, ip| incus::pin_address(None, &host.project, name, ip),
        );
        record_address_problems(&host.address_problems, &host.project, &pins)?;
        let (credentials_changed, credentials_problems) = converge_existing_containers(
            &mut maintenance,
            items,
            &host.project,
            "GitHub credentials",
            is_nested,
            |name, running| {
                let Some(id) = name
                    .strip_prefix("instance-")
                    .and_then(|id| id.parse().ok())
                else {
                    return Ok(false);
                };
                if name != crate::executor::instance::container_name(id) {
                    return Ok(false);
                }
                crate::executor::instance::github::converge_existing(
                    &host.egress.prefix,
                    &host.project,
                    name,
                    running,
                )
            },
        )?;
        problems.extend(credentials_problems);
        problems.extend(pins.problems.into_values());
        changed |= credentials_changed || pins.pinned;
    }
    maintenance.record(
        &super::deferred_maintenance(&host.address_problems),
        &host.project,
    )?;
    problems.extend(maintenance.busy.into_values());
    problems.extend(mount_problems);
    Ok((changed, problems))
}

/// The `limits.cpu` each development container of a `recursion=1` instance list sets itself, by name, for those in a
/// state the limit can change in ([`takes_limits`]). A replica generation is no such container: each copy gets its own.
fn cpu_limits(items: &[Value]) -> BTreeMap<String, Option<String>> {
    items
        .iter()
        .filter(|item| {
            item["type"] == "container" && takes_limits(item["status"].as_str().unwrap_or_default())
        })
        .filter_map(|item| {
            let name = item["name"].as_str()?;
            let id = container_instance(name)?;
            (name == crate::executor::instance::container_name(id)).then(|| {
                let limit = item["config"]["limits.cpu"].as_str().map(str::to_owned);
                (name.to_owned(), limit)
            })
        })
        .collect()
}

/// [`cpu_limits`] of `project` in Incus now, for the drift check.
pub(super) fn read_cpu_limits(
    local: &Local,
    project: &str,
) -> Result<BTreeMap<String, Option<String>>, String> {
    let items: Vec<Value> = local
        .query(
            &format!("/1.0/instances?project={project}&recursion=1"),
            Instant::now() + Duration::from_secs(5),
        )
        .map_err(|f| format!("{}: {}", f.code, f.detail))?;
    Ok(cpu_limits(&items))
}

/// Whether a container with this status takes a new resource limit. It is configuration only, so unlike the steps that
/// write files it also reaches a stopped nested container and a frozen one, whose wake sets no limit.
fn takes_limits(status: &str) -> bool {
    matches!(status, "Running" | "Stopped" | "Frozen")
}

/// Gives each nested-fleet container of `items` whose `limits.cpu` is not `cpus` that limit, under its Instance's lock
/// and after `status` read it again. A container that has the limit is not touched. Answers whether one changed, and
/// each that could not be changed as a problem: the drift check names it until a later converge does.
fn converge_nested_cpus(
    maintenance: &mut Maintenance,
    items: &[Value],
    project: &str,
    cpus: &str,
    mut status: impl FnMut(&str) -> Result<Option<String>, String>,
    mut ensure: impl FnMut(&str) -> Result<bool, String>,
) -> (bool, Vec<String>) {
    let mut changed = false;
    let mut problems = Vec::new();
    for (name, limit) in cpu_limits(items) {
        if limit.as_deref() == Some(cpus) {
            continue;
        }
        let Some(_guard) =
            container_instance(&name).and_then(|id| maintenance.hold(project, &name, id))
        else {
            continue;
        };
        let applied = status(&name).and_then(|live| match live {
            Some(status) if takes_limits(&status) => ensure(&name),
            _ => Ok(false),
        });
        match applied {
            Ok(updated) => changed |= updated,
            Err(error) => {
                tracing::warn!(%project, container = %name, %error, "set the CPU limit failed");
                maintenance.skipped.insert(name.clone());
                problems.push(format!("{project}/{name}: limits.cpu: {error}"));
            }
        }
    }
    (changed, problems)
}

/// The production containers of a `recursion=1` instance list whose own NIC carries the guard ACL `shared`, each with the
/// NIC's ACLs. A container that takes its NIC from the profile gets the profile's guard.
fn shared_guards(items: &[Value], shared: &str) -> BTreeMap<String, String> {
    items
        .iter()
        .filter(|item| takes_limits(item["status"].as_str().unwrap_or_default()))
        .filter_map(|item| {
            let name = item["name"].as_str()?;
            container_instance(name)?;
            let acls = item["devices"]["eth0"]["security.acls"].as_str()?;
            acls.split(',')
                .any(|acl| acl == shared)
                .then(|| (name.to_owned(), acls.to_owned()))
        })
        .collect()
}

/// The names [`shared_guards`] finds in `project` now, for the drift check.
pub(super) fn read_shared_guards(
    local: &Local,
    project: &str,
    shared: &str,
) -> Result<Vec<String>, String> {
    let items: Vec<Value> = local
        .query(
            &format!("/1.0/instances?project={project}&recursion=1"),
            Instant::now() + Duration::from_secs(5),
        )
        .map_err(|f| format!("{}: {}", f.code, f.detail))?;
    Ok(shared_guards(&items, shared).into_keys().collect())
}

/// Moves each production container of `items` from the development guard ACL to its own flavor's, under its Instance's
/// lock. Incus applies it on the node, so a frozen container gets it too, and nothing in it restarts. Answers whether
/// one changed, and each that could not be changed as a problem: the drift check names it until a later converge does.
fn converge_guards(
    maintenance: &mut Maintenance,
    items: &[Value],
    host: &Host,
    mut status: impl FnMut(&str) -> Result<Option<String>, String>,
    mut ensure: impl FnMut(&orbit_incus::DeviceRequest) -> Result<u32, String>,
) -> (bool, Vec<String>) {
    let project = &host.project;
    let shared = host.development_guard();
    let mut changed = false;
    let mut problems = Vec::new();
    for (name, acls) in shared_guards(items, &shared) {
        let Some(_guard) =
            container_instance(&name).and_then(|id| maintenance.hold(project, &name, id))
        else {
            continue;
        };
        let acls: Vec<&str> = acls
            .split(',')
            .map(|acl| if acl == shared { &host.guard_acl } else { acl })
            .collect();
        let request = orbit_incus::DeviceRequest {
            project: project.clone(),
            instance: name.clone(),
            device: "eth0".into(),
            merge: true,
            timeout_ms: 60_000,
            config: Some(BTreeMap::from([
                ("type".to_owned(), "nic".to_owned()),
                ("security.acls".to_owned(), acls.join(",")),
            ])),
            ..orbit_incus::DeviceRequest::default()
        };
        let applied = status(&name).and_then(|live| match live {
            Some(status) if takes_limits(&status) => ensure(&request),
            _ => Ok(0),
        });
        match applied {
            Ok(changes) => changed |= changes > 0,
            Err(error) => {
                tracing::warn!(%project, container = %name, %error, "move to the production guard failed");
                problems.push(format!("{project}/{name}: guard ACL: {error}"));
            }
        }
    }
    (changed, problems)
}

/// What [`pin_running_addresses`] found.
#[derive(Debug, Default, PartialEq, Eq)]
struct Pins {
    /// Whether any container was pinned.
    pinned: bool,
    /// The containers left unpinned, each with its problem, by name.
    problems: BTreeMap<String, String>,
    /// Busy containers and those that hold no address yet are skipped. Their recorded problem
    /// stays as it is until a later converge reads them.
    skipped: BTreeSet<String>,
}

/// Pins the address of each running development container whose `eth0` reserves none (Orbit pins each container's
/// address on its NIC), so a reboot past its lease cannot hand it another and Caddy keeps reaching it. Create, sleep,
/// a booting wake and a transfer pin too; this covers containers made before that, which never sleep.
///
/// `recorded` is the Hub's recorded address by container name, the upstream Caddy routes to. A container it does
/// not name, a stopped one, or one whose NIC already reserves an address is left as it is. The container's current
/// address (`read_address`) is pinned (`pin`) only when it is the recorded one. A container that holds no address yet
/// is booting or going to sleep: it is skipped, since its create, wake or sleep pins it. A container that holds another
/// address is not pinned, since pinning would fix a lease Caddy does not route to: it is a problem
/// (`instance.address_changed`), as is a read or pin that fails. A problem names its container and never fails the
/// converge, as Orbit reports each container's converge problem in the result; [`record_address_problems`] keeps it as
/// drift.
fn pin_running_addresses<FRead, FPin>(
    maintenance: &mut Maintenance,
    items: &[serde_json::Value],
    project: &str,
    recorded: &BTreeMap<String, String>,
    mut read_address: FRead,
    mut pin: FPin,
) -> Pins
where
    FRead: FnMut(&str) -> Result<Option<String>, String>,
    FPin: FnMut(&str, &str) -> Result<Option<String>, String>,
{
    let mut out = Pins::default();
    for item in items {
        let Some(name) = item.get("name").and_then(serde_json::Value::as_str) else {
            continue;
        };
        if maintenance.development && name.ends_with("-build") {
            continue;
        }
        let _guard = if maintenance.development
            && let Some(id) = container_instance(name)
        {
            let Some(guard) = maintenance.hold(project, name, id) else {
                out.skipped.insert(name.into());
                continue;
            };
            Some(guard)
        } else {
            None
        };
        let Some(want) = recorded.get(name) else {
            continue;
        };
        if item.get("status").and_then(serde_json::Value::as_str) != Some("Running")
            || item
                .pointer("/expanded_devices/eth0/ipv4.address")
                .is_some()
        {
            continue;
        }
        let problem = match read_address(name) {
            Ok(Some(got)) if got == *want => match pin(name, want) {
                Ok(None) => {
                    out.pinned = true;
                    continue;
                }
                Ok(Some(other)) => format!(
                    "{project}/{name}: instance.address_changed: eth0 reserves {other}, the Hub records {want}"
                ),
                Err(err) => format!("{project}/{name}: pin {want}: {err}"),
            },
            Ok(Some(got)) => format!(
                "{project}/{name}: instance.address_changed: the container holds {got}, the Hub records {want}; not pinned"
            ),
            Ok(None) => {
                tracing::info!(%project, container = %name, "the container holds no address yet; its pin waits");
                out.skipped.insert(name.to_owned());
                continue;
            }
            Err(err) => format!("{project}/{name}: read address: {err}"),
        };
        tracing::warn!(%problem, "development container address not pinned");
        out.problems.insert(name.to_owned(), problem);
    }
    out
}

/// Keeps the containers `pins` left unpinned under `<problems>/<project>/<container>`, each file holding its problem,
/// so the drift check names each one and the next converge runs app-dev again. A container that is pinned now, stopped,
/// gone or no longer recorded loses its record; a [skipped](Pins::skipped) one keeps what it has.
fn record_address_problems(problems: &str, project: &str, pins: &Pins) -> Result<(), String> {
    record_problems(problems, project, &pins.problems, &pins.skipped)
}

fn record_problems(
    problems: impl AsRef<Path>,
    project: &str,
    current: &BTreeMap<String, String>,
    skipped: &BTreeSet<String>,
) -> Result<(), String> {
    let folder = problems.as_ref().join(project);
    for name in recorded_problems(problems, project).into_keys() {
        if !current.contains_key(&name) && !skipped.contains(&name) {
            match std::fs::remove_file(folder.join(&name)) {
                Ok(()) => {}
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => return Err(format!("forget {}: {e}", folder.join(&name).display())),
            }
        }
    }
    if current.is_empty() {
        return Ok(());
    }
    std::fs::create_dir_all(&folder).map_err(|e| format!("create {}: {e}", folder.display()))?;
    for (name, problem) in current {
        let path = folder.join(name);
        std::fs::write(&path, problem).map_err(|e| format!("record {}: {e}", path.display()))?;
    }
    Ok(())
}

/// Recorded problems for this project, by container name.
pub(crate) fn recorded_problems(
    problems: impl AsRef<Path>,
    project: &str,
) -> BTreeMap<String, String> {
    std::fs::read_dir(problems.as_ref().join(project))
        .into_iter()
        .flatten()
        .filter_map(|entry| {
            let entry = entry.ok()?;
            let name = entry.file_name().into_string().ok()?;
            let problem = std::fs::read_to_string(entry.path()).ok()?;
            Some((name, problem))
        })
        .collect()
}

/// Converges the container's no-DNS netplan/resolved files and `systemd-networkd-wait-online.service`
/// mask. On a running container, reloads systemd if the mask changed and try-restarts
/// `systemd-resolved.service` if the resolved drop-in changed. Answers whether anything changed.
fn converge_container_no_dns(
    prefix: &str,
    project: &str,
    name: &str,
    running: bool,
) -> Result<bool, String> {
    use crate::executor::instance::incus;

    let mut changed = false;
    let mut resolved_changed = false;
    for (path, mode, content) in container_no_dns_files(prefix) {
        let mode = format!("{mode:04o}");
        if incus::push_file_changed(project, name, &path, 0, 0, &mode, content.as_bytes())? {
            changed = true;
            if path.contains("/resolved.conf.d/") {
                resolved_changed = true;
            }
        }
    }
    let mask_changed = incus::ensure_wait_online_masked(project, name)?;
    if mask_changed {
        changed = true;
    }
    if running {
        if mask_changed {
            incus::exec(project, name, 30, &["systemctl", "daemon-reload"])?;
        }
        if resolved_changed {
            let _ = incus::exec(
                project,
                name,
                30,
                &["systemctl", "try-restart", "systemd-resolved.service"],
            );
        }
    }
    Ok(changed)
}

/// Writes a development container's runtime environment for the runtime it records ([`Runtime::of`]).
fn converge_container_runtime_env(
    host: &Host,
    rt: &Runtime,
    proxy: &str,
    pkg_cache: bool,
    name: &str,
    running: bool,
) -> Result<bool, String> {
    let files = runtime_env_files(
        &host.egress.prefix,
        &rt.dirs(&host.runtime).join(":"),
        &host.vp_home,
        Some(proxy),
        pkg_cache,
        Toolset::of(&host.runtime, Flavor::Development),
        host.arch,
    );
    push_runtime_env(&host.project, name, files, running)
}

/// Writes a container's runtime environment `files` ([`runtime_env_files`], or [`node_bound_files`] with apt's proxy)
/// where they differ, and reloads a `running` container's systemd manager when its `DefaultEnvironment` drop-in
/// changed, so units started from then on read it. Restarts nothing: a running unit keeps its environment. Answers
/// whether a file changed.
pub(crate) fn push_runtime_env(
    project: &str,
    name: &str,
    files: impl IntoIterator<Item = (String, String)>,
    running: bool,
) -> Result<bool, String> {
    use crate::executor::instance::incus;

    push_runtime_env_with(
        files,
        running,
        |path, content| incus::push_file_changed(project, name, path, 0, 0, "0644", content),
        || {
            let _ = incus::exec(project, name, 30, &["systemctl", "daemon-reload"]);
        },
    )
}

/// [`push_runtime_env`] through `push` (writes one file, answers whether it changed) and `reload`.
fn push_runtime_env_with(
    files: impl IntoIterator<Item = (String, String)>,
    running: bool,
    mut push: impl FnMut(&str, &[u8]) -> Result<bool, String>,
    reload: impl FnOnce(),
) -> Result<bool, String> {
    let mut changed = false;
    let mut systemd_changed = false;
    for (path, content) in files {
        if push(&path, content.as_bytes())? {
            changed = true;
            if path.contains("/systemd/system.conf.d/") {
                systemd_changed = true;
            }
        }
    }
    if running && systemd_changed {
        reload();
    }
    Ok(changed)
}

const VP_HOME_TIMEOUT: Duration = Duration::from_secs(30);

trait VpHomeFs {
    fn kind(&mut self, path: &str) -> Result<Option<FileKind>, String>;
    fn read_symlink(&mut self, path: &str) -> Result<Option<String>, String>;
    fn list(&mut self, path: &str) -> Result<Vec<String>, String>;
    fn make_dir(&mut self, path: &str, owner: FileOwner) -> Result<(), String>;
    fn make_symlink(&mut self, path: &str, target: &str) -> Result<(), String>;
    fn delete_file(&mut self, path: &str) -> Result<bool, String>;
}

struct ContainerVpHomeFs<'a> {
    client: Local,
    project: &'a str,
    name: &'a str,
}

impl ContainerVpHomeFs<'_> {
    fn err(failure: orbit_incus::Failure) -> String {
        format!("{}: {}", failure.code, failure.detail)
    }

    fn path<'a>(&'a self, guest: &'a str) -> Result<FilePath<'a>, String> {
        FilePath::new(self.project, self.name, guest).map_err(Self::err)
    }

    fn deadline() -> Instant {
        Instant::now() + VP_HOME_TIMEOUT
    }
}

impl VpHomeFs for ContainerVpHomeFs<'_> {
    fn kind(&mut self, path: &str) -> Result<Option<FileKind>, String> {
        Ok(self
            .client
            .stat_file(self.path(path)?, Self::deadline())
            .map_err(Self::err)?
            .map(|info| info.kind))
    }

    fn read_symlink(&mut self, path: &str) -> Result<Option<String>, String> {
        self.client
            .read_symlink(self.path(path)?, Self::deadline())
            .map_err(Self::err)
    }

    fn list(&mut self, path: &str) -> Result<Vec<String>, String> {
        self.client
            .list_files(self.path(path)?, Self::deadline())
            .map_err(Self::err)
    }

    fn make_dir(&mut self, path: &str, owner: FileOwner) -> Result<(), String> {
        self.client
            .make_dir(self.path(path)?, owner, Self::deadline())
            .map_err(Self::err)
    }

    fn make_symlink(&mut self, path: &str, target: &str) -> Result<(), String> {
        self.client
            .make_symlink(self.path(path)?, target, Self::deadline())
            .map_err(Self::err)
    }

    fn delete_file(&mut self, path: &str) -> Result<bool, String> {
        self.client
            .delete_file(self.path(path)?, Self::deadline())
            .map_err(Self::err)
    }
}

/// Converges a container's writable Vite+ home (`/var/lib/<prefix>/vite-plus-home`) so `js_runtime/node`
/// is writable by `agent` while symlinking the container's bundled Node.js release(s) from the read-only
/// runtime folder. Replaces the legacy directory-level `js_runtime` symlink, cleans stale bundled symlinks
/// after runtime upgrades, and leaves container-downloaded Node.js runtimes untouched.
pub(crate) fn converge_vp_home(prefix: &str, project: &str, name: &str) -> Result<bool, String> {
    let mut fs = ContainerVpHomeFs {
        client: Local::default(),
        project,
        name,
    };
    converge_vp_home_in(&mut fs, prefix, pins::VITE_PLUS_VERSION, pins::NODE_VERSION)
}

fn ensure_dir_entry(
    fs: &mut impl VpHomeFs,
    path: &str,
    owner: FileOwner,
    replace_symlink: bool,
) -> Result<bool, String> {
    match fs.kind(path)? {
        Some(FileKind::Directory) => Ok(false),
        Some(FileKind::Symlink) if replace_symlink => {
            fs.delete_file(path)?;
            fs.make_dir(path, owner)?;
            Ok(true)
        }
        None => {
            fs.make_dir(path, owner)?;
            Ok(true)
        }
        Some(other) => Err(format!("expected directory at {path}, found {other:?}")),
    }
}

fn ensure_symlink_entry(fs: &mut impl VpHomeFs, path: &str, target: &str) -> Result<bool, String> {
    match fs.kind(path)? {
        None => {
            fs.make_symlink(path, target)?;
            Ok(true)
        }
        Some(FileKind::Symlink) => {
            if fs.read_symlink(path)?.as_deref() == Some(target) {
                return Ok(false);
            }
            fs.delete_file(path)?;
            fs.make_symlink(path, target)?;
            Ok(true)
        }
        Some(_) => Ok(false),
    }
}

fn converge_vp_home_in(
    fs: &mut impl VpHomeFs,
    prefix: &str,
    default_vp_version: &str,
    default_node_version: &str,
) -> Result<bool, String> {
    let lib = format!("/var/lib/{prefix}");
    let home = format!("{lib}/vite-plus-home");
    // Through `current/`, which both the earlier whole-version layout and the versioned layout's view serve.
    let shared_home = format!("/opt/{prefix}-runtime/current/vite-plus-home");
    let shared_node_dir = format!("{shared_home}/js_runtime/node");
    // Links this agent manages, under either the `current/` path or the versioned layout's live link.
    let managed = |target: &str, part: &str| {
        [
            format!("/opt/{prefix}-runtime/current/vite-plus-home/{part}"),
            format!("/opt/{prefix}-runtime/vite-plus-home/{part}"),
        ]
        .iter()
        .any(|prefix| target.starts_with(prefix.as_str()))
    };

    let vp_version = if fs.kind(&format!("{shared_home}/current"))? == Some(FileKind::Symlink) {
        fs.read_symlink(&format!("{shared_home}/current"))?
            .and_then(|target| {
                target
                    .trim_end_matches('/')
                    .rsplit('/')
                    .next()
                    .filter(|seg| !seg.is_empty())
                    .map(str::to_owned)
            })
            .unwrap_or_else(|| default_vp_version.to_owned())
    } else {
        default_vp_version.to_owned()
    };

    let mut bundled_nodes: Vec<String> = if fs.kind(&shared_node_dir)? == Some(FileKind::Directory)
    {
        fs.list(&shared_node_dir)?
            .into_iter()
            .filter(|entry| !entry.is_empty() && !entry.starts_with('.') && !entry.contains('/'))
            .collect()
    } else {
        Vec::new()
    };
    bundled_nodes.sort();
    bundled_nodes.dedup();
    if bundled_nodes.is_empty() {
        bundled_nodes.push(default_node_version.to_owned());
    }

    let root_dir = FileOwner {
        uid: 0,
        gid: 0,
        mode: 0o755,
    };
    let writable_dir = FileOwner {
        uid: crate::executor::instance::AGENT_UID,
        gid: crate::executor::instance::APP_GID,
        mode: 0o2770,
    };

    let mut changed = false;
    changed |= ensure_dir_entry(fs, &lib, root_dir, false)?;
    changed |= ensure_dir_entry(fs, &home, writable_dir, false)?;
    changed |= ensure_dir_entry(fs, &format!("{home}/cache"), writable_dir, false)?;
    let js_runtime = format!("{home}/js_runtime");
    let node_dir = format!("{js_runtime}/node");
    changed |= ensure_dir_entry(fs, &js_runtime, writable_dir, true)?;
    changed |= ensure_dir_entry(fs, &node_dir, writable_dir, true)?;

    let wanted_top = ["bin", "current", vp_version.as_str(), "config.json"];
    for entry in fs.list(&home)? {
        if wanted_top.contains(&entry.as_str())
            || matches!(entry.as_str(), "cache" | "js_runtime" | "package_manager")
        {
            continue;
        }
        let path = format!("{home}/{entry}");
        if fs.kind(&path)? == Some(FileKind::Symlink)
            && fs
                .read_symlink(&path)?
                .is_some_and(|target| managed(&target, ""))
        {
            fs.delete_file(&path)?;
            changed = true;
        }
    }
    for part in wanted_top {
        let path = format!("{home}/{part}");
        let target = format!("{shared_home}/{part}");
        changed |= ensure_symlink_entry(fs, &path, &target)?;
    }

    let shared_node_prefix = format!("{shared_node_dir}/");
    for entry in fs.list(&node_dir)? {
        if bundled_nodes.iter().any(|ver| ver == &entry) {
            continue;
        }
        let path = format!("{node_dir}/{entry}");
        if fs.kind(&path)? == Some(FileKind::Symlink)
            && fs
                .read_symlink(&path)?
                .is_some_and(|target| managed(&target, "js_runtime/node/"))
        {
            fs.delete_file(&path)?;
            changed = true;
        }
    }
    for ver in &bundled_nodes {
        let path = format!("{node_dir}/{ver}");
        let target = format!("{shared_node_prefix}{ver}");
        changed |= ensure_symlink_entry(fs, &path, &target)?;
    }

    Ok(changed)
}

/// The Instance a container belongs to: a development container `instance-<id>`, a release `instance-<id>-<sha>`, or a
/// release in preparation `prepare-instance-<id>`.
pub(super) fn container_instance(name: &str) -> Option<u64> {
    let rest = name.strip_prefix("prepare-").unwrap_or(name);
    let rest = rest.strip_prefix("instance-")?;
    let digits = rest.split('-').next()?;
    digits.parse().ok().filter(|id| *id > 0)
}

/// Backoff delays between retries when an existing-container converge step hits a transient Incus
/// HTTP 5xx error (for example `HEAD /1.0/instances/<name>/files?...: HTTP 500`).
const CONTAINER_CONVERGE_5XX_BACKOFF: [Duration; 2] =
    [Duration::from_millis(500), Duration::from_millis(1500)];

/// Extracts a 3-digit HTTP status code from an Incus client error string (e.g. `"...: HTTP 500"`).
fn incus_http_status(err: &str) -> Option<u16> {
    let (_, rest) = err.rsplit_once("HTTP ")?;
    let digits = rest.get(..3)?;
    if !digits.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    if rest.as_bytes().get(3).is_some_and(u8::is_ascii_digit) {
        return None;
    }
    digits.parse().ok()
}

/// Whether `err` represents a transient Incus HTTP 5xx server error worth retrying with short backoff.
fn is_transient_incus_5xx(err: &str) -> bool {
    incus_http_status(err).is_some_and(|code| (500..=599).contains(&code))
}

/// Whether `err` indicates a host-level Incus daemon/socket failure rather than a container-scoped
/// error. Host-level failures abort host converge; container-scoped errors are isolated so one
/// unhealthy container cannot fail the entire host converge.
fn is_host_level_incus_error(err: &str) -> bool {
    if incus_http_status(err).is_some() {
        return false;
    }
    let lower = err.to_ascii_lowercase();
    [
        "connection refused",
        "no such file or directory",
        "permission denied",
        "socket_root",
        "broken pipe",
        "connection reset by peer",
        "incus unreachable",
        "incus unavailable",
    ]
    .iter()
    .any(|needle| lower.contains(needle))
}

/// Actionable container state for existing-container maintenance.
fn actionable_running_state(status: Option<&str>, is_nested: bool) -> Option<bool> {
    match status? {
        "Running" => Some(true),
        // Stopped nested containers carry inner storage volumes that Incus `/files` should not
        // force-mount during host converge; their start/wake path converges them instead.
        "Stopped" if !is_nested => Some(false),
        _ => None,
    }
}

/// Applies one converge step to each existing container of `project`. Each step holds its Instance's lock
/// ([`super::super::instance_lock`]) without advancing idle activity, so node convergence serializes with orders
/// (`instance.destroy`, deploy, sleep) without resetting idle timers: a step never touches a container
/// that an `instance.destroy`, deploy or sleep is changing at that moment (an exec or file call Incus admits while
/// the container still runs can write into its rootfs mount point after the destroy's stop unmounted it).
///
/// Under that lock the step reads the container's status again, since the listing can be stale: a container that is
/// gone, `Frozen` (a sleeping Instance, a parked `prepare-instance-*`), in a transitional/error state, or a stopped
/// container in a nested project (`is_nested`) is skipped. Transient Incus HTTP 5xx errors are retried with short
/// backoff; persistent per-container errors are logged and returned as non-fatal problems so one unhealthy container
/// never aborts the host's converge, while host-level Incus errors still fail hard.
fn converge_existing_containers(
    maintenance: &mut Maintenance,
    items: &[serde_json::Value],
    project: &str,
    setting: &str,
    is_nested: bool,
    apply: impl FnMut(&str, bool) -> Result<bool, String>,
) -> Result<(bool, Vec<String>), String> {
    converge_existing_containers_with_retry(
        maintenance,
        items,
        project,
        setting,
        is_nested,
        &CONTAINER_CONVERGE_5XX_BACKOFF,
        std::thread::sleep,
        |name| live_status(items, project, name),
        apply,
    )
}

/// A container's status in Incus now (`None`: gone).
#[cfg(not(test))]
fn live_status(
    _items: &[serde_json::Value],
    project: &str,
    name: &str,
) -> Result<Option<String>, String> {
    Ok(crate::executor::instance::incus::instance(project, name)?.map(|present| present.status))
}

/// Unit tests have no Incus: the listing's status stands in for the live one.
#[cfg(test)]
fn live_status(
    items: &[serde_json::Value],
    _project: &str,
    name: &str,
) -> Result<Option<String>, String> {
    Ok(items
        .iter()
        .find(|item| item.get("name").and_then(serde_json::Value::as_str) == Some(name))
        .and_then(|item| item.get("status").and_then(serde_json::Value::as_str))
        .map(str::to_owned))
}

/// [`converge_existing_containers`] with `status` reading a container's live Incus status (`None`: gone).
#[cfg(test)]
fn converge_existing_containers_with(
    items: &[serde_json::Value],
    project: &str,
    setting: &str,
    status: impl FnMut(&str) -> Result<Option<String>, String>,
    apply: impl FnMut(&str, bool) -> Result<bool, String>,
) -> Result<(bool, Vec<String>), String> {
    converge_existing_containers_with_retry(
        &mut Maintenance::development(),
        items,
        project,
        setting,
        false,
        &CONTAINER_CONVERGE_5XX_BACKOFF,
        |_| {},
        status,
        apply,
    )
}

#[expect(
    clippy::too_many_arguments,
    reason = "injectable live status, retry schedule, and sleeper for deterministic unit tests"
)]
fn converge_existing_containers_with_retry(
    maintenance: &mut Maintenance,
    items: &[serde_json::Value],
    project: &str,
    setting: &str,
    is_nested: bool,
    retry_delays: &[Duration],
    mut sleep: impl FnMut(Duration),
    mut status: impl FnMut(&str) -> Result<Option<String>, String>,
    mut apply: impl FnMut(&str, bool) -> Result<bool, String>,
) -> Result<(bool, Vec<String>), String> {
    let mut changed = false;
    let mut fatal = Vec::new();
    let mut problems = Vec::new();
    for item in items {
        let Some(name) = item.get("name").and_then(serde_json::Value::as_str) else {
            continue;
        };
        if item.get("type").and_then(serde_json::Value::as_str) != Some("container")
            || name.ends_with("-build")
        {
            continue;
        }
        let mut attempt = 0;
        loop {
            let instance_guard = if let Some(id) = container_instance(name) {
                let Some(guard) = maintenance.hold(project, name, id) else {
                    break;
                };
                Some(guard)
            } else {
                None
            };
            let running = match status(name) {
                Ok(live) => match actionable_running_state(live.as_deref(), is_nested) {
                    Some(running) => running,
                    None => {
                        if live.is_none() {
                            maintenance.skipped.remove(name);
                        }
                        break;
                    }
                },
                Err(err) => {
                    fatal.push(format!("{project}/{name}: {setting}: {err}"));
                    break;
                }
            };
            match apply(name, running) {
                Ok(true) => {
                    changed = true;
                    break;
                }
                Ok(false) => break,
                Err(err) => {
                    if is_transient_incus_5xx(&err)
                        && let Some(&delay) = retry_delays.get(attempt)
                    {
                        attempt += 1;
                        tracing::warn!(
                            %project,
                            container = %name,
                            %setting,
                            running,
                            attempt,
                            delay_ms = delay.as_millis() as u64,
                            error = %err,
                            "transient Incus 5xx during container maintenance; retrying"
                        );
                        // Release the instance lock before sleeping so concurrent lifecycle
                        // operations (sleep, destroy, deploy) are not blocked during backoff,
                        // then re-acquire and re-read live status on the next iteration.
                        drop(instance_guard);
                        sleep(delay);
                        continue;
                    }
                    maintenance.skipped.insert(name.into());
                    let summary = format!("{project}/{name}: {setting}: {err}");
                    if is_host_level_incus_error(&err) {
                        fatal.push(summary);
                    } else {
                        tracing::warn!(
                            %project,
                            container = %name,
                            %setting,
                            running,
                            is_nested,
                            error = %err,
                            "existing container maintenance failed; isolating container so host converge continues"
                        );
                        problems.push(summary);
                    }
                    break;
                }
            }
        }
    }
    if !fatal.is_empty() {
        return Err(format!(
            "converge existing containers failed: {}",
            fatal.join("; ")
        ));
    }
    Ok((changed, problems))
}

/// The `incus.network.ensure` order for the Instance bridge: NAT IPv4, no IPv6, and `raw.dnsmasq: port=0`
/// so dnsmasq serves DHCP without exposing DNS on port 53 to containers (`instance-host.yml`).
pub fn bridge_order(bridge: &str, address: &str) -> NetworkRequest {
    NetworkRequest {
        project: "default".into(),
        name: bridge.into(),
        kind: Some("bridge".into()),
        timeout_ms: 60_000,
        config: [
            ("ipv4.address", address),
            ("ipv4.nat", "true"),
            ("ipv6.address", "none"),
            ("raw.dnsmasq", "port=0"),
        ]
        .into_iter()
        .map(|(key, value)| (key.into(), value.into()))
        .collect(),
        ..NetworkRequest::default()
    }
}

/// Systemd unit name for host `zram` swap on non-nested `app-prod` nodes.
pub const ZRAM_SWAP_UNIT: &str = "zram-swap.service";

/// Path to the host `zram` swap unit file.
pub const ZRAM_SWAP_UNIT_PATH: &str = "/etc/systemd/system/zram-swap.service";

/// Computes 50% of `MemTotal` from `/proc/meminfo`, aligned down to a 4 KiB page boundary.
pub fn zram_swap_size_bytes(meminfo: &str) -> Result<u64, String> {
    let total_kib = meminfo
        .lines()
        .find_map(|line| line.strip_prefix("MemTotal:"))
        .and_then(|rest| rest.split_whitespace().next())
        .and_then(|num| num.parse::<u64>().ok())
        .ok_or_else(|| "cannot read MemTotal from /proc/meminfo".to_owned())?;
    let total_bytes = total_kib
        .checked_mul(1024)
        .ok_or_else(|| "MemTotal overflows u64".to_owned())?;
    let half = (total_bytes / 2) & !4095;
    if half < 4096 {
        return Err(format!(
            "MemTotal {total_bytes} bytes is too small for zram swap"
        ));
    }
    Ok(half)
}

/// Whether `/proc/swaps` content lists at least one active swap device.
#[must_use]
pub fn parse_active_swaps(content: &str) -> bool {
    content.lines().skip(1).any(|line| !line.trim().is_empty())
}

/// Whether the host currently has at least one active swap device in `swaps_path` (`/proc/swaps`).
#[must_use]
pub fn has_active_swap(swaps_path: &Path) -> bool {
    std::fs::read_to_string(swaps_path)
        .ok()
        .is_some_and(|content| parse_active_swaps(&content))
}

/// Read-only check for whether the host kernel provides `zram` (already loaded or present for
/// `modprobe -n -q zram`). Used by drift checks so hosts without a `zram` module do not report
/// permanent unfixable `"zram swap"` drift.
#[must_use]
pub fn zram_module_available() -> bool {
    if Path::new("/sys/module/zram").exists() || Path::new("/sys/class/zram-control").exists() {
        return true;
    }
    host_command("modprobe", &["-n", "-q", "zram"]).is_ok_and(|out| out.success())
}

/// Loads `zram` if not already present, returning `false` when the kernel does not ship `zram`
/// so `app-prod` converge skips swap provisioning gracefully.
fn probe_zram_module() -> bool {
    if Path::new("/sys/module/zram").exists() || Path::new("/sys/class/zram-control").exists() {
        return true;
    }
    host_command("modprobe", &["zram"]).is_ok_and(|out| out.success())
}

/// Determines `Facts::swap_active` for `app-prod` drift detection:
/// - `None` when nested, no `app-prod` role is planned, or the kernel has no `zram` module;
/// - `Some(true)` when host swap is active;
/// - `Some(false)` when host swap is inactive on a `zram`-capable `app-prod` host.
#[must_use]
pub fn swap_check_state_with(
    nested: bool,
    has_prod: bool,
    swap_active: impl FnOnce() -> bool,
    zram_available: impl FnOnce() -> bool,
) -> Option<bool> {
    if nested || !has_prod {
        return None;
    }
    if swap_active() {
        return Some(true);
    }
    zram_available().then_some(false)
}

/// Paths inspected and written by [`converge_zram_swap_with`].
pub struct ZramSwapPaths<'a> {
    pub unit: &'a Path,
    pub meminfo: &'a Path,
    pub swaps: &'a Path,
    /// The executable the unit runs.
    pub helper: &'a super::zram_unit::Helper,
    /// The running agent binary (`/proc/self/exe`).
    pub running: &'a Path,
    /// The owner the agent folder and binary must have: root on a node.
    pub owner: u32,
}

/// What converge asks systemd to do with `zram-swap.service`. Tests use a fake.
pub trait ZramUnitControl {
    fn is_enabled(&self) -> bool;
    fn enable(&self) -> Result<(), String>;
    /// `systemctl daemon-reload`, after the unit file changed.
    fn reload(&self) -> Result<(), String>;
    /// Enables and restarts the unit, reloading systemd first when `reload`.
    fn activate(&self, reload: bool) -> Result<(), String>;
}

struct Systemctl;

impl ZramUnitControl for Systemctl {
    fn is_enabled(&self) -> bool {
        host_command("systemctl", &["is-enabled", "--quiet", ZRAM_SWAP_UNIT])
            .is_ok_and(|out| out.success())
    }

    fn enable(&self) -> Result<(), String> {
        run_systemctl(&["enable", ZRAM_SWAP_UNIT])
    }

    fn reload(&self) -> Result<(), String> {
        run_systemctl(&["daemon-reload"])
    }

    fn activate(&self, reload: bool) -> Result<(), String> {
        if reload {
            self.reload()?;
        }
        run_systemctl(&["enable", ZRAM_SWAP_UNIT])?;
        run_systemctl(&["restart", ZRAM_SWAP_UNIT])
    }
}

/// Ensures `zram` swap is provisioned and active on a non-nested `app-prod` host without
/// disrupting live swap on an already-configured node. Skips cleanly inside nested containers or
/// on kernels without the `zram` module.
pub fn converge_zram_swap(nested: bool, helper: &super::zram_unit::Helper) -> Result<bool, String> {
    let paths = ZramSwapPaths {
        unit: Path::new(ZRAM_SWAP_UNIT_PATH),
        meminfo: Path::new("/proc/meminfo"),
        swaps: Path::new("/proc/swaps"),
        helper,
        running: Path::new("/proc/self/exe"),
        owner: 0,
    };
    converge_zram_swap_with(&paths, nested, probe_zram_module, &Systemctl)
}

fn run_systemctl(args: &[&str]) -> Result<(), String> {
    let out = host_command("systemctl", args)
        .map_err(|e| format!("systemctl {}: {e}", args.join(" ")))?;
    if out.success() {
        return Ok(());
    }
    let stderr = String::from_utf8_lossy(&out.stderr);
    Err(format!(
        "systemctl {} failed: {}",
        args.join(" "),
        orbit_redact::redact_tail(&stderr, 3)
    ))
}

/// Writes `content` to `path` (mode 0644) with one rename.
fn write_unit_file(path: &Path, content: &str) -> Result<(), String> {
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt;
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|e| format!("create {}: {e}", parent.display()))?;
    }
    let tmp = path.with_extension("service.new");
    std::fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o644)
        .open(&tmp)
        .and_then(|mut f| {
            f.write_all(content.as_bytes())?;
            f.sync_all()
        })
        .and_then(|()| std::fs::rename(&tmp, path))
        .map_err(|e| format!("write {}: {e}", path.display()))
}

/// Testable core of [`converge_zram_swap`].
///
/// A unit Orbit did not write is never rewritten, enabled or restarted. Orbit's unit, or a shell unit an earlier agent
/// wrote, gets the executable refreshed to the running agent first; a shell unit is then replaced by Orbit's unit with
/// the same size. Active swap is never restarted.
pub fn converge_zram_swap_with(
    paths: &ZramSwapPaths<'_>,
    nested: bool,
    zram_available: impl Fn() -> bool,
    units: &impl ZramUnitControl,
) -> Result<bool, String> {
    use super::zram_unit::{Unit, classify, render};
    if nested {
        return Ok(false);
    }
    let swap_active = has_active_swap(paths.swaps);
    let content = match std::fs::read_to_string(paths.unit) {
        Ok(content) => Some(content),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
        Err(e) => return Err(format!("read {}: {e}", paths.unit.display())),
    };
    let Some(content) = content else {
        if swap_active {
            tracing::info!("skipping zram-swap.service provisioning: host already has active swap");
            return Ok(false);
        }
        if !zram_available() {
            tracing::warn!(
                "skipping zram-swap.service provisioning: zram kernel module is unavailable"
            );
            return Ok(false);
        }
        let meminfo = std::fs::read_to_string(paths.meminfo)
            .map_err(|e| format!("read {}: {e}", paths.meminfo.display()))?;
        let size_bytes = zram_swap_size_bytes(&meminfo)?;
        paths.helper.publish(paths.running, paths.owner)?;
        write_unit_file(paths.unit, &render(&paths.helper.path, size_bytes))?;
        units.activate(true)?;
        return Ok(true);
    };
    let unit = classify(&content, &paths.helper.path);
    if unit == Unit::Foreign {
        tracing::warn!(
            unit = %paths.unit.display(),
            "leaving zram-swap.service alone: Orbit did not write it"
        );
        return Ok(false);
    }
    if !swap_active && !zram_available() {
        tracing::warn!("skipping zram-swap.service activation: zram kernel module is unavailable");
        return Ok(false);
    }
    let mut changed = paths.helper.publish(paths.running, paths.owner)?;
    let mut reload = false;
    if let Unit::Legacy(size_bytes) = unit {
        write_unit_file(paths.unit, &render(&paths.helper.path, size_bytes))?;
        changed = true;
        reload = true;
    }
    if swap_active {
        // Active swap is never restarted; a replaced unit file only needs systemd to read it again.
        if reload {
            units.reload()?;
        }
        if !units.is_enabled() {
            units.enable()?;
            changed = true;
        }
    } else {
        units.activate(reload)?;
        changed = true;
    }
    Ok(changed)
}

/// Whether `pool` is already this prefix's ZFS Incus pool on `dataset`.
fn is_owned_zfs_pool(pool: &orbit_incus::PoolRead, owner_key: &str, dataset: &str) -> bool {
    pool.driver == "zfs"
        && pool.config.get(owner_key).map(String::as_str) == Some("true")
        && (pool.config.get("source").map(String::as_str) == Some(dataset)
            || pool.config.get("zfs.pool_name").map(String::as_str) == Some(dataset))
}

/// Verifies the kernel supports `btrfs` (`/proc/filesystems`), loading the `btrfs` module when
/// needed.
fn ensure_btrfs_available() -> Result<(), String> {
    let has_btrfs = || {
        std::fs::read_to_string("/proc/filesystems")
            .ok()
            .is_some_and(|fs| {
                fs.lines()
                    .any(|line| line.split_whitespace().any(|tok| tok == "btrfs"))
            })
    };
    if has_btrfs() {
        return Ok(());
    }
    let out = host_command("modprobe", &["btrfs"])
        .map_err(|e| format!("instance.host_unavailable: cannot load btrfs module: {e}"))?;
    if out.success() && has_btrfs() {
        return Ok(());
    }
    let stderr = String::from_utf8_lossy(&out.stderr);
    Err(format!(
        "instance.host_unavailable: btrfs kernel support is unavailable: {}",
        orbit_redact::redact_tail(&stderr, 3)
    ))
}

/// Injectable host probes for [`converge_pool_with`].
pub struct PoolProbes<'a> {
    pub filesystem: &'a dyn Fn(&str) -> Option<String>,
    pub zfs_exists: &'a dyn Fn(&str) -> Result<bool, String>,
    pub btrfs_ready: &'a dyn Fn() -> Result<(), String>,
    pub host_free: &'a dyn Fn(&Path) -> Result<u64, String>,
    pub file_allocated: &'a dyn Fn(&Path) -> Result<u64, String>,
}

/// Reads the pool, enforces [`pool_order`] (including the pre-existing ZFS dataset guard), converges
/// the pool through `orbit-incus`, and reads back the resulting pool.
pub fn converge_pool(
    host: &Host,
    socket: Option<&str>,
    nested: bool,
    filesystem: impl Fn(&str) -> Option<String>,
    zfs_exists: impl Fn(&str) -> Result<bool, String>,
) -> Result<(u32, orbit_incus::PoolRead), String> {
    converge_pool_with(
        host,
        socket,
        nested,
        PoolProbes {
            filesystem: &filesystem,
            zfs_exists: &zfs_exists,
            btrfs_ready: &ensure_btrfs_available,
            host_free: &crate::executor::storage::host_available_bytes,
            file_allocated: &crate::executor::storage::file_allocated_bytes,
        },
    )
}

/// Testable core of [`converge_pool`] with injectable host probes.
pub fn converge_pool_with(
    host: &Host,
    socket: Option<&str>,
    nested: bool,
    probes: PoolProbes<'_>,
) -> Result<(u32, orbit_incus::PoolRead), String> {
    let incus = |f: orbit_incus::Failure| format!("{}: {}", f.code, f.detail);
    let read_req = PoolQuery {
        pool: host.pool.clone(),
        timeout_ms: 30_000,
        socket: socket.map(str::to_owned),
    };
    let existing = match orbit_incus::pool_read(&read_req) {
        Ok(pool) => Some(pool),
        Err(f) if f.code == "incus.pool_missing" => None,
        Err(f) => return Err(incus(f)),
    };
    let mut order = pool_order(
        host,
        existing.as_ref(),
        nested,
        probes.filesystem,
        probes.zfs_exists,
    )?;
    if existing.is_none() && !nested && order.driver == "btrfs" {
        (probes.btrfs_ready)()?;
        let target_bytes = host
            .release_pool_size
            .unwrap_or(orbit_proto::role_settings::DEFAULT_RELEASE_POOL_SIZE_BYTES);
        let image_path =
            Path::new(crate::executor::storage::INCUS_DISKS_DIR).join(format!("{}.img", host.pool));
        crate::executor::storage::ensure_host_space_for_pool(
            &host.pool,
            &image_path,
            target_bytes,
            0,
            probes.host_free,
        )
        .map_err(|err| err.to_string())?;
    }
    order.socket = socket.map(str::to_owned);
    let mut changes = orbit_incus::pool_ensure(&order).map_err(|f| match f.code {
        "incus.pool_driver_unsupported" => format!(
            "instance.pool_driver_unsupported: pool {} must use zfs or btrfs",
            host.pool
        ),
        _ => incus(f),
    })?;
    if let Some(pool) = &existing
        && !host.isolated
        && !nested
        && host.zfs_parent_dataset.is_none()
        && let Some(target_bytes) = host.release_pool_size
        && crate::executor::storage::is_file_backed_btrfs(&host.pool, pool)
        && let Some(current_bytes) = pool
            .config
            .get("size")
            .and_then(|s| orbit_incus::parse_pool_size(s))
    {
        if target_bytes > current_bytes {
            crate::executor::storage::expand_btrfs_pool_with(
                socket,
                &host.pool,
                target_bytes,
                probes.host_free,
                probes.file_allocated,
            )
            .map_err(|err| err.to_string())?;
            changes += 1;
        } else if target_bytes < current_bytes {
            tracing::info!(
                pool = %host.pool,
                current_bytes,
                configured_bytes = target_bytes,
                "keeping existing btrfs pool size: shrinking is not supported"
            );
        }
    }
    let pool_now = orbit_incus::pool_read(&read_req).map_err(incus)?;
    Ok((changes, pool_now))
}

/// The `incus.pool.ensure` order for the host's pool:
/// - A pool that is there needs nothing made (`pool_ensure` only checks its driver is `zfs` or `btrfs`),
///   except:
///   - when `zfs_parent_dataset` is configured and `<parent>/<pool>` already exists without
///     belonging to this prefix's Incus pool, which fails closed;
///   - on a non-nested `app-prod` node without `zfs_parent_dataset`, an existing `zfs` pool fails
///     non-destructively with `instance.pool_driver_unsupported` so Btrfs is enforced once
///     `zfs_parent_dataset` is cleared.
/// - A missing pool on a node with [`Host::zfs_parent_dataset`] creates a ZFS Incus pool on
///   `<parent>/<pool>` tagged with [`Host::pool_owner`], after checking that `<parent>` exists and
///   `<parent>/<pool>` does NOT already exist (failing closed so role removal never deletes a
///   pre-existing dataset).
/// - A missing pool on a non-nested `app-prod` node without `zfs_parent_dataset` creates an
///   Incus-managed file-backed `btrfs` pool (`size` from [`Host::release_pool_size`], defaulting
///   to 5 GiB) tagged with [`Host::pool_owner`].
/// - A missing pool on a nested node without `zfs_parent_dataset` goes in [`Host::nested_source`]
///   with the `btrfs` driver (root only, others may pass through, as Incus's own pool folder),
///   which must lie on btrfs (`8cdd193`).
/// - A missing pool on a real `app-dev` node without `zfs_parent_dataset` refuses with
///   `instance.host_unavailable`.
pub fn pool_order(
    host: &Host,
    existing: Option<&orbit_incus::PoolRead>,
    nested: bool,
    filesystem: impl Fn(&str) -> Option<String>,
    zfs_exists: impl Fn(&str) -> Result<bool, String>,
) -> Result<PoolRequest, String> {
    let request_source = |driver: &str, source: String| PoolRequest {
        pool: host.pool.clone(),
        driver: driver.into(),
        source: Some(source),
        size: None,
        config: BTreeMap::from([(host.pool_owner.clone(), "true".into())]),
        timeout_ms: 60_000,
        socket: None,
    };
    let request_file_btrfs = || {
        let size_bytes = host
            .release_pool_size
            .unwrap_or(orbit_proto::role_settings::DEFAULT_RELEASE_POOL_SIZE_BYTES);
        PoolRequest {
            pool: host.pool.clone(),
            driver: "btrfs".into(),
            source: None,
            size: Some(orbit_incus::format_pool_size(size_bytes)),
            config: BTreeMap::from([(host.pool_owner.clone(), "true".into())]),
            timeout_ms: 60_000,
            socket: None,
        }
    };
    let btrfs_order = || request_source("btrfs", format!("{}/pool", host.nested_source));
    if let Some(pool) = existing {
        return match &host.zfs_parent_dataset {
            Some(parent) => {
                let dataset = format!("{parent}/{}", host.pool);
                if matches!(pool.driver.as_str(), "zfs" | "btrfs")
                    && !is_owned_zfs_pool(pool, &host.pool_owner, &dataset)
                    && zfs_exists(&dataset)?
                {
                    return Err(format!(
                        "instance.host_unavailable: ZFS dataset {dataset} already exists and is not Incus pool {} owned by {}",
                        host.pool, host.pool_owner
                    ));
                }
                Ok(request_source("zfs", dataset))
            }
            None => {
                if !host.isolated && !nested {
                    if pool.driver == "zfs" {
                        return Err(format!(
                            "instance.pool_driver_unsupported: pool {} uses zfs, but app-prod \
                             requires btrfs when zfs_parent_dataset is unset (migrate the pool \
                             to btrfs or set zfs_parent_dataset)",
                            host.pool
                        ));
                    }
                    return Ok(request_file_btrfs());
                }
                Ok(btrfs_order())
            }
        };
    }
    if let Some(parent) = &host.zfs_parent_dataset {
        if !zfs_exists(parent)? {
            return Err(format!(
                "instance.host_unavailable: ZFS parent dataset {parent} does not exist for pool {}",
                host.pool
            ));
        }
        let dataset = format!("{parent}/{}", host.pool);
        if zfs_exists(&dataset)? {
            return Err(format!(
                "instance.host_unavailable: ZFS dataset {dataset} already exists and is not Incus pool {} owned by {}",
                host.pool, host.pool_owner
            ));
        }
        return Ok(request_source("zfs", dataset));
    }
    if !nested {
        if !host.isolated {
            return Ok(request_file_btrfs());
        }
        return Err(format!(
            "instance.host_unavailable: the node has no Incus pool {} and no zfs_parent_dataset setting; \
             set zfs_parent_dataset on the node or create the pool on its own ZFS dataset first: \
             incus storage create {} zfs source=<zpool>/{}",
            host.pool, host.pool, host.pool
        ));
    }
    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o711)
        .create(&host.nested_source)
        .map_err(|e| {
            format!(
                "instance.host_unavailable: cannot make the pool folder {}: {e}",
                host.nested_source
            )
        })?;
    match filesystem(&host.nested_source).as_deref() {
        Some("btrfs") => Ok(btrfs_order()),
        other => Err(format!(
            "instance.host_unavailable: the pool folder {} must lie on btrfs, not {}",
            host.nested_source,
            other.unwrap_or("an unreadable filesystem")
        )),
    }
}

/// Whether `dataset` exists according to `zfs list -H -o name -- <dataset>`. Fails closed on
/// unexpected errors so a broken or unreadable `zfs` invocation is never mistaken for absence.
fn zfs_dataset_exists(dataset: &str) -> Result<bool, String> {
    let out = host_command("zfs", &["list", "-H", "-o", "name", "--", dataset]).map_err(|e| {
        format!("instance.host_unavailable: cannot check ZFS dataset {dataset}: {e}")
    })?;
    if out.success() {
        return Ok(true);
    }
    let stderr = String::from_utf8_lossy(&out.stderr);
    let lower = stderr.to_ascii_lowercase();
    if lower.contains("dataset does not exist") || lower.contains("no such pool") {
        return Ok(false);
    }
    Err(format!(
        "instance.host_unavailable: cannot check ZFS dataset {dataset}: {}",
        orbit_redact::redact_tail(&stderr, 3)
    ))
}

/// The type of the filesystem at `path`, as `stat -f` names it.
fn filesystem(path: &str) -> Option<String> {
    let out = host_command("stat", &["-f", "-c", "%T", "--", path]).ok()?;
    out.success().then(|| out.stdout_lossy().trim().to_owned())
}

/// One short host command's bound: `systemctl restart` may wait out a unit's stop timeout (90 s by default).
const HOST_COMMAND_LIMIT: std::time::Duration = std::time::Duration::from_secs(150);

/// Runs one host command through `orbit-command`: a process group killed whole at [`HOST_COMMAND_LIMIT`], and capped
/// output.
fn host_command(
    program: &str,
    args: &[&str],
) -> Result<orbit_command::Output, orbit_command::Error> {
    let mut command = orbit_command::BoundedCommand::new(program, HOST_COMMAND_LIMIT);
    command.args(args);
    command.run()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::executor::roles::tests::settings;

    const DEV: Toolset = Toolset::Development { sccache: false };
    const CACHED: Toolset = Toolset::Development { sccache: true };

    #[test]
    fn names_follow_orbit_with_the_prefix() {
        let s = settings("orbit");
        assert_eq!(project(&s, Flavor::Development), "orbit-instances");
        assert_eq!(pool(&s, Flavor::Development), "orbit-instances");
        assert_eq!(project(&s, Flavor::Production), "orbit-releases");
        assert_eq!(bridge(&s), "orbitinst0");
        assert_eq!(image(&s), "orbit-instance");
        let s = settings("orbit-alt");
        assert_eq!(bridge(&s), "orbitaltinst0");
        assert!(bridge(&settings("a-very-long-prefix-name")).len() <= 15);
        assert_eq!(
            nested_pool_source(&s, Flavor::Development),
            "/var/lib/orbit-alt/instance-pool"
        );
        assert_eq!(
            nested_pool_source(&s, Flavor::Production),
            "/var/lib/orbit-alt/release-pool"
        );
    }

    #[test]
    fn a_login_shell_names_each_runtime_folder_once() {
        let dirs = "/opt/r/php/8.5/bin:/opt/r/bin";
        let (_, profile) = &runtime_env_files(
            "orbit",
            dirs,
            "/vp",
            None,
            false,
            DEV,
            LinuxArchitecture::X86_64,
        )[1];
        let login = |path: &str, times: usize| {
            let script = format!(
                "PATH='{path}'\n{}printf %s \"$PATH\"",
                profile.repeat(times)
            );
            let out = std::process::Command::new("/bin/sh")
                .args(["-c", &script])
                .output()
                .unwrap();
            assert!(out.status.success(), "{out:?}");
            String::from_utf8(out.stdout).unwrap()
        };
        // From a bare PATH, and again from a shell that already holds them, as a nested login shell does.
        assert_eq!(login("/usr/bin:/bin", 2), format!("{dirs}:/usr/bin:/bin"));
        // One runtime folder already there, behind the system's: it moves to the front, named once.
        assert_eq!(
            login("/usr/bin:/opt/r/bin:/bin", 1),
            format!("{dirs}:/usr/bin:/bin")
        );
        // An empty PATH leaves no trailing empty entry, which would mean the working folder.
        assert_eq!(login("", 1), dirs);
    }

    /// A development container's units and login shells name the runtime folder's pinned `nats-server` for the live
    /// NATS tests, inside the shared programs its runtime records; a production container gets no such variable.
    #[test]
    fn development_containers_name_the_runtime_nats_server_for_live_tests() {
        let s = settings("orbit");
        let selected = Runtime::Selected(Selection {
            php: Some("8.5".into()),
            bun: None,
        });
        for (rt, nats) in [
            (
                Runtime::Legacy,
                "/opt/orbit-runtime/current/bin/nats-server",
            ),
            (selected, "/opt/orbit-runtime/bin/nats-server"),
        ] {
            let dirs = runtime_dirs(&s, &rt).join(":");
            let [(_, systemd), (_, profile)] = runtime_env_files(
                "orbit",
                &dirs,
                "/vp",
                None,
                false,
                DEV,
                LinuxArchitecture::X86_64,
            );
            let assignment = format!(" ORBIT_TEST_NATS_SERVER={nats}");
            assert!(systemd.contains(&assignment), "{systemd}");
            assert!(profile.contains(&assignment), "{profile}");
            let out = std::process::Command::new("/bin/sh")
                .args([
                    "-c",
                    &format!("{profile}printf %s \"$ORBIT_TEST_NATS_SERVER\""),
                ])
                .env_clear()
                .output()
                .unwrap();
            assert_eq!(String::from_utf8(out.stdout).unwrap(), nats);
            for (_, text) in runtime_env_files(
                "orbit",
                &dirs,
                "/vp",
                None,
                false,
                Toolset::Production,
                LinuxArchitecture::X86_64,
            ) {
                assert!(!text.contains(TEST_NATS_SERVER_ENV), "{text}");
            }
        }
    }

    /// A development container's units and login shells name the runtime folder's pinned `chrome-headless-shell` for the
    /// overlay browser tests, whatever runtime it records; a production container gets no such variable.
    #[test]
    fn development_containers_name_the_runtime_chrome_headless_shell_for_overlay_tests() {
        let s = settings("orbit");
        let chrome = "/opt/orbit-runtime/chrome-headless-shell/current/chrome-headless-shell";
        let selected = Runtime::Selected(Selection {
            php: Some("8.5".into()),
            bun: None,
        });
        for rt in [Runtime::Legacy, selected] {
            let dirs = runtime_dirs(&s, &rt).join(":");
            let [(_, systemd), (_, profile)] = runtime_env_files(
                "orbit",
                &dirs,
                "/vp",
                None,
                false,
                DEV,
                LinuxArchitecture::X86_64,
            );
            let assignment = format!(" CONN_OVERLAY_TEST_CHROME={chrome}");
            assert!(systemd.contains(&assignment), "{systemd}");
            assert!(profile.contains(&assignment), "{profile}");
            let out = std::process::Command::new("/bin/sh")
                .args([
                    "-c",
                    &format!("{profile}printf %s \"$CONN_OVERLAY_TEST_CHROME\""),
                ])
                .env_clear()
                .output()
                .unwrap();
            assert_eq!(String::from_utf8(out.stdout).unwrap(), chrome);
            for (_, text) in runtime_env_files(
                "orbit",
                &dirs,
                "/vp",
                None,
                false,
                Toolset::Production,
                LinuxArchitecture::X86_64,
            ) {
                assert!(!text.contains(OVERLAY_TEST_CHROME_ENV), "{text}");
            }
        }
    }

    /// A container frozen through a converge that changed its runtime environment gets it on the refresh its wake runs:
    /// every file that differs is written once, a running container's systemd manager reloads once for the changed
    /// `DefaultEnvironment`, and a refresh with nothing new writes and reloads nothing.
    #[test]
    fn a_runtime_env_refresh_writes_what_changed_and_reloads_a_running_manager_once() {
        let s = settings("orbit");
        let proxy = "http://10.253.0.1:3128";
        let files = || node_bound_files(&s, &Runtime::Legacy, proxy, false, DEV);
        // What the container held before the converge: the same files without the live NATS tests' variable.
        let mut held: BTreeMap<String, Vec<u8>> = files()
            .into_iter()
            .map(|(path, content)| {
                let old = content.replace(
                    " ORBIT_TEST_NATS_SERVER=/opt/orbit-runtime/current/bin/nats-server",
                    "",
                );
                (path, old.into_bytes())
            })
            .collect();
        let mut refresh = |running: bool| {
            let mut written = Vec::new();
            let mut reloads = 0;
            let changed = push_runtime_env_with(
                files(),
                running,
                |path, content| {
                    let differs = held.get(path).map(Vec::as_slice) != Some(content);
                    if differs {
                        held.insert(path.to_owned(), content.to_vec());
                        written.push(path.to_owned());
                    }
                    Ok(differs)
                },
                || reloads += 1,
            )
            .unwrap();
            (changed, written, reloads)
        };
        assert_eq!(
            refresh(true),
            (
                true,
                vec![
                    "/etc/systemd/system.conf.d/90-orbit-runtime.conf".to_owned(),
                    "/etc/profile.d/90-orbit-runtime.sh".to_owned(),
                ],
                1
            )
        );
        assert_eq!(refresh(true), (false, Vec::new(), 0));
        assert!(
            String::from_utf8_lossy(&held["/etc/profile.d/90-orbit-runtime.sh"])
                .contains("ORBIT_TEST_NATS_SERVER=/opt/orbit-runtime/current/bin/nats-server")
        );
    }

    #[test]
    fn development_runtime_env_exports_cargo_parity_and_sources_from_bashrc() {
        let s = settings("orbit");
        let dev = recipe(&s, Flavor::Development);
        let prod = recipe(&s, Flavor::Production);
        let expected_line = "if [ -r /etc/profile.d/90-orbit-runtime.sh ]; then . /etc/profile.d/90-orbit-runtime.sh; fi";
        assert!(dev.contains(&GuestStep::Line {
            path: "/etc/bash.bashrc".into(),
            line: expected_line.into(),
        }));
        assert!(!prod.iter().any(|step| matches!(
            step,
            GuestStep::Line { path, .. } if path == "/etc/bash.bashrc"
        )));

        let [(_, systemd), (_, profile)] = runtime_env_files(
            "orbit",
            "/opt/orbit-runtime/php/8.5/bin:/opt/orbit-runtime/bin",
            "/var/lib/orbit/vite-plus-home",
            None,
            false,
            DEV,
            LinuxArchitecture::X86_64,
        );
        let expected_rustflags = "-C link-arg=-fuse-ld=mold -C link-arg=-B/opt/orbit-runtime/bin";
        assert!(
            systemd.contains(&format!(
                "CARGO_INCREMENTAL=0 \"CARGO_TARGET_X86_64_UNKNOWN_LINUX_GNU_RUSTFLAGS={expected_rustflags}\""
            )),
            "{systemd}"
        );
        assert!(
            profile.contains(&format!(
                "CARGO_INCREMENTAL=0 CARGO_TARGET_X86_64_UNKNOWN_LINUX_GNU_RUSTFLAGS='{expected_rustflags}'"
            )),
            "{profile}"
        );
        assert!(!systemd.contains("LIBSQLITE3_FLAGS") && !profile.contains("LIBSQLITE3_FLAGS"));

        // Sourcing the profile once (non-login interactive bash) or twice (login interactive bash via
        // /etc/bash.bashrc + /etc/profile.d) produces the same deduplicated PATH and exact env values.
        let out = std::process::Command::new("sh")
            .args([
                "-eu",
                "-c",
                &format!(
                    "{profile}\n{profile}\nprintf '%s|%s|%s|%s' \"$PATH\" \"$ORBIT_TEST_NATS_SERVER\" \"$CARGO_INCREMENTAL\" \"$CARGO_TARGET_X86_64_UNKNOWN_LINUX_GNU_RUSTFLAGS\""
                ),
            ])
            .env_clear()
            .env("PATH", "/usr/bin:/bin")
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert_eq!(
            String::from_utf8(out.stdout).unwrap(),
            format!(
                "/opt/orbit-runtime/php/8.5/bin:/opt/orbit-runtime/bin:/usr/bin:/bin|/opt/orbit-runtime/bin/nats-server|0|{expected_rustflags}"
            )
        );
    }

    const SCCACHE_NAMES: [&str; 5] = [
        "RUSTC_WRAPPER",
        "SCCACHE_WEBDAV_ENDPOINT",
        "SCCACHE_WEBDAV_DISABLE_CREATE_DIR",
        "SCCACHE_SKIP_CACHE_CHECK",
        "SCCACHE_SERVER_UDS",
    ];

    /// The five variables of the node's compiler cache are there together or not at all.
    #[test]
    fn only_a_development_container_with_a_proxy_builds_through_the_compiler_cache() {
        let s = settings("orbit-alt");
        let dirs = runtime_dirs(&s, &Runtime::Legacy).join(":");
        let render = |proxy, toolset| {
            runtime_env_files(
                "orbit-alt",
                &dirs,
                "/vp",
                proxy,
                false,
                toolset,
                LinuxArchitecture::X86_64,
            )
            .map(|(_, text)| text)
        };
        let proxy = Some("http://10.253.2.1:3128");
        let [systemd, profile] = render(proxy, CACHED);
        assert!(
            systemd.ends_with(
                " RUSTC_WRAPPER=/opt/orbit-alt-runtime/bin/sccache \
                 SCCACHE_WEBDAV_ENDPOINT=http://10.253.2.1:8319/sccache \
                 SCCACHE_WEBDAV_DISABLE_CREATE_DIR=true SCCACHE_SKIP_CACHE_CHECK=true \
                 SCCACHE_SERVER_UDS=/run/user/2750/orbit-alt-sccache.sock\n"
            ),
            "{systemd}"
        );
        for (proxy, toolset) in [
            (proxy, DEV),
            (proxy, Toolset::Production),
            (None, CACHED),
            (Some("http://user:pass@10.253.2.1:3128"), CACHED),
        ] {
            for text in render(proxy, toolset) {
                for name in SCCACHE_NAMES {
                    assert!(!text.contains(name), "{proxy:?} {toolset:?}: {text}");
                }
            }
        }
        // The project's profile does not carry them: they come and go with these files alone.
        let Some(Step::InstanceHost(host)) = install(&s, Flavor::Development)
            .into_iter()
            .find(|step| matches!(step, Step::InstanceHost(_)))
        else {
            panic!("no instance host");
        };
        let shared = super::profile(&host, proxy, true);
        assert!(!format!("{shared:?}").contains("SCCACHE"));

        // A shell gets its own user's socket, and nothing when that user has no folder for one.
        let folder = tempfile::tempdir().unwrap();
        let shell = |profile: &str| {
            let print: String = SCCACHE_NAMES
                .iter()
                .map(|name| format!("printf '%s|' \"${{{name}-unset}}\"\n"))
                .collect();
            let out = std::process::Command::new("sh")
                .args(["-eu", "-c", &format!("{profile}{profile}{print}")])
                .env_clear()
                .env("PATH", "/usr/bin:/bin")
                .env("HOME", "/elsewhere")
                .env("RUSTC_WRAPPER", "/opt/orbit-alt-runtime/bin/sccache")
                .env(
                    "SCCACHE_SERVER_UDS",
                    "/run/user/2750/orbit-alt-sccache.sock",
                )
                .output()
                .unwrap();
            assert!(out.status.success(), "{out:?}");
            String::from_utf8(out.stdout).unwrap()
        };
        let run = folder.path().display().to_string();
        let id = String::from_utf8(
            std::process::Command::new("id")
                .arg("-u")
                .output()
                .unwrap()
                .stdout,
        )
        .unwrap();
        let id = id.trim();
        std::fs::create_dir(folder.path().join(id)).unwrap();
        assert!(profile.contains("/run/user/$(id -u)"), "{profile}");
        assert_eq!(
            shell(&profile.replace("/run/user/", &format!("{run}/"))),
            format!(
                "/opt/orbit-alt-runtime/bin/sccache|http://10.253.2.1:8319/sccache|true|true|{run}/{id}/orbit-alt-sccache.sock|"
            )
        );
        assert_eq!(
            shell(&profile.replace("/run/user/", &format!("{run}/missing/"))),
            "unset|unset|unset|unset|unset|"
        );
    }

    #[test]
    fn a_runtime_folder_from_before_sccache_gives_no_compiler_cache() {
        let root = tempfile::tempdir().unwrap();
        let toolset = |flavor| Toolset::of(root.path().to_str().unwrap(), flavor);
        assert_eq!(toolset(Flavor::Development), DEV);
        std::fs::create_dir(root.path().join("bin")).unwrap();
        std::fs::write(root.path().join("bin/sccache"), "").unwrap();
        assert_eq!(toolset(Flavor::Development), CACHED);
        assert_eq!(toolset(Flavor::Production), Toolset::Production);
    }

    const PRODUCTION_IDENTITY: &str =
        "7e9ec5c1e85b51badfa9bbbc6c025c6849f3b9c4274553b334ee09c60ead45eb";

    #[test]
    fn a_production_image_recipe_is_what_it_was() {
        // Computed from the production recipe before development images gained their tools and login PATH.
        let prod = recipe(&settings("orbit"), Flavor::Production);
        assert_eq!(
            super::super::instance_image::recipe_identity("stock", &prod),
            PRODUCTION_IDENTITY
        );
        let profile = recipe_text(&prod);
        assert!(
            profile.contains(
                "export PATH=/opt/orbit-runtime/current/php/8.5/bin:/opt/orbit-runtime/current/bin:$PATH "
            ),
            "{profile}"
        );
    }

    #[test]
    fn development_bakes_and_runs_gh_and_changes_the_recipe_identity() {
        let build = ImageBuild::from_settings(&settings("orbit"), Flavor::Development);
        let mut old = build.recipe(PLAN_PROXY, true);
        let GuestStep::Run { argv, .. } = &mut old[0] else {
            panic!("apt install")
        };
        assert!(argv.iter().any(|arg| arg == "gh"));
        argv.retain(|arg| arg != "gh");
        assert_eq!(old.remove(1), GuestStep::run(&["/usr/bin/gh", "--version"]));
        assert_ne!(
            build.recipe_digest,
            instance_image::recipe_identity(&build.stock, &old)
        );
    }

    #[test]
    fn both_app_roles_install_zstd_before_the_host_and_image() {
        for flavor in [Flavor::Development, Flavor::Production] {
            let steps = install(&settings("orbit"), flavor);
            let [before @ .., Step::InstanceHost(_), Step::InstanceImage(_)] = steps.as_slice()
            else {
                panic!("expected host then image");
            };
            assert!(
                before
                    .iter()
                    .any(|step| matches!(step, Step::Packages(packages)
                if packages.iter().any(|name| name == "zstd")))
            );
        }
    }

    #[test]
    fn both_app_roles_remove_the_prefixed_legacy_apt_pin_right_before_incus() {
        for (prefix, pin) in [
            ("orbit", "/etc/apt/preferences.d/orbit-incus"),
            ("alt", "/etc/apt/preferences.d/alt-incus"),
        ] {
            for flavor in [Flavor::Development, Flavor::Production] {
                let steps = install(&settings(prefix), flavor);
                let incus = steps
                    .iter()
                    .position(|step| matches!(step, Step::IncusInstall { .. }))
                    .expect("Incus install");
                assert_eq!(steps[incus - 1], Step::Remove { path: pin.into() });
                let removed: Vec<_> = steps
                    .iter()
                    .filter_map(|step| match step {
                        Step::Remove { path } if path.starts_with("/etc/apt/") => Some(path),
                        _ => None,
                    })
                    .collect();
                assert_eq!(removed, [pin]);
            }
        }
    }

    #[test]
    fn a_stale_legacy_apt_pin_drifts_until_removed_and_leaves_its_neighbors() {
        use crate::executor::roles::{Run, check};
        let dir = tempfile::tempdir().unwrap();
        let name = legacy_incus_apt_pin(&settings("alt"));
        let pin = dir.path().join(Path::new(&name).file_name().unwrap());
        let neighbor = dir.path().join("orbit-incus");
        std::fs::write(&pin, "Package: incus\n").unwrap();
        std::fs::write(&neighbor, "Package: incus\n").unwrap();
        let steps = [Step::Remove {
            path: pin.to_str().unwrap().to_owned(),
        }];
        let drift = || check::drift(&steps, &check::Facts::default());
        assert_eq!(drift().len(), 1);
        for changed in [true, false] {
            let report = Run::default().steps(&steps).unwrap();
            assert_eq!(report[0]["changed"], changed);
            assert!(drift().is_empty());
        }
        assert!(!pin.exists() && neighbor.exists());
    }

    #[test]
    fn only_a_development_image_adds_the_dev_tools_and_masks_automatic_upgrades() {
        let s = settings("orbit");
        let dev = recipe_text(&recipe(&s, Flavor::Development));
        let install = dev.lines().next().unwrap();
        for package in IMAGE_PACKAGES.iter().chain(&DEV_PACKAGES) {
            assert!(install.split(' ').any(|word| word == *package), "{install}");
        }
        assert!(dev.contains("link /usr/local/bin/fd -> /usr/bin/fdfind\n"));
        for unit in UNATTENDED_UNITS {
            assert!(
                dev.contains(&format!("link /etc/systemd/system/{unit} -> /dev/null\n")),
                "{unit}"
            );
        }
        let prod = recipe_text(&recipe(&s, Flavor::Production));
        assert!(
            !prod.contains("ripgrep") && !prod.contains("python3") && !prod.contains("/dev/null\n"),
            "{prod}"
        );
    }

    #[test]
    fn containers_find_the_runtime_php_first() {
        let s = settings("orbit-alt");
        // Until a container records its own selection it runs the default PHP minor through `current/...`.
        assert_eq!(
            path(&s),
            "/opt/orbit-alt-runtime/current/php/8.5/bin:/opt/orbit-alt-runtime/current/bin:/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin"
        );
        let p = recipe_text(&recipe(&s, Flavor::Development));
        assert!(p.contains(
            "DefaultEnvironment=PATH=/opt/orbit-alt-runtime/current/php/8.5/bin:/opt/orbit-alt-runtime/current/bin:"
        ));
        assert!(p.contains(
            "PATH=/opt/orbit-alt-runtime/current/php/8.5/bin:/opt/orbit-alt-runtime/current/bin${_orbit_path:+:$_orbit_path}\nunset _orbit_rest _orbit_path _orbit_dir\nexport PATH=$PATH VP_HOME="
        ), "{p}");
        assert!(p.contains("dir /srv/workspace 2750:33 2770\nrun setfacl -m g:www-data:rwX -m d:u::rwX,d:g::rwX,d:g:www-data:rwX,d:o::--- /srv/workspace\n"), "{p}");
        assert!(p.contains(
            "file /etc/sudoers.d/orbit-alt-agent 0:0 440\nagent ALL=(ALL) NOPASSWD:ALL\n"
        ));
        assert!(p.contains("VP_HOME=/var/lib/orbit-alt/vite-plus-home VP_NO_UPDATE_CHECK=1"));
        // The Vite+ home's folders come after its ACL, so they inherit its defaults.
        let home = "/var/lib/orbit-alt/vite-plus-home";
        let acl = p
            .find(&format!("run setfacl -m g:www-data:rwX -m d:u::rwX,d:g::rwX,d:g:www-data:rwX,d:o::--- {home}\n"))
            .expect("the Vite+ home's ACL");
        for dir in ["cache", "js_runtime", "js_runtime/node"] {
            let at = p
                .find(&format!("dir {home}/{dir} 2750:33 2770\n"))
                .expect(dir);
            assert!(acl < at, "{dir}");
        }
        assert!(p.contains(&format!(
            "link {home}/js_runtime/node/{0} -> /opt/orbit-alt-runtime/current/vite-plus-home/js_runtime/node/{0}\n",
            pins::NODE_VERSION
        )));
        // The parts vp reads; `cache`, `package_manager`, and `js_runtime/node` stay writable in the container.
        for part in ["bin", "current", pins::VITE_PLUS_VERSION, "config.json"] {
            assert!(p.contains(&format!(
                "link {home}/{part} -> /opt/orbit-alt-runtime/current/vite-plus-home/{part}\n"
            )));
        }
        assert!(!p.contains("/etc/apt/apt.conf.d/90orbit-alt-egress"));
    }

    #[test]
    fn the_image_recipe_writes_apt_egress_proxy_config_when_proxied() {
        let mut s = settings("orbit");
        s.instance_proxy = Some("http://10.253.0.1:3128".into());
        let r = recipe(&s, Flavor::Development);
        assert_eq!(
            recipe_files(&r)["/etc/apt/apt.conf.d/90orbit-egress"],
            (
                orbit_incus::FileOwner { uid: 0, gid: 0, mode: 0o644 },
                "// Managed by Orbit.\nAcquire::http::Proxy \"http://10.253.0.1:3128\";\nAcquire::https::Proxy \"http://10.253.0.1:3128\";\n".to_owned()
            )
        );
        let p = recipe_text(&r);
        assert!(p.contains("HTTP_PROXY=http://10.253.0.1:3128 HTTPS_PROXY=http://10.253.0.1:3128"));
        assert!(p.contains("NO_PROXY=localhost,127.0.0.1,::1,10.253.0.1,.orbit,.test,.prod"));
        assert!(p.contains("no_proxy=localhost,127.0.0.1,::1,10.253.0.1,.orbit,.test,.prod"));
        assert!(p.contains("NODE_USE_ENV_PROXY=1"));

        // A non-plain proxy (credentials, path, shell chars) is ignored.
        s.instance_proxy = Some("http://user:secret@10.253.0.1:3128".into());
        let bad = recipe_text(&recipe(&s, Flavor::Development));
        assert!(!bad.contains("Acquire::http::Proxy"), "{bad}");
        assert!(!bad.contains("secret"), "{bad}");
    }

    /// The files a transfer rewrites are exactly what the image recipe writes for the same proxy,
    /// both with shared package cache enabled (idmapped-capable dev node) and disabled (nested/unsupported node).
    #[test]
    fn node_bound_files_match_what_the_image_writes() {
        let mut s = settings("orbit-alt");
        let proxy = "http://10.253.0.1:3128";
        s.instance_proxy = Some(proxy.into());
        for pkg_cache in [true, false] {
            let dir = std::env::temp_dir().join(format!(
                "orbit-node-bound-{pkg_cache}-{}",
                uuid::Uuid::new_v4()
            ));
            std::fs::create_dir_all(&dir).unwrap();
            let written = recipe_files(
                &ImageBuild::from_settings(&s, Flavor::Development).recipe(proxy, pkg_cache),
            );
            let files = node_bound_files(&s, &Runtime::Legacy, proxy, pkg_cache, CACHED);
            assert_eq!(files.len(), 3);
            for (path, content) in &files {
                assert_eq!(
                    written.get(path),
                    Some(&(
                        orbit_incus::FileOwner {
                            uid: 0,
                            gid: 0,
                            mode: 0o644
                        },
                        content.clone()
                    )),
                    "{path}"
                );
            }
            let profile_sh = &files
                .iter()
                .find(|(p, _)| p.ends_with("90-orbit-alt-runtime.sh"))
                .unwrap()
                .1;
            if pkg_cache {
                assert!(
                    profile_sh.contains("if [ -d /srv/orbit-cache ]; then\n"),
                    "{profile_sh}"
                );
                assert!(
                    profile_sh.contains("pnpm_config_store_dir=/srv/orbit-cache/pnpm"),
                    "{profile_sh}"
                );
                assert!(!profile_sh.contains("PNPM_STORE_DIR"), "{profile_sh}");
                // Execute the profile snippet against a missing vs existing cache dir.
                let present = dir.join("cache-present");
                std::fs::create_dir_all(&present).unwrap();
                let missing = dir.join("cache-missing");
                for (cache_dir, expect_set) in [(&present, true), (&missing, false)] {
                    let snippet = profile_sh.replace(PKG_CACHE_MOUNT, cache_dir.to_str().unwrap());
                    let out = std::process::Command::new("sh")
                        .args([
                            "-eu",
                            "-c",
                            &format!(
                                "{snippet}\nprintf '%s|%s|%s|%s' \"${{COMPOSER_CACHE_DIR:-}}\" \"${{NPM_CONFIG_CACHE:-}}\" \"${{BUN_INSTALL_CACHE_DIR:-}}\" \"${{pnpm_config_store_dir:-}}\""
                            ),
                        ])
                        .env_remove("COMPOSER_CACHE_DIR")
                        .env_remove("NPM_CONFIG_CACHE")
                        .env_remove("BUN_INSTALL_CACHE_DIR")
                        .env_remove("pnpm_config_store_dir")
                        .output()
                        .unwrap();
                    assert!(
                        out.status.success(),
                        "{:?}",
                        String::from_utf8_lossy(&out.stderr)
                    );
                    let got = String::from_utf8_lossy(&out.stdout);
                    if expect_set {
                        assert_eq!(
                            got,
                            format!("{0}/composer|{0}/npm|{0}/bun|{0}/pnpm", cache_dir.display())
                        );
                    } else {
                        assert_eq!(got, "|||");
                    }
                }
            } else {
                assert!(!profile_sh.contains(PKG_CACHE_MOUNT), "{profile_sh}");
                for (key, _) in PKG_CACHE_ENV {
                    assert!(!profile_sh.contains(key), "{profile_sh}");
                }
            }
            std::fs::remove_dir_all(&dir).ok();
        }
    }

    #[test]
    fn the_image_recipe_disables_dns_and_masks_wait_online() {
        let r = recipe(&settings("orbit-alt"), Flavor::Development);
        let written = recipe_files(&r);
        let [netplan, resolved] = container_no_dns_files("orbit-alt");
        assert_eq!((netplan.1, resolved.1), (0o600, 0o644));
        for ((path, _, content), mode) in [(netplan, 0o600), (resolved, 0o644)] {
            assert_eq!(
                written.get(&path),
                Some(&(
                    orbit_incus::FileOwner {
                        uid: 0,
                        gid: 0,
                        mode
                    },
                    content.to_owned()
                )),
                "{path}"
            );
        }
        let p = recipe_text(&r);
        let mask_at = p.find("mask wait-online\n").expect("the wait-online mask");
        let clean_at = p
            .find("run env DEBIAN_FRONTEND=noninteractive apt-get clean\n")
            .expect("apt-get clean");
        assert!(mask_at < clean_at, "mask must run before apt-get clean");
    }

    fn with_root(root: &str) -> Settings {
        let mut s = settings("orbit");
        s.pki = Some(orbit_proto::pki::NodePki {
            root: root.into(),
            intermediate: "INTERMEDIATE".into(),
            key: zeroize::Zeroizing::new("KEY".into()),
        });
        s
    }

    #[test]
    fn the_image_trusts_the_fleet_root_and_a_new_root_is_a_new_image() {
        let root = "-----BEGIN CERTIFICATE-----\nAAAA\n-----END CERTIFICATE-----\n";
        let build = ImageBuild::from_settings(&with_root(root), Flavor::Development);
        let r = build.recipe("http://10.253.0.1:3128", true);
        let p = recipe_text(&r);
        // The certificate is a file of the recipe, never a command argument.
        assert!(p.contains(&format!(
            "dir /usr/local/share/ca-certificates 0:0 755\nfile /usr/local/share/ca-certificates/orbit-fleet-root.crt 0:0 644\n{root}\nrun update-ca-certificates\n"
        )), "{p}");
        assert!(!r.iter().any(|step| matches!(step, GuestStep::Run { argv, .. } if argv.iter().any(|a| a.contains("BEGIN")))));
        // The root installs before the image's packages are cleaned, and the key never reaches the image.
        assert!(p.find("update-ca-certificates").unwrap() < p.find("apt-get clean").unwrap());
        assert!(!p.contains("KEY") && !p.contains("INTERMEDIATE"));
        // A new root changes the plan, so the role converges and builds again.
        let other = ImageBuild::from_settings(&with_root("OTHER"), Flavor::Production);
        let again = ImageBuild::from_settings(&with_root(root), Flavor::Production);
        let digest = |b: ImageBuild| {
            crate::executor::roles::check::plan_digest(&[Step::InstanceImage(Box::new(b))])
        };
        assert_ne!(other.recipe_digest, again.recipe_digest);
        assert_ne!(digest(other), digest(again));
        // Without a PKI the image installs no root.
        let bare = recipe_text(&recipe(&settings("orbit"), Flavor::Development));
        assert!(!bare.contains("fleet-root") && !bare.contains("update-ca-certificates"));
    }

    /// The image builds in the Instance project the host step makes for the flavor's containers,
    /// which is where its reserved build container names live.
    #[test]
    fn the_image_builds_in_the_host_steps_instance_project() {
        let mut configured = settings("orbit");
        configured.instance_project = Some("orbit-dev".into());
        for (s, flavor) in [
            (settings("orbit"), Flavor::Development),
            (settings("orbit"), Flavor::Production),
            (configured, Flavor::Development),
        ] {
            let steps = install(&s, flavor);
            let host = steps.iter().find_map(|step| match step {
                Step::InstanceHost(host) => Some(host.project.clone()),
                _ => None,
            });
            let image = steps.iter().find_map(|step| match step {
                Step::InstanceImage(image) => Some(image.project.clone()),
                _ => None,
            });
            assert_eq!(image, host, "{flavor:?}");
            assert_eq!(image, Some(project(&s, flavor)));
        }
    }

    #[test]
    fn the_image_name_changes_with_the_fleet_root() {
        let alias = |root: &str| {
            let build = ImageBuild::from_settings(&with_root(root), Flavor::Development);
            let recipe = build.recipe("http://10.253.0.1:3128", true);
            image_definition(&build, &recipe).versioned_alias()
        };
        let a = alias("A");
        assert_eq!(a, alias("A"));
        assert_ne!(a, alias("B"));
        assert!(a.starts_with("orbit-instance-"), "{a}");
    }

    /// The same node inputs always name the same image, so a repeat never builds again; each effective input (proxy,
    /// shared package cache, prefix, runtime folder) names another.
    #[test]
    fn the_image_name_follows_every_effective_input_and_nothing_else() {
        let name = |s: &Settings, proxy: &str, pkg_cache: bool| {
            let build = ImageBuild::from_settings(s, Flavor::Development);
            let recipe = build.recipe(proxy, pkg_cache);
            image_definition(&build, &recipe).versioned_alias()
        };
        let s = settings("orbit");
        let base = name(&s, "http://10.253.0.1:3128", true);
        assert_eq!(
            base,
            name(&settings("orbit"), "http://10.253.0.1:3128", true)
        );
        let mut names = BTreeSet::from([base]);
        for other in [
            name(&s, "http://10.253.2.1:3128", true),
            name(&s, "http://10.253.0.1:3128", false),
            name(&settings("orbit-alt"), "http://10.253.0.1:3128", true),
        ] {
            assert!(names.insert(other));
        }
        // The build's plan follows the recipe too, and is the same for the same settings.
        assert_eq!(
            ImageBuild::from_settings(&s, Flavor::Development),
            ImageBuild::from_settings(&settings("orbit"), Flavor::Development)
        );
    }

    /// Settings the recipe does not read leave the image's identity alone: the Instance project and pool and the
    /// configured container proxy (the build takes its proxy from the bridge) name the same image, so changing them never
    /// rebuilds it.
    #[test]
    fn unrelated_settings_do_not_change_the_image_identity() {
        let identity = |s: &Settings| {
            let build = ImageBuild::from_settings(s, Flavor::Development);
            let recipe = build.recipe("http://10.253.0.1:3128", true);
            let alias = image_definition(&build, &recipe).versioned_alias();
            (build.recipe_digest.clone(), alias)
        };
        let base = identity(&settings("orbit"));
        let mut other = settings("orbit");
        other.instance_project = Some("orbit-dev".into());
        other.instance_pool = Some("orbit-dev-pool".into());
        other.instance_proxy = Some("http://10.253.9.1:3128".into());
        assert_ne!(
            ImageBuild::from_settings(&other, Flavor::Development).project,
            ImageBuild::from_settings(&settings("orbit"), Flavor::Development).project
        );
        assert_eq!(identity(&other), base);
    }

    #[test]
    fn image_build_plan_digest_tracks_the_recipe_and_the_stock_image() {
        let s = settings("orbit");
        let base = ImageBuild::from_settings(&s, Flavor::Development);
        let mut changed_recipe = base.clone();
        changed_recipe.recipe_digest = "changed".into();
        let mut changed_stock = base.clone();
        changed_stock.stock = "images:ubuntu/27.04".into();
        let digest = |b: ImageBuild| {
            crate::executor::roles::check::plan_digest(&[Step::InstanceImage(Box::new(b))])
        };
        assert_ne!(digest(base.clone()), digest(changed_recipe));
        assert_ne!(digest(base), digest(changed_stock));
    }

    /// A fake Incus holding the development host's project and pool, and the removal that acts on them.
    fn host_fixture(folder: &std::path::Path) -> (orbit_incus::fake::Fake, Removal) {
        let s = settings("alt");
        let f = Flavor::Development;
        let removal = Removal {
            project: project(&s, f),
            bridge: bridge(&s),
            wireguard: "alt".into(),
            pool: pool(&s, f),
            owner: pool_owner(&s),
            pkg_cache_volume: pkg_cache_volume(&s),
            folder: folder.display().to_string(),
            guard_acl: access::guard_acl(&s.prefix, f),
        };
        (orbit_incus::fake::Fake::new(), removal)
    }

    fn pool_doc(owner: &str, owned: bool, used_by: &[&str]) -> Value {
        let config = if owned {
            json!({owner: "true"})
        } else {
            json!({})
        };
        json!({"name": "alt-instances", "config": config, "used_by": used_by})
    }

    #[test]
    fn removal_deletes_only_the_pool_and_folder_the_role_made() {
        let dir = tempfile::tempdir().unwrap();
        let folder = dir.path().join("instance-pool");
        std::fs::create_dir_all(folder.join("pool")).unwrap();
        let (incus, r) = host_fixture(&folder);
        let local = orbit_incus::Local::at(&incus.socket());
        let pool_path = format!("/1.0/storage-pools/{}", r.pool);
        let deleted = |incus: &orbit_incus::fake::Fake| {
            incus
                .calls()
                .into_iter()
                .filter(|c| c.method == "DELETE")
                .map(|c| c.target)
                .collect::<Vec<_>>()
        };
        // An operator's pool (no owner key) stays, with its folder.
        incus.insert(&pool_path, pool_doc(&r.owner, false, &[]));
        assert_eq!(host_remove_with(&local, &r, |_, _| Ok(false)), Ok(false));
        assert!(deleted(&incus).is_empty());
        assert!(folder.join("pool").exists());
        // The role's own pool goes, and its folder with it.
        incus.insert(&pool_path, pool_doc(&r.owner, true, &[]));
        assert_eq!(host_remove_with(&local, &r, |_, _| Ok(false)), Ok(true));
        assert_eq!(deleted(&incus), std::slice::from_ref(&pool_path));
        assert!(!folder.exists());
        // A second run has nothing left to do.
        assert_eq!(host_remove_with(&local, &r, |_, _| Ok(false)), Ok(false));
        // A run that stopped after the pool went leaves `<folder>/pool`; the next run takes it.
        std::fs::create_dir_all(folder.join("pool")).unwrap();
        assert_eq!(host_remove_with(&local, &r, |_, _| Ok(false)), Ok(true));
        assert!(!folder.exists());
    }

    #[test]
    fn removal_empties_and_deletes_the_project_then_the_unused_acl_and_bridge() {
        let dir = tempfile::tempdir().unwrap();
        let (incus, r) = host_fixture(&dir.path().join("none"));
        let local = orbit_incus::Local::at(&incus.socket());
        incus.insert(
            &format!("/1.0/projects/{}", r.project),
            json!({"name": r.project}),
        );
        incus.insert(
            &format!("/1.0/images?project={}", r.project),
            json!([format!("/1.0/images/f00d?project={}", r.project)]),
        );
        incus.insert(
            &format!("/1.0/images/f00d?project={}", r.project),
            json!({}),
        );
        incus.insert(
            &format!("/1.0/profiles/default?project={}", r.project),
            json!({"name": "default", "config": {"x": "y"}, "devices": {"eth0": {}}}),
        );
        incus.insert(
            &format!("/1.0/network-acls/{}?project=default", r.guard_acl),
            json!({"name": r.guard_acl, "used_by": []}),
        );
        incus.insert(
            &format!("/1.0/networks/{}", r.bridge),
            json!({"name": r.bridge, "used_by": []}),
        );
        assert_eq!(host_remove_with(&local, &r, |_, _| Ok(false)), Ok(true));
        let writes: Vec<(String, String)> = incus
            .calls()
            .into_iter()
            .filter(|c| c.method != "GET")
            .map(|c| (c.method, c.target))
            .collect();
        assert_eq!(
            writes,
            [
                (
                    "DELETE".to_owned(),
                    format!("/1.0/images/f00d?project={}", r.project)
                ),
                (
                    "PUT".to_owned(),
                    format!("/1.0/profiles/default?project={}", r.project)
                ),
                ("DELETE".to_owned(), format!("/1.0/projects/{}", r.project)),
                (
                    "DELETE".to_owned(),
                    format!("/1.0/network-acls/{}?project=default", r.guard_acl)
                ),
                ("DELETE".to_owned(), format!("/1.0/networks/{}", r.bridge)),
            ]
        );
        // A bridge another project still uses stays.
        let (incus, r) = host_fixture(&dir.path().join("none"));
        let local = orbit_incus::Local::at(&incus.socket());
        incus.insert(
            &format!("/1.0/networks/{}", r.bridge),
            json!({"name": r.bridge, "used_by": ["/1.0/instances/web?project=default"]}),
        );
        assert_eq!(host_remove_with(&local, &r, |_, _| Ok(false)), Ok(false));
        assert!(incus.calls().iter().all(|c| c.method == "GET"));
    }

    #[test]
    fn the_removal_check_refuses_a_busy_host_and_changes_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let check = |containers: &[&str], used_by: Option<&[&str]>, owned: bool| {
            let (incus, r) = host_fixture(dir.path());
            incus.insert(
                &format!("/1.0/projects/{}", r.project),
                json!({"name": r.project}),
            );
            incus.insert(
                &format!("/1.0/instances?project={}", r.project),
                json!(containers),
            );
            if let Some(used_by) = used_by {
                incus.insert(
                    &format!("/1.0/storage-pools/{}", r.pool),
                    pool_doc(&r.owner, owned, used_by),
                );
            }
            let answer = host_free(&orbit_incus::Local::at(&incus.socket()), &r);
            assert!(
                incus.calls().iter().all(|c| c.method == "GET"),
                "the check changes nothing"
            );
            answer
        };
        let own = [
            "/1.0/images/f00d?project=alt-instances",
            "/1.0/profiles/default?project=alt-instances",
        ];
        // No container, and only the project's own images and profile on the role's pool.
        assert_eq!(check(&[], Some(&own), true), Ok(()));
        // An Instance container refuses.
        let err = check(
            &["/1.0/instances/dev-1?project=alt-instances"],
            Some(&own),
            true,
        )
        .unwrap_err();
        assert!(
            err.starts_with("instance.host_busy: Incus project alt-instances"),
            "{err}"
        );
        // Anything outside the project on the role's own pool refuses.
        let other = [own[0], "/1.0/instances/web?project=default"];
        let err = check(&[], Some(&other), true).unwrap_err();
        assert!(
            err.starts_with("instance.host_busy: Incus pool alt-instances"),
            "{err}"
        );
        // An operator's pool is never removed, so its users do not matter.
        assert_eq!(check(&[], Some(&other), false), Ok(()));
        assert_eq!(check(&[], None, false), Ok(()));
    }

    #[test]
    fn a_mount_point_is_read_from_mountinfo_with_its_escapes() {
        let info = "36 35 98:0 / /srv/instance\\040pool rw - btrfs /dev/sda rw\n37 35 98:0 / /mnt rw - ext4 /dev/sdb rw\n";
        assert!(mount_point_in(info, Path::new("/srv/instance pool")));
        assert!(mount_point_in(info, Path::new("/mnt")));
        assert!(!mount_point_in(info, Path::new("/srv")));
    }

    #[test]
    fn install_ends_with_the_host_then_the_image() {
        let s = settings("orbit");
        let steps = install(&s, Flavor::Production);
        assert!(
            steps
                .iter()
                .any(|st| matches!(st, Step::IncusInstall { nested_conf, .. }
            if nested_conf == "/etc/systemd/system/incus.service.d/orbit-nested.conf"))
        );
        assert!(steps.contains(&Step::Packages(vec![
            "btrfs-progs".into(),
            "git".into(),
            "zstd".into()
        ])));
        assert!(!steps.iter().any(|st| matches!(
            st,
            Step::Packages(pkgs) if pkgs.iter().any(|p| p == "squid" || p == "nftables")
        )));
        assert!(steps.contains(&Step::User {
            name: "orbit-proxy".into(),
            home: "/var/lib/orbit/proxy".into(),
        }));
        let Some(Step::InstanceImage(img)) = steps.last() else {
            panic!("{steps:?}")
        };
        assert_eq!(img.project, "orbit-releases");
        assert_eq!(img.image, "orbit-instance");
        assert_eq!(img.stock, STOCK_IMAGE);
        let rendered = recipe_text(&img.recipe("http://10.253.2.1:3128", false));
        assert!(rendered.contains("http://10.253.2.1:3128"));
        assert!(rendered.contains("/etc/apt/apt.conf.d/90orbit-egress"));
        let Some(Step::InstanceHost(host)) = steps.get(steps.len() - 2) else {
            panic!("{steps:?}")
        };
        assert_eq!(host.project, "orbit-releases");
        // Release containers mount the node's runtime folder read-only, as development containers do.
        assert_eq!(host.runtime, "/opt/orbit-runtime");
        let prof = profile(host, Some("http://10.253.2.1:3128"), false);
        assert_eq!(
            prof.devices[RUNTIME_DEVICE],
            runtime_device("/opt/orbit-runtime")
        );
        assert_eq!(prof.devices[RUNTIME_DEVICE]["readonly"], "true");
        assert_eq!(prof.devices[RUNTIME_DEVICE]["shift"], "false");
        assert!(!prof.devices[RUNTIME_DEVICE].contains_key("security.shifted"));
    }

    #[test]
    fn the_recipe_never_writes_the_machine_id() {
        let p = recipe_text(&recipe(&settings("orbit"), Flavor::Development));
        assert!(!p.contains(" /etc/machine-id"), "{p}");
    }

    #[test]
    fn no_image_bakes_the_runtime() {
        let s = settings("orbit");
        for flavor in [Flavor::Development, Flavor::Production] {
            let build = ImageBuild::from_settings(&s, flavor);
            assert_eq!(build.fleet_root, None);
            assert_eq!(build.stock, STOCK_IMAGE);
            assert_eq!(
                build.shared_vp_home,
                "/opt/orbit-runtime/current/vite-plus-home"
            );
        }
    }

    /// A container records its PHP and Bun minors in its Incus configuration and its `PATH` names them first.
    #[test]
    fn a_container_records_its_selection_and_its_path_follows_it() {
        let s = settings("orbit");
        let sel = Selection {
            php: Some("8.5".into()),
            bun: Some("1.4".into()),
        };
        let config = selection_config(&s, &sel);
        assert_eq!(config["user.orbit.runtime.php"], "8.5");
        assert_eq!(config["user.orbit.runtime.bun"], "1.4");
        assert_eq!(
            config["environment.PATH"],
            "/opt/orbit-runtime/php/8.5/bin:/opt/orbit-runtime/bun/1.4/bin:/opt/orbit-runtime/bin:/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin"
        );
        let rt = Runtime::of(&config);
        assert_eq!(rt, Runtime::Selected(sel.clone()));
        assert_eq!(web_bin(&s, &rt), "/opt/orbit-runtime/php/8.5/bin");

        // PHP off: no PHP on the PATH, and FrankenPHP still serves from the default minor.
        let off = Selection {
            php: None,
            bun: Some("1.4".into()),
        };
        let config = selection_config(&s, &off);
        assert_eq!(config["user.orbit.runtime.php"], "off");
        assert!(!config["environment.PATH"].contains("/php/"));
        let rt = Runtime::of(&config);
        assert_eq!(rt, Runtime::Selected(off.clone()));
        assert_eq!(rt.php("/opt/orbit-runtime"), None);
        assert_eq!(
            web_bin(&s, &rt),
            format!("/opt/orbit-runtime/php/{}/bin", pins::PHP_DEFAULT)
        );
        // Every key passes the Incus client's closed list.
        for (key, value) in &config {
            assert!(orbit_incus::config_admitted(key, value), "{key}={value}");
        }

        // A container from before containers recorded a selection runs the default PHP minor through `current/...`.
        assert_eq!(Runtime::of(&BTreeMap::new()), Runtime::Legacy);
        assert_eq!(path(&s), path_for(&s, &Runtime::Legacy));
        assert_eq!(
            web_bin(&s, &Runtime::Legacy),
            format!("/opt/orbit-runtime/current/php/{}/bin", pins::PHP_DEFAULT)
        );
    }

    /// The node reads each running or frozen container's mount table from its init process and names one whose runtime
    /// folder is missing or writable; a stopped container mounts it at its next start.
    #[test]
    fn a_live_container_without_the_read_only_runtime_mount_is_a_problem() {
        let mounted = concat!(
            "1460 1300 0:52 / / rw,relatime shared:1 - zfs fast/orbit-instances/containers/instance-1 rw\n",
            "1461 1460 259:2 /opt/orbit-runtime /opt/orbit-runtime ro,relatime shared:2 - ext4 /dev/nvme0n1p2 rw\n",
            "1462 1460 0:60 / /var/lib/orbit-schedule-reports ro,relatime - tmpfs tmpfs rw\n",
        );
        let writable = mounted.replace(
            "/opt/orbit-runtime ro,relatime",
            "/opt/orbit-runtime rw,relatime",
        );
        let absent = "1460 1300 0:52 / / rw,relatime shared:1 - zfs pool rw\n";
        let runtime = Path::new("/opt/orbit-runtime");
        assert!(read_only_mount_in(mounted, runtime));
        assert!(!read_only_mount_in(&writable, runtime));
        assert!(!read_only_mount_in(absent, runtime));
        assert!(!read_only_mount_in(
            mounted,
            Path::new("/opt/orbit-runtime/php")
        ));

        let items = vec![
            json!({"name": "instance-1", "status": "Running"}),
            json!({"name": "instance-2", "status": "Frozen"}),
            json!({"name": "instance-3", "status": "Stopped"}),
            json!({"name": "instance-4", "status": "Running"}),
            json!({"name": "instance-5", "status": "Running"}),
        ];
        let mut read = Vec::new();
        let problems =
            runtime_mount_problems(&items, "orbit-releases", "/opt/orbit-runtime", |name| {
                read.push(name.to_owned());
                match name {
                    "instance-1" => Ok(Some(mounted.to_owned())),
                    "instance-2" => Ok(Some(absent.to_owned())),
                    "instance-4" => Ok(None),
                    _ => Err("incus.api_failed: gone".to_owned()),
                }
            });
        assert_eq!(
            read,
            ["instance-1", "instance-2", "instance-4", "instance-5"]
        );
        assert_eq!(problems.len(), 2, "{problems:?}");
        assert!(problems[0].starts_with("orbit-releases/instance-2: instance.runtime_unmounted"));
        assert!(
            problems[1].starts_with("orbit-releases/instance-5: read the runtime folder's mount")
        );
    }

    /// A container that records no selection keeps working between an agent upgrade and the converge that builds the
    /// versioned layout: its `current/...` paths resolve on the earlier whole-version layout and on the new layout's
    /// view alike, while a recorded selection's paths exist only on the new layout.
    #[test]
    fn a_container_without_a_selection_resolves_on_the_old_and_the_new_layout() {
        use std::os::unix::fs::symlink;
        let php = pins::PHP_DEFAULT;
        let make = |root: &Path, file: &str| {
            let path = root.join(file);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, "").unwrap();
        };
        // The earlier layout: one whole version and `current` pointing at it.
        let old = tempfile::tempdir().unwrap();
        let old = old.path();
        for file in [
            format!("aaaaaaaaaaa1/php/{php}/bin/php"),
            format!("aaaaaaaaaaa1/php/{php}/bin/frankenphp"),
            "aaaaaaaaaaa1/bin/node".to_owned(),
        ] {
            make(old, &file);
        }
        symlink("aaaaaaaaaaa1", old.join("current")).unwrap();
        // The versioned layout: a patch, its minor link, `bin`, and the view `current` points at.
        let new = tempfile::tempdir().unwrap();
        let new = new.path();
        for file in [
            format!("{php}.99/bin/php"),
            format!("{php}.99/bin/frankenphp"),
        ] {
            make(&new.join("php"), &file);
        }
        make(new, "bin/node");
        symlink(format!("{php}.99"), new.join(format!("php/{php}"))).unwrap();
        std::fs::create_dir_all(new.join("bbbbbbbbbbb2/php")).unwrap();
        symlink(
            format!("../../php/{php}"),
            new.join(format!("bbbbbbbbbbb2/php/{php}")),
        )
        .unwrap();
        symlink("../bin", new.join("bbbbbbbbbbb2/bin")).unwrap();
        symlink("bbbbbbbbbbb2", new.join("current")).unwrap();

        for root in [old, new] {
            let root = root.to_str().unwrap();
            for dir in Runtime::Legacy.dirs(root) {
                assert!(Path::new(&dir).is_dir(), "{dir}");
            }
            assert!(
                Path::new(&Runtime::Legacy.web_bin(root))
                    .join("frankenphp")
                    .is_file()
            );
        }
        let selected = Runtime::Selected(default_selection());
        let old_root = old.to_str().unwrap();
        assert!(!Path::new(&selected.web_bin(old_root)).is_dir());
        assert!(Path::new(&selected.web_bin(new.to_str().unwrap())).is_dir());
    }

    #[test]
    fn custom_project_and_pool_override_dev_names_without_touching_prod() {
        let mut s = settings("orbit-alt");
        s.instance_project = Some("alt-instances".into());
        assert_eq!(project(&s, Flavor::Development), "alt-instances");
        assert_eq!(pool(&s, Flavor::Development), "alt-instances");
        assert_eq!(project(&s, Flavor::Production), "orbit-alt-releases");
        assert_eq!(pool(&s, Flavor::Production), "orbit-alt-releases");

        s.instance_pool = Some("alt-fast".into());
        assert_eq!(project(&s, Flavor::Development), "alt-instances");
        assert_eq!(pool(&s, Flavor::Development), "alt-fast");
    }

    #[test]
    fn the_project_admits_only_the_bridge_and_isolated_containers() {
        let s = settings("orbit-alt");
        let Some(Step::InstanceHost(host)) = install(&s, Flavor::Development)
            .into_iter()
            .find(|st| matches!(st, Step::InstanceHost(_)))
        else {
            panic!("no host step")
        };
        let config = project_config(&host);
        assert_eq!(config["restricted.networks.access"], "orbitaltinst0");
        assert_eq!(config["restricted.containers.privilege"], "isolated");
        assert_eq!(config["limits.virtual-machines"], "0");
        let Some(Step::InstanceHost(releases)) = install(&s, Flavor::Production)
            .into_iter()
            .find(|st| matches!(st, Step::InstanceHost(_)))
        else {
            panic!("no host step")
        };
        assert_eq!(
            project_config(&releases)["restricted.containers.privilege"],
            "unprivileged"
        );
        assert_eq!(config["features.networks"], "false");
        assert_eq!(config["restricted.backups"], "allow");
        assert!(!config.contains_key("restricted.containers.nesting"));
    }

    /// An action's settings carry no Hub settings loaded; the node still hosts nested fleets when its persisted
    /// settings name `nested_fleet`, so a nested Instance's Processes and files are found in the nested project.
    #[test]
    fn hosts_nested_reads_the_persisted_settings() {
        let mut base = settings("orbit");
        base.state = std::env::temp_dir()
            .join(format!("orbit-nested-settings-{}", uuid::Uuid::new_v4()))
            .to_string_lossy()
            .into_owned();
        assert!(base.role_settings.is_none());
        assert!(!hosts_nested(&base));
        base.save_role_settings(&orbit_proto::RoleSettings {
            nested_fleet: Some(true),
            ..orbit_proto::RoleSettings::default()
        })
        .unwrap();
        assert!(
            base.role_settings.is_none(),
            "nothing loaded into the action's settings"
        );
        assert!(hosts_nested(&base));
        std::fs::remove_dir_all(&base.state).unwrap();
    }

    /// A node whose settings name `nested_fleet` gets a separate nested project; the shared Instance project and the
    /// release project never admit nesting.
    #[test]
    fn only_a_nested_fleet_node_gets_a_nested_project_and_the_shared_one_stays_restricted() {
        let mut s = settings("orbit");
        s.role_settings = Some(orbit_proto::RoleSettings {
            nested_fleet: Some(true),
            ..orbit_proto::RoleSettings::default()
        });
        let host = |s: &Settings, flavor| {
            let Some(Step::InstanceHost(host)) = install(s, flavor)
                .into_iter()
                .find(|st| matches!(st, Step::InstanceHost(_)))
            else {
                panic!("no host step")
            };
            host
        };
        let dev = host(&s, Flavor::Development);
        assert_eq!(dev.nested_project.as_deref(), Some("orbit-nested"));
        // A shared project configured with the nested project's name is refused, never given its allowances.
        let mut clash = dev.clone();
        clash.project = "orbit-nested".into();
        let err = nested_project_apart(&clash).unwrap_err();
        nested_project_apart(&dev).unwrap();
        assert!(err.contains("nested project's name"), "{err}");
        assert!(!project_config(&dev).contains_key("restricted.containers.nesting"));
        let nested = nested_project_config(&dev);
        assert_eq!(nested["restricted.containers.nesting"], "allow");
        assert_eq!(nested["restricted.containers.lowlevel"], "allow");
        assert_eq!(nested["restricted.containers.privilege"], "isolated");
        assert_eq!(nested["restricted"], "true");
        assert!(host(&s, Flavor::Production).nested_project.is_none());
        assert!(
            host(&settings("orbit"), Flavor::Development)
                .nested_project
                .is_none()
        );
        // A nested default and its copies get the shared project's runtime folder, read-only, and its `bin` (Claude
        // Code and Codex, through the view `current`) on `PATH`; only the shared package cache stays behind.
        let nested = nested_profile(&dev, "orbit-nested", "http://10.253.0.1:3128");
        let shared = profile(&dev, Some("http://10.253.0.1:3128"), true);
        assert_eq!(nested.project, "orbit-nested");
        assert_eq!(
            nested.devices[RUNTIME_DEVICE],
            shared.devices[RUNTIME_DEVICE]
        );
        assert_eq!(nested.devices[RUNTIME_DEVICE]["readonly"], "true");
        assert_eq!(
            nested.config["environment.PATH"],
            shared.config["environment.PATH"]
        );
        assert!(
            nested.config["environment.PATH"]
                .split(':')
                .any(|dir| dir == format!("{}/current/bin", dev.runtime)),
            "{}",
            nested.config["environment.PATH"]
        );
        assert!(!nested.devices.contains_key(PKG_CACHE_DEVICE));
    }

    #[test]
    fn the_profile_mounts_the_runtime_folder_unshifted_for_development_and_sets_the_proxy() {
        let s = settings("orbit");
        let host = Host {
            project: "orbit-instances".into(),
            bridge: "orbitinst0".into(),
            wireguard: "orbit".into(),
            pool: "orbit-instances".into(),
            pool_owner: "user.orbit.instance-host".into(),
            pkg_cache_volume: "orbit-pkg-cache".into(),
            nested_source: "/var/lib/orbit/instance-pool".into(),
            zfs_parent_dataset: None,
            zfs_arc_max: None,
            zfs_arc_conf: zfs_arc_conf(&s),
            release_pool_size: None,
            runtime: "/opt/orbit-runtime".into(),
            path: path(&s),
            vp_home: vp_home(&s),
            egress: egress::Config::from_settings(&s),
            guard_acl: "orbit-instances".into(),
            allowed_bridge_ports: [3128].into(),
            mail: None,
            isolated: true,
            nested_project: None,
            address_problems: s.address_problems(),
            zram_helper: super::super::zram_unit::Helper::new(&s.agent_folder()),
            arch: LinuxArchitecture::X86_64,
        };
        let real = profile(&host, Some("http://10.253.0.1:3128"), true);
        // Every container sits behind the guard ACL with IPv4/MAC filtering and rejects what no rule allows.
        assert_eq!(real.devices["eth0"]["security.acls"], "orbit-instances");
        assert_eq!(
            real.devices["eth0"]["security.acls.default.egress.action"],
            "reject"
        );
        assert_eq!(real.devices["eth0"]["security.ipv4_filtering"], "true");
        assert_eq!(real.devices["eth0"]["security.mac_filtering"], "true");
        assert_eq!(real.devices["runtime"]["shift"], "false");
        assert_eq!(real.devices["runtime"]["readonly"], "true");
        assert_eq!(real.devices["eth0"]["security.port_isolation"], "true");
        assert_eq!(real.devices["root"]["pool"], "orbit-instances");
        assert_eq!(
            real.host_sources,
            ["/opt/orbit-runtime", "/var/lib/orbit-schedule-reports"]
        );
        // Every container reaches the agent's Schedule run report socket, read-only, at the node's own path.
        let reports = &real.devices["schedule-reports"];
        assert_eq!(reports["source"], "/var/lib/orbit-schedule-reports");
        assert_eq!(reports["path"], "/var/lib/orbit-schedule-reports");
        assert_eq!(reports["readonly"], "true");
        assert_eq!(reports["shift"], "false");
        assert_eq!(
            real.config["environment.https_proxy"],
            "http://10.253.0.1:3128"
        );
        assert_eq!(
            real.config["environment.NO_PROXY"],
            "localhost,127.0.0.1,::1,10.253.0.1,.orbit,.test,.prod"
        );
        assert_eq!(
            real.config["environment.no_proxy"],
            "localhost,127.0.0.1,::1,10.253.0.1,.orbit,.test,.prod"
        );
        assert_eq!(
            real.config["environment.VP_HOME"],
            "/var/lib/orbit/vite-plus-home"
        );
        assert_eq!(real.config["environment.VP_NO_UPDATE_CHECK"], "1");
        assert_eq!(real.config["environment.NODE_USE_ENV_PROXY"], "1");
        // Idmapped-capable development containers mount the shared package cache and export all 4 tool cache vars.
        assert_eq!(
            real.devices[PKG_CACHE_DEVICE],
            BTreeMap::from([
                ("type".into(), "disk".into()),
                ("pool".into(), "orbit-instances".into()),
                ("source".into(), "orbit-pkg-cache".into()),
                ("path".into(), PKG_CACHE_MOUNT.into()),
            ])
        );
        for (key, value) in PKG_CACHE_ENV {
            assert_eq!(
                real.config
                    .get(&format!("environment.{key}"))
                    .map(String::as_str),
                Some(value)
            );
        }
        // Nested or non-idmapped development nodes omit the shared package cache device and env vars.
        let nested_dev = profile(&host, Some("http://10.253.0.1:3128"), false);
        assert!(!nested_dev.devices.contains_key(PKG_CACHE_DEVICE));
        assert_eq!(nested_dev.remove_devices, vec![PKG_CACHE_DEVICE.to_owned()]);
        for (key, _) in PKG_CACHE_ENV {
            assert!(
                !nested_dev
                    .config
                    .contains_key(&format!("environment.{key}"))
            );
            assert!(
                nested_dev
                    .remove_config
                    .contains(&format!("environment.{key}"))
            );
        }
        let releases = Host {
            isolated: false,
            nested_project: None,
            ..host.clone()
        };
        // Production release default profile NEVER mounts the shared cache or exports its env vars,
        // even if `pkg_cache = true` is passed.
        for flag in [false, true] {
            let release = profile(&releases, Some("http://10.253.0.1:3128"), flag);
            // Release containers mount the runtime folder read-only, as development containers do.
            assert_eq!(
                release.devices[RUNTIME_DEVICE],
                runtime_device("/opt/orbit-runtime")
            );
            assert!(!release.devices.contains_key(PKG_CACHE_DEVICE));
            for (key, _) in PKG_CACHE_ENV {
                assert!(!release.config.contains_key(&format!("environment.{key}")));
            }
            assert_eq!(
                release.host_sources,
                ["/opt/orbit-runtime", "/var/lib/orbit-schedule-reports"]
            );
            assert_eq!(
                release.devices["schedule-reports"],
                real.devices["schedule-reports"]
            );
        }
        // Production `prepare` profile holds ONLY the shared package cache disk device and no config.
        let prep_prof = prepare_profile(&releases);
        assert_eq!(prep_prof.name, PREPARE_PROFILE);
        assert!(prep_prof.config.is_empty());
        assert_eq!(prep_prof.devices.len(), 1);
        assert_eq!(
            prep_prof.devices[PKG_CACHE_DEVICE],
            BTreeMap::from([
                ("type".into(), "disk".into()),
                ("pool".into(), "orbit-instances".into()),
                ("source".into(), "orbit-pkg-cache".into()),
                ("path".into(), PKG_CACHE_MOUNT.into()),
            ])
        );
        let plain = profile(&host, None, true);
        assert!(!plain.config.contains_key("environment.http_proxy"));
        assert!(!plain.config.contains_key("environment.NODE_USE_ENV_PROXY"));
        assert_eq!(
            plain.config["environment.VP_HOME"],
            "/var/lib/orbit/vite-plus-home"
        );
    }

    #[test]
    fn every_instance_container_names_its_instance() {
        assert_eq!(container_instance("instance-12"), Some(12));
        assert_eq!(container_instance("instance-7-abcdef012345"), Some(7));
        assert_eq!(container_instance("prepare-instance-7"), Some(7));
        for other in [
            "instance-0",
            "instance-x",
            "alt-build",
            "prepare-7",
            "image-build",
        ] {
            assert_eq!(container_instance(other), None, "{other}");
        }
    }

    #[test]
    fn busy_maintenance_skips_status_and_preserves_address_and_activity() {
        let project = "orbit-instances";
        let a = "instance-901377";
        let b = "instance-901378";
        let items = [container(a, "Running", None), container(b, "Running", None)];
        let mut run = Maintenance::development();
        drop(instance_lock::hold(901_377));
        let at = instance_lock::finished_at(901_377).unwrap();
        let mut destroy = Some(instance_lock::hold_preserving_activity(901_377));
        for pass in ["DNS", "Vite+"] {
            let mut seen = Vec::new();
            let result = converge_existing_containers_with_retry(
                &mut run,
                &items,
                project,
                pass,
                false,
                &[],
                |_| unreachable!(),
                |name| {
                    assert_eq!(name, b);
                    assert!(instance_lock::try_hold(901_378).is_none());
                    Ok(Some("Running".into()))
                },
                |name, _| {
                    seen.push(name.to_owned());
                    Ok(true)
                },
            );
            assert_eq!(result, Ok((true, vec![])));
            assert_eq!(seen, [b]);
            // Releasing A after the first pass must not admit it to a later one.
            drop(destroy.take());
        }
        assert_eq!(instance_lock::finished_at(901_377), Some(at));
        assert_eq!(
            run.busy,
            recorded(&[(
                a,
                "orbit-instances/instance-901377: instance.busy: maintenance deferred"
            )])
        );
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().to_str().unwrap();
        let prior = recorded(&[(a, "instance.address_changed")]);
        record_problems(root, project, &prior, &BTreeSet::new()).unwrap();
        let pins = pin_running_addresses(
            &mut run,
            &items,
            project,
            &recorded(&[(a, "10.0.0.4")]),
            |_| panic!("busy address read"),
            |_, _| panic!("busy NIC write"),
        );
        assert!(pins.skipped.contains(a));
        record_address_problems(root, project, &pins).unwrap();
        assert_eq!(recorded_problems(root, project), prior);
    }

    #[test]
    fn all_five_passes_and_conn_defer_once_without_inspecting_a_busy_guest() {
        let dir = tempfile::tempdir().unwrap();
        let mut ctx = crate::executor::tests::ctx();
        ctx.roles.state = dir.path().to_str().unwrap().into();
        let host = install(&ctx.roles, Flavor::Development)
            .into_iter()
            .find_map(|step| match step {
                Step::InstanceHost(host) => Some(host),
                _ => None,
            })
            .unwrap();
        let incus = orbit_incus::fake::Fake::new();
        let name = "instance-901383";
        let project = &host.project;
        incus.insert(
            &format!("/1.0/instances?project={project}&recursion=1"),
            json!([container(name, "Running", None)]),
        );
        let order = instance_lock::hold(901_383);
        let (changed, problems) = converge_existing_instances(
            &Local::at(&incus.socket()),
            &host,
            "",
            true,
            Some(&recorded(&[(name, "10.0.0.3")])),
            false,
        )
        .unwrap();
        assert!(!changed);
        assert_eq!(incus.calls().len(), 1, "only the project listing is safe");
        assert_eq!(
            problems,
            [format!(
                "{project}/{name}: instance.busy: maintenance deferred"
            )]
        );
        drop(order);
        // Conn must still skip the same guest after the lifecycle guard drops.
        let (_, conn) = crate::executor::instance::reconcile_project_after_runtime(
            &ctx,
            &ctx.roles,
            project,
            &[name.into()],
            &[],
            crate::executor::instance::RuntimeChange::AppDev { cli_changed: false },
        )
        .unwrap();
        assert_eq!(conn, problems);
        let steps = [Step::InstanceHost(host)];
        let facts = super::super::check::Facts::read(BTreeSet::new(), &[&steps]);
        let drift = super::super::check::drift(&steps, &facts);
        assert_eq!(
            drift.iter().filter(|d| d.contains("instance.busy")).count(),
            1
        );
    }

    #[test]
    fn deferred_maintenance_clears_on_ineligibility_repair_or_deletion_but_not_failure() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let name = "instance-901381";
        let shared = "orbit-instances";
        let nested = "orbit-nested";
        let pass = |project, status: Option<&str>, fail| {
            let items = status.map(|s| container(name, s, None));
            let mut run = Maintenance::development();
            let (changed, problems) = converge_existing_containers_with_retry(
                &mut run,
                items.as_slice(),
                project,
                "runtime",
                project == nested,
                &CONTAINER_CONVERGE_5XX_BACKOFF,
                |_| {},
                |_| Ok(status.map(str::to_owned)),
                |_, _| {
                    assert_eq!(status, Some("Running"));
                    if fail {
                        Err("incus: HTTP 503".into())
                    } else {
                        Ok(true)
                    }
                },
            )
            .unwrap();
            assert_eq!(problems.len(), usize::from(fail));
            run.record(root, project).unwrap();
            changed
        };
        let defer = || {
            let _order = instance_lock::hold(901_381);
            for project in [shared, nested] {
                assert!(!pass(project, Some("Running"), false));
                assert_eq!(
                    recorded_problems(root, project)[name],
                    format!("{project}/{name}: instance.busy: maintenance deferred")
                );
            }
        };
        for (shared_state, nested_state) in [("Frozen", "Stopped"), ("Starting", "Stopping")] {
            defer();
            assert!(!pass(shared, Some(shared_state), false));
            assert!(!pass(nested, Some(nested_state), false));
            assert!(recorded_problems(root, shared).is_empty());
            assert!(recorded_problems(root, nested).is_empty());
        }
        defer();
        assert!(!pass(nested, Some("Running"), true));
        assert!(recorded_problems(root, nested).contains_key(name));
        assert!(pass(nested, Some("Running"), false));
        assert!(recorded_problems(root, nested).is_empty());
        assert!(recorded_problems(root, shared).contains_key(name));
        assert!(!pass(shared, None, false));
        assert!(recorded_problems(root, shared).is_empty());
    }

    #[test]
    fn contention_during_backoff_defers_before_a_second_status_or_apply() {
        let mut order = None;
        let mut run = Maintenance::development();
        let mut calls = 0;
        let mut applies = 0;
        let result = converge_existing_containers_with_retry(
            &mut run,
            &[container("instance-901379", "Running", None)],
            "orbit-nested",
            "runtime",
            true,
            &CONTAINER_CONVERGE_5XX_BACKOFF,
            |_| order = Some(instance_lock::try_hold(901_379).expect("free during backoff")),
            |_| {
                calls += 1;
                Ok(Some("Running".into()))
            },
            |_, _| {
                applies += 1;
                Err("incus: HTTP 503".into())
            },
        );
        assert_eq!(result, Ok((false, vec![])));
        assert_eq!((calls, applies), (1, 1));
        assert!(run.busy.contains_key("instance-901379"));
        assert!(order.is_some());
    }

    #[test]
    fn production_maintenance_still_takes_the_order_lock_for_releases_and_preparations() {
        let mut run = Maintenance::default();
        for name in ["instance-901380-abc", "prepare-instance-901380"] {
            let result = converge_existing_containers(
                &mut run,
                &[container(name, "Running", None)],
                "orbit-releases",
                "Vite+",
                false,
                |_, _| {
                    assert!(instance_lock::try_hold(901_380).is_none());
                    Ok(true)
                },
            );
            assert_eq!(result, Ok((true, vec![])));
        }
        assert!(!run.development);
        assert!(run.busy.is_empty());
    }

    /// A converge step reads each container's status under its lock: a gone or `Frozen` container (a sleeping Instance,
    /// a parked preparation) is skipped, whatever the listing said, so `node.converge` never fails on it; the live
    /// status, not the listing's, says whether the container runs.
    #[test]
    fn a_converge_step_skips_gone_and_frozen_containers_by_their_live_status() {
        let items = vec![
            json!({"name": "instance-901390", "type": "container", "status": "Running"}),
            json!({"name": "prepare-instance-901391", "type": "container", "status": "Running"}),
            json!({"name": "instance-901392", "type": "container", "status": "Running"}),
            json!({"name": "instance-901393", "type": "container", "status": "Frozen"}),
            json!({"name": "instance-901394", "type": "container", "status": "Stopped"}),
        ];
        let live = |name: &str| -> Result<Option<String>, String> {
            Ok(match name {
                "instance-901390" => Some("Frozen".into()),
                "prepare-instance-901391" => Some("Frozen".into()),
                "instance-901392" => None,
                "instance-901393" => Some("Running".into()),
                _ => Some("Stopped".into()),
            })
        };
        let mut touched = Vec::new();
        let changed = converge_existing_containers_with(
            &items,
            "orbit-instances",
            "test",
            live,
            |name, running| {
                touched.push((name.to_owned(), running));
                Ok(true)
            },
        );
        assert_eq!(changed, Ok((true, Vec::new())));
        assert_eq!(
            touched,
            [
                ("instance-901393".to_owned(), true),
                ("instance-901394".to_owned(), false)
            ]
        );

        let failed = converge_existing_containers_with(
            &items[..1],
            "orbit-instances",
            "test",
            |_| Err("incus unreachable".into()),
            |_, _| panic!("no step without a status"),
        );
        assert!(failed.unwrap_err().contains("incus unreachable"));
    }

    #[test]
    fn converge_existing_containers_preserves_idle_activity_and_blocks_in_flight_sleep() {
        use std::time::Instant;

        use crate::executor::instance_lock;

        let idle = Duration::from_secs(3600);
        let idle_id = 901_401;
        let active_id = 901_402;
        let expired_id = 901_403;
        let busy_id = 901_404;

        drop(instance_lock::hold(active_id));
        let active_at = instance_lock::finished_at(active_id).expect("real activity recorded");

        let expired_at = Instant::now().checked_sub(idle + Duration::from_secs(1));
        if let Some(at) = expired_at {
            instance_lock::set_finished_at_for_test(expired_id, at);
        }

        let items = vec![
            json!({"name": format!("instance-{idle_id}"), "type": "container", "status": "Running"}),
            json!({"name": format!("instance-{active_id}"), "type": "container", "status": "Running"}),
            json!({"name": format!("instance-{expired_id}"), "type": "container", "status": "Running"}),
        ];

        // Unchanged pass.
        assert_eq!(
            converge_existing_containers_with(
                &items,
                "orbit-instances",
                "unchanged",
                |_| Ok(Some("Running".to_owned())),
                |_, _| Ok(false),
            ),
            Ok((false, Vec::new()))
        );
        // Frozen skip pass.
        assert_eq!(
            converge_existing_containers_with(
                &items,
                "orbit-instances",
                "frozen",
                |_| Ok(Some("Frozen".to_owned())),
                |_, _| panic!("frozen container must be skipped"),
            ),
            Ok((false, Vec::new()))
        );
        // Per-container apply error pass is isolated into non-fatal problems.
        let (changed, problems) = converge_existing_containers_with(
            &items,
            "orbit-instances",
            "apply-err",
            |_| Ok(Some("Running".to_owned())),
            |_, _| Err("transient apply error".into()),
        )
        .expect("per-container error is isolated");
        assert!(!changed);
        assert_eq!(problems.len(), 3);
        // Status error pass (host-level Incus error) hard-fails.
        assert!(
            converge_existing_containers_with(
                &items,
                "orbit-instances",
                "status-err",
                |_| Err("incus unavailable".into()),
                |_, _| panic!("no apply without status"),
            )
            .is_err()
        );

        assert_eq!(instance_lock::finished_at(idle_id), None);
        assert!(
            instance_lock::try_hold_idle(idle_id, idle).is_some(),
            "idle default must remain sleep-eligible after recurring app-dev converge"
        );
        assert_eq!(
            instance_lock::finished_at(active_id),
            Some(active_at),
            "prior real activity timestamp must survive app-dev converge"
        );
        assert!(
            instance_lock::try_hold_idle(active_id, idle).is_none(),
            "recent real activity must continue delaying idle sleep"
        );
        if expired_at.is_some() {
            assert!(
                instance_lock::try_hold_idle(expired_id, idle).is_some(),
                "expired prior activity must allow sleep at cutoff despite converge"
            );
        }

        // While converge apply runs, idle sleep is blocked by the held lock; once done, sleep succeeds.
        let busy_items = vec![
            json!({"name": format!("instance-{busy_id}"), "type": "container", "status": "Running"}),
        ];
        assert_eq!(
            converge_existing_containers_with(
                &busy_items,
                "orbit-instances",
                "in-flight",
                |_| Ok(Some("Running".to_owned())),
                |_, _| {
                    assert!(
                        instance_lock::try_hold_idle(busy_id, idle).is_none(),
                        "in-flight converge step must block idle sleep"
                    );
                    Ok(true)
                },
            ),
            Ok((true, Vec::new()))
        );
        assert_eq!(instance_lock::finished_at(busy_id), None);
        assert!(instance_lock::try_hold_idle(busy_id, idle).is_some());
    }

    fn nested_host(dir: &std::path::Path) -> Host {
        let s = settings("orbit-alt");
        let Some(Step::InstanceHost(mut host)) = install(&s, Flavor::Development)
            .into_iter()
            .find(|st| matches!(st, Step::InstanceHost(_)))
        else {
            panic!("no host step")
        };
        host.nested_source = dir.join("instance-pool").display().to_string();
        *host
    }

    #[test]
    fn a_fresh_nested_node_gets_its_pool_folder_and_a_pool_the_role_owns() {
        let dir = std::env::temp_dir().join(format!("orbit-pool-{}", uuid::Uuid::new_v4()));
        let host = nested_host(&dir);
        assert_eq!(host.pool, "orbit-alt-instances");
        let btrfs = |_: &str| Some("btrfs".to_owned());
        let no_zfs = |_: &str| Ok(false);
        let order = pool_order(&host, None, true, btrfs, no_zfs).expect("the pool order");
        let folder = std::fs::metadata(&host.nested_source).expect("the pool folder");
        assert!(folder.is_dir());
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(folder.permissions().mode() & 0o777, 0o711);
        assert_eq!(order.pool, "orbit-alt-instances");
        assert_eq!(order.driver, "btrfs");
        assert_eq!(
            order.source.as_deref(),
            Some(format!("{}/pool", host.nested_source).as_str())
        );
        assert_eq!(order.size, None);
        assert_eq!(order.config["user.orbit-alt.instance-host"], "true");
        // A second run finds the folder and makes the same order; with the pool there, `pool_ensure` answers 0.
        assert_eq!(
            pool_order(&host, None, true, btrfs, no_zfs),
            Ok(order.clone())
        );
        let fake = orbit_incus::fake::Fake::new();
        fake.insert(
            "/1.0/storage-pools/orbit-alt-instances",
            json!({"name": "orbit-alt-instances", "driver": "btrfs", "config": {}}),
        );
        let existing = orbit_incus::pool_read(&PoolQuery {
            socket: Some(fake.socket()),
            pool: "orbit-alt-instances".into(),
            timeout_ms: 5_000,
        })
        .expect("pool read");
        assert_eq!(
            pool_order(&host, Some(&existing), true, btrfs, no_zfs),
            Ok(order)
        );
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn development_reuses_an_existing_file_backed_zfs_pool_without_claiming_it() {
        let dir = tempfile::tempdir().unwrap();
        let host = nested_host(dir.path());
        let fake = orbit_incus::fake::Fake::new();
        let source = "/var/lib/incus/disks/orbit-alt-instances.img";
        fake.insert(
            "/1.0/storage-pools/orbit-alt-instances",
            json!({
                "name": "orbit-alt-instances",
                "driver": "zfs",
                "config": {"source": source, "size": "128GiB", "zfs.pool_name": "orbit-alt-instances"}
            }),
        );
        let (changes, pool) = converge_pool(
            &host,
            Some(&fake.socket()),
            false,
            |_| panic!("no nested pool"),
            |_| panic!("no parent dataset"),
        )
        .unwrap();
        assert_eq!(changes, 0);
        assert_eq!(pool.driver, "zfs");
        assert_eq!(pool.config["source"], source);
        assert!(!pool.config.contains_key(&host.pool_owner));
        assert!(fake.calls().iter().all(|c| c.method == "GET"));
    }

    #[test]
    fn a_real_node_with_zfs_parent_dataset_creates_a_tagged_zfs_pool() {
        let dir = std::env::temp_dir().join(format!("orbit-zfs-pool-{}", uuid::Uuid::new_v4()));
        let mut s = settings("orbit-alt");
        s.instance_project = Some("alt-instances".into());
        s.zfs_parent_dataset = Some("fast".into());
        let Some(Step::InstanceHost(host)) = install(&s, Flavor::Development)
            .into_iter()
            .find(|st| matches!(st, Step::InstanceHost(_)))
        else {
            panic!("no host step")
        };
        let order = pool_order(&host, None, false, |_| None, |ds| Ok(ds == "fast"))
            .expect("the zfs pool order");
        assert_eq!(order.pool, "alt-instances");
        assert_eq!(order.driver, "zfs");
        assert_eq!(order.source.as_deref(), Some("fast/alt-instances"));
        assert_eq!(order.size, None);
        assert_eq!(order.config["user.orbit-alt.instance-host"], "true");

        // Missing parent dataset refuses before any Incus call.
        let err = pool_order(&host, None, false, |_| None, |_| Ok(false)).unwrap_err();
        assert!(err.starts_with("instance.host_unavailable:"), "{err}");
        assert!(
            err.contains("ZFS parent dataset fast does not exist"),
            "{err}"
        );
        // Pre-existing <parent>/<pool> dataset refuses before adopting it.
        let err = pool_order(
            &host,
            None,
            false,
            |_| None,
            |ds| Ok(ds == "fast" || ds == "fast/alt-instances"),
        )
        .unwrap_err();
        assert!(err.starts_with("instance.host_unavailable:"), "{err}");
        assert!(err.contains("fast/alt-instances"), "{err}");
        assert!(!dir.exists());
    }

    #[test]
    fn converge_pool_refuses_preexisting_zfs_dataset_and_keeps_owned_pool_converging() {
        let mut s = settings("orbit-alt");
        s.instance_project = Some("alt-instances".into());
        s.zfs_parent_dataset = Some("fast".into());
        let Some(Step::InstanceHost(host)) = install(&s, Flavor::Development)
            .into_iter()
            .find(|st| matches!(st, Step::InstanceHost(_)))
        else {
            panic!("no host step")
        };

        // 1. Pre-existing <parent>/<pool> dataset with no Incus pool: fails closed with zero POSTs.
        let fake = orbit_incus::fake::Fake::new();
        let err = converge_pool(
            &host,
            Some(&fake.socket()),
            false,
            |_| None,
            |ds| Ok(ds == "fast" || ds == "fast/alt-instances"),
        )
        .unwrap_err();
        assert!(err.starts_with("instance.host_unavailable:"), "{err}");
        assert!(err.contains("fast/alt-instances"), "{err}");
        assert!(
            fake.calls().iter().all(|c| c.method == "GET"),
            "refused before any Incus write: {:?}",
            fake.calls()
        );

        // 2. Clean parent without child dataset: creates pool tagged with owner key.
        let (changes, created) = converge_pool(
            &host,
            Some(&fake.socket()),
            false,
            |_| None,
            |ds| Ok(ds == "fast"),
        )
        .expect("fresh ZFS pool");
        assert_eq!(changes, 1);
        assert_eq!(created.driver, "zfs");
        assert_eq!(
            created
                .config
                .get("user.orbit-alt.instance-host")
                .map(String::as_str),
            Some("true")
        );

        // 3. Re-converge on existing owned pool (like fast/alt-instances): succeeds with 0 changes.
        let calls_before = fake.calls().len();
        let (changes, again) = converge_pool(
            &host,
            Some(&fake.socket()),
            false,
            |_| None,
            |ds| Ok(ds == "fast" || ds == "fast/alt-instances"),
        )
        .expect("owned ZFS pool converges");
        assert_eq!(changes, 0);
        assert_eq!(again.driver, "zfs");
        assert!(
            fake.calls()[calls_before..]
                .iter()
                .all(|c| c.method == "GET")
        );

        // 4. Existing Incus pool on fast/alt-instances owned by another prefix or unowned: fails closed.
        let foreign = orbit_incus::fake::Fake::new();
        foreign.insert(
            "/1.0/storage-pools/alt-instances",
            json!({
                "name": "alt-instances",
                "driver": "zfs",
                "config": {
                    "source": "fast/alt-instances",
                    "user.orbit.instance-host": "true"
                }
            }),
        );
        let err = converge_pool(
            &host,
            Some(&foreign.socket()),
            false,
            |_| None,
            |ds| Ok(ds == "fast" || ds == "fast/alt-instances"),
        )
        .unwrap_err();
        assert!(err.starts_with("instance.host_unavailable:"), "{err}");
        assert!(foreign.calls().iter().all(|c| c.method == "GET"));
    }

    #[test]
    fn bridge_order_disables_dnsmasq_dns_on_fresh_and_existing_bridges() {
        let fake = orbit_incus::fake::Fake::new();
        let mut order = bridge_order("orbitaltinst0", "10.253.2.1/24");
        order.socket = Some(fake.socket());
        assert_eq!(order.config["raw.dnsmasq"], "port=0");

        // Fresh bridge gets raw.dnsmasq=port=0.
        assert_eq!(orbit_incus::network_ensure(&order), Ok(1));
        let doc = fake
            .doc("/1.0/networks/orbitaltinst0?project=default")
            .expect("bridge");
        assert_eq!(doc["config"]["raw.dnsmasq"], "port=0");
        assert_eq!(orbit_incus::network_ensure(&order), Ok(0));

        // Existing bridge from an earlier install without raw.dnsmasq is patched on converge.
        let existing = orbit_incus::fake::Fake::new();
        existing.insert(
            "/1.0/networks/orbitaltinst0?project=default",
            json!({
                "name": "orbitaltinst0",
                "type": "bridge",
                "managed": true,
                "description": "",
                "config": {
                    "ipv4.address": "10.253.2.1/24",
                    "ipv4.nat": "true",
                    "ipv6.address": "none"
                },
                "used_by": []
            }),
        );
        let mut order = bridge_order("orbitaltinst0", "10.253.2.1/24");
        order.socket = Some(existing.socket());
        assert_eq!(orbit_incus::network_ensure(&order), Ok(1));
        assert!(existing.calls().iter().any(|c| c.method == "PATCH"));
        let doc = existing
            .doc("/1.0/networks/orbitaltinst0?project=default")
            .expect("patched bridge");
        assert_eq!(doc["config"]["raw.dnsmasq"], "port=0");
        assert_eq!(orbit_incus::network_ensure(&order), Ok(0));
    }

    #[test]
    fn a_pool_that_cannot_be_made_fails_the_role() {
        let dir = std::env::temp_dir().join(format!("orbit-pool-{}", uuid::Uuid::new_v4()));
        let host = nested_host(&dir);
        let ext4 = |_: &str| Some("ext2/ext3".to_owned());
        let no_zfs = |_: &str| Ok(false);
        let refused = pool_order(&host, None, true, ext4, no_zfs).unwrap_err();
        assert!(
            refused.starts_with("instance.host_unavailable:"),
            "{refused}"
        );
        assert!(refused.contains("must lie on btrfs"), "{refused}");
        // A file where the folder belongs.
        let blocked = nested_host(&dir.join("blocked"));
        std::fs::create_dir_all(dir.join("blocked")).unwrap();
        std::fs::write(&blocked.nested_source, "").unwrap();
        let refused =
            pool_order(&blocked, None, true, |_: &str| Some("btrfs".into()), no_zfs).unwrap_err();
        assert!(refused.contains("cannot make the pool folder"), "{refused}");
        // A real node without zfs_parent_dataset refuses and creates no folder.
        let real = pool_order(
            &nested_host(&dir.join("real")),
            None,
            false,
            |_: &str| Some("btrfs".into()),
            no_zfs,
        )
        .unwrap_err();
        assert!(real.starts_with("instance.host_unavailable:"), "{real}");
        assert!(real.contains("zfs_parent_dataset"), "{real}");
        assert!(!dir.join("real").exists());
        std::fs::remove_dir_all(&dir).ok();
    }

    fn prod_host(release_pool_size: Option<u64>, zfs_parent_dataset: Option<&str>) -> Host {
        let mut s = settings("orbit");
        s.release_pool_size = release_pool_size;
        s.zfs_parent_dataset = zfs_parent_dataset.map(str::to_owned);
        let Some(Step::InstanceHost(host)) = install(&s, Flavor::Production)
            .into_iter()
            .find(|st| matches!(st, Step::InstanceHost(_)))
        else {
            panic!("no app-prod host step")
        };
        *host
    }

    #[test]
    fn app_prod_real_host_creates_file_backed_btrfs_pool_with_default_and_custom_sizes() {
        const GIB: u64 = 1024 * 1024 * 1024;
        let fake = orbit_incus::fake::Fake::new();
        let host = prod_host(None, None);
        let (changes, pool) = converge_pool_with(
            &host,
            Some(&fake.socket()),
            false,
            PoolProbes {
                filesystem: &|_| None,
                zfs_exists: &|_| Ok(false),
                btrfs_ready: &|| Ok(()),
                host_free: &|_| Ok(50 * GIB),
                file_allocated: &|_| Ok(0),
            },
        )
        .expect("default 5 GiB btrfs pool created");
        assert_eq!(changes, 1);
        assert_eq!(pool.driver, "btrfs");
        assert_eq!(pool.config.get("size").map(String::as_str), Some("5GiB"));
        assert_eq!(
            pool.config.get("source").map(String::as_str),
            Some("/var/lib/incus/disks/orbit-releases.img")
        );
        assert_eq!(
            pool.config
                .get("user.orbit.instance-host")
                .map(String::as_str),
            Some("true")
        );

        // Repeat converge is idempotent (0 changes).
        let (changes, _) = converge_pool_with(
            &host,
            Some(&fake.socket()),
            false,
            PoolProbes {
                filesystem: &|_| None,
                zfs_exists: &|_| Ok(false),
                btrfs_ready: &|| Ok(()),
                host_free: &|_| Ok(50 * GIB),
                file_allocated: &|_| Ok(0),
            },
        )
        .expect("repeat converge");
        assert_eq!(changes, 0);

        // Custom 1 GiB pool works cleanly.
        let small_fake = orbit_incus::fake::Fake::new();
        let small = prod_host(Some(GIB), None);
        let (changes, pool) = converge_pool_with(
            &small,
            Some(&small_fake.socket()),
            false,
            PoolProbes {
                filesystem: &|_| None,
                zfs_exists: &|_| Ok(false),
                btrfs_ready: &|| Ok(()),
                host_free: &|_| Ok(10 * GIB),
                file_allocated: &|_| Ok(0),
            },
        )
        .expect("1 GiB btrfs pool created");
        assert_eq!(changes, 1);
        assert_eq!(pool.config.get("size").map(String::as_str), Some("1GiB"));

        // Creating a 5 GiB sparse pool on a host with only 5 GiB free (missing 512 MiB buffer)
        // refuses before any Incus write.
        let full_fake = orbit_incus::fake::Fake::new();
        let err = converge_pool_with(
            &host,
            Some(&full_fake.socket()),
            false,
            PoolProbes {
                filesystem: &|_| None,
                zfs_exists: &|_| Ok(false),
                btrfs_ready: &|| Ok(()),
                host_free: &|_| {
                    Ok(5 * GIB + crate::executor::storage::HOST_FS_SAFETY_BUFFER_BYTES - 1)
                },
                file_allocated: &|_| Ok(0),
            },
        )
        .unwrap_err();
        assert!(err.starts_with("storage.insufficient_host_space:"), "{err}");
        assert!(full_fake.calls().iter().all(|c| c.method == "GET"));

        // Missing btrfs kernel support refuses before any Incus write.
        let err_fake = orbit_incus::fake::Fake::new();
        let err = converge_pool_with(
            &host,
            Some(&err_fake.socket()),
            false,
            PoolProbes {
                filesystem: &|_| None,
                zfs_exists: &|_| Ok(false),
                btrfs_ready: &|| {
                    Err("instance.host_unavailable: btrfs kernel support is unavailable".into())
                },
                host_free: &|_| Ok(50 * GIB),
                file_allocated: &|_| Ok(0),
            },
        )
        .unwrap_err();
        assert!(err.contains("btrfs kernel support"), "{err}");
        assert!(err_fake.calls().iter().all(|c| c.method == "GET"));
    }

    #[test]
    fn app_prod_converge_expands_btrfs_pool_when_larger_and_never_shrinks() {
        const GIB: u64 = 1024 * 1024 * 1024;
        let fake = orbit_incus::fake::Fake::new();
        fake.insert(
            "/1.0/storage-pools/orbit-releases",
            json!({
                "name": "orbit-releases",
                "driver": "btrfs",
                "config": {
                    "source": "/var/lib/incus/disks/orbit-releases.img",
                    "size": "5GiB",
                    "user.orbit.instance-host": "true",
                }
            }),
        );
        fake.insert(
            "/1.0/storage-pools/orbit-releases/resources",
            json!({"space": {"total": 5 * GIB, "used": 400 * 1024 * 1024}}),
        );

        // Smaller target (1 GiB < 5 GiB): never shrinks, 0 changes, no PATCH.
        let smaller = prod_host(Some(GIB), None);
        let (changes, pool) = converge_pool_with(
            &smaller,
            Some(&fake.socket()),
            false,
            PoolProbes {
                filesystem: &|_| None,
                zfs_exists: &|_| Ok(false),
                btrfs_ready: &|| Ok(()),
                host_free: &|_| Ok(50 * GIB),
                file_allocated: &|_| Ok(GIB),
            },
        )
        .expect("smaller target stays non-destructive");
        assert_eq!(changes, 0);
        assert_eq!(pool.config.get("size").map(String::as_str), Some("5GiB"));
        assert!(fake.calls().iter().all(|c| c.method == "GET"));

        // Sparse overcommit during converge: 12 GiB target with 1 GiB allocated needs 11.5 GiB,
        // so 8 GiB free refuses before any PATCH.
        let larger = prod_host(Some(12 * GIB), None);
        let err = converge_pool_with(
            &larger,
            Some(&fake.socket()),
            false,
            PoolProbes {
                filesystem: &|_| None,
                zfs_exists: &|_| Ok(false),
                btrfs_ready: &|| Ok(()),
                host_free: &|_| Ok(8 * GIB),
                file_allocated: &|_| Ok(GIB),
            },
        )
        .unwrap_err();
        assert!(err.starts_with("storage.insufficient_host_space:"), "{err}");
        assert!(fake.calls().iter().all(|c| c.method == "GET"));

        // Larger target (12 GiB > 5 GiB) with enough host free space: expands online via PATCH.
        let (changes, pool) = converge_pool_with(
            &larger,
            Some(&fake.socket()),
            false,
            PoolProbes {
                filesystem: &|_| None,
                zfs_exists: &|_| Ok(false),
                btrfs_ready: &|| Ok(()),
                host_free: &|_| Ok(50 * GIB),
                file_allocated: &|_| Ok(GIB),
            },
        )
        .expect("larger target expands pool");
        assert_eq!(changes, 1);
        assert_eq!(pool.config.get("size").map(String::as_str), Some("12GiB"));
        assert!(fake.calls().iter().any(|c| c.method == "PATCH"));
    }

    #[test]
    fn app_prod_existing_zfs_pool_is_safe_with_zfs_parent_dataset_and_enforces_btrfs_once_cleared()
    {
        let fake = orbit_incus::fake::Fake::new();
        fake.insert(
            "/1.0/storage-pools/orbit-releases",
            json!({
                "name": "orbit-releases",
                "driver": "zfs",
                "config": {
                    "source": "fast/orbit-releases",
                    "user.orbit.instance-host": "true",
                }
            }),
        );

        // Pre-migration live app-prod: zfs_parent_dataset still set -> converges safely with 0 changes.
        let pre_migration = prod_host(None, Some("fast"));
        let (changes, pool) = converge_pool_with(
            &pre_migration,
            Some(&fake.socket()),
            false,
            PoolProbes {
                filesystem: &|_| None,
                zfs_exists: &|ds| Ok(ds == "fast" || ds == "fast/orbit-releases"),
                btrfs_ready: &|| Ok(()),
                host_free: &|_| Ok(0),
                file_allocated: &|_| Ok(0),
            },
        )
        .expect("pre-migration zfs pool stays healthy");
        assert_eq!(changes, 0);
        assert_eq!(pool.driver, "zfs");

        // Once zfs_parent_dataset is cleared while pool is still zfs -> refuses non-destructively.
        let cleared = prod_host(None, None);
        let err = converge_pool_with(
            &cleared,
            Some(&fake.socket()),
            false,
            PoolProbes {
                filesystem: &|_| None,
                zfs_exists: &|_| Ok(false),
                btrfs_ready: &|| Ok(()),
                host_free: &|_| Ok(0),
                file_allocated: &|_| Ok(0),
            },
        )
        .unwrap_err();
        assert!(
            err.starts_with("instance.pool_driver_unsupported:"),
            "{err}"
        );
        // Never deletes or mutates the existing pool.
        assert!(fake.calls().iter().all(|c| c.method == "GET"));
    }

    #[test]
    fn zram_swap_sizing_and_drift_state() {
        const GIB: u64 = 1024 * 1024 * 1024;
        // 4 GiB host -> 2 GiB zram; odd KiB aligns down to 4 KiB page.
        assert_eq!(
            zram_swap_size_bytes("MemTotal:        4194304 kB\n"),
            Ok(2 * GIB)
        );
        assert_eq!(
            zram_swap_size_bytes("MemTotal:        3997695 kB\n"),
            Ok((3_997_695 * 1024 / 2) & !4095)
        );
        assert!(!parse_active_swaps(
            "Filename\tType\tSize\tUsed\tPriority\n"
        ));
        assert!(parse_active_swaps(
            "Filename\tType\tSize\tUsed\tPriority\n/dev/zram0\tpartition\t2097148\t0\t100\n"
        ));

        // Drift helper: skips when nested, non-prod, or kernel lacks zram; flags when zram exists
        // and swap is inactive.
        assert_eq!(swap_check_state_with(true, true, || false, || true), None);
        assert_eq!(swap_check_state_with(false, false, || false, || true), None);
        assert_eq!(
            swap_check_state_with(false, true, || true, || false),
            Some(true)
        );
        assert_eq!(
            swap_check_state_with(false, true, || false, || true),
            Some(false)
        );
        assert_eq!(swap_check_state_with(false, true, || false, || false), None);
    }

    const SWAPS_EMPTY: &str = "Filename\tType\tSize\tUsed\tPriority\n";
    const SWAPS_ZRAM: &str =
        "Filename\tType\tSize\tUsed\tPriority\n/dev/zram0\tpartition\t2097148\t0\t100\n";
    /// The size a 4 GiB host gets.
    const ZRAM_SIZE: u64 = 2 * 1024 * 1024 * 1024;

    /// A scratch unit, `/proc/meminfo`, `/proc/swaps` and agent folder, with a recording systemd.
    struct ZramHost {
        dir: tempfile::TempDir,
        helper: super::super::zram_unit::Helper,
        owner: u32,
        enabled: std::cell::Cell<bool>,
        calls: std::cell::RefCell<Vec<String>>,
    }

    impl ZramHost {
        fn new() -> Self {
            use std::os::unix::fs::{MetadataExt, PermissionsExt};
            let dir = tempfile::tempdir().unwrap();
            let root = dir.path();
            std::fs::write(root.join("meminfo"), "MemTotal:        4194304 kB\n").unwrap();
            std::fs::write(root.join("swaps"), SWAPS_EMPTY).unwrap();
            let folder = root.join("agent");
            for version in ["1.0", "2.0"] {
                let bin = folder.join(version).join("bin");
                std::fs::create_dir_all(&bin).unwrap();
                std::fs::write(bin.join("orbit-agent"), version).unwrap();
                std::fs::set_permissions(
                    bin.join("orbit-agent"),
                    std::fs::Permissions::from_mode(0o755),
                )
                .unwrap();
            }
            std::fs::set_permissions(&folder, std::fs::Permissions::from_mode(0o755)).unwrap();
            let owner = std::fs::metadata(&folder).unwrap().uid();
            let host = Self {
                helper: super::super::zram_unit::Helper::new(folder.to_str().unwrap()),
                dir,
                owner,
                enabled: std::cell::Cell::new(false),
                calls: std::cell::RefCell::default(),
            };
            host.run_from("1.0");
            host
        }

        /// Makes the running agent `<folder>/<version>/bin/orbit-agent`, as `/proc/self/exe` names it.
        fn run_from(&self, version: &str) {
            let running = self.dir.path().join("exe");
            let _ = std::fs::remove_file(&running);
            std::os::unix::fs::symlink(
                self.helper.folder.join(version).join("bin/orbit-agent"),
                running,
            )
            .unwrap();
        }

        fn unit(&self) -> std::path::PathBuf {
            self.dir.path().join("zram-swap.service")
        }

        fn set_swaps(&self, swaps: &str) {
            std::fs::write(self.dir.path().join("swaps"), swaps).unwrap();
        }

        fn helper_text(&self) -> Option<String> {
            std::fs::read_to_string(&self.helper.path).ok()
        }

        fn converge(&self, nested: bool, zram: bool) -> Result<bool, String> {
            let (unit, meminfo, swaps, running) = (
                self.unit(),
                self.dir.path().join("meminfo"),
                self.dir.path().join("swaps"),
                self.dir.path().join("exe"),
            );
            let paths = ZramSwapPaths {
                unit: &unit,
                meminfo: &meminfo,
                swaps: &swaps,
                helper: &self.helper,
                running: &running,
                owner: self.owner,
            };
            converge_zram_swap_with(&paths, nested, || zram, self)
        }

        fn calls(&self) -> Vec<String> {
            self.calls.take()
        }
    }

    impl ZramUnitControl for ZramHost {
        fn is_enabled(&self) -> bool {
            self.enabled.get()
        }
        fn enable(&self) -> Result<(), String> {
            self.calls.borrow_mut().push("enable".into());
            self.enabled.set(true);
            Ok(())
        }
        fn reload(&self) -> Result<(), String> {
            self.calls.borrow_mut().push("daemon-reload".into());
            Ok(())
        }
        fn activate(&self, reload: bool) -> Result<(), String> {
            if reload {
                self.reload()?;
            }
            self.calls.borrow_mut().push("enable+restart".into());
            self.enabled.set(true);
            Ok(())
        }
    }

    #[test]
    fn zram_converge_skips_nested_unavailable_and_foreign_swap_hosts() {
        let host = ZramHost::new();
        assert_eq!(host.converge(true, true), Ok(false));
        assert_eq!(host.converge(false, false), Ok(false));
        host.set_swaps(SWAPS_ZRAM);
        assert_eq!(host.converge(false, true), Ok(false));
        assert!(!host.unit().exists());
        assert_eq!(host.helper_text(), None, "no executable without a unit");
        assert!(host.calls().is_empty());
    }

    #[test]
    fn zram_converge_installs_then_repeats_without_restarting() {
        let host = ZramHost::new();
        assert_eq!(host.converge(false, true), Ok(true));
        let unit = std::fs::read_to_string(host.unit()).unwrap();
        assert_eq!(
            unit,
            super::super::zram_unit::render(&host.helper.path, ZRAM_SIZE)
        );
        assert_eq!(host.helper_text().as_deref(), Some("1.0"));
        assert_eq!(host.calls(), ["daemon-reload", "enable+restart"]);
        host.set_swaps(SWAPS_ZRAM);
        assert_eq!(host.converge(false, true), Ok(false));
        assert!(host.calls().is_empty(), "active swap is never restarted");
        // Disabled since: enabled again, still not restarted.
        host.enabled.set(false);
        assert_eq!(host.converge(false, true), Ok(true));
        assert_eq!(host.calls(), ["enable"]);
    }

    #[test]
    fn zram_converge_refreshes_the_executable_and_survives_rollback_and_pruning() {
        let host = ZramHost::new();
        host.converge(false, true).unwrap();
        host.set_swaps(SWAPS_ZRAM);
        host.enabled.set(true);
        host.calls();
        // A newer agent relinks the executable to itself, without touching the unit or the swap.
        host.run_from("2.0");
        let unit = std::fs::read_to_string(host.unit()).unwrap();
        assert_eq!(host.converge(false, true), Ok(true));
        assert_eq!(host.helper_text().as_deref(), Some("2.0"));
        assert_eq!(std::fs::read_to_string(host.unit()).unwrap(), unit);
        assert!(host.calls().is_empty());
        assert_eq!(
            host.converge(false, true),
            Ok(false),
            "already the running agent"
        );
        // Pruning version 2.0 and rolling back to 1.0 leave the executable whole.
        std::fs::remove_dir_all(host.helper.folder.join("2.0")).unwrap();
        assert_eq!(host.helper_text().as_deref(), Some("2.0"));
        // Swap off and the executable gone: converge publishes it again and restarts the unit.
        host.run_from("1.0");
        std::fs::remove_file(&host.helper.path).unwrap();
        host.set_swaps(SWAPS_EMPTY);
        assert_eq!(host.converge(false, true), Ok(true));
        assert_eq!(host.helper_text().as_deref(), Some("1.0"));
        assert_eq!(host.calls(), ["enable+restart"]);
    }

    #[test]
    fn zram_converge_migrates_stock_units_and_leaves_foreign_ones() {
        let size = 1_028_358_144;
        for legacy in super::super::zram_unit::tests::legacy(size) {
            // Active swap: replaced with the same size and reloaded, never restarted.
            let host = ZramHost::new();
            std::fs::write(host.unit(), &legacy).unwrap();
            host.set_swaps(SWAPS_ZRAM);
            host.enabled.set(true);
            assert_eq!(host.converge(false, true), Ok(true));
            assert_eq!(
                std::fs::read_to_string(host.unit()).unwrap(),
                super::super::zram_unit::render(&host.helper.path, size)
            );
            assert_eq!(host.calls(), ["daemon-reload"]);
            assert_eq!(host.converge(false, true), Ok(false));
            // Swap off: replaced and started.
            let host = ZramHost::new();
            std::fs::write(host.unit(), &legacy).unwrap();
            assert_eq!(host.converge(false, true), Ok(true));
            assert_eq!(host.calls(), ["daemon-reload", "enable+restart"]);
            // Kernel without zram and swap off: left as it is.
            let host = ZramHost::new();
            std::fs::write(host.unit(), &legacy).unwrap();
            assert_eq!(host.converge(false, false), Ok(false));
            assert_eq!(std::fs::read_to_string(host.unit()).unwrap(), legacy);
            // An edited copy is the operator's: never rewritten, enabled or restarted.
            for edited in [
                format!("{legacy}# local\n"),
                legacy.replace("-p 100", "-p 50"),
            ] {
                for swaps in [SWAPS_EMPTY, SWAPS_ZRAM] {
                    let host = ZramHost::new();
                    std::fs::write(host.unit(), &edited).unwrap();
                    host.set_swaps(swaps);
                    assert_eq!(host.converge(false, true), Ok(false));
                    assert_eq!(std::fs::read_to_string(host.unit()).unwrap(), edited);
                    assert!(host.calls().is_empty());
                    assert_eq!(host.helper_text(), None);
                }
            }
        }
    }

    #[test]
    fn zram_converge_refuses_an_executable_it_cannot_trust() {
        use std::os::unix::fs::PermissionsExt;
        // A running binary outside the agent folder's versions.
        let host = ZramHost::new();
        let elsewhere = host.dir.path().join("orbit-agent");
        std::fs::write(&elsewhere, "x").unwrap();
        let running = host.dir.path().join("exe");
        std::fs::remove_file(&running).unwrap();
        std::os::unix::fs::symlink(&elsewhere, &running).unwrap();
        let err = host.converge(false, true).unwrap_err();
        assert!(err.contains("is not an agent version"), "{err}");
        assert!(!host.unit().exists());
        // A binary others may write.
        let host = ZramHost::new();
        let binary = host.helper.folder.join("1.0/bin/orbit-agent");
        std::fs::set_permissions(&binary, std::fs::Permissions::from_mode(0o757)).unwrap();
        let err = host.converge(false, true).unwrap_err();
        assert!(err.contains("writable only by it"), "{err}");
        assert_eq!(host.helper_text(), None);
        // An agent folder others may write.
        let host = ZramHost::new();
        std::fs::set_permissions(&host.helper.folder, std::fs::Permissions::from_mode(0o775))
            .unwrap();
        let err = host.converge(false, true).unwrap_err();
        assert!(err.contains("writable only by it"), "{err}");
        // A binary of another owner.
        let host = ZramHost::new();
        let other = ZramHost {
            owner: host.owner + 1,
            ..host
        };
        let err = other.converge(false, true).unwrap_err();
        assert!(err.contains("must be owned by uid"), "{err}");
        assert!(!other.unit().exists());
    }

    #[test]
    fn zfs_arc_cap_uses_orbit_default_never_raises_and_honors_override() {
        // 32 GiB host: 1/8 = 4 GiB.
        let mem32 = "MemTotal:       33554432 kB\nMemFree:        1000000 kB\n";
        assert_eq!(size_arc_cap(mem32, None, None), Ok(4 * 1024 * 1024 * 1024));
        assert_eq!(
            size_arc_cap(mem32, Some(0), None),
            Ok(4 * 1024 * 1024 * 1024)
        );
        // Never raises a lower running cap (e.g. 2 GiB on a loop pool).
        assert_eq!(
            size_arc_cap(mem32, Some(2 * 1024 * 1024 * 1024), None),
            Ok(2 * 1024 * 1024 * 1024)
        );
        // Lowers a higher running cap (e.g. 8 GiB -> 4 GiB).
        assert_eq!(
            size_arc_cap(mem32, Some(8 * 1024 * 1024 * 1024), None),
            Ok(4 * 1024 * 1024 * 1024)
        );
        // 4 GiB host: 1/8 = 512 MiB -> clamped to 1 GiB minimum.
        let mem4 = "MemTotal:        4194304 kB\n";
        assert_eq!(size_arc_cap(mem4, None, None), Ok(MIN_DEFAULT_ARC_MAX));
        // Explicit role setting overrides default.
        assert_eq!(
            size_arc_cap(
                mem32,
                Some(2 * 1024 * 1024 * 1024),
                Some(6 * 1024 * 1024 * 1024)
            ),
            Ok(6 * 1024 * 1024 * 1024)
        );
    }

    #[test]
    fn network_cidr_masks_host_bits() {
        assert_eq!(
            network_cidr("10.253.2.1/24"),
            Ok("10.253.2.0/24".to_owned())
        );
        assert_eq!(
            network_cidr("10.253.15.254/24"),
            Ok("10.253.15.0/24".to_owned())
        );
        assert!(network_cidr("10.253.2.1").is_err());
    }

    #[test]
    fn the_bridge_takes_the_first_untouched_subnet() {
        assert_eq!(free_subnet(""), Some("10.253.0".into()));
        assert_eq!(
            free_subnet("inet 10.253.0.1/24 brd\n10.253.1.0/24 dev x"),
            Some("10.253.2".into())
        );
        assert_eq!(free_subnet("10.253.10.5"), Some("10.253.0".into()));
    }

    fn container(name: &str, status: &str, pinned: Option<&str>) -> serde_json::Value {
        let mut eth0 = json!({"type": "nic", "network": "orbit-br0"});
        if let Some(ip) = pinned {
            eth0["ipv4.address"] = json!(ip);
        }
        json!({"name": name, "type": "container", "status": status, "expanded_devices": {"eth0": eth0}})
    }

    fn recorded(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
        pairs
            .iter()
            .map(|(n, ip)| ((*n).to_owned(), (*ip).to_owned()))
            .collect()
    }

    #[test]
    fn converge_pins_a_running_unpinned_container_at_its_recorded_address() {
        let items = [container("instance-6413", "Running", None)];
        let mut pins = Vec::new();
        let out = pin_running_addresses(
            &mut Maintenance::development(),
            &items,
            "orbit",
            &recorded(&[("instance-6413", "10.253.0.30")]),
            |_| Ok(Some("10.253.0.30".into())),
            |name, ip| {
                pins.push((name.to_owned(), ip.to_owned()));
                Ok(None)
            },
        );
        assert!(out.pinned);
        assert!(out.problems.is_empty(), "{out:?}");
        assert_eq!(
            pins,
            [("instance-6413".to_owned(), "10.253.0.30".to_owned())]
        );
    }

    #[test]
    fn converge_leaves_pinned_stopped_and_unrecorded_containers_alone() {
        // Instance IDs no other test holds: converge takes each container's process-wide instance lock, and a parallel
        // test holding the same ID would make it skip that container.
        let items = [
            container("instance-6433", "Running", Some("10.253.0.30")),
            container("instance-6434", "Stopped", None),
            container("instance-6435", "Frozen", None),
            container("instance-6436", "Running", None),
        ];
        let out = pin_running_addresses(
            &mut Maintenance::development(),
            &items,
            "orbit",
            &recorded(&[
                ("instance-6433", "10.253.0.30"),
                ("instance-6434", "10.253.0.40"),
                ("instance-6435", "10.253.0.50"),
            ]),
            |name| panic!("read {name}"),
            |name, _| panic!("pin {name}"),
        );
        assert_eq!(out, Pins::default());
    }

    #[test]
    fn converge_reports_a_container_off_its_recorded_address_and_pins_nothing() {
        let items = [
            container("instance-6453", "Running", None),
            container("instance-6454", "Running", None),
        ];
        let mut pins = Vec::new();
        let out = pin_running_addresses(
            &mut Maintenance::development(),
            &items,
            "orbit",
            &recorded(&[
                ("instance-6453", "10.253.0.30"),
                ("instance-6454", "10.253.0.40"),
            ]),
            |name| {
                Ok(Some(if name == "instance-6453" {
                    "10.253.0.99".into()
                } else {
                    "10.253.0.40".into()
                }))
            },
            |name, ip| {
                pins.push((name.to_owned(), ip.to_owned()));
                Ok(None)
            },
        );
        // The other container is still pinned; the drifted one is reported by name, not pinned.
        assert!(out.pinned);
        assert_eq!(
            pins,
            [("instance-6454".to_owned(), "10.253.0.40".to_owned())]
        );
        assert_eq!(out.problems.len(), 1, "{out:?}");
        let problem = &out.problems["instance-6453"];
        assert!(problem.contains("orbit/instance-6453"), "{problem}");
        assert!(problem.contains("instance.address_changed"), "{problem}");
        assert!(problem.contains("10.253.0.99") && problem.contains("10.253.0.30"));
    }

    /// A container that is booting or going to sleep holds no address yet: it is skipped, not a problem, and the
    /// containers after it are still pinned.
    #[test]
    fn converge_skips_a_container_that_holds_no_address_yet() {
        let items = [
            container("instance-6493", "Running", None),
            container("instance-6494", "Running", None),
        ];
        let mut pins = Vec::new();
        let out = pin_running_addresses(
            &mut Maintenance::development(),
            &items,
            "orbit",
            &recorded(&[
                ("instance-6493", "10.253.0.30"),
                ("instance-6494", "10.253.0.40"),
            ]),
            |name| Ok((name == "instance-6494").then(|| "10.253.0.40".into())),
            |name, ip| {
                pins.push((name.to_owned(), ip.to_owned()));
                Ok(None)
            },
        );
        assert!(out.problems.is_empty(), "{out:?}");
        assert_eq!(out.skipped, BTreeSet::from(["instance-6493".to_owned()]));
        assert_eq!(
            pins,
            [("instance-6494".to_owned(), "10.253.0.40".to_owned())]
        );
    }

    /// Production containers from before each flavor had its own guard, sleeping ones too, move to theirs once. Their
    /// own ACL and reserved address stay.
    #[test]
    fn production_containers_leave_the_development_guard_once() {
        let s = settings("orbit");
        let Some(Step::InstanceHost(host)) = install(&s, Flavor::Production)
            .into_iter()
            .find(|step| matches!(step, Step::InstanceHost(_)))
        else {
            panic!("no release host");
        };
        assert_eq!(host.guard_acl, "orbit-releases");
        let project = &host.project;
        let fake = orbit_incus::fake::Fake::new();
        let local = Local::at(&fake.socket());
        let url = |name: &str| format!("/1.0/instances/{name}?project={project}");
        let nic = |acls: &str| {
            json!({"eth0": {"type": "nic", "network": "orbitinst0", "ipv4.address": "10.253.2.9",
                "security.acls": acls}})
        };
        let names = [
            (
                "instance-901471-abc",
                "Running",
                nic("orbit-instances,orbit-instance-901471"),
            ),
            (
                "instance-901472-abc",
                "Frozen",
                nic("orbit-instances,orbit-instance-901472"),
            ),
            ("prepare-instance-901473", "Stopped", nic("orbit-instances")),
            (
                "instance-901474-abc",
                "Running",
                nic("orbit-releases,orbit-instance-901474"),
            ),
            // It takes the profile's NIC.
            ("instance-901475-abc", "Running", json!({})),
        ];
        for (name, status, devices) in &names {
            fake.insert(
                &url(name),
                json!({"name": name, "type": "container", "status": status, "config": {}, "devices": devices}),
            );
        }
        let list = || -> Vec<Value> {
            let items: Vec<_> = names
                .iter()
                .map(|(name, ..)| fake.doc(&url(name)).unwrap())
                .collect();
            fake.insert(
                &format!("/1.0/instances?project={project}&recursion=1"),
                json!(items),
            );
            items
        };
        let left = || {
            list();
            read_shared_guards(&local, project, "orbit-instances").unwrap()
        };
        let converge = |items: &[Value]| {
            converge_guards(
                &mut Maintenance::default(),
                items,
                &host,
                |name| {
                    Ok(fake
                        .doc(&url(name))
                        .map(|c| c["status"].as_str().unwrap().into()))
                },
                |request| {
                    orbit_incus::device_ensure(&orbit_incus::DeviceRequest {
                        socket: Some(fake.socket()),
                        ..request.clone()
                    })
                    .map_err(|f| f.detail)
                },
            )
        };
        assert_eq!(left().len(), 3);
        assert_eq!(converge(&list()), (true, vec![]));
        assert!(left().is_empty());
        let acls = |name: &str| fake.doc(&url(name)).unwrap()["devices"]["eth0"].clone();
        assert_eq!(
            acls("instance-901472-abc"),
            json!({"type": "nic", "network": "orbitinst0", "ipv4.address": "10.253.2.9",
                "security.acls": "orbit-releases,orbit-instance-901472"})
        );
        assert_eq!(
            acls("prepare-instance-901473")["security.acls"],
            "orbit-releases"
        );
        let calls = fake.calls().len();
        assert_eq!(converge(&list()), (false, vec![]));
        assert_eq!(fake.calls().len(), calls, "a repeat asks Incus nothing");

        // One that fails is named and stops no other.
        for name in ["instance-901471-abc", "instance-901472-abc"] {
            let mut doc = fake.doc(&url(name)).unwrap();
            doc["devices"]["eth0"]["security.acls"] = json!("orbit-instances");
            fake.insert(&url(name), doc);
        }
        let mut moved = Vec::new();
        let (changed, problems) = converge_guards(
            &mut Maintenance::default(),
            &list(),
            &host,
            |_| Ok(Some("Running".into())),
            |request| {
                if request.instance.starts_with("instance-901471") {
                    return Err("Incus down".into());
                }
                moved.push(request.instance.clone());
                Ok(1)
            },
        );
        assert!(changed);
        assert_eq!(moved, ["instance-901472-abc"]);
        assert_eq!(
            problems,
            [format!(
                "{project}/instance-901471-abc: guard ACL: Incus down"
            )]
        );
    }

    /// Existing nested containers, whatever state they rest in, get the node's CPU limit once; then nothing drifts.
    #[test]
    fn nested_containers_converge_their_cpu_limit_once_and_then_do_not_drift() {
        use crate::executor::instance::{build_jobs, nested, nested_cpus};
        let project = "orbit-nested";
        for (host, wanted, jobs) in [(16, "8", 8), (6, "6", 6), (4, "4", 4)] {
            let fake = orbit_incus::fake::Fake::new();
            let local = Local::at(&fake.socket());
            let url = |name: &str| format!("/1.0/instances/{name}?project={project}");
            let names = [
                ("instance-901461", "Running", Some("2")),
                ("instance-901462", "Stopped", Some("2")),
                ("instance-901463", "Frozen", None),
                ("instance-901464", "Running", Some(wanted)),
                // Not a container of an Instance: every copy of a replica gets its own limit.
                ("replica-1", "Stopped", Some("2")),
                ("instance-901465", "Stopping", Some("2")),
            ];
            for (name, status, cpus) in names {
                let mut config = json!({"limits.memory": "24GiB"});
                if let Some(cpus) = cpus {
                    config["limits.cpu"] = json!(cpus);
                }
                fake.insert(
                    &url(name),
                    json!({"name": name, "type": "container", "status": status, "config": config}),
                );
            }
            let list = || -> Vec<Value> {
                let items: Vec<_> = names
                    .iter()
                    .map(|(name, ..)| fake.doc(&url(name)).unwrap())
                    .collect();
                fake.insert(
                    &format!("/1.0/instances?project={project}&recursion=1"),
                    json!(items),
                );
                items
            };
            let cpus = nested_cpus(host);
            assert_eq!(cpus, wanted);
            let converge = |items: &[Value]| {
                converge_nested_cpus(
                    &mut Maintenance::development(),
                    items,
                    project,
                    &cpus,
                    |name| {
                        Ok(fake
                            .doc(&url(name))
                            .map(|c| c["status"].as_str().unwrap().into()))
                    },
                    |name| nested::ensure_cpus(Some(&fake.socket()), project, name, &cpus),
                )
            };
            let drifted = || {
                list();
                let limits = read_cpu_limits(&local, project).unwrap();
                assert_eq!(limits.len(), 4);
                limits
                    .into_iter()
                    .filter(|(_, limit)| limit.as_deref() != Some(wanted))
                    .count()
            };
            assert_eq!(drifted(), 3);
            assert_eq!(converge(&list()), (true, vec![]));
            assert_eq!(drifted(), 0);
            let config = fake.doc(&url("instance-901461")).unwrap()["config"].clone();
            assert_eq!(
                config,
                json!({"limits.memory": "24GiB", "limits.cpu": wanted})
            );
            // What Conn Server's unit and a task's command read next.
            let config = serde_json::from_value(config).unwrap();
            assert_eq!(build_jobs::from_config(&config), Ok(jobs));
            for name in ["replica-1", "instance-901465"] {
                assert_eq!(fake.doc(&url(name)).unwrap()["config"]["limits.cpu"], "2");
            }
            let calls = fake.calls().len();
            assert_eq!(converge(&list()), (false, vec![]));
            assert_eq!(fake.calls().len(), calls, "a repeat asks Incus nothing");
        }
    }

    #[test]
    fn a_busy_gone_or_failing_nested_container_keeps_the_others_cpu_limit_converging() {
        let mut items = [
            "instance-901471",
            "instance-901472",
            "instance-901473",
            "instance-901474",
        ]
        .map(|name| container(name, "Running", None));
        for item in &mut items {
            item["config"] = json!({"limits.cpu": "4"});
        }
        let mut run = Maintenance::development();
        let order = instance_lock::hold(901_471);
        let mut set = Vec::new();
        let (changed, problems) = converge_nested_cpus(
            &mut run,
            &items,
            "orbit-nested",
            "8",
            |name| Ok((name != "instance-901472").then(|| "Running".to_owned())),
            |name| {
                if name == "instance-901473" {
                    return Err("incus.api_failed: HTTP 500".into());
                }
                assert!(instance_lock::try_hold(901_474).is_none(), "under its lock");
                set.push(name.to_owned());
                Ok(true)
            },
        );
        drop(order);
        assert!(changed);
        assert_eq!(set, ["instance-901474"]);
        assert_eq!(
            problems,
            ["orbit-nested/instance-901473: limits.cpu: incus.api_failed: HTTP 500"]
        );
        assert!(run.busy.contains_key("instance-901471"));
        assert_eq!(run.skipped, BTreeSet::from(["instance-901473".to_owned()]));
    }

    /// An unpinned container stays recorded until a converge pins it or it is gone; a skipped one keeps its record.
    #[test]
    fn address_problems_are_recorded_until_the_container_is_pinned_or_gone() {
        let dir =
            std::env::temp_dir().join(format!("orbit-address-problems-{}", std::process::id()));
        let dir = dir.to_str().unwrap();
        let _ = std::fs::remove_dir_all(dir);
        let mut pins = Pins::default();
        pins.problems.insert(
            "instance-3".into(),
            "orbit/instance-3: instance.address_changed".into(),
        );
        pins.problems.insert(
            "instance-4".into(),
            "orbit/instance-4: read address: timeout".into(),
        );
        record_address_problems(dir, "orbit", &pins).unwrap();
        assert_eq!(
            recorded_problems(dir, "orbit")
                .into_keys()
                .collect::<Vec<_>>(),
            ["instance-3", "instance-4"]
        );

        // instance-3 is booting now (skipped); instance-4 was pinned.
        let pins = Pins {
            skipped: BTreeSet::from(["instance-3".to_owned()]),
            ..Pins::default()
        };
        record_address_problems(dir, "orbit", &pins).unwrap();
        assert_eq!(
            recorded_problems(dir, "orbit"),
            BTreeMap::from([(
                "instance-3".to_owned(),
                "orbit/instance-3: instance.address_changed".to_owned()
            )])
        );

        record_address_problems(dir, "orbit", &Pins::default()).unwrap();
        assert!(recorded_problems(dir, "orbit").is_empty());
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn converge_existing_instances_converges_no_dns_skips_builds_and_isolates_container_failures() {
        let items = vec![
            json!({"name": "instance-1", "type": "container", "status": "Running"}),
            json!({"name": "instance-2", "type": "container", "status": "Stopped"}),
            json!({"name": "orbit-image-build", "type": "container", "status": "Running"}),
            json!({"name": "vm-1", "type": "virtual-machine", "status": "Running"}),
        ];
        let mut seen = Vec::new();
        let (changed, problems) = converge_existing_containers(
            &mut Maintenance::development(),
            &items,
            "alt-instances",
            "no-dns/wait-online",
            false,
            |name, running| {
                seen.push((name.to_owned(), running));
                Ok(name == "instance-2")
            },
        )
        .unwrap();
        assert!(changed);
        assert!(problems.is_empty());
        assert_eq!(
            seen,
            vec![("instance-1".into(), true), ("instance-2".into(), false)]
        );

        let (changed, problems) = converge_existing_containers(
            &mut Maintenance::development(),
            &items,
            "alt-instances",
            "no-dns/wait-online",
            false,
            |name, _| {
                if name == "instance-1" {
                    Err("incus.exec_failed".into())
                } else {
                    Ok(true)
                }
            },
        )
        .expect("single-container failure is isolated so healthy siblings still converge");
        assert!(changed);
        assert_eq!(problems.len(), 1);
        assert!(
            problems[0].contains("alt-instances/instance-1"),
            "{problems:?}"
        );
    }

    #[test]
    fn converge_existing_containers_retries_transient_incus_5xx_with_backoff() {
        let items = vec![
            json!({"name": "instance-178", "type": "container", "status": "Running"}),
            json!({"name": "instance-179", "type": "container", "status": "Running"}),
        ];
        let mut sleeps = Vec::new();
        let mut attempts: BTreeMap<String, usize> = BTreeMap::new();
        let (changed, problems) = converge_existing_containers_with_retry(
            &mut Maintenance::development(),
            &items,
            "orbit-nested",
            "no-dns/wait-online",
            true,
            &CONTAINER_CONVERGE_5XX_BACKOFF,
            |d| sleeps.push(d),
            |_| Ok(Some("Running".to_owned())),
            |name, _| {
                let n = attempts.entry(name.to_owned()).or_default();
                *n += 1;
                if name == "instance-178" && *n <= 2 {
                    return Err(
                        "incus.api_failed: HEAD /1.0/instances/instance-178/files?project=orbit-nested&path=%2Fetc: HTTP 500"
                            .into(),
                    );
                }
                if name == "instance-179" && *n == 1 {
                    return Err(
                        "incus.api_failed: HEAD /1.0/instances/instance-179/files?project=orbit-nested&path=%2Fetc: HTTP 503"
                            .into(),
                    );
                }
                Ok(true)
            },
        )
        .expect("transient 5xx retries should succeed");
        assert!(changed);
        assert!(problems.is_empty(), "{problems:?}");
        assert_eq!(attempts["instance-178"], 3);
        assert_eq!(attempts["instance-179"], 2);
        assert_eq!(
            sleeps,
            vec![
                Duration::from_millis(500),
                Duration::from_millis(1500),
                Duration::from_millis(500),
            ]
        );
    }

    #[test]
    fn converge_existing_containers_skips_stopped_nested_and_transitional_states_and_isolates_persistent_500()
     {
        let items = vec![
            json!({"name": "instance-178", "type": "container", "status": "Running"}),
            json!({"name": "instance-179", "type": "container", "status": "Stopped"}),
            json!({"name": "instance-180", "type": "container", "status": "Stopping"}),
            json!({"name": "instance-181", "type": "container", "status": "Error"}),
            json!({"name": "instance-182", "type": "container", "status": "Running"}),
        ];
        let mut sleeps = Vec::new();
        let mut seen = Vec::new();
        let (changed, problems) = converge_existing_containers_with_retry(
            &mut Maintenance::development(),
            &items,
            "orbit-nested",
            "no-dns/wait-online",
            true,
            &CONTAINER_CONVERGE_5XX_BACKOFF,
            |d| sleeps.push(d),
            |name| {
                Ok(match name {
                    "instance-178" => Some("Running".into()),
                    "instance-179" => Some("Stopped".into()),
                    "instance-180" => Some("Stopping".into()),
                    "instance-181" => Some("Error".into()),
                    "instance-182" => Some("Running".into()),
                    _ => None,
                })
            },
            |name, running| {
                seen.push((name.to_owned(), running));
                if name == "instance-178" {
                    Err(
                        "incus.api_failed: HEAD /1.0/instances/instance-178/files?project=orbit-nested&path=%2Fetc: HTTP 500"
                            .into(),
                    )
                } else {
                    Ok(true)
                }
            },
        )
        .expect("persistent single-container HTTP 500 in orbit-nested must be isolated");
        assert!(changed, "healthy sibling instance-182 still converged");
        assert_eq!(
            seen,
            vec![
                ("instance-178".into(), true),
                ("instance-178".into(), true),
                ("instance-178".into(), true),
                ("instance-182".into(), true),
            ]
        );
        assert_eq!(
            sleeps,
            vec![Duration::from_millis(500), Duration::from_millis(1500)]
        );
        assert_eq!(problems.len(), 1);
        assert!(
            problems[0].contains("orbit-nested/instance-178: no-dns/wait-online:")
                && problems[0].contains("HTTP 500"),
            "{problems:?}"
        );
    }

    #[test]
    fn converge_existing_containers_skips_container_that_freezes_or_vanishes_during_retry() {
        use crate::executor::instance_lock;

        let freeze_id = 901_450;
        let vanish_id = 901_451;
        let idle = Duration::from_secs(3600);
        let items = vec![
            json!({"name": format!("instance-{freeze_id}"), "type": "container", "status": "Running"}),
            json!({"name": format!("instance-{vanish_id}"), "type": "container", "status": "Running"}),
        ];
        let mut status_calls: BTreeMap<String, usize> = BTreeMap::new();
        let mut sleep_calls = 0usize;
        let (changed, problems) = converge_existing_containers_with_retry(
            &mut Maintenance::development(),
            &items,
            "orbit-instances",
            "no-dns/wait-online",
            false,
            &CONTAINER_CONVERGE_5XX_BACKOFF,
            |_| {
                sleep_calls += 1;
                // Lock MUST be released during backoff sleep so concurrent lifecycle operations
                // (e.g. sleep/destroy) can proceed before the next live status check.
                let id = if sleep_calls == 1 {
                    freeze_id
                } else {
                    vanish_id
                };
                assert!(
                    instance_lock::try_hold_idle(id, idle).is_some(),
                    "instance_lock must NOT be held across retry backoff sleep for instance-{id}"
                );
            },
            |name| {
                let n = status_calls.entry(name.to_owned()).or_default();
                *n += 1;
                if *n == 1 {
                    Ok(Some("Running".into()))
                } else if name == format!("instance-{freeze_id}") {
                    Ok(Some("Frozen".into()))
                } else {
                    Ok(None)
                }
            },
            |name, _| {
                // Lock MUST be held while `apply` runs.
                let id = container_instance(name).expect("instance id");
                assert!(
                    instance_lock::try_hold_idle(id, idle).is_none(),
                    "instance_lock must be held during apply for {name}"
                );
                Err("incus.api_failed: HEAD /1.0/instances/x/files: HTTP 500".into())
            },
        )
        .expect("containers frozen/destroyed during retry should be cleanly skipped");
        assert!(!changed);
        assert!(problems.is_empty(), "{problems:?}");
        assert_eq!(sleep_calls, 2);
        assert_eq!(status_calls[&format!("instance-{freeze_id}")], 2);
        assert_eq!(status_calls[&format!("instance-{vanish_id}")], 2);
    }

    #[test]
    fn converge_existing_containers_propagates_host_level_incus_errors() {
        let items = vec![json!({"name": "instance-1", "type": "container", "status": "Running"})];
        for err in [
            "incus.api_failed: HEAD /1.0/instances/instance-1/files?project=orbit-instances&path=%2Fetc: Connection refused (os error 111)",
            "incus.api_failed: HEAD /1.0/instances/instance-1/files?project=orbit-instances&path=%2Fetc: No such file or directory (os error 2)",
            "incus.api_failed: socket_root /var/lib/incus: Permission denied (os error 13)",
        ] {
            let result = converge_existing_containers_with_retry(
                &mut Maintenance::development(),
                &items,
                "orbit-instances",
                "no-dns/wait-online",
                false,
                &CONTAINER_CONVERGE_5XX_BACKOFF,
                |_| panic!("host-level socket error should not retry as 5xx"),
                |_| Ok(Some("Running".into())),
                |_, _| Err(err.into()),
            );
            let msg = result.expect_err("host-level Incus error must fail host converge");
            assert!(msg.contains("orbit-instances/instance-1"), "{msg}");
        }

        // Non-5xx HTTP errors and malformed codes must not trigger 5xx retry.
        assert!(is_transient_incus_5xx(
            "incus.api_failed: HEAD /x: HTTP 500"
        ));
        assert!(is_transient_incus_5xx(
            "incus.api_failed: HEAD /x: HTTP 503"
        ));
        assert!(!is_transient_incus_5xx(
            "incus.api_failed: HEAD /x: HTTP 404"
        ));
        assert!(!is_transient_incus_5xx(
            "incus.api_failed: HEAD /x: HTTP 5000"
        ));
        assert!(!is_host_level_incus_error(
            "incus.api_failed: HEAD /x: HTTP 500: No such file or directory"
        ));
    }

    #[derive(Default)]
    struct FakeVpHomeFs {
        entries: BTreeMap<String, FakeEntry>,
    }

    #[derive(Clone, Debug, PartialEq, Eq)]
    enum FakeEntry {
        Dir(FileOwner),
        Symlink(String),
        File,
    }

    impl FakeVpHomeFs {
        fn insert_dir(&mut self, path: &str) {
            self.entries.insert(
                path.to_owned(),
                FakeEntry::Dir(FileOwner {
                    uid: 0,
                    gid: 0,
                    mode: 0o755,
                }),
            );
        }

        fn insert_symlink(&mut self, path: &str, target: &str) {
            self.entries
                .insert(path.to_owned(), FakeEntry::Symlink(target.to_owned()));
        }

        fn insert_file(&mut self, path: &str) {
            self.entries.insert(path.to_owned(), FakeEntry::File);
        }
    }

    impl VpHomeFs for FakeVpHomeFs {
        fn kind(&mut self, path: &str) -> Result<Option<FileKind>, String> {
            Ok(self.entries.get(path).map(|entry| match entry {
                FakeEntry::Dir(_) => FileKind::Directory,
                FakeEntry::Symlink(_) => FileKind::Symlink,
                FakeEntry::File => FileKind::File,
            }))
        }

        fn read_symlink(&mut self, path: &str) -> Result<Option<String>, String> {
            match self.entries.get(path) {
                Some(FakeEntry::Symlink(target)) => Ok(Some(target.clone())),
                None => Ok(None),
                Some(_) => Err(format!("{path} is not a symlink")),
            }
        }

        fn list(&mut self, path: &str) -> Result<Vec<String>, String> {
            let prefix = format!("{path}/");
            Ok(self
                .entries
                .keys()
                .filter_map(|key| key.strip_prefix(&prefix))
                .filter(|rest| !rest.contains('/'))
                .map(str::to_owned)
                .collect())
        }

        fn make_dir(&mut self, path: &str, owner: FileOwner) -> Result<(), String> {
            self.entries.insert(path.to_owned(), FakeEntry::Dir(owner));
            Ok(())
        }

        fn make_symlink(&mut self, path: &str, target: &str) -> Result<(), String> {
            self.entries
                .insert(path.to_owned(), FakeEntry::Symlink(target.to_owned()));
            Ok(())
        }

        fn delete_file(&mut self, path: &str) -> Result<bool, String> {
            Ok(self.entries.remove(path).is_some())
        }
    }

    #[test]
    fn converge_vp_home_replaces_legacy_js_runtime_symlink_and_is_idempotent() {
        let mut fs = FakeVpHomeFs::default();
        fs.insert_dir("/var/lib/orbit");
        fs.insert_dir("/var/lib/orbit/vite-plus-home");
        fs.insert_dir("/var/lib/orbit/vite-plus-home/cache");
        for part in ["bin", "current", "1.10.0", "js_runtime", "config.json"] {
            fs.insert_symlink(
                &format!("/var/lib/orbit/vite-plus-home/{part}"),
                &format!("/opt/orbit-runtime/current/vite-plus-home/{part}"),
            );
        }

        assert!(converge_vp_home_in(&mut fs, "orbit", "1.10.0", "24.24.0").unwrap());
        let expected_owner = FileOwner {
            uid: crate::executor::instance::AGENT_UID,
            gid: crate::executor::instance::APP_GID,
            mode: 0o2770,
        };
        assert_eq!(
            fs.entries.get("/var/lib/orbit/vite-plus-home/js_runtime"),
            Some(&FakeEntry::Dir(expected_owner))
        );
        assert_eq!(
            fs.entries
                .get("/var/lib/orbit/vite-plus-home/js_runtime/node"),
            Some(&FakeEntry::Dir(expected_owner))
        );
        assert_eq!(
            fs.entries
                .get("/var/lib/orbit/vite-plus-home/js_runtime/node/24.24.0"),
            Some(&FakeEntry::Symlink(
                "/opt/orbit-runtime/current/vite-plus-home/js_runtime/node/24.24.0".into()
            ))
        );
        assert!(!converge_vp_home_in(&mut fs, "orbit", "1.10.0", "24.24.0").unwrap());
    }

    #[test]
    fn converge_vp_home_preserves_downloaded_nodes_and_rotates_bundled_symlinks() {
        let mut fs = FakeVpHomeFs::default();
        // Simulate a container that downloaded 24.22.1 while host runtime was 24.24.0, then upgraded to 24.25.0.
        assert!(converge_vp_home_in(&mut fs, "orbit", "1.10.0", "24.24.0").unwrap());
        fs.insert_dir("/var/lib/orbit/vite-plus-home/js_runtime/node/24.22.1");
        fs.insert_file("/var/lib/orbit/vite-plus-home/js_runtime/node/24.22.1.lock");

        assert!(converge_vp_home_in(&mut fs, "orbit", "1.11.0", "24.25.0").unwrap());
        assert!(
            !fs.entries
                .contains_key("/var/lib/orbit/vite-plus-home/js_runtime/node/24.24.0")
        );
        assert!(
            !fs.entries
                .contains_key("/var/lib/orbit/vite-plus-home/1.10.0")
        );
        assert!(
            fs.entries
                .contains_key("/var/lib/orbit/vite-plus-home/js_runtime/node/24.22.1")
        );
        assert!(
            fs.entries
                .contains_key("/var/lib/orbit/vite-plus-home/js_runtime/node/24.22.1.lock")
        );
        assert_eq!(
            fs.entries
                .get("/var/lib/orbit/vite-plus-home/js_runtime/node/24.25.0"),
            Some(&FakeEntry::Symlink(
                "/opt/orbit-runtime/current/vite-plus-home/js_runtime/node/24.25.0".into()
            ))
        );
        assert_eq!(
            fs.entries.get("/var/lib/orbit/vite-plus-home/1.11.0"),
            Some(&FakeEntry::Symlink(
                "/opt/orbit-runtime/current/vite-plus-home/1.11.0".into()
            ))
        );
    }

    /// Links an earlier agent made under the versioned layout's live `vite-plus-home` link are as much Orbit's as those
    /// under `current/`: superseded ones go and the wanted ones move to `current/`.
    #[test]
    fn converge_vp_home_cleans_links_under_either_shared_home_path() {
        let mut fs = FakeVpHomeFs::default();
        assert!(converge_vp_home_in(&mut fs, "orbit", "1.10.0", "24.24.0").unwrap());
        fs.insert_symlink(
            "/var/lib/orbit/vite-plus-home/1.9.0",
            "/opt/orbit-runtime/vite-plus-home/1.9.0",
        );
        fs.insert_symlink(
            "/var/lib/orbit/vite-plus-home/js_runtime/node/24.23.0",
            "/opt/orbit-runtime/vite-plus-home/js_runtime/node/24.23.0",
        );
        fs.insert_symlink(
            "/var/lib/orbit/vite-plus-home/bin",
            "/opt/orbit-runtime/vite-plus-home/bin",
        );
        fs.insert_symlink("/var/lib/orbit/vite-plus-home/mine", "/srv/workspace/tool");
        assert!(converge_vp_home_in(&mut fs, "orbit", "1.10.0", "24.24.0").unwrap());
        for gone in ["1.9.0", "js_runtime/node/24.23.0"] {
            assert!(
                !fs.entries
                    .contains_key(&format!("/var/lib/orbit/vite-plus-home/{gone}")),
                "{gone}"
            );
        }
        assert_eq!(
            fs.entries.get("/var/lib/orbit/vite-plus-home/bin"),
            Some(&FakeEntry::Symlink(
                "/opt/orbit-runtime/current/vite-plus-home/bin".into()
            ))
        );
        // A link the container's user made stays.
        assert!(
            fs.entries
                .contains_key("/var/lib/orbit/vite-plus-home/mine")
        );
    }

    #[test]
    fn converge_vp_home_prefers_baked_runtime_versions_inside_production_containers() {
        let mut fs = FakeVpHomeFs::default();
        fs.insert_symlink(
            "/opt/orbit-runtime/current/vite-plus-home/current",
            "/opt/orbit-runtime/current/vite-plus-home/1.9.0",
        );
        fs.insert_dir("/opt/orbit-runtime/current/vite-plus-home/js_runtime/node");
        fs.insert_dir("/opt/orbit-runtime/current/vite-plus-home/js_runtime/node/24.22.1");

        assert!(converge_vp_home_in(&mut fs, "orbit", "1.10.0", "24.24.0").unwrap());
        assert_eq!(
            fs.entries
                .get("/var/lib/orbit/vite-plus-home/js_runtime/node/24.22.1"),
            Some(&FakeEntry::Symlink(
                "/opt/orbit-runtime/current/vite-plus-home/js_runtime/node/24.22.1".into()
            ))
        );
        assert!(
            !fs.entries
                .contains_key("/var/lib/orbit/vite-plus-home/js_runtime/node/24.24.0")
        );
        assert_eq!(
            fs.entries.get("/var/lib/orbit/vite-plus-home/1.9.0"),
            Some(&FakeEntry::Symlink(
                "/opt/orbit-runtime/current/vite-plus-home/1.9.0".into()
            ))
        );
    }

    #[test]
    fn incus_versions_compare_numeric_upstream_components() {
        for (version, expected) in [
            ("1:7.0.2-ubuntu26.04-202610301448", (7, 0, 2)),
            ("1:7.8-ubuntu26.04-202612181627", (7, 8, 0)),
            ("7.8.0", (7, 8, 0)),
            ("1:7.8.1-ubuntu26.04-202612181627", (7, 8, 1)),
            ("7.10+build", (7, 10, 0)),
            ("7.8~rc1", (7, 8, 0)),
        ] {
            assert_eq!(incus_version(version), Some(expected), "{version}");
        }
        for invalid in [
            "", "7", "7.", "7.x", "7.8.", "7.8.0.1", "x:7.8", ":7.8", "1:2:7.8",
        ] {
            assert_eq!(incus_version(invalid), None, "{invalid}");
        }
    }

    #[test]
    fn incus_install_and_container_upgrades_omit_the_vm_package() {
        let mut installed = BTreeMap::new();
        assert_eq!(
            incus_plan(&installed, "7.8.0"),
            Some(IncusPackages::BaseAndClient)
        );
        installed.insert("incus-agent".into(), "6.0.5-8".into());
        installed.insert(
            "incus-base".into(),
            "1:7.0.2-ubuntu26.04-202610301448".into(),
        );
        assert_eq!(
            incus_plan(&installed, "7.8.0"),
            Some(IncusPackages::BaseAndClient)
        );
        assert!(incus_apt(None, "base", "client").ends_with(&["--", "base", "client"]));
        installed.insert("incus".into(), "1:7.0.2-ubuntu26.04-202610301448".into());
        assert_eq!(incus_plan(&installed, "7.8.0"), Some(IncusPackages::WithVm));
    }

    #[test]
    fn incus_upgrades_held_vm_packages_together_without_removal_or_downgrade() {
        let status = ["incus", "incus-base", "incus-client"].map(|name| {
            format!("Package: {name}\nStatus: hold ok installed\nVersion: 1:7.0.2-ubuntu26.04-202610301448")
        }).join("\n\n");
        let installed = crate::observer::packages::apt_packages(&status)
            .into_iter()
            .map(|row| {
                assert_eq!(row["held"], true);
                (
                    row["name"].as_str().unwrap().to_owned(),
                    row["version"].as_str().unwrap().to_owned(),
                )
            })
            .collect();
        assert_eq!(incus_plan(&installed, "7.8.0"), Some(IncusPackages::WithVm));
        let argv = incus_apt(Some("vm"), "base", "client");
        assert!(argv.ends_with(&["--", "vm", "base", "client"]));
        for flag in [
            "--allow-change-held-packages",
            "--no-remove",
            "--no-install-recommends",
            "--yes",
            "-q",
        ] {
            assert!(argv.contains(&flag), "{flag}");
        }
        for option in [
            "Dpkg::Options::=--force-confdef",
            "Dpkg::Options::=--force-confold",
        ] {
            assert!(argv.windows(2).any(|pair| pair == ["-o", option]));
        }
        assert!(!argv.contains(&"--allow-downgrades"));
    }

    #[test]
    fn incus_keeps_equal_newer_and_unknown_versions() {
        for version in [
            "1:7.8-ubuntu26.04-202612181627",
            "7.8.0",
            "7.8.1",
            "7.9",
            "7.10",
            "8.0",
            "unknown",
        ] {
            let mut installed = BTreeMap::from([("incus-base".into(), version.into())]);
            assert_eq!(incus_plan(&installed, "7.8.0"), None, "{version}");
            installed.insert("incus".into(), version.into());
            assert_eq!(incus_plan(&installed, "7.8.0"), None, "{version}");
        }
    }

    /// Pinned packages under `cache`, those of `held` already downloaded. None can be downloaded: a fetch of an absent
    /// one fails before it reaches the network.
    fn incus_debs(cache: &Path, held: &[&str]) -> IncusDebs {
        let folder = cache.join("debs");
        let deb = |name: &str| {
            let path = folder.join(format!("{name}_{}.deb", pins::INCUS_VERSION));
            let mut digest = "0".repeat(64);
            if held.contains(&name) {
                std::fs::create_dir_all(&folder).unwrap();
                std::fs::write(&path, name).unwrap();
                digest = orbit_agent_tools::agent_install::runtime::sha256_file(&path).unwrap();
            }
            Download::at("file:///absent", &digest, path.to_str().unwrap().to_owned())
        };
        IncusDebs {
            vm: deb("incus"),
            base: deb("incus-base"),
            client: deb("incus-client"),
        }
    }

    /// Runs [`incus_apply`] with every command answered by the first word of `fail` it names, and returns the result with
    /// what ran: `update`, the package files of an install, `restart` or `ready`.
    fn apply_incus(
        plan: Option<IncusPackages>,
        dropin: bool,
        debs: &IncusDebs,
        fail: &str,
    ) -> (Result<bool, String>, Vec<String>) {
        let mut ran = Vec::new();
        let result = incus_apply(plan, dropin, debs, |argv, _| {
            let what = match argv {
                ["apt-get", .., "update", "-q"] => "update".to_owned(),
                ["apt-get", ..] => {
                    let at = argv.iter().position(|arg| *arg == "--").unwrap();
                    let files = &argv[at + 1..];
                    assert!(files.iter().all(|file| Path::new(file).is_file()));
                    let names = files.iter().map(|f| std::fs::read_to_string(f).unwrap());
                    format!("install {}", names.collect::<Vec<_>>().join(" "))
                }
                ["systemctl", "try-restart", "incus.service"] => "restart".to_owned(),
                ["incus", "admin", "waitready", ..] => "ready".to_owned(),
                other => panic!("unexpected {other:?}"),
            };
            let failed = what.split(' ').next() == Some(fail);
            ran.push(what);
            if failed {
                Err(format!("{fail} failed"))
            } else {
                Ok(())
            }
        });
        (result, ran)
    }

    #[test]
    fn an_incus_install_deletes_every_cached_incus_package_and_nothing_else() {
        for (plan, held, install) in [
            (
                IncusPackages::BaseAndClient,
                &["incus-base", "incus-client"][..],
                "install incus-base incus-client",
            ),
            (
                IncusPackages::WithVm,
                &["incus", "incus-base", "incus-client"][..],
                "install incus incus-base incus-client",
            ),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let debs = incus_debs(dir.path(), held);
            let folder = dir.path().join("debs");
            std::fs::write(folder.join("incus-base_6.0.0.deb"), "old").unwrap();
            std::fs::create_dir(folder.join("incus_dir.deb")).unwrap();
            let part = dir.path().join("runtime-parts/bridge");
            std::fs::create_dir(part.parent().unwrap()).unwrap();
            let others = [folder.join("notes.txt"), folder.join("caddy_1.deb"), part];
            for other in &others {
                std::fs::write(other, "keep").unwrap();
            }
            let (result, ran) = apply_incus(Some(plan), false, &debs, "");
            assert_eq!(result, Ok(true));
            assert_eq!(ran, ["update", install, "ready"]);
            assert!(cached_debs(&folder).is_empty());
            assert!(others.iter().all(|other| other.is_file()));
            assert!(folder.join("incus_dir.deb").is_dir());
        }
    }

    #[test]
    fn an_unchanged_incus_downloads_nothing_and_drops_packages_cached_earlier() {
        let dir = tempfile::tempdir().unwrap();
        let debs = incus_debs(dir.path(), &[]);
        let nothing = (Ok(false), Vec::new());
        assert_eq!(apply_incus(None, false, &debs, ""), nothing);
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 0);
        let debs = incus_debs(dir.path(), &["incus-base", "incus-client"]);
        assert_eq!(
            apply_incus(None, false, &debs, ""),
            (Ok(true), vec!["ready".to_owned()])
        );
        assert!(cached_debs(&dir.path().join("debs")).is_empty());
        assert_eq!(apply_incus(None, false, &debs, ""), nothing);
        // A new drop-in still restarts Incus and waits for it.
        assert_eq!(
            apply_incus(None, true, &debs, ""),
            (Ok(true), vec!["restart".to_owned(), "ready".to_owned()])
        );
    }

    #[test]
    fn a_failed_incus_install_keeps_its_verified_packages_for_the_retry() {
        let plan = || Some(IncusPackages::BaseAndClient);
        let both = ["incus-base", "incus-client"];
        let dir = tempfile::tempdir().unwrap();
        let cached = || cached_debs(&dir.path().join("debs")).len();

        // The client cannot be downloaded: nothing runs and the verified base stays.
        let debs = incus_debs(dir.path(), &["incus-base"]);
        let (result, ran) = apply_incus(plan(), false, &debs, "");
        assert_eq!(result.unwrap_err(), "invalid download URL");
        assert!(ran.is_empty());
        assert_eq!(cached(), 1);

        // No package can be downloaded again, so each retry installs the ones kept.
        let debs = incus_debs(dir.path(), &both);
        for fail in ["update", "install", "ready"] {
            let (result, _) = apply_incus(plan(), false, &debs, fail);
            assert_eq!(result, Err(format!("{fail} failed")));
            assert_eq!(cached(), 2, "{fail}");
        }
        // Installed but never ready: the next runs wait again before the packages go.
        assert!(apply_incus(None, false, &debs, "ready").0.is_err());
        assert_eq!(cached(), 2);
        assert_eq!(
            apply_incus(None, false, &debs, ""),
            (Ok(true), vec!["ready".to_owned()])
        );
        assert_eq!(cached(), 0);
    }

    #[test]
    fn the_incus_step_alone_downloads_the_pinned_packages() {
        for flavor in [Flavor::Development, Flavor::Production] {
            let steps = install(&settings("alt"), flavor);
            assert!(!steps.iter().any(|st| matches!(st, Step::Fetch { .. })));
            let deb = |name: &str, pin: pins::Artifact| {
                let version = pins::INCUS_VERSION;
                let dest = format!("/var/cache/alt/debs/{name}_{version}.deb");
                Download::at(pin.url, pin.sha256, dest)
            };
            let expected = IncusDebs {
                vm: deb("incus", pins::INCUS_DEB),
                base: deb("incus-base", pins::INCUS_BASE_DEB),
                client: deb("incus-client", pins::INCUS_CLIENT_DEB),
            };
            assert!(steps.iter().any(
                |st| matches!(st, Step::IncusInstall { packages, .. } if **packages == expected)
            ));
        }
    }

    #[test]
    fn arm64_development_runtime_env_uses_aarch64_cargo_rustflags() {
        let s = settings("orbit").with_role_settings(&orbit_proto::RoleSettings {
            linux_architecture: Some(LinuxArchitecture::Aarch64),
            ..Default::default()
        });
        let files = node_bound_files(&s, &Runtime::Legacy, "http://10.253.0.1:3128", false, DEV);
        let expected_rustflags = "-C link-arg=-fuse-ld=mold -C link-arg=-B/opt/orbit-runtime/bin";
        let systemd = &files[0].1;
        let profile = &files[1].1;
        assert!(
            systemd.contains(&format!(
                "\"CARGO_TARGET_AARCH64_UNKNOWN_LINUX_GNU_RUSTFLAGS={expected_rustflags}\""
            )),
            "{systemd}"
        );
        assert!(
            profile.contains(&format!(
                "CARGO_TARGET_AARCH64_UNKNOWN_LINUX_GNU_RUSTFLAGS='{expected_rustflags}'"
            )),
            "{profile}"
        );
        assert!(!systemd.contains(CARGO_X86_64_LINUX_GNU_RUSTFLAGS_ENV));
        assert!(!profile.contains(CARGO_X86_64_LINUX_GNU_RUSTFLAGS_ENV));

        let build = ImageBuild::from_settings(&s, Flavor::Development);
        assert_eq!(build.arch, LinuxArchitecture::Aarch64);
        let recipe = recipe_files(&build.recipe("http://10.253.0.1:3128", false));
        assert!(
            recipe["/etc/profile.d/90-orbit-runtime.sh"]
                .1
                .contains(CARGO_AARCH64_LINUX_GNU_RUSTFLAGS_ENV)
        );
        assert!(
            !recipe["/etc/profile.d/90-orbit-runtime.sh"]
                .1
                .contains(CARGO_X86_64_LINUX_GNU_RUSTFLAGS_ENV)
        );
    }

    #[test]
    fn arm64_incus_uses_native_pinned_packages() {
        let s = settings("alt").with_role_settings(&orbit_proto::RoleSettings {
            linux_architecture: Some(LinuxArchitecture::Aarch64),
            ..Default::default()
        });
        let packages = IncusDebs::of(&s);
        assert_eq!(packages.vm.sha256, pins::INCUS_DEB_LINUX_ARM64.sha256);
        assert_eq!(
            packages.base.sha256,
            pins::INCUS_BASE_DEB_LINUX_ARM64.sha256
        );
        assert_eq!(
            packages.client.sha256,
            pins::INCUS_CLIENT_DEB_LINUX_ARM64.sha256
        );
    }

    /// An image as Incus lists its own cached download of [`STOCK_IMAGE`].
    fn cached_stock(fingerprint: &str) -> Value {
        json!({
            "fingerprint": fingerprint,
            "cached": true,
            "aliases": [],
            "update_source": {
                "server": "https://images.linuxcontainers.org",
                "protocol": "simplestreams",
                "alias": "ubuntu/26.04",
                "certificate": "",
                "image_type": "container",
            },
        })
    }

    #[test]
    fn prune_old_images_deletes_only_the_unused_cached_stock_image() {
        let stock = RemoteImage::parse(STOCK_IMAGE).unwrap();
        let with = |pointer: &str, value: Value| {
            let mut image = cached_stock("");
            *image.pointer_mut(pointer).unwrap() = value;
            image
        };
        let without = |field: &str| {
            let mut image = cached_stock("");
            image.as_object_mut().unwrap().remove(field);
            image
        };
        let kept = [
            with("/cached", json!(false)),
            with("/cached", json!("true")),
            with("/aliases", json!([{"name": "operator-keep"}])),
            with("/aliases", json!([{}])),
            with("/aliases", json!("none")),
            with(
                "/update_source/server",
                json!("https://cloud-images.ubuntu.com/releases"),
            ),
            with(
                "/update_source/server",
                json!("https://images.linuxcontainers.org/"),
            ),
            with("/update_source/protocol", json!("incus")),
            with("/update_source/alias", json!("ubuntu/26.04/cloud")),
            with("/update_source", Value::Null),
            without("cached"),
            without("aliases"),
            without("update_source"),
            // The last one is the stock image itself, which a container was made from.
            cached_stock(""),
        ];
        let fingerprint = |n: usize| format!("{n:064x}");
        let mut images = vec![
            cached_stock(&fingerprint(100)),
            with("/aliases", Value::Null),
        ];
        images[1]["fingerprint"] = json!(fingerprint(101));
        for (n, mut image) in kept.into_iter().enumerate() {
            image["fingerprint"] = json!(fingerprint(n));
            images.push(image);
        }
        let used = images.last().unwrap()["fingerprint"].clone();
        let fake = orbit_incus::fake::Fake::new();
        for image in &images {
            let fingerprint = image["fingerprint"].as_str().unwrap();
            fake.insert(
                &format!("/1.0/images/{fingerprint}?project=orbit-instances"),
                image.clone(),
            );
        }
        fake.insert(
            "/1.0/images?project=orbit-instances&recursion=1",
            json!(images),
        );
        fake.insert(
            "/1.0/instances?project=orbit-instances&recursion=1",
            json!([{"name": "instance-1", "config": {"volatile.base_image": used}}]),
        );
        let local = Local::at(&fake.socket());
        let prune = |stock| prune_old_images(&local, "orbit-instances", "orbit-instance", stock);
        assert_eq!(prune(None), Vec::<String>::new());
        assert_eq!(prune(Some(&stock)), [fingerprint(100), fingerprint(101)]);
        let deleted = fake.calls().iter().filter(|c| c.method == "DELETE").count();
        assert_eq!(deleted, 2);
    }

    #[test]
    fn prune_old_images_deletes_only_unreferenced_superseded_instance_images() {
        let fake = orbit_incus::fake::Fake::new();
        let current_fp = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
        let used_old_fp = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
        let unused_old_fp = "cccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccc";
        let failing_old_fp = "dddddddddddddddddddddddddddddddddddddddddddddddddddddddddddddddd";
        let stock_fp = "eeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeee";
        let custom_suffix_fp = "1111111111111111111111111111111111111111111111111111111111111111";
        let uppercase_fp = "2222222222222222222222222222222222222222222222222222222222222222";
        let short_hex_fp = "3333333333333333333333333333333333333333333333333333333333333333";
        let extra_alias_fp = "4444444444444444444444444444444444444444444444444444444444444444";

        fake.insert(
            "/1.0/images?project=orbit-instances&recursion=1",
            json!([
                {
                    "fingerprint": current_fp,
                    "aliases": [
                        {"name": "orbit-instance"},
                        {"name": "orbit-instance-111111111111"}
                    ]
                },
                {
                    "fingerprint": used_old_fp,
                    "aliases": [{"name": "orbit-instance-222222222222"}]
                },
                {
                    "fingerprint": unused_old_fp,
                    "aliases": [{"name": "orbit-instance-333333333333"}]
                },
                {
                    "fingerprint": failing_old_fp,
                    "aliases": [{"name": "orbit-instance-444444444444"}]
                },
                {
                    "fingerprint": stock_fp,
                    "aliases": []
                },
                {
                    "fingerprint": custom_suffix_fp,
                    "aliases": [{"name": "orbit-instance-custom-backup"}]
                },
                {
                    "fingerprint": uppercase_fp,
                    "aliases": [{"name": "orbit-instance-ABCDEF012345"}]
                },
                {
                    "fingerprint": short_hex_fp,
                    "aliases": [{"name": "orbit-instance-123456"}]
                },
                {
                    "fingerprint": extra_alias_fp,
                    "aliases": [
                        {"name": "orbit-instance-555555555555"},
                        {"name": "operator-keep"}
                    ]
                }
            ]),
        );
        fake.insert(
            "/1.0/instances?project=orbit-instances&recursion=1",
            json!([
                {
                    "name": "instance-1",
                    "config": {"volatile.base_image": used_old_fp}
                }
            ]),
        );
        for fp in [
            unused_old_fp,
            custom_suffix_fp,
            uppercase_fp,
            short_hex_fp,
            extra_alias_fp,
        ] {
            fake.insert(
                &format!("/1.0/images/{fp}?project=orbit-instances"),
                json!({"fingerprint": fp}),
            );
        }
        // Deliberately omit `failing_old_fp` doc so DELETE returns 404 (best-effort warn, no error).

        let local = Local::at(&fake.socket());
        let stock = RemoteImage::parse(STOCK_IMAGE).unwrap();
        let pruned = prune_old_images(&local, "orbit-instances", "orbit-instance", Some(&stock));
        assert_eq!(pruned, vec![unused_old_fp.to_owned()]);
        assert!(
            fake.doc(&format!(
                "/1.0/images/{unused_old_fp}?project=orbit-instances"
            ))
            .is_none()
        );
        for kept in [custom_suffix_fp, uppercase_fp, short_hex_fp, extra_alias_fp] {
            assert!(
                fake.doc(&format!("/1.0/images/{kept}?project=orbit-instances"))
                    .is_some(),
                "unrelated or non-exact alias image {kept} must never be deleted"
            );
        }
        let deleted_targets: Vec<String> = fake
            .calls()
            .into_iter()
            .filter(|call| call.method == "DELETE")
            .map(|call| call.target)
            .collect();
        assert_eq!(
            deleted_targets,
            vec![
                format!("/1.0/images/{unused_old_fp}?project=orbit-instances"),
                format!("/1.0/images/{failing_old_fp}?project=orbit-instances"),
            ]
        );
    }

    /// A build whose container the proxy already admits.
    fn converge_image(
        local: &Local,
        build: &ImageBuild,
        recipe: &[GuestStep],
        pace: &Pace,
    ) -> Result<bool, String> {
        super::converge_image(local, build, recipe, pace, |_, _| Ok(()))
    }

    /// A build that ends with the stable alias read back at the new image prunes the cached stock image and
    /// superseded images no container uses and keeps the ones a container was made from; a failed build prunes nothing.
    #[test]
    fn a_new_image_retires_unused_old_images_and_a_failed_build_retires_none() {
        let old_used = "b".repeat(64);
        let old_unused = "c".repeat(64);
        let stock = "e".repeat(64);
        let project = "orbit-instances";
        let seed = |fake: &orbit_incus::fake::Fake| {
            for (fp, alias) in [
                (&old_used, "orbit-instance-222222222222"),
                (&old_unused, "orbit-instance-333333333333"),
            ] {
                fake.insert(
                    &format!("/1.0/images/{fp}?project={project}"),
                    json!({"fingerprint": fp}),
                );
                fake.insert(
                    &format!("/1.0/images/aliases/{alias}?project={project}"),
                    json!({"name": alias, "target": fp, "description": ""}),
                );
            }
            fake.insert(
                &format!("/1.0/images/{stock}?project={project}"),
                cached_stock(&stock),
            );
            fake.insert(
                &format!("/1.0/images/aliases/orbit-instance?project={project}"),
                json!({"name": "orbit-instance", "target": old_used, "description": ""}),
            );
            fake.insert(
                &format!("/1.0/instances?project={project}&recursion=1"),
                json!([{"name": "instance-1", "config": {"volatile.base_image": old_used}}]),
            );
        };
        let build = ImageBuild::from_settings(&settings("orbit"), Flavor::Development);
        let pace = Pace {
            deadline: Instant::now() + Duration::from_secs(60),
            index_attempts: 2,
            index_pause: Duration::ZERO,
            index_limit: Duration::from_secs(30),
        };
        let recipe = [GuestStep::run(&["true"])];
        let builder = format!(
            "{}-build",
            image_definition(&build, &recipe).versioned_alias()
        );
        let machine_id =
            format!("/1.0/instances/{builder}/files?project={project}&path=%2Fetc%2Fmachine-id");

        for (exit, built) in [(1, false), (0, true)] {
            let fake = orbit_incus::fake::Fake::new();
            seed(&fake);
            fake.on_exec(move |_, _| orbit_incus::fake::ExecReply {
                code: exit,
                ..Default::default()
            });
            fake.put_guest_file(&machine_id, (0, 0, 0o444), b"id\n");
            let local = Local::at(&fake.socket());
            let result = converge_image(&local, &build, &recipe, &pace);
            assert_eq!(result.is_ok(), built, "{result:?}");
            let image = |fp: &str| fake.doc(&format!("/1.0/images/{fp}?project={project}"));
            assert!(image(&old_used).is_some(), "a used image stays");
            assert_eq!(image(&old_unused).is_none(), built);
            assert_eq!(image(&stock).is_none(), built);
            let stable = fake
                .doc(&format!(
                    "/1.0/images/aliases/orbit-instance?project={project}"
                ))
                .expect("the stable alias");
            if built {
                assert_ne!(stable["target"], json!(old_used));
                assert!(image(stable["target"].as_str().expect("a target")).is_some());
            } else {
                assert_eq!(stable["target"], json!(old_used));
                assert!(
                    !fake
                        .calls()
                        .iter()
                        .any(|c| c.method == "DELETE" && c.target.starts_with("/1.0/images/"))
                );
            }
        }
    }

    /// Builds real images through the Incus at `ORBIT_TEST_INCUS_IMAGE_SOCKET` in its project
    /// `ORBIT_TEST_INCUS_IMAGE_PROJECT` (default `orbit-instances`), under the private stable alias
    /// `orbit-proof-instance`, with the node's recipe made unique by a file naming
    /// `ORBIT_TEST_INCUS_IMAGE_NONCE` so no cached image hides the build. `ORBIT_TEST_INCUS_IMAGE_ROOT`
    /// may name a PEM certificate the image trusts. A full build publishes and an Instance launched
    /// from it holds every outcome of the recipe; a repeat changes nothing; a build cut off by its
    /// deadline or a failing step keeps the last good image and leaves no container; a build beside
    /// an unmarked container in its reserved `-build` name and its own interrupted container in
    /// `-build-1` leaves the first, removes the second, and publishes; and a new definition retires
    /// the unused old image. Run it only on a disposable Incus whose project is the test's own.
    #[test]
    #[ignore = "builds real images; needs a disposable Incus named by ORBIT_TEST_INCUS_IMAGE_SOCKET"]
    fn a_real_incus_builds_repeats_and_retires_the_instance_image() {
        let socket = std::env::var("ORBIT_TEST_INCUS_IMAGE_SOCKET").expect("the socket");
        let proxy = std::env::var("ORBIT_TEST_INCUS_IMAGE_PROXY").expect("the egress proxy");
        let nonce = std::env::var("ORBIT_TEST_INCUS_IMAGE_NONCE").expect("a nonce");
        let mut s = settings("orbit");
        let root = std::env::var("ORBIT_TEST_INCUS_IMAGE_ROOT")
            .ok()
            .map(|path| std::fs::read_to_string(path).expect("the root certificate"));
        if let Some(root) = &root {
            s.pki = Some(orbit_proto::pki::NodePki {
                root: root.clone(),
                intermediate: String::new(),
                key: zeroize::Zeroizing::new(String::new()),
            });
        }
        let mut build = ImageBuild::from_settings(&s, Flavor::Development);
        if let Ok(project) = std::env::var("ORBIT_TEST_INCUS_IMAGE_PROJECT") {
            build.project = project;
        }
        build.image = "orbit-proof-instance".into();
        let local = Local::at(&socket);
        let recipe = |round: &str| {
            let mut steps = build.recipe(&proxy, false);
            steps.push(GuestStep::File {
                path: "/var/lib/orbit/proof".into(),
                owner: orbit_incus::FileOwner {
                    uid: 0,
                    gid: 0,
                    mode: 0o644,
                },
                content: format!("{nonce} {round}\n").into_bytes(),
            });
            steps
        };
        let versioned = |recipe: &[GuestStep]| image_definition(&build, recipe).versioned_alias();
        let builder = |recipe: &[GuestStep]| format!("{}-build", versioned(recipe));
        let stable = |deadline| {
            local
                .image_alias(&build.project, &build.image, deadline)
                .expect("a read")
                .map(|alias| alias.fingerprint)
        };
        let soon = || Instant::now() + Duration::from_secs(30);
        let gone = |name: &str| {
            local
                .builder(&build.project, name, soon())
                .expect("a read")
                .is_none()
        };

        let first = recipe("1");
        let started = Instant::now();
        assert_eq!(
            converge_image(&local, &build, &first, &Pace::node()),
            Ok(true)
        );
        eprintln!("build {}: {:?}", versioned(&first), started.elapsed());
        let good = stable(soon()).expect("the stable alias");
        assert_real_guest(&local, &build, &proxy, root.as_deref());
        let started = Instant::now();
        assert_eq!(
            converge_image(&local, &build, &first, &Pace::node()),
            Ok(false)
        );
        eprintln!("repeat: {:?}", started.elapsed());
        assert_eq!(stable(soon()), Some(good.clone()));

        let second = recipe("2");
        let cut = Pace {
            deadline: Instant::now() + Duration::from_secs(20),
            ..Pace::node()
        };
        let started = Instant::now();
        let error = converge_image(&local, &build, &second, &cut).expect_err("a cut-off build");
        eprintln!("cut off after {:?}: {error}", started.elapsed());
        assert_eq!(stable(soon()), Some(good.clone()));
        assert!(gone(&builder(&second)));

        // A step that fails ends the build naming it, with its error, and keeps the last good image.
        let missing = format!("/nonexistent-proof-{nonce}");
        let failing = vec![GuestStep::run(&["ls", &missing])];
        let started = Instant::now();
        let error =
            converge_image(&local, &build, &failing, &Pace::node()).expect_err("a failed step");
        eprintln!("failed step after {:?}: {error}", started.elapsed());
        assert!(
            error.starts_with(&format!(
                "image.step_failed: step 1 (run ls {missing}): exit 2"
            )) && error.contains("No such file or directory"),
            "{error}"
        );
        assert_eq!(stable(soon()), Some(good.clone()));
        assert!(gone(&builder(&failing)));

        // A container without the build's mark holds the reserved `-build` name, as an interrupted
        // run of the old script would leave it, and the build's own interrupted container holds
        // `-build-1`: the build leaves the first, removes the second and builds in its name.
        let names = instance_image::builder_names(&versioned(&second));
        let stock = orbit_incus::RemoteImage::parse(&build.stock).expect("the stock image");
        let launch = |name: &str, config: BTreeMap<String, String>| {
            local
                .launch(
                    &build.project,
                    name,
                    &stock,
                    &config,
                    soon() + Duration::from_secs(120),
                )
                .expect("a container");
        };
        launch(&names[0], BTreeMap::new());
        launch(
            &names[1],
            BTreeMap::from([(instance_image::BUILDER_KEY.to_owned(), versioned(&second))]),
        );
        let started = Instant::now();
        assert_eq!(
            converge_image(&local, &build, &second, &Pace::node()),
            Ok(true)
        );
        eprintln!("recovery beside leftovers: {:?}", started.elapsed());
        let held = local
            .builder(&build.project, &names[0], soon())
            .expect("a read")
            .expect("the unknown container stays");
        assert_eq!(held.status, "Running");
        assert!(!held.config.contains_key(instance_image::BUILDER_KEY));
        for name in names.iter().skip(1) {
            assert!(gone(name), "{name}");
        }
        // The test made the unknown container, so the test removes it.
        local
            .power(&build.project, &names[0], orbit_incus::Power::Kill, soon())
            .expect("a kill");
        local
            .delete_instance(&build.project, &names[0], soon())
            .expect("a delete");
        let current = stable(soon()).expect("the stable alias");
        assert_ne!(current, good);
        assert_eq!(local.image_exists(&build.project, &good, soon()), Ok(false));
        assert_eq!(
            local.image_exists(&build.project, &current, soon()),
            Ok(true)
        );
        assert_eq!(
            local
                .image_alias(&build.project, &versioned(&second), soon())
                .expect("a read")
                .map(|alias| alias.fingerprint),
            Some(current)
        );
    }

    /// Launches an Instance from the stable alias of `build` and checks what the recipe made in it,
    /// then removes it.
    fn assert_real_guest(local: &Local, build: &ImageBuild, proxy: &str, root: Option<&str>) {
        let project = build.project.as_str();
        let name = "orbit-proof-guest";
        let soon = || Instant::now() + Duration::from_secs(120);
        orbit_incus::instance_create(&orbit_incus::CreateRequest {
            socket: Some(local_socket()),
            project: project.to_owned(),
            name: name.to_owned(),
            image: build.image.clone(),
            config: BTreeMap::new(),
            profiles: None,
            root: None,
            timeout_seconds: 300,
        })
        .expect("a guest from the image");
        local
            .power(project, name, orbit_incus::Power::Start, soon())
            .expect("a start");
        let run = |argv: &[&str]| {
            let argv: Vec<String> = argv.iter().map(|part| (*part).to_owned()).collect();
            let out = local
                .exec(
                    project,
                    name,
                    &orbit_incus::LocalCommand {
                        argv: &argv,
                        uid: 0,
                        gid: 0,
                        cwd: "/",
                        stdin: None,
                        max_output: 1 << 20,
                    },
                    soon(),
                )
                .expect("an exec");
            (out.code, String::from_utf8_lossy(&out.stdout).into_owned())
        };
        // Each container writes its own machine-id at its first start.
        let mut machine_id = String::new();
        for _ in 0..60 {
            machine_id = run(&["cat", "/etc/machine-id"]).1.trim().to_owned();
            if !machine_id.is_empty() {
                break;
            }
            std::thread::sleep(Duration::from_secs(1));
        }
        assert!(
            machine_id.len() == 32 && machine_id.bytes().all(|b| b.is_ascii_hexdigit()),
            "{machine_id:?}"
        );
        let home = "/var/lib/orbit/vite-plus-home";
        let (code, owners) = run(&[
            "stat",
            "-c",
            "%n %U:%G %a",
            WORKSPACE,
            home,
            &format!("{home}/cache"),
            &format!("{home}/js_runtime/node"),
            "/home/agent",
            "/var/www",
            "/etc/sudoers.d/orbit-agent",
            "/etc/netplan/90-orbit-no-dns.yaml",
            "/etc/systemd/resolved.conf.d/90-orbit-no-dns.conf",
            "/etc/apt/apt.conf.d/90orbit-egress",
            "/etc/profile.d/90-orbit-runtime.sh",
            "/etc/systemd/system.conf.d/90-orbit-runtime.conf",
            "/etc/sysctl.d/90-orbit-no-userns.conf",
            "/etc/cloud/cloud-init.disabled",
            "/etc/orbit",
        ]);
        assert_eq!(code, 0, "{owners}");
        assert_eq!(
            owners,
            format!(
                "{WORKSPACE} agent:www-data 2770\n{home} agent:www-data 2770\n{home}/cache agent:www-data 2770\n\
                 {home}/js_runtime/node agent:www-data 2770\n/home/agent agent:agent 700\n/var/www www-data:www-data 750\n\
                 /etc/sudoers.d/orbit-agent root:root 440\n/etc/netplan/90-orbit-no-dns.yaml root:root 600\n\
                 /etc/systemd/resolved.conf.d/90-orbit-no-dns.conf root:root 644\n\
                 /etc/apt/apt.conf.d/90orbit-egress root:root 644\n/etc/profile.d/90-orbit-runtime.sh root:root 644\n\
                 /etc/systemd/system.conf.d/90-orbit-runtime.conf root:root 644\n\
                 /etc/sysctl.d/90-orbit-no-userns.conf root:root 644\n/etc/cloud/cloud-init.disabled root:root 644\n\
                 /etc/orbit root:root 755\n"
            )
        );
        // The shared folders' default ACL reaches the folders made inside them.
        for dir in [
            WORKSPACE,
            &format!("{home}/cache"),
            &format!("{home}/js_runtime/node"),
        ] {
            let acl = run(&["getfacl", "--omit-header", "--absolute-names", dir]).1;
            for entry in [
                "group:www-data:rwx",
                "default:group:www-data:rwx",
                "default:other::---",
            ] {
                assert!(acl.lines().any(|line| line == entry), "{dir}: {acl}");
            }
        }
        assert_eq!(run(&["id", "-u", "agent"]).1, "2750\n");
        assert!(
            run(&["id", "-nG", "agent"])
                .1
                .split_whitespace()
                .any(|g| g == "www-data")
        );
        assert_eq!(
            run(&["passwd", "-S", "agent"]).1.split_whitespace().nth(1),
            Some("L")
        );
        assert_eq!(run(&["getent", "passwd", "ubuntu"]).0, 2);
        assert_eq!(run(&["getent", "group", "lxd"]).0, 2);
        let sudoers = run(&["ls", "-A", "/etc/sudoers.d"]).1;
        assert!(
            sudoers.lines().all(|f| f == "README" || f == "orbit-agent")
                && sudoers.lines().any(|f| f == "orbit-agent"),
            "{sudoers}"
        );
        assert_eq!(
            run(&["runuser", "-u", "agent", "--", "sudo", "-n", "true"]).0,
            0
        );
        let mut query = vec!["dpkg-query", "-W", "-f=${Status}\n"];
        query.extend(IMAGE_PACKAGES);
        let development = build.flavor == Flavor::Development;
        if development {
            query.extend(DEV_PACKAGES);
        }
        let status = run(&query).1;
        let packages = IMAGE_PACKAGES.len() + if development { DEV_PACKAGES.len() } else { 0 };
        assert_eq!(
            status,
            "install ok installed\n".repeat(packages),
            "{status}"
        );
        if development {
            assert_eq!(
                run(&["readlink", "-e", FD_LINK.0]).1,
                format!("{}\n", FD_LINK.1)
            );
            for unit in UNATTENDED_UNITS {
                let path = format!("/etc/systemd/system/{unit}");
                assert_eq!(run(&["readlink", &path]).1, "/dev/null\n", "{unit}");
            }
        }
        assert_eq!(
            run(&[
                "readlink",
                crate::executor::instance::incus::WAIT_ONLINE_UNIT_PATH
            ])
            .1,
            "/dev/null\n"
        );
        assert_eq!(run(&["grep", "-cx", PROC_HIDEPID, "/etc/fstab"]).1, "1\n");
        assert_eq!(
            run(&["readlink", &format!("{home}/bin")]).1,
            "/opt/orbit-runtime/current/vite-plus-home/bin\n"
        );
        let profile = run(&["cat", "/etc/profile.d/90-orbit-runtime.sh"]).1;
        assert!(
            profile.contains(&format!("HTTPS_PROXY={proxy}")),
            "{profile}"
        );
        let resolved = run(&["cat", "/etc/systemd/resolved.conf.d/90-orbit-no-dns.conf"]).1;
        assert_eq!(resolved, container_no_dns_files("orbit")[1].2);
        assert_ne!(
            run(&[
                "test",
                "-f",
                "/var/lib/dbus/machine-id",
                "-a",
                "!",
                "-L",
                "/var/lib/dbus/machine-id"
            ])
            .0,
            0
        );
        if let Some(pem) = root {
            let line = pem.lines().nth(1).expect("a certificate body");
            assert_eq!(
                run(&["grep", "-cxF", line, "/etc/ssl/certs/ca-certificates.crt"]).1,
                "1\n"
            );
        }
        local
            .power(project, name, orbit_incus::Power::Kill, soon())
            .expect("a kill");
        local
            .delete_instance(project, name, soon())
            .expect("a delete");
    }

    fn local_socket() -> String {
        std::env::var("ORBIT_TEST_INCUS_IMAGE_SOCKET").expect("the socket")
    }

    #[test]
    fn prune_old_images_fails_closed_when_instance_list_errors_or_is_malformed() {
        let stock = RemoteImage::parse(STOCK_IMAGE).unwrap();
        let stock_fp = "eeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeee";
        let unused_fp = "cccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccc";
        let other_fp = "b".repeat(64);
        // Each list also holds a healthy instance, so one uninspectable entry alone stops the pruning.
        let beside = |entry: Value| {
            let healthy = json!({"name": "ok", "config": {"volatile.base_image": other_fp}});
            Some(json!([healthy, entry]))
        };
        for bad_instances in [
            None,
            Some(json!({"unexpected": true})),
            beside(json!({"name": "instance-1", "status": "Error"})),
            beside(json!({"name": "instance-1", "config": null, "expanded_config": null})),
            beside(json!({"name": "instance-1", "config": {}, "expanded_config": {}})),
            beside(json!({"name": "instance-1", "config": "unreadable"})),
            beside(json!({"name": "instance-1", "config": {"volatile.base_image": null}})),
            beside(json!({"name": "instance-1", "config": {"volatile.base_image": ""}})),
            beside(json!({
                "name": "instance-1",
                "config": {"volatile.uuid": "1"},
                "expanded_config": {"volatile.base_image": 7},
            })),
            beside(json!("instance-1")),
        ] {
            let fake = orbit_incus::fake::Fake::new();
            fake.insert(
                "/1.0/images?project=orbit-instances&recursion=1",
                json!([{
                    "fingerprint": unused_fp,
                    "aliases": [{"name": "orbit-instance-333333333333"}]
                }, cached_stock(stock_fp)]),
            );
            for fp in [unused_fp, stock_fp] {
                fake.insert(
                    &format!("/1.0/images/{fp}?project=orbit-instances"),
                    json!({"fingerprint": fp}),
                );
            }
            if let Some(doc) = bad_instances {
                fake.insert("/1.0/instances?project=orbit-instances&recursion=1", doc);
            }
            let local = Local::at(&fake.socket());
            assert!(
                prune_old_images(&local, "orbit-instances", "orbit-instance", Some(&stock))
                    .is_empty()
            );
            for fp in [unused_fp, stock_fp] {
                assert!(
                    fake.doc(&format!("/1.0/images/{fp}?project=orbit-instances"))
                        .is_some()
                );
            }
            assert!(fake.calls().iter().all(|c| c.method == "GET"));
        }
    }

    #[test]
    fn prune_old_images_reads_references_from_either_configuration_and_prunes_without_instances() {
        let stock = RemoteImage::parse(STOCK_IMAGE).unwrap();
        let fp = "e".repeat(64);
        for (instances, pruned) in [
            (json!([]), true),
            (json!([{"config": {"volatile.uuid": "1"}}]), true),
            (json!([{"config": {"volatile.base_image": fp}}]), false),
            (
                json!([{"config": null, "expanded_config": {"volatile.base_image": fp}}]),
                false,
            ),
            (
                json!([{
                    "config": {"volatile.uuid": "1"},
                    "expanded_config": {"volatile.base_image": fp},
                }]),
                false,
            ),
        ] {
            let fake = orbit_incus::fake::Fake::new();
            let image = format!("/1.0/images/{fp}?project=orbit-instances");
            fake.insert(&image, cached_stock(&fp));
            fake.insert(
                "/1.0/instances?project=orbit-instances&recursion=1",
                instances.clone(),
            );
            let local = Local::at(&fake.socket());
            let deleted =
                prune_old_images(&local, "orbit-instances", "orbit-instance", Some(&stock));
            assert_eq!(!deleted.is_empty(), pruned, "{instances}");
            assert_eq!(fake.doc(&image).is_none(), pruned, "{instances}");
        }
    }

    #[test]
    fn supports_idmapped_mounts_gates_dev_pkg_cache_by_nesting_kernel_and_pool() {
        let zfs_22 = json!({
            "api_extensions": ["storage_shifted"],
            "environment": {
                "kernel_features": {"idmapped_mounts": "true"},
                "storage_supported_drivers": [
                    {"Name": "btrfs", "Version": "6.6.3"},
                    {"Name": "zfs", "Version": "2.2.2-0ubuntu9"}
                ]
            }
        });
        // Incus 7.x omits `kernel_features.idmapped_mounts` and reports `kernel_version` + `storage_shifted`.
        let incus_7 = json!({
            "api_extensions": ["storage_shifted"],
            "environment": {
                "kernel_features": {},
                "kernel_version": "7.0.0-44-generic",
                "storage_supported_drivers": [
                    {"Name": "btrfs", "Version": "6.17.1"},
                    {"Name": "zfs", "Version": "2.4.1-1ubuntu5.1"}
                ]
            }
        });
        let old_kernel = json!({
            "api_extensions": ["storage_shifted"],
            "environment": {
                "kernel_features": {},
                "kernel_version": "5.4.0-100-generic",
                "storage_supported_drivers": [
                    {"Name": "btrfs", "Version": "5.4"}
                ]
            }
        });
        let no_ext = json!({
            "api_extensions": ["other_ext"],
            "environment": {
                "kernel_features": {"idmapped_mounts": "true"},
                "kernel_version": "6.8.0-45-generic"
            }
        });
        let zfs_21 = json!({
            "api_extensions": ["storage_shifted"],
            "environment": {
                "kernel_features": {"idmapped_mounts": "true"},
                "storage_supported_drivers": [
                    {"Name": "zfs", "Version": "2.1.5-1ubuntu6"}
                ]
            }
        });
        let no_idmap = json!({
            "api_extensions": ["storage_shifted"],
            "environment": {
                "kernel_features": {"idmapped_mounts": "false"},
                "kernel_version": "6.8.0-45-generic"
            }
        });

        assert!(supports_idmapped_mounts(false, Some(&zfs_22), Some("zfs")));
        assert!(supports_idmapped_mounts(
            false,
            Some(&zfs_22),
            Some("btrfs")
        ));
        assert!(supports_idmapped_mounts(false, Some(&incus_7), Some("zfs")));
        assert!(supports_idmapped_mounts(
            false,
            Some(&incus_7),
            Some("btrfs")
        ));
        assert!(!supports_idmapped_mounts(true, Some(&incus_7), Some("zfs")));
        assert!(!supports_idmapped_mounts(
            true,
            Some(&incus_7),
            Some("btrfs")
        ));
        assert!(!supports_idmapped_mounts(
            false,
            Some(&old_kernel),
            Some("btrfs")
        ));
        assert!(!supports_idmapped_mounts(
            false,
            Some(&no_ext),
            Some("btrfs")
        ));
        assert!(!supports_idmapped_mounts(true, Some(&zfs_22), Some("zfs")));
        assert!(!supports_idmapped_mounts(
            true,
            Some(&zfs_22),
            Some("btrfs")
        ));
        assert!(!supports_idmapped_mounts(false, Some(&zfs_21), Some("zfs")));
        assert!(!supports_idmapped_mounts(
            false,
            Some(&no_idmap),
            Some("btrfs")
        ));
        assert!(!supports_idmapped_mounts(false, None, Some("zfs")));
        assert!(!supports_idmapped_mounts(false, Some(&zfs_22), Some("dir")));
        assert!(!supports_idmapped_mounts(false, Some(&zfs_22), None));

        // End-to-end query via Fake Incus for both capable (Incus 7.x) and nested/unsupported nodes.
        let fake = orbit_incus::fake::Fake::new();
        fake.insert("/1.0", incus_7);
        fake.insert(
            "/1.0/storage-pools/orbit-instances",
            json!({"name": "orbit-instances", "driver": "zfs", "config": {}}),
        );
        let local = Local::at(&fake.socket());
        assert_eq!(
            dev_pkg_cache_supported(&local, false, "orbit-instances"),
            Ok(true)
        );
        assert_eq!(
            dev_pkg_cache_supported(&local, true, "orbit-instances"),
            Ok(false)
        );
        assert_eq!(
            dev_pkg_cache_supported(&local, false, "missing-pool"),
            Ok(false)
        );
        // Transient Incus socket errors fail closed with Err rather than falsely claiming unsupported.
        let dead = Local::at("/nonexistent/orbit-test-incus.sock");
        assert!(dev_pkg_cache_supported(&dead, false, "orbit-instances").is_err());
        assert!(dev_pkg_cache_supported_for_driver(&dead, false, Some("zfs")).is_err());
        assert_eq!(
            dev_pkg_cache_supported(&dead, true, "orbit-instances"),
            Ok(false)
        );
        assert_eq!(
            dev_pkg_cache_supported_for_driver(&dead, true, Some("zfs")),
            Ok(false)
        );
    }

    #[test]
    fn shared_pkg_cache_env_and_device_respect_dev_vs_prod_and_nested_boundary() {
        let s = settings("orbit");
        let dev_build = ImageBuild::from_settings(&s, Flavor::Development);
        let prod_build = ImageBuild::from_settings(&s, Flavor::Production);
        let dev_prepare = recipe_text(&dev_build.recipe("http://10.253.0.1:3128", true));
        let nested_dev_prepare = recipe_text(&dev_build.recipe("http://10.253.0.1:3128", false));
        let prod_prepare = recipe_text(&prod_build.recipe("http://10.253.0.1:3128", true));
        assert!(
            PKG_CACHE_ENV
                .iter()
                .any(|(k, v)| *k == "pnpm_config_store_dir" && *v == "/srv/orbit-cache/pnpm")
        );
        assert!(!dev_prepare.contains("PNPM_STORE_DIR"));
        assert!(dev_prepare.contains("if [ -d /srv/orbit-cache ]; then"));
        for (key, value) in PKG_CACHE_ENV {
            let assignment = format!("{key}={value}");
            assert!(
                dev_prepare.contains(&assignment),
                "dev image missing {assignment}"
            );
            assert!(
                !nested_dev_prepare.contains(key),
                "nested dev image must not mention {key}"
            );
            assert!(
                !prod_prepare.contains(key),
                "prod image must not mention {key}"
            );
        }
        assert!(!nested_dev_prepare.contains(PKG_CACHE_MOUNT));
        assert!(!prod_prepare.contains(PKG_CACHE_MOUNT));
    }

    #[test]
    fn ensure_pkg_cache_volume_creates_shifted_for_dev_plain_for_prod_and_quota_only_on_zfs() {
        let fake = orbit_incus::fake::Fake::new();
        fake.insert(
            "/1.0/projects/orbit-instances",
            json!({"name": "orbit-instances", "config": {"features.storage.volumes": "true"}}),
        );
        fake.insert(
            "/1.0/projects/orbit-releases",
            json!({"name": "orbit-releases", "config": {"features.storage.volumes": "true"}}),
        );
        fake.insert(
            "/1.0/storage-pools/orbit-instances",
            json!({"name": "orbit-instances", "driver": "zfs", "config": {}}),
        );
        fake.insert(
            "/1.0/storage-pools/orbit-releases",
            json!({"name": "orbit-releases", "driver": "btrfs", "config": {}}),
        );

        let socket = fake.socket();
        assert_eq!(
            ensure_pkg_cache_volume_for_pool(
                Some(&socket),
                "orbit-instances",
                "orbit-instances",
                "orbit-pkg-cache",
                true,
            ),
            Ok(1)
        );
        assert_eq!(
            ensure_pkg_cache_volume_for_pool(
                Some(&socket),
                "orbit-instances",
                "orbit-instances",
                "orbit-pkg-cache",
                true,
            ),
            Ok(0)
        );
        let dev_vol = fake
            .doc("/1.0/storage-pools/orbit-instances/volumes/custom/orbit-pkg-cache?project=orbit-instances")
            .expect("dev pkg-cache volume");
        assert_eq!(dev_vol["config"]["security.shifted"], "true");
        assert_eq!(dev_vol["config"]["size"], PKG_CACHE_SIZE);

        assert_eq!(
            ensure_pkg_cache_volume_for_pool(
                Some(&socket),
                "orbit-releases",
                "orbit-releases",
                "orbit-pkg-cache",
                false,
            ),
            Ok(1)
        );
        let prod_vol = fake
            .doc("/1.0/storage-pools/orbit-releases/volumes/custom/orbit-pkg-cache?project=orbit-releases")
            .expect("prod pkg-cache volume");
        assert!(prod_vol["config"].get("security.shifted").is_none());
        assert!(prod_vol["config"].get("size").is_none());
    }

    #[test]
    fn host_removal_allows_and_deletes_prepare_profile_and_pkg_cache_volume_before_project() {
        let dir = tempfile::tempdir().unwrap();
        let (incus, r) = host_fixture(&dir.path().join("none"));
        let local = orbit_incus::Local::at(&incus.socket());
        let vol_target = format!(
            "/1.0/storage-pools/{}/volumes/custom/{}?project={}",
            r.pool, r.pkg_cache_volume, r.project
        );
        let prep_target = format!("/1.0/profiles/{PREPARE_PROFILE}?project={}", r.project);
        incus.insert(
            &format!("/1.0/projects/{}", r.project),
            json!({"name": r.project}),
        );
        incus.insert(&format!("/1.0/instances?project={}", r.project), json!([]));
        incus.insert(
            &format!("/1.0/storage-pools/{}", r.pool),
            pool_doc(&r.owner, true, &[&vol_target, &prep_target]),
        );
        // The role's own shared package cache volume and `prepare` profile must not block host_free.
        assert_eq!(host_free(&local, &r), Ok(()));

        incus.insert(&format!("/1.0/images?project={}", r.project), json!([]));
        incus.insert(
            &prep_target,
            json!({"name": PREPARE_PROFILE, "project": r.project, "config": {}, "devices": {"pkg-cache": {}}}),
        );
        incus.insert(
            &format!("/1.0/profiles/default?project={}", r.project),
            json!({"name": "default", "config": {}, "devices": {"pkg-cache": {}}}),
        );
        incus.insert(&vol_target, json!({"name": r.pkg_cache_volume}));
        assert_eq!(host_remove_with(&local, &r, |_, _| Ok(false)), Ok(true));
        let writes: Vec<(String, String)> = incus
            .calls()
            .into_iter()
            .filter(|c| c.method != "GET")
            .map(|c| (c.method, c.target))
            .collect();
        let del_prepare = writes
            .iter()
            .position(|(m, t)| m == "DELETE" && t == &prep_target)
            .expect("delete prepare profile");
        let put_profile = writes
            .iter()
            .position(|(m, t)| m == "PUT" && t.starts_with("/1.0/profiles/default"))
            .expect("empty default profile");
        let del_vol = writes
            .iter()
            .position(|(m, t)| m == "DELETE" && t == &vol_target)
            .expect("delete pkg-cache volume");
        let del_proj = writes
            .iter()
            .position(|(m, t)| m == "DELETE" && t == &format!("/1.0/projects/{}", r.project))
            .expect("delete project");
        assert!(
            del_prepare < del_vol && put_profile < del_vol && del_vol < del_proj,
            "{writes:?}"
        );
    }
}
