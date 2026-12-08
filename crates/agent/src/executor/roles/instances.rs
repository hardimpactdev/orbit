//! The Instance container host: Incus, its pool (ZFS dataset on a real node, btrfs on a nested
//! node), ZFS ARC cap, bridge, egress proxy (Squid + nftables), guard NIC ACL, project, default
//! profile, and the Instance image, as Orbit's app-dev convergence prepares a Node
//! (`instance-host.yml`, `instance-pool-create.yml`, `instance-egress.yml`,
//! `task-container-host-system.yml`, `task-container-host-prepare.yml`, `instance-image.yml`).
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

use serde_json::{Value, json};

use super::{Settings, Step, access, egress, fetch, pins, render, runner, runtime};
use crate::executor::instance::conn;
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
/// Links `bin`, `current`, the `vp` version folder, `js_runtime` and `config.json` to the read-only
/// runtime folder's `current/vite-plus-home`, keeping `cache` and `package_manager` writable by
/// `agent` and `www-data`.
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
    if let Some(proxy) = container_proxy(proxy) {
        let no_proxy = match egress::proxy_host(proxy) {
            Some(host) => egress::base_no_proxy(host),
            None => "localhost,127.0.0.1,::1".to_owned(),
        };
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

/// Renders the image prepare script for explicit container egress `proxy` (`http://<gateway>:3128`).
fn render_prepare_script(
    prefix: &str,
    runtime: &str,
    php_bin: &str,
    path: &str,
    vp_home: &str,
    apt_egress_conf: &str,
    proxy: Option<&str>,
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
            ("apt_proxy", &apt_proxy),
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
        )
    }
}

