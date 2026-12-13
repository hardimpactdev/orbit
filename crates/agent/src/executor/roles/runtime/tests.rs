use std::fs;
use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::Path;
use std::process::Command;

use super::*;
use crate::executor::roles::tests::settings;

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

/// The Vite+ home follows the `vp` release and Node alone: no lock file of our own goes into it.
#[test]
fn the_vite_plus_home_follows_the_vp_release_and_node() {
    assert_eq!(
        vite_plus_home_id(),
        short_digest(&[pins::VP_CLI.sha256, pins::NODE.sha256])
    );
    assert!(!TOOLS.contains("npm ci"), "the build must not run npm");
    assert!(
        !TOOLS.contains("package-lock"),
        "the build must not read a lock of ours"
    );
}

#[test]
fn a_node_without_instances_installs_the_default_php_minor_alone() {
    let s = settings("orbit");
    let steps = install(&s);
    let fetched: Vec<&str> = steps
        .iter()
        .filter_map(|st| match st {
            Step::Fetch { url, .. } => Some(url.as_str()),
            _ => None,
        })
        .collect();
    let php = pins::php(pins::PHP_DEFAULT).unwrap();
    assert_eq!(
        fetched,
        [
            pins::COMPOSER.url,
            pins::NODE.url,
            pins::VP_CLI.url,
            PHPACTOR.url,
            pins::CLAUDE_CODE.url,
            pins::CODEX.url,
            php.artifact.url,
        ]
    );
    let scripts: Vec<&str> = steps
        .iter()
        .filter_map(|st| match st {
            Step::Script { name, .. } => Some(*name),
            _ => None,
        })
        .collect();
    assert_eq!(scripts, ["runtime-build", "runtime-php"]);
    // Claude Code and Codex unpack in Rust, each before the links that name it, and the plan stays deterministic.
    let position = |wanted: &dyn Fn(&Step) -> bool| steps.iter().position(wanted).unwrap();
    for (cli, version) in [
        (AgentCli::Claude, pins::CLAUDE_CODE_VERSION),
        (AgentCli::Codex, pins::CODEX_VERSION),
    ] {
        let unpack = position(&|st| {
            matches!(st, Step::RuntimeAgentCli { cli: c, root, version: v, archive }
                if *c == cli && root == "/opt/orbit-runtime" && v == version
                    && archive.starts_with("/var/cache/orbit/runtime-parts/"))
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
            cache_dir: "/var/cache/orbit/runtime-parts".into(),
            keep: Box::new(Layout::of(&NodeRuntimes::default())),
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
    let unpack = at(
        &|st| matches!(st, Step::Script { name: "runtime-php", args, .. } if args[1] == php.version),
    );
    let check = at(&|st| {
        matches!(st, Step::RuntimeCheck { php_dir, minor }
            if php_dir == &format!("/opt/orbit-runtime/php/{}", php.version) && minor == php.minor)
    });
    let flip = at(&|st| {
        matches!(st, Step::Link { path, target }
            if path == &format!("/opt/orbit-runtime/php/{}", php.minor) && target == php.version)
    });
    assert!(unpack < check && check < flip);
    let bun_unpack = at(
        &|st| matches!(st, Step::Script { name: "runtime-bun", args, .. } if args[1] == bun.version),
    );
    let bun_flip = at(&|st| {
        matches!(st, Step::Link { path, target }
            if path == &format!("/opt/orbit-runtime/bun/{}", bun.minor) && target == bun.version)
    });
    assert!(bun_unpack < bun_flip);
    let links = links(&steps);
    assert_eq!(
        links["/opt/orbit-runtime/bin/bunx"],
        format!("../bun/{}/bin/bunx", bun.minor)
    );
    let Some(Step::RuntimePrune { keep, .. }) = steps.last() else {
        panic!("{steps:?}")
    };
    assert_eq!(keep.bun[bun.minor], bun.version);
    assert!(keep.cache_files.contains(bun.artifact.sha256));
    assert!(keep.cache_files.contains(php.artifact.sha256));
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

fn run_script(body: &str, args: &[&str]) -> std::process::Output {
    Command::new("sh")
        .args(["-c", body, "sh"])
        .args(args)
        .output()
        .unwrap()
}

/// Runs `runtime-build.sh` with stubbed Composer, Node and vp archives. The stub `vp` does what `vp`'s own setup does
/// (installs `vite-plus` into `<home>/<version>` and links `bin/vp`), and records the Node version it was asked to
/// install with and its `HOME`. The stub `npm` fails, so any npm use fails the build.
#[test]
fn runtime_build_sets_up_vite_plus_with_vp_alone_and_one_unpacked_node() {
    let dir = tempfile::tempdir().unwrap();
    let dir = dir.path();
    let src = dir.join("src");
    let root = dir.join("opt/orbit-runtime");
    let record = dir.join("vp-setup");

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

    let home_id = vite_plus_home_id();
    let args = [
        root.to_str().unwrap(),
        pins::COMPOSER_VERSION,
        composer.to_str().unwrap(),
        node_ver,
        node_archive.to_str().unwrap(),
        vp_ver,
        vp_archive.to_str().unwrap(),
        &home_id,
    ];
    let out = run_script(TOOLS, &args);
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

    assert!(
        root.join(format!("composer/{}/composer.phar", pins::COMPOSER_VERSION))
            .is_file()
    );
    assert!(root.join(format!("node/{node_ver}/bin/node")).is_file());
    assert!(root.join(format!("vp/{vp_ver}/vp")).is_file());
    let vp_home = root.join("vite-plus").join(&home_id);
    assert!(vp_home.join(".complete").is_file());
    assert!(
        vp_home
            .join(format!("{vp_ver}/node_modules/vite-plus/package.json"))
            .is_file()
    );
    // The home's bundled Node is the shared unpacked Node, not a second copy.
    assert_eq!(
        fs::read_link(vp_home.join(format!("js_runtime/node/{node_ver}"))).unwrap(),
        Path::new(&format!("../../../../node/{node_ver}"))
    );
    assert!(
        vp_home
            .join(format!("js_runtime/node/{node_ver}/bin/node"))
            .is_file()
    );
    assert_eq!(
        linked_node_versions(&vp_home),
        BTreeSet::from([node_ver.to_owned()])
    );

    // A second run reports unchanged.
    let again = run_script(TOOLS, &args);
    assert!(again.status.success());
    assert_eq!(String::from_utf8_lossy(&again.stdout).trim(), "unchanged");
}

#[test]
fn runtime_php_unpacks_a_patch_once_and_refuses_a_build_without_frankenphp() {
    let dir = tempfile::tempdir().unwrap();
    let dir = dir.path();
    let root = dir.join("opt/orbit-runtime");
    let src = dir.join("php");
    write_exec(&src.join("bin/php"), "#!/bin/sh\necho php\n");
    write_exec(&src.join("bin/frankenphp"), "#!/bin/sh\necho frankenphp\n");
    let archive = dir.join("php.tar.gz");
    tar(&["-czf"], &archive, &src, ".");
    let args = [root.to_str().unwrap(), "8.5.13", archive.to_str().unwrap()];
    let out = run_script(PHP, &args);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), "changed");
    assert!(root.join("php/8.5.13/bin/frankenphp").is_file());
    assert_eq!(
        String::from_utf8_lossy(&run_script(PHP, &args).stdout).trim(),
        "unchanged"
    );

    fs::remove_file(src.join("bin/frankenphp")).unwrap();
    let broken = dir.join("broken.tar.gz");
    tar(&["-czf"], &broken, &src, ".");
    let out = run_script(
        PHP,
        &[root.to_str().unwrap(), "8.4.1", broken.to_str().unwrap()],
    );
    assert!(!out.status.success());
    assert!(!root.join("php/8.4.1").exists());
    assert!(!root.join("php/.8.4.1.stage").exists());
}

/// Runs `runtime-bun.sh` with a stub Bun release zip. Needs `unzip` and Python's `zipfile` to make the zip.
#[test]
fn runtime_bun_unpacks_bun_and_bunx_and_proves_the_version() {
    let tools = ["unzip", "python3"];
    if tools.iter().any(|t| {
        Command::new("sh")
            .args(["-c", &format!("command -v {t}")])
            .output()
            .map_or(true, |o| !o.status.success())
    }) {
        eprintln!("unzip or python3 missing; skipping the Bun unpack check");
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let dir = dir.path();
    let root = dir.join("opt/orbit-runtime");
    let zip = |name: &str, version: &str| {
        let path = dir.join(name);
        let script = format!(
            "import zipfile,sys\nz=zipfile.ZipFile(sys.argv[1],'w')\ni=zipfile.ZipInfo('bun-linux-x64-baseline/bun')\ni.external_attr=0o755<<16\nz.writestr(i,'#!/bin/sh\\necho {version}\\n')\nz.close()\n"
        );
        assert!(
            Command::new("python3")
                .args(["-I", "-c", &script])
                .arg(&path)
                .status()
                .unwrap()
                .success()
        );
        path
    };
    let good = zip("bun.zip", "1.4.5");
    let out = run_script(
        BUN,
        &[root.to_str().unwrap(), "1.4.5", good.to_str().unwrap()],
    );
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), "changed");
    assert!(root.join("bun/1.4.5/bin/bun").is_file());
    assert_eq!(
        fs::read_link(root.join("bun/1.4.5/bin/bunx")).unwrap(),
        Path::new("bun")
    );
    // An archive that holds another version is refused and leaves nothing.
    let wrong = zip("wrong.zip", "1.3.0");
    let out = run_script(
        BUN,
        &[root.to_str().unwrap(), "1.4.6", wrong.to_str().unwrap()],
    );
    assert!(!out.status.success());
    assert!(!root.join("bun/1.4.6").exists());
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
        claude: "2.1.337".into(),
        codex: "0.177.1".into(),
        vp_home_id: "11111111111a".into(),
        view: "aaaaaaaaaaa1".into(),
        cache_files: BTreeSet::new(),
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
fn runtime_prune_fails_closed_when_proc_or_incus_inspection_fails() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("opt/orbit-runtime");
    let cache_dir = dir.path().join("runtime-parts");
    dirs(&root, &["php/8.5.13", "php/8.4.10", "ccccccccccc3"]);
    symlink("8.4.10", root.join("php/8.4")).unwrap();
    fs::create_dir_all(&cache_dir).unwrap();
    fs::write(cache_dir.join("stale"), b"old").unwrap();
    let keep = layout(&[("8.5", "8.5.13")], &[]);
    let untouched = |why: &str| {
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
        prune_with(
            &root,
            &cache_dir,
            &keep,
            &missing_proc,
            &absent_socket,
            &no_incus
        ),
        Ok(false)
    );
    untouched("must not prune when /proc fails");

    // 2. A process whose `/proc` entry cannot be read (not one that exited mid-scan) skips pruning completely.
    let proc_dir = dir.path().join("proc");
    fs::create_dir_all(proc_dir.join("41")).unwrap();
    fs::write(proc_dir.join("41/exe"), b"not a link").unwrap();
    assert_eq!(
        prune_with(
            &root,
            &cache_dir,
            &keep,
            &proc_dir,
            &absent_socket,
            &no_incus
        ),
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
        prune_with(
            &root,
            &cache_dir,
            &keep,
            &proc_dir,
            &absent_socket,
            &incus_dir
        ),
        Ok(false)
    );
    untouched("must not prune when the incus socket is missing");

    // 4. Incus socket present but query fails skips pruning completely.
    let fake = orbit_incus::fake::Fake::new();
    let socket = fake.socket();
    assert_eq!(
        prune_with(
            &root,
            &cache_dir,
            &keep,
            &proc_dir,
            Path::new(&socket),
            &no_incus
        ),
        Ok(false)
    );
    untouched("must not prune when the incus query fails");

    // 5. Incus returns malformed non-array JSON: still fails closed.
    fake.insert(
        "/1.0/instances?all-projects=true&recursion=1",
        serde_json::json!({"not": "an array"}),
    );
    assert_eq!(
        prune_with(
            &root,
            &cache_dir,
            &keep,
            &proc_dir,
            Path::new(&socket),
            &no_incus
        ),
        Ok(false)
    );
    untouched("must not prune on a malformed incus answer");

    // 6. A container that records PHP 8.4 keeps it.
    fake.insert(
        "/1.0/instances?all-projects=true&recursion=1",
        serde_json::json!([{"config": {"user.orbit.runtime.php": "8.4"}}]),
    );
    assert_eq!(
        prune_with(
            &root,
            &cache_dir,
            &keep,
            &proc_dir,
            Path::new(&socket),
            &no_incus
        ),
        Ok(true)
    );
    assert!(root.join("php/8.4").is_symlink() && root.join("php/8.4.10").is_dir());
    assert!(!root.join("ccccccccccc3").exists());
    assert!(!cache_dir.join("stale").exists());

    // 7. Once nothing names PHP 8.4, it goes.
    fake.insert(
        "/1.0/instances?all-projects=true&recursion=1",
        serde_json::json!([]),
    );
    assert_eq!(
        prune_with(
            &root,
            &cache_dir,
            &keep,
            &proc_dir,
            Path::new(&socket),
            &no_incus
        ),
        Ok(true)
    );
    assert!(!root.join("php/8.4").exists() && !root.join("php/8.4.10").exists());
    assert!(root.join("php/8.5.13").is_dir());
}

#[test]
fn prune_cache_dir_removes_stale_files_and_keeps_directory_and_pins() {
    let dir = tempfile::tempdir().unwrap();
    let cache_dir = dir.path().join("runtime-parts");
    fs::create_dir_all(&cache_dir).unwrap();
    fs::write(cache_dir.join("keep-sha"), b"ok").unwrap();
    fs::write(cache_dir.join("stale-sha"), b"old").unwrap();

    let keep = BTreeSet::from(["keep-sha".to_owned()]);
    assert!(prune_cache_dir(&cache_dir, &keep));
    assert!(cache_dir.is_dir());
    assert!(cache_dir.join("keep-sha").is_file());
    assert!(!cache_dir.join("stale-sha").exists());
    assert!(!prune_cache_dir(&cache_dir, &keep));
}

/// A `vp dev` server runs the shared Node (its executable lies under `node/`), yet loads its Vite+ home: its command
/// line, environment, mapped files or open files keep that home, so a `vp` or Node pin bump never prunes it under it.
#[test]
fn a_process_loading_an_older_vite_plus_home_keeps_it() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("opt/orbit-runtime");
    let proc_dir = tmp.path().join("proc");
    let cache_dir = tmp.path().join("runtime-parts");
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
    prune_with(&root, &cache_dir, &keep, &proc_dir, &socket, &no_incus).unwrap();
    for id in homes {
        assert!(root.join("vite-plus").join(id).is_dir(), "{id} must stay");
    }
    // Once the process is gone, the homes nothing uses go.
    fs::remove_dir_all(&pid).unwrap();
    assert_eq!(
        prune_with(&root, &cache_dir, &keep, &proc_dir, &socket, &no_incus),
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
const CHECK_ENV: [&str; 8] = [
    "PATH",
    "HOME",
    "CLAUDE_CONFIG_DIR",
    "DISABLE_AUTOUPDATER",
    "CODEX_HOME",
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

fn agent_cli_step(cli: AgentCli, root: &Path, version: &str, archive: &Path) -> Step {
    Step::RuntimeAgentCli {
        cli,
        root: root.to_str().unwrap().to_owned(),
        version: version.to_owned(),
        archive: archive.to_str().unwrap().to_owned(),
    }
}

/// Runs one agent CLI step through the role runner, as a converge does, and returns whether it changed anything.
fn run_agent_cli(
    cli: AgentCli,
    root: &Path,
    version: &str,
    archive: &Path,
) -> Result<bool, String> {
    let report = super::super::runner::run(&[agent_cli_step(cli, root, version, archive)])?;
    Ok(report[0]["changed"].as_bool().unwrap())
}

/// Claude Code through the runner: a fresh install, a repeat, a retry after an interrupted run, an upgrade beside the
/// live release, and refusals of a wrong version, an incomplete or unsafe archive and a publish that cannot land, each
/// of which leaves the live release, `current` and the staging name as they were.
#[test]
fn claude_code_installs_once_upgrades_beside_the_live_release_and_refuses_bad_archives() {
    let dir = tempfile::tempdir().unwrap();
    let dir = dir.path();
    let root = dir.join("opt/orbit-runtime");
    let env_log = dir.join("claude.env");
    let archive = |name: &str, line: &str, build: &dyn Fn(&Path)| {
        let src = dir.join(format!("{name}.src"));
        write_exec(
            &src.join("package/claude"),
            &cli_stub(&env_log, &["CLAUDE_CONFIG_DIR"], line),
        );
        fs::write(src.join("package/package.json"), "{}").unwrap();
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

    // Refusals: nothing published, nothing staged, `current` unchanged. A failing step stops the run before the link
    // that would name its release.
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
        (wrong.as_path(), "holds 2.1.336 (Claude Code)"),
        (silent.as_path(), "holds "),
        (unsafe_link.as_path(), "does not unpack"),
        (missing.as_path(), "has no package/claude"),
    ];
    let later = dir.join("later-step");
    fs::write(&later, "").unwrap();
    for (bad, why) in refused {
        let error = super::super::runner::run(&[
            agent_cli_step(AgentCli::Claude, &root, "2.1.339", bad),
            // Stands in for the link flip that follows in the plan: a step a non-root test may run.
            Step::Remove {
                path: later.to_str().unwrap().to_owned(),
            },
        ])
        .unwrap_err();
        assert!(error.contains(why), "{}: {error}", bad.display());
        assert!(!release("2.1.339").exists());
        assert!(!stage("2.1.339").exists());
        assert!(later.exists(), "the run stops at the failing step");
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
fn codex_installs_the_whole_package_replaces_a_bare_install_and_keeps_the_live_one_on_failure() {
    let dir = tempfile::tempdir().unwrap();
    let dir = dir.path();
    let root = dir.join("opt/orbit-runtime");
    let env_log = dir.join("codex.env");
    let archive = |name: &str, line: &str, build: &dyn Fn(&Path)| {
        let src = dir.join(format!("{name}.src"));
        write_exec(
            &src.join("bin/codex"),
            &cli_stub(&env_log, &["CODEX_HOME"], line),
        );
        write_exec(
            &src.join("bin/codex-code-mode-host"),
            "#!/bin/sh\necho host\n",
        );
        write_exec(&src.join("bin/codex-exec-server"), "#!/bin/sh\necho exec\n");
        write_exec(&src.join("codex-path/rg"), "#!/bin/sh\necho rg\n");
        fs::set_permissions(src.join("codex-path/rg"), fs::Permissions::from_mode(0o700)).unwrap();
        write_exec(
            &src.join("codex-resources/bwrap"),
            "#!/bin/sh\necho bwrap\n",
        );
        fs::write(src.join("codex-resources/voice.json"), "{\"voice\":1}\n").unwrap();
        fs::set_permissions(
            src.join("codex-resources/voice.json"),
            fs::Permissions::from_mode(0o600),
        )
        .unwrap();
        fs::write(src.join("codex-package.json"), "{\"layoutVersion\":1}\n").unwrap();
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
            "holds codex-cli 0.176.0",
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

/// The pinned Claude Code and Codex archives, installed as root through the runner in a scratch runtime root with the
/// links the plan flips after them: every step changes once, a repeat changes nothing, a release that lost its
/// manifest is exchanged again, and a bare Codex install is replaced. Opt-in: set `ORBIT_TEST_AGENT_CLI_ARCHIVES` to
/// a folder holding the pinned archives named by their SHA-256 (the runtime parts cache), in a throwaway guest.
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
        [true; 7],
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
    let codex = root.join("codex").join(pins::CODEX_VERSION);
    for part in [
        "bin/codex",
        "bin/codex-code-mode-host",
        "codex-path/rg",
        "codex-resources/bwrap",
    ] {
        assert_eq!(mode(&codex.join(part)) & 0o111, 0o111, "{part} runs");
    }
    let manifest: serde_json::Value =
        serde_json::from_slice(&fs::read(codex.join("codex-package.json")).unwrap()).unwrap();
    assert_eq!(manifest["version"], pins::CODEX_VERSION);
    // Each live link resolves to the pinned version, run the way a container's PATH runs it.
    for (cli, expected) in [
        (
            "claude",
            format!("{} (Claude Code)", pins::CLAUDE_CODE_VERSION),
        ),
        ("codex", format!("codex-cli {}", pins::CODEX_VERSION)),
    ] {
        let home = tempfile::tempdir().unwrap();
        let out = Command::new(root.join("bin").join(cli))
            .arg("--version")
            .env_clear()
            .env("PATH", "/usr/bin:/bin")
            .env("HOME", home.path())
            .env("CLAUDE_CONFIG_DIR", home.path())
            .env("CODEX_HOME", home.path())
            .env("DISABLE_AUTOUPDATER", "1")
            .output()
            .unwrap();
        assert_eq!(String::from_utf8_lossy(&out.stdout).trim_end(), expected);
    }

    let started = std::time::Instant::now();
    assert_eq!(
        changed(super::super::runner::run(&steps).unwrap()),
        [false; 7]
    );
    eprintln!("repeat: {:?}", started.elapsed());

    let digest = sha256(&codex.join("bin/codex"));
    fs::remove_file(codex.join("codex-package.json")).unwrap();
    assert_eq!(
        changed(super::super::runner::run(&steps).unwrap()),
        [false, false, false, false, true, false, false],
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
