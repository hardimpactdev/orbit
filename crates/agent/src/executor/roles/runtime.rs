//! The runtime folder: static PHP (with FrankenPHP), Composer, Phpactor, Node.js and Vite+ (`vp`).
//!
//! Layout:
//! - `<root>/<version>/{php/<php>/bin/{php,frankenphp},composer/composer.phar,phpactor/phpactor.phar,node/node-v<node>-linux-x64/...,vite-plus/vp,vite-plus-home,bin/{composer,node,npm,npx,vp}}`
//! - `<root>/vite-plus/<vp-home-id>` (the read-only Vite+ home that `vite-plus-home` links to)
//! - `<root>/current` pointing at `<version>`
//!
//! Development Instances mount the node's folder read-only at the same path, so `node:converge` gives them a new
//! version by flipping `current`. Production releases never mount it: the release image carries its own copy of the
//! version it was built with ([`super::instances::ImageBuild`]), so a converge never changes the runtime under a release
//! or a retained one.
//!
//! The Vite+ home comes from the pinned `vp` release archive alone: `vp` installs its `vite-plus` package from the
//! `vp-install-lock.yaml` inside that archive, with the pnpm version the binary pins and the pinned Node, and every
//! package is checked against the lock's integrity hash. No host npm and no lock file of our own.
//!
//! A version names its pins, so a new pin builds a new version beside the old one and `current` flips to it.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::os::unix::fs::PermissionsExt as _;
use std::path::Path;

use orbit_host::System;
use serde::Deserialize;
use sha2::{Digest as _, Sha256};

use super::{Owned, Settings, Step, fetch, pins, script};

const BUILD: &str = include_str!("../../../../../node/scripts/runtime-build.sh");

/// Phpactor 2026.11.22.0, installed as a PHAR and run with the pinned PHP.
pub(in crate::executor) const PHPACTOR: pins::Artifact = pins::Artifact {
    url: "https://github.com/phpactor/phpactor/releases/download/2026.11.22.0/phpactor.phar",
    sha256: "1ae84e18348754a94ad28b14d3ec341aded0d2c082be61e155bc33fc42690659",
};

/// Development Instances (`app-dev`) or production releases (`app-prod`). Names the container host's project and pool;
/// both build their runtime from the same folder.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Flavor {
    #[default]
    Development,
    Production,
}

/// `/opt/<prefix>-runtime`.
pub fn root(s: &Settings) -> String {
    format!("/opt/{}-runtime", s.prefix)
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
        PHPACTOR.sha256,
        pins::NODE.sha256,
        pins::VP_CLI.sha256,
    ])
}

/// The Phpactor PHAR inside a development container's read-only runtime mount.
pub(in crate::executor) fn phpactor(s: &Settings) -> String {
    format!("{}/current/phpactor/phpactor.phar", root(s))
}

/// The Vite+ home's folder name under `<root>/vite-plus/`: 12 hex characters of the SHA-256 of the `vp` release (which
/// carries the lock of its `vite-plus` package) and the Node release.
pub fn vite_plus_home_id() -> String {
    short_digest(&[pins::VP_CLI.sha256, pins::NODE.sha256])
}

/// `<root>/vite-plus/<vp-home-id>`, the read-only Vite+ home of the current version.
pub fn vite_plus_home(s: &Settings) -> String {
    format!("{}/vite-plus/{}", root(s), vite_plus_home_id())
}

fn cache(s: &Settings) -> String {
    format!("{}/runtime-parts", s.cache())
}

fn cached(s: &Settings, sha256: &str) -> String {
    format!("{}/{sha256}", cache(s))
}

pub fn install(s: &Settings) -> Vec<Step> {
    let root = root(s);
    let php = cached(s, pins::STATIC_PHP.sha256);
    let composer = cached(s, pins::COMPOSER.sha256);
    let node = cached(s, pins::NODE.sha256);
    let vp_cli = cached(s, pins::VP_CLI.sha256);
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
                vite_plus_home_id(),
            ],
        ),
        fetch(
            &PHPACTOR,
            format!("{root}/{}/phpactor/phpactor.phar", version()),
        ),
        Step::RuntimeCheck {
            version_dir: format!("{root}/{}", version()),
        },
        Step::Link {
            path: format!("{root}/current"),
            target: version(),
        },
    ]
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

