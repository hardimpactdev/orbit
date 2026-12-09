//! The Instance container host: Incus, its pool (ZFS dataset on a real node, btrfs on a nested
//! node), ZFS ARC cap, bridge, egress proxy (`orbit-agent proxy`), guard NIC ACL, project, default
//! profile, and the Instance image, as Orbit's app-dev convergence prepares a Node.
//!
//! Incus comes from Orbit's pinned packages and is never upgraded in place. A node with
//! `zfs_parent_dataset` configured makes `<zfs_parent_dataset>/<pool>` as a ZFS Incus pool tagged
//! with [`pool_owner`], and caps the ZFS ARC (`zfs_arc_max`). A nested node without
//! `zfs_parent_dataset` gets a btrfs pool in [`nested_pool_source`], which the role makes on the
//! node's btrfs root and removes with the role. Development containers get the node's runtime
//! folder read-only at the same path; production release containers carry a copy of it in their
//! image instead. Containers reach the internet only through the node's egress proxy on the
//! bridge's gateway address.
//!
//! The pool, bridge, project and profile go through `orbit-incus` ([`converge`]). The image build
//! and the removal stay scripts: `orbit-incus` has no image primitives.

use std::collections::{BTreeMap, BTreeSet};
use std::os::unix::fs::DirBuilderExt;
use std::path::Path;
use std::time::{Duration, Instant};

use orbit_incus::{
    FileKind, FileOwner, FilePath, Local, NetworkRequest, PoolQuery, PoolRequest, ProfileRequest,
    ProjectRequest,
};
use serde_json::{Value, json};

use super::{Settings, Step, access, egress, fetch, pins, render, runner, runtime};
use crate::executor::schedules::reporter;
use runtime::Flavor;

const IMAGE: &str = include_str!("../../../../../node/scripts/instance-image.sh");
const PREPARE: &str = include_str!("../../../../../node/instances/image-prepare.sh");

/// The stock image the Instance image starts from (Orbit's `ubuntu-26.04-instance-stock`).
pub const STOCK_IMAGE: &str = "images:ubuntu/26.04";

