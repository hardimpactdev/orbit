use std::fs;
use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::{Path, PathBuf};
use std::process::Command;

use super::*;
use crate::executor::roles::tests::settings;
use orbit_proto::nats::NATS_SERVER_VERSION;

fn with_runtimes(prefix: &str, php: &[&str], bun: &[&str]) -> Settings {
    let mut s = settings(prefix);
    s.runtimes = Some(NodeRuntimes {
        php: php.iter().map(|m| (*m).to_owned()).collect(),
        bun: bun.iter().map(|m| (*m).to_owned()).collect(),
    });
    s
}

fn links(steps: &[Step]) -> BTreeMap<&str, &str> {
    steps
        .iter()
        .filter_map(|st| match st {
            Step::Link { path, target } => Some((path.as_str(), target.as_str())),
            _ => None,
        })
        .collect()
}

#[test]
fn one_runtime_folder_follows_orbit_names() {
    let s = settings("orbit-alt");
    assert_eq!(root(&s), "/opt/orbit-alt-runtime");
    assert_eq!(vite_plus_home(&s), "/opt/orbit-alt-runtime/vite-plus-home");
    assert_eq!(
        php_bin(&root(&s), "8.5"),
        "/opt/orbit-alt-runtime/php/8.5/bin"
    );
    assert_eq!(
        phpactor(&s),
        "/opt/orbit-alt-runtime/phpactor/current/phpactor.phar"
    );
    let one = view(["8.5"], "24.24.0");
    assert!(super::super::is_lower_hex_12(&one));
    // A view names what it holds: another served PHP minor or Node release is another view.
    assert_ne!(one, view(["8.5", "8.6"], "24.24.0"));
    assert_ne!(one, view(["8.5"], "24.25.0"));
    assert!(super::super::is_lower_hex_12(&vite_plus_home_id()));
}

/// The Vite+ home follows the `vp` release and Node alone: no lock file of our own goes into it, and it is built from
/// the shared Node and `vp` after both are in place.
#[test]
fn the_vite_plus_home_follows_the_vp_release_and_node() {
    assert_eq!(
        vite_plus_home_id(),
        short_digest(&[pins::VP_CLI.sha256, pins::NODE.sha256])
    );
    let steps = install(&settings("orbit"));
    let tools: Vec<&Tool> = steps
        .iter()
        .filter_map(|st| match st {
            Step::RuntimeTool(tool) => Some(tool),
            _ => None,
        })
        .collect();
    let r = "/opt/orbit-runtime".to_owned();
    let cached = |pin| Download::pinned("/var/cache/orbit/runtime-parts", pin);
    assert_eq!(
        tools,
        [
            &Tool::Composer {
                root: r.clone(),
                version: pins::COMPOSER_VERSION.into(),
                phar: cached(&pins::COMPOSER),
            },
            &Tool::Node {
                root: r.clone(),
                version: pins::NODE_VERSION.into(),
                arch: LinuxArchitecture::X86_64,
                archive: cached(&pins::NODE),
            },
            &Tool::Vp {
                root: r.clone(),
                version: pins::VITE_PLUS_VERSION.into(),
                archive: cached(&pins::VP_CLI),
            },
            &Tool::ViteHome {
                root: r,
                id: vite_plus_home_id(),
                node_version: pins::NODE_VERSION.into(),
                arch: LinuxArchitecture::X86_64,
                node_archive: cached(&pins::NODE),
                vp_version: pins::VITE_PLUS_VERSION.into(),
            },
        ]
    );
    // The installers own their inputs. No eager fetch precedes them.
    let at = |pred: &dyn Fn(&Step) -> bool| steps.iter().position(pred).unwrap();
    let first_tool = at(&|st| matches!(st, Step::RuntimeTool(_)));
    assert!(
        !steps
            .iter()
            .any(|st| matches!(st, Step::Fetch { dest, .. } if dest.contains("/runtime-parts/")))
    );
    let first_link = at(&|st| matches!(st, Step::Link { .. }));
    assert!(first_tool + 3 < first_link);
}

#[test]
fn a_node_without_instances_installs_the_default_php_minor_alone() {
    let mut s = settings("orbit");
    s.provider_clis = Some(orbit_proto::provider_cli::ApprovedSet::core());
    let steps = install(&s);
    let php = pins::php(pins::PHP_DEFAULT).unwrap();
    let inputs: Vec<(&str, &str)> = steps
        .iter()
        .filter_map(|st| match st {
            Step::Fetch { url, sha256, .. } => Some((url.as_str(), sha256.as_str())),
            Step::RuntimeTool(tool) => {
                let (_, part) = tool.input();
                Some((part.url.as_str(), part.sha256.as_str()))
            }
            Step::RuntimeAgentCli { archive, .. } => {
                Some((archive.url.as_str(), archive.sha256.as_str()))
            }
            Step::RuntimeRelease { archive, .. } => archive
                .as_ref()
                .map(|archive| (archive.url.as_str(), archive.sha256.as_str())),
            _ => None,
        })
        .collect();
    for darwin in [
        pins::CLAUDE_CODE_DARWIN_ARM64,
        pins::CODEX_DARWIN_ARM64,
        pins::AGY_DARWIN_ARM64,
        pins::GROK_DARWIN_ARM64,
    ] {
        assert!(
            !inputs
                .iter()
                .any(|&(url, sha)| url == darwin.url || sha == darwin.sha256)
        );
    }
    assert_eq!(
        inputs.iter().map(|&(url, _)| url).collect::<Vec<_>>(),
        [
            pins::COMPOSER.url,
            pins::NODE.url,
            pins::VP_CLI.url,
            pins::NODE.url, // Vite+ also consumes the Node archive.
            PHPACTOR.url,
            pins::CLAUDE_CODE.url,
            pins::CODEX.url,
            pins::AGY.url,
            pins::GROK.url,
            php.artifact.url,
        ]
    );
    // Every download is installed by a typed step, in plan order: the shared tools, the agent CLIs, then each served
    // release.
    let installers: Vec<String> = steps
        .iter()
        .filter(|st| {
            matches!(
                st,
                Step::RuntimeTool(_) | Step::RuntimeAgentCli { .. } | Step::RuntimeRelease { .. }
            )
        })
        .map(super::super::runner::describe)
        .collect();
    assert_eq!(
        installers,
        [
            format!("runtime composer {}", pins::COMPOSER_VERSION),
            format!("runtime node {}", pins::NODE_VERSION),
            format!("runtime vp {}", pins::VITE_PLUS_VERSION),
            format!("runtime vite-plus home {}", vite_plus_home_id()),
            format!("runtime claude {}", pins::CLAUDE_CODE_VERSION),
            format!("runtime codex {}", pins::CODEX_VERSION),
            format!("runtime agy {}", pins::AGY_VERSION),
            format!("runtime grok {}", pins::GROK_VERSION),
            format!("runtime php {}", php.version),
        ]
    );
    let releases: Vec<(Language, &str)> = steps
        .iter()
        .filter_map(|st| match st {
            Step::RuntimeRelease {
                language, version, ..
            } => Some((*language, version.as_str())),
            _ => None,
        })
        .collect();
    assert_eq!(releases, [(Language::Php, php.version)]);
    // All four agent CLIs install in Rust, each before the links that name it, and the plan stays deterministic.
    let position = |wanted: &dyn Fn(&Step) -> bool| steps.iter().position(wanted).unwrap();
    for (cli, version) in [
        (AgentCli::Claude, pins::CLAUDE_CODE_VERSION),
        (AgentCli::Codex, pins::CODEX_VERSION),
        (AgentCli::Agy, pins::AGY_VERSION),
        (AgentCli::Grok, pins::GROK_VERSION),
    ] {
        let unpack = position(&|st| {
            matches!(st, Step::RuntimeAgentCli { cli: c, root, version: v, archive, .. }
                if *c == cli && root == "/opt/orbit-runtime" && v == version
                    && archive.dest.starts_with("/var/cache/orbit/runtime-parts/"))
        });
        let current = format!("/opt/orbit-runtime/{}/current", cli.folder());
        let link = position(&|st| matches!(st, Step::Link { path, .. } if *path == current));
        assert!(unpack < link, "{cli:?} unpacks before its link flips");
    }
    assert_eq!(
        super::super::check::plan_digest(&steps),
        super::super::check::plan_digest(&install(&s))
    );
    let links = links(&steps);
    let r = "/opt/orbit-runtime";
    assert_eq!(
        links[format!("{r}/php/{}", php.minor).as_str()],
        php.version
    );
    assert_eq!(links[format!("{r}/node/current").as_str()], node_minor());
    assert_eq!(
        links[format!("{r}/composer/current").as_str()],
        pins::COMPOSER_VERSION
    );
    assert_eq!(
        links[format!("{r}/bin/vp").as_str()],
        "../vite-plus-home/bin/vp"
    );
    assert_eq!(
        links[format!("{r}/bin/node").as_str()],
        "../node/current/bin/node"
    );
    // Conn finds Claude Code on the PATH every container's `current/bin` and `bin` give it.
    assert_eq!(
        links[format!("{r}/claude/current").as_str()],
        pins::CLAUDE_CODE_VERSION
    );
    assert_eq!(
        links[format!("{r}/bin/claude").as_str()],
        "../claude/current/claude"
    );
    // Conn finds Codex on the PATH every container's `current/bin` and `bin` give it.
    assert_eq!(
        links[format!("{r}/codex/current").as_str()],
        pins::CODEX_VERSION
    );
    assert_eq!(
        links[format!("{r}/bin/codex").as_str()],
        "../codex/current/bin/codex"
    );
    // Conn finds Antigravity (`agy`) on the PATH every container's `current/bin` and `bin` give it.
    assert_eq!(
        links[format!("{r}/agy/current").as_str()],
        pins::AGY_VERSION
    );
    assert_eq!(links[format!("{r}/bin/agy").as_str()], "../agy/current/agy");
    // Conn finds Grok Unified on the PATH every container's `current/bin` and `bin` give it.
    assert_eq!(
        links[format!("{r}/grok/current").as_str()],
        pins::GROK_VERSION
    );
    assert_eq!(
        links[format!("{r}/bin/grok").as_str()],
        "../grok/current/grok"
    );
    // The earlier layout's paths resolve through the view `current` points at.
    let view = Layout::of(&NodeRuntimes::default()).view;
    assert_eq!(links[format!("{r}/current").as_str()], view.as_str());
    assert_eq!(
        links[format!("{r}/{view}/node/node-v{}-linux-x64", pins::NODE_VERSION).as_str()],
        format!("../../node/{}", pins::NODE_VERSION)
    );
    assert_eq!(
        links[format!("{r}/{view}/vite-plus/vp").as_str()],
        "../../vp/current/vp"
    );
    // Every served PHP minor is in the view, not only the default.
    let php_links: Vec<&str> = links
        .keys()
        .filter(|p| p.starts_with(&format!("{r}/{view}/php/")))
        .copied()
        .collect();
    assert_eq!(
        php_links.len(),
        Layout::of(&NodeRuntimes::default()).php.len()
    );
    assert_eq!(
        links[format!("{r}/{view}/php/{}", pins::PHP_DEFAULT).as_str()],
        format!("../../php/{}", pins::PHP_DEFAULT)
    );
    assert_eq!(links[format!("{r}/{view}/bin").as_str()], "../bin");
    assert_eq!(
        links[format!("{r}/{view}/vite-plus-home").as_str()],
        "../vite-plus-home"
    );
    assert!(!links.keys().any(|p| p.contains("/bun/")));
    assert!(steps.contains(&Step::Remove {
        path: format!("{r}/bin/bun")
    }));
    assert_eq!(
        steps.last(),
        Some(&Step::RuntimePrune {
            root: r.into(),
            keep: Box::new(
                Layout::of(&NodeRuntimes::default()).with_providers(s.provider_clis.as_ref())
            ),
        })
    );
    assert!(
        !steps.iter().any(|st| matches!(st, Step::File { .. })),
        "no vendored file goes onto the node"
    );
}

#[test]
fn each_served_minor_is_unpacked_and_checked_before_its_link_flips() {
    let bun = pins::bun(pins::BUN_DEFAULT).unwrap();
    let php = pins::php(pins::PHP_DEFAULT).unwrap();
    let s = with_runtimes("orbit", &[php.minor], &[bun.minor]);
    let steps = install(&s);
    let at = |pred: &dyn Fn(&Step) -> bool| steps.iter().position(pred).unwrap();
    let release = |language: Language, version: &str| {
        at(&|st| {
            matches!(st, Step::RuntimeRelease { language: l, root, minor: _, version: v, arch: LinuxArchitecture::X86_64, archive: Some(archive) }
                if *l == language && root == "/opt/orbit-runtime" && v == version
                    && archive.dest.ends_with(if language == Language::Php { php.artifact.sha256 } else { bun.artifact.sha256 }))
        })
    };
    let unpack = release(Language::Php, php.version);
    assert!(matches!(&steps[unpack], Step::RuntimeRelease { minor, .. } if minor == php.minor));
    let flip = at(&|st| {
        matches!(st, Step::Link { path, target }
            if path == &format!("/opt/orbit-runtime/php/{}", php.minor) && target == php.version)
    });
    assert!(unpack < flip);
    let bun_unpack = release(Language::Bun, bun.version);
    let bun_flip = at(&|st| {
        matches!(st, Step::Link { path, target }
            if path == &format!("/opt/orbit-runtime/bun/{}", bun.minor) && target == bun.version)
    });
    assert!(flip < bun_unpack && bun_unpack < bun_flip);
    let links = links(&steps);
    assert_eq!(
        links["/opt/orbit-runtime/bin/bunx"],
        format!("../bun/{}/bin/bunx", bun.minor)
    );
    let Some(Step::RuntimePrune { keep, .. }) = steps.last() else {
        panic!("{steps:?}")
    };
    assert_eq!(keep.bun[bun.minor], bun.version);
    assert_eq!(keep.php[php.minor], php.version);
    // A minor without a pin plans nothing: the converge that sent it was refused.
    let unknown = with_runtimes("orbit", &[php.minor, "7.0"], &[]);
    assert!(!format!("{:?}", install(&unknown)).contains("php/7.0"));
}