/// Checks the built PHP layout and required modules before the runtime is switched.
pub(super) fn verify_tree(dir: &Path, system: &impl System) -> Result<(), String> {
    let build: PhpBuild = serde_json::from_str(PHP_DEFINITION)
        .map_err(|error| format!("static PHP definition: {error}"))?;
    let release = build
        .versions
        .get(pins::PHP_VERSION)
        .ok_or("runtime PHP pin has no static PHP definition")?;
    let php_root = dir.join("php").join(pins::PHP_VERSION);
    let php = php_root.join("bin/php");
    check_regular(&php, RuntimeFile::Executable)?;
    check_regular(&php_root.join("bin/frankenphp"), RuntimeFile::Executable)?;
    check_regular(&dir.join("composer/composer.phar"), RuntimeFile::Executable)?;
    check_regular(&dir.join("phpactor/phpactor.phar"), RuntimeFile::Data)?;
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

#[cfg(test)]
mod tests {
    use std::fs;
    use std::os::unix::fs::PermissionsExt;
    use std::path::Path;
    use std::process::Command;

    use super::*;
    use crate::executor::roles::tests::settings;

    #[test]
    fn one_runtime_folder_follows_orbit_names() {
        let s = settings("orbit-omega");
        assert_eq!(root(&s), "/opt/orbit-omega-runtime");
        assert_eq!(
            vite_plus_home(&s),
            format!("/opt/orbit-omega-runtime/vite-plus/{}", vite_plus_home_id())
        );
    }

    /// The Vite+ home follows the `vp` release and Node alone: no lock file of our own goes into it.
    #[test]
    fn the_vite_plus_home_follows_the_vp_release_and_node() {
        assert_eq!(
            vite_plus_home_id(),
            short_digest(&[pins::VP_CLI.sha256, pins::NODE.sha256])
        );
        assert!(!BUILD.contains("npm ci"), "the build must not run npm");
        assert!(
            !BUILD.contains("package-lock"),
            "the build must not read a lock of ours"
        );
    }

    #[test]
    fn install_fetches_php_composer_node_vp_and_phpactor_then_flips_current() {
        let s = settings("orbit");
        let steps = install(&s);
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
                Step::Fetch { url, .. } => Some(url.as_str()),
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
                PHPACTOR.url,
            ]
        );
        assert!(
            !steps.iter().any(|st| matches!(st, Step::File { .. })),
            "no vendored file goes onto the node"
        );
        let Some(Step::Script { name, args, .. }) = steps.get(steps.len() - 4) else {
            panic!("{steps:?}")
        };
        assert_eq!(*name, "runtime-build");
        assert_eq!(args[0], "/opt/orbit-runtime");
        assert_eq!(args[1], version());
        assert_eq!(args[3], pins::PHP_VERSION);
        assert_eq!(args[6], pins::NODE_VERSION);
        assert_eq!(args[8], pins::VITE_PLUS_VERSION);
        assert_eq!(args[9], vite_plus_home_id());
        // The agent lives in its own folder: a runtime version never carries it.
        assert_eq!(args.len(), 10);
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
    fn phpactor_is_verified_in_the_runtime_version_before_it_becomes_current() {
        let s = settings("orbit");
        let steps = super::super::app_dev::install(&s);
        let install = steps.iter().position(|step| {
            matches!(step, Step::Fetch { url, sha256, dest }
                if url.ends_with("/2026.11.22.0/phpactor.phar")
                    && sha256 == "1ae84e18348754a94ad28b14d3ec341aded0d2c082be61e155bc33fc42690659"
                    && dest == &format!("/opt/orbit-runtime/{}/phpactor/phpactor.phar", version()))
        });
        let publish = steps.iter().position(|step| {
            matches!(step, Step::Link { path, target }
                if path == "/opt/orbit-runtime/current" && target == &version())
        });
        assert!(
            install
                .zip(publish)
                .is_some_and(|(install, publish)| install < publish)
        );
        assert_eq!(
            phpactor(&s),
            "/opt/orbit-runtime/current/phpactor/phpactor.phar"
        );
    }

    #[test]
    fn the_agent_folder_is_apart_from_the_runtime_folder() {
        let s = settings("orbit-omega");
        assert_eq!(s.agent_folder(), "/opt/orbit-omega-agent");
        assert_ne!(s.agent_folder(), root(&s));
    }

    fn write_exec(path: &Path, content: &str) {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        fs::write(path, content).unwrap();
        fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
    }

    #[test]
    fn a_runtime_with_missing_php_modules_cannot_be_published() {
        struct BrokenPhp;
        impl System for BrokenPhp {
            fn exec(
                &self,
                _: u32,
                argv: &[String],
                _: Option<&[u8]>,
            ) -> Result<orbit_host::Exit, String> {
                assert_eq!(&argv[1..], ["-n", "-m"]);
                Ok(orbit_host::Exit {
                    code: Some(0),
                    stdout: b"[PHP Modules]\nCore\nmbstring\n".to_vec(),
                    stderr: Vec::new(),
                })
            }
            fn change(&self, _: u32, _: &[String]) -> Result<String, String> {
                panic!("runtime verification must not change host state")
            }
            fn run_clean(&self, _: std::time::Duration, _: &[String]) -> Result<String, String> {
                panic!("unexpected runtime verification command")
            }
        }

        let dir = tempfile::tempdir().unwrap();
        for path in [
            format!("php/{}/bin/php", pins::PHP_VERSION),
            format!("php/{}/bin/frankenphp", pins::PHP_VERSION),
            "composer/composer.phar".into(),
            "phpactor/phpactor.phar".into(),
        ] {
            let path = dir.path().join(path);
            write_exec(&path, "fixture");
        }
        let error = verify_tree(dir.path(), &BrokenPhp).unwrap_err();
        assert!(
            error.starts_with("runtime PHP static module mismatch"),
            "{error}"
        );
        assert!(error.contains("pdo_pgsql"));
    }

    #[test]
    fn pinned_static_php_url_matches_definition() {
        let build: PhpBuild = serde_json::from_str(PHP_DEFINITION).unwrap();
        let release = build.versions.get(pins::PHP_VERSION).unwrap();
        assert_eq!(pins::STATIC_PHP.url, release.url);
    }

    fn tar(args: &[&str], archive: &Path, dir: &Path, member: &str) {
        assert!(
            Command::new("tar")
                .args(args)
                .arg(archive)
                .arg("-C")
                .arg(dir)
                .arg(member)
                .status()
                .unwrap()
                .success()
        );
    }

    /// Runs `runtime-build.sh` with stubbed PHP, Composer, Node and vp archives. The stub `vp` does what `vp`'s own
    /// setup does (installs `vite-plus` into `<home>/<version>` and links `bin/vp`), and records the Node version it
    /// was asked to install with and its `HOME`. The stub `npm` fails, so any npm use fails the build.
    #[test]
    fn runtime_build_sets_up_vite_plus_with_vp_alone() {
        let dir = std::env::temp_dir().join(format!("orbit-rt-build-{}", uuid::Uuid::new_v4()));
        let src = dir.join("src");
        let root = dir.join("opt/orbit-runtime");
        let record = dir.join("vp-setup");
        fs::create_dir_all(&src).unwrap();

        let php_src = src.join("php");
        write_exec(&php_src.join("bin/php"), "#!/bin/sh\necho php\n");
        write_exec(
            &php_src.join("bin/frankenphp"),
            "#!/bin/sh\necho frankenphp\n",
        );
        let php_archive = dir.join("php.tar.gz");
        tar(&["-czf"], &php_archive, &php_src, ".");

        let composer = dir.join("composer.phar");
        write_exec(&composer, "#!/bin/sh\necho composer\n");

        let node_ver = pins::NODE_VERSION;
        let node_src = src.join("node");
        let node_bin = node_src.join(format!("node-v{node_ver}-linux-x64/bin"));
        write_exec(
            &node_bin.join("node"),
            &format!("#!/bin/sh\necho v{node_ver}\n"),
        );
        write_exec(&node_bin.join("npm"), "#!/bin/sh\nexit 1\n");
        write_exec(&node_bin.join("npx"), "#!/bin/sh\nexit 1\n");
        let node_archive = dir.join("node.tar.xz");
        tar(
            &["-cJf"],
            &node_archive,
            &node_src,
            &format!("node-v{node_ver}-linux-x64"),
        );

        let vp_ver = pins::VITE_PLUS_VERSION;
        let vp_src = src.join("vp");
        write_exec(
            &vp_src.join("vp"),
            &format!(
                r#"#!/bin/sh
set -eu
if [ -n "${{VP_SELF_SETUP_SHELL:-}}" ]; then
    printf '%s %s %s\n' "$VP_SETUP_NODE_VERSION" "$HOME" "${{VP_SELF_SETUP_NO_MODIFY_PATH:-}}" > {record}
    mkdir -p "$VP_HOME/{vp_ver}/bin" "$VP_HOME/{vp_ver}/node_modules/vite-plus" "$VP_HOME/bin"
    cp "$0" "$VP_HOME/{vp_ver}/bin/vp"
    : > "$VP_HOME/{vp_ver}/bin/.vp-setup-complete"
    printf '{{"name":"vite-plus"}}\n' > "$VP_HOME/{vp_ver}/node_modules/vite-plus/package.json"
    ln -s {vp_ver} "$VP_HOME/current"
    ln -s "$VP_HOME/current/bin/vp" "$VP_HOME/bin/vp"
    exit 0
fi
case "$1 $2" in
"env default")
    printf '{{"defaultNodeVersion":"%s"}}\n' "$3" > "$VP_HOME/config.json"
    ;;
"env exec")
    ver=$(sed -n 's/.*"defaultNodeVersion":"\([^"]*\)".*/\1/p' "$VP_HOME/config.json")
    exec "$VP_HOME/js_runtime/node/$ver/bin/$3" "$4"
    ;;
*) echo "vp $*" ;;
esac
"#,
                record = record.display()
            ),
        );
        let vp_archive = dir.join("vp.tar.gz");
        tar(&["-czf"], &vp_archive, &vp_src, "vp");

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
                    vp_ver,
                    &home_id,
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

        // vp's setup ran with the pinned Node, without touching the shell profile, in a scratch HOME it removed.
        let recorded = fs::read_to_string(&record).unwrap();
        let fields: Vec<&str> = recorded.split_whitespace().collect();
        assert_eq!(fields[0], node_ver);
        assert_eq!(fields[2], "1");
        assert!(!Path::new(fields[1]).exists(), "scratch HOME stays");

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
                .join(format!("php/{}/bin/frankenphp", pins::PHP_VERSION))
                .is_file()
        );
        assert_eq!(
            fs::read_link(current.join("bin/vp")).unwrap(),
            Path::new("../vite-plus-home/bin/vp")
        );
        let vp_home = root.join("vite-plus").join(&home_id);
        assert!(vp_home.join(".complete").is_file());
        assert!(
            vp_home
                .join(format!("{vp_ver}/node_modules/vite-plus/package.json"))
                .is_file()
        );
        assert!(
            vp_home
                .join(format!("js_runtime/node/{node_ver}/bin/node"))
                .is_file()
        );
        assert!(
            fs::read_to_string(vp_home.join("config.json"))
                .unwrap()
                .contains(node_ver)
        );

        // A second run reports unchanged.
        let again = run();
        assert!(again.status.success());
        assert_eq!(String::from_utf8_lossy(&again.stdout).trim(), "unchanged");

        fs::remove_dir_all(&dir).ok();
    }
}