/// The workspace inside every Instance container, owned by `agent` (Orbit's `InstanceHostIntent::Workspace`).
pub const WORKSPACE: &str = "/srv/workspace";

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
/// `instance_project` setting (for example `omega-instances` on Beast) when set.
pub fn project(s: &Settings, flavor: Flavor) -> String {
    let s = s.effective();
    match flavor {
        Flavor::Development => s
            .instance_project
            .unwrap_or_else(|| format!("{}-{}", s.prefix, kind(flavor))),
        Flavor::Production => format!("{}-{}", s.prefix, kind(flavor)),
    }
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

/// The PHP build's folder in the runtime folder, as containers see it: mounted from the node in a development
/// container, part of the image in a release container, at the same path.
pub fn php_bin(s: &Settings) -> String {
    format!("{}/current/php/{}/bin", runtime::root(s), pins::PHP_VERSION)
}

/// The `PATH` of every process in a container: the runtime folder's PHP and programs first.
pub fn path(s: &Settings) -> String {
    format!(
        "{}:{}/current/bin:/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin",
        php_bin(s),
        runtime::root(s)
    )
}

fn incus_deb(s: &Settings, name: &str) -> String {
    format!("{}/debs/{name}_{}.deb", s.cache(), pins::INCUS_VERSION)
}

/// The writable Vite+ home inside every Instance container (Orbit's `/var/lib/orbit/vite-plus-home`).
/// Links `bin`, `current`, the `vp` version folder, `config.json`, and the bundled Node.js release under
/// `js_runtime/node/<version>` to the read-only runtime folder's `current/vite-plus-home`, keeping `cache`,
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

/// The environment every process in a container gets besides its `PATH`: Vite+'s home and, when
/// the node sets an egress proxy, lower/upper-case proxy variables and `NODE_USE_ENV_PROXY=1`
/// (Orbit's `InstanceImage::environment` and `InstanceEgress::environment`).
fn environment(vp_home: &str, proxy: Option<&str>) -> Vec<(&'static str, String)> {
    let mut vars = vec![
        ("VP_HOME", vp_home.to_owned()),
        ("VP_NO_UPDATE_CHECK", "1".to_owned()),
    ];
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

fn assignments(path: &str, env: &[(&str, String)]) -> String {
    let mut parts = Vec::with_capacity(env.len() + 1);
    parts.push(format!("PATH={path}"));
    for (key, value) in env {
        parts.push(format!("{key}={value}"));
    }
    parts.join(" ")
}

/// The container files that name the node's egress proxy (`http://<gateway>:3128`): the runtime environment of systemd
/// units and login shells, and apt's proxy. The image prepare script writes the same files when the image is built on
/// a node; `instance.transfer_import` writes them for the destination node, whose bridge gateway may differ.
pub fn node_bound_files(s: &Settings, proxy: &str) -> Vec<(String, String)> {
    let runtime = runtime::root(s);
    let env = environment(&vp_home(s), Some(proxy));
    let shell_path = format!("{}:{runtime}/current/bin:$PATH", php_bin(s));
    let mut files = vec![
        (
            format!("/etc/systemd/system.conf.d/90-{}-runtime.conf", s.prefix),
            format!(
                "# Managed by Orbit.\n[Manager]\nDefaultEnvironment={}\n",
                assignments(&path(s), &env)
            ),
        ),
        (
            format!("/etc/profile.d/90-{}-runtime.sh", s.prefix),
            format!(
                "# Managed by Orbit.\nexport {}\n",
                assignments(&shell_path, &env)
            ),
        ),
    ];
    if let Some(proxy) = container_proxy(Some(proxy)) {
        files.push((
            apt_egress_conf(s),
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

/// The prepare script's lines that install `root` (PEM) as [`fleet_root_file`]. A PEM certificate holds no single quote.
fn trust_lines(prefix: &str, root: Option<&str>) -> String {
    match root {
        Some(pem) if !pem.contains('\'') => format!(
            "install -d -o root -g root -m 0755 /usr/local/share/ca-certificates\nprintf '%s' '{pem}' > {file}\nchmod 0644 {file}\nupdate-ca-certificates >/dev/null\n",
            file = fleet_root_file(prefix),
        ),
        _ => String::new(),
    }
}

/// Renders the image prepare script for explicit container egress `proxy` (`http://<gateway>:3128`).
#[allow(clippy::too_many_arguments)]
fn render_prepare_script(
    prefix: &str,
    runtime: &str,
    php_bin: &str,
    path: &str,
    vp_home: &str,
    apt_egress_conf: &str,
    proxy: Option<&str>,
    fleet_root: Option<&str>,
) -> String {
    let shared_vp_home = format!("{runtime}/current/vite-plus-home");
    let env = environment(vp_home, proxy);
    let shell_path = format!("{php_bin}:{runtime}/current/bin:$PATH");
    let apt_proxy = match container_proxy(proxy) {
        Some(proxy) => format!(
            "printf '// Managed by Orbit.\\nAcquire::http::Proxy \"%s\";\\nAcquire::https::Proxy \"%s\";\\n' '{proxy}' '{proxy}' > {apt_egress_conf}\nchmod 0644 {apt_egress_conf}\n",
        ),
        None => String::new(),
    };
    render(
        PREPARE,
        &[
            ("prefix", prefix),
            ("workspace", WORKSPACE),
            ("vp_home", vp_home),
            ("shared_vp_home", &shared_vp_home),
            ("vp_version", pins::VITE_PLUS_VERSION),
            ("node_version", pins::NODE_VERSION),
            ("apt_proxy", &apt_proxy),
            ("fleet_root", &trust_lines(prefix, fleet_root)),
            ("systemd_environment", &assignments(path, &env)),
            ("shell_environment", &assignments(&shell_path, &env)),
        ],
    )
}

#[cfg(test)]
pub fn prepare(s: &Settings, flavor: Flavor) -> String {
    ImageBuild::from_settings(s, flavor).render_prepare(s.instance_proxy.as_deref().unwrap_or(""))
}

/// The two container no-DNS files written into the Instance image and converged onto existing
/// containers (Orbit's `InstanceImage::egress`): netplan ignores DHCP DNS/domains on `eth0` and
/// `systemd-resolved` clears global and fallback resolvers so direct lookups fail at once instead
/// of waiting for a server the bridge does not answer for.
pub fn container_no_dns_files(prefix: &str) -> [(String, &'static str, &'static str); 2] {
    [
        (
            format!("/etc/netplan/90-{prefix}-no-dns.yaml"),
            "0600",
            "# Managed by Orbit.\nnetwork:\n  version: 2\n  ethernets:\n    eth0:\n      dhcp4: true\n      dhcp4-overrides:\n        use-dns: false\n        use-domains: false\n",
        ),
        (
            format!("/etc/systemd/resolved.conf.d/90-{prefix}-no-dns.conf"),
            "0644",
            "# Managed by Orbit.\n[Resolve]\nDNS=\nFallbackDNS=\n",
        ),
    ]
}

/// The runtime version a production image carries: `<root>/<version>`, its Vite+ home, and `current` pointing at it.
/// Each release container is a copy of the image it was built from, so it keeps this version through every later
/// converge, and so does a rollback to it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Bake {
    pub root: String,
    pub version: String,
    pub vite_plus_home: String,
}

/// What [`Step::InstanceImage`] needs to build the node's Instance image once the bridge (and
/// therefore the node's egress proxy address `http://<gateway>:3128`) exists. Carries the embedded
/// `prepare` and `build_script` templates so `check::plan_digest` changes whenever the image
/// definition changes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ImageBuild {
    pub project: String,
    pub bridge: String,
    pub image: String,
    pub stock: String,
    pub prefix: String,
    pub flavor: Flavor,
    pub runtime: String,
    pub php_bin: String,
    pub path: String,
    pub vp_home: String,
    pub apt_egress_conf: String,
    /// The runtime the image carries: production only. A development image mounts the node's folder instead.
    pub bake: Option<Bake>,
    /// The Fleet Root CA certificate (PEM) the image trusts, from the node's PKI. Its SHA-256 is part of the image's
    /// name, so a new root builds a new image.
    pub fleet_root: Option<String>,
    pub prepare: &'static str,
    pub build_script: &'static str,
}

impl ImageBuild {
    pub fn from_settings(s: &Settings, flavor: Flavor) -> Self {
        Self {
            project: project(s, flavor),
            bridge: bridge(s),
            image: image(s),
            stock: STOCK_IMAGE.to_owned(),
            prefix: s.prefix.clone(),
            flavor,
            runtime: runtime::root(s),
            php_bin: php_bin(s),
            path: path(s),
            vp_home: vp_home(s),
            apt_egress_conf: apt_egress_conf(s),
            bake: (flavor == Flavor::Production).then(|| Bake {
                root: runtime::root(s),
                version: runtime::version(),
                vite_plus_home: runtime::vite_plus_home(s),
            }),
            fleet_root: s.effective().pki.map(|p| p.root),
            prepare: PREPARE,
            build_script: IMAGE,
        }
    }

    /// Renders the image prepare script with `proxy` (`http://<gateway>:3128`).
    pub fn render_prepare(&self, proxy: &str) -> String {
        render_prepare_script(
            &self.prefix,
            &self.runtime,
            &self.php_bin,
            &self.path,
            &self.vp_home,
            &self.apt_egress_conf,
            Some(proxy),
            self.fleet_root.as_deref(),
        )
    }

    /// SHA-256 of the Fleet Root CA certificate the image trusts, or empty without one.
    pub fn fleet_root_sha256(&self) -> String {
        self.fleet_root
            .as_deref()
            .map(|pem| orbit_proto::pki::sha256_hex(pem.as_bytes()))
            .unwrap_or_default()
    }
}

/// The image build script's arguments: `project stable stock prepare`, then the baked runtime's
/// `root version vite-plus-home` or three empty strings, then the SHA-256 of the Fleet Root CA the image trusts.
fn image_args(build: &ImageBuild, prepare: String) -> Vec<String> {
    let mut args = vec![
        build.project.clone(),
        build.image.clone(),
        build.stock.clone(),
        prepare,
    ];
    match &build.bake {
        Some(b) => args.extend([b.root.clone(), b.version.clone(), b.vite_plus_home.clone()]),
        None => args.extend([String::new(), String::new(), String::new()]),
    }
    args.push(build.fleet_root_sha256());
    args
}

/// Builds the Instance image using the bridge's egress proxy (`http://<gateway>:3128`).
pub fn build_image(build: &ImageBuild) -> Result<bool, String> {
    let gateway = crate::executor::instance::incus::bridge_address(&build.bridge)?
        .ok_or_else(|| format!("bridge {} has no IPv4 address", build.bridge))?;
    let proxy = egress::origin(&gateway);
    let prepare = build.render_prepare(&proxy);
    runner::run_script(IMAGE, &image_args(build, prepare), None)
}

pub fn install(s: &Settings, flavor: Flavor) -> Vec<Step> {
    let base = incus_deb(s, "incus-base");
    let client = incus_deb(s, "incus-client");
    let mut steps = vec![
        Step::Packages(vec!["ca-certificates".into(), "curl".into()]),
        fetch(&pins::INCUS_BASE_DEB, base.clone()),
        fetch(&pins::INCUS_CLIENT_DEB, client.clone()),
        Step::IncusInstall {
            base,
            client,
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
        pool: pool(s, flavor),
        pool_owner: pool_owner(s),
        nested_source: nested_pool_source(s, flavor),
        zfs_parent_dataset: s.zfs_parent_dataset.clone(),
        zfs_arc_max: s.zfs_arc_max,
        zfs_arc_conf: zfs_arc_conf(s),
        runtime: (flavor == Flavor::Development).then(|| runtime::root(s)),
        path: path(s),
        vp_home: vp_home(s),
        egress: egress::Config::from_settings(s),
        guard_acl: access::guard_acl(s),
        allowed_bridge_ports: access::bridge_ports(s, flavor),
        isolated: flavor == Flavor::Development,
        address_problems: s.address_problems(),
    })));
    steps.push(Step::InstanceImage(Box::new(ImageBuild::from_settings(
        s, flavor,
    ))));
    steps
}

/// Removes the flavor's project once it holds no container, the bridge once no project uses it, and the pool and its
/// folder when the role made them ([`pool_owner`]) and nothing uses the pool. An operator's pool and Incus stay.
/// Whether this node runs inside a container (a nested node).
fn in_container() -> bool {
    std::process::Command::new("systemd-detect-virt")
        .args(["--container", "--quiet"])
        .status()
        .is_ok_and(|s| s.success())
}

/// The drop-in [`nested_conf`] holds on a nested node: Incus without AppArmor, which cannot load a profile there.
pub const NESTED_CONF: &str = "[Service]\nEnvironment=INCUS_SECURITY_APPARMOR=false\n";

/// Installs Incus from the pinned `.deb` files `base` and `client` on a node without the daemon's package
/// (`incus-base`); a node that has it keeps the Incus it runs, never upgraded or downgraded. A nested node first gets
/// [`NESTED_CONF`] at `nested_conf`, before Incus first starts, and a running Incus restarts to take a new one. Answers
/// whether anything changed.
///
/// # Errors
///
/// A write, `apt-get` or `systemctl` call that fails.
pub fn incus_install(base: &str, client: &str, nested_conf: &str) -> Result<bool, String> {
    let mut changed = false;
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
        changed = true;
    }
    if !crate::observer::packages::installed().contains_key("incus-base") {
        let env = [
            ("DEBIAN_FRONTEND", "noninteractive"),
            ("NEEDRESTART_MODE", "l"),
        ];
        runner::command_env(
            &["apt-get", "-o", "DPkg::Lock::Timeout=300", "update", "-q"],
            &env,
        )?;
        runner::command_env(
            &[
                "apt-get",
                "-o",
                "DPkg::Lock::Timeout=300",
                "install",
                "--yes",
                "-q",
                "--no-install-recommends",
                "--no-remove",
                "--",
                base,
                client,
            ],
            &env,
        )?;
        changed = true;
    } else if dropin {
        // An Incus that started before the drop-in takes it now.
        runner::command(&["systemctl", "try-restart", "incus.service"])?;
    }
    Ok(changed)
}

/// What a container host's removal acts on: its project, bridge, the pool and the role's owner key on it, the folder a
/// nested node's pool lives in, and the guard ACL.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Removal {
    pub project: String,
    pub bridge: String,
    pub pool: String,
    pub owner: String,
    pub folder: String,
    pub guard_acl: String,
}