#[test]
fn the_agent_folder_is_apart_from_the_runtime_folder() {
    let s = settings("orbit-alt");
    assert_eq!(s.agent_folder(), "/opt/orbit-alt-agent");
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
fn a_php_build_with_missing_modules_cannot_be_linked() {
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
    for path in ["bin/php", "bin/frankenphp"] {
        write_exec(&dir.path().join(path), "fixture");
    }
    let error = verify_php(dir.path(), pins::PHP_DEFAULT, &BrokenPhp).unwrap_err();
    assert!(
        error.starts_with("runtime PHP static module mismatch"),
        "{error}"
    );
    assert!(error.contains("pdo_pgsql"));
    assert!(verify_php(dir.path(), "7.0", &BrokenPhp).is_err());
}

#[test]
fn every_pinned_php_minor_matches_the_static_php_definition() {
    let build: PhpBuild = serde_json::from_str(PHP_DEFINITION).unwrap();
    for minor in pins::PHP_MINORS {
        let release = build.versions.get(minor.minor).unwrap();
        assert_eq!(minor.artifact.url, release.url);
        assert_eq!(minor.version, release.php_version);
    }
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

/// The environment variables `vp` may see: the ones the step sets, and those `sh` adds itself.
const VP_ENV: [&str; 16] = [
    "PATH",
    "HOME",
    "TMPDIR",
    "VP_HOME",
    "VP_NO_UPDATE_CHECK",
    "CI",
    "VP_SETUP_NODE_VERSION",
    "VP_SELF_SETUP_NO_MODIFY_PATH",
    "VP_SELF_SETUP_SHELL",
    "HTTPS_PROXY",
    "https_proxy",
    "HTTP_PROXY",
    "http_proxy",
    "PWD",
    "SHLVL",
    "_",
];

/// A Node.js release `.tar.xz` named by `name` whose `node` prints `prints`, with `npm` and `npx` linked into `lib` as
/// the real release has them. `build` changes the unpacked tree before it is packed.
fn node_archive(
    dir: &Path,
    name: &str,
    version: &str,
    prints: &str,
    build: &dyn Fn(&Path),
) -> PathBuf {
    let src = dir.join(format!("{name}.src"));
    let top = format!("node-v{version}-linux-x64");
    let release = src.join(&top);
    write_exec(
        &release.join("bin/node"),
        &format!("#!/bin/sh\necho {prints}\n"),
    );
    for (bin, script) in [("npm", "npm-cli.js"), ("npx", "npx-cli.js")] {
        write_exec(
            &release.join("lib/node_modules/npm/bin").join(script),
            "#!/bin/sh\nexit 1\n",
        );
        symlink(
            format!("../lib/node_modules/npm/bin/{script}"),
            release.join("bin").join(bin),
        )
        .unwrap();
    }
    build(&src);
    let archive = dir.join(name);
    let names: Vec<String> = names(&src);
    let names: Vec<&str> = names.iter().map(String::as_str).collect();
    assert!(
        Command::new("tar")
            .arg("-cJf")
            .arg(&archive)
            .arg("-C")
            .arg(&src)
            .args(names)
            .status()
            .unwrap()
            .success()
    );
    archive
}

/// A `vp` release `.tar.gz` whose stub `vp` does what `vp`'s own setup does: installs `vite-plus` into
/// `<home>/<version>`, links `bin/vp` by the home's own path, and records its environment at `record`. While `fail`
/// exists the setup fails; while `pkg` exists the installed `vite-plus` reports the version it holds.
fn vp_archive(
    dir: &Path,
    name: &str,
    version: &str,
    record: &Path,
    fail: &Path,
    pkg: &Path,
) -> PathBuf {
    let src = dir.join(format!("{name}.src"));
    write_exec(
        &src.join("vp"),
        &format!(
            r#"#!/bin/sh
set -eu
if [ -n "${{VP_SELF_SETUP_SHELL:-}}" ]; then
    env > {record}
    if [ -e {fail} ]; then echo "setup broke" >&2; exit 3; fi
    pkg={version}
    if [ -e {pkg} ]; then pkg=$(cat {pkg}); fi
    mkdir -p "$VP_HOME/{version}/bin" "$VP_HOME/{version}/node_modules/vite-plus" "$VP_HOME/bin" "$HOME/.cache"
    cp "$0" "$VP_HOME/{version}/bin/vp"
    printf '{{"name":"vite-plus","version":"%s"}}\n' "$pkg" > "$VP_HOME/{version}/node_modules/vite-plus/package.json"
    ln -s {version} "$VP_HOME/current"
    ln -s "$VP_HOME/current/bin/vp" "$VP_HOME/bin/vp"
    echo "Vite+ setup complete."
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
            record = record.display(),
            fail = fail.display(),
            pkg = pkg.display(),
        ),
    );
    fs::write(src.join("vp-install-lock.yaml"), "lockfileVersion: 1\n").unwrap();
    let archive = dir.join(name);
    tar(&["-czf"], &archive, &src, ".");
    archive
}

pub(super) fn fixture_download(path: &Path) -> Download {
    Download {
        url: "file:///offline".into(),
        sha256: orbit_agent_tools::agent_install::runtime::sha256_file(path).unwrap_or_default(),
        dest: path.display().to_string(),
    }
}

/// The four shared-tool steps of a plan for these pins, then a step that stands in for the link flips after them.
fn tool_steps(
    root: &Path,
    composer: (&str, &Path),
    node: (&str, &Path),
    vp: (&str, &Path),
    home_id: &str,
    later: &Path,
) -> Vec<Step> {
    let r = root.to_str().unwrap().to_owned();
    let path = |p: &Path| p.to_str().unwrap().to_owned();
    vec![
        Step::RuntimeTool(Tool::Composer {
            root: r.clone(),
            version: composer.0.into(),
            phar: fixture_download(composer.1),
        }),
        Step::RuntimeTool(Tool::Node {
            root: r.clone(),
            version: node.0.into(),
            arch: LinuxArchitecture::X86_64,
            archive: fixture_download(node.1),
        }),
        Step::RuntimeTool(Tool::Vp {
            root: r.clone(),
            version: vp.0.into(),
            archive: fixture_download(vp.1),
        }),
        Step::RuntimeTool(Tool::ViteHome {
            root: r,
            id: home_id.into(),
            node_version: node.0.into(),
            arch: LinuxArchitecture::X86_64,
            node_archive: fixture_download(node.1),
            vp_version: vp.0.into(),
        }),
        Step::Remove { path: path(later) },
    ]
}

fn changed_steps(report: &[serde_json::Value]) -> Vec<bool> {
    report
        .iter()
        .map(|s| s["changed"].as_bool().unwrap())
        .collect()
}

/// What the last setup saw: only the step's own environment, and a scratch home it no longer finds.
fn assert_isolated_setup(record: &Path, home: &Path, node_version: &str) {
    let env = fs::read_to_string(record).unwrap();
    let mut seen = BTreeMap::new();
    for line in env.lines() {
        let (name, value) = line.split_once('=').unwrap();
        assert!(VP_ENV.contains(&name), "vp saw {name}");
        seen.insert(name.to_owned(), value.to_owned());
    }
    assert_eq!(seen["VP_HOME"], home.to_str().unwrap());
    assert_eq!(seen["VP_SETUP_NODE_VERSION"], node_version);
    assert_eq!(seen["VP_SELF_SETUP_NO_MODIFY_PATH"], "1");
    assert_eq!(seen["PATH"], "/usr/bin:/bin");
    assert!(
        !Path::new(&seen["HOME"]).exists(),
        "the scratch HOME is removed"
    );
    fs::remove_file(record).unwrap();
}

/// Composer, Node.js, `vp` and the Vite+ home through the runner, as a converge runs them: a fresh build that keeps one
/// unpacked Node, a repeat that runs nothing, a retry after an interrupted run, refusals of a wrong, incomplete or
/// malformed download and of a failing or wrong setup that stop the run before the links flip and leave the live
/// tools as they were, a retry once the failure clears, and an upgrade beside the live tools.
#[test]
fn fresh_node_seeds_vite_without_a_second_unpack_and_setup_cannot_write_through() {
    let _serial = stub_runs();
    let dir = tempfile::tempdir().unwrap();
    let dir = dir.path();
    let root = dir.join("runtime");
    let node = node_archive(dir, "node.tar.xz", "24.24.0", "v24.24.0", &|_| {});
    let vp = vp_archive(
        dir,
        "vp.tgz",
        "1.10.0",
        &dir.join("record"),
        &dir.join("fail"),
        &dir.join("pkg"),
    );
    let steps = tool_steps(
        &root,
        ("unused", dir),
        ("24.24.0", &node),
        ("1.10.0", &vp),
        "aaaaaaaaaaaa",
        dir,
    );
    let mut fresh = None;
    for step in &steps[1..4] {
        let Step::RuntimeTool(tool) = step else {
            unreachable!()
        };
        assert_eq!(install_in_batch(tool, &mut fresh), Ok(true));
        if matches!(tool, Tool::Node { .. }) {
            fs::remove_file(&node).unwrap();
        }
        if matches!(tool, Tool::Vp { .. }) {
            let vp = root.join("vp/1.10.0/vp");
            let script = fs::read_to_string(&vp).unwrap().replace(
                "    env >",
                r#"    echo private >> "$VP_HOME/js_runtime/node/24.24.0/bin/npm"
    env >"#,
            );
            write_exec(&vp, &script);
        }
    }
    let npm = "bin/npm";
    let shared = root.join("node/24.24.0").join(npm);
    let bundled = root
        .join("vite-plus/aaaaaaaaaaaa/js_runtime/node/24.24.0")
        .join(npm);
    assert!(fs::read_to_string(bundled).unwrap().ends_with("private\n"));
    assert!(!fs::read_to_string(shared).unwrap().contains("private"));
    let mut repeat = None;
    for step in &steps[1..4] {
        let Step::RuntimeTool(tool) = step else {
            unreachable!()
        };
        assert_eq!(install_in_batch(tool, &mut repeat), Ok(false));
    }
    assert!(repeat.is_none());
}

#[test]
fn shared_tools_build_once_keep_one_node_and_leave_the_live_tools_on_failure() {
    let _serial = stub_runs();
    let dir = tempfile::tempdir().unwrap();
    let dir = dir.path();
    let root = dir.join("opt/orbit-runtime");
    let record = dir.join("vp-setup.env");
    let fail = dir.join("vp-fail");
    let pkg = dir.join("vp-pkg");
    let later = dir.join("later-step");
    let composer = dir.join("composer.phar");
    write_exec(&composer, "#!/bin/sh\necho composer\n");
    let none = |_: &Path| {};
    let node = node_archive(dir, "node.tar.xz", "24.24.0", "v24.24.0", &none);
    let vp = vp_archive(dir, "vp.tgz", "1.10.0", &record, &fail, &pkg);
    let steps = tool_steps(
        &root,
        ("2.11.4", &composer),
        ("24.24.0", &node),
        ("1.10.0", &vp),
        "aaaaaaaaaaaa",
        &later,
    );
    let home = root.join("vite-plus/aaaaaaaaaaaa");
    // SAFETY: `geteuid` returns this process's effective user id and cannot fail.
    let me = unsafe { libc::geteuid() };

    // Fresh: every tool builds, under its staging name first.
    fs::write(&later, "").unwrap();
    let report = super::super::runner::run(&steps).unwrap();
    assert_eq!(changed_steps(&report), [true, true, true, true, true]);
    assert_eq!(report[3]["step"], "runtime vite-plus home aaaaaaaaaaaa");
    let phar = root.join("composer/2.11.4/composer.phar");
    assert_eq!(sha256(&phar), sha256(&composer));
    assert_eq!(mode(&phar), 0o755);
    assert_eq!(names(&root.join("composer/2.11.4")), ["composer.phar"]);
    assert_eq!(names(&root.join("node/24.24.0")), ["bin", "lib"]);
    assert_eq!(
        fs::read_link(root.join("node/24.24.0/bin/npm")).unwrap(),
        Path::new("../lib/node_modules/npm/bin/npm-cli.js")
    );
    assert_eq!(
        names(&root.join("vp/1.10.0")),
        ["vp", "vp-install-lock.yaml"]
    );
    for tool in [
        "composer/.2.11.4.stage",
        "node/.24.24.0.stage",
        "vp/.1.10.0.stage",
    ] {
        assert!(!root.join(tool).exists(), "{tool}");
    }
    assert_isolated_setup(&record, &home, "24.24.0");
    assert!(home.join(".complete").is_file());
    assert_eq!(mode(&home.join(".complete")), 0o644);
    assert_eq!(
        package_version_of(&home.join("1.10.0/node_modules/vite-plus/package.json")),
        "1.10.0"
    );
    // The home's bundled Node is the shared unpacked Node, not a second copy, and the home still runs it.
    assert_eq!(
        fs::read_link(home.join("js_runtime/node/24.24.0")).unwrap(),
        Path::new("../../../../node/24.24.0")
    );
    assert!(home.join("js_runtime/node/24.24.0/bin/node").is_file());
    assert_eq!(
        linked_node_versions(&home),
        BTreeSet::from(["24.24.0".to_owned()])
    );
    let mut pending = vec![root.clone()];
    while let Some(path) = pending.pop() {
        assert_eq!(owner(&path), me, "{}", path.display());
        if fs::symlink_metadata(&path).unwrap().is_symlink() {
            continue;
        }
        assert_eq!(
            mode(&path) & 0o022,
            0,
            "{} is writable by its owner alone",
            path.display()
        );
        assert_eq!(
            mode(&path) & 0o444,
            0o444,
            "{} is readable by all",
            path.display()
        );
        if path.is_dir() {
            assert_eq!(mode(&path) & 0o111, 0o111, "{}", path.display());
            pending.extend(fs::read_dir(&path).unwrap().map(|e| e.unwrap().path()));
        }
    }
    symlink("vite-plus/aaaaaaaaaaaa", root.join("vite-plus-home")).unwrap();

    // A full repeat and marker-only repair must work with every input reclaimed.
    for path in [&composer, &node, &vp] {
        fs::rename(path, path.with_extension("saved")).unwrap();
    }
    fs::write(&later, "").unwrap();
    let report = super::super::runner::run(&steps).unwrap();
    assert_eq!(changed_steps(&report), [false, false, false, false, true]);
    assert!(!record.exists(), "a whole home is not set up again");

    // The live home that lost `.complete` gets it back, and only that, without a setup (which would fail now).
    let before = tree(&home);
    fs::remove_file(home.join(".complete")).unwrap();
    fs::write(&fail, "").unwrap();
    fs::write(&later, "").unwrap();
    let report = super::super::runner::run(&steps).unwrap();
    assert_eq!(changed_steps(&report), [false, false, false, true, true]);
    assert_eq!(tree(&home), before);
    assert!(!record.exists(), "no setup ran");
    fs::remove_file(&fail).unwrap();

    for path in [&composer, &node, &vp] {
        fs::rename(path.with_extension("saved"), path).unwrap();
    }

    // Refusals stop the run before the links flip, publish nothing, leave no staging folder and keep the live tools.
    let wrong_node = node_archive(dir, "wrong.tar.xz", "24.25.0", "v24.24.9", &none);
    let no_npx = node_archive(dir, "no-npx.tar.xz", "24.25.0", "v24.25.0", &|src| {
        fs::remove_file(src.join("node-v24.25.0-linux-x64/bin/npx")).unwrap();
    });
    let beside = node_archive(dir, "beside.tar.xz", "24.25.0", "v24.25.0", &|src| {
        fs::create_dir(src.join("extra")).unwrap();
    });
    let corrupt = dir.join("corrupt.tar.xz");
    let mut bytes = fs::read(&node).unwrap();
    let middle = bytes.len() / 2;
    bytes[middle] ^= 0xff;
    fs::write(&corrupt, bytes).unwrap();
    let no_vp = dir.join("no-vp.tgz");
    fs::create_dir_all(dir.join("no-vp.src")).unwrap();
    fs::write(dir.join("no-vp.src/vp-install-lock.yaml"), "").unwrap();
    tar(&["-czf"], &no_vp, &dir.join("no-vp.src"), ".");
    let missing = dir.join("missing.phar");
    let refusals: [(Vec<Step>, &str, &str); 6] = [
        (
            tool_steps(
                &root,
                ("2.11.5", &missing),
                ("24.24.0", &node),
                ("1.10.0", &vp),
                "aaaaaaaaaaaa",
                &later,
            ),
            "invalid download URL",
            "composer/2.11.5",
        ),
        (
            tool_steps(
                &root,
                ("2.11.4", &composer),
                ("24.25.0", &wrong_node),
                ("1.10.0", &vp),
                "bbbbbbbbbbbb",
                &later,
            ),
            "holds Node v24.24.9",
            "node/24.25.0",
        ),
        (
            tool_steps(
                &root,
                ("2.11.4", &composer),
                ("24.25.0", &no_npx),
                ("1.10.0", &vp),
                "bbbbbbbbbbbb",
                &later,
            ),
            "has no executable npx",
            "node/24.25.0",
        ),
        (
            tool_steps(
                &root,
                ("2.11.4", &composer),
                ("24.25.0", &beside),
                ("1.10.0", &vp),
                "bbbbbbbbbbbb",
                &later,
            ),
            "outside node-v24.25.0-linux-x64",
            "node/24.25.0",
        ),
        (
            tool_steps(
                &root,
                ("2.11.4", &composer),
                ("24.25.0", &corrupt),
                ("1.10.0", &vp),
                "bbbbbbbbbbbb",
                &later,
            ),
            "does not unpack",
            "node/24.25.0",
        ),
        (
            tool_steps(
                &root,
                ("2.11.4", &composer),
                ("24.24.0", &node),
                ("1.11.0", &no_vp),
                "bbbbbbbbbbbb",
                &later,
            ),
            "has no executable vp",
            "vp/1.11.0",
        ),
    ];
    let live_home = |why: &str| {
        assert!(root.join("vite-plus-home/.complete").is_file(), "{why}");
        assert!(
            root.join("vite-plus-home/js_runtime/node/24.24.0/bin/node")
                .is_file(),
            "{why}"
        );
        assert!(root.join("node/24.24.0/bin/node").is_file(), "{why}");
    };
    for (steps, why, folder) in &refusals {
        fs::write(&later, "").unwrap();
        let error = super::super::runner::run(steps).unwrap_err();
        assert!(error.contains(why), "{why}: {error}");
        assert!(later.exists(), "{why}: the run stops at the failing step");
        assert!(!root.join(folder).exists(), "{why}");
        let (parent, name) = folder.split_once('/').unwrap();
        assert!(
            !root.join(format!("{parent}/.{name}.stage")).exists(),
            "{why}"
        );
        assert!(!root.join("vite-plus/bbbbbbbbbbbb").exists(), "{why}");
        live_home(why);
    }

    // A setup that fails, or yields another vite-plus, leaves no home; the retry builds it once the failure clears.
    let next = tool_steps(
        &root,
        ("2.11.4", &composer),
        ("24.24.0", &node),
        ("1.10.0", &vp),
        "bbbbbbbbbbbb",
        &later,
    );
    // Node is already installed. A fresh Vite+ home still requires the verified archive.
    let original = fs::read(&node).unwrap();
    fs::write(&node, "corrupt").unwrap();
    let error = super::super::runner::run(&next).unwrap_err();
    assert!(
        error.contains("runtime vite-plus home") && error.contains("invalid download URL"),
        "{error}"
    );
    assert!(!root.join("vite-plus/bbbbbbbbbbbb").exists());
    live_home("bad Node archive");
    fs::write(&node, original).unwrap();
    for (knob, content, why) in [
        (
            &fail,
            "",
            "vp setup exited with exit status: 3: setup broke",
        ),
        (
            &pkg,
            "1.9.0",
            "is not vite-plus 1.10.0 on Node 24.24.0 alone",
        ),
    ] {
        fs::write(knob, content).unwrap();
        fs::write(&later, "").unwrap();
        let error = super::super::runner::run(&next).unwrap_err();
        assert!(error.contains(why), "{error}");
        assert!(later.exists());
        assert!(!root.join("vite-plus/bbbbbbbbbbbb").exists(), "{why}");
        live_home(why);
        fs::remove_file(knob).unwrap();
        let _ = fs::remove_file(&record);
    }
    let report = super::super::runner::run(&next).unwrap();
    assert_eq!(changed_steps(&report), [false, false, false, true, true]);
    assert!(root.join("vite-plus/bbbbbbbbbbbb/.complete").is_file());
    fs::remove_file(&record).unwrap();

    // An upgrade lands beside the live tools, which stay whole until their links flip.
    let node_next = node_archive(dir, "next.tar.xz", "24.25.0", "v24.25.0", &none);
    let vp_next = vp_archive(dir, "vp-next.tgz", "1.11.0", &record, &fail, &pkg);
    fs::write(&later, "").unwrap();
    let report = super::super::runner::run(&tool_steps(
        &root,
        ("2.12.0", &composer),
        ("24.25.0", &node_next),
        ("1.11.0", &vp_next),
        "cccccccccccc",
        &later,
    ))
    .unwrap();
    assert_eq!(changed_steps(&report), [true, true, true, true, true]);
    assert_isolated_setup(&record, &root.join("vite-plus/cccccccccccc"), "24.25.0");
    assert_eq!(
        fs::read_link(root.join("vite-plus/cccccccccccc/js_runtime/node/24.25.0")).unwrap(),
        Path::new("../../../../node/24.25.0")
    );
    for kept in [
        "composer/2.11.4",
        "node/24.24.0",
        "vp/1.10.0",
        "vite-plus/aaaaaaaaaaaa/.complete",
    ] {
        assert!(root.join(kept).exists(), "{kept}");
    }
    live_home("after the upgrade");
}

fn package_version_of(path: &Path) -> String {
    let manifest: serde_json::Value = serde_json::from_slice(&fs::read(path).unwrap()).unwrap();
    manifest["version"].as_str().unwrap().to_owned()
}

fn layout(php: &[(&str, &str)], bun: &[(&str, &str)]) -> Layout {
    let map = |pairs: &[(&str, &str)]| {
        pairs
            .iter()
            .map(|(m, p)| ((*m).to_owned(), (*p).to_owned()))
            .collect()
    };
    Layout {
        php: map(php),
        bun: map(bun),
        node: map(&[("24.24", "24.24.0")]),
        composer: "2.11.4".into(),
        phpactor: "2026.11.22.0".into(),
        vp: "1.10.0".into(),
        providers: BTreeMap::from(
            [
                ("claude", "2.1.337"),
                ("codex", "0.177.1"),
                ("agy", "1.5.30"),
                ("grok", "2.0.21"),
            ]
            .map(|(cli, version)| (cli.to_owned(), version.to_owned())),
        ),
        conn_server: None,
        nats_server: Some("2.15.2".into()),
        actionlint: Some("1.7.12".into()),
        mold: Some("3.0.0".into()),
        cargo_nextest: Some("0.9.154".into()),
        sccache: Some("0.23.0".into()),
        chrome_headless_shell: Some("157.0.8103.78".into()),
        vp_home_id: "11111111111a".into(),
        view: "aaaaaaaaaaa1".into(),
    }
}

fn dirs(root: &Path, paths: &[&str]) {
    for p in paths {
        fs::create_dir_all(root.join(p)).unwrap();
    }
}

#[test]
fn prune_keeps_served_and_used_minors_and_removes_the_rest_without_following_links() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("opt/orbit-runtime");
    let outside = tmp.path().join("outside");
    dirs(
        &root,
        &[
            "php/8.5.13",
            "php/8.5.12",
            "php/8.4.10",
            "php/8.3.1",
            "php/8.2.0",
            "php/.8.6.0.stage",
            "php/notes",
            "bun/1.4.5",
            "bun/1.3.14",
            "node/24.24.0",
            "node/24.23.0",
            "node/22.1.0",
            "composer/2.11.4",
            "composer/2.10.0",
            "phpactor/2026.11.22.0",
            "phpactor/2026.1.1.0",
            "vp/1.10.0",
            "vp/1.9.0",
            "claude/2.1.337",
            "claude/2.1.336",
            "claude/2.1.330",
            "codex/0.177.1",
            "codex/0.176.0",
            "codex/0.175.0",
            "agy/1.5.30",
            "agy/1.5.13",
            "agy/1.5.10",
            "grok/2.0.21",
            "grok/2.0.20",
            "grok/2.0.19",
            "nats-server/2.15.2",
            "nats-server/2.15.1",
            "nats-server/2.14.0",
            "actionlint/1.7.12",
            "actionlint/1.7.11",
            "mold/3.0.0",
            "mold/2.0.0",
            "mold/2.1.0",
            "cargo-nextest/0.9.154",
            "cargo-nextest/0.9.153",
            "cargo-nextest/0.9.152",
            "sccache/0.23.0",
            "sccache/0.22.0",
            "sccache/0.21.0",
            "chrome-headless-shell/157.0.8103.78",
            "chrome-headless-shell/156.0.7999.10",
            "vite-plus/11111111111a",
            "vite-plus/22222222222b",
            "vite-plus/33333333333c",
            "aaaaaaaaaaa1",
            "bbbbbbbbbbb2",
            "ccccccccccc3",
            "custom-notes",
        ],
    );
    fs::create_dir_all(outside.join("keep-me")).unwrap();
    for (path, target) in [
        ("php/8.5", "8.5.13"),
        ("php/8.4", "8.4.10"),
        ("php/8.3", "8.3.1"),
        ("php/7.4", outside.to_str().unwrap()),
        ("php/9.9.99", outside.to_str().unwrap()),
        ("bun/1.4", "1.4.5"),
        ("bun/1.3", "1.3.14"),
        ("node/24.24", "24.24.0"),
        ("node/current", "24.24"),
        ("composer/current", "2.11.4"),
        ("claude/current", "2.1.337"),
        ("codex/current", "0.177.1"),
        ("agy/current", "1.5.30"),
        ("grok/current", "2.0.21"),
        ("nats-server/current", "2.15.2"),
        ("actionlint/current", "1.7.12"),
        ("mold/current", "3.0.0"),
        ("cargo-nextest/current", "0.9.154"),
        ("sccache/current", "0.23.0"),
        ("chrome-headless-shell/current", "157.0.8103.78"),
        ("vite-plus-home", "vite-plus/11111111111a"),
        ("current", "aaaaaaaaaaa1"),
    ] {
        symlink(target, root.join(path)).unwrap();
    }
    // The earlier layout's whole version still in use names its own Vite+ home.
    symlink(
        root.join("vite-plus/22222222222b"),
        root.join("bbbbbbbbbbb2/vite-plus-home"),
    )
    .unwrap();
    // A retained Vite+ home whose bundled Node links to an older shared Node.
    fs::create_dir_all(root.join("vite-plus/22222222222b/js_runtime/node")).unwrap();
    symlink(
        "../../../../node/24.23.0",
        root.join("vite-plus/22222222222b/js_runtime/node/24.23.0"),
    )
    .unwrap();

    let mut refs = RuntimeRefs::default();
    // A container names PHP 8.4 (its PATH); a process runs PHP 8.3.1 by its patch alone; another runs Bun 1.3.14.
    let at = |rel: &str| format!("{}/{rel}", root.display());
    refs.record_path(&root, &at("php/8.4/bin"));
    refs.record_path(&root, &at("php/8.3.1/bin/frankenphp"));
    refs.record_path(&root, &at("bun/1.3.14/bin/bun (deleted)"));
    refs.record_path(&root, &at("bbbbbbbbbbb2/php/8.5/bin/php"));
    // A Conn Server's Claude Code still runs the release it started with.
    refs.record_path(&root, &at("claude/2.1.336/claude"));
    // A Conn Server's Codex still runs the release it started with.
    refs.record_path(&root, &at("codex/0.176.0/codex"));
    // A Conn Server's Antigravity and Grok still run the releases they started with.
    refs.record_path(&root, &at("agy/1.5.13/agy"));
    refs.record_path(&root, &at("grok/2.0.20/grok"));
    // A live NATS test still runs the `nats-server` it started with.
    refs.record_path(&root, &at("nats-server/2.15.1/nats-server"));
    refs.record_path(&root, &at("mold/2.1.0/bin/mold"));
    refs.record_path(&root, &at("cargo-nextest/0.9.152/cargo-nextest"));
    // Its server outlives the build that started it.
    refs.record_path(&root, &at("sccache/0.22.0/sccache"));

    let keep = layout(&[("8.5", "8.5.13")], &[("1.4", "1.4.5")]);
    assert!(prune_runtime_tree(&root, &keep, &refs));

    let present = |p: &str| fs::symlink_metadata(root.join(p)).is_ok();
    for kept in [
        "php/8.5",
        "php/8.5.13",
        "php/8.4",
        "php/8.4.10",
        "php/8.3.1",
        "php/.8.6.0.stage",
        "php/notes",
        "php/9.9.99",
        "bun/1.4",
        "bun/1.4.5",
        "bun/1.3.14",
        "node/24.24",
        "node/24.24.0",
        "node/24.23.0",
        "node/current",
        "composer/2.11.4",
        "composer/current",
        "phpactor/2026.11.22.0",
        "vp/1.10.0",
        "claude/2.1.337",
        "claude/current",
        "claude/2.1.336",
        "codex/0.177.1",
        "codex/current",
        "codex/0.176.0",
        "agy/1.5.30",
        "agy/current",
        "agy/1.5.13",
        "grok/2.0.21",
        "grok/current",
        "grok/2.0.20",
        "nats-server/2.15.2",
        "nats-server/current",
        "nats-server/2.15.1",
        "actionlint/1.7.12",
        "actionlint/current",
        "mold/3.0.0",
        "mold/current",
        "mold/2.1.0",
        "cargo-nextest/0.9.154",
        "cargo-nextest/current",
        "sccache/0.23.0",
        "sccache/current",
        "sccache/0.22.0",
        "cargo-nextest/0.9.152",
        "chrome-headless-shell/157.0.8103.78",
        "chrome-headless-shell/current",
        "vite-plus/11111111111a",
        "vite-plus/22222222222b",
        "aaaaaaaaaaa1",
        "bbbbbbbbbbb2",
        "custom-notes",
        "current",
    ] {
        assert!(present(kept), "{kept} must stay");
    }
    for gone in [
        // A superseded patch nothing points at or runs.
        "php/8.5.12",
        // An unserved minor that only a process's patch still runs: the link goes, the patch stays.
        "php/8.3",
        // An unserved minor and patch nothing uses.
        "php/8.2.0",
        // A minor link pointing outside the folder: the link goes, its target stays.
        "php/7.4",
        "bun/1.3",
        "node/22.1.0",
        "composer/2.10.0",
        "phpactor/2026.1.1.0",
        "vp/1.9.0",
        "claude/2.1.330",
        "codex/0.175.0",
        "agy/1.5.10",
        "grok/2.0.19",
        "nats-server/2.14.0",
        "actionlint/1.7.11",
        "mold/2.0.0",
        "cargo-nextest/0.9.153",
        "sccache/0.21.0",
        "chrome-headless-shell/156.0.7999.10",
        "vite-plus/33333333333c",
        "ccccccccccc3",
    ] {
        assert!(!present(gone), "{gone} must go");
    }
    assert!(outside.join("keep-me").is_dir(), "never follow a link");

    // A second pass is a no-op.
    assert!(!prune_runtime_tree(&root, &keep, &refs));
}

#[test]
fn provider_cli_install_runtime_prune_fails_closed_when_proc_or_incus_inspection_fails() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("opt/orbit-runtime");
    let cache_dir = dir.path().join("runtime-parts");
    dirs(
        &root,
        &["php/8.5.13", "php/8.4.10", "ccccccccccc3", "claude/1.2.3"],
    );
    symlink("8.4.10", root.join("php/8.4")).unwrap();
    fs::create_dir_all(&cache_dir).unwrap();
    fs::write(cache_dir.join("stale"), b"old").unwrap();
    let keep = layout(&[("8.5", "8.5.13")], &[]);
    let untouched = |why: &str| {
        assert!(root.join("claude/1.2.3").is_dir(), "{why}");
        assert!(root.join("php/8.4.10").is_dir(), "{why}");
        assert!(root.join("php/8.4").is_symlink(), "{why}");
        assert!(root.join("ccccccccccc3").is_dir(), "{why}");
        assert!(cache_dir.join("stale").is_file(), "{why}");
    };

    // 1. Unreadable/missing `/proc` skips pruning completely.
    let missing_proc = dir.path().join("no-proc");
    let absent_socket = dir.path().join("no-incus.sock");
    let no_incus = dir.path().join("no-incus");
    assert_eq!(
        prune_with(&root, &keep, &missing_proc, &absent_socket, &no_incus),
        Ok(false)
    );
    untouched("must not prune when /proc fails");

    // 2. A process whose `/proc` entry cannot be read (not one that exited mid-scan) skips pruning completely.
    let proc_dir = dir.path().join("proc");
    fs::create_dir_all(proc_dir.join("41")).unwrap();
    fs::write(proc_dir.join("41/exe"), b"not a link").unwrap();
    assert_eq!(
        prune_with(&root, &keep, &proc_dir, &absent_socket, &no_incus),
        Ok(false)
    );
    untouched("must not prune when a process cannot be read");
    fs::remove_dir_all(proc_dir.join("41")).unwrap();
    // A process that exited during the scan leaves only an empty folder: it uses nothing.
    fs::create_dir_all(proc_dir.join("42")).unwrap();

    // 3. Incus installed with its daemon down (its folder, no socket) skips pruning completely.
    let incus_dir = dir.path().join("var-lib-incus");
    fs::create_dir_all(&incus_dir).unwrap();
    assert_eq!(
        prune_with(&root, &keep, &proc_dir, &absent_socket, &incus_dir),
        Ok(false)
    );
    untouched("must not prune when the incus socket is missing");

    // 4. Incus socket present but query fails skips pruning completely.
    let fake = orbit_incus::fake::Fake::new();
    let socket = fake.socket();
    assert_eq!(
        prune_with(&root, &keep, &proc_dir, Path::new(&socket), &no_incus),
        Ok(false)
    );
    untouched("must not prune when the incus query fails");

    // 5. Incus returns malformed non-array JSON: still fails closed.
    fake.insert(
        "/1.0/instances?all-projects=true&recursion=1",
        serde_json::json!({"not": "an array"}),
    );
    assert_eq!(
        prune_with(&root, &keep, &proc_dir, Path::new(&socket), &no_incus),
        Ok(false)
    );
    untouched("must not prune on a malformed incus answer");

    // 6. A container that records PHP 8.4 keeps it.
    fake.insert(
        "/1.0/instances?all-projects=true&recursion=1",
        serde_json::json!([{"config": {"user.orbit.runtime.php": "8.4"}}]),
    );
    assert_eq!(
        prune_with(&root, &keep, &proc_dir, Path::new(&socket), &no_incus),
        Ok(true)
    );
    assert!(root.join("php/8.4").is_symlink() && root.join("php/8.4.10").is_dir());
    assert!(!root.join("ccccccccccc3").exists());
    assert!(
        cache_dir.join("stale").is_file(),
        "tree pruning never touches inputs"
    );

    // 7. Once nothing names PHP 8.4, it goes.
    fake.insert(
        "/1.0/instances?all-projects=true&recursion=1",
        serde_json::json!([]),
    );
    assert_eq!(
        prune_with(&root, &keep, &proc_dir, Path::new(&socket), &no_incus),
        Ok(true)
    );
    assert!(!root.join("php/8.4").exists() && !root.join("php/8.4.10").exists());
    assert!(root.join("php/8.5.13").is_dir());
}

