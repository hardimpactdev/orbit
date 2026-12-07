//! The Instance container host: Incus, its pool, bridge, project and profile, and the Instance image, as Orbit's app-dev
//! convergence prepares a Node (`instance-host.yml`, `task-container-host-prepare.yml`, `instance-image.yml`).
//!
//! Incus comes from Orbit's pinned packages and is never upgraded in place. A node inside a container (a nested node) gets
//! a btrfs pool at [`nested_pool_source`]; every other node must hold the ZFS pool its operator made. Containers get the
//! shared development runtime folder read-only at the same path.

use super::{Settings, Step, fetch, pins, render, runtime, script};
use runtime::Flavor;

const INSTALL: &str = include_str!("../../../../../node/scripts/incus-install.sh");
const HOST: &str = include_str!("../../../../../node/scripts/instance-host.sh");
const IMAGE: &str = include_str!("../../../../../node/scripts/instance-image.sh");
const REMOVE: &str = include_str!("../../../../../node/scripts/instance-host-remove.sh");
const PREPARE: &str = include_str!("../../../../../node/instances/image-prepare.sh");

/// The stock image the Instance image starts from (Orbit's `ubuntu-26.04-instance-stock`).
pub const STOCK_IMAGE: &str = "images:ubuntu/26.04";

/// The workspace inside every Instance container, owned by `agent` (Orbit's `InstanceHostIntent::Workspace`).
pub const WORKSPACE: &str = "/srv/workspace";

/// `instances` for development Instances, `releases` for production release containers (Orbit's `orbit-instances` and
/// `orbit-releases`).
fn kind(flavor: Flavor) -> &'static str {
    match flavor {
        Flavor::Development => "instances",
        Flavor::Production => "releases",
    }
}

/// The Incus project of the flavor's containers.
pub fn project(s: &Settings, flavor: Flavor) -> String {
    format!("{}-{}", s.prefix, kind(flavor))
}

/// The Incus storage pool the flavor's containers and their snapshots live on.
pub fn pool(s: &Settings, flavor: Flavor) -> String {
    format!("{}-{}", s.prefix, kind(flavor))
}

/// The bridge every container of the node joins: the prefix without hyphens, cut to fit Linux's 15-character interface
/// names, then `inst0` (`orbitinst0` with the plain prefix, as in Orbit).
pub fn bridge(s: &Settings) -> String {
    let base: String = s.prefix.chars().filter(|c| *c != '-').take(10).collect();
    format!("{base}inst0")
}

/// The btrfs filesystem a nested node's pool of the flavor lives on.
pub fn nested_pool_source(s: &Settings, flavor: Flavor) -> String {
    format!(
        "{}/{}-pool",
        s.lib(),
        &kind(flavor)[..kind(flavor).len() - 1]
    )
}

/// The alias creates start from; it points at the newest build of the image definition.
pub fn image(s: &Settings) -> String {
    format!("{}-instance", s.prefix)
}

/// The PHP build's folder in the flavor's runtime folder, as containers see it.
pub fn php_bin(s: &Settings, flavor: Flavor) -> String {
    format!(
        "{}/current/php/{}/bin",
        runtime::root(s, flavor),
        pins::PHP_VERSION
    )
}

/// The `PATH` of every process in a container: the runtime folder's PHP and programs first.
pub fn path(s: &Settings, flavor: Flavor) -> String {
    format!(
        "{}:{}/current/bin:/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin",
        php_bin(s, flavor),
        runtime::root(s, flavor)
    )
}

fn incus_deb(s: &Settings, name: &str) -> String {
    format!("{}/debs/{name}_{}.deb", s.cache(), pins::INCUS_VERSION)
}

/// The image's prepare script, with the node's names filled in.
pub fn prepare(s: &Settings, flavor: Flavor) -> String {
    render(
        PREPARE,
        &[
            ("prefix", &s.prefix),
            ("workspace", WORKSPACE),
            ("path", &path(s, flavor)),
            (
                "shell_path",
                &format!(
                    "{}:{}/current/bin",
                    php_bin(s, flavor),
                    runtime::root(s, flavor)
                ),
            ),
        ],
    )
}

