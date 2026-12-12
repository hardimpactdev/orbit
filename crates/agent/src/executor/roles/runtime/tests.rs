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
    let s = settings("orbit-omega");
    assert_eq!(root(&s), "/opt/orbit-omega-runtime");
    assert_eq!(
        vite_plus_home(&s),
        "/opt/orbit-omega-runtime/vite-plus-home"
    );
    assert_eq!(
        php_bin(&root(&s), "8.5"),
        "/opt/orbit-omega-runtime/php/8.5/bin"
    );
    assert_eq!(
        phpactor(&s),
        "/opt/orbit-omega-runtime/phpactor/current/phpactor.phar"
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
    assert_eq!(
        scripts,
        [
            "runtime-build",
            "runtime-claude",
            "runtime-codex",
            "runtime-php"
        ]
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

/// Runs `runtime-claude.sh` with a stub Claude Code platform package: it unpacks once, proves the version without
/// writing into the release, and refuses an archive that holds another version.
#[test]
fn runtime_claude_unpacks_claude_code_and_proves_the_version() {
    let dir = tempfile::tempdir().unwrap();
    let dir = dir.path();
    let root = dir.join("opt/orbit-runtime");
    let archive = |name: &str, version: &str| {
        let src = dir.join(format!("{name}.src"));
        // Claude Code writes its configuration on start; the stub does too, so a release folder that gains files fails.
        write_exec(
            &src.join("package/claude"),
            &format!(
                "#!/bin/sh\nmkdir -p \"$CLAUDE_CONFIG_DIR/state\"\necho '{version} (Claude Code)'\n"
            ),
        );
        fs::write(src.join("package/package.json"), "{}").unwrap();
        let path = dir.join(name);
        tar(&["-czf"], &path, &src, "package");
        path
    };
    let good = archive("claude.tgz", "2.1.337");
    let args = [root.to_str().unwrap(), "2.1.337", good.to_str().unwrap()];
    let out = run_script(CLAUDE, &args);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), "changed");
    let entries: Vec<_> = fs::read_dir(root.join("claude/2.1.337"))
        .unwrap()
        .map(|e| e.unwrap().file_name())
        .collect();
    assert_eq!(
        entries,
        ["claude"],
        "the release folder holds the binary alone"
    );
    assert_eq!(
        String::from_utf8_lossy(&run_script(CLAUDE, &args).stdout).trim(),
        "unchanged"
    );

    let wrong = archive("wrong.tgz", "2.1.336");
    let out = run_script(
        CLAUDE,
        &[root.to_str().unwrap(), "2.1.338", wrong.to_str().unwrap()],
    );
    assert!(!out.status.success());
    assert!(!root.join("claude/2.1.338").exists());
    assert!(!root.join("claude/.2.1.338.stage").exists());
}

/// Runs `runtime-codex.sh` with a stub Codex package: it unpacks the whole package once, proves the version without
/// writing into the release, replaces an earlier bare-binary install of the same version, and refuses a package that
/// lacks the Code Mode host or holds another version.
#[test]
fn runtime_codex_unpacks_the_package_and_replaces_a_bare_install() {
    let dir = tempfile::tempdir().unwrap();
    let dir = dir.path();
    let root = dir.join("opt/orbit-runtime");
    let archive = |name: &str, version: &str, host: bool| {
        let src = dir.join(format!("{name}.src"));
        // Codex writes into its home on start; the stub does too, so a release folder that gains files fails below.
        write_exec(
            &src.join("bin/codex"),
            &format!("#!/bin/sh\nmkdir -p \"$CODEX_HOME/tmp\"\necho codex-cli {version}\n"),
        );
        if host {
            write_exec(&src.join("bin/codex-code-mode-host"), "#!/bin/sh\n");
        }
        write_exec(&src.join("codex-path/rg"), "#!/bin/sh\n");
        fs::write(src.join("codex-package.json"), "{}\n").unwrap();
        let path = dir.join(name);
        tar(&["-czf"], &path, &src, ".");
        path
    };
    let release = root.join("codex/0.177.1");
    // An earlier install: the bare binary alone, which a running Codex may still use.
    write_exec(
        &release.join("codex"),
        "#!/bin/sh\necho codex-cli 0.177.1\n",
    );

    let broken = archive("no-host.tar.gz", "0.177.1", false);
    let out = run_script(
        CODEX,
        &[root.to_str().unwrap(), "0.177.1", broken.to_str().unwrap()],
    );
    assert!(!out.status.success());
    assert!(
        release.join("codex").exists(),
        "a refused package leaves the earlier install"
    );
    assert!(!root.join("codex/.0.177.1.stage").exists());

    let good = archive("codex.tar.gz", "0.177.1", true);
    let args = [root.to_str().unwrap(), "0.177.1", good.to_str().unwrap()];
    let out = run_script(CODEX, &args);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), "changed");
    let mut entries: Vec<_> = fs::read_dir(&release)
        .unwrap()
        .map(|e| e.unwrap().file_name().into_string().unwrap())
        .collect();
    entries.sort();
    assert_eq!(
        entries,
        ["bin", "codex-package.json", "codex-path"],
        "the release folder holds the package alone"
    );
    assert!(release.join("bin/codex-code-mode-host").exists());
    assert!(!root.join("codex/.0.177.1.old").exists());
    assert_eq!(
        String::from_utf8_lossy(&run_script(CODEX, &args).stdout).trim(),
        "unchanged"
    );

    let wrong = archive("wrong.tar.gz", "0.176.0", true);
    let out = run_script(
        CODEX,
        &[root.to_str().unwrap(), "0.177.2", wrong.to_str().unwrap()],
    );
    assert!(!out.status.success());
    assert!(!root.join("codex/0.177.2").exists());
    assert!(!root.join("codex/.0.177.2.stage").exists());
}