#[test]
fn reclaim_only_regular_parts_and_abandoned_downloads() {
    let dir = tempfile::tempdir().unwrap();
    let cache = dir.path().join("runtime-parts");
    fs::create_dir(&cache).unwrap();
    let digest = cache.join("a".repeat(64));
    let interrupted = cache.join(format!(".download-{}", uuid::Uuid::new_v4()));
    let outside = dir.path().join("outside");
    let link = cache.join("b".repeat(64));
    let subdir = cache.join("c".repeat(64));
    fs::create_dir(&subdir).unwrap();
    symlink(&outside, &link).unwrap();
    for file in [&digest, &interrupted, &outside] {
        fs::write(file, "part").unwrap();
    }
    for name in ["notes", ".download-unknown", &"z".repeat(64)] {
        fs::write(cache.join(name), "other").unwrap();
    }
    fs::set_permissions(&cache, fs::Permissions::from_mode(0o775)).unwrap();
    reclaim_parts(dir.path(), &cache, &[]);
    assert!(interrupted.exists() && digest.exists());

    fs::set_permissions(&cache, fs::Permissions::from_mode(0o755)).unwrap();
    let alias = dir.path().join("alias");
    symlink(&cache, &alias).unwrap();
    reclaim_parts(dir.path(), &alias, &[]);
    assert!(interrupted.exists() && digest.exists());
    reclaim_parts(dir.path(), &cache, &[]);
    assert!(!interrupted.exists() && !digest.exists());
    assert!(outside.is_file() && link.is_symlink() && subdir.is_dir());
    assert_eq!(fs::read_dir(&cache).unwrap().count(), 5);
    assert!(disposable_parts(dir.path(), &cache, &[]).next().is_none());
}

/// A `vp dev` server runs the shared Node (its executable lies under `node/`), yet loads its Vite+ home: its command
/// line, environment, mapped files or open files keep that home, so a `vp` or Node pin bump never prunes it under it.
#[test]
fn a_process_loading_an_older_vite_plus_home_keeps_it() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("opt/orbit-runtime");
    let proc_dir = tmp.path().join("proc");
    let homes = [
        "22222222222b",
        "33333333333c",
        "44444444444d",
        "55555555555e",
        "66666666666f",
    ];
    dirs(&root, &["node/24.24.0", "vite-plus/11111111111a"]);
    for id in homes {
        fs::create_dir_all(root.join("vite-plus").join(id)).unwrap();
    }
    let at = |rel: &str| format!("{}/{rel}", root.display());
    let pid = proc_dir.join("700");
    fs::create_dir_all(pid.join("fd")).unwrap();
    symlink(at("node/24.24.0/bin/node"), pid.join("exe")).unwrap();
    symlink(at("vite-plus/66666666666f"), pid.join("cwd")).unwrap();
    fs::write(
        pid.join("cmdline"),
        format!(
            "node\0{}\0dev\0",
            at("vite-plus/22222222222b/1.10.0/bin/vp")
        ),
    )
    .unwrap();
    fs::write(
        pid.join("environ"),
        format!(
            "HOME=/var/www\0NODE_PATH=/usr/lib:{}\0",
            at("vite-plus/33333333333c/1.10.0/node_modules")
        ),
    )
    .unwrap();
    fs::write(
        pid.join("maps"),
        format!(
            "7f00-7f01 r-xp 00000000 103:02 9 {}\n7f02-7f03 rw-p 00000000 00:00 0\n",
            at("vite-plus/44444444444d/1.10.0/node_modules/lightningcss.node")
        ),
    )
    .unwrap();
    symlink(
        at("vite-plus/55555555555e/1.10.0/node_modules/vite/index.js"),
        pid.join("fd/21"),
    )
    .unwrap();
    symlink("socket:[123]", pid.join("fd/22")).unwrap();

    let keep = layout(&[], &[]);
    let no_incus = tmp.path().join("no-incus");
    let socket = tmp.path().join("no-incus.sock");
    prune_with(&root, &keep, &proc_dir, &socket, &no_incus).unwrap();
    for id in homes {
        assert!(root.join("vite-plus").join(id).is_dir(), "{id} must stay");
    }
    // Once the process is gone, the homes nothing uses go.
    fs::remove_dir_all(&pid).unwrap();
    assert_eq!(
        prune_with(&root, &keep, &proc_dir, &socket, &no_incus),
        Ok(true)
    );
    for id in homes {
        assert!(!root.join("vite-plus").join(id).exists(), "{id} must go");
    }
    assert!(root.join("vite-plus/11111111111a").is_dir());
}

#[test]
fn refs_from_processes_and_instances_name_minors_patches_views_and_vp_homes() {
    let root = Path::new("/opt/orbit-runtime");
    let paths = [
        "/opt/orbit-runtime/ver111ver111/php/8.4/bin/frankenphp",
        "/opt/orbit-runtime/php/8.5.13/bin/frankenphp",
        "/opt/orbit-runtime/vite-plus/vp111/1.10.0/bin/vp (deleted)",
        "/opt/orbit-runtime/current/bin/node",
        "/opt/orbit-runtime/bin/bun",
        "/usr/bin/systemd",
    ]
    .map(str::to_owned);
    let exe_refs = refs_from_processes(root, &paths);
    assert_eq!(
        exe_refs.views,
        BTreeSet::new(),
        "ver111ver111 is no view name"
    );
    assert_eq!(exe_refs.tool("php"), BTreeSet::from(["8.5.13".to_owned()]));
    assert_eq!(exe_refs.vp_home_ids, BTreeSet::from(["vp111".to_owned()]));
    assert!(exe_refs.tool("bun").is_empty());

    let instances = vec![
        serde_json::json!({
            "devices": {
                "runtime": {"type": "disk", "source": "/opt/orbit-runtime", "path": "/opt/orbit-runtime"}
            },
            "expanded_config": {
                "environment.PATH": "/opt/orbit-runtime/php/8.4/bin:/opt/orbit-runtime/bun/1.3/bin:/opt/orbit-runtime/bin:/usr/bin",
                "environment.VP_HOME": "/var/lib/orbit/vite-plus-home"
            }
        }),
        serde_json::json!({
            "expanded_devices": {
                "pinned": {"type": "disk", "source": "/opt/orbit-runtime/abcdef012345", "path": "/opt/orbit-runtime/abcdef012345"}
            },
            "config": {
                "environment.VP_HOME": "/opt/orbit-runtime/vite-plus/vp222",
                "user.orbit.runtime.php": "8.3",
                "user.orbit.runtime.bun": "off"
            }
        }),
    ];
    let incus_refs = refs_from_instances_json(root, &instances);
    assert_eq!(
        incus_refs.views,
        BTreeSet::from(["abcdef012345".to_owned()])
    );
    assert_eq!(
        incus_refs.tool("php"),
        BTreeSet::from(["8.3".to_owned(), "8.4".to_owned()])
    );
    assert_eq!(incus_refs.tool("bun"), BTreeSet::from(["1.3".to_owned()]));
    assert_eq!(incus_refs.vp_home_ids, BTreeSet::from(["vp222".to_owned()]));
}

/// The environment variables a version check may see: the ones it sets, and those `sh` adds itself.
const CHECK_ENV: [&str; 12] = [
    "PATH",
    "HOME",
    "CLAUDE_CONFIG_DIR",
    "DISABLE_AUTOUPDATER",
    "CODEX_HOME",
    "GEMINI_HOME",
    "AGY_CLI_DISABLE_AUTO_UPDATE",
    "GROK_HOME",
    "GROK_DISABLE_AUTOUPDATER",
    "PWD",
    "SHLVL",
    "_",
];

/// A stub agent CLI. On `--version` it proves it runs with an empty scratch home that every `home` variable names,
/// records its environment at `env_log`, writes into that home as the real CLIs do (so a release folder that gains files
/// fails), and prints `line`.
fn cli_stub(env_log: &Path, homes: &[&str], line: &str) -> String {
    let checks: String = homes
        .iter()
        .map(|var| format!("[ \"${var}\" = \"$HOME\" ] || exit 7\n"))
        .collect();
    format!(
        "#!/bin/sh\n[ \"$1\" = --version ] || exit 6\n[ -d \"$HOME\" ] && [ -z \"$(ls -A \"$HOME\")\" ] || exit 5\n\
         {checks}env > '{}'\nmkdir -p \"$HOME/state\"\necho '{line}'\n",
        env_log.display()
    )
}

/// What the last version check saw: its environment's names and its home, which no longer exists.
fn assert_isolated_check(env_log: &Path) {
    let env = fs::read_to_string(env_log).unwrap();
    let mut home = None;
    for line in env.lines() {
        let (name, value) = line.split_once('=').unwrap();
        assert!(CHECK_ENV.contains(&name), "the check saw {name}");
        if name == "HOME" {
            home = Some(value.to_owned());
        }
    }
    let home = home.expect("the check had a HOME");
    assert_ne!(Some(home.as_str()), std::env::var("HOME").ok().as_deref());
    assert!(
        !Path::new(&home).exists(),
        "the scratch home {home} is removed"
    );
    fs::remove_file(env_log).unwrap();
}