/// The image build script's arguments: `project stable stock prepare`, then the baked runtime's
/// `root version vite-plus-home` or three empty strings.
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
        role_marks: s.role_marks(),
        postgres_port: s.postgres_port,
        conn_deferrals: s.conn_deferrals(),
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
            .query_optional(path, deadline)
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
/// them, and with the bridge every ufw rule commented `<bridge>-*`. An operator's pool, its folder and Incus stay. Incus
/// itself refuses to delete a project or pool still in use. Answers whether anything changed.
///
/// # Errors
///
/// An Incus call or a folder removal that fails.
pub fn host_remove(local: &orbit_incus::Local, r: &Removal, ufw: &str) -> Result<bool, String> {
    let deadline = Instant::now() + Duration::from_secs(REMOVAL_SECS);
    let read = |path: &str| {
        local
            .query_optional(path, deadline)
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
            .query_tagged(&profile, deadline)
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
    if read(&network)?.is_none() && revoke_prefix(&r.bridge, "", ufw)? {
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
    /// The node's Squid egress proxy and nftables table configuration.
    pub egress: egress::Config,
    /// The guard ACL every container NIC carries ([`access`]).
    pub guard_acl: String,
    /// The bridge gateway TCP ports the guard ACL admits (egress proxy + Mailpit on app-dev).
    pub allowed_bridge_ports: BTreeSet<u16>,
    /// Admit only containers with an isolated ID map (development). Release containers share the default unprivileged
    /// map instead, as Orbit's do: every release of an Instance mounts its one shared volume, which Incus maps to a
    /// single ID map.
    pub isolated: bool,
    /// Where the agent records installed roles (`/var/lib/<prefix>/agent/roles`), so converging the bridge also admits
    /// bridge-reachable roles (`websocket`, `database`) that were added before the container host.
    pub role_marks: String,
    /// The node's PostgreSQL port, for admitting `database` when it was added before the container host.
    pub postgres_port: u16,
    /// Where the agent records deferred Conn Server restarts ([`crate::executor::roles::Settings::conn_deferrals`]):
    /// the drift check reports each, and converge retries it.
    pub conn_deferrals: String,
    /// Where the agent records development containers it could not pin ([`crate::executor::roles::Settings::address_problems`]):
    /// the drift check names each, and converge retries it.
    pub address_problems: String,
}

/// A role's ufw rule on the node's Instance bridge, commented `<bridge>-<tag>`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BridgeFirewall {
    pub bridge: String,
    pub tag: &'static str,
    pub state: BridgeFirewallState,
}

/// Desired state of a role's bridge ufw rule.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BridgeFirewallState {
    /// Admit TCP traffic from the bridge to the bridge's own address on `port`, when the bridge exists.
    Present { port: u16 },
    /// Remove any rule commented `<bridge>-<tag>`.
    Absent,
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
/// files are root's and world-readable, so the container reads them as `nobody`. Every session gets
/// the runtime folder's `PATH`, Vite+ home, and `proxy` (`http://<gateway>:3128`) as its egress
/// proxy.
pub fn profile(host: &Host, proxy: Option<&str>) -> serde_json::Value {
    let mut config = BTreeMap::from([("environment.PATH".to_owned(), host.path.clone())]);
    for (key, value) in environment(&host.vp_home, proxy) {
        config.insert(format!("environment.{key}"), value);
    }
    let mut devices = json!({
        "root": {"type": "disk", "path": "/", "pool": host.pool},
        "eth0": access::nic(&host.bridge, &host.guard_acl),
    });
    let mut host_sources = Vec::new();
    if let Some(runtime) = &host.runtime {
        devices["runtime"] = json!({"type": "disk", "source": runtime, "path": runtime, "readonly": "true",
            "shift": "false"});
        host_sources.push(runtime.clone());
    }
    json!({
        "project": host.project, "name": "default", "state": "present", "timeout_ms": 60_000,
        "config": config,
        "devices": devices,
        "host_sources": host_sources,
    })
}

/// The first `/24` of `10.253.0.0/16` that no address or route of the node touches, as `10.253.<n>`.
pub fn free_subnet(used: &str) -> Option<String> {
    (0..=254)
        .map(|n| format!("10.253.{n}"))
        .find(|subnet| !used.contains(&format!("{subnet}.")))
}

/// Computes the network CIDR of an IPv4 interface address (for example `10.253.2.1/24` ->
/// `10.253.2.0/24`), for Squid's `acl bridge src`.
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
/// `full` re-applies the egress ruleset even when the live table holds the file's digest.
/// `dev_addresses` are the Gateway's recorded development container addresses by container name;
/// with them, each running container whose NIC reserves no address is pinned
/// ([`pin_running_addresses`]). Answers whether anything changed and each container left unpinned, as a problem that
/// names it.
pub fn converge(
    host: &Host,
    full: bool,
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
    if admit_bridge(&host.bridge, gateway, "ufw")? {
        changes += 1;
    }
    let installed = crate::executor::role::installed_roles(&host.role_marks);
    let extra = bridge_role_rules(&host.bridge, gateway, &installed, host.postgres_port);
    if !extra.is_empty() && admit(&host.bridge, extra, "ufw")? {
        changes += 1;
    }
    if egress::converge(&host.egress, &host.bridge, gateway, &cidr, full)? {
        changes += 1;
    }
    let gateway_ip = gateway
        .parse()
        .map_err(|_| format!("the bridge address {address} is not IPv4"))?;
    // The profile's NICs name the guard ACL, so it exists first.
    changes += access::guard_ensure(&host.guard_acl, &host.allowed_bridge_ports, gateway_ip)?;

    changes += orbit_incus::project_ensure(&json!({
        "name": host.project, "state": "present", "timeout_ms": 60_000, "config": project_config(host),
    }))
    .map_err(incus)?;
    let proxy = egress::origin(gateway);
    changes += orbit_incus::profile_ensure(&profile(host, Some(&proxy))).map_err(incus)?;
    let (existing, problems) = converge_existing_instances(host, gateway, dev_addresses)?;
    if existing {
        changes += 1;
    }
    Ok((changes > 0, problems))
}

/// Converges existing containers in `host.project`:
/// 1. Ensures the no-DNS netplan/resolved files and `systemd-networkd-wait-online.service` mask
///    are in place (reloading systemd and restarting `systemd-resolved` if active on running
///    containers when changed).
/// 2. Re-composes `NO_PROXY` / `no_proxy` from each container's attached ACL endpoints and
///    Orbit-managed `/etc/hosts` names, updates its container `environment.NO_PROXY` / `no_proxy`
///    and `99-` guest drop-ins, and for running containers updates systemd's manager environment
///    and restarts active `<prefix>-*.service` units when changed.
///
/// Any read error on an ACL or `/etc/hosts` (anything other than an explicit "missing" answer:
/// HTTP 404 for an ACL, `state == "absent"` for `/etc/hosts`) leaves that container's `NO_PROXY`
/// untouched and fails the converge after attempting the remaining containers, so a transient read
/// failure never overwrites a container with a reduced `NO_PROXY` list.
///
/// With `dev_addresses`, then pins each running development container's address on its NIC
/// ([`pin_running_addresses`]). A container it leaves unpinned does not fail the converge: it is answered as a problem,
/// next to whether anything changed, and recorded as drift ([`record_address_problems`]).
fn converge_existing_instances(
    host: &Host,
    gateway: &str,
    dev_addresses: Option<&BTreeMap<String, String>>,
) -> Result<(bool, Vec<String>), String> {
    let incus_err = |f: orbit_incus::Failure| format!("{}: {}", f.code, f.detail);
    let local = orbit_incus::Local::default();
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
    let list_path = format!("/1.0/instances?project={}&recursion=1", host.project);
    let list = local.query(&list_path, deadline).map_err(incus_err)?;
    let Some(items) = list.as_array() else {
        return Ok((false, Vec::new()));
    };
    let proxy = converge_existing_instances_with(
        items,
        host,
        gateway,
        |name, running| {
            converge_container_no_dns(&host.egress.prefix, &host.project, name, running)
        },
        |acl| {
            let acl_path = format!("/1.0/network-acls/{acl}?project=default");
            local
                .query_optional(
                    &acl_path,
                    std::time::Instant::now() + std::time::Duration::from_secs(10),
                )
                .map_err(incus_err)
        },
        |name| {
            crate::executor::instance::incus::pull_file(&host.project, name, "/etc/hosts")
                .map(|found| found.map(|(bytes, _)| bytes))
        },
        |name, no_proxy, running| {
            egress::converge_container_proxy(
                &host.egress.prefix,
                &host.project,
                name,
                no_proxy,
                running,
            )
        },
        |name| {
            egress::refresh_container_units(
                &host.egress.prefix,
                &host.conn_deferrals,
                &host.project,
                name,
            )
            .map(drop)
        },
        |name| conn::refresh_proxy(&host.conn_deferrals, &host.project, name).map(drop),
        |running| conn::forget_deferrals_except(&host.conn_deferrals, &host.project, running),
    );
    let Some(recorded) = dev_addresses else {
        return proxy.map(|changed| (changed, Vec::new()));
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
    let changed = proxy?;
    Ok((
        changed || pins.pinned,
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
    let mask_changed = incus::ensure_wait_online_masked(project, name, running)?;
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

#[expect(
    clippy::too_many_arguments,
    reason = "test seam injecting Incus and guest I/O"
)]
fn converge_existing_instances_with<FNoDns, FAcl, FHosts, FApply, FRefresh, FConn, FForget>(
    items: &[serde_json::Value],
    host: &Host,
    gateway: &str,
    mut apply_no_dns: FNoDns,
    mut read_acl: FAcl,
    mut read_hosts: FHosts,
    mut apply_proxy: FApply,
    mut refresh_units: FRefresh,
    mut refresh_conn: FConn,
    forget_deferrals: FForget,
) -> Result<bool, String>
where
    FNoDns: FnMut(&str, bool) -> Result<bool, String>,
    FAcl: FnMut(&str) -> Result<Option<serde_json::Value>, String>,
    FHosts: FnMut(&str) -> Result<Option<Vec<u8>>, String>,
    FApply: FnMut(&str, &str, bool) -> Result<bool, String>,
    FRefresh: FnMut(&str) -> Result<(), String>,
    FConn: FnMut(&str) -> Result<(), String>,
    FForget: FnOnce(&BTreeSet<&str>) -> Result<(), String>,
{
    let mut changed = false;
    let mut failures = Vec::new();
    let mut running_names = BTreeSet::new();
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
        if running {
            running_names.insert(name);
        }
        match apply_no_dns(name, running) {
            Ok(true) => changed = true,
            Ok(false) => {}
            Err(err) => {
                failures.push(format!(
                    "{}/{name}: no-dns/wait-online: {err}",
                    host.project
                ));
            }
        }
        let mut hosts = Vec::new();
        let mut names = Vec::new();
        let mut container_failed = false;
        for acl in instance_attachment_acls(item, &host.guard_acl) {
            match read_acl(&acl) {
                Ok(Some(doc)) => hosts.extend(acl_egress_hosts(&doc)),
                Ok(None) => {}
                Err(err) => {
                    failures.push(format!("{}/{name}: read ACL {acl}: {err}", host.project));
                    container_failed = true;
                    break;
                }
            }
        }
        if container_failed {
            continue;
        }
        match read_hosts(name) {
            Ok(Some(bytes)) => match String::from_utf8(bytes) {
                Ok(text) => {
                    for (addr, host_name) in
                        egress::managed_hosts_entries(&text, &host.egress.prefix)
                    {
                        hosts.push(addr);
                        names.push(host_name);
                    }
                }
                Err(err) => {
                    failures.push(format!("{}/{name}: decode /etc/hosts: {err}", host.project));
                    continue;
                }
            },
            Ok(None) => {}
            Err(err) => {
                failures.push(format!("{}/{name}: read /etc/hosts: {err}", host.project));
                continue;
            }
        }
        let no_proxy = egress::compose_no_proxy(
            gateway,
            hosts.iter().map(String::as_str),
            names.iter().map(String::as_str),
        );
        match apply_proxy(name, &no_proxy, running) {
            Ok(true) => {
                changed = true;
                if running && let Err(err) = refresh_units(name) {
                    failures.push(format!("{}/{name}: refresh units: {err}", host.project));
                }
            }
            // The bypass is current, but a Conn Server restart an attach deferred may be due now.
            Ok(false) => {
                if running && let Err(err) = refresh_conn(name) {
                    failures.push(format!(
                        "{}/{name}: refresh conn-server: {err}",
                        host.project
                    ));
                }
            }
            Err(err) => {
                failures.push(format!("{}/{name}: {err}", host.project));
            }
        }
    }
    // A deferral of a container that is gone or stopped has nothing left to restart.
    if let Err(err) = forget_deferrals(&running_names) {
        failures.push(format!("{}: {err}", host.project));
    }
    if !failures.is_empty() {
        return Err(format!(
            "converge container NO_PROXY failed: {}",
            failures.join("; ")
        ));
    }
    Ok(changed)
}

/// Non-guard ACL names attached to a container's `eth0` device.
fn instance_attachment_acls(instance: &serde_json::Value, guard_acl: &str) -> Vec<String> {
    instance
        .pointer("/expanded_devices/eth0/security.acls")
        .or_else(|| instance.pointer("/devices/eth0/security.acls"))
        .and_then(serde_json::Value::as_str)
        .map(|acls| {
            acls.split(',')
                .map(str::trim)
                .filter(|acl| !acl.is_empty() && *acl != guard_acl)
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default()
}

/// Destination host IPs from an Incus network ACL document's enabled `egress` allow rules.
fn acl_egress_hosts(acl: &serde_json::Value) -> Vec<String> {
    acl.get("egress")
        .and_then(serde_json::Value::as_array)
        .map(|rules| {
            rules
                .iter()
                .filter(|r| r.get("action").and_then(serde_json::Value::as_str) == Some("allow"))
                .filter_map(|r| r.get("destination").and_then(serde_json::Value::as_str))
                .map(|dst| dst.strip_suffix("/32").unwrap_or(dst).to_owned())
                .filter(|host| !host.is_empty())
                .collect()
        })
        .unwrap_or_default()
}

/// The `incus.network.ensure` order for the Instance bridge: NAT IPv4, no IPv6, and `raw.dnsmasq: port=0`
/// so dnsmasq serves DHCP without exposing DNS on port 53 to containers (`instance-host.yml`).
pub fn bridge_order(bridge: &str, address: &str) -> serde_json::Value {
    json!({
        "project": "default",
        "name": bridge,
        "state": "present",
        "type": "bridge",
        "timeout_ms": 60_000,
        "config": {
            "ipv4.address": address,
            "ipv4.nat": "true",
            "ipv6.address": "none",
            "raw.dnsmasq": "port=0",
        },
    })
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
    let mut read_req = json!({"pool": host.pool, "timeout_ms": 30_000});
    if let Some(socket) = socket {
        read_req["socket"] = json!(socket);
    }
    let existing = match orbit_incus::pool_read(&read_req) {
        Ok(pool) => Some(pool),
        Err(f) if f.code == "incus.pool_missing" => None,
        Err(f) => return Err(incus(f)),
    };
    let mut order = pool_order(host, existing.as_ref(), nested, filesystem, zfs_exists)?;
    if let Some(socket) = socket {
        order["socket"] = json!(socket);
    }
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
) -> Result<serde_json::Value, String> {
    let btrfs_order = || {
        json!({
            "pool": host.pool,
            "driver": "btrfs",
            "source": format!("{}/pool", host.nested_source),
            "config": {host.pool_owner.as_str(): "true"},
            "timeout_ms": 60_000,
        })
    };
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
                Ok(json!({
                    "pool": host.pool,
                    "driver": "zfs",
                    "source": dataset,
                    "config": {host.pool_owner.as_str(): "true"},
                    "timeout_ms": 60_000,
                }))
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
        return Ok(json!({
            "pool": host.pool,
            "driver": "zfs",
            "source": dataset,
            "config": {host.pool_owner.as_str(): "true"},
            "timeout_ms": 60_000,
        }));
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

/// The ufw rules a container bridge needs, as Orbit's `task-container-host-prepare.yml` adds them
/// for an Instance host (`container_dns: false`): DHCP from the bridge, and forwarding of the
/// bridge's traffic. Containers get no DNS; the egress proxy resolves names (`egress::ufw_rule`
/// adds `<bridge>-egress`). Each is `(what, arguments)`; its comment is `<bridge>-<what>`.
pub fn ufw_rules(bridge: &str, _gateway: &str) -> Vec<(&'static str, Vec<String>)> {
    let args = |a: &[&str]| a.iter().map(|s| (*s).to_owned()).collect::<Vec<_>>();
    vec![
        (
            "dhcp",
            args(&[
                "allow", "in", "on", bridge, "proto", "udp", "from", "any", "port", "68", "to",
                "any", "port", "67",
            ]),
        ),
        ("forward", args(&["route", "allow", "in", "on", bridge])),
    ]
}

/// One ufw rule admitting TCP traffic from `bridge` to `gateway` on `port`, commented `<bridge>-<what>`.
pub fn bridge_tcp_rule(
    bridge: &str,
    gateway: &str,
    what: &'static str,
    port: u16,
) -> (&'static str, Vec<String>) {
    let (_, args) = bridge_tcp_rule_owned(bridge, gateway, what, port);
    (what, args)
}

/// Owned variant of [`bridge_tcp_rule`] for per-resource comment tags such as `database-server-<slug>`.
pub fn bridge_tcp_rule_owned(
    bridge: &str,
    gateway: &str,
    what: impl Into<String>,
    port: u16,
) -> (String, Vec<String>) {
    let port = port.to_string();
    (
        what.into(),
        [
            "allow", "in", "on", bridge, "to", gateway, "port", &port, "proto", "tcp",
        ]
        .into_iter()
        .map(str::to_owned)
        .collect(),
    )
}

/// Bridge ufw rules for roles already installed on the node when the container host converges after them.
/// Database server rules are per-server (`database-server-<slug>`) and converged separately from recorded servers.
pub fn bridge_role_rules(
    bridge: &str,
    gateway: &str,
    installed_roles: &[String],
    _postgres_port: u16,
) -> Vec<(&'static str, Vec<String>)> {
    let mut rules = Vec::new();
    if installed_roles.iter().any(|r| r == "websocket") {
        rules.push(bridge_tcp_rule(
            bridge,
            gateway,
            "websocket",
            access::INSTANCE_REVERB_PORT,
        ));
    }
    rules
}

/// Runs `ufw` with `args`. Returns `Ok(None)` when `ufw` is not installed (`NotFound`).
fn run_ufw(ufw: &str, args: &[&str]) -> Result<Option<String>, String> {
    let out = match std::process::Command::new(ufw).args(args).output() {
        Ok(out) => out,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(format!("ufw: {e}")),
    };
    if out.status.success() {
        Ok(Some(String::from_utf8_lossy(&out.stdout).into_owned()))
    } else {
        Err(format!(
            "ufw exited with {}: {}",
            out.status,
            orbit_redact::redact_tail(&String::from_utf8_lossy(&out.stderr), 5)
        ))
    }
}

/// Extracts the exact comment from a `ufw show added` line (`ufw ... comment '<comment>'`).
fn added_line_comment(line: &str) -> Option<&str> {
    let trimmed = line.trim_end();
    let rest = trimmed.strip_suffix('\'')?;
    let (_, comment) = rest.rsplit_once(" comment '")?;
    Some(comment)
}

/// Whether a `ufw show added` line carries the exact comment `comment`.
fn added_line_has_comment(line: &str, comment: &str) -> bool {
    added_line_comment(line) == Some(comment)
}

/// Extracts the rule number and exact comment from one `ufw status numbered` line, such as
/// `[ 6] 10.253.0.1 8443/tcp on orbitinst0 ALLOW IN Anywhere # orbitinst0-websocket`.
fn parse_numbered_comment(line: &str) -> Option<(u32, &str)> {
    let rest = line.trim_start().strip_prefix('[')?;
    let (num, tail) = rest.split_once(']')?;
    let number: u32 = num.trim().parse().ok()?;
    let (_, comment) = tail.rsplit_once(" # ")?;
    Some((number, comment.trim_end()))
}

/// Whether a `ufw show added` line already matches the destination address and port of `rule` (so a changed bridge
/// subnet or service port replaces the stale rule instead of skipping it by comment alone).
fn added_line_matches_rule(line: &str, rule: &[String]) -> bool {
    let tokens: Vec<&str> = line.split_whitespace().collect();
    let has_pair = |key: &str, value: &str| {
        tokens
            .windows(2)
            .any(|pair| pair[0] == key && pair[1] == value)
    };
    for pair in rule.windows(2) {
        if matches!(pair[0].as_str(), "on" | "to" | "port" | "proto")
            && !has_pair(&pair[0], &pair[1])
        {
            return false;
        }
    }
    true
}

/// Converts a `ufw show added` line (`ufw <spec> comment '<comment>'`) into arguments for `ufw --force delete ...`.
fn delete_args_from_added(line: &str, comment: &str) -> Option<Vec<String>> {
    let body = line
        .trim()
        .strip_prefix("ufw ")?
        .strip_suffix(&format!(" comment '{comment}'"))?;
    let mut args: Vec<String> = vec!["--force".into(), "delete".into()];
    args.extend(body.split_whitespace().map(str::to_owned));
    args.push("comment".into());
    args.push(comment.to_owned());
    Some(args)
}

/// On a node whose ufw is active (it denies incoming and routed traffic by default, as on a node shared with the running
/// Orbit), adds each of [`ufw_rules`] that `ufw show added` lacks by its comment. Answers whether it added one. `ufw` is
/// the program to run.
pub fn admit_bridge(bridge: &str, gateway: &str, ufw: &str) -> Result<bool, String> {
    admit(bridge, ufw_rules(bridge, gateway), ufw)
}

/// Adds each of `rules` that `ufw show added` lacks (or whose destination/port drifted) by its comment `<bridge>-<what>`,
/// on a node whose ufw is active. Answers whether anything changed.
pub fn admit<S: AsRef<str>>(
    bridge: &str,
    rules: Vec<(S, Vec<String>)>,
    ufw: &str,
) -> Result<bool, String> {
    let Ok(Some(status)) = run_ufw(ufw, &["status"]) else {
        return Ok(false);
    };
    if !status.lines().any(|l| l.trim() == "Status: active") {
        return Ok(false);
    }
    let Some(added) = run_ufw(ufw, &["show", "added"])? else {
        return Ok(false);
    };
    let mut changed = false;
    for (what, rule) in rules {
        let what = what.as_ref();
        let comment = format!("{bridge}-{what}");
        let existing: Vec<&str> = added
            .lines()
            .filter(|line| added_line_has_comment(line, &comment))
            .collect();
        if existing.len() == 1 && added_line_matches_rule(existing[0], &rule) {
            continue;
        }
        if !existing.is_empty() {
            revoke(bridge, what, ufw)?;
        }
        let mut args: Vec<&str> = rule.iter().map(String::as_str).collect();
        args.extend(["comment", comment.as_str()]);
        run_ufw(ufw, &args)?;
        changed = true;
    }
    Ok(changed)
}

/// The comments of the rules `ufw show added` lists, on a node whose ufw is active; `None` when ufw is absent or not
/// active, as [`admit`] then adds no rule.
pub fn active_comments(ufw: &str) -> Result<Option<BTreeSet<String>>, String> {
    let Ok(Some(status)) = run_ufw(ufw, &["status"]) else {
        return Ok(None);
    };
    if !status.lines().any(|l| l.trim() == "Status: active") {
        return Ok(None);
    }
    Ok(run_ufw(ufw, &["show", "added"])?.map(|added| {
        added
            .lines()
            .filter_map(added_line_comment)
            .map(str::to_owned)
            .collect()
    }))
}

/// Removes every ufw rule whose comment satisfies `matches`. Works when ufw is active
/// (`status numbered` + `--force delete <n>`, highest first) and when ufw is inactive
/// (`show added` + `--force delete <spec>`), and returns `Ok(false)` when ufw is absent.
fn revoke_matching(ufw: &str, matches: impl Fn(&str) -> bool) -> Result<bool, String> {
    let Ok(Some(numbered)) = run_ufw(ufw, &["status", "numbered"]) else {
        return Ok(false);
    };
    if numbered.lines().any(|l| l.trim() == "Status: active") {
        let mut numbers: Vec<u32> = numbered
            .lines()
            .filter_map(parse_numbered_comment)
            .filter(|(_, c)| matches(c))
            .map(|(n, _)| n)
            .collect();
        numbers.sort_unstable_by(|a, b| b.cmp(a));
        for n in &numbers {
            let num = n.to_string();
            run_ufw(ufw, &["--force", "delete", &num])?;
        }
        return Ok(!numbers.is_empty());
    }
    let Some(added) = run_ufw(ufw, &["show", "added"])? else {
        return Ok(false);
    };
    let mut changed = false;
    for line in added.lines() {
        let Some(comment) = added_line_comment(line) else {
            continue;
        };
        if !matches(comment) {
            continue;
        }
        if let Some(args) = delete_args_from_added(line, comment) {
            let argv: Vec<&str> = args.iter().map(String::as_str).collect();
            run_ufw(ufw, &argv)?;
            changed = true;
        }
    }
    Ok(changed)
}

/// Removes every ufw rule whose comment is `<bridge>-<what>`. Answers whether any rule was removed.
/// Works when ufw is active (`status numbered` + `--force delete <n>`, highest first) and when ufw is inactive
/// (`show added` + `--force delete <spec>`), and returns `Ok(false)` when ufw is absent.
pub fn revoke(bridge: &str, what: &str, ufw: &str) -> Result<bool, String> {
    let comment = format!("{bridge}-{what}");
    revoke_matching(ufw, |c| c == comment)
}

/// Removes every ufw rule whose comment starts with `<bridge>-<prefix>`.
pub fn revoke_prefix(bridge: &str, prefix: &str, ufw: &str) -> Result<bool, String> {
    let full = format!("{bridge}-{prefix}");
    revoke_matching(ufw, |c| c.starts_with(&full))
}

/// Removes every ufw rule whose comment is `<bridge>-<prefix><name>` for a `name` that `keep` does not hold.
pub fn revoke_prefix_except(
    bridge: &str,
    prefix: &str,
    keep: &BTreeSet<&str>,
    ufw: &str,
) -> Result<bool, String> {
    let full = format!("{bridge}-{prefix}");
    revoke_matching(ufw, |c| {
        c.strip_prefix(&full)
            .is_some_and(|name| !keep.contains(name))
    })
}

/// Revokes `<bridge>-<what>` only if its added rule targets `port` (used to migrate a legacy
/// driver-only database rule when creating a server on that same port without clobbering another
/// server on a different port).
pub fn revoke_if_port_matches(
    bridge: &str,
    what: &str,
    port: u16,
    ufw: &str,
) -> Result<bool, String> {
    let Some(added) = run_ufw(ufw, &["show", "added"])? else {
        return Ok(false);
    };
    let comment = format!("{bridge}-{what}");
    let port_str = port.to_string();
    let matches_port = added.lines().any(|line| {
        if !added_line_has_comment(line, &comment) {
            return false;
        }
        let tokens: Vec<&str> = line.split_whitespace().collect();
        tokens
            .windows(2)
            .any(|pair| pair[0] == "port" && pair[1] == port_str)
    });
    if !matches_port {
        return Ok(false);
    }
    revoke(bridge, what, ufw)
}

/// Applies one [`BridgeFirewall`] step: admits the TCP rule on the bridge when the bridge exists and ufw is active, or
/// revokes it by comment.
pub fn apply_bridge_firewall(rule: &BridgeFirewall, ufw: &str) -> Result<bool, String> {
    match rule.state {
        BridgeFirewallState::Present { port } => {
            let Some(gateway) = access::bridge_gateway_for(&rule.bridge)? else {
                return Ok(false);
            };
            admit(
                &rule.bridge,
                vec![bridge_tcp_rule(
                    &rule.bridge,
                    &gateway.to_string(),
                    rule.tag,
                    port,
                )],
                ufw,
            )
        }
        BridgeFirewallState::Absent => revoke(&rule.bridge, rule.tag, ufw),
    }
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
            "ln -s /opt/orbit-omega-runtime/current/vite-plus-home/$part /var/lib/orbit-omega/vite-plus-home/$part"
        ));
        // The parts vp reads; `cache` and `package_manager` stay writable in the container.
        assert!(p.contains(&format!(
            "for part in bin current {} js_runtime config.json; do",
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
        assert!(p.contains("NO_PROXY=localhost,127.0.0.1,::1,10.253.0.1"));
        assert!(p.contains("no_proxy=localhost,127.0.0.1,::1,10.253.0.1"));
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

    /// Runs `body` with stub `incus`, `ufw` and `systemd-detect-virt` first on `PATH`. The stubs log every call to
    /// `<dir>/log`; `ufw` keeps its rules in `<dir>/rules`, one `ufw <rule> comment '<c>'` line each, as `ufw show added`
    /// prints them.
    fn with_stubs(dir: &std::path::Path, body: &str, args: &[&str]) -> (String, String) {
        use std::os::unix::fs::PermissionsExt;
        let stub = |name: &str, script: &str| {
            let path = dir.join(name);
            std::fs::write(&path, format!("#!/bin/sh\nd={}\n{script}", dir.display())).unwrap();
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        };
        stub(
            "incus",
            r#"echo "incus $*" >> "$d/log"
case "$1 $2" in
"storage list") echo 'omega-instances,zfs' ;;
"network get") echo 10.253.9.1/24 ;;
"network show") [ -e "$d/bridge-gone" ] && exit 1; echo 'used_by: []' ;;
"storage show") [ -e "$d/pool" ] || exit 1; cat "$d/pool" ;;
"storage get") [ -e "$d/pool-owned" ] && echo true ;;
"storage delete") rm "$d/pool" ;;
"project show") exit 1 ;;
"list "*) ;;
esac
exit 0
"#,
        );
        stub(
            "ufw",
            r#"echo "ufw $*" >> "$d/log"
touch "$d/rules"
case "$*" in
status) if [ -e "$d/ufw-inactive" ]; then echo 'Status: inactive'; else echo 'Status: active'; fi ;;
"show added") cat "$d/rules" ;;
"status numbered")
   if [ -e "$d/ufw-inactive" ]; then
     echo 'Status: inactive'
   else
     echo 'Status: active'
     n=0; while IFS= read -r l; do n=$((n+1)); c=${l##*comment \'}; echo "[ $n] x ALLOW IN y # ${c%\'}"; done < "$d/rules"
   fi ;;
"--force delete "[0-9]*) sed -i "${3}d" "$d/rules" ;;
"--force delete "*)
   last=; for a in "$@"; do last=$a; done
   grep -v " comment '$last'$" "$d/rules" > "$d/rules.tmp" || true
   mv "$d/rules.tmp" "$d/rules" ;;