pub fn install(s: &Settings, flavor: Flavor) -> Vec<Step> {
    let base = incus_deb(s, "incus-base");
    let client = incus_deb(s, "incus-client");
    vec![
        Step::Packages(vec!["ca-certificates".into(), "curl".into()]),
        fetch(&pins::INCUS_BASE_DEB, base.clone()),
        fetch(&pins::INCUS_CLIENT_DEB, client.clone()),
        script("incus-install", INSTALL, vec![base, client]),
        // The Incus btrfs driver needs the btrfs tools; a ZFS node has its own.
        Step::Packages(vec!["btrfs-progs".into()]),
        script(
            "instance-host",
            HOST,
            vec![
                project(s, flavor),
                bridge(s),
                pool(s, flavor),
                nested_pool_source(s, flavor),
                runtime::root(s, flavor),
                path(s, flavor),
                s.instance_proxy.clone().unwrap_or_default(),
            ],
        ),
        script(
            "instance-image",
            IMAGE,
            vec![
                project(s, flavor),
                image(s),
                STOCK_IMAGE.into(),
                prepare(s, flavor),
            ],
        ),
    ]
}

/// Removes the flavor's project once it holds no container, and the bridge once no project uses it. The pool and Incus stay.
pub fn uninstall(s: &Settings, flavor: Flavor) -> Vec<Step> {
    vec![script(
        "instance-host-remove",
        REMOVE,
        vec![project(s, flavor), bridge(s)],
    )]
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
        assert!(path(&s, Flavor::Development).starts_with(
            "/opt/orbit-omega-runtime/current/php/8.5/bin:/opt/orbit-omega-runtime/current/bin:"
        ));
        let p = prepare(&s, Flavor::Development);
        assert!(
            p.contains("DefaultEnvironment=PATH=/opt/orbit-omega-runtime/current/php/8.5/bin:")
        );
        assert!(p.contains("install -d -o agent -g www-data -m 2770 /srv/workspace"));
        assert!(p.contains("/etc/sudoers.d/orbit-omega-agent"));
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
status) echo 'Status: active' ;;
"show added") cat "$d/rules" ;;
"status numbered") n=0; while IFS= read -r l; do n=$((n+1)); c=${l##*comment \'}; echo "[ $n] x ALLOW IN y # ${c%\'}"; done < "$d/rules" ;;
"--force delete "*) sed -i "${3}d" "$d/rules" ;;
*) last=; for a in "$@"; do prev=$last; last=$a; done
   rule=$(printf '%s ' "$@" | sed 's/ comment .*//'); echo "ufw $rule comment '$last'" >> "$d/rules" ;;
esac
"#,
        );
        stub("systemd-detect-virt", "exit 1\n");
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
        let (project, bridge, pool) = (project(&s, f), bridge(&s), pool(&s, f));
        let host_args = [
            project.as_str(),
            &bridge,
            &pool,
            "/unused",
            "/opt/omega-runtime",
            "/usr/bin",
            "",
        ];
        let (out, log) = with_stubs(&dir, HOST, &host_args);
        assert!(out.ends_with("changed\n"), "{out}");
        let added: Vec<&str> = log
            .lines()
            .filter(|l| l.starts_with("ufw ") && l.contains(" comment "))
            .collect();
        assert_eq!(
            added,
            [
                "ufw allow in on omegainst0 proto udp from any port 68 to any port 67 comment omegainst0-dhcp",
                "ufw allow in on omegainst0 to 10.253.9.1 port 53 proto udp comment omegainst0-dns-udp",
                "ufw allow in on omegainst0 to 10.253.9.1 port 53 proto tcp comment omegainst0-dns-tcp",
                "ufw route allow in on omegainst0 comment omegainst0-forward",
            ]
        );
        // A second run finds every rule by its comment and adds none.
        let (_, log) = with_stubs(&dir, HOST, &host_args);
        assert!(!log.contains(" comment "), "{log}");
        // Another rule of the node's stays when the bridge goes.
        let rules = dir.join("rules");
        let mut kept = std::fs::read_to_string(&rules).unwrap();
        kept.insert_str(0, "ufw allow 22/tcp comment 'orbit:ssh'\n");
        std::fs::write(&rules, &kept).unwrap();
        std::fs::write(dir.join("bridge-gone"), "").unwrap();
        let (out, _) = with_stubs(&dir, REMOVE, &[project.as_str(), &bridge]);
        assert_eq!(out, "changed\n");
        assert_eq!(
            std::fs::read_to_string(&rules).unwrap(),
            "ufw allow 22/tcp comment 'orbit:ssh'\n"
        );
        std::fs::remove_dir_all(&dir).ok();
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
        assert_eq!(
            names,
            [
                "fetch",
                "fetch",
                "incus-install",
                "instance-host",
                "instance-image"
            ]
        );
        let Some(Step::Script { args, .. }) = steps.last() else {
            panic!("{steps:?}")
        };
        assert_eq!(args[..3], ["orbit-releases", "orbit-instance", STOCK_IMAGE]);
        let Some(Step::Script { args, .. }) = steps.get(steps.len() - 2) else {
            panic!("{steps:?}")
        };
        assert_eq!(args[4], "/opt/orbit-production-runtime");
    }
}