fn sha256(path: &Path) -> String {
    super::super::check::hex(&Sha256::digest(fs::read(path).unwrap()))
}

fn mode(path: &Path) -> u32 {
    fs::symlink_metadata(path).unwrap().permissions().mode() & 0o7777
}

fn owner(path: &Path) -> u32 {
    std::os::unix::fs::MetadataExt::uid(&fs::symlink_metadata(path).unwrap())
}

fn names(dir: &Path) -> Vec<String> {
    let mut names: Vec<String> = fs::read_dir(dir)
        .unwrap()
        .map(|e| e.unwrap().file_name().into_string().unwrap())
        .collect();
    names.sort();
    names
}

// A native fixture exercises the same platform checks as the downloaded CLI.
pub(crate) fn native_stub(path: &Path, script: &str) {
    compile_stub(
        path,
        &format!(r#"execl("/bin/sh","sh","-c",{script:?},argv[0],argv[1],(char*)0);return 1;"#),
    );
}

fn compile_stub(path: &Path, body: &str) {
    use std::io::Write as _;
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    let mut cc = Command::new("cc")
        .args(["-x", "c", "-", "-o"])
        .arg(path)
        .stdin(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    writeln!(
        cc.stdin.take().unwrap(),
        "#include <unistd.h>\nint main(int argc,char **argv){{{body}}}"
    )
    .unwrap();
    assert!(cc.wait().unwrap().success());
}

fn agent_cli_step(cli: AgentCli, root: &Path, version: &str, archive: &Path) -> Step {
    Step::RuntimeAgentCli {
        cli,
        root: root.to_str().unwrap().to_owned(),
        version: version.to_owned(),
        archive: fixture_download(archive),
    }
}

/// Runs one agent CLI step through the role runner, as a converge does, and returns whether it changed anything or why
/// the release did not install. That refusal does not fail the run.
fn run_agent_cli(
    cli: AgentCli,
    root: &Path,
    version: &str,
    archive: &Path,
) -> Result<bool, String> {
    let mut run = super::super::Run::default();
    let report = run
        .steps(&[agent_cli_step(cli, root, version, archive)])
        .map_err(|error| error.to_string())?;
    let changed = report[0]["changed"].as_bool().unwrap();
    match run.provider_failure.take() {
        Some(error) => {
            assert!(!changed && !run.provider_changed);
            Err(error)
        }
        None => Ok(changed),
    }
}

/// Claude Code through the runner: a fresh install, a repeat, a retry after an interrupted run, an upgrade beside the
/// live release, and refusals of a wrong version, an incomplete or unsafe archive and a publish that cannot land, each
/// of which leaves the live release, `current` and the staging name as they were.
#[test]
fn provider_cli_install_claude_code_installs_once_upgrades_beside_the_live_release_and_refuses_bad_archives()
 {
    let _serial = stub_runs();
    let dir = tempfile::tempdir().unwrap();
    let dir = dir.path();
    let root = dir.join("opt/orbit-runtime");
    let env_log = dir.join("claude.env");
    let archive = |name: &str, line: &str, build: &dyn Fn(&Path)| {
        let src = dir.join(format!("{name}.src"));
        native_stub(
            &src.join("package/claude"),
            &cli_stub(&env_log, &["CLAUDE_CONFIG_DIR"], line),
        );
        let version = match name {
            "v1.tgz" => "2.1.337",
            "v2.tgz" => "2.1.338",
            "v4.tgz" => "2.1.340",
            _ => "2.1.339",
        };
        fs::write(src.join("package/package.json"),serde_json::json!({"version":version,"os":["linux"],"cpu":["x64"],"name":"@anthropic-ai/claude-code-linux-x64"}).to_string()).unwrap();
        build(&src);
        let path = dir.join(name);
        tar(&["-czf"], &path, &src, "package");
        (path, src.join("package/claude"))
    };
    let none = |_: &Path| {};
    let claude =
        |version: &str, archive: &Path| run_agent_cli(AgentCli::Claude, &root, version, archive);
    let release = |version: &str| root.join("claude").join(version);
    let stage = |version: &str| root.join(format!("claude/.{version}.stage"));

    // Fresh install: the binary alone, sealed, checked in a scratch home.
    let (v1, v1_binary) = archive("v1.tgz", "2.1.337 (Claude Code)", &none);
    assert_eq!(claude("2.1.337", &v1), Ok(true));
    assert_eq!(names(&release("2.1.337")), ["claude"]);
    let installed = release("2.1.337").join("claude");
    assert_eq!(sha256(&installed), sha256(&v1_binary));
    assert_eq!(mode(&installed), 0o755);
    assert_eq!(mode(&release("2.1.337")), 0o755);
    // SAFETY: `geteuid` returns this process's effective user id and cannot fail.
    let me = unsafe { libc::geteuid() };
    assert_eq!(owner(&installed), me);
    assert!(!stage("2.1.337").exists());
    assert_isolated_check(&env_log);

    // A repeat changes nothing and runs nothing.
    assert_eq!(claude("2.1.337", &v1), Ok(false));
    assert!(!env_log.exists(), "a complete release is not checked again");

    // A run interrupted before its rename left only its staging folder: the retry starts that over.
    let (v2, v2_binary) = archive("v2.tgz", "2.1.338 (Claude Code)", &none);
    fs::create_dir_all(stage("2.1.338").join("package")).unwrap();
    fs::write(stage("2.1.338").join("claude"), "partial").unwrap();
    assert_eq!(claude("2.1.338", &v2), Ok(true));
    assert_eq!(
        sha256(&release("2.1.338").join("claude")),
        sha256(&v2_binary)
    );
    assert!(!stage("2.1.338").exists());
    assert_eq!(
        sha256(&installed),
        sha256(&v1_binary),
        "the upgrade leaves the earlier release"
    );
    symlink("2.1.338", root.join("claude/current")).unwrap();

    // Refusals: nothing published, nothing staged, `current` unchanged, and the role's other steps still run.
    let (wrong, _) = archive("wrong.tgz", "2.1.336 (Claude Code)", &none);
    let (silent, _) = archive("silent.tgz", "", &none);
    let (unsafe_link, _) = archive("link.tgz", "", &|src| {
        fs::remove_file(src.join("package/claude")).unwrap();
        symlink("/usr/bin/true", src.join("package/claude")).unwrap();
    });
    let (missing, _) = archive("missing.tgz", "", &|src| {
        fs::remove_file(src.join("package/claude")).unwrap();
    });
    let refused = [
        (wrong.as_path(), "different version"),
        (silent.as_path(), "different version"),
        (unsafe_link.as_path(), "does not unpack"),
        (missing.as_path(), "has no package/claude"),
    ];
    let later = dir.join("later-step");
    for (bad, why) in refused {
        fs::write(&later, "").unwrap();
        let mut run = super::super::Run::default();
        let report = run
            .steps(&[
                agent_cli_step(AgentCli::Claude, &root, "2.1.339", bad),
                // Stands in for unrelated role work: a step a non-root test may run.
                Step::Remove {
                    path: later.to_str().unwrap().to_owned(),
                },
            ])
            .unwrap();
        assert_eq!(changed_steps(&report), [false, true]);
        let error = run.provider_failure.clone().unwrap();
        assert!(error.contains(why), "{}: {error}", bad.display());
        assert_eq!(
            run.take_problems(),
            ["claude 2.1.339: conn.provider_install_failed"]
        );
        assert!(!release("2.1.339").exists());
        assert!(!stage("2.1.339").exists());
        assert!(!later.exists(), "unrelated work goes on");
        assert_eq!(
            fs::read_link(root.join("claude/current")).unwrap(),
            Path::new("2.1.338")
        );
        let _ = fs::remove_file(&env_log);
    }

    // A publish that cannot land (something else holds the release's name) keeps that and leaves no staging folder.
    let (v4, _) = archive("v4.tgz", "2.1.340 (Claude Code)", &none);
    fs::write(release("2.1.340"), "not a release").unwrap();
    let error = claude("2.1.340", &v4).unwrap_err();
    assert!(error.contains("publish"), "{error}");
    assert_eq!(fs::read(release("2.1.340")).unwrap(), b"not a release");
    assert!(!stage("2.1.340").exists());
}

/// Codex through the runner: the whole package replaces an earlier bare-binary install of its version in one exchange
/// (an open handle on the old binary keeps working), a repeat changes nothing, a release that lost its manifest is
/// published again, an upgrade lands beside the live release, and an incomplete, duplicated, unsafe or wrong package or
/// a publish that cannot land leaves the live install usable.
#[test]
fn provider_cli_install_codex_installs_the_whole_package_replaces_a_bare_install_and_keeps_the_live_one_on_failure()
 {
    let _serial = stub_runs();
    let dir = tempfile::tempdir().unwrap();
    let dir = dir.path();
    let root = dir.join("opt/orbit-runtime");
    let env_log = dir.join("codex.env");
    let archive = |name: &str, line: &str, build: &dyn Fn(&Path)| {
        let src = dir.join(format!("{name}.src"));
        native_stub(
            &src.join("bin/codex"),
            &cli_stub(&env_log, &["CODEX_HOME"], line),
        );
        native_stub(
            &src.join("bin/codex-code-mode-host"),
            "#!/bin/sh\necho host\n",
        );
        native_stub(&src.join("bin/codex-exec-server"), "#!/bin/sh\necho exec\n");
        native_stub(&src.join("codex-path/rg"), "#!/bin/sh\necho rg\n");
        fs::set_permissions(src.join("codex-path/rg"), fs::Permissions::from_mode(0o700)).unwrap();
        native_stub(
            &src.join("codex-resources/bwrap"),
            "#!/bin/sh\necho bwrap\n",
        );
        fs::write(src.join("codex-resources/voice.json"), "{\"voice\":1}\n").unwrap();
        fs::set_permissions(
            src.join("codex-resources/voice.json"),
            fs::Permissions::from_mode(0o600),
        )
        .unwrap();
        native_stub(
            &src.join("codex-resources/voice/bin/codex-voice-host"),
            "exit 0",
        );
        let version = if name == "next.tgz" {
            "0.178.0"
        } else if name == "blocked.tgz" {
            "0.179.0"
        } else {
            "0.177.1"
        };
        let target = "x86_64-unknown-linux-musl";
        fs::write(
            src.join("codex-resources/voice/manifest.json"),
            serde_json::json!({"appVersion":version,"appTarget":target}).to_string(),
        )
        .unwrap();
        fs::write(src.join("codex-package.json"),serde_json::json!({"version":version,"target":target,"entrypoint":"bin/codex","execServer":"bin/codex-exec-server","pathDir":"codex-path","resourcesDir":"codex-resources"}).to_string()).unwrap();
        build(&src);
        let path = dir.join(name);
        tar(&["-czf"], &path, &src, ".");
        (path, src)
    };
    let none = |_: &Path| {};
    let codex =
        |version: &str, archive: &Path| run_agent_cli(AgentCli::Codex, &root, version, archive);
    let release = |version: &str| root.join("codex").join(version);
    let stage = |version: &str| root.join(format!("codex/.{version}.stage"));
    const PARTS: [&str; 7] = [
        "bin/codex",
        "bin/codex-code-mode-host",
        "bin/codex-exec-server",
        "codex-path/rg",
        "codex-resources/bwrap",
        "codex-resources/voice.json",
        "codex-package.json",
    ];

    // An earlier install: the bare binary alone, which a running Codex holds open.
    let bare = release("0.177.1").join("codex");
    write_exec(&bare, "#!/bin/sh\necho codex-cli 0.177.1\n");
    let mut running = fs::File::open(&bare).unwrap();

    let refused_while_bare = [
        (
            archive("no-host.tgz", "codex-cli 0.177.1", &|src| {
                fs::remove_file(src.join("bin/codex-code-mode-host")).unwrap();
            }),
            "has no bin/codex-code-mode-host",
        ),
        (
            archive("plain-host.tgz", "codex-cli 0.177.1", &|src| {
                let host = src.join("bin/codex-code-mode-host");
                fs::set_permissions(&host, fs::Permissions::from_mode(0o644)).unwrap();
            }),
            "has no bin/codex-code-mode-host",
        ),
        (
            archive("escape.tgz", "codex-cli 0.177.1", &|src| {
                symlink("../../../../etc/passwd", src.join("codex-path/passwd")).unwrap();
            }),
            "outside the folder",
        ),
        (
            archive("wrong.tgz", "codex-cli 0.176.0", &none),
            "different version",
        ),
    ];
    for ((bad, _), why) in &refused_while_bare {
        let error = codex("0.177.1", bad).unwrap_err();
        assert!(error.contains(why), "{}: {error}", bad.display());
        assert_eq!(
            names(&release("0.177.1")),
            ["codex"],
            "the bare install stays"
        );
        assert!(!stage("0.177.1").exists());
        let _ = fs::remove_file(&env_log);
    }
    // A package that names one file twice is refused too.
    let (_, src) = archive("dup.src.tgz", "codex-cli 0.177.1", &none);
    let duplicated = dir.join("dup.tgz");
    assert!(
        Command::new("tar")
            .arg("-czf")
            .arg(&duplicated)
            .arg("-C")
            .arg(&src)
            .args([
                "bin",
                "codex-path",
                "codex-resources",
                "codex-package.json",
                "codex-package.json"
            ])
            .status()
            .unwrap()
            .success()
    );
    let error = codex("0.177.1", &duplicated).unwrap_err();
    assert!(error.contains("appears twice"), "{error}");
    assert_eq!(names(&release("0.177.1")), ["codex"]);

    // The package replaces the bare install in one exchange; the open binary still reads.
    let (good, good_src) = archive("good.tgz", "codex-cli 0.177.1", &none);
    assert_eq!(codex("0.177.1", &good), Ok(true));
    assert_eq!(
        names(&release("0.177.1")),
        ["bin", "codex-package.json", "codex-path", "codex-resources"]
    );
    for part in PARTS {
        assert_eq!(
            sha256(&release("0.177.1").join(part)),
            sha256(&good_src.join(part)),
            "{part}"
        );
    }
    assert_eq!(mode(&release("0.177.1").join("codex-path/rg")), 0o755);
    assert_eq!(
        mode(&release("0.177.1").join("codex-resources/voice.json")),
        0o644
    );
    assert_eq!(mode(&release("0.177.1").join("codex-package.json")), 0o644);
    assert_eq!(mode(&release("0.177.1").join("bin")), 0o755);
    assert!(!stage("0.177.1").exists());
    let mut old = String::new();
    std::io::Read::read_to_string(&mut running, &mut old).unwrap();
    assert!(old.contains("codex-cli 0.177.1"));
    assert_isolated_check(&env_log);

    // A repeat changes nothing; a release that lost its manifest is unpacked and exchanged again.
    assert_eq!(codex("0.177.1", &good), Ok(false));
    assert!(!env_log.exists());
    fs::remove_file(release("0.177.1").join("codex-package.json")).unwrap();
    assert_eq!(codex("0.177.1", &good), Ok(true));
    for part in PARTS {
        assert_eq!(
            sha256(&release("0.177.1").join(part)),
            sha256(&good_src.join(part)),
            "{part}"
        );
    }
    let _ = fs::remove_file(&env_log);
    symlink("0.177.1", root.join("codex/current")).unwrap();

    // An upgrade lands beside the live release.
    let (next, _) = archive("next.tgz", "codex-cli 0.178.0", &none);
    assert_eq!(codex("0.178.0", &next), Ok(true));
    assert_eq!(
        sha256(&release("0.177.1").join("bin/codex")),
        sha256(&good_src.join("bin/codex"))
    );
    let _ = fs::remove_file(&env_log);

    // A publish that cannot land keeps what holds the name, and `current` still names the live release.
    let (blocked, _) = archive("blocked.tgz", "codex-cli 0.179.0", &none);
    fs::write(release("0.179.0"), "not a release").unwrap();
    let error = codex("0.179.0", &blocked).unwrap_err();
    assert!(error.contains("not a folder"), "{error}");
    assert_eq!(fs::read(release("0.179.0")).unwrap(), b"not a release");
    assert!(!stage("0.179.0").exists());
    assert_eq!(
        fs::read_link(root.join("codex/current")).unwrap(),
        Path::new("0.177.1")
    );
}

/// Antigravity (`agy`) through the runner: unpacks `antigravity` from the release tarball as `agy`, proves its version
/// in a scratch home with auto-update disabled, is idempotent on repeat, upgrades beside the live release, and refuses
/// bad, incomplete or symlinked archives without disturbing `current`.
#[test]
fn provider_cli_install_agy_installs_once_upgrades_beside_the_live_release_and_refuses_bad_archives()
 {
    let _serial = stub_runs();
    let dir = tempfile::tempdir().unwrap();
    let dir = dir.path();
    let root = dir.join("opt/orbit-runtime");
    let env_log = dir.join("agy.env");
    let archive = |name: &str, line: &str, build: &dyn Fn(&Path)| {
        let src = dir.join(format!("{name}.src"));
        native_stub(
            &src.join("antigravity"),
            &format!(
                "#!/bin/sh\n[ \"$AGY_CLI_DISABLE_AUTO_UPDATE\" = true ] || exit 8\n{}",
                cli_stub(&env_log, &["GEMINI_HOME"], line)
                    .strip_prefix("#!/bin/sh\n")
                    .unwrap()
            ),
        );
        build(&src);
        let path = dir.join(name);
        tar(&["-czf"], &path, &src, ".");
        (path, src.join("antigravity"))
    };
    let none = |_: &Path| {};
    let agy = |version: &str, archive: &Path| run_agent_cli(AgentCli::Agy, &root, version, archive);
    let release = |version: &str| root.join("agy").join(version);
    let stage = |version: &str| root.join(format!("agy/.{version}.stage"));

    let (v1, v1_binary) = archive("agy-v1.tar.gz", "1.5.30", &none);
    assert_eq!(agy("1.5.30", &v1), Ok(true));
    assert_eq!(names(&release("1.5.30")), ["agy"]);
    let installed = release("1.5.30").join("agy");
    assert_eq!(sha256(&installed), sha256(&v1_binary));
    assert_eq!(mode(&installed), 0o755);
    assert_eq!(mode(&release("1.5.30")), 0o755);
    assert!(!stage("1.5.30").exists());
    assert_isolated_check(&env_log);

    assert_eq!(agy("1.5.30", &v1), Ok(false));
    assert!(!env_log.exists(), "a complete release is not checked again");

    let (v2, v2_binary) = archive("agy-v2.tar.gz", "1.5.31", &none);
    fs::create_dir_all(stage("1.5.31")).unwrap();
    fs::write(stage("1.5.31").join("agy"), "partial").unwrap();
    assert_eq!(agy("1.5.31", &v2), Ok(true));
    assert_eq!(sha256(&release("1.5.31").join("agy")), sha256(&v2_binary));
    assert_eq!(sha256(&installed), sha256(&v1_binary));
    symlink("1.5.31", root.join("agy/current")).unwrap();
    let _ = fs::remove_file(&env_log);

    let (wrong, _) = archive("agy-wrong.tar.gz", "1.5.13", &none);
    let (silent, _) = archive("agy-silent.tar.gz", "", &none);
    let (unsafe_link, _) = archive("agy-link.tar.gz", "", &|src| {
        fs::remove_file(src.join("antigravity")).unwrap();
        symlink("/usr/bin/true", src.join("antigravity")).unwrap();
    });
    let (missing, _) = archive("agy-missing.tar.gz", "", &|src| {
        fs::remove_file(src.join("antigravity")).unwrap();
    });
    for (bad, why) in [
        (wrong.as_path(), "different version"),
        (silent.as_path(), "different version"),
        (unsafe_link.as_path(), "does not unpack"),
        (missing.as_path(), "has no antigravity"),
    ] {
        let error = agy("1.5.32", bad).unwrap_err();
        assert!(error.contains(why), "{}: {error}", bad.display());
        assert!(!release("1.5.32").exists());
        assert!(!stage("1.5.32").exists());
        assert_eq!(
            fs::read_link(root.join("agy/current")).unwrap(),
            Path::new("1.5.31")
        );
        let _ = fs::remove_file(&env_log);
    }
}

/// Grok Unified through the runner: installs the standalone Linux x86_64 executable as `grok`, proves its version in a
/// scratch home with auto-update disabled, accepts the unified build suffix while refusing prefix collisions or wrong
/// versions, is idempotent on repeat, upgrades beside the live release, and refuses non-file downloads.
#[test]
fn provider_cli_install_grok_installs_once_upgrades_beside_the_live_release_and_refuses_bad_downloads()
 {
    let _serial = stub_runs();
    let dir = tempfile::tempdir().unwrap();
    let dir = dir.path();
    let root = dir.join("opt/orbit-runtime");
    let env_log = dir.join("grok.env");
    let download = |name: &str, line: &str| {
        let path = dir.join(name);
        native_stub(
            &path,
            &format!(
                "#!/bin/sh\n[ \"$GROK_DISABLE_AUTOUPDATER\" = 1 ] || exit 8\n{}",
                cli_stub(&env_log, &["GROK_HOME"], line)
                    .strip_prefix("#!/bin/sh\n")
                    .unwrap()
            ),
        );
        // Simulate a plain fetched file before `install` applies 0755.
        fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).unwrap();
        path
    };
    let grok = |version: &str, file: &Path| run_agent_cli(AgentCli::Grok, &root, version, file);
    let release = |version: &str| root.join("grok").join(version);
    let stage = |version: &str| root.join(format!("grok/.{version}.stage"));

    let v1 = download(
        "grok-2.0.21",
        "grok 2.0.21 (87734434fd21, public 1.0.112) [unified]",
    );
    assert_eq!(grok("2.0.21", &v1), Ok(true));
    assert_eq!(names(&release("2.0.21")), ["grok"]);
    let installed = release("2.0.21").join("grok");
    assert_eq!(sha256(&installed), sha256(&v1));
    assert_eq!(mode(&installed), 0o755);
    assert_eq!(mode(&release("2.0.21")), 0o755);
    assert!(!stage("2.0.21").exists());
    assert_isolated_check(&env_log);

    assert_eq!(grok("2.0.21", &v1), Ok(false));
    assert!(!env_log.exists(), "a complete release is not checked again");

    let v2 = download("grok-2.0.22", "grok 2.0.22");
    assert_eq!(grok("2.0.22", &v2), Ok(true));
    assert_eq!(sha256(&release("2.0.22").join("grok")), sha256(&v2));
    assert_eq!(sha256(&installed), sha256(&v1));
    symlink("2.0.22", root.join("grok/current")).unwrap();
    let _ = fs::remove_file(&env_log);

    let wrong = download("grok-wrong", "grok 2.0.20 (abc) [unified]");
    let prefix_collision = download("grok-prefix", "grok 2.0.230 (abc) [unified]");
    let silent = download("grok-silent", "");
    let link = dir.join("grok-link");
    symlink(&v1, &link).unwrap();
    for (bad, why) in [
        (wrong.as_path(), "different version"),
        (prefix_collision.as_path(), "different version"),
        (silent.as_path(), "different version"),
        (link.as_path(), "not a regular file"),
    ] {
        let error = grok("2.0.23", bad).unwrap_err();
        assert!(error.contains(why), "{}: {error}", bad.display());
        assert!(!release("2.0.23").exists());
        assert!(!stage("2.0.23").exists());
        assert_eq!(
            fs::read_link(root.join("grok/current")).unwrap(),
            Path::new("2.0.22")
        );
        let _ = fs::remove_file(&env_log);
    }
}

/// The pinned Claude Code, Codex, Antigravity and Grok artifacts, installed as root through the runner in a scratch
/// runtime root with the links the plan flips after them: every step changes once, a repeat changes nothing, a release
/// that lost its manifest is exchanged again, and a bare Codex install is replaced. Opt-in: set
/// `ORBIT_TEST_AGENT_CLI_ARCHIVES` to a folder holding the pinned archives named by their SHA-256 (the runtime parts
/// cache), in a throwaway guest.
#[test]
#[ignore = "needs root and the pinned archives in ORBIT_TEST_AGENT_CLI_ARCHIVES; run in a throwaway guest"]
fn real_pinned_agent_clis_install_as_root_through_the_runner() {
    let archives = std::env::var("ORBIT_TEST_AGENT_CLI_ARCHIVES")
        .expect("ORBIT_TEST_AGENT_CLI_ARCHIVES names the runtime parts cache");
    // SAFETY: `geteuid` returns this process's effective user id and cannot fail.
    assert_eq!(
        unsafe { libc::geteuid() },
        0,
        "the real install runs as root"
    );
    let scratch = tempfile::tempdir().unwrap();
    let root = scratch.path().join("opt/orbit-runtime");
    let r = root.to_str().unwrap();
    let archive = |pin: &pins::Artifact| {
        let path = Path::new(&archives).join(pin.sha256);
        assert_eq!(sha256(&path), pin.sha256, "{}", path.display());
        path
    };
    let clis = [
        (
            AgentCli::Claude,
            pins::CLAUDE_CODE_VERSION,
            archive(&pins::CLAUDE_CODE),
            "claude",
        ),
        (
            AgentCli::Codex,
            pins::CODEX_VERSION,
            archive(&pins::CODEX),
            "bin/codex",
        ),
        (AgentCli::Agy, pins::AGY_VERSION, archive(&pins::AGY), "agy"),
        (
            AgentCli::Grok,
            pins::GROK_VERSION,
            archive(&pins::GROK),
            "grok",
        ),
    ];
    let mut steps = vec![Step::Dir(Owned::root(format!("{r}/bin"), 0o755))];
    for (cli, version, archive, binary) in &clis {
        let folder = cli.folder();
        steps.extend([
            agent_cli_step(*cli, &root, version, archive),
            link(format!("{r}/{folder}/current"), *version),
            link(
                format!("{r}/bin/{folder}"),
                format!("../{folder}/current/{binary}"),
            ),
        ]);
    }
    let changed = |report: Vec<serde_json::Value>| -> Vec<bool> {
        report
            .iter()
            .map(|s| s["changed"].as_bool().unwrap())
            .collect()
    };

    let started = std::time::Instant::now();
    assert_eq!(
        changed(super::super::runner::run(&steps).unwrap()),
        [true; 13],
        "a fresh root changes every step"
    );
    eprintln!("fresh install: {:?}", started.elapsed());
    for (cli, version, _, _) in &clis {
        let release = root.join(cli.folder()).join(version);
        let mut pending = vec![release.clone()];
        while let Some(path) = pending.pop() {
            assert_eq!(owner(&path), 0, "{} is root's", path.display());
            assert_eq!(
                mode(&path) & 0o022,
                0,
                "{} is writable by its owner alone",
                path.display()
            );
            if fs::symlink_metadata(&path).unwrap().is_dir() {
                pending.extend(fs::read_dir(&path).unwrap().map(|e| e.unwrap().path()));
            }
        }
        assert!(
            !root
                .join(format!("{}/.{version}.stage", cli.folder()))
                .exists()
        );
    }
    assert_eq!(
        names(&root.join("claude").join(pins::CLAUDE_CODE_VERSION)),
        ["claude"]
    );
    assert_eq!(names(&root.join("agy").join(pins::AGY_VERSION)), ["agy"]);
    assert_eq!(names(&root.join("grok").join(pins::GROK_VERSION)), ["grok"]);
    let codex = root.join("codex").join(pins::CODEX_VERSION);
    for part in [
        "bin/codex",
        "bin/codex-code-mode-host",
        "bin/codex-exec-server",
        "codex-path/rg",
        "codex-resources/bwrap",
        "codex-resources/voice/bin/codex-voice-host",
    ] {
        assert_eq!(mode(&codex.join(part)) & 0o111, 0o111, "{part} runs");
    }
    let manifest: serde_json::Value =
        serde_json::from_slice(&fs::read(codex.join("codex-package.json")).unwrap()).unwrap();
    assert_eq!(manifest["version"], pins::CODEX_VERSION);
    assert_eq!(manifest["target"], "x86_64-unknown-linux-musl");
    assert_eq!(manifest["entrypoint"], "bin/codex");
    assert_eq!(manifest["execServer"], "bin/codex-exec-server");
    assert!(codex.join("codex-resources/voice/manifest.json").is_file());
    // Each live link resolves to the pinned version, run the way a container's PATH runs it.
    for (cli, expected_prefix) in [
        (
            "claude",
            format!("{} (Claude Code)", pins::CLAUDE_CODE_VERSION),
        ),
        ("codex", format!("codex-cli {}", pins::CODEX_VERSION)),
        ("agy", pins::AGY_VERSION.to_owned()),
        ("grok", format!("grok {}", pins::GROK_VERSION)),
    ] {
        let home = tempfile::tempdir().unwrap();
        let out = Command::new(root.join("bin").join(cli))
            .arg("--version")
            .env_clear()
            .env("PATH", "/usr/bin:/bin")
            .env("HOME", home.path())
            .env("CLAUDE_CONFIG_DIR", home.path())
            .env("CODEX_HOME", home.path())
            .env("GEMINI_HOME", home.path())
            .env("AGY_CLI_DISABLE_AUTO_UPDATE", "true")
            .env("GROK_HOME", home.path())
            .env("GROK_DISABLE_AUTOUPDATER", "1")
            .env("DISABLE_AUTOUPDATER", "1")
            .output()
            .unwrap();
        let got = String::from_utf8_lossy(&out.stdout).trim_end().to_owned();
        if cli == "grok" {
            assert!(
                got.strip_prefix(&expected_prefix)
                    .is_some_and(|rest| rest.is_empty() || rest.starts_with(' ')),
                "grok version mismatch: {got}"
            );
        } else {
            assert_eq!(got, expected_prefix);
        }
    }

    let started = std::time::Instant::now();
    assert_eq!(
        changed(super::super::runner::run(&steps).unwrap()),
        [false; 13]
    );
    eprintln!("repeat: {:?}", started.elapsed());

    let digest = sha256(&codex.join("bin/codex"));
    fs::remove_file(codex.join("codex-package.json")).unwrap();
    let mut expected_codex = [false; 13];
    expected_codex[4] = true;
    assert_eq!(
        changed(super::super::runner::run(&steps).unwrap()),
        expected_codex,
        "a release that lost its manifest is unpacked again, and only that"
    );
    assert_eq!(sha256(&codex.join("bin/codex")), digest);

    // A bare install of the pinned version is exchanged for the whole package.
    fs::remove_dir_all(&codex).unwrap();
    write_exec(&codex.join("codex"), "#!/bin/sh\n");
    let started = std::time::Instant::now();
    assert!(changed(super::super::runner::run(&steps).unwrap())[4]);
    eprintln!("bare exchange: {:?}", started.elapsed());
    assert!(!codex.join("codex").exists());
    assert_eq!(sha256(&codex.join("bin/codex")), digest);
}

/// The pinned Composer, Node.js and `vp` downloads built as root through the runner in a scratch runtime root, with the
/// links the plan flips after them: every tool builds once with `vp`'s real setup through the egress proxy, the home
/// keeps one unpacked Node, a repeat changes nothing, the live home that lost `.complete` gets it back without a setup,
/// and an unused home without it is set up again alone.
/// Opt-in: set `ORBIT_TEST_RUNTIME_TOOL_ARCHIVES` to a folder holding the pinned downloads named by their SHA-256 (the
/// runtime parts cache), in a throwaway guest with egress.
#[test]
#[ignore = "needs root, egress and the pinned downloads in ORBIT_TEST_RUNTIME_TOOL_ARCHIVES; run in a throwaway guest"]
fn real_pinned_shared_tools_build_as_root_through_the_runner() {
    let archives = std::env::var("ORBIT_TEST_RUNTIME_TOOL_ARCHIVES")
        .expect("ORBIT_TEST_RUNTIME_TOOL_ARCHIVES names the runtime parts cache");
    // SAFETY: `geteuid` returns this process's effective user id and cannot fail.
    assert_eq!(unsafe { libc::geteuid() }, 0, "the real build runs as root");
    let scratch = tempfile::tempdir().unwrap();
    let root = scratch.path().join("opt/orbit-runtime");
    let r = root.to_str().unwrap().to_owned();
    let archive = |pin: &pins::Artifact| {
        let path = Path::new(&archives).join(pin.sha256);
        assert_eq!(sha256(&path), pin.sha256, "{}", path.display());
        path
    };
    let (composer, node, vp) = (
        archive(&pins::COMPOSER),
        archive(&pins::NODE),
        archive(&pins::VP_CLI),
    );
    let id = vite_plus_home_id();
    let later = scratch.path().join("later");
    let mut steps = tool_steps(
        &root,
        (pins::COMPOSER_VERSION, &composer),
        (pins::NODE_VERSION, &node),
        (pins::VITE_PLUS_VERSION, &vp),
        &id,
        &later,
    );
    steps.pop();
    let minor = node_minor();
    steps.extend([
        link(format!("{r}/node/{minor}"), pins::NODE_VERSION),
        link(format!("{r}/node/current"), minor),
        link(format!("{r}/composer/current"), pins::COMPOSER_VERSION),
        link(format!("{r}/vp/current"), pins::VITE_PLUS_VERSION),
        link(format!("{r}/vite-plus-home"), format!("vite-plus/{id}")),
        Step::Dir(Owned::root(format!("{r}/bin"), 0o755)),
        link(
            format!("{r}/bin/composer"),
            "../composer/current/composer.phar",
        ),
        link(format!("{r}/bin/node"), "../node/current/bin/node"),
        link(format!("{r}/bin/npm"), "../node/current/bin/npm"),
        link(format!("{r}/bin/npx"), "../node/current/bin/npx"),
        link(format!("{r}/bin/vp"), "../vite-plus-home/bin/vp"),
    ]);
    let count = steps.len();

    let started = std::time::Instant::now();
    let report = super::super::runner::run(&steps).unwrap();
    eprintln!("fresh build: {:?}", started.elapsed());
    assert_eq!(changed_steps(&report), vec![true; count]);
    assert_eq!(
        sha256(&root.join(format!("composer/{}/composer.phar", pins::COMPOSER_VERSION))),
        pins::COMPOSER.sha256
    );
    let home = root.join("vite-plus").join(&id);
    assert!(home.join(".complete").is_file());
    assert_eq!(
        package_version_of(&home.join(format!(
            "{}/node_modules/vite-plus/package.json",
            pins::VITE_PLUS_VERSION
        ))),
        pins::VITE_PLUS_VERSION
    );
    assert_eq!(
        fs::read_link(home.join(format!("js_runtime/node/{}", pins::NODE_VERSION))).unwrap(),
        Path::new(&format!("../../../../node/{}", pins::NODE_VERSION)),
        "the home keeps one unpacked Node"
    );
    for tool in ["composer", "node", "vp"] {
        let names = names(&root.join(tool));
        assert!(
            !names.iter().any(|n| n.ends_with(".stage")),
            "{tool}: {names:?}"
        );
    }
    let mut pending = vec![root.clone()];
    let mut entries = 0;
    while let Some(path) = pending.pop() {
        entries += 1;
        assert_eq!(owner(&path), 0, "{} is root's", path.display());
        let meta = fs::symlink_metadata(&path).unwrap();
        if meta.is_symlink() {
            continue;
        }
        assert_eq!(
            mode(&path) & 0o022,
            0,
            "{} is writable by its owner alone",
            path.display()
        );
        if meta.is_dir() {
            pending.extend(fs::read_dir(&path).unwrap().map(|e| e.unwrap().path()));
        }
    }
    eprintln!("entries under the runtime root: {entries}");
    // Each live link runs the pinned release, the way a container's PATH runs it.
    let run = |program: &str, args: &[&str]| {
        let home_dir = tempfile::tempdir().unwrap();
        let out = Command::new(root.join("bin").join(program))
            .args(args)
            .env_clear()
            .env("PATH", format!("{r}/bin:/usr/bin:/bin"))
            .env("HOME", home_dir.path())
            .env("TMPDIR", home_dir.path())
            .env("VP_HOME", &home)
            .env("VP_NO_UPDATE_CHECK", "1")
            .current_dir(home_dir.path())
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{program}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8_lossy(&out.stdout).trim_end().to_owned()
    };
    assert_eq!(
        run("node", &["--version"]),
        format!("v{}", pins::NODE_VERSION)
    );
    assert!(!run("npm", &["--version"]).is_empty());
    assert!(!run("npx", &["--version"]).is_empty());

    let started = std::time::Instant::now();
    let report = super::super::runner::run(&steps).unwrap();
    eprintln!("repeat: {:?}", started.elapsed());
    assert_eq!(changed_steps(&report), vec![false; count]);

    // The live home (`vite-plus-home` names it) that lost `.complete` proves whole as it is and gets its marker back:
    // no setup runs and nothing else in it changes.
    let whole = tree(&home);
    fs::remove_file(home.join(".complete")).unwrap();
    let started = std::time::Instant::now();
    let report = super::super::runner::run(&steps).unwrap();
    eprintln!("live home marker restored: {:?}", started.elapsed());
    let mut expected = vec![false; count];
    expected[3] = true;
    assert_eq!(changed_steps(&report), expected);
    assert_eq!(tree(&home), whole, "only the marker comes back");

    // A home nothing names that lacks `.complete` is an interrupted build: it is set up again, then linked.
    let home_link = steps
        .iter()
        .position(|st| matches!(st, Step::Link { path, .. } if path.ends_with("/vite-plus-home")))
        .unwrap();
    fs::remove_file(root.join("vite-plus-home")).unwrap();
    fs::remove_file(home.join(".complete")).unwrap();
    let started = std::time::Instant::now();
    let report = super::super::runner::run(&steps).unwrap();
    eprintln!("unused home rebuild: {:?}", started.elapsed());
    expected[home_link] = true;
    assert_eq!(changed_steps(&report), expected);
    assert!(home.join(".complete").is_file());
    // Last, as it writes into the home: the home runs the pinned Node through `vp`, as a container's PATH runs it.
    assert_eq!(
        run("vp", &["env", "exec", "node", "--version"]),
        format!("v{}", pins::NODE_VERSION)
    );
    // `ORBIT_TEST_RUNTIME_TOOL_KEEP` keeps the built root for inspection.
    if std::env::var_os("ORBIT_TEST_RUNTIME_TOOL_KEEP").is_some() {
        eprintln!("kept {}", scratch.keep().display());
    }
}

/// Every entry under `dir`, never following a link: its path, kind, mode and content or link target.
fn tree(dir: &Path) -> Vec<String> {
    let mut out = Vec::new();
    let mut pending = vec![dir.to_path_buf()];
    while let Some(path) = pending.pop() {
        let meta = fs::symlink_metadata(&path).unwrap();
        let rel = path.strip_prefix(dir).unwrap().display().to_string();
        let mode = meta.permissions().mode() & 0o7777;
        if meta.is_symlink() {
            out.push(format!(
                "{rel} l {}",
                fs::read_link(&path).unwrap().display()
            ));
        } else if meta.is_dir() {
            out.push(format!("{rel} d {mode:o}"));
            pending.extend(fs::read_dir(&path).unwrap().map(|e| e.unwrap().path()));
        } else {
            out.push(format!("{rel} f {mode:o} {}", sha256(&path)));
        }
    }
    out.sort();
    out
}

/// One change a test makes to a runtime folder, or undoes.
type Change<'a> = &'a dyn Fn();

/// A Vite+ home that lost `.complete` while something serves or uses it (the root's link, a retained view's link, a
/// running process, or an inspection that fails) is never removed or set up again: a whole one gets its marker back,
/// an invalid one fails and stays exactly as it is, links included, and a retry succeeds once it is whole. A home
/// nothing uses is an interrupted build and is set up again; a failing setup leaves nothing and a retry builds it.
#[test]
fn a_vite_plus_home_that_lost_its_marker_is_kept_while_in_use_and_rebuilt_when_unused() {
    let _serial = stub_runs();
    let dir = tempfile::tempdir().unwrap();
    let dir = dir.path();
    let root = dir.join("opt/orbit-runtime");
    let record = dir.join("vp-setup.env");
    let fail = dir.join("vp-fail");
    let pkg = dir.join("vp-pkg");
    let later = dir.join("later-step");
    let composer = dir.join("composer.phar");
    write_exec(&composer, "#!/bin/sh\necho composer\n");
    let node = node_archive(dir, "node.tar.xz", "24.24.0", "v24.24.0", &|_| {});
    let vp = vp_archive(dir, "vp.tgz", "1.10.0", &record, &fail, &pkg);
    let mut steps = tool_steps(
        &root,
        ("2.11.4", &composer),
        ("24.24.0", &node),
        ("1.10.0", &vp),
        "aaaaaaaaaaaa",
        &later,
    );
    steps.pop();
    let Some(Step::RuntimeTool(home_tool)) = steps.pop() else {
        panic!("the last tool step is the home")
    };
    super::super::runner::run(&steps).unwrap();

    let proc_dir = dir.join("proc");
    fs::create_dir(&proc_dir).unwrap();
    let quiet = Inspect {
        proc_root: proc_dir.clone(),
        incus_socket: dir.join("no-incus.sock"),
        incus_dir: dir.join("no-incus"),
    };
    let home = root.join("vite-plus/aaaaaaaaaaaa");
    let install = |inspect: &Inspect| super::tools::install_with(&home_tool, inspect);
    assert_eq!(install(&quiet), Ok(true));
    fs::remove_file(&record).unwrap();
    let whole = tree(&home);
    let marker_lost = || {
        fs::remove_file(home.join(".complete")).unwrap();
        tree(&home)
    };
    // From here on any setup fails: a step that set the home up again would fail and remove it.
    fs::write(&fail, "").unwrap();

    // Each way something uses the home keeps it, and a whole one gets its marker back without a setup.
    let root_link = root.join("vite-plus-home");
    let view = root.join("0123456789ab");
    let pid = proc_dir.join("700");
    let uses: [(&str, Change<'_>, Change<'_>); 3] = [
        (
            "the root's link",
            &|| symlink("vite-plus/aaaaaaaaaaaa", &root_link).unwrap(),
            &|| fs::remove_file(&root_link).unwrap(),
        ),
        (
            "a retained view's link",
            &|| {
                fs::create_dir(&view).unwrap();
                symlink("../vite-plus/aaaaaaaaaaaa", view.join("vite-plus-home")).unwrap();
            },
            &|| fs::remove_dir_all(&view).unwrap(),
        ),
        (
            "a running process",
            &|| {
                fs::create_dir(&pid).unwrap();
                let vp = home.join("1.10.0/bin/vp");
                fs::write(
                    pid.join("cmdline"),
                    format!("node\0{}\0dev\0", vp.display()),
                )
                .unwrap();
            },
            &|| fs::remove_dir_all(&pid).unwrap(),
        ),
    ];
    for (why, add, remove) in uses {
        add();
        let lost = marker_lost();
        assert_eq!(install(&quiet), Ok(true), "{why}");
        assert_eq!(tree(&home), whole, "{why}: only the marker comes back");
        assert!(!record.exists(), "{why}: no setup ran");
        assert_eq!(
            install(&quiet),
            Ok(false),
            "{why}: a repeat changes nothing"
        );

        // Invalid content in use fails, naming why, and changes nothing; the retry once it is whole succeeds.
        let package = home.join("1.10.0/node_modules/vite-plus/package.json");
        let breaks: [(&str, Change<'_>, Change<'_>); 4] = [
            (
                "does not hold vite-plus 1.10.0",
                &|| fs::write(&package, "{\"version\":\"1.9.0\"}\n").unwrap(),
                &|| {
                    fs::write(
                        &package,
                        "{\"name\":\"vite-plus\",\"version\":\"1.10.0\"}\n",
                    )
                    .unwrap()
                },
            ),
            (
                "are not Node 24.24.0 alone",
                &|| fs::create_dir(home.join("js_runtime/node/22.0.0")).unwrap(),
                &|| fs::remove_dir(home.join("js_runtime/node/22.0.0")).unwrap(),
            ),
            (
                "has no bin/vp",
                &|| fs::rename(home.join("bin/vp"), home.join("bin-vp")).unwrap(),
                &|| fs::rename(home.join("bin-vp"), home.join("bin/vp")).unwrap(),
            ),
            (
                "has mode 666",
                &|| {
                    fs::set_permissions(home.join("config.json"), fs::Permissions::from_mode(0o666))
                        .unwrap()
                },
                &|| {
                    fs::set_permissions(home.join("config.json"), fs::Permissions::from_mode(0o644))
                        .unwrap()
                },
            ),
        ];
        for (reason, damage, repair) in breaks {
            fs::remove_file(home.join(".complete")).unwrap();
            damage();
            let damaged = tree(&home);
            let error = install(&quiet).unwrap_err();
            assert!(
                error.contains("is in use") && error.contains(reason),
                "{why}: {error}"
            );
            assert_eq!(tree(&home), damaged, "{why}: {reason}: nothing changes");
            assert!(!record.exists());
            repair();
            assert_eq!(tree(&home), lost, "{why}: {reason}: repaired");
            assert_eq!(install(&quiet), Ok(true), "{why}: {reason}: the retry");
            assert_eq!(tree(&home), whole);
        }
        remove();
    }
    assert_eq!(
        fs::read_dir(&root)
            .unwrap()
            .filter(|e| e.as_ref().unwrap().file_name() == "vite-plus-home")
            .count(),
        0
    );

    // An inspection that fails counts as a use: an unused but invalid home is left as it is.
    marker_lost();
    fs::write(home.join("bin/extra"), "").unwrap();
    fs::remove_file(home.join("bin/vp")).unwrap();
    let damaged = tree(&home);
    let blind = Inspect {
        proc_root: dir.join("no-proc"),
        ..quiet.clone()
    };
    let error = install(&blind).unwrap_err();
    assert!(error.contains("cannot read running processes"), "{error}");
    assert_eq!(tree(&home), damaged);

    // Nothing uses it: an interrupted build. A failing setup leaves no home; the retry sets it up again.
    let error = install(&quiet).unwrap_err();
    assert!(error.contains("vp setup exited"), "{error}");
    assert!(!home.exists());
    fs::remove_file(&fail).unwrap();
    fs::remove_file(&record).unwrap();
    assert_eq!(install(&quiet), Ok(true));
    assert!(record.exists(), "the unused home was set up again");
    assert!(home.join(".complete").is_file());
    assert!(!home.join("bin/extra").exists());
}

/// A just-unpacked program the kernel still refuses as busy (a write handle is open on it) is started again once the
/// handle closes, and a program that stays busy fails after the bounded retries.
#[test]
fn a_busy_unpacked_program_is_started_again_once_it_is_free() {
    use std::io::Write as _;
    use std::os::unix::fs::OpenOptionsExt as _;
    let dir = tempfile::tempdir().unwrap();
    let program = dir.path().join("tool");
    let open = |path: &Path| {
        let mut file = fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(0o755)
            .open(path)
            .unwrap();
        file.write_all(b"#!/bin/sh\necho ready\n").unwrap();
        file
    };
    let command = |path: &Path| {
        let mut command =
            orbit_command::BoundedCommand::new(path, std::time::Duration::from_secs(10));
        command.env_clear();
        command
    };

    // The handle closes once the first start was refused.
    let handle = std::cell::RefCell::new(Some(open(&program)));
    let starts = std::cell::Cell::new(0);
    let output = super::tools::run_unpacked(|| {
        starts.set(starts.get() + 1);
        if starts.get() > 1 {
            handle.borrow_mut().take();
        }
        command(&program)
    })
    .unwrap();
    assert_eq!(output.stdout_lossy(), "ready\n");
    assert!(starts.get() >= 2, "started {} times", starts.get());

    // A handle that stays open keeps it busy: the bounded retries end in the refusal.
    let busy = dir.path().join("busy");
    let _held = open(&busy);
    let starts = std::cell::Cell::new(0);
    let error = super::tools::run_unpacked(|| {
        starts.set(starts.get() + 1);
        command(&busy)
    })
    .unwrap_err();
    assert!(
        matches!(&error, orbit_command::Error::Spawn(e) if e.raw_os_error() == Some(libc::ETXTBSY)),
        "{error:?}"
    );
    assert_eq!(starts.get(), 6);
}

#[test]
fn runtime_prune_preserves_conn_server_current_and_proc_refs_even_on_app_prod_colocation() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("opt/orbit-runtime");
    let proc_dir = tmp.path().join("proc");
    let no_incus = tmp.path().join("no-incus");
    let socket = no_incus.join("unix.socket");

    let current_sha = "1".repeat(40);
    let active_old_sha = "2".repeat(40);
    let unused_old_sha = "3".repeat(40);
    let unused_semver = "0.7.3";

    dirs(
        &root,
        &[
            &format!("conn-server/{current_sha}"),
            &format!("conn-server/{active_old_sha}"),
            &format!("conn-server/{unused_old_sha}"),
            &format!("conn-server/{unused_semver}"),
            "conn-server/custom-keep",
        ],
    );
    symlink(&current_sha, root.join("conn-server/current")).unwrap();

    // Simulate a running container process whose /proc/<pid>/exe and /proc/<pid>/maps reference
    // `active_old_sha` (mid-turn Conn Server process still on the previous commit).
    let pid_dir = proc_dir.join("4242");
    fs::create_dir_all(&pid_dir).unwrap();
    let old_bin = root.join(format!("conn-server/{active_old_sha}/conn-server"));
    fs::write(&old_bin, b"bin").unwrap();
    symlink(&old_bin, pid_dir.join("exe")).unwrap();
    fs::write(
        pid_dir.join("maps"),
        format!(
            "7f0000-7f1000 r-xp 00000000 00:00 0 {}\n",
            old_bin.display()
        ),
    )
    .unwrap();

    // `app_prod` calls RuntimePrune with `keep.conn_server == None` (co-located host invariant!).
    let app_prod_keep = layout(&[("8.5", "8.5.13")], &[]);
    assert_eq!(app_prod_keep.conn_server, None);

    assert_eq!(
        prune_with(&root, &app_prod_keep, &proc_dir, &socket, &no_incus),
        Ok(true)
    );

    // `current` symlink + its target, active mid-turn process ref, and non-version folder stay.
    assert!(root.join("conn-server/current").symlink_metadata().is_ok());
    assert!(root.join(format!("conn-server/{current_sha}")).is_dir());
    assert!(root.join(format!("conn-server/{active_old_sha}")).is_dir());
    assert!(root.join("conn-server/custom-keep").is_dir());

    // Both unreferenced 40-hex SHA and unreferenced semver ID are pruned.
    assert!(!root.join(format!("conn-server/{unused_old_sha}")).exists());
    assert!(!root.join(format!("conn-server/{unused_semver}")).exists());

    // Once the mid-turn process exits, the next prune reclaims `active_old_sha`.
    fs::remove_dir_all(&pid_dir).unwrap();
    assert_eq!(
        prune_with(&root, &app_prod_keep, &proc_dir, &socket, &no_incus),
        Ok(true)
    );
    assert!(root.join(format!("conn-server/{current_sha}")).is_dir());
    assert!(!root.join(format!("conn-server/{active_old_sha}")).exists());
}

