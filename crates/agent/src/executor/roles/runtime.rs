//! The shared runtime folder that Instances mount: the static PHP build (with FrankenPHP),
//! Composer, Node.js and Vite+ (`vp`), as Orbit builds `/opt/orbit-runtime` from its recipe
//! (`InstanceFolderPlan.php`, `instance-folder.yml`, `instance-vite-plus-home.yml`).
//!
//! Layout:
//! - `<root>/<version>/{php/<php>/bin/{php,frankenphp},composer/composer.phar,node/node-v<node>-linux-x64/...,vite-plus/vp,vite-plus-home,bin/{composer,node,npm,npx,vp}}`
//! - `<root>/vite-plus/<vp-home-id>` (the shared read-only Vite+ home linked by `vite-plus-home`)
//! - `<root>/current` pointing at `<version>`
//!
//! A version names its pins, so a new pin builds a new version beside the old one and `current`
//! flips to it.

use sha2::{Digest as _, Sha256};

use super::{Owned, Settings, Step, fetch, pins, script};

const BUILD: &str = include_str!("../../../../../node/scripts/runtime-build.sh");
const VITE_PLUS_LOCK: &str =
    include_str!("../../../../../node/runtime/vite-plus-package-lock.json");

/// app-dev uses the development folder, app-prod the production one (Orbit leaves the
/// `dev_only` tools out of it; PHP, Composer, Node and Vite+ belong to both).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Flavor {
    #[default]
    Development,
    Production,
}