*) last=; for a in "$@"; do prev=$last; last=$a; done
   rule=$(printf '%s ' "$@" | sed 's/ comment .*//'); echo "ufw $rule comment '$last'" >> "$d/rules" ;;
esac
"#,
        );
        stub("systemd-detect-virt", "exit 1\n");
        stub("mountpoint", "[ -e \"$d/mounted\" ]\n");
        let path = format!("{}:{}", dir.display(), std::env::var("PATH").unwrap());
        let out = std::process::Command::new("sh")
            .args(["-c", body, "sh"])
            .args(args)
            .env("PATH", path)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        let log = std::fs::read_to_string(dir.join("log")).unwrap_or_default();
        std::fs::remove_file(dir.join("log")).ok();
        (String::from_utf8_lossy(&out.stdout).into_owned(), log)
    }

    #[test]
    fn an_active_ufw_admits_the_bridge_once_and_removal_takes_the_rules() {
        let dir = std::env::temp_dir().join(format!("orbit-host-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let s = settings("omega");
        let f = Flavor::Development;
        let (project, bridge) = (project(&s, f), bridge(&s));
        // The stubs alone; the host side runs in Rust against the stub `ufw`.
        with_stubs(&dir, "true", &[]);
        let ufw = dir.join("ufw");
        let ufw = ufw.to_str().unwrap();
        assert_eq!(admit_bridge(&bridge, "10.253.9.1", ufw), Ok(true));
        let log = std::fs::read_to_string(dir.join("log")).unwrap_or_default();
        std::fs::remove_file(dir.join("log")).ok();
        let added: Vec<&str> = log
            .lines()
            .filter(|l| l.starts_with("ufw ") && l.contains(" comment "))
            .collect();
        assert_eq!(
            added,
            [
                "ufw allow in on omegainst0 proto udp from any port 68 to any port 67 comment omegainst0-dhcp",
                "ufw route allow in on omegainst0 comment omegainst0-forward",
            ]
        );
        // A second run finds every rule by its comment and adds none.
        assert_eq!(admit_bridge(&bridge, "10.253.9.1", ufw), Ok(false));
        let log = std::fs::read_to_string(dir.join("log")).unwrap_or_default();
        std::fs::remove_file(dir.join("log")).ok();
        assert!(!log.contains(" comment "), "{log}");
        // Another rule of the node's stays when the bridge goes, while per-server database rules
        // whose slugs contain digits are removed with the rest of the bridge rules.
        let rules = dir.join("rules");
        let mut kept = std::fs::read_to_string(&rules).unwrap();
        kept.insert_str(0, "ufw allow 22/tcp comment 'orbit:ssh'\n");
        kept.push_str(
            "ufw allow in on omegainst0 to 10.253.9.1 port 5432 proto tcp comment 'omegainst0-database-server-pg-18'\n",
        );
        kept.push_str(
            "ufw allow in on omegainst0 to 10.253.9.1 port 3306 proto tcp comment 'omegainst0-database-server-mysql84'\n",
        );
        std::fs::write(&rules, &kept).unwrap();
        // An Incus without the bridge: removal takes every `<bridge>-*` rule.
        let incus = orbit_incus::fake::Fake::new();
        let removal = Removal {
            project: project.clone(),
            bridge: bridge.clone(),
            pool: pool(&s, f),
            owner: pool_owner(&s),
            folder: dir.join("no-folder").display().to_string(),
            guard_acl: String::new(),
        };
        let local = orbit_incus::Local::at(&incus.socket());
        assert_eq!(host_remove(&local, &removal, ufw), Ok(true));
        assert_eq!(
            std::fs::read_to_string(&rules).unwrap(),
            "ufw allow 22/tcp comment 'orbit:ssh'\n"
        );
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn bridge_service_rules_admit_replace_and_revoke_idempotently() {
        let dir = std::env::temp_dir().join(format!("orbit-ufw-svc-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        with_stubs(&dir, "true", &[]);
        let ufw = dir.join("ufw");
        let ufw = ufw.to_str().unwrap();
        let rules_file = dir.join("rules");
        let bridge = "omegainst0";

        // Add base bridge rules plus websocket (8443), database (5432), and a foreign rule.
        std::fs::write(&rules_file, "ufw allow 22/tcp comment 'orbit:ssh'\n").unwrap();
        assert_eq!(admit_bridge(bridge, "10.253.9.1", ufw), Ok(true));
        let ws_rule = bridge_tcp_rule(bridge, "10.253.9.1", "websocket", 8443);
        let db_rule = bridge_tcp_rule(bridge, "10.253.9.1", "database", 5432);
        assert_eq!(
            admit(bridge, vec![ws_rule.clone(), db_rule.clone()], ufw),
            Ok(true)
        );

        // Second admit is a no-op (idempotent).
        std::fs::remove_file(dir.join("log")).ok();
        assert_eq!(admit(bridge, vec![ws_rule, db_rule], ufw), Ok(false));
        let log = std::fs::read_to_string(dir.join("log")).unwrap_or_default();
        assert!(
            !log.contains(" comment "),
            "unexpected add on repeat: {log}"
        );

        // A changed gateway IP or port replaces the stale rule under the same comment.
        let ws_moved = bridge_tcp_rule(bridge, "10.253.10.1", "websocket", 8443);
        assert_eq!(admit(bridge, vec![ws_moved], ufw), Ok(true));
        let stored = std::fs::read_to_string(&rules_file).unwrap();
        assert!(stored.contains("to 10.253.10.1 port 8443"), "{stored}");
        assert!(!stored.contains("to 10.253.9.1 port 8443"), "{stored}");

        // Revoking websocket removes only omegainst0-websocket, never omegainst0-database or other rules.
        assert_eq!(revoke(bridge, "websocket", ufw), Ok(true));
        let stored = std::fs::read_to_string(&rules_file).unwrap();
        assert!(!stored.contains("omegainst0-websocket"), "{stored}");
        assert!(stored.contains("omegainst0-database"), "{stored}");
        assert!(stored.contains("omegainst0-dhcp"), "{stored}");
        assert!(stored.contains("orbit:ssh"), "{stored}");

        // Second revoke is a no-op (idempotent).
        assert_eq!(revoke(bridge, "websocket", ufw), Ok(false));

        // Revoking while ufw is inactive still removes the stored rule from `ufw show added`.
        std::fs::write(dir.join("ufw-inactive"), "").unwrap();
        assert_eq!(revoke(bridge, "database", ufw), Ok(true));
        let stored = std::fs::read_to_string(&rules_file).unwrap();
        assert!(!stored.contains("omegainst0-database"), "{stored}");
        assert!(stored.contains("orbit:ssh"), "{stored}");
        assert_eq!(revoke(bridge, "database", ufw), Ok(false));

        // Missing ufw binary is a clean no-op.
        assert_eq!(
            revoke(bridge, "websocket", "/nonexistent/ufw-binary"),
            Ok(false)
        );
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn bridge_role_rules_cover_roles_installed_before_the_bridge() {
        let installed = vec!["database".into(), "websocket".into()];
        let rules = bridge_role_rules("orbitinst0", "10.253.0.1", &installed, 5433);
        assert_eq!(
            rules,
            vec![bridge_tcp_rule(
                "orbitinst0",
                "10.253.0.1",
                "websocket",
                8443
            )]
        );
        assert!(
            bridge_role_rules("orbitinst0", "10.253.0.1", &["app-dev".into()], 5432).is_empty()
        );
    }

    #[test]
    fn numbered_status_parser_extracts_exact_comments() {
        assert_eq!(
            parse_numbered_comment(
                "[ 6] 10.253.0.1 8443/tcp on orbitinst0 ALLOW IN    Anywhere                   # orbitinst0-websocket"
            ),
            Some((6, "orbitinst0-websocket"))
        );
        assert_eq!(
            parse_numbered_comment(
                "[10] Anywhere (v6)              ALLOW FWD   Anywhere (v6) on orbitinst0 # orbitinst0-forward"
            ),
            Some((10, "orbitinst0-forward"))
        );
        assert_eq!(parse_numbered_comment("Status: active"), None);
    }

    /// Runs the image build with a stub `incus` whose build container has no DNS and whose `apt-get update` fails
    /// `apt_failures` times before it reaches the archive (through the proxy), and a stub `sleep`. Answers the exit
    /// status, stdout, stderr and the `incus` calls.
    fn image_build(apt_failures: u32) -> (bool, String, String, String) {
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
        let ufw = dir.path().join("no-ufw").display().to_string();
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
        assert_eq!(host_remove(&local, &r, &ufw), Ok(false));
        assert!(deleted(&incus).is_empty());
        assert!(folder.join("pool").exists());
        // The role's own pool goes, and its folder with it.
        incus.insert(&pool_path, pool_doc(&r.owner, true, &[]));
        assert_eq!(host_remove(&local, &r, &ufw), Ok(true));
        assert_eq!(deleted(&incus), std::slice::from_ref(&pool_path));
        assert!(!folder.exists());
        // A second run has nothing left to do.
        assert_eq!(host_remove(&local, &r, &ufw), Ok(false));
        // A run that stopped after the pool went leaves `<folder>/pool`; the next run takes it.
        std::fs::create_dir_all(folder.join("pool")).unwrap();
        assert_eq!(host_remove(&local, &r, &ufw), Ok(true));
        assert!(!folder.exists());
    }

    #[test]
    fn removal_empties_and_deletes_the_project_then_the_unused_acl_and_bridge() {
        let dir = tempfile::tempdir().unwrap();
        let ufw = dir.path().join("no-ufw").display().to_string();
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
        assert_eq!(host_remove(&local, &r, &ufw), Ok(true));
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
        assert_eq!(host_remove(&local, &r, &ufw), Ok(false));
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
        assert_eq!(names, ["squid-mask"]);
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
        assert!(steps.contains(&Step::Packages(vec!["squid".into(), "nftables".into()])));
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
        assert_eq!(&args[4..], ["", "", ""]);
        let prod = ImageBuild::from_settings(&s, Flavor::Production);
        let args = image_args(&prod, "prepare".into());
        assert_eq!(
            &args[4..],
            [
                "/opt/orbit-runtime".to_owned(),
                runtime::version(),
                runtime::vite_plus_home(&s)
            ]
        );
        assert!(IMAGE.contains(r#""$stock" "$prepare" "$version""#));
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
            role_marks: s.role_marks(),
            postgres_port: s.postgres_port,
            conn_deferrals: s.conn_deferrals(),
            address_problems: s.address_problems(),
        };
        let real = profile(&host, Some("http://10.253.0.1:3128"));
        // Every container sits behind the guard ACL with IPv4/MAC filtering and rejects what no rule allows.
        assert_eq!(real["devices"]["eth0"]["security.acls"], "orbit-instances");
        assert_eq!(
            real["devices"]["eth0"]["security.acls.default.egress.action"],
            "reject"
        );
        assert_eq!(real["devices"]["eth0"]["security.ipv4_filtering"], "true");
        assert_eq!(real["devices"]["eth0"]["security.mac_filtering"], "true");
        assert_eq!(real["devices"]["runtime"]["shift"], "false");
        assert_eq!(real["devices"]["runtime"]["readonly"], "true");
        assert_eq!(real["devices"]["eth0"]["security.port_isolation"], "true");
        assert_eq!(real["devices"]["root"]["pool"], "orbit-instances");
        assert_eq!(real["host_sources"], json!(["/opt/orbit-runtime"]));
        assert_eq!(
            real["config"]["environment.https_proxy"],
            "http://10.253.0.1:3128"
        );
        assert_eq!(
            real["config"]["environment.NO_PROXY"],
            "localhost,127.0.0.1,::1,10.253.0.1"
        );
        assert_eq!(
            real["config"]["environment.no_proxy"],
            "localhost,127.0.0.1,::1,10.253.0.1"
        );
        assert_eq!(
            real["config"]["environment.VP_HOME"],
            "/var/lib/orbit/vite-plus-home"
        );
        assert_eq!(real["config"]["environment.VP_NO_UPDATE_CHECK"], "1");
        assert_eq!(real["config"]["environment.NODE_USE_ENV_PROXY"], "1");
        let releases = Host {
            runtime: None,
            ..host.clone()
        };
        let release = profile(&releases, Some("http://10.253.0.1:3128"));
        assert!(release["devices"].get("runtime").is_none());
        assert_eq!(release["host_sources"], json!([]));
        let plain = profile(&host, None);
        assert!(plain["config"].get("environment.http_proxy").is_none());
        assert!(
            plain["config"]
                .get("environment.NODE_USE_ENV_PROXY")
                .is_none()
        );
        assert_eq!(
            plain["config"]["environment.VP_HOME"],
            "/var/lib/orbit/vite-plus-home"
        );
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
        assert_eq!(order["pool"], "orbit-omega-instances");
        assert_eq!(order["driver"], "btrfs");
        assert_eq!(order["source"], format!("{}/pool", host.nested_source));
        assert_eq!(order["config"]["user.orbit-omega.instance-host"], "true");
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
        let existing = orbit_incus::pool_read(&json!({
            "socket": fake.socket(),
            "pool": "orbit-omega-instances",
            "timeout_ms": 5000,
        }))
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
        assert_eq!(order["pool"], "omega-instances");
        assert_eq!(order["driver"], "zfs");
        assert_eq!(order["source"], "fast/omega-instances");
        assert_eq!(order["config"]["user.orbit-omega.instance-host"], "true");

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
        order["socket"] = json!(fake.socket());
        assert_eq!(order["config"]["raw.dnsmasq"], "port=0");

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
        order["socket"] = json!(existing.socket());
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

    #[test]
    fn existing_instance_acl_and_host_extraction_composes_full_no_proxy() {
        let inst = json!({
            "name": "instance-7",
            "expanded_devices": {
                "eth0": {
                    "security.acls": "orbit-omega-instances,orbit-omega-instance-7"
                }
            }
        });
        assert_eq!(
            instance_attachment_acls(&inst, "orbit-omega-instances"),
            vec!["orbit-omega-instance-7"]
        );
        let acl = json!({
            "egress": [
                {"action": "allow", "destination": "10.253.2.1/32", "destination_port": "8443"},
                {"action": "allow", "destination": "10.44.0.8/32", "destination_port": "5432"},
            ]
        });
        assert_eq!(acl_egress_hosts(&acl), vec!["10.253.2.1", "10.44.0.8"]);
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
    fn converge_existing_instances_leaves_container_untouched_on_acl_or_hosts_read_error() {
        let s = settings("orbit-omega");
        let host = install(&s, Flavor::Development)
            .into_iter()
            .find_map(|st| match st {
                Step::InstanceHost(h) => Some(*h),
                _ => None,
            })
            .expect("instance host step");
        let items = vec![
            json!({
                "name": "inst-acl-err",
                "type": "container",
                "status": "Running",
                "expanded_devices": {
                    "eth0": {"security.acls": format!("{},acl-broken", host.guard_acl)}
                }
            }),
            json!({
                "name": "inst-hosts-err",
                "type": "container",
                "status": "Running",
                "expanded_devices": {
                    "eth0": {"security.acls": format!("{},acl-ok", host.guard_acl)}
                }
            }),
            json!({
                "name": "inst-bad-utf8",
                "type": "container",
                "status": "Running",
                "expanded_devices": {
                    "eth0": {"security.acls": host.guard_acl}
                }
            }),
            json!({
                "name": "inst-ok",
                "type": "container",
                "status": "Running",
                "expanded_devices": {
                    "eth0": {"security.acls": format!("{},acl-ok", host.guard_acl)}
                }
            }),
        ];
        let mut no_dns = Vec::new();
        let mut applied = Vec::new();
        let mut refreshed = Vec::new();
        let err = converge_existing_instances_with(
            &items,
            &host,
            "10.253.2.1",
            |name, running| {
                no_dns.push((name.to_owned(), running));
                Ok(false)
            },
            |acl| match acl {
                "acl-broken" => Err("incus.api_failed: HTTP 500".into()),
                "acl-ok" => Ok(Some(json!({
                    "egress": [{"action": "allow", "destination": "10.44.0.8/32"}]
                }))),
                other => panic!("unexpected acl {other}"),
            },
            |name| match name {
                "inst-acl-err" => panic!("must not read /etc/hosts after ACL read failure"),
                "inst-hosts-err" => Err("incus.operation_timeout: read timed out".into()),
                "inst-bad-utf8" => Ok(Some(vec![0xff, 0xfe])),
                "inst-ok" => Ok(Some(
                    b"127.0.0.1 localhost\n10.44.0.9 reverb.omega # orbit-omega\n".to_vec(),
                )),
                other => panic!("unexpected container {other}"),
            },
            |name, no_proxy, running| {
                applied.push((name.to_owned(), no_proxy.to_owned(), running));
                Ok(true)
            },
            |name| {
                refreshed.push(name.to_owned());
                Ok(())
            },
            |name| panic!("{name}'s bypass changed: its unit refresh covers conn-server"),
            |_| Ok(()),
        )
        .expect_err("read errors must fail the converge");

        // Failed containers must never have NO_PROXY overwritten or units restarted.
        assert_eq!(
            applied,
            vec![(
                "inst-ok".into(),
                "localhost,127.0.0.1,::1,10.253.2.1,10.44.0.8,10.44.0.9,reverb.omega".into(),
                true,
            )]
        );
        assert_eq!(no_dns.len(), 4);
        assert_eq!(refreshed, vec!["inst-ok"]);
        assert!(err.contains("inst-acl-err"), "{err}");
        assert!(err.contains("inst-hosts-err"), "{err}");
        assert!(err.contains("inst-bad-utf8"), "{err}");
    }

    #[test]
    fn converge_existing_instances_treats_only_missing_acl_and_hosts_as_empty() {
        let s = settings("orbit-omega");
        let host = install(&s, Flavor::Development)
            .into_iter()
            .find_map(|st| match st {
                Step::InstanceHost(h) => Some(*h),
                _ => None,
            })
            .expect("instance host step");
        let items = vec![json!({
            "name": "inst-missing",
            "type": "container",
            "status": "Stopped",
            "expanded_devices": {
                "eth0": {"security.acls": format!("{},acl-gone", host.guard_acl)}
            }
        })];
        let mut no_dns = Vec::new();
        let mut applied = Vec::new();
        let mut refreshed = Vec::new();
        let changed = converge_existing_instances_with(
            &items,
            &host,
            "10.253.2.1",
            |name, running| {
                no_dns.push((name.to_owned(), running));
                Ok(true)
            },
            |_| Ok(None),
            |_| Ok(None),
            |name, no_proxy, running| {
                applied.push((name.to_owned(), no_proxy.to_owned(), running));
                Ok(true)
            },
            |name| {
                refreshed.push(name.to_owned());
                Ok(())
            },
            |name| panic!("{name} is stopped: no conn-server to refresh"),
            |_| Ok(()),
        )
        .expect("explicit missing ACL and /etc/hosts count as empty");

        assert!(changed);
        assert_eq!(no_dns, vec![("inst-missing".into(), false)]);
        assert_eq!(
            applied,
            vec![(
                "inst-missing".into(),
                "localhost,127.0.0.1,::1,10.253.2.1".into(),
                false,
            )]
        );
        assert!(refreshed.is_empty());
    }

    #[test]
    fn converge_retries_a_deferred_conn_server_refresh_when_the_bypass_is_current() {
        let s = settings("orbit-omega");
        let host = install(&s, Flavor::Development)
            .into_iter()
            .find_map(|st| match st {
                Step::InstanceHost(h) => Some(*h),
                _ => None,
            })
            .expect("instance host step");
        let item = |name: &str, status: &str| {
            json!({"name": name, "type": "container", "status": status,
                "expanded_devices": {"eth0": {"security.acls": host.guard_acl}}})
        };
        let items = vec![
            item("instance-7", "Running"),
            item("instance-8", "Stopped"),
            item("instance-9", "Running"),
        ];
        let mut conn = Vec::new();
        let err = converge_existing_instances_with(
            &items,
            &host,
            "10.253.2.1",
            |_, _| Ok(false),
            |_| Ok(None),
            |_| Ok(None),
            |_, _, _| Ok(false),
            |name| panic!("{name}'s bypass did not change: its units keep running"),
            |name| {
                conn.push(name.to_owned());
                if name == "instance-9" {
                    Err("incus.exec_failed: exit 1".into())
                } else {
                    Ok(())
                }
            },
            |running| {
                assert_eq!(
                    running.iter().copied().collect::<Vec<_>>(),
                    ["instance-7", "instance-9"],
                    "only running containers keep a deferral"
                );
                Ok(())
            },
        )
        .expect_err("a failed conn-server refresh fails the converge");

        assert_eq!(conn, ["instance-7", "instance-9"]);
        assert!(err.contains("instance-9: refresh conn-server"), "{err}");
        assert!(!err.contains("instance-7"), "{err}");
    }

    #[test]
    fn no_proxy_converged_while_frozen_reaches_the_units_after_wake() {
        use std::cell::RefCell;
        use std::collections::BTreeMap;

        /// A container's NO_PROXY as each reader sees it: the drop-in, systemd's manager, and a running unit.
        struct Guest {
            files: BTreeMap<String, String>,
            manager: String,
            unit: String,
        }
        let s = settings("orbit-omega");
        let host = install(&s, Flavor::Development)
            .into_iter()
            .find_map(|st| match st {
                Step::InstanceHost(h) => Some(*h),
                _ => None,
            })
            .expect("instance host step");
        let old = egress::base_no_proxy("10.253.2.1");
        let new = format!("{old},10.44.0.8");
        let guest = RefCell::new(Guest {
            files: egress::container_proxy_files(&host.egress.prefix, &old)
                .into_iter()
                .collect(),
            manager: old.clone(),
            unit: old.clone(),
        });
        let show = |g: &Guest| format!("PATH=/usr/bin\nNO_PROXY={0}\nno_proxy={0}\n", g.manager);

        // node:converge while the container sleeps Frozen, after a database attach added 10.44.0.8.
        let items = vec![json!({
            "name": "instance-7",
            "type": "container",
            "status": "Frozen",
            "expanded_devices": {"eth0": {"security.acls": format!("{},orbit-omega-instance-7", host.guard_acl)}}
        })];
        let changed = converge_existing_instances_with(
            &items,
            &host,
            "10.253.2.1",
            |_, _| Ok(false),
            |_| {
                Ok(Some(
                    json!({"egress": [{"action": "allow", "destination": "10.44.0.8/32"}]}),
                ))
            },
            |_| Ok(None),
            |_, no_proxy, running| {
                assert!(!running, "incus exec refuses a frozen container");
                let mut g = guest.borrow_mut();
                for (path, content) in egress::container_proxy_files(&host.egress.prefix, no_proxy)
                {
                    g.files.insert(path, content);
                }
                Ok(true)
            },
            |_| panic!("a frozen container's units are not refreshed at converge"),
            |_| panic!("a frozen container's conn-server is not refreshed at converge"),
            |_| Ok(()),
        )
        .unwrap();
        assert!(changed);
        assert_eq!(
            guest.borrow().manager,
            old,
            "unfreezing does not reread the drop-in"
        );

        // The wake's after-resume refresh brings the manager and the running units to the drop-in.
        let [(dropin, _), _] = egress::container_proxy_files(&host.egress.prefix, "");
        let refresh = || {
            egress::refresh_woken_container_with(
                || Ok(guest.borrow().files.get(&dropin).cloned()),
                || Ok(show(&guest.borrow())),
                |no_proxy| {
                    guest.borrow_mut().manager = no_proxy.to_owned();
                    Ok(())
                },
                || {
                    let mut g = guest.borrow_mut();
                    g.unit = g.manager.clone();
                    Ok(())
                },
            )
            .unwrap()
        };
        assert!(refresh());
        assert_eq!(guest.borrow().manager, new);
        assert_eq!(guest.borrow().unit, new);
        assert!(!refresh(), "a second wake changes nothing");
    }
}