/// A complete Conn Server install under `<root>/conn-server/<id>`.
fn complete_conn_server(root: &Path, id: &str) {
    let dir = root.join(conn_server::DIR_NAME).join(id);
    for (rel, mode) in [
        ("conn-server", 0o755),
        ("chrome.json", 0o644),
        ("sdk-host/index.mjs", 0o644),
        ("sdk-host/drivers/claude.mjs", 0o644),
        (
            "sdk-host/node_modules/@anthropic-ai/claude-agent-sdk/package.json",
            0o644,
        ),
    ] {
        let path = dir.join(rel);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, b"ok").unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(mode)).unwrap();
    }
}

/// Pruning never deletes the last complete Conn Server serving existing Instances: without a pinned Conn Server (no promoted
/// release) and with `current` broken, or with the pinned build not installed yet, every complete install stays.
/// Once a complete Conn Server is active or the pinned one is installed, superseded installs are reclaimed as usual.
#[test]
fn conn_server_prune_preserves_last_usable_installation() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("opt/orbit-runtime");
    let proc_dir = tmp.path().join("proc");
    let no_incus = tmp.path().join("no-incus");
    let socket = no_incus.join("unix.socket");
    fs::create_dir_all(&proc_dir).unwrap();
    let conn_servers = root.join(conn_server::DIR_NAME);
    let prune = |keep: &Layout| prune_with(&root, keep, &proc_dir, &socket, &no_incus).unwrap();

    let legacy = "0.7.5";
    let digest = "e".repeat(64);
    let partial = "f".repeat(64);
    let pinned = "a".repeat(64);
    complete_conn_server(&root, legacy);
    complete_conn_server(&root, &digest);
    dirs(&root, &[&format!("conn-server/{partial}")]);
    // `current` names a folder that is gone: no complete Conn Server is active.
    symlink(&partial, conn_servers.join("current")).unwrap();
    fs::remove_dir_all(conn_servers.join(&partial)).unwrap();
    dirs(&root, &[&format!("conn-server/{}", "1".repeat(40))]);

    // No promoted release: the `app-dev` layout names no Conn Server, and both complete installs survive. An incomplete
    // folder serves nothing and is reclaimed.
    let no_pin = Layout::of_dev(&settings("orbit").runtimes(), None);
    assert_eq!(no_pin.conn_server, None);
    prune(&no_pin);
    assert!(conn_server::conn_server_installed(&root, legacy));
    assert!(conn_server::conn_server_installed(&root, &digest));
    assert!(!conn_servers.join("1".repeat(40)).exists());

    // A pinned build whose install has not happened yet (its download failed) never costs the usable ones either.
    let identity = orbit_proto::conn_server::ConnServerIdentity {
        commit: "b".repeat(40),
        sha256: pinned.clone(),
        bytes: 4096,
    };
    let pin_missing = Layout::of_dev(&settings("orbit").runtimes(), Some(&identity));
    assert_eq!(pin_missing.conn_server.as_deref(), Some(pinned.as_str()));
    prune(&pin_missing);
    assert!(conn_server::conn_server_installed(&root, legacy));
    assert!(conn_server::conn_server_installed(&root, &digest));

    // With a complete active Conn Server, superseded installs go and the active one stays, pin or no pin.
    fs::remove_file(conn_servers.join("current")).unwrap();
    symlink(&digest, conn_servers.join("current")).unwrap();
    prune(&no_pin);
    assert!(conn_server::conn_server_installed(&root, &digest));
    assert!(!conn_servers.join(legacy).exists());

    // The pinned build installed and active: the previous one is reclaimed.
    complete_conn_server(&root, &pinned);
    fs::remove_file(conn_servers.join("current")).unwrap();
    symlink(&pinned, conn_servers.join("current")).unwrap();
    prune(&pin_missing);
    assert!(conn_server::conn_server_installed(&root, &pinned));
    assert!(!conn_servers.join(&digest).exists());
}