fn removal(s: &Settings, flavor: Flavor) -> Removal {
    Removal {
        project: project(s, flavor),
        bridge: bridge(s),
        pool: pool(s, flavor),
        owner: pool_owner(s),
        folder: nested_pool_source(s, flavor),
        guard_acl: access::guard_acl(s),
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
    vec![
        removal_check(s, flavor),
        Step::Remove {
            path: zfs_arc_conf(s),
        },
        Step::InstanceHostRemove(Box::new(removal(s, flavor))),
    ]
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
    // The project's images and profiles go with the project; anything else keeps the pool.
    let own = |user: &str| {
        let Some((path, query)) = user.split_once('?') else {
            return false;
        };
        query == format!("project={}", r.project)
            && ["/1.0/images/", "/1.0/profiles/"].iter().any(|collection| {
                path.strip_prefix(collection)
                    .is_some_and(|name| !name.is_empty())
            })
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
    remove_ufw_bridge: impl FnOnce(&str) -> Result<bool, String>,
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
                .filter(|f| !f.is_empty() && f.bytes().all(|b| b.is_ascii_hexdigit()))
            else {
                return Err(format!("incus listed image {image} in {}", r.project));
            };
            change(
                "DELETE",
                &format!("/1.0/images/{fingerprint}?project={}", r.project),
                None,
            )?;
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
    if read(&network)?.is_none() && remove_ufw_bridge(&r.bridge)? {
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

/// Whether `mountinfo` names `folder` as a mount point. The kernel writes a space, tab, newline or backslash in a path
/// as its octal escape.
fn mount_point_in(mountinfo: &str, folder: &Path) -> bool {
    let unescape = |field: &str| {
        field
            .replace("\\040", " ")
            .replace("\\011", "\t")
            .replace("\\012", "\n")
            .replace("\\134", "\\")
    };
    mountinfo
        .lines()
        .filter_map(|line| line.split(' ').nth(4))
        .any(|point| Path::new(&unescape(point)) == folder)
}

/// The Incus side of a container host, as Orbit's `instance-host.yml`, `instance-egress.yml`,
/// `task-container-host-system.yml`, and `task-container-host-prepare.yml` prepare it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Host {
    pub project: String,
    pub bridge: String,
    pub pool: String,
    /// The `user.*` key a pool the role makes carries ([`pool_owner`]).
    pub pool_owner: String,
    /// The folder on the node's btrfs root a nested node's pool lives in.
    pub nested_source: String,
    /// Parent ZFS dataset from the Gateway on which a missing pool creates `<parent>/<pool>`.
    pub zfs_parent_dataset: Option<String>,
    /// Explicit ZFS ARC cap in bytes; when `None`, Orbit's default applies on ZFS pools.
    pub zfs_arc_max: Option<u64>,
    /// `/etc/modprobe.d/<prefix>-instances-zfs.conf`.
    pub zfs_arc_conf: String,
    /// The runtime folder development containers mount read-only at its own path. Release containers mount none: their
    /// image carries the runtime ([`Bake`]).
    pub runtime: Option<String>,
    /// The `PATH` of every process a container session starts.
    pub path: String,
    /// The writable Vite+ home inside every container ([`vp_home`]).
    pub vp_home: String,
    /// The node's `orbit-proxy` egress proxy configuration.
    pub egress: egress::Config,
    /// The guard ACL every container NIC carries ([`access`]).
    pub guard_acl: String,
    /// The bridge gateway TCP ports the guard ACL admits (egress proxy + Mailpit on app-dev).
    pub allowed_bridge_ports: BTreeSet<u16>,
    /// Admit only containers with an isolated ID map (development). Release containers share the default unprivileged
    /// map instead, as Orbit's do: every release of an Instance mounts its one shared volume, which Incus maps to a
    /// single ID map.
    pub isolated: bool,
    /// Where the agent records development containers it could not pin ([`crate::executor::roles::Settings::address_problems`]):
    /// the drift check names each, and converge retries it.
    pub address_problems: String,
}

/// Orbit's Instance restrictions on the project: only this bridge, only isolated unprivileged containers, no VMs. Backups
/// are allowed: an Instance transfer moves the container as its `incus export`, which a restricted project refuses
/// otherwise.
pub fn project_config(host: &Host) -> BTreeMap<String, String> {
    [
        ("features.images", "true"),
        ("features.profiles", "true"),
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

/// The project's default profile: the root disk on the pool, `eth0` on the bridge isolated from the
/// other ports behind the guard ACL ([`access`]) with IPv4/MAC filtering, and, for development
/// containers, the runtime folder read-only at its own path without an idmap (`shift: false`): its
/// files are root's and world-readable, so the container reads them as `nobody`. Every container
/// mounts the agent's Schedule run report folder read-only at its own path
/// ([`crate::executor::schedules::reporter`]). Every session gets the runtime folder's `PATH`,
/// Vite+ home, and `proxy` (`http://<gateway>:3128`) as its egress proxy.
pub fn profile(host: &Host, proxy: Option<&str>) -> ProfileRequest {
    let mut config = BTreeMap::from([("environment.PATH".to_owned(), host.path.clone())]);
    for (key, value) in environment(&host.vp_home, proxy) {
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
    let mut host_sources = Vec::new();
    if let Some(runtime) = &host.runtime {
        devices.insert(
            "runtime".into(),
            device(&[
                ("type", "disk"),
                ("source", runtime),
                ("path", runtime),
                ("readonly", "true"),
                ("shift", "false"),
            ]),
        );
        host_sources.push(runtime.clone());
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
        ..ProfileRequest::default()
    }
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
/// `dev_addresses` are the Gateway's recorded development container addresses by container name;
/// with them, each running container whose NIC reserves no address is pinned
/// ([`pin_running_addresses`]). Answers whether anything changed and each container left unpinned, as a problem that
/// names it.
pub fn converge(
    host: &Host,
    dev_addresses: Option<&BTreeMap<String, String>>,
) -> Result<(bool, Vec<String>), String> {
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
                std::process::Command::new("ip")
                    .args(*args)
                    .output()
                    .map(|o| String::from_utf8_lossy(&o.stdout).into_owned())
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
    if orbit_firewall::ufw_shim::ensure_bridge(&host.bridge)? {
        changes += 1;
    }
    if egress::converge(&host.egress, gateway, &cidr)? {
        changes += 1;
    }
    let gateway_ip = gateway
        .parse()
        .map_err(|_| format!("the bridge address {address} is not IPv4"))?;
    // The profile's NICs name the guard ACL, so it exists first.
    changes += access::guard_ensure(&host.guard_acl, &host.allowed_bridge_ports, gateway_ip)?;

    changes += orbit_incus::project_ensure(&ProjectRequest {
        name: host.project.clone(),
        timeout_ms: 60_000,
        config: project_config(host),
        ..ProjectRequest::default()
    })
    .map_err(incus)?;
    let proxy = egress::origin(gateway);
    let reports = reporter::socket_folder(&host.egress.prefix);
    std::fs::create_dir_all(&reports).map_err(|e| format!("create {reports}: {e}"))?;
    changes += orbit_incus::profile_ensure(&profile(host, Some(&proxy))).map_err(incus)?;
    let (existing, problems) = converge_existing_instances(host, dev_addresses)?;
    if existing {
        changes += 1;
    }
    Ok((changes > 0, problems))
}

/// Converges existing containers in `host.project`:
/// 1. Ensures the no-DNS netplan/resolved files and `systemd-networkd-wait-online.service` mask
///    are in place (reloading systemd and restarting `systemd-resolved` if active on running
///    containers when changed).
/// 2. With `dev_addresses`, pins each running development container's address on its NIC
///    ([`pin_running_addresses`]). A container it leaves unpinned does not fail the converge: it is
///    answered as a problem, next to whether anything changed, and recorded as drift
///    ([`record_address_problems`]).
fn converge_existing_instances(
    host: &Host,
    dev_addresses: Option<&BTreeMap<String, String>>,
) -> Result<(bool, Vec<String>), String> {
    let incus_err = |f: orbit_incus::Failure| format!("{}: {}", f.code, f.detail);
    let local = orbit_incus::Local::default();
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
    let list_path = format!("/1.0/instances?project={}&recursion=1", host.project);
    let list = local
        .query::<Value>(&list_path, deadline)
        .map_err(incus_err)?;
    let Some(items) = list.as_array() else {
        return Ok((false, Vec::new()));
    };
    let no_dns = converge_existing_instances_no_dns(items, &host.project, |name, running| {
        converge_container_no_dns(&host.egress.prefix, &host.project, name, running)
    });
    let vp_homes = converge_existing_containers(items, &host.project, "Vite+ home", |name, _| {
        converge_vp_home(&host.egress.prefix, &host.project, name)
    });
    let reporters = converge_existing_containers(
        items,
        &host.project,
        "Schedule run reporter",
        |name, running| {
            if !running {
                return Ok(false);
            }
            crate::executor::schedules::converge_reporter(&host.egress.prefix, &host.project, name)
        },
    );
    let Some(recorded) = dev_addresses else {
        let changed = no_dns? | vp_homes?;
        return reporters.map(|reported| (changed || reported, Vec::new()));
    };
    use crate::executor::instance::incus;
    let pins = pin_running_addresses(
        items,
        &host.project,
        recorded,
        |name| incus::address(&host.project, name),
        |name, ip| incus::pin_address(None, &host.project, name, ip),
    );
    record_address_problems(&host.address_problems, &host.project, &pins)?;
    let changed = no_dns? | vp_homes? | reporters?;
    let credentials = converge_existing_containers(
        items,
        &host.project,
        "GitHub credentials",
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
    Ok((
        changed || credentials || pins.pinned,
        pins.problems.into_values().collect(),
    ))
}

/// What [`pin_running_addresses`] found.
#[derive(Debug, Default, PartialEq, Eq)]
struct Pins {
    /// Whether any container was pinned.
    pinned: bool,
    /// The containers left unpinned, each with its problem, by name.
    problems: BTreeMap<String, String>,
    /// The containers that hold no address yet (booting or going to sleep): skipped, and their recorded problem
    /// stays as it is until a later converge reads them.
    skipped: BTreeSet<String>,
}

/// Pins the address of each running development container whose `eth0` reserves none (Orbit pins each container's
/// address on its NIC), so a reboot past its lease cannot hand it another and Caddy keeps reaching it. Create, sleep,
/// a booting wake and a transfer pin too; this covers containers made before that, which never sleep.
///
/// `recorded` is the Gateway's recorded address by container name, the upstream Caddy routes to. A container it does
/// not name, a stopped one, or one whose NIC already reserves an address is left as it is. The container's current
/// address (`read_address`) is pinned (`pin`) only when it is the recorded one. A container that holds no address yet
/// is booting or going to sleep: it is skipped, since its create, wake or sleep pins it. A container that holds another
/// address is not pinned, since pinning would fix a lease Caddy does not route to: it is a problem
/// (`instance.address_changed`), as is a read or pin that fails. A problem names its container and never fails the
/// converge, as Orbit reports each container's converge problem in the result; [`record_address_problems`] keeps it as
/// drift.
fn pin_running_addresses<FRead, FPin>(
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
                    "{project}/{name}: instance.address_changed: eth0 reserves {other}, the Gateway records {want}"
                ),
                Err(err) => format!("{project}/{name}: pin {want}: {err}"),
            },
            Ok(Some(got)) => format!(
                "{project}/{name}: instance.address_changed: the container holds {got}, the Gateway records {want}; not pinned"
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
    let folder = Path::new(problems).join(project);
    for name in address_problems(problems, project).into_keys() {
        if !pins.problems.contains_key(&name) && !pins.skipped.contains(&name) {
            match std::fs::remove_file(folder.join(&name)) {
                Ok(()) => {}
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => return Err(format!("forget {}: {e}", folder.join(&name).display())),
            }
        }
    }
    if pins.problems.is_empty() {
        return Ok(());
    }
    std::fs::create_dir_all(&folder).map_err(|e| format!("create {}: {e}", folder.display()))?;
    for (name, problem) in &pins.problems {
        let path = folder.join(name);
        std::fs::write(&path, problem).map_err(|e| format!("record {}: {e}", path.display()))?;
    }
    Ok(())
}

/// The recorded address problems of `project`'s containers ([`record_address_problems`]), by container name.
pub(crate) fn address_problems(problems: &str, project: &str) -> BTreeMap<String, String> {
    std::fs::read_dir(Path::new(problems).join(project))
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
        if incus::push_file_changed(project, name, &path, 0, 0, mode, content.as_bytes())? {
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

fn converge_existing_instances_no_dns(
    items: &[serde_json::Value],
    project: &str,
    apply: impl FnMut(&str, bool) -> Result<bool, String>,
) -> Result<bool, String> {
    converge_existing_containers(items, project, "no-dns/wait-online", apply)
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
    let shared_home = format!("/opt/{prefix}-runtime/current/vite-plus-home");
    let shared_node_dir = format!("{shared_home}/js_runtime/node");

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

    let shared_prefix = format!("{shared_home}/");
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
                .is_some_and(|target| target.starts_with(&shared_prefix))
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
                .is_some_and(|target| target.starts_with(&shared_node_prefix))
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
fn container_instance(name: &str) -> Option<u64> {
    let rest = name.strip_prefix("prepare-").unwrap_or(name);
    let rest = rest.strip_prefix("instance-")?;
    let digits = rest.split('-').next()?;
    digits.parse().ok().filter(|id| *id > 0)
}

/// Applies one converge step to each existing container of `project`. Each step holds its Instance's lock
/// ([`super::super::instance_lock`]), as every order that changes the Instance does: a step never touches a container
/// that an `instance.destroy`, deploy or sleep is changing at that moment (an exec or file call Incus admits while
/// the container still runs can write into its rootfs mount point after the destroy's stop unmounted it).
fn converge_existing_containers(
    items: &[serde_json::Value],
    project: &str,
    setting: &str,
    mut apply: impl FnMut(&str, bool) -> Result<bool, String>,
) -> Result<bool, String> {
    let mut changed = false;
    let mut failures = Vec::new();
    for item in items {
        let Some(name) = item.get("name").and_then(serde_json::Value::as_str) else {
            continue;
        };
        if item.get("type").and_then(serde_json::Value::as_str) != Some("container")
            || name.ends_with("-build")
        {
            continue;
        }
        let running = item.get("status").and_then(serde_json::Value::as_str) == Some("Running");
        let _instance = container_instance(name).map(super::super::instance_lock::hold);
        match apply(name, running) {
            Ok(true) => changed = true,
            Ok(false) => {}
            Err(err) => {
                failures.push(format!("{project}/{name}: {setting}: {err}"));
            }
        }
    }
    if !failures.is_empty() {
        return Err(format!(
            "converge existing containers failed: {}",
            failures.join("; ")
        ));
    }
    Ok(changed)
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

/// Whether `pool` is already this prefix's ZFS Incus pool on `dataset`.
fn is_owned_zfs_pool(pool: &orbit_incus::PoolRead, owner_key: &str, dataset: &str) -> bool {
    pool.driver == "zfs"
        && pool.config.get(owner_key).map(String::as_str) == Some("true")
        && (pool.config.get("source").map(String::as_str) == Some(dataset)
            || pool.config.get("zfs.pool_name").map(String::as_str) == Some(dataset))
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
    let mut order = pool_order(host, existing.as_ref(), nested, filesystem, zfs_exists)?;
    order.socket = socket.map(str::to_owned);
    let changes = orbit_incus::pool_ensure(&order).map_err(|f| match f.code {
        "incus.pool_driver_unsupported" => format!(
            "instance.pool_driver_unsupported: pool {} must use zfs or btrfs",
            host.pool
        ),
        _ => incus(f),
    })?;
    let pool_now = orbit_incus::pool_read(&read_req).map_err(incus)?;
    Ok((changes, pool_now))
}

/// The `incus.pool.ensure` order for the host's pool:
/// - A pool that is there needs nothing made (`pool_ensure` only checks its driver is `zfs` or `btrfs`),
///   except when `zfs_parent_dataset` is configured and `<parent>/<pool>` already exists without
///   belonging to this prefix's Incus pool, which fails closed.
/// - A missing pool on a node with [`Host::zfs_parent_dataset`] creates a ZFS Incus pool on
///   `<parent>/<pool>` tagged with [`Host::pool_owner`], after checking that `<parent>` exists and
///   `<parent>/<pool>` does NOT already exist (failing closed so role removal never deletes a
///   pre-existing dataset).
/// - A missing pool on a nested node without `zfs_parent_dataset` goes in [`Host::nested_source`]
///   with the `btrfs` driver (root only, others may pass through, as Incus's own pool folder),
///   which must lie on btrfs (`8cdd193`).
/// - A missing pool on a real node without `zfs_parent_dataset` refuses with
///   `instance.host_unavailable`.
pub fn pool_order(
    host: &Host,
    existing: Option<&orbit_incus::PoolRead>,
    nested: bool,
    filesystem: impl Fn(&str) -> Option<String>,
    zfs_exists: impl Fn(&str) -> Result<bool, String>,
) -> Result<PoolRequest, String> {
    let request = |driver: &str, source: String| PoolRequest {
        pool: host.pool.clone(),
        driver: driver.into(),
        source,
        config: BTreeMap::from([(host.pool_owner.clone(), "true".into())]),
        timeout_ms: 60_000,
        socket: None,
    };
    let btrfs_order = || request("btrfs", format!("{}/pool", host.nested_source));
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
                Ok(request("zfs", dataset))
            }
            None => Ok(btrfs_order()),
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
        return Ok(request("zfs", dataset));
    }
    if !nested {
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
    let out = std::process::Command::new("zfs")
        .args(["list", "-H", "-o", "name", "--", dataset])
        .stdin(std::process::Stdio::null())
        .output()
        .map_err(|e| {
            format!("instance.host_unavailable: cannot check ZFS dataset {dataset}: {e}")
        })?;
    if out.status.success() {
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
    let out = std::process::Command::new("stat")
        .args(["-f", "-c", "%T", "--", path])
        .output()
        .ok()?;
    out.status
        .success()
        .then(|| String::from_utf8_lossy(&out.stdout).trim().to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::executor::roles::tests::settings;

    #[test]
    fn names_follow_orbit_with_the_prefix() {
        let s = settings("orbit");
        assert_eq!(project(&s, Flavor::Development), "orbit-instances");
        assert_eq!(pool(&s, Flavor::Development), "orbit-instances");
        assert_eq!(project(&s, Flavor::Production), "orbit-releases");
        assert_eq!(bridge(&s), "orbitinst0");
        assert_eq!(image(&s), "orbit-instance");
        let s = settings("orbit-omega");
        assert_eq!(bridge(&s), "orbitomegainst0");
        assert!(bridge(&settings("a-very-long-prefix-name")).len() <= 15);
        assert_eq!(
            nested_pool_source(&s, Flavor::Development),
            "/var/lib/orbit-omega/instance-pool"
        );
        assert_eq!(
            nested_pool_source(&s, Flavor::Production),
            "/var/lib/orbit-omega/release-pool"
        );
    }

    #[test]
    fn containers_find_the_runtime_php_first() {
        let s = settings("orbit-omega");
        assert!(path(&s).starts_with(
            "/opt/orbit-omega-runtime/current/php/8.5/bin:/opt/orbit-omega-runtime/current/bin:"
        ));
        let p = prepare(&s, Flavor::Development);
        assert!(
            p.contains("DefaultEnvironment=PATH=/opt/orbit-omega-runtime/current/php/8.5/bin:")
        );
        assert!(p.contains("install -d -o agent -g www-data -m 2770 /srv/workspace"));
        assert!(p.contains("/etc/sudoers.d/orbit-omega-agent"));
        assert!(p.contains("VP_HOME=/var/lib/orbit-omega/vite-plus-home VP_NO_UPDATE_CHECK=1"));
        assert!(p.contains(
            "install -d -o agent -g www-data -m 2770 /var/lib/orbit-omega/vite-plus-home/js_runtime"
        ));
        assert!(p.contains("install -d -o agent -g www-data -m 2770 /var/lib/orbit-omega/vite-plus-home/js_runtime/node"));
        assert!(p.contains(&format!(
            "ln -s /opt/orbit-omega-runtime/current/vite-plus-home/js_runtime/node/{0} /var/lib/orbit-omega/vite-plus-home/js_runtime/node/{0}",
            pins::NODE_VERSION
        )));
        assert!(p.contains(
            "ln -s /opt/orbit-omega-runtime/current/vite-plus-home/$part /var/lib/orbit-omega/vite-plus-home/$part"
        ));
        // The parts vp reads; `cache`, `package_manager`, and `js_runtime/node` stay writable in the container.
        assert!(p.contains(&format!(
            "for part in bin current {} config.json; do",
            pins::VITE_PLUS_VERSION
        )));
        assert!(!p.contains("/etc/apt/apt.conf.d/90orbit-omega-egress"));
    }

    #[test]
    fn image_prepare_writes_apt_egress_proxy_config_when_proxied() {
        let mut s = settings("orbit");
        s.instance_proxy = Some("http://10.253.0.1:3128".into());
        let p = prepare(&s, Flavor::Development);
        assert!(
            p.contains("Acquire::http::Proxy \"%s\";\\nAcquire::https::Proxy \"%s\";\\n' 'http://10.253.0.1:3128' 'http://10.253.0.1:3128' > /etc/apt/apt.conf.d/90orbit-egress"),
            "{p}"
        );
        assert!(p.contains("chmod 0644 /etc/apt/apt.conf.d/90orbit-egress"));
        assert!(p.contains("HTTP_PROXY=http://10.253.0.1:3128 HTTPS_PROXY=http://10.253.0.1:3128"));
        assert!(
            p.contains("NO_PROXY=localhost,127.0.0.1,::1,10.253.0.1,.orbit,.omega,.test,.prod")
        );
        assert!(
            p.contains("no_proxy=localhost,127.0.0.1,::1,10.253.0.1,.orbit,.omega,.test,.prod")
        );
        assert!(p.contains("NODE_USE_ENV_PROXY=1"));

        // Execute the rendered apt proxy line in a temp dir and verify apt-config parses it.
        let dir = std::env::temp_dir().join(format!("orbit-apt-egress-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(dir.join("d")).unwrap();
        let conf = dir.join("d/90orbit-egress");
        let snippet = p
            .lines()
            .find(|l| l.contains("Acquire::http::Proxy"))
            .expect("apt proxy line")
            .replace("/etc/apt/apt.conf.d/90orbit-egress", conf.to_str().unwrap());
        let status = std::process::Command::new("sh")
            .args(["-c", &snippet])
            .status()
            .unwrap();
        assert!(status.success());
        let content = std::fs::read_to_string(&conf).unwrap();
        assert_eq!(
            content,
            "// Managed by Orbit.\nAcquire::http::Proxy \"http://10.253.0.1:3128\";\nAcquire::https::Proxy \"http://10.253.0.1:3128\";\n"
        );
        std::fs::remove_dir_all(&dir).ok();

        // A non-plain proxy (credentials, path, shell chars) is ignored.
        s.instance_proxy = Some("http://user:secret@10.253.0.1:3128".into());
        let bad = prepare(&s, Flavor::Development);
        assert!(!bad.contains("Acquire::http::Proxy"), "{bad}");
        assert!(!bad.contains("secret"), "{bad}");
    }

    /// The files a transfer rewrites are exactly what the image prepare script writes for the same proxy.
    #[test]
    fn node_bound_files_match_what_the_image_writes() {
        let mut s = settings("orbit-omega");
        let proxy = "http://10.253.0.1:3128";
        s.instance_proxy = Some(proxy.into());
        let dir = std::env::temp_dir().join(format!("orbit-node-bound-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let script = prepare(&s, Flavor::Development);
        let files = node_bound_files(&s, proxy);
        assert_eq!(files.len(), 3);
        for (path, content) in &files {
            let local = dir.join(path.trim_start_matches('/').replace('/', "_"));
            // The prepare lines that write `path` (a printf, and apt's chmod), pointed at a local file.
            let lines: String = script
                .lines()
                .filter(|l| l.starts_with("printf") && l.ends_with(&format!("> {path}")))
                .map(|l| l.replace(&format!("> {path}"), &format!("> {}", local.display())) + "\n")
                .collect();
            assert!(!lines.is_empty(), "the image writes {path}");
            let status = std::process::Command::new("sh")
                .args(["-c", &lines])
                .status()
                .unwrap();
            assert!(status.success());
            assert_eq!(&std::fs::read_to_string(&local).unwrap(), content, "{path}");
        }
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn image_prepare_disables_dns_and_masks_wait_online() {
        let s = settings("orbit-omega");
        let p = prepare(&s, Flavor::Development);
        assert!(
            p.contains("/etc/netplan/90-orbit-omega-no-dns.yaml"),
            "missing netplan no-dns config:\n{p}"
        );
        assert!(p.contains("use-dns: false"), "{p}");
        assert!(p.contains("use-domains: false"), "{p}");
        assert!(
            p.contains("chmod 0600 /etc/netplan/90-orbit-omega-no-dns.yaml"),
            "{p}"
        );
        assert!(
            p.contains("/etc/systemd/resolved.conf.d/90-orbit-omega-no-dns.conf"),
            "missing resolved no-dns drop-in:\n{p}"
        );
        assert!(p.contains("[Resolve]"), "{p}");
        assert!(p.contains("FallbackDNS="), "{p}");
        let mask_at = p
            .find("systemctl mask systemd-networkd-wait-online.service")
            .expect("image prepare must mask systemd-networkd-wait-online.service");
        let clean_at = p.find("apt-get clean").expect("apt-get clean");
        assert!(mask_at < clean_at, "mask must run before apt-get clean");

        // Verify the rendered netplan and resolved snippets produce the exact bytes converge writes.
        let dir = std::env::temp_dir().join(format!("orbit-no-dns-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(dir.join("netplan")).unwrap();
        std::fs::create_dir_all(dir.join("resolved.conf.d")).unwrap();
        let expected = container_no_dns_files("orbit-omega");
        let netplan_out = dir.join("netplan/90-orbit-omega-no-dns.yaml");
        let resolved_out = dir.join("resolved.conf.d/90-orbit-omega-no-dns.conf");
        for (needle, from, to, want) in [
            (
                "90-orbit-omega-no-dns.yaml",
                expected[0].0.as_str(),
                &netplan_out,
                expected[0].2,
            ),
            (
                "90-orbit-omega-no-dns.conf",
                expected[1].0.as_str(),
                &resolved_out,
                expected[1].2,
            ),
        ] {
            let snippet = p
                .lines()
                .find(|l| l.starts_with("printf ") && l.contains(needle))
                .expect(needle)
                .replace(from, to.to_str().unwrap());
            let status = std::process::Command::new("sh")
                .args(["-c", &snippet])
                .status()
                .unwrap();
            assert!(status.success(), "{snippet}");
            assert_eq!(std::fs::read_to_string(to).unwrap(), want);
        }
        std::fs::remove_dir_all(&dir).ok();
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
        let p = build.render_prepare("http://10.253.0.1:3128");
        assert!(p.contains(&format!(
            "printf '%s' '{root}' > /usr/local/share/ca-certificates/orbit-fleet-root.crt\nchmod 0644 /usr/local/share/ca-certificates/orbit-fleet-root.crt\nupdate-ca-certificates >/dev/null\n"
        )), "{p}");
        // The root installs before the image's packages are cleaned, and the key never reaches the image.
        assert!(p.find("update-ca-certificates").unwrap() < p.find("apt-get clean").unwrap());
        assert!(!p.contains("KEY") && !p.contains("INTERMEDIATE"));
        let args = image_args(&build, String::new());
        assert_eq!(args[7], orbit_proto::pki::sha256_hex(root.as_bytes()));
        // A new root changes the plan, so the role converges and builds again.
        let other = ImageBuild::from_settings(&with_root("OTHER"), Flavor::Production);
        let again = ImageBuild::from_settings(&with_root(root), Flavor::Production);
        let digest = |b: ImageBuild| {
            crate::executor::roles::check::plan_digest(&[Step::InstanceImage(Box::new(b))])
        };
        assert_ne!(digest(other.clone()), digest(again.clone()));
        assert_ne!(
            image_args(&other, String::new())[7],
            image_args(&again, String::new())[7]
        );
        // Without a PKI the image installs no root.
        let bare = prepare(&settings("orbit"), Flavor::Development);
        assert!(!bare.contains("fleet-root"));
    }

    /// The image's name (`<stable>-<digest>`) follows the root's SHA-256: the same build with another root publishes
    /// another image.
    #[test]
    fn the_image_name_changes_with_the_fleet_root() {
        let alias = |root: &str| {
            let (ok, _, err, log) = image_build_trusting(0, root);
            assert!(ok, "{err}");
            log.lines()
                .find_map(|l| {
                    l.strip_prefix("incus publish ")?
                        .split(" --alias ")
                        .nth(1)
                        .map(str::to_owned)
                })
                .unwrap_or_else(|| panic!("{log}"))
        };
        let a = alias(&"a".repeat(64));
        assert_eq!(a, alias(&"a".repeat(64)));
        assert_ne!(a, alias(&"b".repeat(64)));
        assert!(a.starts_with("orbit-instance-"), "{a}");
    }

    #[test]
    fn image_build_plan_digest_tracks_prepare_and_build_scripts() {
        let s = settings("orbit");
        let base = ImageBuild::from_settings(&s, Flavor::Development);
        let mut changed_prepare = base.clone();
        changed_prepare.prepare = "changed";
        let mut changed_script = base.clone();
        changed_script.build_script = "changed";
        let digest = |b: ImageBuild| {
            crate::executor::roles::check::plan_digest(&[Step::InstanceImage(Box::new(b))])
        };
        assert_ne!(digest(base.clone()), digest(changed_prepare));
        assert_ne!(digest(base), digest(changed_script));
    }

    /// Runs the image build with a stub `incus` whose build container has no DNS and whose `apt-get update` fails
    /// `apt_failures` times before it reaches the archive (through the proxy), and a stub `sleep`. Answers the exit
    /// status, stdout, stderr and the `incus` calls.
    fn image_build(apt_failures: u32) -> (bool, String, String, String) {
        image_build_trusting(apt_failures, "")
    }

    /// [`image_build`] for an image that trusts the Fleet Root CA whose SHA-256 is `fleet_root`.
    fn image_build_trusting(apt_failures: u32, fleet_root: &str) -> (bool, String, String, String) {
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir().join(format!("orbit-image-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let stub = |name: &str, script: &str| {
            let path = dir.join(name);
            std::fs::write(&path, format!("#!/bin/sh\nd={}\n{script}", dir.display())).unwrap();
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        };
        stub(
            "incus",
            &format!(
                r#"echo "incus $*" >> "$d/log"
case "$*" in
"image info orbit-instance-"*) [ -e "$d/published" ] && echo 'Fingerprint: f00d' ;;
"image info orbit-instance "*) ;;
"publish "*) touch "$d/published" ;;
"file push "*) echo "pushed $(wc -c) bytes" >> "$d/log" ;;
"exec "*getent*) exit 2 ;;
"exec "*"apt-get update"*)
  n=$(cat "$d/tries" 2>/dev/null || echo 0); echo $((n + 1)) > "$d/tries"
  [ "$n" -ge {apt_failures} ] || {{ echo 'Temporary failure resolving archive.ubuntu.com'; exit 100; }} ;;
esac
exit 0
"#
            ),
        );
        stub("sleep", "exit 0\n");
        let path = format!("{}:{}", dir.display(), std::env::var("PATH").unwrap());
        let out = std::process::Command::new("sh")
            .args([
                "-c",
                IMAGE,
                "sh",
                "orbit-instances",
                "orbit-instance",
                STOCK_IMAGE,
                "true",
                "",
                "",
                "",
                fleet_root,
            ])
            .env("PATH", path)
            .output()
            .unwrap();
        let log = std::fs::read_to_string(dir.join("log")).unwrap_or_default();
        std::fs::remove_dir_all(&dir).ok();
        (
            out.status.success(),
            String::from_utf8_lossy(&out.stdout).into_owned(),
            String::from_utf8_lossy(&out.stderr).into_owned(),
            log,
        )
    }

    #[test]
    fn the_image_build_needs_no_dns_and_retries_the_package_index_through_the_proxy() {
        let (ok, out, err, log) = image_build(3);
        assert!(ok, "{err}");
        assert_eq!(out, "changed\n");
        assert!(!log.contains("getent"), "{log}");
        let index = log.lines().filter(|l| l.contains("apt-get update")).count();
        assert_eq!(index, 4, "{log}");
        assert!(log.contains("--env DEBIAN_FRONTEND=noninteractive -- apt-get update -q"));
        let publish = log.find("incus publish").unwrap();
        assert!(log.find("sh -c true").unwrap() < publish);
        assert!(
            log.contains("incus image alias create --project orbit-instances orbit-instance f00d")
        );
    }

    /// The booted build container holds its machine-id mounted read-only until systemd commits it, so the build
    /// empties the file on the stopped container's disk before it publishes, and the prepare script never writes it.
    #[test]
    fn the_image_build_empties_the_machine_id_of_the_stopped_container() {
        let (ok, _, err, log) = image_build(0);
        assert!(ok, "{err}");
        let push = "incus file push --project orbit-instances --uid 0 --gid 0 --mode 0444 - \
                    orbit-instance-";
        let at = log.find(push).unwrap_or_else(|| panic!("{log}"));
        let line = log[at..].lines().next().unwrap();
        assert!(line.ends_with("-build/etc/machine-id"), "{line}");
        assert!(log[at..].lines().nth(1) == Some("pushed 0 bytes"), "{log}");
        assert!(log.find("incus stop").unwrap() < at, "{log}");
        assert!(at < log.find("incus publish").unwrap(), "{log}");
        let prepare = prepare(&settings("orbit"), Flavor::Development);
        let writes = prepare
            .lines()
            .filter(|l| !l.starts_with('#') && l.contains(" /etc/machine-id"));
        assert_eq!(writes.count(), 0, "{prepare}");
    }

    #[test]
    fn an_image_build_without_a_package_index_fails_and_removes_its_container() {
        let (ok, _, err, log) = image_build(u32::MAX);
        assert!(!ok);
        assert!(
            err.contains("cannot read the package index through its proxy"),
            "{err}"
        );
        assert!(err.contains("Temporary failure resolving"), "{err}");
        assert_eq!(
            log.lines().filter(|l| l.contains("apt-get update")).count(),
            30
        );
        assert!(!log.contains("incus publish"));
        assert!(
            log.lines()
                .last()
                .unwrap()
                .starts_with("incus delete --force")
        );
    }

    /// A fake Incus holding the development host's project and pool, and the removal that acts on them.
    fn host_fixture(folder: &std::path::Path) -> (orbit_incus::fake::Fake, Removal) {
        let s = settings("omega");
        let f = Flavor::Development;
        let removal = Removal {
            project: project(&s, f),
            bridge: bridge(&s),
            pool: pool(&s, f),
            owner: pool_owner(&s),
            folder: folder.display().to_string(),
            guard_acl: access::guard_acl(&s),
        };
        (orbit_incus::fake::Fake::new(), removal)
    }

    fn pool_doc(owner: &str, owned: bool, used_by: &[&str]) -> Value {
        let config = if owned {
            json!({owner: "true"})
        } else {
            json!({})
        };
        json!({"name": "omega-instances", "config": config, "used_by": used_by})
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
        assert_eq!(host_remove_with(&local, &r, |_| Ok(false)), Ok(false));
        assert!(deleted(&incus).is_empty());
        assert!(folder.join("pool").exists());
        // The role's own pool goes, and its folder with it.
        incus.insert(&pool_path, pool_doc(&r.owner, true, &[]));
        assert_eq!(host_remove_with(&local, &r, |_| Ok(false)), Ok(true));
        assert_eq!(deleted(&incus), std::slice::from_ref(&pool_path));
        assert!(!folder.exists());
        // A second run has nothing left to do.
        assert_eq!(host_remove_with(&local, &r, |_| Ok(false)), Ok(false));
        // A run that stopped after the pool went leaves `<folder>/pool`; the next run takes it.
        std::fs::create_dir_all(folder.join("pool")).unwrap();
        assert_eq!(host_remove_with(&local, &r, |_| Ok(false)), Ok(true));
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
        assert_eq!(host_remove_with(&local, &r, |_| Ok(false)), Ok(true));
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
        assert_eq!(host_remove_with(&local, &r, |_| Ok(false)), Ok(false));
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
            "/1.0/images/f00d?project=omega-instances",
            "/1.0/profiles/default?project=omega-instances",
        ];
        // No container, and only the project's own images and profile on the role's pool.
        assert_eq!(check(&[], Some(&own), true), Ok(()));
        // An Instance container refuses.
        let err = check(
            &["/1.0/instances/dev-1?project=omega-instances"],
            Some(&own),
            true,
        )
        .unwrap_err();
        assert!(
            err.starts_with("instance.host_busy: Incus project omega-instances"),
            "{err}"
        );
        // Anything outside the project on the role's own pool refuses.
        let other = [own[0], "/1.0/instances/web?project=default"];
        let err = check(&[], Some(&other), true).unwrap_err();
        assert!(
            err.starts_with("instance.host_busy: Incus pool omega-instances"),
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
        let names: Vec<&str> = steps
            .iter()
            .filter_map(|st| match st {
                Step::Script { name, .. } => Some(*name),
                _ => None,
            })
            .collect();
        assert!(names.is_empty(), "unexpected scripts: {names:?}");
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
        let rendered = img.render_prepare("http://10.253.2.1:3128");
        assert!(rendered.contains("http://10.253.2.1:3128"));
        assert!(rendered.contains("/etc/apt/apt.conf.d/90orbit-egress"));
        let Some(Step::InstanceHost(host)) = steps.get(steps.len() - 2) else {
            panic!("{steps:?}")
        };
        assert_eq!(host.project, "orbit-releases");
        // Release containers mount no runtime: the image carries the version it was built with.
        assert_eq!(host.runtime, None);
        assert_eq!(
            img.bake,
            Some(Bake {
                root: "/opt/orbit-runtime".into(),
                version: runtime::version(),
                vite_plus_home: runtime::vite_plus_home(&s),
            })
        );
    }

    /// A production image build copies the runtime version in and names it in the image digest; a development image
    /// build carries none.
    #[test]
    fn only_the_release_image_bakes_the_runtime() {
        let s = settings("orbit");
        let dev = ImageBuild::from_settings(&s, Flavor::Development);
        assert_eq!(dev.bake, None);
        let args = image_args(&dev, "prepare".into());
        assert_eq!(&args[4..], ["", "", "", ""]);
        let prod = ImageBuild::from_settings(&s, Flavor::Production);
        let args = image_args(&prod, "prepare".into());
        assert_eq!(
            &args[4..],
            [
                "/opt/orbit-runtime".to_owned(),
                runtime::version(),
                runtime::vite_plus_home(&s),
                String::new(),
            ]
        );
        assert!(IMAGE.contains(r#""$stock" "$prepare" "$version" "$fleet_root""#));
        assert!(IMAGE.contains(r#"ln -sfn "$version" "$runtime/current""#));
    }

    #[test]
    fn custom_project_and_pool_override_dev_names_without_touching_prod() {
        let mut s = settings("orbit-omega");
        s.instance_project = Some("omega-instances".into());
        assert_eq!(project(&s, Flavor::Development), "omega-instances");
        assert_eq!(pool(&s, Flavor::Development), "omega-instances");
        assert_eq!(project(&s, Flavor::Production), "orbit-omega-releases");
        assert_eq!(pool(&s, Flavor::Production), "orbit-omega-releases");

        s.instance_pool = Some("omega-fast".into());
        assert_eq!(project(&s, Flavor::Development), "omega-instances");
        assert_eq!(pool(&s, Flavor::Development), "omega-fast");
    }

    #[test]
    fn the_project_admits_only_the_bridge_and_isolated_containers() {
        let s = settings("orbit-omega");
        let Some(Step::InstanceHost(host)) = install(&s, Flavor::Development)
            .into_iter()
            .find(|st| matches!(st, Step::InstanceHost(_)))
        else {
            panic!("no host step")
        };
        let config = project_config(&host);
        assert_eq!(config["restricted.networks.access"], "orbitomegainst0");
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
    }

    #[test]
    fn the_profile_mounts_the_runtime_folder_unshifted_for_development_and_sets_the_proxy() {
        let s = settings("orbit");
        let host = Host {
            project: "orbit-instances".into(),
            bridge: "orbitinst0".into(),
            pool: "orbit-instances".into(),
            pool_owner: "user.orbit.instance-host".into(),
            nested_source: "/var/lib/orbit/instance-pool".into(),
            zfs_parent_dataset: None,
            zfs_arc_max: None,
            zfs_arc_conf: zfs_arc_conf(&s),
            runtime: Some("/opt/orbit-runtime".into()),
            path: path(&s),
            vp_home: vp_home(&s),
            egress: egress::Config::from_settings(&s),
            guard_acl: "orbit-instances".into(),
            allowed_bridge_ports: [1025, 3128].into(),
            isolated: true,
            address_problems: s.address_problems(),
        };
        let real = profile(&host, Some("http://10.253.0.1:3128"));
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
            "localhost,127.0.0.1,::1,10.253.0.1,.orbit,.omega,.test,.prod"
        );
        assert_eq!(
            real.config["environment.no_proxy"],
            "localhost,127.0.0.1,::1,10.253.0.1,.orbit,.omega,.test,.prod"
        );
        assert_eq!(
            real.config["environment.VP_HOME"],
            "/var/lib/orbit/vite-plus-home"
        );
        assert_eq!(real.config["environment.VP_NO_UPDATE_CHECK"], "1");
        assert_eq!(real.config["environment.NODE_USE_ENV_PROXY"], "1");
        let releases = Host {
            runtime: None,
            ..host.clone()
        };
        let release = profile(&releases, Some("http://10.253.0.1:3128"));
        assert!(!release.devices.contains_key("runtime"));
        assert_eq!(release.host_sources, ["/var/lib/orbit-schedule-reports"]);
        assert_eq!(
            release.devices["schedule-reports"],
            real.devices["schedule-reports"]
        );
        let plain = profile(&host, None);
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
            "omega-build",
            "prepare-7",
            "image-build",
        ] {
            assert_eq!(container_instance(other), None, "{other}");
        }
    }

    /// A converge step never touches a container while an order holds its Instance, as `instance.destroy` does from
    /// its teardown to the container's deletion. The step runs once the order lets go.
    #[test]
    fn a_converge_step_waits_for_the_order_that_holds_the_instance() {
        use std::sync::mpsc;
        let items = vec![
            json!({"name": "instance-901377", "type": "container", "status": "Running"}),
            json!({"name": "instance-901378", "type": "container", "status": "Running"}),
        ];
        let destroy = crate::executor::instance_lock::hold(901_377);
        let (touched, seen) = mpsc::channel();
        let step = std::thread::spawn(move || {
            converge_existing_containers(&items, "orbit-instances", "test", |name, _| {
                touched.send(name.to_owned()).unwrap();
                Ok(false)
            })
        });
        assert_eq!(
            seen.recv_timeout(Duration::from_millis(300)),
            Err(mpsc::RecvTimeoutError::Timeout),
            "the step touched a container its destroy holds"
        );
        drop(destroy);
        assert_eq!(
            seen.recv_timeout(Duration::from_secs(10)).unwrap(),
            "instance-901377"
        );
        assert_eq!(
            seen.recv_timeout(Duration::from_secs(10)).unwrap(),
            "instance-901378"
        );
        assert_eq!(step.join().unwrap(), Ok(false));
    }

    fn nested_host(dir: &std::path::Path) -> Host {
        let s = settings("orbit-omega");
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
        assert_eq!(host.pool, "orbit-omega-instances");
        let btrfs = |_: &str| Some("btrfs".to_owned());
        let no_zfs = |_: &str| Ok(false);
        let order = pool_order(&host, None, true, btrfs, no_zfs).expect("the pool order");
        let folder = std::fs::metadata(&host.nested_source).expect("the pool folder");
        assert!(folder.is_dir());
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(folder.permissions().mode() & 0o777, 0o711);
        assert_eq!(order.pool, "orbit-omega-instances");
        assert_eq!(order.driver, "btrfs");
        assert_eq!(order.source, format!("{}/pool", host.nested_source));
        assert_eq!(order.config["user.orbit-omega.instance-host"], "true");
        // A second run finds the folder and makes the same order; with the pool there, `pool_ensure` answers 0.
        assert_eq!(
            pool_order(&host, None, true, btrfs, no_zfs),
            Ok(order.clone())
        );
        let fake = orbit_incus::fake::Fake::new();
        fake.insert(
            "/1.0/storage-pools/orbit-omega-instances",
            json!({"name": "orbit-omega-instances", "driver": "btrfs", "config": {}}),
        );
        let existing = orbit_incus::pool_read(&PoolQuery {
            socket: Some(fake.socket()),
            pool: "orbit-omega-instances".into(),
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
    fn a_real_node_with_zfs_parent_dataset_creates_a_tagged_zfs_pool() {
        let dir = std::env::temp_dir().join(format!("orbit-zfs-pool-{}", uuid::Uuid::new_v4()));
        let mut s = settings("orbit-omega");
        s.instance_project = Some("omega-instances".into());
        s.zfs_parent_dataset = Some("fast".into());
        let Some(Step::InstanceHost(host)) = install(&s, Flavor::Development)
            .into_iter()
            .find(|st| matches!(st, Step::InstanceHost(_)))
        else {
            panic!("no host step")
        };
        let order = pool_order(&host, None, false, |_| None, |ds| Ok(ds == "fast"))
            .expect("the zfs pool order");
        assert_eq!(order.pool, "omega-instances");
        assert_eq!(order.driver, "zfs");
        assert_eq!(order.source, "fast/omega-instances");
        assert_eq!(order.config["user.orbit-omega.instance-host"], "true");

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
            |ds| Ok(ds == "fast" || ds == "fast/omega-instances"),
        )
        .unwrap_err();
        assert!(err.starts_with("instance.host_unavailable:"), "{err}");
        assert!(err.contains("fast/omega-instances"), "{err}");
        assert!(!dir.exists());
    }

    #[test]
    fn converge_pool_refuses_preexisting_zfs_dataset_and_keeps_owned_pool_converging() {
        let mut s = settings("orbit-omega");
        s.instance_project = Some("omega-instances".into());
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
            |ds| Ok(ds == "fast" || ds == "fast/omega-instances"),
        )
        .unwrap_err();
        assert!(err.starts_with("instance.host_unavailable:"), "{err}");
        assert!(err.contains("fast/omega-instances"), "{err}");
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
                .get("user.orbit-omega.instance-host")
                .map(String::as_str),
            Some("true")
        );

        // 3. Re-converge on existing owned pool (like real Beast's fast/omega-instances): succeeds with 0 changes.
        let calls_before = fake.calls().len();
        let (changes, again) = converge_pool(
            &host,
            Some(&fake.socket()),
            false,
            |_| None,
            |ds| Ok(ds == "fast" || ds == "fast/omega-instances"),
        )
        .expect("owned ZFS pool converges");
        assert_eq!(changes, 0);
        assert_eq!(again.driver, "zfs");
        assert!(
            fake.calls()[calls_before..]
                .iter()
                .all(|c| c.method == "GET")
        );

        // 4. Existing Incus pool on fast/omega-instances owned by another prefix or unowned: fails closed.
        let foreign = orbit_incus::fake::Fake::new();
        foreign.insert(
            "/1.0/storage-pools/omega-instances",
            json!({
                "name": "omega-instances",
                "driver": "zfs",
                "config": {
                    "source": "fast/omega-instances",
                    "user.orbit.instance-host": "true"
                }
            }),
        );
        let err = converge_pool(
            &host,
            Some(&foreign.socket()),
            false,
            |_| None,
            |ds| Ok(ds == "fast" || ds == "fast/omega-instances"),
        )
        .unwrap_err();
        assert!(err.starts_with("instance.host_unavailable:"), "{err}");
        assert!(foreign.calls().iter().all(|c| c.method == "GET"));
    }

    #[test]
    fn bridge_order_disables_dnsmasq_dns_on_fresh_and_existing_bridges() {
        let fake = orbit_incus::fake::Fake::new();
        let mut order = bridge_order("orbitomegainst0", "10.253.2.1/24");
        order.socket = Some(fake.socket());
        assert_eq!(order.config["raw.dnsmasq"], "port=0");

        // Fresh bridge gets raw.dnsmasq=port=0.
        assert_eq!(orbit_incus::network_ensure(&order), Ok(1));
        let doc = fake
            .doc("/1.0/networks/orbitomegainst0?project=default")
            .expect("bridge");
        assert_eq!(doc["config"]["raw.dnsmasq"], "port=0");
        assert_eq!(orbit_incus::network_ensure(&order), Ok(0));

        // Existing bridge from an earlier install without raw.dnsmasq is patched on converge.
        let existing = orbit_incus::fake::Fake::new();
        existing.insert(
            "/1.0/networks/orbitomegainst0?project=default",
            json!({
                "name": "orbitomegainst0",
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
        let mut order = bridge_order("orbitomegainst0", "10.253.2.1/24");
        order.socket = Some(existing.socket());
        assert_eq!(orbit_incus::network_ensure(&order), Ok(1));
        assert!(existing.calls().iter().any(|c| c.method == "PATCH"));
        let doc = existing
            .doc("/1.0/networks/orbitomegainst0?project=default")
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
        let items = [container("instance-3", "Running", None)];
        let mut pins = Vec::new();
        let out = pin_running_addresses(
            &items,
            "orbit",
            &recorded(&[("instance-3", "10.253.0.30")]),
            |_| Ok(Some("10.253.0.30".into())),
            |name, ip| {
                pins.push((name.to_owned(), ip.to_owned()));
                Ok(None)
            },
        );
        assert!(out.pinned);
        assert!(out.problems.is_empty(), "{out:?}");
        assert_eq!(pins, [("instance-3".to_owned(), "10.253.0.30".to_owned())]);
    }

    #[test]
    fn converge_leaves_pinned_stopped_and_unrecorded_containers_alone() {
        let items = [
            container("instance-3", "Running", Some("10.253.0.30")),
            container("instance-4", "Stopped", None),
            container("instance-5", "Frozen", None),
            container("instance-6", "Running", None),
        ];
        let out = pin_running_addresses(
            &items,
            "orbit",
            &recorded(&[
                ("instance-3", "10.253.0.30"),
                ("instance-4", "10.253.0.40"),
                ("instance-5", "10.253.0.50"),
            ]),
            |name| panic!("read {name}"),
            |name, _| panic!("pin {name}"),
        );
        assert_eq!(out, Pins::default());
    }

    #[test]
    fn converge_reports_a_container_off_its_recorded_address_and_pins_nothing() {
        let items = [
            container("instance-3", "Running", None),
            container("instance-4", "Running", None),
        ];
        let mut pins = Vec::new();
        let out = pin_running_addresses(
            &items,
            "orbit",
            &recorded(&[("instance-3", "10.253.0.30"), ("instance-4", "10.253.0.40")]),
            |name| {
                Ok(Some(if name == "instance-3" {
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
        assert_eq!(pins, [("instance-4".to_owned(), "10.253.0.40".to_owned())]);
        assert_eq!(out.problems.len(), 1, "{out:?}");
        let problem = &out.problems["instance-3"];
        assert!(problem.contains("orbit/instance-3"), "{problem}");
        assert!(problem.contains("instance.address_changed"), "{problem}");
        assert!(problem.contains("10.253.0.99") && problem.contains("10.253.0.30"));
    }

    /// A container that is booting or going to sleep holds no address yet: it is skipped, not a problem, and the
    /// containers after it are still pinned.
    #[test]
    fn converge_skips_a_container_that_holds_no_address_yet() {
        let items = [
            container("instance-3", "Running", None),
            container("instance-4", "Running", None),
        ];
        let mut pins = Vec::new();
        let out = pin_running_addresses(
            &items,
            "orbit",
            &recorded(&[("instance-3", "10.253.0.30"), ("instance-4", "10.253.0.40")]),
            |name| Ok((name == "instance-4").then(|| "10.253.0.40".into())),
            |name, ip| {
                pins.push((name.to_owned(), ip.to_owned()));
                Ok(None)
            },
        );
        assert!(out.problems.is_empty(), "{out:?}");
        assert_eq!(out.skipped, BTreeSet::from(["instance-3".to_owned()]));
        assert_eq!(pins, [("instance-4".to_owned(), "10.253.0.40".to_owned())]);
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
            address_problems(dir, "orbit")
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
            address_problems(dir, "orbit"),
            BTreeMap::from([(
                "instance-3".to_owned(),
                "orbit/instance-3: instance.address_changed".to_owned()
            )])
        );

        record_address_problems(dir, "orbit", &Pins::default()).unwrap();
        assert!(address_problems(dir, "orbit").is_empty());
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn converge_existing_instances_converges_no_dns_skips_builds_and_reports_failures() {
        let items = vec![
            json!({"name": "instance-1", "type": "container", "status": "Running"}),
            json!({"name": "instance-2", "type": "container", "status": "Stopped"}),
            json!({"name": "orbit-image-build", "type": "container", "status": "Running"}),
            json!({"name": "vm-1", "type": "virtual-machine", "status": "Running"}),
        ];
        let mut seen = Vec::new();
        let changed =
            converge_existing_instances_no_dns(&items, "omega-instances", |name, running| {
                seen.push((name.to_owned(), running));
                Ok(name == "instance-2")
            })
            .unwrap();
        assert!(changed);
        assert_eq!(
            seen,
            vec![("instance-1".into(), true), ("instance-2".into(), false)]
        );

        let err = converge_existing_instances_no_dns(&items, "omega-instances", |name, _| {
            if name == "instance-1" {
                Err("incus.exec_failed".into())
            } else {
                Ok(true)
            }
        })
        .unwrap_err();
        assert!(err.contains("omega-instances/instance-1"), "{err}");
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
}