pub fn root(s: &Settings, flavor: Flavor) -> String {
    match flavor {
        Flavor::Development => format!("/opt/{}-runtime", s.prefix),
        Flavor::Production => format!("/opt/{}-production-runtime", s.prefix),
    }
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

/// The folder version: 12 hex characters of the SHA-256 of every pinned part in the folder.
pub fn version() -> String {
    short_digest(&[
        pins::STATIC_PHP.sha256,
        pins::COMPOSER.sha256,
        pins::NODE.sha256,
        pins::VP_CLI.sha256,
        pins::VITE_PLUS_LOCK_SHA256,
    ])
}

/// The Vite+ home's folder name under `<root>/vite-plus/`: 12 hex characters of the SHA-256 of
/// the `vp-cli` release, the Vite+ runtime lock, and the Node release.
pub fn vite_plus_home_id() -> String {
    short_digest(&[
        pins::VP_CLI.sha256,
        pins::VITE_PLUS_LOCK_SHA256,
        pins::NODE.sha256,
    ])
}

/// The PHP binary in the current runtime folder.
pub fn php(s: &Settings, flavor: Flavor) -> String {
    format!(
        "{}/current/php/{}/bin/php",
        root(s, flavor),
        pins::PHP_VERSION
    )
}

/// Composer in the current runtime folder.
pub fn composer(s: &Settings, flavor: Flavor) -> String {
    format!("{}/current/composer/composer.phar", root(s, flavor))
}

fn cache(s: &Settings) -> String {
    format!("{}/runtime-parts", s.cache())
}

fn cached(s: &Settings, sha256: &str) -> String {
    format!("{}/{sha256}", cache(s))
}

pub fn install(s: &Settings, flavor: Flavor) -> Vec<Step> {
    let root = root(s, flavor);
    let php = cached(s, pins::STATIC_PHP.sha256);
    let composer = cached(s, pins::COMPOSER.sha256);
    let node = cached(s, pins::NODE.sha256);
    let vp_cli = cached(s, pins::VP_CLI.sha256);
    let vp_lock = format!(
        "{}/vite-plus-{}.lock",
        cache(s),
        &pins::VITE_PLUS_LOCK_SHA256[..12]
    );
    let npm_cache = format!("{}/npm", cache(s));
    vec![
        Step::Packages(vec![
            "ca-certificates".into(),
            "curl".into(),
            "xz-utils".into(),
        ]),
        fetch(&pins::STATIC_PHP, php.clone()),
        fetch(&pins::COMPOSER, composer.clone()),
        fetch(&pins::NODE, node.clone()),
        fetch(&pins::VP_CLI, vp_cli.clone()),
        Step::Dir(Owned::root(cache(s), 0o755)),
        Step::File {
            owned: Owned::root(vp_lock.clone(), 0o644),
            content: VITE_PLUS_LOCK.into(),
            check: None,
        },
        script(
            "runtime-build",
            BUILD,
            vec![
                root.clone(),
                version(),
                php,
                pins::PHP_VERSION.into(),
                composer,
                node,
                pins::NODE_VERSION.into(),
                vp_cli,
                pins::VITE_PLUS_VERSION.into(),
                vp_lock,
                vite_plus_home_id(),
                npm_cache,
            ],
        ),
        Step::Link {
            path: format!("{root}/current"),
            target: version(),
        },
    ]
}

pub fn uninstall(s: &Settings, flavor: Flavor) -> Vec<Step> {
    vec![Step::Remove {
        path: root(s, flavor),
    }]
}

/// Removes the downloaded parts, once no runtime folder needs them.
pub fn uninstall_cache(s: &Settings) -> Vec<Step> {
    vec![Step::Remove { path: cache(s) }]
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::os::unix::fs::PermissionsExt;
    use std::path::Path;
    use std::process::Command;

    use super::*;
    use crate::executor::roles::tests::settings;

    fn sha256_hex(bytes: &[u8]) -> String {
        Sha256::digest(bytes)
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect()
    }

    #[test]
    fn folders_follow_orbit_names() {
        let s = settings("orbit-omega");
        assert_eq!(root(&s, Flavor::Development), "/opt/orbit-omega-runtime");
        assert_eq!(
            root(&s, Flavor::Production),
            "/opt/orbit-omega-production-runtime"
        );
        assert_eq!(
            php(&s, Flavor::Development),
            "/opt/orbit-omega-runtime/current/php/8.5/bin/php"
        );
    }

    #[test]
    fn vite_plus_lock_matches_its_pin_and_version() {
        assert_eq!(
            sha256_hex(VITE_PLUS_LOCK.as_bytes()),
            pins::VITE_PLUS_LOCK_SHA256
        );
        let lock: serde_json::Value =
            serde_json::from_str(VITE_PLUS_LOCK).expect("valid package-lock.json");
        assert_eq!(lock["lockfileVersion"], 3);
        assert_eq!(
            lock["packages"][""]["dependencies"]["vite-plus"],
            pins::VITE_PLUS_VERSION
        );
        assert_eq!(
            lock["packages"]["node_modules/vite-plus"]["version"],
            pins::VITE_PLUS_VERSION
        );
    }

    #[test]
    fn install_fetches_php_composer_node_and_vp_then_flips_current() {
        let s = settings("orbit");
        let steps = install(&s, Flavor::Development);
        assert_eq!(
            steps[0],
            Step::Packages(vec![
                "ca-certificates".into(),
                "curl".into(),
                "xz-utils".into(),
            ])
        );
        let fetched: Vec<&str> = steps
            .iter()
            .filter_map(|st| match st {
                Step::Script {
                    name: "fetch",
                    args,
                    ..
                } => args.first().map(String::as_str),
                _ => None,
            })
            .collect();
        assert_eq!(
            fetched,
            [
                pins::STATIC_PHP.url,
                pins::COMPOSER.url,
                pins::NODE.url,
                pins::VP_CLI.url,
            ]
        );
        let Some(Step::Script { name, args, .. }) = steps.get(steps.len() - 2) else {
            panic!("{steps:?}")
        };
        assert_eq!(*name, "runtime-build");
        assert_eq!(args[0], "/opt/orbit-runtime");
        assert_eq!(args[1], version());
        assert_eq!(args[3], pins::PHP_VERSION);
        assert_eq!(args[6], pins::NODE_VERSION);
        assert_eq!(args[8], pins::VITE_PLUS_VERSION);
        assert_eq!(args[10], vite_plus_home_id());
        // The agent lives in its own folder: a runtime version never carries it.
        assert_eq!(args.len(), 12);
        assert!(!args.iter().any(|a| a.contains("orbit-agent")), "{args:?}");
        assert_eq!(
            steps.last(),
            Some(&Step::Link {
                path: "/opt/orbit-runtime/current".into(),
                target: version(),
            })
        );
    }

    #[test]
    fn the_agent_folder_is_apart_from_the_runtime_folders() {
        let s = settings("orbit-omega");
        assert_eq!(s.agent_folder(), "/opt/orbit-omega-agent");
        assert_ne!(s.agent_folder(), root(&s, Flavor::Development));
    }

    fn write_exec(path: &Path, content: &str) {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        fs::write(path, content).unwrap();
        fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
    }

    /// Runs `runtime-build.sh` with stubbed PHP, Composer, Node and vp archives and verifies the
    /// exact runtime layout (`current/bin/{composer,node,npm,npx,vp}`, PHP, and the Vite+ home).
    #[test]
    fn runtime_build_lays_out_php_composer_node_and_vp_in_current_bin() {
        let dir = std::env::temp_dir().join(format!("orbit-rt-build-{}", uuid::Uuid::new_v4()));
        let src = dir.join("src");
        let root = dir.join("opt/orbit-runtime");
        let npm_cache = dir.join("cache/npm");
        fs::create_dir_all(&src).unwrap();

        // Stub static PHP archive (`bin/php`, `bin/frankenphp`).
        let php_src = src.join("php");
        write_exec(&php_src.join("bin/php"), "#!/bin/sh\necho php\n");
        write_exec(
            &php_src.join("bin/frankenphp"),
            "#!/bin/sh\necho frankenphp\n",
        );
        let php_archive = dir.join("php.tar.gz");
        assert!(
            Command::new("tar")
                .args(["-czf"])
                .arg(&php_archive)
                .args(["-C"])
                .arg(&php_src)
                .arg(".")
                .status()
                .unwrap()
                .success()
        );

        // Stub Composer phar.
        let composer = dir.join("composer.phar");
        write_exec(&composer, "#!/bin/sh\necho composer\n");

        // Stub Node archive (`node-v24.22.1-linux-x64/bin/{node,npm,npx}`).
        let node_ver = pins::NODE_VERSION;
        let node_src = src.join("node");
        let node_bin = node_src.join(format!("node-v{node_ver}-linux-x64/bin"));
        write_exec(
            &node_bin.join("node"),
            &format!("#!/bin/sh\necho v{node_ver}\n"),
        );
        // Stub `npm ci --prefix <dir>` populates `<dir>/node_modules/vite-plus` without network.
        write_exec(
            &node_bin.join("npm"),
            r#"#!/bin/sh
set -eu
if [ "$1" = ci ]; then
    prefix=
    while [ $# -gt 0 ]; do
        if [ "$1" = --prefix ]; then prefix=$2; shift 2; continue; fi
        shift
    done
    mkdir -p "$prefix/node_modules/vite-plus"
    printf '{"name":"vite-plus"}\n' > "$prefix/node_modules/vite-plus/package.json"
    exit 0
fi
exit 1
"#,
        );
        write_exec(&node_bin.join("npx"), "#!/bin/sh\necho npx\n");
        let node_archive = dir.join("node.tar.xz");
        assert!(
            Command::new("tar")
                .args(["-cJf"])
                .arg(&node_archive)
                .args(["-C"])
                .arg(&node_src)
                .arg(format!("node-v{node_ver}-linux-x64"))
                .status()
                .unwrap()
                .success()
        );

        // Stub vp-cli archive (`vp`).
        let vp_src = src.join("vp");
        write_exec(
            &vp_src.join("vp"),
            r#"#!/bin/sh
set -eu
case "$1 $2" in
"env default")
    printf '{"defaultNodeVersion":"%s"}\n' "$3" > "$VP_HOME/config.json"
    ;;
"env exec")
    ver=$(sed -n 's/.*"defaultNodeVersion":"\([^"]*\)".*/\1/p' "$VP_HOME/config.json")
    exec "$VP_HOME/js_runtime/node/$ver/bin/$3" "$4"
    ;;
*) echo "vp $*" ;;
esac
"#,
        );
        let vp_archive = dir.join("vp.tar.gz");
        assert!(
            Command::new("tar")
                .args(["-czf"])
                .arg(&vp_archive)
                .args(["-C"])
                .arg(&vp_src)
                .arg("vp")
                .status()
                .unwrap()
                .success()
        );

        let vp_lock = dir.join("vite-plus.lock");
        fs::write(&vp_lock, "{}\n").unwrap();

        let ver = version();
        let home_id = vite_plus_home_id();
        let run = || {
            Command::new("sh")
                .args(["-c", BUILD, "sh"])
                .args([
                    root.to_str().unwrap(),
                    &ver,
                    php_archive.to_str().unwrap(),
                    pins::PHP_VERSION,
                    composer.to_str().unwrap(),
                    node_archive.to_str().unwrap(),
                    node_ver,
                    vp_archive.to_str().unwrap(),
                    pins::VITE_PLUS_VERSION,
                    vp_lock.to_str().unwrap(),
                    &home_id,
                    npm_cache.to_str().unwrap(),
                ])
                .output()
                .unwrap()
        };

        let out = run();
        assert!(
            out.status.success(),
            "stderr: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), "changed");

        // Flip `current` as the Link step does, then verify the exact runtime layout.
        std::os::unix::fs::symlink(&ver, root.join("current")).unwrap();
        let current = root.join("current");
        for bin in ["composer", "node", "npm", "npx", "vp"] {
            let path = current.join("bin").join(bin);
            let meta = fs::metadata(&path).unwrap_or_else(|e| panic!("missing {bin}: {e}"));
            assert!(meta.is_file(), "{bin} must resolve to a regular file");
            assert_ne!(
                meta.permissions().mode() & 0o111,
                0,
                "{bin} must be executable"
            );
        }
        assert!(
            current
                .join(format!("php/{}/bin/php", pins::PHP_VERSION))
                .is_file()
        );
        assert!(
            current
                .join(format!("php/{}/bin/frankenphp", pins::PHP_VERSION))
                .is_file()
        );
        assert_eq!(
            fs::read_link(current.join("bin/vp")).unwrap(),
            Path::new("../vite-plus-home/bin/vp")
        );
        assert_eq!(
            fs::read_link(current.join("bin/node")).unwrap(),
            Path::new(&format!("../node/node-v{node_ver}-linux-x64/bin/node"))
        );
        let vp_home = root.join("vite-plus").join(&home_id);
        assert!(vp_home.join(".complete").is_file());
        assert!(vp_home.join("bin/.vp-setup-complete").is_file());
        assert!(vp_home.join("config.json").is_file());
        assert!(
            vp_home
                .join(format!("js_runtime/node/{node_ver}/bin/node"))
                .is_file()
        );
        assert!(
            vp_home
                .join("node_modules/vite-plus/package.json")
                .is_file()
        );

        // A second run reports unchanged.
        let again = run();
        assert!(
            again.status.success(),
            "stderr: {}",
            String::from_utf8_lossy(&again.stderr)
        );
        assert_eq!(String::from_utf8_lossy(&again.stdout).trim(), "unchanged");

        fs::remove_dir_all(&dir).ok();
    }
}