/// `app-dev` fetches the pinned `nats-server` ([`ServerBinary::pinned`]) into the parts cache, unpacks it, then links
/// `nats-server/current` and `bin/nats-server`, which development containers' `ORBIT_TEST_NATS_SERVER` names; `app-prod`
/// installs none of it.
#[test]
fn only_app_dev_installs_the_pinned_nats_server_for_live_tests() {
    let s = settings("orbit");
    let nats = ServerBinary::pinned();
    let archive = format!("/var/cache/orbit/runtime-parts/{}", nats.sha256);
    let steps = install_dev(&s);
    let at = |wanted: &dyn Fn(&Step) -> bool| steps.iter().position(wanted);
    let unpack = at(&|st| {
        *st == Step::RuntimeTool(Tool::NatsServer {
            root: "/opt/orbit-runtime".into(),
            version: NATS_SERVER_VERSION.into(),
            arch: LinuxArchitecture::X86_64,
            archive: Download {
                url: nats.url.to_owned(),
                sha256: nats.sha256.to_owned(),
                dest: archive.clone(),
            },
        })
    })
    .expect("app-dev unpacks the pinned nats-server");
    let current = at(&|st| matches!(st, Step::Link { path, .. } if path == "/opt/orbit-runtime/nats-server/current"))
        .unwrap();
    assert!(unpack < current);
    let links = links(&steps);
    assert_eq!(
        links["/opt/orbit-runtime/nats-server/current"],
        NATS_SERVER_VERSION
    );
    assert_eq!(
        links["/opt/orbit-runtime/bin/nats-server"],
        "../nats-server/current/nats-server"
    );
    // Tree pruning keeps the release.
    let Some(Step::RuntimePrune { keep, .. }) = steps.last() else {
        panic!("the plan ends with the prune");
    };
    assert_eq!(keep.nats_server.as_deref(), Some(NATS_SERVER_VERSION));

    let prod = install(&s);
    assert!(!prod.iter().any(
        |st| matches!(st, Step::Fetch { url, .. } if *url == nats.url)
            || matches!(st, Step::RuntimeTool(Tool::NatsServer { .. }))
            || matches!(st, Step::Link { path, .. } if path.contains("nats-server"))
    ));
    assert_eq!(Layout::of(&NodeRuntimes::default()).nats_server, None);
}

/// The `nats-server` release unpacks without its top folder, proves its version in a scratch home and publishes once; an
/// archive that holds another version, or no executable, publishes nothing.
#[test]
fn nats_server_unpacks_once_and_refuses_another_version() {
    let _serial = stub_runs();
    let dir = tempfile::tempdir().unwrap();
    let dir = dir.path();
    let root = dir.join("opt/orbit-runtime");
    let archive = |name: &str, version: &str, line: &str, executable: bool| {
        let top = super::super::nats::release_folder(version, LinuxArchitecture::X86_64);
        let src = dir.join(format!("{name}.src"));
        let binary = src.join(&top).join("nats-server");
        write_exec(
            &binary,
            &format!(
                "#!/bin/sh\n[ \"$1\" = --version ] || exit 6\n[ \"$HOME\" != \"{}\" ] || exit 5\necho '{line}'\n",
                std::env::var("HOME").unwrap_or_default()
            ),
        );
        if !executable {
            fs::set_permissions(&binary, fs::Permissions::from_mode(0o644)).unwrap();
        }
        fs::write(src.join(&top).join("LICENSE"), "license").unwrap();
        let path = dir.join(name);
        tar(&["-czf"], &path, &src, &top);
        path
    };
    let tool = |version: &str, archive: &Path| Tool::NatsServer {
        root: root.to_str().unwrap().to_owned(),
        version: version.to_owned(),
        arch: LinuxArchitecture::X86_64,
        archive: fixture_download(archive),
    };
    let release = |version: &str| root.join("nats-server").join(version);

    let good = archive("good.tgz", "2.15.2", "nats-server: v2.15.2", true);
    assert_eq!(install_tool(&tool("2.15.2", &good)), Ok(true));
    assert_eq!(names(&release("2.15.2")), ["LICENSE", "nats-server"]);
    assert_eq!(mode(&release("2.15.2").join("nats-server")), 0o755);
    assert!(!root.join("nats-server/.2.15.2.stage").exists());
    // A complete release is not unpacked again.
    assert_eq!(install_tool(&tool("2.15.2", &good)), Ok(false));

    for (name, line, executable, why) in [
        (
            "wrong.tgz",
            "nats-server: v2.15.1",
            true,
            "holds nats-server: v2.15.1",
        ),
        (
            "plain.tgz",
            "nats-server: v2.15.3",
            false,
            "no executable nats-server",
        ),
    ] {
        let bad = archive(name, "2.15.3", line, executable);
        let error = install_tool(&tool("2.15.3", &bad)).unwrap_err();
        assert!(error.contains(why), "{name}: {error}");
        assert!(!release("2.15.3").exists(), "{name} publishes nothing");
        assert!(!root.join("nats-server/.2.15.3.stage").exists());
    }
}

/// `app-dev` fetches the pinned `actionlint` ([`ACTIONLINT`], the release CI's tooling job lints with) into the parts
/// cache, unpacks it, then links `actionlint/current` and `bin/actionlint`, which the task check finds on the `PATH`;
/// `app-prod` installs none of it.
#[test]
fn only_app_dev_installs_the_pinned_actionlint_for_task_checks() {
    let s = settings("orbit");
    let archive = format!("/var/cache/orbit/runtime-parts/{}", ACTIONLINT.sha256);
    let steps = install_dev(&s);
    let at = |wanted: &dyn Fn(&Step) -> bool| steps.iter().position(wanted);
    let unpack = at(&|st| {
        *st == Step::RuntimeTool(Tool::Actionlint {
            root: "/opt/orbit-runtime".into(),
            version: ACTIONLINT_VERSION.into(),
            archive: Download {
                url: ACTIONLINT.url.to_owned(),
                sha256: ACTIONLINT.sha256.to_owned(),
                dest: archive.clone(),
            },
        })
    })
    .expect("app-dev unpacks the pinned actionlint");
    let current = at(&|st| matches!(st, Step::Link { path, .. } if path == "/opt/orbit-runtime/actionlint/current"))
        .unwrap();
    assert!(unpack < current);
    let links = links(&steps);
    assert_eq!(
        links["/opt/orbit-runtime/actionlint/current"],
        ACTIONLINT_VERSION
    );
    assert_eq!(
        links["/opt/orbit-runtime/bin/actionlint"],
        "../actionlint/current/actionlint"
    );
    let Some(Step::RuntimePrune { keep, .. }) = steps.last() else {
        panic!("the plan ends with the prune");
    };
    assert_eq!(keep.actionlint.as_deref(), Some(ACTIONLINT_VERSION));

    let prod = install(&s);
    assert!(!prod.iter().any(
        |st| matches!(st, Step::Fetch { url, .. } if url == ACTIONLINT.url)
            || matches!(st, Step::RuntimeTool(Tool::Actionlint { .. }))
            || matches!(st, Step::Link { path, .. } if path.contains("actionlint"))
    ));
    assert_eq!(Layout::of(&NodeRuntimes::default()).actionlint, None);
}

/// The runtime's `actionlint` is the one CI's tooling job installs: the same release and archive digest.
#[test]
fn the_runtime_actionlint_is_the_one_ci_lints_with() {
    let ci = include_str!("../../../../../../.github/workflows/ci.yml");
    let archive = format!("actionlint_{ACTIONLINT_VERSION}_linux_amd64.tar.gz");
    assert!(
        ci.contains(&format!("archive={archive}\n")),
        "ci.yml installs another actionlint"
    );
    assert!(ci.contains(&format!("/download/v{ACTIONLINT_VERSION}/$archive")));
    assert!(ci.contains(&format!("{}  $archive", ACTIONLINT.sha256)));
    assert!(
        ACTIONLINT
            .url
            .ends_with(&format!("/download/v{ACTIONLINT_VERSION}/{archive}"))
    );
}

/// The `actionlint` release unpacks as it is (no top folder), proves its version in a scratch home and publishes once;
/// an archive that holds another version, or no executable, publishes nothing.
#[test]
fn actionlint_unpacks_once_and_refuses_another_version() {
    let _serial = stub_runs();
    let dir = tempfile::tempdir().unwrap();
    let dir = dir.path();
    let root = dir.join("opt/orbit-runtime");
    let archive = |name: &str, line: &str, executable: bool| {
        let src = dir.join(format!("{name}.src"));
        let binary = src.join("actionlint");
        write_exec(
            &binary,
            &format!(
                "#!/bin/sh\n[ \"$1\" = --version ] || exit 6\n[ \"$HOME\" != \"{}\" ] || exit 5\nprintf '%s\\ninstalled by downloading from release page\\n' '{line}'\n",
                std::env::var("HOME").unwrap_or_default()
            ),
        );
        if !executable {
            fs::set_permissions(&binary, fs::Permissions::from_mode(0o644)).unwrap();
        }
        fs::write(src.join("LICENSE.txt"), "license").unwrap();
        let path = dir.join(name);
        // As the release lays it out: its files at the archive's top, with no folder above them.
        assert!(
            Command::new("tar")
                .arg("-czf")
                .arg(&path)
                .arg("-C")
                .arg(&src)
                .args(["actionlint", "LICENSE.txt"])
                .status()
                .unwrap()
                .success()
        );
        path
    };
    let tool = |version: &str, archive: &Path| Tool::Actionlint {
        root: root.to_str().unwrap().to_owned(),
        version: version.to_owned(),
        archive: fixture_download(archive),
    };
    let release = |version: &str| root.join("actionlint").join(version);

    let good = archive("good.tgz", "1.7.12", true);
    assert_eq!(install_tool(&tool("1.7.12", &good)), Ok(true));
    assert_eq!(names(&release("1.7.12")), ["LICENSE.txt", "actionlint"]);
    assert_eq!(mode(&release("1.7.12").join("actionlint")), 0o755);
    assert!(!root.join("actionlint/.1.7.12.stage").exists());
    // A complete release is not unpacked again.
    assert_eq!(install_tool(&tool("1.7.12", &good)), Ok(false));

    for (name, line, executable, why) in [
        ("wrong.tgz", "1.7.11", true, "holds 1.7.11"),
        ("plain.tgz", "1.7.13", false, "no executable actionlint"),
    ] {
        let bad = archive(name, line, executable);
        let error = install_tool(&tool("1.7.13", &bad)).unwrap_err();
        assert!(error.contains(why), "{name}: {error}");
        assert!(!release("1.7.13").exists(), "{name} publishes nothing");
        assert!(!root.join("actionlint/.1.7.13.stage").exists());
    }
}

fn rust_task_tool(name: &str, version: &str, root: String, archive: Download) -> Tool {
    let version = version.to_owned();
    match name {
        "mold" => Tool::Mold {
            root,
            version,
            arch: LinuxArchitecture::X86_64,
            archive,
        },
        "sccache" => Tool::Sccache {
            root,
            version,
            arch: LinuxArchitecture::X86_64,
            archive,
        },
        _ => Tool::CargoNextest {
            root,
            version,
            archive,
        },
    }
}

#[test]
fn rust_task_tools_are_pinned_and_linked_only_on_app_dev() {
    let s = settings("orbit");
    let dev = install_dev(&s);
    let prod = install(&s);
    let Some(Step::RuntimePrune { keep, .. }) = dev.last() else {
        panic!("the plan ends with the prune");
    };
    let production = Layout::of(&NodeRuntimes::default());
    assert_eq!(production.mold, None);
    assert_eq!(production.cargo_nextest, None);
    assert_eq!(production.sccache, None);
    assert_eq!(keep.sccache.as_deref(), Some(SCCACHE_VERSION));
    assert_eq!(keep.mold.as_deref(), Some(MOLD_VERSION));
    assert_eq!(keep.cargo_nextest.as_deref(), Some(CARGO_NEXTEST_VERSION));
    assert_eq!(
        MOLD.url,
        format!(
            "https://github.com/rui314/mold/releases/download/v{MOLD_VERSION}/mold-{MOLD_VERSION}-x86_64-linux.tar.gz"
        )
    );
    assert_eq!(
        CARGO_NEXTEST.url,
        format!(
            "https://github.com/nextest-rs/nextest/releases/download/cargo-nextest-{CARGO_NEXTEST_VERSION}/cargo-nextest-{CARGO_NEXTEST_VERSION}-x86_64-unknown-linux-gnu.tar.gz"
        )
    );
    assert_eq!(
        SCCACHE.url,
        format!(
            "https://github.com/mozilla/sccache/releases/download/v{SCCACHE_VERSION}/sccache-v{SCCACHE_VERSION}-x86_64-unknown-linux-musl.tar.gz"
        )
    );
    let links = links(&dev);
    for (name, version, pin) in [
        ("mold", MOLD_VERSION, MOLD),
        ("cargo-nextest", CARGO_NEXTEST_VERSION, CARGO_NEXTEST),
        ("sccache", SCCACHE_VERSION, SCCACHE),
    ] {
        let root = "/opt/orbit-runtime".to_owned();
        let archive = Download::pinned("/var/cache/orbit/runtime-parts", &pin);
        let unpack = Step::RuntimeTool(rust_task_tool(name, version, root, archive));
        assert!(dev.contains(&unpack));
        assert!(!prod.contains(&unpack));
        assert!(
            !prod
                .iter()
                .any(|st| matches!(st, Step::Link { path, .. } if path.contains(name)))
        );
    }
    assert_eq!(links["/opt/orbit-runtime/mold/current"], MOLD_VERSION);
    assert_eq!(
        links["/opt/orbit-runtime/cargo-nextest/current"],
        CARGO_NEXTEST_VERSION
    );
    assert_eq!(
        links["/opt/orbit-runtime/bin/mold"],
        "../mold/current/bin/mold"
    );
    assert_eq!(
        links["/opt/orbit-runtime/bin/ld.mold"],
        "../mold/current/bin/ld.mold"
    );
    assert_eq!(
        links["/opt/orbit-runtime/bin/cargo-nextest"],
        "../cargo-nextest/current/cargo-nextest"
    );
    assert_eq!(links["/opt/orbit-runtime/sccache/current"], SCCACHE_VERSION);
    assert_eq!(
        links["/opt/orbit-runtime/bin/sccache"],
        "../sccache/current/sccache"
    );
}

#[test]
fn rust_task_archives_verify_versions_before_publishing_once() {
    let _serial = stub_runs();
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("runtime");
    for (name, version) in [
        ("mold", MOLD_VERSION),
        ("cargo-nextest", CARGO_NEXTEST_VERSION),
        ("sccache", SCCACHE_VERSION),
    ] {
        let release = root.join(name).join(version);
        for reported in ["0.0.0", version] {
            let src = dir.path().join(format!("{name}-{reported}"));
            let (entry, binary) = if name == "mold" {
                let top = format!("mold-{version}-x86_64-linux");
                let folder = src.join(&top);
                dirs(&folder, &["bin", "lib/mold", "libexec/mold"]);
                symlink("mold", folder.join("bin/ld.mold")).unwrap();
                symlink("../../bin/mold", folder.join("libexec/mold/ld")).unwrap();
                fs::write(folder.join("lib/mold/mold-wrapper.so"), "wrapper").unwrap();
                (top, folder.join("bin/mold"))
            } else if name == "sccache" {
                let top = format!("sccache-v{version}-x86_64-unknown-linux-musl");
                dirs(&src, &[&top]);
                let binary = src.join(&top).join(name);
                (top, binary)
            } else {
                (name.to_owned(), src.join(name))
            };
            write_exec(
                &binary,
                &format!(
                    "#!/bin/sh\n[ \"$1\" = --version ] || exit 6\necho '{name} {reported} (fixture)'\n"
                ),
            );
            let archive = src.with_extension("tar.gz");
            assert!(
                Command::new("tar")
                    .arg("-czf")
                    .arg(&archive)
                    .arg("-C")
                    .arg(&src)
                    .arg(entry)
                    .status()
                    .unwrap()
                    .success()
            );
            let root = root.display().to_string();
            let tool = rust_task_tool(name, version, root, fixture_download(&archive));
            if reported == "0.0.0" {
                assert!(
                    install_tool(&tool)
                        .unwrap_err()
                        .contains("does not report version")
                );
                assert!(!release.exists());
            } else {
                assert_eq!(install_tool(&tool), Ok(true));
                assert_eq!(install_tool(&tool), Ok(false));
            }
        }
    }
    let mold = root.join("mold").join(MOLD_VERSION);
    let binary = mold.join("bin/mold");
    assert_eq!(mode(&binary), 0o755);
    for link in ["bin/ld.mold", "libexec/mold/ld"] {
        assert_eq!(mold.join(link).canonicalize().unwrap(), binary);
    }
    assert_eq!(
        mode(
            &root
                .join("cargo-nextest")
                .join(CARGO_NEXTEST_VERSION)
                .join("cargo-nextest")
        ),
        0o755
    );
}

/// `app-dev` fetches the pinned `chrome-headless-shell` ([`CHROME_HEADLESS_SHELL`]) into the parts cache, unpacks it,
/// then links `chrome-headless-shell/current`, which `CONN_OVERLAY_TEST_CHROME` names; nothing in `bin` links to it,
/// since it runs from its own folder. `app-prod` installs none of it.
#[test]
fn only_app_dev_installs_the_pinned_chrome_headless_shell_for_overlay_tests() {
    let s = settings("orbit");
    let archive = format!(
        "/var/cache/orbit/runtime-parts/{}",
        CHROME_HEADLESS_SHELL.sha256
    );
    let steps = install_dev(&s);
    let at = |wanted: &dyn Fn(&Step) -> bool| steps.iter().position(wanted);
    let unpack = at(&|st| {
        *st == Step::RuntimeTool(Tool::ChromeHeadlessShell {
            root: "/opt/orbit-runtime".into(),
            version: CHROME_HEADLESS_SHELL_VERSION.into(),
            arch: LinuxArchitecture::X86_64,
            archive: Download {
                url: CHROME_HEADLESS_SHELL.url.to_owned(),
                sha256: CHROME_HEADLESS_SHELL.sha256.to_owned(),
                dest: archive.clone(),
            },
        })
    })
    .expect("app-dev unpacks the pinned chrome-headless-shell");
    let current = at(&|st| matches!(st, Step::Link { path, .. } if path == "/opt/orbit-runtime/chrome-headless-shell/current"))
        .unwrap();
    assert!(unpack < current);
    let links = links(&steps);
    assert_eq!(
        links["/opt/orbit-runtime/chrome-headless-shell/current"],
        CHROME_HEADLESS_SHELL_VERSION
    );
    assert!(
        !links
            .keys()
            .any(|path| path.starts_with("/opt/orbit-runtime/bin/chrome"))
    );
    assert_eq!(
        chrome_headless_shell(&root(&s)),
        "/opt/orbit-runtime/chrome-headless-shell/current/chrome-headless-shell"
    );
    let Some(Step::RuntimePrune { keep, .. }) = steps.last() else {
        panic!("the plan ends with the prune");
    };
    assert_eq!(
        keep.chrome_headless_shell.as_deref(),
        Some(CHROME_HEADLESS_SHELL_VERSION)
    );

    let prod = install(&s);
    assert!(!prod.iter().any(
        |st| matches!(st, Step::Fetch { url, .. } if url == CHROME_HEADLESS_SHELL.url)
            || matches!(st, Step::RuntimeTool(Tool::ChromeHeadlessShell { .. }))
            || matches!(st, Step::Link { path, .. } if path.contains("chrome"))
    ));
    assert_eq!(
        Layout::of(&NodeRuntimes::default()).chrome_headless_shell,
        None
    );
}

/// The runtime's `chrome-headless-shell` is the release Conn Server's preview browser pins: the same version, archive
/// and digest.
#[test]
fn the_runtime_chrome_headless_shell_is_the_one_conn_preview_pins() {
    let pin: serde_json::Value = serde_json::from_str(include_str!(
        "../../../../../../conn/apps/server/crates/conn-preview/chrome.json"
    ))
    .unwrap();
    assert_eq!(pin["version"], CHROME_HEADLESS_SHELL_VERSION);
    assert_eq!(pin["platform"], "linux64");
    assert_eq!(pin["url"], CHROME_HEADLESS_SHELL.url);
    assert_eq!(pin["sha256"], CHROME_HEADLESS_SHELL.sha256);
}

/// The `chrome-headless-shell` release unpacks without its top folder, keeps its libraries and resources beside the
/// binary and publishes once, without running it; an archive whose binary is no x86-64 ELF executable publishes
/// nothing.
#[test]
fn chrome_headless_shell_unpacks_once_and_refuses_a_binary_that_is_no_elf() {
    use std::io::Write as _;
    use zip::write::SimpleFileOptions;

    let dir = tempfile::tempdir().unwrap();
    let dir = dir.path();
    let root = dir.join("opt/orbit-runtime");
    let mut elf = b"\x7fELF\x02\x01\x01\0\0\0\0\0\0\0\0\0\x02\0".to_vec();
    elf.extend_from_slice(&62u16.to_le_bytes());
    let archive = |name: &str, binary: &[u8]| {
        let path = dir.join(name);
        let mut writer = zip::ZipWriter::new(fs::File::create(&path).unwrap());
        for (entry, body, mode) in [
            ("chrome-headless-shell", binary, 0o755),
            ("libEGL.so", b"lib".as_slice(), 0o644),
            ("locales/en-US.pak", b"pak".as_slice(), 0o644),
        ] {
            writer
                .start_file(
                    format!("chrome-headless-shell-linux64/{entry}"),
                    SimpleFileOptions::default().unix_permissions(mode),
                )
                .unwrap();
            writer.write_all(body).unwrap();
        }
        writer.finish().unwrap();
        path.to_string_lossy().into_owned()
    };
    let tool = |version: &str, archive: String| Tool::ChromeHeadlessShell {
        root: root.to_string_lossy().into_owned(),
        version: version.into(),
        arch: LinuxArchitecture::X86_64,
        archive: fixture_download(Path::new(&archive)),
    };
    let good = archive("good.zip", &elf);
    assert_eq!(install_tool(&tool("157.0.8103.78", good.clone())), Ok(true));
    let installed = root.join("chrome-headless-shell/157.0.8103.78");
    assert_eq!(
        fs::read(installed.join("chrome-headless-shell")).unwrap(),
        elf
    );
    let mode = fs::metadata(installed.join("chrome-headless-shell"))
        .unwrap()
        .permissions()
        .mode();
    assert_eq!(mode & 0o111, 0o111);
    assert_eq!(fs::read(installed.join("libEGL.so")).unwrap(), b"lib");
    assert_eq!(
        fs::read(installed.join("locales/en-US.pak")).unwrap(),
        b"pak"
    );
    assert_eq!(install_tool(&tool("157.0.8103.78", good)), Ok(false));

    let script = archive("script.zip", b"#!/bin/sh\necho 157.0.8103.79\n");
    let error = install_tool(&tool("157.0.8103.79", script)).unwrap_err();
    assert!(error.contains("no executable x86-64"), "{error}");
    assert!(!root.join("chrome-headless-shell/157.0.8103.79").exists());
    assert!(
        !root
            .join("chrome-headless-shell/.157.0.8103.79.stage")
            .exists()
    );
}

#[test]
fn arm64_app_dev_uses_verified_native_tools_providers_bun_and_php() {
    let mut s = settings("orbit").with_role_settings(&orbit_proto::RoleSettings {
        linux_architecture: Some(LinuxArchitecture::Aarch64),
        ..Default::default()
    });
    s.provider_clis = Some(orbit_proto::provider_cli::ApprovedSet::core());
    s.runtimes = Some(NodeRuntimes {
        php: [pins::PHP_DEFAULT.to_owned()].into(),
        bun: [pins::BUN_DEFAULT.to_owned()].into(),
    });
    let steps = install_dev(&s);
    let links = links(&steps);
    let view = Layout::of_for(&s.runtimes(), LinuxArchitecture::Aarch64).view;
    assert_eq!(
        links[format!(
            "/opt/orbit-runtime/{view}/node/node-v{}-linux-arm64",
            pins::NODE_VERSION
        )
        .as_str()],
        format!("../../node/{}", pins::NODE_VERSION)
    );
    assert_eq!(
        links["/opt/orbit-runtime/vite-plus-home"],
        format!(
            "vite-plus/{}",
            vite_plus_home_id_for(LinuxArchitecture::Aarch64)
        )
    );
    assert_ne!(
        vite_plus_home_id_for(LinuxArchitecture::Aarch64),
        vite_plus_home_id_for(LinuxArchitecture::X86_64)
    );
    let inputs: Vec<(&str, &str)> = steps
        .iter()
        .filter_map(|st| match st {
            Step::RuntimeTool(tool) => {
                let (_, part) = tool.input();
                Some((part.url.as_str(), part.sha256.as_str()))
            }
            Step::RuntimeAgentCli { archive, .. } => {
                Some((archive.url.as_str(), archive.sha256.as_str()))
            }
            Step::RuntimeRelease { archive, .. } => archive
                .as_ref()
                .map(|archive| (archive.url.as_str(), archive.sha256.as_str())),
            _ => None,
        })
        .collect();
    let bun_arm64 = pins::bun(pins::BUN_DEFAULT)
        .unwrap()
        .for_arch(LinuxArchitecture::Aarch64)
        .unwrap();
    let php_arm64 = pins::php(pins::PHP_DEFAULT)
        .unwrap()
        .for_arch(LinuxArchitecture::Aarch64)
        .unwrap();
    let nats_arm64 = ServerBinary::pinned_for(LinuxArchitecture::Aarch64);
    for (url, sha256) in [
        (pins::NODE_LINUX_ARM64.url, pins::NODE_LINUX_ARM64.sha256),
        (
            pins::VP_CLI_LINUX_ARM64.url,
            pins::VP_CLI_LINUX_ARM64.sha256,
        ),
        (
            pins::CLAUDE_CODE_LINUX_ARM64.url,
            pins::CLAUDE_CODE_LINUX_ARM64.sha256,
        ),
        (pins::CODEX_LINUX_ARM64.url, pins::CODEX_LINUX_ARM64.sha256),
        (pins::AGY_LINUX_ARM64.url, pins::AGY_LINUX_ARM64.sha256),
        (pins::GROK_LINUX_ARM64.url, pins::GROK_LINUX_ARM64.sha256),
        (bun_arm64.url, bun_arm64.sha256),
        (php_arm64.url, php_arm64.sha256),
        (nats_arm64.url.as_str(), nats_arm64.sha256.as_str()),
        (ACTIONLINT_LINUX_ARM64.url, ACTIONLINT_LINUX_ARM64.sha256),
        (MOLD_LINUX_ARM64.url, MOLD_LINUX_ARM64.sha256),
        (
            CARGO_NEXTEST_LINUX_ARM64.url,
            CARGO_NEXTEST_LINUX_ARM64.sha256,
        ),
        (SCCACHE_LINUX_ARM64.url, SCCACHE_LINUX_ARM64.sha256),
        (
            CHROME_HEADLESS_SHELL_LINUX_ARM64.url,
            CHROME_HEADLESS_SHELL_LINUX_ARM64.sha256,
        ),
    ] {
        assert!(
            inputs.contains(&(url, sha256)),
            "missing ARM64 pin {url} ({sha256})"
        );
    }
    // Never substitute x86_64 binaries on Linux ARM64.
    let php_x64 = pins::php(pins::PHP_DEFAULT).unwrap().artifact;
    for x64 in [
        pins::NODE.url,
        pins::VP_CLI.url,
        pins::CLAUDE_CODE.url,
        pins::CODEX.url,
        pins::AGY.url,
        pins::GROK.url,
        php_x64.url,
        ACTIONLINT.url,
        MOLD.url,
        CARGO_NEXTEST.url,
        SCCACHE.url,
        CHROME_HEADLESS_SHELL.url,
    ] {
        assert!(
            !inputs.iter().any(|&(url, _)| url == x64),
            "unexpected x86_64 artifact on ARM64: {x64}"
        );
    }
    // An absent pin must still fail before the agent changes the node.
    let mut php = steps
        .into_iter()
        .find(|step| {
            matches!(
                step,
                Step::RuntimeRelease {
                    language: Language::Php,
                    arch: LinuxArchitecture::Aarch64,
                    archive: Some(_),
                    ..
                }
            )
        })
        .expect("ARM64 PHP release");
    if let Step::RuntimeRelease { archive, .. } = &mut php {
        *archive = None;
    }
    let err = super::super::prerequisites::check_paths(&[php]).unwrap_err();
    assert_eq!(err.code(), "role.prerequisite_conflict");
    assert!(err.message().contains("linux-aarch64"), "{err}");

    // A Bun-only node requests no PHP archive.
    s.runtimes = Some(NodeRuntimes {
        php: Default::default(),
        bun: [pins::BUN_DEFAULT.to_owned()].into(),
    });
    let bun_only = install_dev(&s);
    assert!(!bun_only.iter().any(|st| matches!(
        st,
        Step::RuntimeRelease {
            language: Language::Php,
            ..
        }
    )));
}

#[test]
fn chrome_headless_shell_arm64_accepts_aarch64_elf_and_rejects_x86_64_elf() {
    use std::io::Write as _;
    use zip::write::SimpleFileOptions;

    let dir = tempfile::tempdir().unwrap();
    let dir = dir.path();
    let root = dir.join("opt/orbit-runtime");
    let make_elf = |machine: u16| {
        let mut elf = b"\x7fELF\x02\x01\x01\0\0\0\0\0\0\0\0\0\x02\0".to_vec();
        elf.extend_from_slice(&machine.to_le_bytes());
        elf
    };
    let archive = |name: &str, binary: &[u8]| {
        let path = dir.join(name);
        let mut writer = zip::ZipWriter::new(fs::File::create(&path).unwrap());
        writer
            .start_file(
                "chrome-headless-shell-linux-arm64/chrome-headless-shell",
                SimpleFileOptions::default().unix_permissions(0o755),
            )
            .unwrap();
        writer.write_all(binary).unwrap();
        writer.finish().unwrap();
        path
    };
    let good = archive("arm64.zip", &make_elf(183));
    let tool = Tool::ChromeHeadlessShell {
        root: root.to_string_lossy().into_owned(),
        version: "157.0.8103.78".into(),
        arch: LinuxArchitecture::Aarch64,
        archive: fixture_download(&good),
    };
    assert_eq!(install_tool(&tool), Ok(true));

    let wrong = archive("x64.zip", &make_elf(62));
    let bad_tool = Tool::ChromeHeadlessShell {
        root: root.to_string_lossy().into_owned(),
        version: "157.0.8103.79".into(),
        arch: LinuxArchitecture::Aarch64,
        archive: fixture_download(&wrong),
    };
    let err = install_tool(&bad_tool).unwrap_err();
    assert!(err.contains("no executable aarch64"), "{err}");
    assert!(!root.join("chrome-headless-shell/157.0.8103.79").exists());
}

#[test]
fn provider_cli_install_native_targets_digest_repair_and_live_references() {
    use orbit_agent::provider_cli::{self, Target};
    use std::{io::Write as _, process::Stdio};
    let set = orbit_proto::provider_cli::ApprovedSet::core();
    for (linux, mac) in Target::LinuxX64
        .pins(&set)
        .into_iter()
        .zip(Target::DarwinArm64.pins(&set))
    {
        assert_eq!((linux.cli, &linux.version), (mac.cli, &mac.version));
        assert_ne!(linux.artifact.sha256, mac.artifact.sha256);
        assert!(mac.artifact.url.contains("darwin") || mac.artifact.url.contains("mac"));
    }
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("runtime");
    let grok = root.join("grok");
    let source = dir.path().join("download");
    let install =
        |v: &str, hash: &str| provider_cli::install(AgentCli::Grok, &root, v, hash, &source);
    let switch = |v: &str| provider_cli::switch(&grok.join("current"), v, AgentCli::Grok).unwrap();
    let launch = root.join("bin/grok");
    compile_stub(
        &source,
        r#"
        if (argc > 1) return write(1, "grok 1.0.0", 10) != 10;
        char b;
        while (read(0, &b, 1) == 1) if (write(1, &b, 1) != 1) return 1;
        return 0;
    "#,
    );
    assert_eq!(install("1.0.0", &sha256(&source)), Ok(true));
    assert!(switch("1.0.0"));
    provider_cli::switch(&launch, &AgentCli::Grok.bin_target(), AgentCli::Grok).unwrap();
    let mut child = Command::new(&launch)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    for version in ["1.1.0", "1.2.0"] {
        native_stub(&source, &format!("echo grok {version}"));
        let hash = sha256(&source);
        assert!(install(version, "bad hash").is_err());
        assert_eq!(install(version, &hash), Ok(true));
        assert!(switch(version));
        provider_cli::switch(&launch, &AgentCli::Grok.bin_target(), AgentCli::Grok).unwrap();
    }
    assert_eq!(
        fs::read_link(grok.join("previous")).unwrap(),
        Path::new("1.1.0")
    );
    let hash = sha256(&source);
    let current = grok.join("1.2.0/grok");
    fs::write(&current, b"corrupt").unwrap();
    assert!(!provider_cli::installed(
        &root,
        AgentCli::Grok,
        "1.2.0",
        &hash
    ));
    assert_eq!(install("1.2.0", &hash), Ok(true));
    assert_eq!(sha256(&launch), hash);
    assert_eq!(install("1.2.0", &hash), Ok(false));
    let mut wrong = fs::read(&source).unwrap();
    wrong[18] = 183;
    fs::write(&source, wrong).unwrap();
    assert!(
        install("1.3.0", &sha256(&source))
            .unwrap_err()
            .contains("native target")
    );
    assert_eq!(sha256(&launch), hash);

    // Keep an old executable mapped through two further activations and a
    // separate Incus disk reference. Only the unreferenced release is stale.
    let old = grok.join("1.0.0/grok");
    let exe = fs::read_link(format!("/proc/{}/exe", child.id())).unwrap();
    assert_eq!(exe, old);
    let mut refs = refs_from_processes(&root, &[exe.display().to_string()]);
    dirs(&root, &["grok/0.8.0", "grok/0.9.0"]);
    refs.extend(refs_from_instances_json(&root,&[serde_json::json!({"expanded_devices":{"pinned":{"type":"disk","source":grok.join("0.9.0")}}})]));
    let keep = Layout::of(&NodeRuntimes::default());
    assert!(prune_runtime_tree(&root, &keep, &refs));
    assert!(!grok.join("0.8.0").exists());
    for name in ["0.9.0", "1.0.0", "1.1.0", "1.2.0"] {
        assert!(grok.join(name).is_dir())
    }
    child
        .stdin
        .take()
        .unwrap()
        .write_all(b"still running")
        .unwrap();
    assert_eq!(child.wait_with_output().unwrap().stdout, b"still running");
}

/// A synthetic approved set whose versions differ from the recipe this Agent was built with.
fn approved_elsewhere() -> orbit_proto::provider_cli::ApprovedSet {
    let mut set = orbit_proto::provider_cli::ApprovedSet::core();
    set.claude.version = "9.9.9".into();
    set.claude.linux_x64.url = "https://registry.npmjs.org/@anthropic-ai/claude-code-linux-x64/-/claude-code-linux-x64-9.9.9.tgz".into();
    set.claude.linux_x64.sha256 = "ab".repeat(32);
    set.validate().unwrap();
    set
}

#[test]
fn app_roles_install_only_the_hubs_approved_provider_clis() {
    let agent_clis = |steps: &[Step]| -> Vec<(AgentCli, String, String)> {
        steps
            .iter()
            .filter_map(|step| match step {
                Step::RuntimeAgentCli {
                    cli,
                    version,
                    archive,
                    ..
                } => Some((*cli, version.clone(), archive.sha256.clone())),
                _ => None,
            })
            .collect()
    };
    // Without an order the node keeps what it has: no CLI step, no CLI link.
    let mut s = settings("orbit");
    for steps in [install(&s), install_dev(&s)] {
        assert!(agent_clis(&steps).is_empty());
        let links = links(&steps);
        for cli in AgentCli::ALL {
            assert!(
                !links.contains_key(format!("/opt/orbit-runtime/bin/{}", cli.folder()).as_str())
            );
        }
    }
    assert!(
        Layout::of(&NodeRuntimes::default())
            .with_providers(None)
            .providers
            .is_empty()
    );

    let set = approved_elsewhere();
    assert_ne!(set.claude.version, orbit_agent::pins::CLAUDE_CODE_VERSION);
    s.provider_clis = Some(set.clone());
    for steps in [install(&s), install_dev(&s)] {
        let planned = agent_clis(&steps);
        assert_eq!(planned.len(), 4);
        assert_eq!(
            planned[0],
            (AgentCli::Claude, "9.9.9".to_owned(), "ab".repeat(32))
        );
        assert_eq!(planned[3].2, set.grok.linux_x64.sha256);
        assert_eq!(links(&steps)["/opt/orbit-runtime/claude/current"], "9.9.9");
    }
    let keep = Layout::of(&NodeRuntimes::default()).with_providers(Some(&set));
    assert_eq!(keep.providers["claude"], "9.9.9");
}

#[test]
fn going_back_to_the_previous_approved_release_sticks_without_a_download() {
    use orbit_agent::provider_cli::{self, Pin};
    let _stubs = stub_runs();
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("runtime");
    let cache = dir.path().join("cache");
    for path in [&root, &root.join("bin"), &cache] {
        fs::create_dir_all(path).unwrap();
        fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
    }
    let (root_s, cache_s) = (root.display().to_string(), cache.display().to_string());
    let grok = |version: &str| {
        let staged = dir.path().join("stub");
        native_stub(&staged, &format!("echo grok {version}"));
        let sha256 = sha256(&staged);
        fs::rename(&staged, cache.join(&sha256)).unwrap();
        Pin {
            cli: AgentCli::Grok,
            version: version.into(),
            artifact: orbit_proto::provider_cli::Artifact {
                // Never reachable: a release must come from the cache or the disk.
                url: "http://offline.invalid/agent-host".into(),
                sha256,
            },
        }
    };
    let activate = |pin: &Pin| {
        let mut run = super::super::Run::default();
        run.providers(&root_s, &cache_s, std::slice::from_ref(pin))
            .map(|()| run.provider_changed)
    };
    let (old, new) = (grok("1.0.0"), grok("1.1.0"));
    assert!(activate(&old).unwrap());
    assert!(activate(&new).unwrap());
    assert_eq!(
        provider_cli::active(&root, AgentCli::Grok).as_deref(),
        Some("1.1.0")
    );
    // Every download is gone: going back must use the release still on disk.
    for entry in fs::read_dir(&cache).unwrap() {
        fs::remove_file(entry.unwrap().path()).unwrap();
    }
    assert!(activate(&old).unwrap());
    assert_eq!(
        provider_cli::active(&root, AgentCli::Grok).as_deref(),
        Some("1.0.0")
    );
    assert_eq!(
        fs::read_link(root.join("grok/previous")).unwrap(),
        Path::new("1.1.0")
    );
    // Repeated converges and prunes leave the earlier release active, and keep the later one for the way forward.
    for _ in 0..2 {
        assert!(!activate(&old).unwrap());
    }
    let mut keep = Layout::of(&NodeRuntimes::default());
    keep.providers.insert("grok".into(), "1.0.0".into());
    prune_runtime_tree(&root, &keep, &RuntimeRefs::default());
    assert_eq!(
        provider_cli::active(&root, AgentCli::Grok).as_deref(),
        Some("1.0.0")
    );
    assert!(root.join("grok/1.1.0/grok").is_file());

    // A download that does not match its digest is refused before unpacking and never activated.
    let bad = grok("1.2.0");
    fs::write(cache.join(&bad.artifact.sha256), b"tampered").unwrap();
    let mut run = super::super::Run::default();
    let error = run
        .providers(&root_s, &cache_s, std::slice::from_ref(&bad))
        .unwrap_err();
    assert_eq!(error.code(), orbit_proto::provider_cli::INSTALL_FAILED);
    assert!(run.provider_failure.is_some());
    assert_eq!(
        run.take_problems(),
        ["grok 1.2.0: conn.provider_install_failed"]
    );
    assert!(!root.join("grok/1.2.0").exists());
    assert_eq!(
        provider_cli::active(&root, AgentCli::Grok).as_deref(),
        Some("1.0.0")
    );
}

/// A fresh node whose first download fails has no such CLI: a turn that needs it waits, one that does not goes ahead,
/// and the next attempt of the same set lets it through.
#[test]
fn a_cold_install_with_a_failed_download_holds_agent_work_until_the_retry_succeeds() {
    use orbit_agent::{
        conn_guest::missing_cli,
        provider_cli::{Pin, active_drivers},
    };
    let _stubs = stub_runs();
    let dir = tempfile::tempdir().unwrap();
    let (root, cache) = (dir.path().join("runtime"), dir.path().join("cache"));
    fs::create_dir_all(root.join("bin")).unwrap();
    fs::create_dir_all(&cache).unwrap();
    let download = dir.path().join("agent-host");
    native_stub(&download, "echo grok 1.0.0");
    let pin = Pin {
        cli: AgentCli::Grok,
        version: "1.0.0".into(),
        artifact: orbit_proto::provider_cli::Artifact {
            // Refused without a request: only the cache can serve it.
            url: "http://offline.invalid/agent-host".into(),
            sha256: sha256(&download),
        },
    };
    let config = serde_json::json!({
        "providers": [
            {"instanceId": "grok", "driver": "grok", "enabled": true},
            {"instanceId": "own", "driver": "grok", "enabled": true},
        ],
        "settings": {"providerInstances": {"own": {"config": {"binaryPath": "/user/grok"}}}},
    });
    let attempt = || {
        super::super::Run::default().providers(
            root.to_str().unwrap(),
            cache.to_str().unwrap(),
            std::slice::from_ref(&pin),
        )
    };
    let missing = |provider| missing_cli(&config, &active_drivers(&root), provider);

    assert_eq!(
        attempt().unwrap_err().code(),
        orbit_proto::provider_cli::INSTALL_FAILED
    );
    assert!(fs::symlink_metadata(root.join("bin/grok")).is_err());
    assert_eq!(missing("grok"), Some(AgentCli::Grok));
    assert_eq!(missing("own"), None);

    fs::rename(&download, cache.join(&pin.artifact.sha256)).unwrap();
    attempt().unwrap();
    assert_eq!(missing("grok"), None);
}
