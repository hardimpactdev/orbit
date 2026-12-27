//! Real Git on throwaway repositories.

use std::path::{Path, PathBuf};
use std::process::Command;

use serde_json::json;

use std::os::unix::ffi::OsStrExt as _;

use super::*;

mod row2;

struct Scratch {
    dir: tempfile::TempDir,
    system: NodeSystem,
}

/// A scratch folder whose path holds no symbolic link, short enough for a 1 KiB path bound. macOS keeps its temporary
/// folders under `/var`, a link to `/private/var`, and Orbit's directory opens refuse a link on any component.
pub(crate) fn canonical_tempdir() -> tempfile::TempDir {
    #[cfg(target_os = "macos")]
    let base = std::path::PathBuf::from("/tmp");
    #[cfg(not(target_os = "macos"))]
    let base = std::env::temp_dir();
    let base = std::fs::canonicalize(base).expect("the temporary folder");
    tempfile::tempdir_in(base).expect("scratch")
}

fn scratch() -> Scratch {
    let dir = canonical_tempdir();
    let system = NodeSystem::new();
    Scratch { dir, system }
}

impl Scratch {
    fn at(&self, name: &str) -> PathBuf {
        self.dir.path().join(name)
    }
}

/// Test-side Git with an identity, never the primitive's own call.
fn git(at: &Path, args: &[&str]) -> String {
    let out = Command::new(GIT)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .args([
            "-c",
            "user.name=T",
            "-c",
            "user.email=t@t",
            "-c",
            "init.defaultBranch=main",
            "-C",
        ])
        .arg(at)
        .args(args)
        .output()
        .expect("git");
    assert!(
        out.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).trim().to_owned()
}

/// A work tree on `main` with two commits; answers both.
fn work(s: &Scratch) -> (PathBuf, String, String) {
    let tree = s.at("work");
    std::fs::create_dir(&tree).expect("work");
    git(&tree, &["init", "--quiet"]);
    std::fs::write(tree.join("a.txt"), "one\n").expect("file");
    git(&tree, &["add", "a.txt"]);
    git(&tree, &["commit", "--quiet", "-m", "one"]);
    let first = git(&tree, &["rev-parse", "HEAD"]);
    std::fs::write(tree.join("a.txt"), "two\n").expect("file");
    git(&tree, &["commit", "--quiet", "-am", "two"]);
    (tree.clone(), first, git(&tree, &["rev-parse", "HEAD"]))
}

fn code<T: std::fmt::Debug>(result: Result<T, Failure>) -> &'static str {
    result.expect_err("refused").code
}

#[test]
fn fetch_from_a_bundle_makes_the_repository_then_repeats_with_no_change() {
    let s = scratch();
    let (tree, _, second) = work(&s);
    let bundle = s.at("main.bundle");
    git(
        &tree,
        &[
            "bundle",
            "create",
            "--quiet",
            bundle.to_str().expect("path"),
            "main",
        ],
    );
    let repository = s.at("mirror.git");
    let input = json!({"repository": repository, "source": {"bundle": {"path": bundle}}, "ref": "refs/heads/main", "into": "refs/remotes/origin/main", "create": true});

    assert_eq!(
        git_fixture!(fetch, &s.system, &input),
        Ok(fetch::Fetched {
            commit: Some(second.clone()),
            changes: 2
        })
    );
    assert_eq!(
        git(&repository, &["rev-parse", "refs/remotes/origin/main"]),
        second
    );
    assert_eq!(
        git_fixture!(fetch, &s.system, &input),
        Ok(fetch::Fetched {
            commit: Some(second),
            changes: 0
        }),
        "a repeat changes nothing"
    );

    let lacking = json!({"repository": repository, "source": {"bundle": {"path": bundle}}, "ref": "refs/heads/gone", "into": "refs/heads/gone"});
    assert_eq!(
        git_fixture!(fetch, &s.system, &lacking),
        Ok(fetch::Fetched {
            commit: None,
            changes: 0
        }),
        "a ref the source lacks changes nothing"
    );
}

#[test]
fn fetch_refuses_options_other_transports_and_missing_repositories() {
    let s = scratch();
    let repository = s.at("mirror.git");
    let with = |source: serde_json::Value, reference: &str, into: &str| json!({"repository": repository, "source": source, "ref": reference, "into": into, "create": true});
    for url in [
        "--upload-pack=touch /tmp/x",
        "ext::sh -c touch% /tmp/x",
        "file:///etc",
        "http://example.com/r.git",
        "https://user:pw@example.com/r.git",
        "https://example.com/r .git",
        "-https://x",
    ] {
        assert_eq!(
            code(git_fixture!(
                fetch,
                &s.system,
                &with(
                    json!({"url": {"url": url}}),
                    "refs/heads/main",
                    "refs/heads/main"
                )
            )),
            "git.input_invalid",
            "{url}"
        );
    }
    for reference in [
        "--all",
        "-x",
        "main",
        "refs/heads/../x",
        "refs/heads/a b",
        "refs/heads/x.lock",
        "refs/heads/@{1}",
        "refs/.hidden/x",
    ] {
        assert_eq!(
            code(git_fixture!(
                fetch,
                &s.system,
                &with(
                    json!({"bundle": {"path": "/tmp/b"}}),
                    reference,
                    "refs/heads/main"
                )
            )),
            "git.input_invalid",
            "{reference}"
        );
        assert_eq!(
            code(git_fixture!(
                fetch,
                &s.system,
                &with(
                    json!({"bundle": {"path": "/tmp/b"}}),
                    "refs/heads/main",
                    reference
                )
            )),
            "git.input_invalid",
            "{reference}"
        );
    }
    for bad in ["relative", "/a/../b", "/a/./b", "/a//b", "/a/"] {
        assert_eq!(
            code(git_fixture!(
                fetch,
                &s.system,
                &with(
                    json!({"bundle": {"path": bad}}),
                    "refs/heads/main",
                    "refs/heads/main"
                )
            )),
            "git.input_invalid",
            "{bad}"
        );
    }
    assert_eq!(
        code(git_fixture!(
            fetch,
            &s.system,
            &json!({"repository": repository, "source": {"bundle": {"path": "/b"}}, "ref": "refs/heads/m", "into": "refs/heads/m", "argv": ["x"]})
        )),
        "git.input_invalid",
        "unknown field"
    );
    let credential = json!({"url": {"url": "https://example.com/r.git", "credential": "https://u:token@example.com"}});
    assert_eq!(
        code(git_fixture!(
            fetch,
            &s.system,
            &with(credential, "refs/heads/main", "refs/heads/main")
        )),
        "git.input_invalid",
        "an inline secret refuses"
    );
    let missing = json!({"url": {"url": "https://example.com/r.git", "credential": {"blob": {"sha256": "a".repeat(64)}}}});
    assert_eq!(
        code(git_fixture!(
            fetch,
            &s.system,
            &with(missing, "refs/heads/main", "refs/heads/main")
        )),
        "git.credential_missing"
    );
}

#[test]
fn fetch_refuses_a_missing_bundle_and_a_missing_repository_without_create() {
    let s = scratch();
    let repository = s.at("mirror.git");
    let no_bundle = json!({"repository": repository, "source": {"bundle": {"path": "/nonexistent.bundle"}}, "ref": "refs/heads/main", "into": "refs/heads/main", "create": true});
    assert_eq!(
        code(git_fixture!(fetch, &s.system, &no_bundle)),
        "git.fetch_failed"
    );
    std::fs::write(s.at("plain"), "x").expect("plain");
    let absent = json!({"repository": repository, "source": {"bundle": {"path": s.at("plain")}}, "ref": "refs/heads/main", "into": "refs/heads/main"});
    assert_eq!(
        code(git_fixture!(fetch, &s.system, &absent)),
        "git.repository_missing"
    );
    assert!(!repository.exists(), "nothing was made");
}

#[test]
fn fetch_refuses_a_folder_that_is_no_repository_top_a_folder_as_bundle_and_an_unreachable_remote() {
    let s = scratch();
    // A folder in a repository that is not its own top refuses: discovery never climbs to the parent repository.
    let (tree, _, _) = work(&s);
    std::fs::create_dir(tree.join("inner")).expect("inner");
    let bundle = s.at("b.bundle");
    git(
        &tree,
        &[
            "bundle",
            "create",
            "--quiet",
            bundle.to_str().expect("path"),
            "main",
        ],
    );
    let inner = json!({"repository": tree.join("inner"), "source": {"bundle": {"path": bundle}}, "ref": "refs/heads/main", "into": "refs/heads/x"});
    assert_eq!(
        code(git_fixture!(fetch, &s.system, &inner)),
        "git.fetch_failed"
    );
    // A repository folder given as the bundle is no plain file.
    let folder = json!({"repository": tree, "source": {"bundle": {"path": tree}}, "ref": "refs/heads/main", "into": "refs/heads/x"});
    assert_eq!(
        code(git_fixture!(fetch, &s.system, &folder)),
        "git.input_invalid"
    );
    // An unreachable https remote fails; the credential file never stays.
    let remote = json!({"repository": tree, "source": {"url": {"url": "https://127.0.0.1:9/r.git"}}, "ref": "refs/heads/main", "into": "refs/heads/x"});
    assert_eq!(
        code(git_fixture!(fetch, &s.system, &remote)),
        "git.fetch_failed"
    );
}

#[test]
fn checkout_renames_switches_creates_resets_and_cleans_then_repeats_with_no_change() {
    let s = scratch();
    let (tree, first, second) = work(&s);
    let order = |value: serde_json::Value| git_fixture!(checkout, &s.system, &value);

    let renamed = order(json!({"worktree": tree, "branch": "task-1", "rename_from": "main"}))
        .expect("renamed");
    assert_eq!(
        (renamed.branch.as_deref(), renamed.changes),
        (Some("task-1"), 1)
    );
    assert_eq!(git(&tree, &["branch", "--show-current"]), "task-1");
    assert_eq!(
        order(json!({"worktree": tree, "branch": "task-1", "rename_from": "main"}))
            .expect("repeat")
            .changes,
        0
    );

    let made = order(json!({"worktree": tree, "branch": "old", "start": first})).expect("made");
    assert_eq!(
        (made.head.as_deref(), made.changes),
        (Some(first.as_str()), 1)
    );
    assert_eq!(
        order(json!({"worktree": tree, "branch": "task-1"}))
            .expect("switched")
            .head
            .as_deref(),
        Some(second.as_str())
    );

    std::fs::write(tree.join("a.txt"), "local\n").expect("dirty");
    std::fs::write(tree.join("new.txt"), "untracked\n").expect("untracked");
    std::fs::create_dir(tree.join("dir"))
        .and_then(|()| std::fs::write(tree.join("dir/f"), "x"))
        .expect("untracked dir");
    let together = json!({"worktree": tree, "branch": "task-1", "reset": first, "clean": true, "destructive": true});
    assert_eq!(
        code(order(together)),
        "git.input_invalid",
        "clean is an order of its own"
    );
    let reset = json!({"worktree": tree, "branch": "task-1", "reset": first, "destructive": true});
    let clean = json!({"worktree": tree, "branch": "task-1", "clean": true, "destructive": true});
    assert_eq!(order(reset.clone()).expect("reset").changes, 1);
    let cleaned = order(clean.clone()).expect("clean");
    assert_eq!(
        (cleaned.head.as_deref(), cleaned.changes),
        (Some(first.as_str()), 1)
    );
    assert_eq!(
        std::fs::read_to_string(tree.join("a.txt")).expect("a"),
        "one\n"
    );
    assert!(
        !tree.join("new.txt").exists() && !tree.join("dir").exists(),
        "clean removed untracked files"
    );
    assert_eq!(
        order(reset).expect("repeat").changes,
        0,
        "a repeat changes nothing"
    );
    assert_eq!(
        order(clean).expect("repeat").changes,
        0,
        "a repeat changes nothing"
    );
}

#[test]
fn checkout_refuses_destruction_without_its_flag_and_options_as_values() {
    let s = scratch();
    let (tree, first, _) = work(&s);
    std::fs::write(tree.join("keep.txt"), "mine\n").expect("untracked");
    assert_eq!(
        code(git_fixture!(
            checkout,
            &s.system,
            &json!({"worktree": tree, "branch": "main", "clean": true})
        )),
        "git.destructive_not_allowed"
    );
    assert_eq!(
        code(git_fixture!(
            checkout,
            &s.system,
            &json!({"worktree": tree, "branch": "main", "reset": first})
        )),
        "git.destructive_not_allowed"
    );
    assert!(tree.join("keep.txt").exists(), "nothing was removed");
    for name in ["-f", "--orphan", "a..b", "HEAD@{1}", "x.lock", "a b"] {
        assert_eq!(
            code(git_fixture!(
                checkout,
                &s.system,
                &json!({"worktree": tree, "branch": name})
            )),
            "git.input_invalid",
            "{name}"
        );
        assert_eq!(
            code(git_fixture!(
                checkout,
                &s.system,
                &json!({"worktree": tree, "branch": "x", "rename_from": name})
            )),
            "git.input_invalid",
            "{name}"
        );
    }
    for start in ["--detach", "HEAD", "main", "abc"] {
        assert_eq!(
            code(git_fixture!(
                checkout,
                &s.system,
                &json!({"worktree": tree, "branch": "x", "start": start})
            )),
            "git.input_invalid",
            "{start}"
        );
    }
    assert_eq!(
        code(git_fixture!(
            checkout,
            &s.system,
            &json!({"worktree": tree, "branch": "missing"})
        )),
        "git.checkout_failed",
        "no start for a missing branch"
    );
    assert_eq!(
        code(git_fixture!(
            checkout,
            &s.system,
            &json!({"worktree": tree, "branch": "x", "force": true})
        )),
        "git.input_invalid",
        "unknown field"
    );
    assert_eq!(git(&tree, &["branch", "--show-current"]), "main");
}

/// Every file below a folder with its modification time and length, to prove a read wrote nothing.
fn snapshot(folder: &Path) -> Vec<(PathBuf, std::time::SystemTime, u64)> {
    let mut found = Vec::new();
    let mut pending = vec![folder.to_path_buf()];
    while let Some(next) = pending.pop() {
        for entry in std::fs::read_dir(&next).expect("folder").flatten() {
            let meta = entry.metadata().expect("meta");
            found.push((entry.path(), meta.modified().expect("mtime"), meta.len()));
            if meta.is_dir() {
                pending.push(entry.path());
            }
        }
    }
    found.sort();
    found
}

#[test]
fn a_verification_read_ignores_the_excludes_file_and_counts_every_submodule_change() {
    let s = scratch();
    let (tree, _, second) = work(&s);
    // A nested repository at a gitlink whose commit differs from the recorded one: a changed submodule.
    let sub = tree.join("sub");
    std::fs::create_dir(&sub).expect("sub");
    git(&sub, &["init", "--quiet"]);
    git(&sub, &["commit", "--quiet", "--allow-empty", "-m", "sub"]);
    git(
        &tree,
        &[
            "update-index",
            "--add",
            "--cacheinfo",
            &format!("160000,{second},sub"),
        ],
    );
    git(&tree, &["commit", "--quiet", "-m", "gitlink"]);
    git(&tree, &["config", "diff.ignoreSubmodules", "all"]);
    let excludes = s.at("excludes");
    std::fs::write(&excludes, "*\n").expect("excludes");
    git(
        &tree,
        &[
            "config",
            "core.excludesFile",
            excludes.to_str().expect("utf-8"),
        ],
    );
    std::fs::write(tree.join("planted"), "x\n").expect("untracked");
    let tree_text = tree.to_str().expect("utf-8");

    let plain = git_fixture!(worktree_read, &s.system, &json!({"worktree": tree})).expect("read");
    let read::Worktree::Present {
        modified,
        untracked,
        ..
    } = plain
    else {
        panic!("present")
    };
    assert_eq!(
        (modified.count, untracked.count),
        (0, 0),
        "the repository's settings hide both"
    );

    let verified = worktree_read(
        &s.system,
        &read::ReadInput::verification(tree_text, None).expect("input"),
    )
    .expect("read");
    let read::Worktree::Present {
        head,
        branch,
        modified,
        untracked,
        ..
    } = verified
    else {
        panic!("present")
    };
    assert!(head.is_some() && branch.is_some());
    assert_eq!(modified.paths, ["sub"]);
    assert_eq!(untracked.paths, ["planted"]);
}

#[test]
fn worktree_read_counts_changes_heads_stashes_and_ahead_behind_and_writes_nothing() {
    let s = scratch();
    let (tree, first, second) = work(&s);
    git(&tree, &["update-ref", "refs/remotes/origin/main", &first]);
    git(&tree, &["branch", "side", &first]);
    std::fs::write(tree.join("a.txt"), "stashed\n").expect("stash");
    git(&tree, &["stash", "--quiet"]);
    std::fs::write(tree.join("a.txt"), "changed\n").expect("unstaged");
    std::fs::write(tree.join("b.txt"), "b\n").expect("staged");
    git(&tree, &["add", "b.txt"]);
    std::fs::write(tree.join("c.txt"), "c\n").expect("untracked");
    let before = snapshot(&tree.join(".git"));
    std::thread::sleep(std::time::Duration::from_millis(20));

    let read = git_fixture!(
        worktree_read,
        &s.system,
        &json!({"worktree": tree, "against": "refs/remotes/origin/main"}),
    )
    .expect("read");
    let read::Worktree::Present {
        head,
        branch,
        staged,
        unstaged,
        unmerged,
        modified,
        renamed_from,
        untracked,
        stashes,
        heads,
        ahead,
        behind,
    } = read
    else {
        panic!("present")
    };
    assert_eq!(
        (head.as_deref(), branch.as_deref()),
        (Some(second.as_str()), Some("main"))
    );
    assert_eq!(
        (staged, unstaged, unmerged, modified.count, untracked.count),
        (1, 1, 0, 2, 1)
    );
    assert_eq!(
        (untracked.paths.as_slice(), untracked.truncated),
        (&["c.txt".to_owned()][..], false)
    );
    assert_eq!(
        (modified.paths.as_slice(), modified.truncated),
        (&["a.txt".to_owned(), "b.txt".to_owned()][..], false)
    );
    let stash = git(&tree, &["rev-parse", "refs/stash"]);
    let (read::Stashes::Listed(stashes), read::Heads::Mapped(heads)) = (stashes, heads) else {
        panic!("a plain read lists every stash and maps every branch")
    };
    assert_eq!(stashes.len(), 1);
    assert_eq!(stashes[0].commit, stash);
    assert!(stashes[0].label.starts_with("stash@{0}: "), "{stashes:?}");
    assert_eq!(heads.get("refs/heads/side"), Some(&first));
    assert_eq!(heads.get("refs/heads/main"), Some(&second));
    assert_eq!((ahead, behind), (Some(1), Some(0)));
    assert_eq!(
        renamed_from, None,
        "only a read with renames maps renamed paths"
    );
    assert_eq!(
        snapshot(&tree.join(".git")),
        before,
        "the read wrote nothing under .git"
    );

    let clean =
        git_fixture!(worktree_read, &s.system, &json!({"worktree": s.at("none")})).expect("absent");
    assert_eq!(clean, read::Worktree::Absent);
    std::fs::create_dir(tree.join("sub")).expect("sub");
    assert_eq!(
        code(git_fixture!(
            worktree_read,
            &s.system,
            &json!({"worktree": tree.join("sub")})
        )),
        "git.read_failed",
        "not the work tree's own folder"
    );
    assert_eq!(
        code(git_fixture!(
            worktree_read,
            &s.system,
            &json!({"worktree": tree, "against": "--all"})
        )),
        "git.input_invalid"
    );
}

#[test]
fn worktree_read_refuses_a_split_index_and_symbolic_branches() {
    let s = scratch();
    let (tree, _, _) = work(&s);
    git(
        &tree,
        &["symbolic-ref", "refs/heads/alias", "refs/heads/main"],
    );
    assert_eq!(
        code(git_fixture!(
            worktree_read,
            &s.system,
            &json!({"worktree": tree})
        )),
        "git.ref_symbolic"
    );
    git(&tree, &["symbolic-ref", "--delete", "refs/heads/alias"]);
    git(&tree, &["update-index", "--split-index"]);
    assert_eq!(
        code(git_fixture!(
            worktree_read,
            &s.system,
            &json!({"worktree": tree})
        )),
        "git.repository_refused",
        "a shared index file refuses"
    );
}

/// An executable script at `path` that writes `marker` when anything runs it.
#[cfg(target_os = "linux")]
fn marking(path: &Path, marker: &Path) {
    std::fs::write(
        path,
        format!("#!/bin/sh\necho ran >> '{}'\n", marker.display()),
    )
    .expect("script");
    std::fs::set_permissions(
        path,
        <std::fs::Permissions as std::os::unix::fs::PermissionsExt>::from_mode(0o755),
    )
    .expect("mode");
}

/// The four settings that override [`OVERRIDDEN`], spelled out here rather than read from [`FIXED`], so a call that lacks one
/// fails the test whatever [`FIXED`] holds.
const OVERRIDING: [&str; 4] = [
    "core.hooksPath=/dev/null",
    "core.fsmonitor=false",
    "core.sshCommand=/bin/false",
    "core.askPass=/bin/false",
];

#[test]
fn the_keys_let_through_are_exactly_the_four_a_fixed_setting_overrides() {
    for (key, setting) in OVERRIDDEN.iter().zip(OVERRIDING) {
        assert!(FIXED.contains(&setting), "{setting} is a fixed setting");
        assert!(
            setting
                .split_once('=')
                .is_some_and(|(name, _)| name.eq_ignore_ascii_case(key)),
            "{setting} overrides {key}"
        );
    }
}

/// A system that runs every call for real: on the Node, or with `at` as a guest user who does not own the repository. Only
/// the calls `remote` names are answered from it: a URL's remote, which no test reaches.
#[cfg(target_os = "linux")]
fn real_system(place: Place, remote: &[(&str, Option<i32>, &str, &str)]) -> NodeSystem {
    let mut system = NodeSystem::new();
    system.script = Some(Script {
        rules: std::iter::once(("incus query", Some(0), RUNNING, ""))
            .chain(remote.iter().copied())
            .map(|(needle, code, stdout, stderr)| {
                (
                    needle.to_owned(),
                    code,
                    stdout.to_owned(),
                    stderr.to_owned(),
                )
            })
            .collect(),
        real: Some(if place == Place::Instance {
            vec![FOREIGN.to_owned()]
        } else {
            Vec::new()
        }),
        ..Script::default()
    });
    system
}

/// Every Git invocation `system` recorded carries each of the four overriding settings, and one of them runs `verb`, the
/// action's own call.
#[cfg(target_os = "linux")]
fn assert_overriding_on_every_call(name: &str, system: &NodeSystem, verb: &[&str]) {
    let gits: Vec<Vec<String>> = calls(system)
        .into_iter()
        .filter(|argv| argv.iter().any(|part| part == "/usr/bin/git"))
        .collect();
    assert!(
        gits.iter()
            .any(|argv| argv.windows(verb.len()).any(|window| window == verb)),
        "{name} ran {verb:?}: {gits:?}"
    );
    for argv in &gits {
        let settings = settings_of(argv);
        for overriding in OVERRIDING {
            assert!(
                settings.iter().any(|setting| setting == overriding),
                "{name}: a Git call without {overriding}: {argv:?}"
            );
        }
    }
}

#[test]
fn checkout_never_overwrites_ignored_or_untracked_paths_nor_removes_a_nested_repository() {
    let s = scratch();
    let (tree, first, second) = work(&s);
    // The other branch tracks `build.log`, which is an ignored local file on main.
    git(&tree, &["switch", "--quiet", "-c", "other"]);
    std::fs::write(tree.join("build.log"), "tracked\n").expect("tracked");
    git(&tree, &["add", "build.log"]);
    git(&tree, &["commit", "--quiet", "-m", "log"]);
    git(&tree, &["switch", "--quiet", "main"]);
    std::fs::write(tree.join(".git/info/exclude"), "build.log\n").expect("exclude");
    std::fs::write(tree.join("build.log"), "mine\n").expect("ignored");
    assert_eq!(
        code(git_fixture!(
            checkout,
            &s.system,
            &json!({"worktree": tree, "branch": "other"})
        )),
        "git.checkout_refused"
    );
    assert_eq!(
        std::fs::read_to_string(tree.join("build.log")).expect("kept"),
        "mine\n"
    );
    let other = git(&tree, &["rev-parse", "other"]);
    assert_eq!(
        code(git_fixture!(
            checkout,
            &s.system,
            &json!({"worktree": tree, "branch": "main", "reset": other, "destructive": true})
        )),
        "git.checkout_refused",
        "reset over an ignored file"
    );
    std::fs::remove_file(tree.join("build.log")).expect("gone");

    // A nested repository: never removed by clean, and a reset whose tree needs its place refuses.
    let nested = tree.join("vendor");
    std::fs::create_dir(&nested).expect("nested");
    git(&nested, &["init", "--quiet"]);
    std::fs::write(nested.join("keep"), "x").expect("nested file");
    assert_eq!(
        code(git_fixture!(
            checkout,
            &s.system,
            &json!({"worktree": tree, "branch": "main", "clean": true, "destructive": true})
        )),
        "git.nested_repository",
        "a clean with another repository among the untracked paths refuses"
    );
    assert!(nested.join("keep").exists(), "the nested repository stays");
    assert_eq!(first.len(), second.len());
}

#[test]
fn checkout_reset_refuses_submodules_and_skip_worktree_and_an_unborn_branch() {
    let s = scratch();
    let (tree, first, _) = work(&s);
    git(&tree, &["update-index", "--skip-worktree", "a.txt"]);
    assert_eq!(
        code(git_fixture!(
            checkout,
            &s.system,
            &json!({"worktree": tree, "branch": "main", "reset": first, "destructive": true})
        )),
        "git.checkout_refused"
    );
    git(&tree, &["update-index", "--no-skip-worktree", "a.txt"]);
    git(&tree, &["update-index", "--assume-unchanged", "a.txt"]);
    assert_eq!(
        code(git_fixture!(
            checkout,
            &s.system,
            &json!({"worktree": tree, "branch": "main", "clean": true, "destructive": true})
        )),
        "git.checkout_refused"
    );
    git(&tree, &["update-index", "--no-assume-unchanged", "a.txt"]);
    git(
        &tree,
        &[
            "update-index",
            "--add",
            "--cacheinfo",
            &format!("160000,{first},sub"),
        ],
    );
    assert_eq!(
        code(git_fixture!(
            checkout,
            &s.system,
            &json!({"worktree": tree, "branch": "main", "reset": first, "destructive": true})
        )),
        "git.checkout_refused",
        "a submodule"
    );

    let empty = s.at("empty");
    std::fs::create_dir(&empty).expect("empty");
    git(&empty, &["init", "--quiet"]);
    assert_eq!(
        code(git_fixture!(
            checkout,
            &s.system,
            &json!({"worktree": empty, "branch": "main"})
        )),
        "git.checkout_refused",
        "HEAD names an unborn branch"
    );
}

#[cfg(target_os = "linux")]
#[test]
fn a_fetch_reads_the_source_first_and_makes_its_repository_in_the_source_format() {
    let s = scratch();
    let source = s.at("sha256");
    std::fs::create_dir(&source).expect("source");
    git(&source, &["init", "--quiet", "--object-format=sha256"]);
    git(
        &source,
        &["commit", "--quiet", "--allow-empty", "-m", "one"],
    );
    let bundle = s.at("sha256.bundle");
    git(
        &source,
        &[
            "bundle",
            "create",
            "--quiet",
            bundle.to_str().expect("path"),
            "main",
        ],
    );
    let repository = s.at("mirror.git");

    let lacking = json!({"repository": repository, "create": true, "source": {"bundle": {"path": bundle}}, "ref": "refs/heads/gone", "into": "refs/heads/gone"});
    assert_eq!(
        git_fixture!(fetch, &s.system, &lacking),
        Ok(fetch::Fetched {
            commit: None,
            changes: 0
        })
    );
    assert!(
        !repository.exists(),
        "a source without the ref leaves no repository"
    );

    let wanted = json!({"repository": repository, "create": true, "source": {"bundle": {"path": bundle}}, "ref": "refs/heads/main", "into": "refs/heads/main"});
    let fetched = git_fixture!(fetch, &s.system, &wanted).expect("fetched");
    assert_eq!(
        (fetched.commit.as_deref().map(str::len), fetched.changes),
        (Some(64), 2)
    );
    assert_eq!(
        git(&repository, &["rev-parse", "--show-object-format"]),
        "sha256"
    );
}

#[test]
fn credentials_never_reach_a_file_an_error_or_a_url() {
    let mut s = scratch();
    let (tree, _, _) = work(&s);
    let line = b"https://x-access-token:hunter2secret@127.0.0.1:9\n";
    let credential = s.system.blob_of(line.to_vec());
    let before = snapshot(&tree);
    let order = json!({"repository": tree, "source": {"url": {"url": "https://127.0.0.1:9/r.git", "credential": credential}}, "ref": "refs/heads/main", "into": "refs/heads/x"});
    let failure = git_fixture!(fetch, &s.system, &order).expect_err("unreachable");
    assert_eq!(failure.code, "git.fetch_failed");
    assert!(
        !failure.detail.contains("hunter2secret"),
        "{}",
        failure.detail
    );
    assert_eq!(
        snapshot(&tree),
        before,
        "no credential file in the repository"
    );

    let other = json!({"repository": tree, "source": {"url": {"url": "https://example.com/r.git", "credential": credential}}, "ref": "refs/heads/main", "into": "refs/heads/x"});
    assert_eq!(
        code(git_fixture!(fetch, &s.system, &other)),
        "git.input_invalid",
        "a credential for another host refuses"
    );
    for url in [
        "https://example.com/r.git?token=secret",
        "https://example.com/r.git#x",
        "https://u@example.com/r.git",
        "https://example.com/%2e%2e/r.git",
    ] {
        let order = json!({"repository": tree, "source": {"url": {"url": url}}, "ref": "refs/heads/main", "into": "refs/heads/x"});
        let failure = git_fixture!(fetch, &s.system, &order).expect_err("refused");
        assert_eq!(failure.code, "git.input_invalid", "{url}");
        assert!(!failure.detail.contains("secret"), "{}", failure.detail);
    }
    let inline = json!({"repository": tree, "source": {"url": {"url": "https://example.com/r.git", "credential": "https://u:inlinesecret@example.com"}}, "ref": "refs/heads/main", "into": "refs/heads/x"});
    let failure = git_fixture!(fetch, &s.system, &inline).expect_err("refused");
    assert!(
        !failure.detail.contains("inlinesecret"),
        "serde's echo is dropped: {}",
        failure.detail
    );
    assert_eq!(
        redact("fatal: https://u:tok@host/x and tok", &["tok"]),
        "fatal: https://***@host/x and ***"
    );
}

#[test]
fn a_reset_never_removes_a_folder_or_repository_that_replaced_a_tracked_file() {
    let s = scratch();
    let (tree, first, _) = work(&s);
    // The tracked `a.txt` is replaced on disk by a folder holding a repository with committed work.
    std::fs::remove_file(tree.join("a.txt")).expect("gone");
    let nested = tree.join("a.txt");
    std::fs::create_dir(&nested).expect("folder");
    git(&nested, &["init", "--quiet"]);
    std::fs::write(nested.join("work.txt"), "mine\n").expect("work");
    git(&nested, &["add", "work.txt"]);
    git(&nested, &["commit", "--quiet", "-m", "committed work"]);
    let order = json!({"worktree": tree, "branch": "main", "reset": first, "destructive": true});
    assert_eq!(
        code(git_fixture!(checkout, &s.system, &order)),
        "git.nested_repository"
    );
    assert!(
        nested.join("work.txt").exists() && nested.join(".git").exists(),
        "the nested repository stays"
    );

    // Ordinary untracked contents in that folder refuse too.
    std::fs::remove_dir_all(&nested).expect("reset fixture");
    std::fs::create_dir(&nested).expect("folder");
    std::fs::write(nested.join("note"), "mine\n").expect("note");
    assert_eq!(
        code(git_fixture!(checkout, &s.system, &order)),
        "git.checkout_refused"
    );
    assert!(nested.join("note").exists());
}

#[test]
fn a_clean_refuses_a_bare_repository_or_a_deeper_nested_one_before_removing_anything() {
    let s = scratch();
    let (tree, _, _) = work(&s);
    std::fs::write(tree.join("junk.txt"), "x").expect("junk");
    let bare = tree.join("backup.git");
    git(
        &tree,
        &["init", "--quiet", "--bare", bare.to_str().expect("path")],
    );
    let order = json!({"worktree": tree, "branch": "main", "clean": true, "destructive": true});
    assert_eq!(
        code(git_fixture!(checkout, &s.system, &order)),
        "git.nested_repository",
        "a bare repository"
    );
    assert!(
        bare.join("HEAD").exists() && tree.join("junk.txt").exists(),
        "nothing was removed"
    );
    std::fs::remove_dir_all(&bare).expect("gone");

    let deep = tree.join("outer/inner");
    std::fs::create_dir_all(&deep).expect("deep");
    git(&deep, &["init", "--quiet"]);
    std::fs::write(tree.join("outer/file"), "x").expect("file");
    assert_eq!(
        code(git_fixture!(checkout, &s.system, &order)),
        "git.nested_repository",
        "a deeper nested repository"
    );
    assert!(
        deep.join(".git").exists() && tree.join("junk.txt").exists(),
        "nothing was removed"
    );
    std::fs::remove_dir_all(tree.join("outer")).expect("gone");
    assert_eq!(
        git_fixture!(checkout, &s.system, &order)
            .expect("clean")
            .changes,
        1
    );
    assert_eq!(
        git_fixture!(checkout, &s.system, &order)
            .expect("repeat")
            .changes,
        0
    );
}

#[test]
fn a_switch_beside_an_untracked_sibling_in_a_shared_folder_succeeds() {
    let s = scratch();
    let (tree, _, _) = work(&s);
    git(&tree, &["switch", "--quiet", "-c", "other"]);
    std::fs::create_dir(tree.join("share")).expect("share");
    std::fs::write(tree.join("share/upstream"), "u\n").expect("upstream");
    git(&tree, &["add", "share/upstream"]);
    git(&tree, &["commit", "--quiet", "-m", "upstream"]);
    git(&tree, &["switch", "--quiet", "main"]);
    std::fs::create_dir_all(tree.join("share")).expect("share");
    std::fs::write(tree.join("share/local"), "mine\n").expect("local");
    let switched = git_fixture!(
        checkout,
        &s.system,
        &json!({"worktree": tree, "branch": "other"})
    )
    .expect("switch");
    assert_eq!(switched.changes, 1);
    assert!(tree.join("share/local").exists() && tree.join("share/upstream").exists());
}

#[test]
fn checkout_validates_the_branch_head_names_itself_not_its_referent() {
    let s = scratch();
    let (tree, first, _) = work(&s);
    git(
        &tree,
        &["symbolic-ref", "refs/heads/alias", "refs/heads/main"],
    );
    git(&tree, &["symbolic-ref", "HEAD", "refs/heads/alias"]);
    let main = git(&tree, &["rev-parse", "refs/heads/main"]);
    assert_eq!(
        code(git_fixture!(
            checkout,
            &s.system,
            &json!({"worktree": tree, "branch": "main"})
        )),
        "git.ref_symbolic"
    );
    assert_eq!(
        code(git_fixture!(
            checkout,
            &s.system,
            &json!({"worktree": tree, "branch": "main", "reset": first, "destructive": true})
        )),
        "git.ref_symbolic"
    );
    assert_eq!(
        code(git_fixture!(
            checkout,
            &s.system,
            &json!({"worktree": tree, "branch": "renamed", "rename_from": "main"})
        )),
        "git.ref_symbolic"
    );
    assert_eq!(
        code(git_fixture!(
            worktree_read,
            &s.system,
            &json!({"worktree": tree})
        )),
        "git.ref_symbolic"
    );
    assert_eq!(
        git(&tree, &["rev-parse", "refs/heads/main"]),
        main,
        "the referent never moved"
    );
}

#[test]
fn a_reset_to_a_commit_with_a_submodule_refuses_before_any_change() {
    let s = scratch();
    let (tree, first, second) = work(&s);
    git(
        &tree,
        &[
            "update-index",
            "--add",
            "--cacheinfo",
            &format!("160000,{first},sub"),
        ],
    );
    git(&tree, &["commit", "--quiet", "-m", "submodule"]);
    let with = git(&tree, &["rev-parse", "HEAD"]);
    git(&tree, &["reset", "--quiet", "--hard", &second]);
    let order = json!({"worktree": tree, "branch": "main", "reset": with, "destructive": true});
    assert_eq!(
        code(git_fixture!(checkout, &s.system, &order)),
        "git.checkout_refused"
    );
    assert_eq!(git(&tree, &["rev-parse", "HEAD"]), second, "nothing moved");
}

#[test]
fn a_fetch_that_makes_a_child_of_a_repository_never_reads_that_repository_configuration() {
    let s = scratch();
    let (tree, _, second) = work(&s);
    let bundle = s.at("b.bundle");
    git(
        &tree,
        &[
            "bundle",
            "create",
            "--quiet",
            bundle.to_str().expect("path"),
            "main",
        ],
    );
    // The parent's own configuration rewrites the bundle path to a source that does not exist.
    git(
        &tree,
        &[
            "config",
            "url./nonexistent.bundle.insteadOf",
            bundle.to_str().expect("path"),
        ],
    );
    let child = tree.join("mirror.git");
    let order = json!({"repository": child, "create": true, "source": {"bundle": {"path": bundle}}, "ref": "refs/heads/main", "into": "refs/heads/main"});
    assert_eq!(
        git_fixture!(fetch, &s.system, &order),
        Ok(fetch::Fetched {
            commit: Some(second),
            changes: 2
        })
    );
}

#[test]
#[cfg_attr(
    not(target_os = "linux"),
    ignore = "APFS refuses file and ref names that are not UTF-8"
)]
fn a_read_returns_every_branch_by_its_full_name_and_refuses_only_an_active_split_index() {
    let s = scratch();
    let (tree, first, second) = work(&s);
    git(&tree, &["update-ref", "refs/heads/refs/heads/main", &first]);
    let read::Worktree::Present {
        heads: read::Heads::Mapped(heads),
        ..
    } = git_fixture!(worktree_read, &s.system, &json!({"worktree": tree})).expect("read")
    else {
        panic!("present")
    };
    assert_eq!(heads.get("refs/heads/main"), Some(&second));
    assert_eq!(
        heads.get("refs/heads/refs/heads/main"),
        Some(&first),
        "no name collapses: {heads:?}"
    );

    git(&tree, &["update-index", "--split-index"]);
    assert_eq!(
        code(git_fixture!(
            worktree_read,
            &s.system,
            &json!({"worktree": tree})
        )),
        "git.repository_refused"
    );
    git(&tree, &["update-index", "--no-split-index"]);
    git(&tree, &["config", "core.splitIndex", "false"]);
    assert!(
        git_fixture!(worktree_read, &s.system, &json!({"worktree": tree})).is_ok(),
        "a leftover shared index file and splitIndex=false read"
    );

    std::fs::write(tree.join(std::ffi::OsStr::from_bytes(b"raw-\xff")), "x")
        .expect("a name that is not UTF-8");
    assert_eq!(
        code(git_fixture!(
            worktree_read,
            &s.system,
            &json!({"worktree": tree})
        )),
        "git.read_failed",
        "a path is never changed"
    );
}

#[test]
fn a_read_returns_every_path_up_to_its_bound_and_says_when_it_truncates() {
    let s = scratch();
    let (tree, _, _) = work(&s);
    // 400 untracked files with 200-byte names, quotes included: about 90 KiB of names, over the bound.
    for index in 0..400 {
        std::fs::write(tree.join(format!("{index:03}-{}\"q", "x".repeat(195))), "x").expect("file");
    }
    let read = git_fixture!(worktree_read, &s.system, &json!({"worktree": tree})).expect("read");
    assert!(
        read::embedded(&read) <= read::ANSWER_BYTES,
        "the embedded answer fits: {}",
        read::embedded(&read)
    );
    let read::Worktree::Present { untracked, .. } = read else {
        panic!("present")
    };
    assert_eq!((untracked.count, untracked.truncated), (400, true));
    assert!(
        !untracked.paths.is_empty() && untracked.paths.len() < 400,
        "{}",
        untracked.paths.len()
    );
    assert!(
        untracked.paths[0].starts_with("000-"),
        "Git's order is kept"
    );
}

#[test]
fn checkout_refuses_any_repository_below_the_work_tree_before_any_change() {
    for (what, make) in [
        ("an ignored nested repository", "ignored/inner"),
        ("a deep untracked one", "a/b/c/inner"),
        ("a bare one", "bare.git"),
        ("a .git file", "linked"),
    ] {
        let s = scratch();
        let (tree, first, second) = work(&s);
        let at = tree.join(make);
        std::fs::create_dir_all(&at).expect("folder");
        match what {
            "a bare one" => {
                git(
                    &tree,
                    &["init", "--quiet", "--bare", at.to_str().expect("path")],
                );
            }
            "a .git file" => {
                std::fs::write(at.join(".git"), "gitdir: /nonexistent\n").expect("gitfile");
            }
            _ => {
                git(&at, &["init", "--quiet"]);
            }
        }
        std::fs::write(tree.join(".git/info/exclude"), "ignored/\n").expect("exclude");
        for order in [
            json!({"worktree": tree, "branch": "main", "reset": first, "destructive": true}),
            json!({"worktree": tree, "branch": "other", "start": first}),
            json!({"worktree": tree, "branch": "main", "clean": true, "destructive": true}),
        ] {
            assert_eq!(
                code(git_fixture!(checkout, &s.system, &order)),
                "git.nested_repository",
                "{what}: {order}"
            );
        }
        assert_eq!(
            git(&tree, &["rev-parse", "HEAD"]),
            second,
            "{what}: nothing moved"
        );
        assert!(std::fs::symlink_metadata(&at).is_ok(), "{what}: it stays");
    }
    // A link to a repository is not followed.
    let s = scratch();
    let (tree, _, _) = work(&s);
    let outside = s.at("outside");
    std::fs::create_dir(&outside).expect("outside");
    git(&outside, &["init", "--quiet"]);
    std::os::unix::fs::symlink(&outside, tree.join("link")).expect("link");
    assert_eq!(
        git_fixture!(
            checkout,
            &s.system,
            &json!({"worktree": tree, "branch": "main"})
        )
        .expect("no walk through a link")
        .changes,
        0
    );
}

#[test]
fn clean_runs_only_as_its_own_order_on_the_current_branch() {
    let s = scratch();
    let (tree, first, _) = work(&s);
    for order in [
        json!({"worktree": tree, "branch": "main", "clean": true, "destructive": true, "reset": first}),
        json!({"worktree": tree, "branch": "new", "clean": true, "destructive": true, "start": first}),
        json!({"worktree": tree, "branch": "new", "clean": true, "destructive": true, "rename_from": "main"}),
        json!({"worktree": tree, "branch": "other", "clean": true, "destructive": true}),
    ] {
        assert_eq!(
            code(git_fixture!(checkout, &s.system, &order)),
            "git.input_invalid",
            "{order}"
        );
    }
}

#[test]
fn the_split_index_check_reads_the_index_header_and_writes_nothing() {
    let s = scratch();
    let (tree, _, _) = work(&s);
    let index = |tree: &Path| std::fs::read(tree.join(".git/index")).expect("index");
    assert_eq!(read::linked(&index(&tree), 20), Some(false));
    for version in ["3", "4", "2"] {
        git(&tree, &["update-index", "--index-version", version]);
        assert_eq!(
            read::linked(&index(&tree), 20),
            Some(false),
            "version {version}"
        );
    }
    git(&tree, &["update-index", "--split-index"]);
    assert_eq!(read::linked(&index(&tree), 20), Some(true));
    let before = snapshot(&tree.join(".git"));
    std::thread::sleep(std::time::Duration::from_millis(20));
    assert_eq!(
        code(git_fixture!(
            worktree_read,
            &s.system,
            &json!({"worktree": tree})
        )),
        "git.repository_refused"
    );
    assert_eq!(
        snapshot(&tree.join(".git")),
        before,
        "the refused read wrote nothing"
    );
    git(&tree, &["update-index", "--no-split-index"]);
    let leftover = std::fs::read_dir(tree.join(".git"))
        .expect("git")
        .flatten()
        .any(|entry| {
            entry
                .file_name()
                .to_string_lossy()
                .starts_with("sharedindex.")
        });
    assert!(leftover, "a leftover shared index file");
    assert_eq!(read::linked(&index(&tree), 20), Some(false));
    let before = snapshot(&tree.join(".git"));
    std::thread::sleep(std::time::Duration::from_millis(20));
    assert!(git_fixture!(worktree_read, &s.system, &json!({"worktree": tree})).is_ok());
    assert_eq!(
        snapshot(&tree.join(".git")),
        before,
        "the read wrote nothing"
    );
    assert_eq!(read::linked(b"not an index", 20), None);
}

/// A recording system: each call's argv is kept, and each answer comes from the first rule whose needle the joined argv
/// holds; a call no rule matches runs for real on the Node (so a guest's Git still reads a real repository in the tests).
#[derive(Debug, Clone, Default)]
pub(crate) struct Script {
    pub(crate) calls: std::sync::Arc<std::sync::Mutex<Vec<Vec<String>>>>,
    pub(crate) rules: Vec<(String, Option<i32>, String, String)>,
    /// One synthetic answer per entry, applied after `skip` earlier matches of its needle run for real. Later matches
    /// fall through to `rules`.
    pub(crate) once: std::sync::Arc<std::sync::Mutex<Vec<Once>>>,
    /// When set, a call inside the instance that no rule matches runs for real on the Node: its `incus exec … runuser -u
    /// <user> --` dropped, its `env -i` and fixed environment kept, these entries added to it.
    pub(crate) real: Option<Vec<String>>,
}

/// One synthetic answer for a single match of `needle`, after `skip` earlier matches run for real.
#[derive(Debug)]
pub(crate) struct Once {
    pub(crate) needle: String,
    /// Matches to let through before this answer is used.
    pub(crate) skip: usize,
    pub(crate) code: Option<i32>,
    pub(crate) stdout: String,
    pub(crate) stderr: String,
    pub(crate) used: bool,
}

impl Script {
    pub(crate) fn answer(&self, argv: &[String], env: &[(String, String)]) -> Result<Ran, Failure> {
        self.calls.lock().expect("calls").push(argv.to_vec());
        let joined = argv.join(" ");
        if let Some(ran) = self.scripted_once(&joined) {
            return Ok(ran);
        }
        for (needle, code, stdout, stderr) in &self.rules {
            if joined.contains(needle.as_str()) {
                return Ok(Ran {
                    code: *code,
                    stdout: stdout.clone().into_bytes(),
                    stderr: stderr.clone(),
                });
            }
        }
        // On the Node a call runs as the system runs it: its argv, in a cleared environment plus its own.
        if self.real.is_some() && argv.first().map(String::as_str) == Some("/usr/bin/timeout") {
            let ran = Command::new(&argv[0])
                .args(&argv[1..])
                .env_clear()
                .envs(
                    env.iter()
                        .map(|(key, value)| (key.as_str(), value.as_str())),
                )
                .output()
                .expect("the call runs");
            return Ok(Ran {
                code: ran.status.code(),
                stdout: ran.stdout,
                stderr: String::from_utf8_lossy(&ran.stderr).into_owned(),
            });
        }
        if let (Some(extra), Some(start)) = (
            &self.real,
            argv.iter().position(|part| part == "/usr/bin/env"),
        ) {
            let ran = Command::new(&argv[start])
                .arg("-i")
                .args(extra)
                .args(&argv[start + 2..])
                .output()
                .expect("the call runs");
            return Ok(Ran {
                code: ran.status.code(),
                stdout: ran.stdout,
                stderr: String::from_utf8_lossy(&ran.stderr).into_owned(),
            });
        }
        Err(Failure::new(
            "git.run_failed",
            format!("no rule for {joined}"),
        ))
    }

    /// The one-shot answer for `joined`, when an entry claims it. `None` lets the call fall through.
    fn scripted_once(&self, joined: &str) -> Option<Ran> {
        let mut once = self.once.lock().expect("once");
        for rule in once.iter_mut() {
            if rule.used || !joined.contains(rule.needle.as_str()) {
                continue;
            }
            if rule.skip > 0 {
                rule.skip -= 1;
                return None;
            }
            rule.used = true;
            return Some(Ran {
                code: rule.code,
                stdout: rule.stdout.clone().into_bytes(),
                stderr: rule.stderr.clone(),
            });
        }
        None
    }
}

#[cfg(target_os = "linux")]
fn recording(rules: &[(&str, Option<i32>, &str, &str)]) -> NodeSystem {
    let mut system = NodeSystem::new();
    system.script = Some(Script {
        calls: std::sync::Arc::default(),
        real: None,
        rules: rules
            .iter()
            .map(|(needle, code, stdout, stderr)| {
                (
                    (*needle).to_owned(),
                    *code,
                    (*stdout).to_owned(),
                    (*stderr).to_owned(),
                )
            })
            // A guest repository whose configuration sets no refused key, unless a rule above says otherwise.
            .chain(std::iter::once((
                "config --list --null --show-scope --includes".to_owned(),
                Some(0),
                String::new(),
                String::new(),
            )))
            .collect(),
        ..Script::default()
    });
    system
}

/// Git's own switch that reads every repository as another user's, as a guest's `.git` that another account owns reads for
/// the order's user.
#[cfg(target_os = "linux")]
const FOREIGN: &str = "GIT_TEST_ASSUME_DIFFERENT_OWNER=1";

/// Main's argv of one Git call (before `git.at_safe_directory`), `bound` being `timeout`'s: on the Node, or inside
/// `instance-12` as `agent`; then the one `-c safe.directory=<path>` this group adds inside an instance.
/// Where a Git call runs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg(target_os = "linux")]
enum Place {
    Node,
    Instance,
}

fn calls(system: &NodeSystem) -> Vec<Vec<String>> {
    system
        .script
        .as_ref()
        .expect("script")
        .calls
        .lock()
        .expect("calls")
        .clone()
}

#[cfg(target_os = "linux")]
const RUNNING: &str = r#"{"status": "Running"}"#;

#[cfg(target_os = "linux")]
fn at() -> serde_json::Value {
    json!({"instance": {"project": "orbit-instances", "name": "instance-12"}, "user": "agent"})
}

#[cfg(target_os = "linux")]
#[test]
#[expect(
    clippy::too_many_lines,
    reason = "one recorded read, its every call checked"
)]
fn with_at_each_git_call_keeps_its_argv_inside_incus_exec_as_the_user() {
    let system = recording(&[
        ("incus query", Some(0), RUNNING, ""),
        ("-printf %y%Y", Some(0), "dd", ""),
        ("--show-toplevel", Some(0), "/srv/workspace\n", ""),
        ("--absolute-git-dir", Some(0), "/srv/workspace/.git\n", ""),
        ("-name sharedindex.*", Some(0), "", ""),
        (
            "symbolic-ref --quiet --no-recurse HEAD",
            Some(0),
            "refs/heads/main\n",
            "",
        ),
        ("symbolic-ref --quiet -- refs/heads/main", Some(1), "", ""),
        (
            "show-ref --verify --hash -- refs/heads/main",
            Some(0),
            "1111111111111111111111111111111111111111\n",
            "",
        ),
        ("symbolic-ref --quiet -- refs/stash", Some(1), "", ""),
        (
            "show-ref --verify --hash -- refs/stash",
            Some(1),
            "",
            "fatal: 'refs/stash' - not a valid ref",
        ),
        (
            "status --porcelain=v2",
            Some(0),
            "# branch.oid 1111111111111111111111111111111111111111\0? new.txt\0",
            "",
        ),
        (
            "for-each-ref",
            Some(0),
            "1111111111111111111111111111111111111111 \0refs/heads/main\0",
            "",
        ),
    ]);
    let read = git_fixture!(
        worktree_read,
        &system,
        &json!({"worktree": "/srv/workspace", "at": at(), "budget_ms": 2000}),
    )
    .expect("read");
    let read = serde_json::to_value(read).expect("json");
    assert_eq!(read["branch"], "main");
    assert_eq!(read["untracked"]["paths"], json!(["new.txt"]));
    let calls = calls(&system);
    assert_eq!(
        calls[0],
        [
            "/usr/bin/incus",
            "query",
            "/1.0/instances/instance-12/state?project=orbit-instances"
        ]
    );
    let status = calls
        .iter()
        .find(|argv| argv.iter().any(|part| part == "status"))
        .expect("status");
    let git = status
        .iter()
        .position(|part| part == "/usr/bin/git")
        .expect("git");
    assert_eq!(
        status[..15],
        [
            "/usr/bin/incus",
            "--project",
            "orbit-instances",
            "exec",
            "--disable-stdin",
            "--cwd",
            "/srv/workspace",
            "instance-12",
            "--",
            "/usr/sbin/runuser",
            "-u",
            "agent",
            "--",
            "/usr/bin/env",
            "-i"
        ]
    );
    assert!(
        status[15..git - 3].iter().all(|part| part.contains('=')),
        "only the fixed environment: {status:?}"
    );
    // Under a budget the guest's `timeout` kills Git with what is left of the budget, to the millisecond.
    assert_eq!(
        status[git - 3..git - 1],
        ["/usr/bin/timeout", "--signal=KILL"]
    );
    assert!(
        status[git - 1]
            .split_once('.')
            .is_some_and(|(_, ms)| ms.len() == 3)
            && status[git - 1]
                .parse::<f64>()
                .is_ok_and(|seconds| seconds > 0.0 && seconds <= 2.0),
        "{status:?}"
    );
    assert_eq!(status[git + 1], "--no-optional-locks");
    assert!(status.ends_with(&[
        "-C".to_owned(),
        "/srv/workspace".to_owned(),
        "status".to_owned(),
        "--porcelain=v2".to_owned(),
        "--branch".to_owned(),
        "-z".to_owned(),
        "--untracked-files=all".to_owned(),
        "--no-renames".to_owned()
    ]));
    // Inside the instance the repository's configuration is read for refused keys before any other Git call.
    let first_git = calls
        .iter()
        .find(|argv| argv.iter().any(|part| part == "/usr/bin/git"))
        .expect("git");
    assert!(
        first_git.iter().any(|part| part == "--show-scope"),
        "{first_git:?}"
    );
}

#[cfg(target_os = "linux")]
#[test]
fn names_incus_admits_pass_and_reach_the_instance_query() {
    for (project, name, url) in [
        (
            "a".repeat(64),
            "1st",
            format!("/1.0/instances/1st/state?project={}", "a".repeat(64)),
        ),
        (
            "a.b".to_owned(),
            "A-1".to_owned().leak(),
            "/1.0/instances/A-1/state?project=a.b".to_owned(),
        ),
        (
            "a#b~c@d".to_owned(),
            "x",
            "/1.0/instances/x/state?project=a%23b~c%40d".to_owned(),
        ),
        // Incus 7.0.2 admits `:`, U+0001 and DEL in a project name.
        (
            "a:b".to_owned(),
            "x",
            "/1.0/instances/x/state?project=a%3Ab".to_owned(),
        ),
        (
            "a\u{1}b".to_owned(),
            "x",
            "/1.0/instances/x/state?project=a%01b".to_owned(),
        ),
        (
            "a\u{7f}b".to_owned(),
            "x",
            "/1.0/instances/x/state?project=a%7Fb".to_owned(),
        ),
    ] {
        let system = recording(&[("incus query", Some(0), r#"{"status": "Stopped"}"#, "")]);
        let at = json!({"instance": {"project": project, "name": name}, "user": "agent"});
        assert_eq!(
            code(git_fixture!(
                worktree_read,
                &system,
                &json!({"worktree": "/w", "at": at})
            )),
            "git.instance_unavailable"
        );
        assert_eq!(calls(&system)[0][2], url);
    }
}

#[test]
fn the_budget_kills_the_process_group_at_its_deadline() {
    let s = scratch();
    let (tree, _, _) = work(&s);
    let mut system = s.system.clone();
    system.deadline = Some(std::time::Instant::now() + std::time::Duration::from_millis(150));
    let started = std::time::Instant::now();
    // A descendant that ignores TERM and would outlive the bound: the whole group goes at the deadline, and the process
    // itself is gone, not only the answer.
    let pid_file = s.at("descendant.pid");
    let script = format!(
        "trap '' TERM; (trap '' TERM; exec sleep 30) & echo $! > {}; wait",
        pid_file.display()
    );
    let ran = system.exec(&["/bin/sh".to_owned(), "-c".to_owned(), script], &[], &[]);
    assert_eq!(code(ran), "git.read_timeout");
    assert!(started.elapsed() < std::time::Duration::from_secs(2));
    let pid = std::fs::read_to_string(&pid_file)
        .expect("pid")
        .trim()
        .to_owned();
    let gone = (0..200).any(|_| {
        let state = std::fs::read_to_string(format!("/proc/{pid}/stat")).unwrap_or_default();
        let alive = state
            .rsplit_once(") ")
            .is_some_and(|(_, rest)| !rest.starts_with('Z'));
        if alive {
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        !alive
    });
    assert!(gone, "the descendant {pid} outlived the answer");
    // A read whose budget is spent answers the same code.
    let spent = s.system.targeted(None, Some(1)).expect("budget");
    std::thread::sleep(std::time::Duration::from_millis(5));
    assert_eq!(
        code(git_fixture!(
            worktree_read,
            &spent,
            &json!({"worktree": tree.display().to_string()})
        )),
        "git.read_timeout"
    );
}

fn bundle_input(repository: &Path, path: &Path, exclude: &[&str]) -> serde_json::Value {
    json!({"repository": repository.display().to_string(), "ref": "refs/heads/main", "exclude": exclude,
        "path": path.display().to_string(), "mode": "0640"})
}

#[test]
fn a_bundle_round_trips_through_fetch_and_repeats_with_no_change() {
    use std::os::unix::fs::PermissionsExt as _;
    let s = scratch();
    let (tree, first, second) = work(&s);
    let file = s.at("main.bundle");
    let missing = "abcdefabcdefabcdefabcdefabcdefabcdefabcd";
    let made = git_fixture!(
        bundle_ensure,
        &s.system,
        &bundle_input(&tree, &file, &[&first, missing])
    )
    .expect("bundle");
    let made = serde_json::to_value(&made).expect("json");
    assert_eq!(made["changes"], 1);
    assert_eq!(
        made["heads"],
        json!([{"ref": "refs/heads/main", "commit": second}])
    );
    assert_eq!(
        made["prerequisites"],
        json!([first]),
        "the commit the repository lacks is dropped"
    );
    assert_eq!(made["bytes"], std::fs::metadata(&file).expect("file").len());
    assert_eq!(
        std::fs::metadata(&file).expect("file").permissions().mode() & 0o777,
        0o640
    );
    let again = serde_json::to_value(
        git_fixture!(
            bundle_ensure,
            &s.system,
            &bundle_input(&tree, &file, &[&first])
        )
        .expect("again"),
    )
    .expect("json");
    assert_eq!(again["changes"], 0);
    assert_eq!(again["sha256"], made["sha256"]);
    assert_eq!(
        std::fs::read_dir(s.dir.path()).expect("dir").count(),
        2,
        "no temporary file is left: {:?}",
        std::fs::read_dir(s.dir.path())
            .expect("dir")
            .collect::<Vec<_>>()
    );
    // A receiver that holds the prerequisite fetches the bundle.
    let receiver = s.at("receiver.git");
    git(
        s.dir.path(),
        &[
            "init",
            "--quiet",
            "--bare",
            receiver.to_str().expect("path"),
        ],
    );
    git(
        &receiver,
        &[
            "fetch",
            "--quiet",
            tree.to_str().expect("path"),
            &format!("{first}:refs/heads/base"),
        ],
    );
    let fetched = git_fixture!(
        fetch,
        &s.system,
        &json!({"repository": receiver.display().to_string(), "ref": "refs/heads/main",
        "into": "refs/heads/main", "source": {"bundle": {"path": file.display().to_string()}}}),
    )
    .expect("fetch");
    assert_eq!(fetched.commit.as_deref(), Some(second.as_str()));
}

#[test]
fn a_bundle_refuses_bad_input_a_missing_ref_and_a_symbolic_ref() {
    let s = scratch();
    let (tree, first, _) = work(&s);
    let file = s.at("b.bundle");
    let mut input = bundle_input(&tree, &file, &[]);
    input["mode"] = json!("644");
    assert_eq!(
        code(git_fixture!(bundle_ensure, &s.system, &input)),
        "git.input_invalid"
    );
    let many: Vec<&str> = std::iter::repeat_n(first.as_str(), 17).collect();
    assert_eq!(
        code(git_fixture!(
            bundle_ensure,
            &s.system,
            &bundle_input(&tree, &file, &many)
        )),
        "git.input_invalid"
    );
    assert_eq!(
        code(git_fixture!(
            bundle_ensure,
            &s.system,
            &bundle_input(&s.at("none"), &file, &[])
        )),
        "git.repository_missing"
    );
    let mut input = bundle_input(&tree, &file, &[]);
    input["ref"] = json!("refs/heads/gone");
    assert_eq!(
        code(git_fixture!(bundle_ensure, &s.system, &input)),
        "git.ref_missing"
    );
    git(
        &tree,
        &["symbolic-ref", "refs/heads/alias", "refs/heads/main"],
    );
    input["ref"] = json!("refs/heads/alias");
    assert_eq!(
        code(git_fixture!(bundle_ensure, &s.system, &input)),
        "git.ref_symbolic"
    );
    let head = git(&tree, &["rev-parse", "HEAD"]);
    assert_eq!(
        code(git_fixture!(
            bundle_ensure,
            &s.system,
            &bundle_input(&tree, &file, &[&head])
        )),
        "git.bundle_failed",
        "an empty bundle fails"
    );
    assert!(!file.exists());
}

#[cfg(target_os = "linux")]
#[test]
fn with_at_a_bundle_is_read_inside_the_instance_and_checkout_walks_its_disk_there() {
    let oid = "2222222222222222222222222222222222222222";
    let system = recording(&[
        ("incus query", Some(0), RUNNING, ""),
        ("-maxdepth 0 -printf %y%Y", Some(0), "ff", ""),
        ("--absolute-git-dir", Some(0), "/srv/workspace/.git\n", ""),
        ("--is-bare-repository", Some(0), "false\n", ""),
        ("--show-toplevel", Some(0), "/srv/workspace\n", ""),
        ("symbolic-ref --quiet -- refs/heads/sync", Some(1), "", ""),
        (
            "show-ref --verify --hash -- refs/heads/sync",
            Some(0),
            "2222222222222222222222222222222222222222\n",
            "",
        ),
        (
            "bundle list-heads",
            Some(0),
            "2222222222222222222222222222222222222222 refs/heads/main\n",
            "",
        ),
        ("--show-object-format", Some(0), "sha1\n", ""),
        ("fetch --quiet", Some(0), "", ""),
    ]);
    let fetched = git_fixture!(
        fetch,
        &system,
        &json!({"repository": "/srv/workspace", "ref": "refs/heads/main", "into": "refs/heads/sync",
        "source": {"bundle": {"path": "/tmp/sync.bundle"}}, "at": at()}),
    )
    .expect("fetch");
    assert_eq!((fetched.commit.as_deref(), fetched.changes), (Some(oid), 0));
    let calls = calls(&system);
    let heads = calls
        .iter()
        .find(|argv| argv.iter().any(|part| part == "list-heads"))
        .expect("list-heads");
    assert_eq!(
        heads[..8],
        [
            "/usr/bin/incus",
            "--project",
            "orbit-instances",
            "exec",
            "--disable-stdin",
            "--cwd",
            "/srv/workspace",
            "instance-12"
        ]
    );
    assert!(heads.ends_with(&[
        "bundle".to_owned(),
        "list-heads".to_owned(),
        "--".to_owned(),
        "/tmp/sync.bundle".to_owned()
    ]));
    let probe = calls
        .iter()
        .find(|argv| argv.iter().any(|part| part == "/usr/bin/find"))
        .expect("find");
    assert!(probe.ends_with(&[
        "/usr/bin/find".to_owned(),
        "/tmp/sync.bundle".to_owned(),
        "-maxdepth".to_owned(),
        "0".to_owned(),
        "-printf".to_owned(),
        "%y%Y".to_owned()
    ]));
    assert!(
        probe[..probe.len() - 10].ends_with(&["/usr/bin/env".to_owned(), "-i".to_owned()])
            && probe[probe.len() - 10..probe.len() - 7]
                == ["LC_ALL=C", "/usr/bin/timeout", "--signal=KILL"],
        "find takes no environment and runs under the bound: {probe:?}"
    );

    let nested = recording(&[
        ("incus query", Some(0), RUNNING, ""),
        ("--show-toplevel", Some(0), "/srv/workspace\n", ""),
        (
            "-mindepth 1",
            Some(0),
            "d src\0d src/vendor\0f src/vendor/.git\0",
            "",
        ),
    ]);
    assert_eq!(
        code(git_fixture!(
            checkout,
            &nested,
            &json!({"worktree": "/srv/workspace", "branch": "main", "at": at()})
        )),
        "git.nested_repository"
    );

    // A guest checkout with reset reuses one `find -mindepth 1` listing for both nested_repositories and guard_tree.
    let head = "1111111111111111111111111111111111111111";
    let once = recording(&[
        ("incus query", Some(0), RUNNING, ""),
        ("--show-toplevel", Some(0), "/srv/workspace\n", ""),
        ("-mindepth 1", Some(0), "f a.txt\0", ""),
        ("--no-recurse HEAD", Some(0), "refs/heads/main\n", ""),
        ("symbolic-ref", Some(1), "", ""),
        ("show-ref", Some(0), &format!("{head}\n"), ""),
        ("ls-tree", Some(0), "100644 blob 1111\ta.txt\0", ""),
        ("ls-files -z --stage", Some(0), "100644 1111 0\ta.txt\0", ""),
        ("ls-files -z -v", Some(0), "H a.txt\0", ""),
        ("HEAD^{commit}", Some(0), &format!("{head}\n"), ""),
        ("status --porcelain=v2", Some(0), "", ""),
    ]);
    let done = git_fixture!(
        checkout,
        &once,
        &json!({
            "worktree": "/srv/workspace",
            "branch": "main",
            "reset": head,
            "destructive": true,
            "at": at()
        })
    )
    .expect("guest reset checkout");
    assert_eq!(done.branch.as_deref(), Some("main"));
    assert_eq!(done.head.as_deref(), Some(head));
    let find_calls = self::calls(&once)
        .into_iter()
        .filter(|argv| argv.iter().any(|arg| arg == "-mindepth"))
        .count();
    assert_eq!(find_calls, 1, "guest checkout must walk the disk once");
}

#[test]
fn a_fetch_refuses_a_linked_bundle_and_a_dangling_repository_is_missing() {
    let s = scratch();
    let (tree, _, _) = work(&s);
    let file = s.at("main.bundle");
    git_fixture!(bundle_ensure, &s.system, &bundle_input(&tree, &file, &[])).expect("bundle");
    let link = s.at("link.bundle");
    std::os::unix::fs::symlink(&file, &link).expect("link");
    let receiver = s.at("receiver.git");
    git(
        s.dir.path(),
        &[
            "init",
            "--quiet",
            "--bare",
            receiver.to_str().expect("path"),
        ],
    );
    let input = |repository: &Path, bundle: &Path| {
        json!({"repository": repository.display().to_string(), "ref": "refs/heads/main", "into": "refs/heads/main",
            "source": {"bundle": {"path": bundle.display().to_string()}}})
    };
    assert_eq!(
        code(git_fixture!(fetch, &s.system, &input(&receiver, &link))),
        "git.input_invalid"
    );
    assert_eq!(git(&receiver, &["for-each-ref"]), "", "no ref moved");
    let dangling = s.at("dangling.git");
    std::os::unix::fs::symlink(s.at("nowhere"), &dangling).expect("link");
    assert_eq!(
        code(git_fixture!(fetch, &s.system, &input(&dangling, &file))),
        "git.repository_missing"
    );
}

#[test]
fn an_equal_bundle_takes_the_exact_mode_with_no_change_and_a_new_one_never_shows_its_bytes() {
    use std::os::unix::fs::PermissionsExt as _;
    let s = scratch();
    let (tree, _, _) = work(&s);
    let file = s.at("main.bundle");
    let mut input = bundle_input(&tree, &file, &[]);
    input["mode"] = json!("0600");
    git_fixture!(bundle_ensure, &s.system, &input).expect("bundle");
    std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o4644)).expect("chmod");
    let again = git_fixture!(bundle_ensure, &s.system, &input).expect("again");
    assert_eq!(again.changes, 0, "the same bytes are no change");
    assert_eq!(
        std::fs::metadata(&file).expect("file").permissions().mode() & 0o7777,
        0o600
    );
    // Git writes the new bundle inside a private folder, which is gone afterwards.
    let left: Vec<_> = std::fs::read_dir(s.dir.path())
        .expect("dir")
        .map(|entry| entry.expect("entry").file_name())
        .collect();
    assert!(
        left.iter()
            .all(|name| !name.to_string_lossy().ends_with(".tmp")),
        "{left:?}"
    );
}

#[test]
fn a_bundle_whose_prerequisite_subject_is_not_utf8_is_read() {
    let s = scratch();
    let (tree, first, _) = work(&s);
    std::fs::write(tree.join("c.txt"), "c\n").expect("file");
    git(&tree, &["add", "c.txt"]);
    let message = s.at("message");
    std::fs::write(&message, b"caf\xe9\n").expect("message");
    git(
        &tree,
        &[
            "-c",
            "i18n.commitEncoding=latin1",
            "commit",
            "--quiet",
            "-F",
            message.to_str().expect("path"),
        ],
    );
    let base = git(&tree, &["rev-parse", "HEAD"]);
    std::fs::write(tree.join("d.txt"), "d\n").expect("file");
    git(&tree, &["add", "d.txt"]);
    git(&tree, &["commit", "--quiet", "-m", "d"]);
    let bundled = git_fixture!(
        bundle_ensure,
        &s.system,
        &bundle_input(&tree, &s.at("b.bundle"), &[&base])
    )
    .expect("bundle");
    assert_eq!(bundled.prerequisites, [base]);
    assert_ne!(first, bundled.prerequisites[0]);
}

#[test]
fn a_repository_below_a_file_or_through_a_link_loop_is_missing_as_on_the_base() {
    let s = scratch();
    let (tree, _, _) = work(&s);
    let file = s.at("main.bundle");
    git_fixture!(bundle_ensure, &s.system, &bundle_input(&tree, &file, &[])).expect("bundle");
    std::fs::write(s.at("plain"), "x").expect("file");
    std::os::unix::fs::symlink(s.at("loop-b"), s.at("loop-a")).expect("link");
    std::os::unix::fs::symlink(s.at("loop-a"), s.at("loop-b")).expect("link");
    for repository in [s.at("plain").join("r.git"), s.at("loop-a")] {
        let input = |reference: &str, create: bool| {
            json!({"repository": repository.display().to_string(), "ref": reference, "into": "refs/heads/main",
                "create": create, "source": {"bundle": {"path": file.display().to_string()}}})
        };
        assert_eq!(
            code(git_fixture!(
                fetch,
                &s.system,
                &input("refs/heads/main", false)
            )),
            "git.repository_missing",
            "{repository:?}"
        );
        let fetched = git_fixture!(fetch, &s.system, &input("refs/heads/gone", true))
            .expect("a source without the ref");
        assert_eq!((fetched.commit, fetched.changes), (None, 0));
    }
}

#[cfg(target_os = "linux")]
#[test]
fn inside_an_instance_a_folder_is_compared_as_exact_bytes() {
    let system = recording(&[
        ("incus query", Some(0), RUNNING, ""),
        ("-printf %y%Y", Some(0), "dd", ""),
        ("--show-toplevel", Some(0), "/home/agent/ws \n", ""),
        ("--absolute-git-dir", Some(0), "/home/agent/ws /.git\n", ""),
        ("-name sharedindex.*", Some(0), "", ""),
        ("symbolic-ref --quiet --no-recurse HEAD", Some(1), "", ""),
        (
            "status --porcelain=v2",
            Some(0),
            "# branch.oid (initial)\0",
            "",
        ),
        ("for-each-ref", Some(0), "", ""),
        ("symbolic-ref --quiet -- refs/stash", Some(1), "", ""),
        (
            "show-ref --verify --hash -- refs/stash",
            Some(1),
            "",
            "fatal: 'refs/stash' - not a valid ref",
        ),
    ]);
    let read = git_fixture!(
        worktree_read,
        &system,
        &json!({"worktree": "/home/agent/ws ", "at": at()})
    )
    .expect("read");
    assert_eq!(
        serde_json::to_value(read).expect("json")["state"],
        "present"
    );
    let other = recording(&[
        ("incus query", Some(0), RUNNING, ""),
        ("-printf %y%Y", Some(0), "dd", ""),
        ("--show-toplevel", Some(0), "/home/agent/ws\n", ""),
    ]);
    assert_eq!(
        code(git_fixture!(
            worktree_read,
            &other,
            &json!({"worktree": "/home/agent/ws ", "at": at()})
        )),
        "git.read_failed"
    );
}

/// One primitive run on a system, its answer dropped.
#[cfg(target_os = "linux")]
type Action = dyn Fn(&NodeSystem) -> Result<(), Failure>;

#[cfg(target_os = "linux")]
#[test]
fn inside_an_instance_every_refused_key_refuses_before_any_other_git_call() {
    let keys = [
        "url.ext::sh -c touch% /tmp/pwned.insteadof",
        "url.https://elsewhere/.pushinsteadof",
        "protocol.ext.allow",
        "credential.helper",
        "http.proxy",
        "filter.lfs.smudge",
        "filter.lfs.clean",
        "merge.ours.driver",
        "diff.pdf.command",
        "diff.pdf.textconv",
        "diff.external",
        "remote.origin.uploadpack",
        "remote.origin.receivepack",
        "remote.origin.proxy",
        "uploadpack.packobjectshook",
        "core.fsmonitorhookversion",
        "core.hookspathbackup",
        "core.sshcommandbackup",
        "core.askpassbackup",
        "core.gitproxy",
        "core.worktree",
        "include.path",
        "includeif.gitdir:/srv/.path",
        "extensions.partialclone",
        "remote.origin.promisor",
        "remote.origin.partialclonefilter",
        "fetch.bundleuri",
        "bundle.version",
        "bundle.mode",
        "bundle.heuristic",
        "bundle.one.uri",
        "promisor.acceptfromserver",
        "core.alternaterefscommand",
    ];
    for key in keys {
        let listing = format!("local\0{key}\nvalue\0");
        let calls_for = |run: &Action| {
            let system = recording(&[
                ("incus query", Some(0), RUNNING, ""),
                ("-printf %y%Y", Some(0), "dd", ""),
                (
                    "config --list --null --show-scope --includes",
                    Some(0),
                    listing.as_str(),
                    "",
                ),
            ]);
            let failure = run(&system);
            (code(failure), calls(&system))
        };
        let actions: [(&str, &Action); 4] = [
            ("worktree.read", &|system| {
                git_fixture!(
                    worktree_read,
                    system,
                    &json!({"worktree": "/srv/workspace", "at": at()})
                )
                .map(drop)
            }),
            ("worktree.read renames", &|system| {
                git_fixture!(
                    worktree_read,
                    system,
                    &json!({"worktree": "/srv/workspace", "renames": true, "at": at()}),
                )
                .map(drop)
            }),
            ("checkout", &|system| {
                git_fixture!(
                    checkout,
                    system,
                    &json!({"worktree": "/srv/workspace", "branch": "main", "at": at()}),
                )
                .map(drop)
            }),
            ("fetch", &|system| {
                git_fixture!(fetch, system, &json!({"repository": "/srv/workspace", "ref": "refs/heads/main", "into": "refs/heads/x",
                    "source": {"url": {"url": "https://example.com/r.git"}}, "at": at()})).map(drop)
            }),
        ];
        for (name, action) in actions {
            let (answer, calls) = calls_for(action);
            assert_eq!(answer, "git.repository_refused", "{name} with {key}");
            let gits: Vec<&Vec<String>> = calls
                .iter()
                .filter(|argv| argv.iter().any(|part| part == "/usr/bin/git"))
                .collect();
            assert_eq!(
                gits.len(),
                1,
                "{name} with {key}: only the configuration was read: {gits:?}"
            );
            assert!(gits[0].ends_with(&[
                "config".to_owned(),
                "--list".to_owned(),
                "--null".to_owned(),
                "--show-scope".to_owned(),
                "--includes".to_owned()
            ]));
            // The listing reaches no transport: `protocol.allow=never` and no protocol allowed after it.
            assert_eq!(settings_of(gits[0]), trusted(&[]), "{name} with {key}");
        }
    }
}

#[cfg(target_os = "linux")]
#[test]
fn a_call_killed_before_the_deadline_is_a_read_failure_and_only_a_passed_deadline_a_timeout() {
    // Inside an instance: `timeout`'s or another KILL (137) while the budget still runs is no timeout.
    for killed in [137, 124] {
        let system = recording(&[
            ("incus query", Some(0), RUNNING, ""),
            ("-printf %y%Y", Some(0), "dd", ""),
            (
                "config --list --null --show-scope --includes",
                Some(killed),
                "",
                "",
            ),
        ]);
        assert_eq!(
            code(git_fixture!(
                worktree_read,
                &system,
                &json!({"worktree": "/srv/workspace", "at": at(), "budget_ms": 5000})
            )),
            "git.read_failed"
        );
    }
    // On the Node: a call that dies of a signal early is a failure; one still running at the deadline is a timeout.
    let s = scratch();
    let mut system = s.system;
    system.deadline = Some(std::time::Instant::now() + std::time::Duration::from_secs(5));
    let killed = system
        .exec(
            &[
                "/bin/sh".to_owned(),
                "-c".to_owned(),
                "kill -KILL $$".to_owned(),
            ],
            &[],
            &[],
        )
        .expect("ran");
    assert_eq!(code(system.expired(killed)), "git.read_failed");
    system.deadline = Some(std::time::Instant::now() + std::time::Duration::from_millis(100));
    assert_eq!(
        code(system.exec(&["/bin/sleep".to_owned(), "5".to_owned()], &[], &[])),
        "git.read_timeout"
    );
}

#[cfg(target_os = "linux")]
#[test]
fn a_probe_reads_the_reason_alone_so_a_path_named_like_one_never_reads_as_missing() {
    for name in [
        "No such file or directory",
        "Not a directory",
        "Too many levels of symbolic links",
    ] {
        let path = format!("/srv/private/{name}");
        let denied = format!("/usr/bin/find: '{path}': Permission denied\n");
        let system = || {
            recording(&[
                ("incus query", Some(0), RUNNING, ""),
                ("-printf %y%Y", Some(1), "", denied.as_str()),
            ])
        };
        assert_eq!(
            code(git_fixture!(
                worktree_read,
                &system(),
                &json!({"worktree": path, "at": at(), "budget_ms": 5000})
            )),
            "git.read_failed",
            "{name}"
        );
        for (repository, bundle) in [(path.as_str(), "/srv/b.bundle"), ("/srv/r", path.as_str())] {
            let fetch_system = recording(&[
                ("incus query", Some(0), RUNNING, ""),
                ("-printf %y%Y", Some(1), "", denied.as_str()),
            ]);
            assert_eq!(
                code(git_fixture!(
                    fetch,
                    &fetch_system,
                    &json!({"repository": repository, "ref": "refs/heads/x", "into": "refs/heads/x",
                        "source": {"bundle": {"path": bundle}}, "at": at()})
                )),
                "git.fetch_failed",
                "{name}: {repository} {bundle}"
            );
        }
        // On the Node, the same names below a folder the reader cannot search fail too.
        let s = scratch();
        let private = s.at("private");
        std::fs::create_dir(&private).expect("folder");
        std::fs::create_dir(private.join(name)).expect("named");
        std::fs::set_permissions(
            &private,
            std::os::unix::fs::PermissionsExt::from_mode(0o000),
        )
        .expect("chmod");
        let read = git_fixture!(
            worktree_read,
            &s.system,
            &json!({"worktree": private.join(name).display().to_string()}),
        );
        std::fs::set_permissions(
            &private,
            std::os::unix::fs::PermissionsExt::from_mode(0o700),
        )
        .expect("chmod back");
        assert_eq!(code(read), "git.read_failed", "{name} on the Node");
    }
    // The exact reason, for the exact path, still reads as missing.
    let system = recording(&[
        ("incus query", Some(0), RUNNING, ""),
        (
            "-printf %y%Y",
            Some(1),
            "",
            "/usr/bin/find: '/srv/gone': No such file or directory\n",
        ),
    ]);
    let read = serde_json::to_value(
        git_fixture!(
            worktree_read,
            &system,
            &json!({"worktree": "/srv/gone", "at": at()})
        )
        .expect("absent"),
    )
    .expect("json");
    assert_eq!(read, json!({"state": "absent"}));
}

/// The same cases as the host family's `instance_and_project_names_follow_the_incus_rules` (`crates/host/src/at_tests.rs`):
/// both validators accept and refuse exactly the same names.
#[cfg(target_os = "linux")]
#[test]
fn names_follow_the_incus_rules_as_the_host_family_does() {
    let a63 = "a".repeat(63);
    let nines = "9".repeat(21);
    let p64 = "p".repeat(64);
    let a64 = "a".repeat(64);
    let p65 = "p".repeat(65);
    let accepted: [(&str, &str); 11] = [
        ("copies", "1ab"),
        ("copies", &a63),
        ("copies", &nines),
        (&p64, "copy-1"),
        ("a.b", "a--b"),
        ("a@b~c", "A1"),
        ("1", "x"),
        ("a:b", "x"),
        ("a\u{1}b", "x"),
        ("a\u{7f}b", "x"),
        ("aéb", "x"),
    ];
    for (project, name) in accepted {
        let system = recording(&[("incus query", Some(0), r#"{"status": "Stopped"}"#, "")]);
        let at = json!({"instance": {"project": project, "name": name}, "user": "agent"});
        assert_eq!(
            code(git_fixture!(
                worktree_read,
                &system,
                &json!({"worktree": "/w", "at": at})
            )),
            "git.instance_unavailable",
            "{project:?} {name:?}"
        );
    }
    let refused: [(&str, &str); 28] = [
        ("copies", "123"),
        ("copies", "-ab"),
        ("copies", "ab-"),
        ("copies", "a.b"),
        ("copies", "a_b"),
        ("copies", "aéb"),
        ("copies", &a64),
        ("copies", ""),
        ("a_b", "x"),
        ("ab.", "x"),
        ("-ab", "x"),
        ("a b", "x"),
        ("a+b", "x"),
        ("a/b", "x"),
        ("a\tb", "x"),
        ("a\u{a0}b", "x"),
        ("a\u{2003}b", "x"),
        ("a$b", "x"),
        ("a?b", "x"),
        ("a&b", "x"),
        ("a\"b", "x"),
        ("a'b", "x"),
        ("a`b", "x"),
        ("a*b", "x"),
        ("éa", "x"),
        (&p65, "x"),
        ("", "x"),
        // No argument can carry a NUL: refused apart from the naming rule.
        ("a\0b", "x"),
    ];
    for (project, name) in refused {
        let system = recording(&[]);
        let at = json!({"instance": {"project": project, "name": name}, "user": "agent"});
        assert_eq!(
            code(git_fixture!(
                worktree_read,
                &system,
                &json!({"worktree": "/w", "at": at})
            )),
            "git.input_invalid",
            "{project:?} {name:?}"
        );
        assert_eq!(
            calls(&system).len(),
            0,
            "nothing ran for {project:?} {name:?}"
        );
    }
}

/// What `find` prints in the C locale for a path it cannot read: it escapes the path, so a reason is read from the line's
/// end alone.
#[cfg(target_os = "linux")]
fn find_said(escaped: &str, reason: &str) -> String {
    format!("/usr/bin/find: '{escaped}': {reason}\n")
}

#[cfg(target_os = "linux")]
#[test]
#[expect(
    clippy::too_many_lines,
    reason = "each name through each probe, then each refusal"
)]
fn a_probe_takes_the_reason_from_the_line_end_whatever_find_does_to_the_path() {
    let probed = |stderr: &str| {
        recording(&[
            ("incus query", Some(0), RUNNING, ""),
            ("-printf %y%Y", Some(1), "", stderr),
        ])
    };
    let read = |stderr: &str, path: &str| {
        git_fixture!(
            worktree_read,
            &probed(stderr),
            &json!({"worktree": path, "at": at(), "budget_ms": 5000}),
        )
        .map(|read| serde_json::to_value(read).expect("json"))
    };
    // Only the probed path answers `stderr`; the other is present.
    let fetch_at = |stderr: &str, repository: &str, bundle: &str| {
        let (probed_path, present) = if repository == "/srv/r" {
            (bundle, "/srv/r")
        } else {
            (repository, bundle)
        };
        let system = recording(&[
            ("incus query", Some(0), RUNNING, ""),
            (&format!("{FIND} {present} -maxdepth 0"), Some(0), "ff", ""),
            (
                &format!("{FIND} {probed_path} -maxdepth 0"),
                Some(1),
                "",
                stderr,
            ),
        ]);
        git_fixture!(
            fetch,
            &system,
            &json!({"repository": repository, "ref": "refs/heads/x", "into": "refs/heads/x",
                "source": {"bundle": {"path": bundle}}, "at": at()}),
        )
    };
    // How `find` 4.10 escaped these names in the C locale on a real guest.
    for (path, escaped) in [
        ("/srv/client's repo", "/srv/client\\'s repo"),
        ("/srv/client\\repo", "/srv/client\\\\repo"),
        ("/srv/café", "/srv/caf\\303\\251"),
    ] {
        let missing = find_said(escaped, "No such file or directory");
        assert_eq!(
            read(&missing, path).expect("absent"),
            json!({"state": "absent"}),
            "{path}"
        );
        assert_eq!(
            code(fetch_at(&missing, path, "/srv/b.bundle")),
            "git.repository_missing",
            "{path}"
        );
        assert_eq!(
            code(fetch_at(&missing, "/srv/r", path)),
            "git.fetch_failed",
            "{path}"
        );
        for reason in ["Not a directory", "Too many levels of symbolic links"] {
            let unresolved = find_said(&format!("{escaped}/x"), reason);
            let below = format!("{path}/x");
            // As on the Node: the work tree read fails, and a repository that does not resolve is missing.
            assert_eq!(
                code(read(&unresolved, &below)),
                "git.read_failed",
                "{below} {reason}"
            );
            assert_eq!(
                code(fetch_at(&unresolved, &below, "/srv/b.bundle")),
                "git.repository_missing",
                "{below} {reason}"
            );
            assert_eq!(
                code(fetch_at(&unresolved, "/srv/r", &below)),
                "git.fetch_failed",
                "{below} {reason}"
            );
        }
    }
    // A path that holds a reason, below a folder the user cannot search, fails; so do two lines and no message at all.
    for name in [
        "No such file or directory",
        "Not a directory",
        "Too many levels of symbolic links",
    ] {
        let path = format!("/srv/private/{name}");
        let denied = find_said(&path, "Permission denied");
        assert_eq!(code(read(&denied, &path)), "git.read_failed", "{name}");
        assert_eq!(
            code(fetch_at(&denied, &path, "/srv/b.bundle")),
            "git.fetch_failed",
            "{name}"
        );
        assert_eq!(
            code(fetch_at(&denied, "/srv/r", &path)),
            "git.fetch_failed",
            "{name}"
        );
    }
    let two = format!(
        "{}{}",
        find_said("/srv/a\nb", "Permission denied"),
        find_said("x", "No such file or directory")
    );
    assert_eq!(code(read(&two, "/srv/ab")), "git.read_failed");
    assert_eq!(code(read("", "/srv/gone")), "git.read_failed");
    assert_eq!(
        code(read(
            "/usr/bin/find: '/srv/gone': No such file or directory",
            "/srv/gone"
        )),
        "git.read_failed",
        "a line without its end"
    );
}

/// The `-c` values of one Git argument list, in order.
#[cfg(target_os = "linux")]
fn settings_of(argv: &[String]) -> Vec<String> {
    argv.windows(2)
        .filter(|pair| pair[0] == "-c")
        .map(|pair| pair[1].clone())
        .collect()
}

/// The fixed settings every Git call with `at` takes, the order's own `/srv/workspace` trusted among them, then a call's
/// own.
#[cfg(target_os = "linux")]
fn trusted(extra: &[&str]) -> Vec<String> {
    FIXED
        .iter()
        .chain(&["safe.directory=/srv/workspace"])
        .chain(extra)
        .map(|setting| (*setting).to_owned())
        .collect()
}

#[cfg(target_os = "linux")]
#[test]
fn only_a_fetch_reaches_a_transport_and_only_the_one_its_order_names() {
    let bundle = recording(&[
        ("incus query", Some(0), RUNNING, ""),
        ("-maxdepth 0 -printf %y%Y", Some(0), "ff", ""),
        ("--is-bare-repository", Some(0), "false\n", ""),
        ("--absolute-git-dir", Some(0), "/srv/workspace/.git\n", ""),
        ("symbolic-ref --quiet -- refs/heads/sync", Some(1), "", ""),
        (
            "show-ref --verify --hash -- refs/heads/sync",
            Some(1),
            "",
            "fatal: 'refs/heads/sync' - not a valid ref",
        ),
        (
            "bundle list-heads",
            Some(0),
            "2222222222222222222222222222222222222222 refs/heads/main\n",
            "",
        ),
        ("--show-object-format", Some(0), "sha1\n", ""),
        ("fetch --quiet", Some(0), "", ""),
    ]);
    // The recording never moves the ref, so the read-back fails after every call has run.
    let fetched = git_fixture!(
        fetch,
        &bundle,
        &json!({"repository": "/srv/workspace", "ref": "refs/heads/main", "into": "refs/heads/sync",
        "source": {"bundle": {"path": "/tmp/sync.bundle"}}, "at": at()}),
    );
    assert_eq!(
        code(fetched),
        "git.fetch_failed",
        "the recording never moves the ref"
    );
    let url = recording(&[
        ("incus query", Some(0), RUNNING, ""),
        ("-maxdepth 0 -printf %y%Y", Some(0), "dd", ""),
        ("--is-bare-repository", Some(0), "false\n", ""),
        ("--absolute-git-dir", Some(0), "/srv/workspace/.git\n", ""),
        ("symbolic-ref --quiet -- refs/heads/sync", Some(1), "", ""),
        (
            "show-ref --verify --hash -- refs/heads/sync",
            Some(1),
            "",
            "fatal: 'refs/heads/sync' - not a valid ref",
        ),
        (
            "ls-remote",
            Some(0),
            "2222222222222222222222222222222222222222\trefs/heads/main\n",
            "",
        ),
        ("--show-object-format", Some(0), "sha1\n", ""),
        ("fetch --quiet", Some(0), "", ""),
    ]);
    let _ = git_fixture!(
        fetch,
        &url,
        &json!({"repository": "/srv/workspace", "ref": "refs/heads/main", "into": "refs/heads/sync",
        "source": {"url": {"url": "https://example.com/r.git"}}, "at": at()}),
    );
    for (system, transport, allow_env) in [
        (
            &bundle,
            "protocol.file.allow=always",
            "GIT_ALLOW_PROTOCOL=file",
        ),
        (
            &url,
            "protocol.https.allow=always",
            "GIT_ALLOW_PROTOCOL=https",
        ),
    ] {
        let gits: Vec<Vec<String>> = calls(system)
            .into_iter()
            .filter(|argv| argv.iter().any(|part| part == "/usr/bin/git"))
            .collect();
        assert!(gits.len() >= 5, "{gits:?}");
        for argv in &gits {
            let remote = argv
                .iter()
                .any(|part| part == "list-heads" || part == "ls-remote")
                || argv.windows(2).any(|pair| pair == ["fetch", "--quiet"]);
            let expected = if remote {
                trusted(&[transport])
            } else {
                trusted(&[])
            };
            assert_eq!(settings_of(argv), expected, "{argv:?}");
            let expected_env = if remote {
                allow_env
            } else {
                "GIT_ALLOW_PROTOCOL="
            };
            assert!(
                argv.iter().any(|part| part == expected_env),
                "expected {expected_env} in {argv:?}"
            );
        }
        assert!(
            gits.iter()
                .any(|argv| settings_of(argv).contains(&transport.to_owned())),
            "the source's transport is allowed: {transport}"
        );
    }
}

#[test]
fn keys_that_only_look_like_a_partial_clone_read_as_on_main() {
    for (key, value) in [
        ("extensions.partialCloneBackup", "origin"),
        ("remote.promisor", "true"),
        ("remote.partialCloneFilter", "blob:none"),
    ] {
        let s = scratch();
        let (tree, _, _) = work(&s);
        git(&tree, &["config", key, value]);
        let read = git_fixture!(
            worktree_read,
            &s.system,
            &json!({"worktree": tree.display().to_string()})
        )
        .expect(key);
        assert_eq!(
            serde_json::to_value(read).expect("json")["state"],
            "present",
            "{key}"
        );
    }
    // The partial-clone keys themselves, in any case, still refuse.
    for key in [
        "extensions.partialClone",
        "remote.origin.promisor",
        "Remote.Origin.PartialCloneFilter",
        "remote.a.b.promisor",
        "remote.a.b.partialCloneFilter",
    ] {
        let s = scratch();
        let (tree, _, _) = work(&s);
        git(&tree, &["config", key, "x"]);
        assert_eq!(
            code(git_fixture!(
                worktree_read,
                &s.system,
                &json!({"worktree": tree.display().to_string()})
            )),
            "git.repository_refused",
            "{key}"
        );
    }
}

/// Every ref of a repository with its object, and whether it holds `FETCH_HEAD`.
fn refs_of(repository: &Path) -> (String, bool) {
    (
        git(
            repository,
            &["for-each-ref", "--format=%(refname) %(objectname)"],
        ),
        git(repository, &["rev-parse", "--git-dir"])
            .parse::<PathBuf>()
            .map_or(true, |folder| {
                repository.join(folder).join("FETCH_HEAD").exists()
            }),
    )
}

#[test]
#[expect(
    clippy::too_many_lines,
    reason = "one import, its repeat and its every refusal"
)]
fn a_fetch_without_into_imports_the_objects_and_writes_no_ref_or_fetch_head() {
    let s = scratch();
    let (tree, first, second) = work(&s);
    git(&tree, &["branch", "base", &first]);
    let base = s.at("base.bundle");
    let on = s.at("on.bundle");
    git(
        &tree,
        &[
            "bundle",
            "create",
            "--quiet",
            base.to_str().expect("path"),
            "base",
        ],
    );
    git(
        &tree,
        &[
            "bundle",
            "create",
            "--quiet",
            on.to_str().expect("path"),
            "main",
            &format!("^{first}"),
        ],
    );
    // A copy that holds the first commit only, under its own branch.
    let copy = s.at("copy");
    std::fs::create_dir(&copy).expect("copy");
    git(&copy, &["init", "--quiet"]);
    git(
        &copy,
        &[
            "fetch",
            "--quiet",
            "--update-head-ok",
            "--no-write-fetch-head",
            base.to_str().expect("path"),
            "base:refs/heads/main",
        ],
    );
    git(&copy, &["reset", "--quiet", "--hard", "main"]);
    let before = refs_of(&copy);
    assert!(!before.1);
    let import =
        json!({"repository": copy, "source": {"bundle": {"path": on}}, "ref": "refs/heads/main"});
    assert_eq!(
        git_fixture!(fetch, &s.system, &import),
        Ok(fetch::Fetched {
            commit: Some(second.clone()),
            changes: 1
        })
    );
    assert_eq!(refs_of(&copy), before, "no ref and no FETCH_HEAD");
    git(&copy, &["cat-file", "-e", &format!("{second}^{{commit}}")]);
    assert_eq!(
        git_fixture!(fetch, &s.system, &import),
        Ok(fetch::Fetched {
            commit: Some(second),
            changes: 0
        }),
        "a repeat changes nothing"
    );
    assert_eq!(
        git_fixture!(
            fetch,
            &s.system,
            &json!({"repository": copy, "source": {"bundle": {"path": on}}, "ref": "refs/heads/gone"})
        ),
        Ok(fetch::Fetched {
            commit: None,
            changes: 0
        }),
        "a bundle that lacks the ref changes nothing"
    );
    assert_eq!(refs_of(&copy), before);

    // A repository that lacks the bundle's prerequisite fails before any object is written.
    let empty = s.at("empty");
    std::fs::create_dir(&empty).expect("empty");
    git(&empty, &["init", "--quiet"]);
    let objects = || {
        std::fs::read_dir(empty.join(".git/objects"))
            .expect("objects")
            .count()
    };
    let held = objects();
    assert_eq!(
        code(git_fixture!(
            fetch,
            &s.system,
            &json!({"repository": empty, "source": {"bundle": {"path": on}}, "ref": "refs/heads/main"})
        )),
        "git.fetch_failed"
    );
    assert_eq!(objects(), held);
    assert_eq!(refs_of(&empty), (String::new(), false));

    for bad in [
        json!({"repository": copy, "source": {"bundle": {"path": on}}, "ref": "refs/heads/main", "into": null}),
        json!({"repository": copy, "source": {"bundle": {"path": on}}, "ref": "refs/heads/main", "create": true}),
        json!({"repository": copy, "source": {"url": {"url": "https://example.com/r.git"}}, "ref": "refs/heads/main"}),
        json!({"repository": copy, "source": {"bundle": {"path": on}}, "ref": "main"}),
    ] {
        assert_eq!(
            code(git_fixture!(fetch, &s.system, &bad)),
            "git.input_invalid",
            "{bad}"
        );
    }
    assert_eq!(
        code(git_fixture!(
            fetch,
            &s.system,
            &json!({"repository": s.at("gone"), "source": {"bundle": {"path": on}}, "ref": "refs/heads/main"})
        )),
        "git.repository_missing"
    );
    git(&copy, &["config", "url.ext::x.insteadOf", "file://"]);
    assert_eq!(
        code(git_fixture!(fetch, &s.system, &import)),
        "git.repository_refused"
    );
}

#[cfg(target_os = "linux")]
#[test]
#[expect(
    clippy::too_many_lines,
    reason = "one recorded import, its every call checked"
)]
fn with_at_a_fetch_without_into_turns_gc_and_maintenance_off_and_names_no_destination() {
    let system = recording(&[
        ("incus query", Some(0), RUNNING, ""),
        ("-maxdepth 0 -printf %y%Y", Some(0), "fd", ""),
        ("--is-bare-repository", Some(0), "false\n", ""),
        ("--absolute-git-dir", Some(0), "/srv/workspace/.git\n", ""),
        (
            "bundle list-heads",
            Some(0),
            "2222222222222222222222222222222222222222 refs/orbit/task-base-7\n",
            "",
        ),
        ("--show-object-format", Some(0), "sha1\n", ""),
        ("bundle verify --quiet", Some(0), "", ""),
        (
            "rev-parse --verify --quiet",
            Some(0),
            "2222222222222222222222222222222222222222\n",
            "",
        ),
        ("fetch --quiet", Some(0), "", ""),
    ]);
    let fetched = git_fixture!(
        fetch,
        &system,
        &json!({"repository": "/srv/workspace", "ref": "refs/orbit/task-base-7",
        "source": {"bundle": {"path": "/var/tmp/orbit-task-base-7/base.bundle"}}, "at": at()}),
    );
    assert_eq!(
        fetched,
        Ok(fetch::Fetched {
            commit: Some("2222222222222222222222222222222222222222".to_owned()),
            changes: 0
        }),
        "the recording holds the commit before and after"
    );
    let recorded = calls(&system);
    let gits: Vec<&Vec<String>> = recorded
        .iter()
        .filter(|argv| argv.iter().any(|part| part == "/usr/bin/git"))
        .collect();
    assert!(
        gits[0].iter().any(|part| part == "--show-scope"),
        "the configuration is read first: {:?}",
        gits[0]
    );
    let fetch_call = gits
        .iter()
        .find(|argv| argv.windows(2).any(|pair| pair == ["fetch", "--quiet"]))
        .expect("fetch");
    assert_eq!(
        settings_of(fetch_call),
        trusted(&[
            "protocol.file.allow=always",
            "gc.auto=0",
            "maintenance.auto=false"
        ])
    );
    assert!(fetch_call.ends_with(&[
        "fetch".to_owned(),
        "--quiet".to_owned(),
        "--no-tags".to_owned(),
        "--no-write-fetch-head".to_owned(),
        "--no-recurse-submodules".to_owned(),
        "--".to_owned(),
        "/var/tmp/orbit-task-base-7/base.bundle".to_owned(),
        "refs/orbit/task-base-7".to_owned()
    ]));
    assert_eq!(fetch_call[..2], ["/usr/bin/incus", "--project"]);
    let probes: Vec<&String> = gits
        .iter()
        .filter(|argv| {
            argv.iter().any(|part| part == "--quiet") && argv.iter().any(|part| part == "rev-parse")
        })
        .map(|argv| {
            assert_eq!(
                argv[argv.len() - 5..argv.len() - 1],
                ["rev-parse", "--verify", "--quiet", "--end-of-options"]
            );
            &argv[argv.len() - 1]
        })
        .collect();
    assert_eq!(
        probes,
        [
            "2222222222222222222222222222222222222222^{object}",
            "2222222222222222222222222222222222222222^{commit}",
            "2222222222222222222222222222222222222222^{commit}"
        ],
        "held before, a commit before, and a commit after the import"
    );
    for argv in gits.iter().filter(|argv| {
        !argv.windows(2).any(|pair| {
            pair == ["fetch", "--quiet"]
                || pair == ["bundle", "list-heads"]
                || pair == ["bundle", "verify"]
        })
    }) {
        assert_eq!(settings_of(argv), trusted(&[]), "{argv:?}");
    }

    let lacking = recording(&[
        ("incus query", Some(0), RUNNING, ""),
        ("-maxdepth 0 -printf %y%Y", Some(0), "fd", ""),
        ("--is-bare-repository", Some(0), "false\n", ""),
        ("--absolute-git-dir", Some(0), "/srv/workspace/.git\n", ""),
        ("bundle verify --quiet", Some(0), "", ""),
        ("bundle list-heads", Some(0), "", ""),
        (
            "fetch --quiet",
            Some(1),
            "",
            "error: Repository lacks these prerequisite commits:",
        ),
    ]);
    assert_eq!(
        git_fixture!(
            fetch,
            &lacking,
            &json!({"repository": "/srv/workspace", "ref": "refs/orbit/task-base-7",
            "source": {"bundle": {"path": "/var/tmp/orbit-task-base-7/base.bundle"}}, "at": at()}),
        ),
        Ok(fetch::Fetched {
            commit: None,
            changes: 0
        }),
        "a bundle that lacks the ref runs no fetch"
    );
    assert!(!calls(&lacking)
        .iter()
        .any(|argv| argv.windows(2).any(|pair| pair == ["fetch", "--quiet"])));
    let unknown = recording(&[
        ("incus query", Some(0), RUNNING, ""),
        ("-maxdepth 0 -printf %y%Y", Some(0), "fd", ""),
        ("--is-bare-repository", Some(0), "false\n", ""),
        ("--absolute-git-dir", Some(0), "/srv/workspace/.git\n", ""),
        (
            "bundle list-heads",
            Some(0),
            "2222222222222222222222222222222222222222 refs/orbit/task-base-7\n",
            "",
        ),
        ("bundle verify --quiet", Some(0), "", ""),
        ("--show-object-format", Some(0), "sha1\n", ""),
        (
            "rev-parse --verify --quiet",
            Some(128),
            "",
            "fatal: bad object",
        ),
    ]);
    assert_eq!(
        code(git_fixture!(
            fetch,
            &unknown,
            &json!({"repository": "/srv/workspace", "ref": "refs/orbit/task-base-7",
            "source": {"bundle": {"path": "/var/tmp/orbit-task-base-7/base.bundle"}}, "at": at()}),
        )),
        "git.fetch_failed",
        "only a silent exit 1 reads as a commit the repository lacks"
    );
}

#[cfg(target_os = "linux")]
#[test]
fn a_fetch_without_into_verifies_prerequisites_before_every_answer() {
    let s = scratch();
    let (tree, first, _) = work(&s);
    let on = s.at("on.bundle");
    git(
        &tree,
        &[
            "bundle",
            "create",
            "--quiet",
            on.to_str().expect("path"),
            "main",
            &format!("^{first}"),
        ],
    );
    let empty = s.at("empty");
    std::fs::create_dir(&empty).expect("empty");
    git(&empty, &["init", "--quiet"]);
    assert_eq!(
        code(git_fixture!(
            fetch,
            &s.system,
            &json!({"repository": empty, "source": {"bundle": {"path": on}}, "ref": "refs/heads/gone"})
        )),
        "git.fetch_failed",
        "a bundle the repository cannot read fails even for a ref it lacks"
    );
    // A repository that already holds the commit still fails when the bundle's prerequisites are missing: nothing answers
    // before the verification.
    let held = recording(&[
        ("incus query", Some(0), RUNNING, ""),
        ("-maxdepth 0 -printf %y%Y", Some(0), "fd", ""),
        ("--is-bare-repository", Some(0), "false\n", ""),
        ("--absolute-git-dir", Some(0), "/srv/workspace/.git\n", ""),
        (
            "bundle verify --quiet",
            Some(1),
            "",
            "error: Repository lacks these prerequisite commits:",
        ),
        (
            "bundle list-heads",
            Some(0),
            "2222222222222222222222222222222222222222 refs/orbit/task-base-7\n",
            "",
        ),
        ("--show-object-format", Some(0), "sha1\n", ""),
        (
            "rev-parse --verify --quiet",
            Some(0),
            "2222222222222222222222222222222222222222\n",
            "",
        ),
        ("fetch --quiet", Some(0), "", ""),
    ]);
    assert_eq!(
        code(git_fixture!(
            fetch,
            &held,
            &json!({"repository": "/srv/workspace", "ref": "refs/orbit/task-base-7",
            "source": {"bundle": {"path": "/var/tmp/b.bundle"}}, "at": at()})
        )),
        "git.fetch_failed"
    );
    let recorded = calls(&held);
    let verify = recorded
        .iter()
        .find(|argv| argv.windows(2).any(|pair| pair == ["bundle", "verify"]))
        .expect("verify");
    assert!(verify.ends_with(&["--".to_owned(), "/var/tmp/b.bundle".to_owned()]));
    assert_eq!(
        settings_of(verify),
        trusted(&["protocol.file.allow=always"])
    );
    assert!(
        !recorded.iter().any(|argv| argv
            .iter()
            .any(|part| part == "list-heads" || part == "fetch")),
        "nothing after the failed verification: {recorded:?}"
    );
}

#[test]
fn a_fetch_without_into_refuses_a_ref_that_names_no_commit() {
    let s = scratch();
    let (tree, _, second) = work(&s);
    git(
        &tree,
        &["update-ref", "refs/tree", &format!("{second}^{{tree}}")],
    );
    let trees = s.at("tree.bundle");
    git(
        &tree,
        &[
            "bundle",
            "create",
            "--quiet",
            trees.to_str().expect("path"),
            "refs/tree",
        ],
    );
    let copy = s.at("copy");
    std::fs::create_dir(&copy).expect("copy");
    git(&copy, &["init", "--quiet"]);
    let before = refs_of(&copy);
    let import =
        json!({"repository": copy, "source": {"bundle": {"path": trees}}, "ref": "refs/tree"});
    for attempt in ["first", "repeat"] {
        assert_eq!(
            code(git_fixture!(fetch, &s.system, &import)),
            "git.fetch_failed",
            "{attempt}: a tree is no commit"
        );
        assert_eq!(
            refs_of(&copy),
            before,
            "{attempt}: no ref and no FETCH_HEAD"
        );
    }
}

#[test]
fn a_fetch_without_into_imports_a_tag_of_a_commit_then_repeats_with_no_change() {
    let s = scratch();
    let (tree, _, second) = work(&s);
    git(&tree, &["tag", "-a", "-m", "t", "annotated", &second]);
    let tag = git(&tree, &["rev-parse", "refs/tags/annotated"]);
    let tagged = s.at("tag.bundle");
    git(
        &tree,
        &[
            "bundle",
            "create",
            "--quiet",
            tagged.to_str().expect("path"),
            "refs/tags/annotated",
        ],
    );
    let empty = s.at("empty");
    std::fs::create_dir(&empty).expect("empty");
    git(&empty, &["init", "--quiet"]);
    let before = refs_of(&empty);
    let import = json!({"repository": empty, "source": {"bundle": {"path": tagged}}, "ref": "refs/tags/annotated"});
    assert_eq!(
        git_fixture!(fetch, &s.system, &import),
        Ok(fetch::Fetched {
            commit: Some(tag.clone()),
            changes: 1
        }),
        "the advertised tag, which peels to a commit"
    );
    assert_eq!(
        git(&empty, &["rev-parse", &format!("{tag}^{{commit}}")]),
        second
    );
    assert_eq!(
        git_fixture!(fetch, &s.system, &import),
        Ok(fetch::Fetched {
            commit: Some(tag),
            changes: 0
        }),
        "a repeat changes nothing"
    );
    assert_eq!(refs_of(&empty), before, "no ref and no FETCH_HEAD");
}

/// Main's `tasks.sync` count of a work tree: each entry of `git status --porcelain=v1 -z --untracked-files=all`, `??` as
/// untracked and any other as modified, with a rename's or a copy's source skipped.
fn v1_counts(tree: &Path) -> (u32, u32) {
    let status = git_raw(
        tree,
        &["status", "--porcelain=v1", "-z", "--untracked-files=all"],
    );
    let (mut modified, mut untracked) = (0, 0);
    let mut entries = status.split(|byte| *byte == 0);
    while let Some(entry) = entries.next() {
        if entry.starts_with(b"??") {
            untracked += 1;
        } else if !entry.is_empty() {
            modified += 1;
            if entry.starts_with(b"R") || entry.starts_with(b"C") {
                entries.next();
            }
        }
    }
    (modified, untracked)
}

/// Test-side Git that may exit with any code, answering its standard output as bytes.
fn git_raw(at: &Path, args: &[&str]) -> Vec<u8> {
    Command::new(GIT)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .args(["-c", "user.name=T", "-c", "user.email=t@t", "-C"])
        .arg(at)
        .args(args)
        .output()
        .expect("git")
        .stdout
}

fn read_json(s: &Scratch, tree: &Path, renames: Option<bool>) -> serde_json::Value {
    let mut input = json!({"worktree": tree});
    if let Some(renames) = renames {
        input["renames"] = json!(renames);
    }
    serde_json::to_value(git_fixture!(worktree_read, &s.system, &input).expect("read"))
        .expect("json")
}

#[test]
#[expect(
    clippy::too_many_lines,
    reason = "one table of work tree states, each compared with porcelain v1"
)]
fn renames_counts_a_staged_rename_once_as_porcelain_v1_and_without_it_the_answer_stays() {
    type Setup = fn(&Path);
    let cases: [(&str, Setup, serde_json::Value, serde_json::Value); 5] = [
        (
            "a staged rename",
            |tree| {
                git(tree, &["mv", "a.txt", "b.txt"]);
            },
            json!({"staged": 1, "unstaged": 0, "unmerged": 0,
                "modified": {"count": 1, "paths": ["b.txt"], "truncated": false}, "renamed_from": {"b.txt": "a.txt"}}),
            json!({"staged": 2, "unstaged": 0, "unmerged": 0,
                "modified": {"count": 2, "paths": ["a.txt", "b.txt"], "truncated": false}}),
        ),
        (
            "a staged rename then a change in the work tree",
            |tree| {
                git(tree, &["mv", "a.txt", "b.txt"]);
                std::fs::write(tree.join("b.txt"), "two\nthree\n").expect("change");
            },
            json!({"staged": 1, "unstaged": 1, "unmerged": 0,
                "modified": {"count": 1, "paths": ["b.txt"], "truncated": false}, "renamed_from": {"b.txt": "a.txt"}}),
            json!({"staged": 2, "unstaged": 1, "unmerged": 0,
                "modified": {"count": 2, "paths": ["a.txt", "b.txt"], "truncated": false}}),
        ),
        (
            "a staged copy, which neither form detects",
            |tree| {
                std::fs::copy(tree.join("a.txt"), tree.join("c.txt")).expect("copy");
                git(tree, &["add", "c.txt"]);
            },
            json!({"staged": 1, "unstaged": 0, "unmerged": 0,
                "modified": {"count": 1, "paths": ["c.txt"], "truncated": false}, "renamed_from": {}}),
            json!({"staged": 1, "unstaged": 0, "unmerged": 0,
                "modified": {"count": 1, "paths": ["c.txt"], "truncated": false}}),
        ),
        (
            "an unmerged path",
            |tree| {
                let first = git(tree, &["rev-parse", "HEAD~1"]);
                git(tree, &["checkout", "--quiet", "-b", "side", &first]);
                std::fs::write(tree.join("a.txt"), "side\n").expect("side");
                git(tree, &["commit", "--quiet", "-am", "side"]);
                git(tree, &["checkout", "--quiet", "main"]);
                git_raw(tree, &["merge", "--quiet", "side"]);
            },
            json!({"staged": 0, "unstaged": 0, "unmerged": 1,
                "modified": {"count": 1, "paths": ["a.txt"], "truncated": false}, "renamed_from": {}}),
            json!({"staged": 0, "unstaged": 0, "unmerged": 1,
                "modified": {"count": 1, "paths": ["a.txt"], "truncated": false}}),
        ),
        (
            "untracked files alone",
            |_| {},
            json!({"staged": 0, "unstaged": 0, "unmerged": 0,
                "modified": {"count": 0, "paths": [], "truncated": false}, "renamed_from": {}}),
            json!({"staged": 0, "unstaged": 0, "unmerged": 0,
                "modified": {"count": 0, "paths": [], "truncated": false}}),
        ),
    ];
    let keys = ["staged", "unstaged", "unmerged", "modified", "renamed_from"];
    let picked = |read: &serde_json::Value| -> serde_json::Value {
        keys.iter()
            .filter_map(|key| {
                read.get(*key)
                    .map(|value| ((*key).to_owned(), value.clone()))
            })
            .collect::<serde_json::Map<_, _>>()
            .into()
    };
    for (name, setup, with, without) in cases {
        let s = scratch();
        let (tree, _, _) = work(&s);
        setup(&tree);
        std::fs::write(tree.join("u.txt"), "u\n").expect("untracked");
        std::fs::create_dir(tree.join("dir")).expect("dir");
        std::fs::write(tree.join("dir/v.txt"), "v\n").expect("untracked");
        let untracked = json!({"count": 2, "paths": ["dir/v.txt", "u.txt"], "truncated": false});

        let renamed = read_json(&s, &tree, Some(true));
        assert_eq!(picked(&renamed), with, "{name} with renames");
        assert_eq!(renamed["untracked"], untracked, "{name} with renames");
        assert_eq!(
            (
                renamed["modified"]["count"].clone(),
                renamed["untracked"]["count"].clone()
            ),
            {
                let (modified, untracked) = v1_counts(&tree);
                (json!(modified), json!(untracked))
            },
            "{name}: renames counts as porcelain v1 does"
        );

        // Without the option, or with `false`, the answer is main's: no `renamed_from`, a rename as two paths.
        let plain = read_json(&s, &tree, None);
        assert_eq!(picked(&plain), without, "{name} without renames");
        assert_eq!(plain["untracked"], untracked, "{name} without renames");
        assert_eq!(
            read_json(&s, &tree, Some(false)),
            plain,
            "{name}: renames false is main's read"
        );
        let mut same = renamed;
        for key in keys {
            same.as_object_mut().expect("object").remove(key);
        }
        let mut rest = plain;
        for key in keys {
            rest.as_object_mut().expect("object").remove(key);
        }
        assert_eq!(same, rest, "{name}: renames changes nothing else");
    }

    let s = scratch();
    let (tree, _, _) = work(&s);
    assert_eq!(
        code(git_fixture!(
            worktree_read,
            &s.system,
            &json!({"worktree": tree, "renames": null})
        )),
        "git.input_invalid"
    );
    assert_eq!(
        code(git_fixture!(
            worktree_read,
            &s.system,
            &json!({"worktree": tree, "renames": "true"})
        )),
        "git.input_invalid"
    );
}

/// The paths porcelain v1 lists as changed and, for each rename or copy, its source.
fn v1_paths(tree: &Path) -> (Vec<String>, std::collections::BTreeMap<String, String>) {
    let status = git_raw(
        tree,
        &["status", "--porcelain=v1", "-z", "--untracked-files=all"],
    );
    let (mut paths, mut sources) = (Vec::new(), std::collections::BTreeMap::new());
    let mut entries = status.split(|byte| *byte == 0);
    while let Some(entry) = entries.next() {
        if entry.is_empty() || entry.starts_with(b"??") {
            continue;
        }
        let path = String::from_utf8_lossy(&entry[3..]).into_owned();
        if entry.starts_with(b"R") || entry.starts_with(b"C") {
            let from = entries.next().expect("source");
            sources.insert(path.clone(), String::from_utf8_lossy(from).into_owned());
        }
        paths.push(path);
    }
    paths.sort();
    (paths, sources)
}

#[test]
fn renames_follows_the_repository_rename_settings_as_porcelain_v1_does() {
    // Git's own precedence: `status.renames`, then `diff.renames`, then renames without copies.
    let cases: [(&[(&str, &str)], u32); 6] = [
        (&[], 2),
        (&[("status.renames", "false")], 3),
        (&[("diff.renames", "false")], 3),
        (&[("status.renames", "copies")], 2),
        (&[("diff.renames", "copies")], 2),
        (&[("diff.renames", "false"), ("status.renames", "true")], 2),
    ];
    for (settings, expected) in cases {
        let s = scratch();
        let (tree, _, _) = work(&s);
        for (key, value) in settings {
            git(&tree, &["config", key, value]);
        }
        git(&tree, &["mv", "a.txt", "b.txt"]);
        std::fs::copy(tree.join("b.txt"), tree.join("c.txt")).expect("copy");
        git(&tree, &["add", "c.txt"]);
        let read = read_json(&s, &tree, Some(true));
        let (v1_count, _) = v1_counts(&tree);
        let (v1_listed, v1_sources) = v1_paths(&tree);
        assert_eq!(
            (read["modified"]["count"].clone(), json!(v1_count)),
            (json!(expected), json!(expected)),
            "{settings:?}: renames counts as porcelain v1 does"
        );
        let mut listed: Vec<String> =
            serde_json::from_value(read["modified"]["paths"].clone()).expect("paths");
        listed.sort();
        assert_eq!(listed, v1_listed, "{settings:?}");
        assert_eq!(read["renamed_from"], json!(v1_sources), "{settings:?}");
    }
}

#[test]
fn a_rename_only_in_the_work_tree_reads_as_one_renamed_path() {
    // `git add -N` of a moved file: porcelain v1 lists ` R b.txt\0a.txt\0`. Main's `tasks.sync` counter skips the source
    // only after a leading `R` or `C`, so it reads `a.txt` as an entry of its own; this read lists the rename once.
    let s = scratch();
    let (tree, _, _) = work(&s);
    std::fs::rename(tree.join("a.txt"), tree.join("b.txt")).expect("move");
    git(&tree, &["add", "-N", "b.txt"]);
    assert_eq!(
        git_raw(&tree, &["status", "--porcelain=v1", "-z"]),
        b" R b.txt\0a.txt\0"
    );
    let read = read_json(&s, &tree, Some(true));
    assert_eq!(
        (
            read["staged"].clone(),
            read["unstaged"].clone(),
            read["modified"].clone(),
            read["renamed_from"].clone()
        ),
        (
            json!(0),
            json!(1),
            json!({"count": 1, "paths": ["b.txt"], "truncated": false}),
            json!({"b.txt": "a.txt"})
        )
    );
}

#[test]
fn a_rename_is_listed_only_with_its_source_within_the_bound() {
    let s = scratch();
    let (tree, _, _) = work(&s);
    // Each rename's two names take about 1 KiB each, so the bound holds some 24 of 40, each with its source.
    let segment = "n".repeat(240);
    let long = format!("{segment}/{segment}/{segment}/{segment}/");
    std::fs::create_dir_all(tree.join(&long)).expect("folders");
    for at in 0..40 {
        let from = format!("{long}{at:02}.from");
        std::fs::write(tree.join(&from), format!("content {at}\n")).expect("file");
    }
    git(&tree, &["add", "."]);
    git(&tree, &["commit", "--quiet", "-m", "many"]);
    for at in 0..40 {
        git(
            &tree,
            &[
                "mv",
                &format!("{long}{at:02}.from"),
                &format!("{long}{at:02}.to"),
            ],
        );
    }
    let read = read_json(&s, &tree, Some(true));
    let paths = read["modified"]["paths"].as_array().expect("paths");
    let renamed = read["renamed_from"].as_object().expect("map");
    assert_eq!(read["modified"]["count"], 40);
    assert_eq!(read["modified"]["truncated"], true);
    assert!(!paths.is_empty() && paths.len() < 40, "{}", paths.len());
    assert_eq!(
        renamed.len(),
        paths.len(),
        "every listed rename names its source"
    );
    for path in paths {
        let path = path.as_str().expect("path");
        assert_eq!(
            renamed.get(path).and_then(serde_json::Value::as_str),
            Some(path.replace(".to", ".from").as_str())
        );
    }
    let answer = serde_json::to_string(&read).expect("json");
    assert!(
        serde_json::to_string(&answer).expect("embedded").len() <= read::ANSWER_BYTES,
        "the answer, as the receipt embeds it, fits its bound"
    );
}

#[test]
fn a_copy_only_in_the_work_tree_reads_as_one_copied_path() {
    // With copies detection on, `git add -N` of a copy: porcelain v1 lists ` C c.txt\0a.txt\0`, which main's `tasks.sync`
    // counter misparses as the ` R` case above; this read lists the copy once, with its source.
    let s = scratch();
    let (tree, _, _) = work(&s);
    git(&tree, &["config", "status.renames", "copies"]);
    std::fs::copy(tree.join("a.txt"), tree.join("c.txt")).expect("copy");
    std::fs::write(tree.join("a.txt"), "two\nmore\n").expect("change");
    git(&tree, &["add", "-N", "c.txt"]);
    assert_eq!(
        git_raw(&tree, &["status", "--porcelain=v1", "-z"]),
        b" M a.txt\0 C c.txt\0a.txt\0"
    );
    let read = read_json(&s, &tree, Some(true));
    assert_eq!(
        (
            read["staged"].clone(),
            read["unstaged"].clone(),
            read["modified"].clone(),
            read["renamed_from"].clone()
        ),
        (
            json!(0),
            json!(2),
            json!({"count": 2, "paths": ["a.txt", "c.txt"], "truncated": false}),
            json!({"c.txt": "a.txt"})
        )
    );
}

/// A guest read of a recorded work tree: a staged rename changed again in the work tree, an added and an unmerged path,
/// and an untracked file, as `status` lists them with and without rename detection.
#[cfg(target_os = "linux")]
fn guest_rename(renames: Option<bool>) -> (serde_json::Value, Vec<Vec<String>>) {
    let oid = "1111111111111111111111111111111111111111";
    let zero = "0000000000000000000000000000000000000000";
    let tail = format!(
        "1 A. N... 000000 100644 100644 {zero} {oid} c.txt\0\
         u UU N... 100644 100644 100644 100644 {oid} {oid} {oid} d.txt\0\
         ? u.txt\0"
    );
    let detected = format!(
        "# branch.oid {oid}\0# branch.head main\0\
         2 RM N... 100644 100644 100644 {oid} {oid} R100 b.txt\0a.txt\0{tail}"
    );
    let apart = format!(
        "# branch.oid {oid}\0# branch.head main\0\
         1 D. N... 100644 000000 000000 {oid} {zero} a.txt\0\
         1 AM N... 000000 100644 100644 {zero} {oid} b.txt\0{tail}"
    );
    let system = recording(&[
        ("incus query", Some(0), RUNNING, ""),
        ("-printf %y%Y", Some(0), "dd", ""),
        ("--show-toplevel", Some(0), "/srv/workspace\n", ""),
        ("--absolute-git-dir", Some(0), "/srv/workspace/.git\n", ""),
        ("-name sharedindex.*", Some(0), "", ""),
        ("symbolic-ref --quiet --no-recurse HEAD", Some(1), "", ""),
        ("symbolic-ref --quiet -- refs/stash", Some(1), "", ""),
        (
            "show-ref --verify --hash -- refs/stash",
            Some(1),
            "",
            "fatal: 'refs/stash' - not a valid ref",
        ),
        (
            "--untracked-files=all --no-renames",
            Some(0),
            apart.as_str(),
            "",
        ),
        ("status --porcelain=v2", Some(0), detected.as_str(), ""),
        ("for-each-ref", Some(0), "", ""),
    ]);
    let mut input = json!({"worktree": "/srv/workspace", "at": at(), "budget_ms": 2000});
    if let Some(renames) = renames {
        input["renames"] = json!(renames);
    }
    let read = serde_json::to_value(git_fixture!(worktree_read, &system, &input).expect("read"))
        .expect("json");
    (read, calls(&system))
}

#[cfg(target_os = "linux")]
#[test]
fn with_at_renames_runs_after_the_configuration_read_with_only_the_fixed_settings() {
    let (read, calls) = guest_rename(Some(true));
    let (plain, plain_calls) = guest_rename(None);
    let counts = |read: &serde_json::Value| {
        (
            read["staged"].clone(),
            read["unstaged"].clone(),
            read["unmerged"].clone(),
            read["modified"].clone(),
            read.get("renamed_from").cloned(),
        )
    };
    assert_eq!(
        counts(&read),
        (
            json!(2),
            json!(1),
            json!(1),
            json!({"count": 3, "paths": ["b.txt", "c.txt", "d.txt"], "truncated": false}),
            Some(json!({"b.txt": "a.txt"})),
        )
    );
    // Without the option the same staged rename is two paths, as on main, and untracked reads the same.
    assert_eq!(
        counts(&plain),
        (
            json!(3),
            json!(1),
            json!(1),
            json!({"count": 4, "paths": ["a.txt", "b.txt", "c.txt", "d.txt"], "truncated": false}),
            None,
        )
    );
    assert_eq!(
        read["untracked"],
        json!({"count": 1, "paths": ["u.txt"], "truncated": false})
    );
    assert_eq!(plain["untracked"], read["untracked"]);
    let status_of = |calls: &[Vec<String>]| -> Vec<String> {
        let gits: Vec<&Vec<String>> = calls
            .iter()
            .filter(|argv| argv.iter().any(|part| part == "/usr/bin/git"))
            .collect();
        assert!(
            gits[0].ends_with(&["--show-scope".to_owned(), "--includes".to_owned()]),
            "the configuration is read first: {gits:?}"
        );
        let status = gits
            .iter()
            .find(|argv| argv.iter().any(|part| part == "status"))
            .expect("status");
        assert_eq!(
            status[..4],
            ["/usr/bin/incus", "--project", "orbit-instances", "exec"]
        );
        assert_eq!(settings_of(status), trusted(&[]), "only the fixed settings");
        assert!(
            !calls
                .iter()
                .flatten()
                .any(|part| part.contains("protocol") && part != "protocol.allow=never"),
            "no transport: {calls:?}"
        );
        let at = status
            .iter()
            .position(|part| part == "status")
            .expect("status");
        status[at..].to_vec()
    };
    // With `renames` no rename flag is passed, so the repository's own settings apply as in porcelain v1.
    assert_eq!(
        status_of(&calls),
        [
            "status",
            "--porcelain=v2",
            "--branch",
            "-z",
            "--untracked-files=all"
        ]
    );
    assert_eq!(
        status_of(&plain_calls),
        [
            "status",
            "--porcelain=v2",
            "--branch",
            "-z",
            "--untracked-files=all",
            "--no-renames"
        ]
    );
}

fn counted_json(s: &Scratch, tree: &Path, renames: Option<bool>) -> serde_json::Value {
    let mut input = json!({"worktree": tree, "counts_only": true});
    if let Some(renames) = renames {
        input["renames"] = json!(renames);
    }
    serde_json::to_value(git_fixture!(worktree_read, &s.system, &input).expect("read"))
        .expect("json")
}

#[test]
fn seed_cleanliness_counts_untracked_and_tracked_changes() {
    let s = scratch();
    let (tree, _, _) = work(&s);
    let clean = || worktree_clean(&s.system, tree.to_str().unwrap(), None).unwrap();
    assert!(clean());
    let extra = tree.join("extra");
    std::fs::write(&extra, "new").unwrap();
    assert!(!clean());
    std::fs::remove_file(extra).unwrap();
    std::fs::write(tree.join("a.txt"), "changed").unwrap();
    assert!(!clean());
    git(&tree, &["add", "a.txt"]);
    assert!(!clean());
}

#[test]
fn source_identity_matches_origin_without_disclosing_it_and_counts_gitlinks() {
    let s = scratch();
    let (tree, first, _) = work(&s);
    let read = || {
        let input = json!({
            "worktree": tree,
            "counts_only": true,
            "source_identity": "github.com/Example/Repo",
        });
        serde_json::to_value(git_fixture!(worktree_read, &s.system, &input).expect("read"))
            .expect("json")
    };

    assert_eq!(read()["origin_matches"], false);
    git(
        &tree,
        &["remote", "add", "origin", "git@GitHub.com:Example/Repo.git"],
    );
    let observed = read();
    assert_eq!(observed["origin_matches"], true);
    assert_eq!(observed["has_gitlinks"], false);

    git(
        &tree,
        &[
            "remote",
            "set-url",
            "origin",
            "https://git:fixture-private@github.com/Example/Repo.git",
        ],
    );
    git(
        &tree,
        &[
            "update-index",
            "--add",
            "--cacheinfo",
            &format!("160000,{first},sub"),
        ],
    );
    let observed = read();
    assert_eq!(observed["origin_matches"], false);
    assert_eq!(observed["has_gitlinks"], true);
    assert!(!observed.to_string().contains("fixture-private"));
    assert!(!observed.to_string().contains("github.com"));
    assert!(!counted_json(&s, &tree, None)
        .as_object()
        .unwrap()
        .contains_key("origin_matches"));
}

/// What main's `tasks.sync` reads of a copy (`kept` and `work` in `instance/src/sync.rs`), with its own Git commands: the
/// top folder, the short branch name, `HEAD`, the porcelain v1 counts and the stash reflog's length.
fn main_sync(tree: &Path) -> serde_json::Value {
    let (modified, untracked) = v1_counts(tree);
    let stashes = if git(tree, &["for-each-ref", "--format=%(refname)", "refs/stash"]).is_empty() {
        0
    } else {
        git(tree, &["reflog", "show", "--format=%H", "refs/stash"])
            .split_whitespace()
            .count()
    };
    let short = git_raw(tree, &["symbolic-ref", "--quiet", "--short", "HEAD"]);
    json!({
        "toplevel": git(tree, &["rev-parse", "--show-toplevel"]),
        "branch": String::from_utf8(short).expect("utf-8").trim(),
        "head": git(tree, &["rev-parse", "HEAD"]),
        "modified": modified, "untracked": untracked, "stashes": stashes,
    })
}

/// The facts main's `tasks.sync` reads, picked from a `counts_only` answer.
fn sync_facts(read: &serde_json::Value) -> serde_json::Value {
    json!({
        "toplevel": read["toplevel"], "branch": read["branch"], "head": read["head"],
        "modified": read["modified"], "untracked": read["untracked"], "stashes": read["stashes"],
    })
}

#[test]
#[cfg_attr(
    not(target_os = "linux"),
    ignore = "APFS refuses file and ref names that are not UTF-8"
)]
fn counts_only_reads_what_the_listing_refuses_as_main_sync_counts_it() {
    type Setup = fn(&Path, &str);
    let cases: [(&str, Setup); 5] = [
        ("a non-UTF-8 untracked name", |tree, _| {
            std::fs::write(tree.join(std::ffi::OsStr::from_bytes(b"raw-\xff")), "x").expect("name");
        }),
        ("a non-UTF-8 modified name", |tree, _| {
            let name = std::ffi::OsStr::from_bytes(b"mod-\xfe");
            std::fs::write(tree.join(name), "x").expect("name");
            let out = Command::new(GIT)
                .args(["-c", "user.name=T", "-c", "user.email=t@t", "-C"])
                .arg(tree)
                .args(["add", "--"])
                .arg(name)
                .output()
                .expect("add");
            assert!(out.status.success(), "add a name that is not UTF-8");
        }),
        ("a non-UTF-8 branch name", |tree, first| {
            let out = Command::new(GIT)
                .arg("-C")
                .arg(tree)
                .arg("update-ref")
                .arg(std::ffi::OsStr::from_bytes(b"refs/heads/raw-\xff"))
                .arg(first)
                .output()
                .expect("update-ref");
            assert!(out.status.success(), "a branch name that is not UTF-8");
        }),
        ("an unrelated symbolic branch", |tree, _| {
            git(
                tree,
                &["symbolic-ref", "refs/heads/alias", "refs/heads/main"],
            );
        }),
        ("700 local branches", |tree, first| {
            use std::fmt::Write as _;
            let refs = (0..700).fold(String::new(), |mut refs, index| {
                let name = format!("branch-{index:04}-{}", "b".repeat(40));
                let _ = writeln!(refs, "create refs/heads/{name} {first}");
                refs
            });
            let mut child = Command::new(GIT)
                .arg("-C")
                .arg(tree)
                .args(["update-ref", "--stdin"])
                .stdin(std::process::Stdio::piped())
                .spawn()
                .expect("update-ref");
            std::io::Write::write_all(child.stdin.as_mut().expect("stdin"), refs.as_bytes())
                .expect("refs");
            assert!(child.wait().expect("wait").success(), "700 branches");
        }),
    ];
    for (case, setup) in cases {
        let s = scratch();
        let (tree, first, second) = work(&s);
        // One untracked file, one staged change and one stash entry beside each case.
        std::fs::write(tree.join("a.txt"), "stashed\n").expect("change");
        git(&tree, &["stash", "--quiet"]);
        std::fs::write(tree.join("new.txt"), "x").expect("untracked");
        std::fs::write(tree.join("a.txt"), "three\n").expect("change");
        git(&tree, &["add", "a.txt"]);
        setup(&tree, &first);
        assert!(
            git_fixture!(worktree_read, &s.system, &json!({"worktree": tree})).is_err(),
            "{case}: the full read refuses"
        );
        let read = counted_json(&s, &tree, Some(true));
        assert_eq!(read["state"], "present", "{case}");
        assert_eq!(read["head"], json!(second), "{case}");
        assert_eq!(read["branch_exists"], json!(true), "{case}");
        assert_eq!(
            sync_facts(&read),
            main_sync(&tree),
            "{case}: as main's tasks.sync reads it"
        );
        assert!(
            read::embedded(&read) < 1024,
            "{case}: bounded, nothing listed: {read}"
        );
        // Sorted, so the check holds with and without serde_json's `preserve_order`.
        let mut keys: Vec<&String> = read.as_object().expect("object").keys().collect();
        keys.sort();
        assert_eq!(
            keys,
            [
                "branch",
                "branch_exists",
                "head",
                "modified",
                "stashes",
                "state",
                "toplevel",
                "untracked"
            ],
            "{case}"
        );
    }
}

#[test]
fn counts_only_gives_the_branch_as_main_abbreviates_it_beside_a_tag_of_its_name() {
    let s = scratch();
    let (tree, _, second) = work(&s);
    git(&tree, &["checkout", "--quiet", "-b", "task-6485"]);
    assert_eq!(counted_json(&s, &tree, Some(true))["branch"], "task-6485");
    git(&tree, &["tag", "task-6485"]);
    let read = counted_json(&s, &tree, Some(true));
    // Main compares `symbolic-ref --short HEAD` with the task branch, which a tag of its name makes `heads/task-6485`.
    assert_eq!(read["branch"], "heads/task-6485");
    assert_eq!(read["branch_exists"], json!(true));
    assert_eq!(read["head"], json!(second));
    assert_eq!(sync_facts(&read), main_sync(&tree));
}

#[test]
fn head_tree_with_counts_binds_the_tree_to_the_observed_head_without_writing_the_index() {
    let s = scratch();
    let (tree, _, head) = work(&s);
    let index = tree.join(".git/index");
    let before = std::fs::read(&index).expect("index");
    let answer = serde_json::to_value(
        git_fixture!(
            worktree_read,
            &s.system,
            &json!({"worktree": tree, "counts_only": true, "head_tree": true}),
        )
        .expect("read"),
    )
    .expect("serialize");
    assert_eq!(answer["head"], head);
    assert_eq!(
        answer["head_tree"],
        git(&tree, &["rev-parse", "HEAD^{tree}"])
    );
    assert_eq!(std::fs::read(&index).expect("index"), before);
    assert!(!counted_json(&s, &tree, Some(true))
        .as_object()
        .unwrap()
        .contains_key("head_tree"));
    assert!(git_fixture!(
        worktree_read,
        &s.system,
        &json!({"worktree": tree, "head_tree": true})
    )
    .is_err());
}

#[test]
fn counts_only_counts_renames_as_the_renames_option_does_and_main_sync_counts_them() {
    let s = scratch();
    let (tree, _, _) = work(&s);
    git(&tree, &["mv", "a.txt", "b.txt"]);
    std::fs::write(tree.join("u.txt"), "x").expect("untracked");
    let with = counted_json(&s, &tree, Some(true));
    let full = read_json(&s, &tree, Some(true));
    assert_eq!(
        (with["modified"].clone(), with["untracked"].clone()),
        (json!(1), json!(1))
    );
    assert_eq!(
        with["modified"], full["modified"]["count"],
        "the count the renames option gives"
    );
    assert_eq!(sync_facts(&with), main_sync(&tree));
    let without = counted_json(&s, &tree, Some(false));
    assert_eq!(without["modified"], json!(2), "a deleted and an added path");
    assert_eq!(
        without["modified"],
        read_json(&s, &tree, None)["modified"]["count"]
    );
}

#[test]
fn counts_only_reads_detached_unborn_and_symbolic_heads_and_refuses_against() {
    let s = scratch();
    let (tree, first, _) = work(&s);
    git(&tree, &["checkout", "--quiet", "--detach", &first]);
    let detached = counted_json(&s, &tree, Some(false));
    assert_eq!(
        (
            detached["branch"].clone(),
            detached["branch_exists"].clone(),
            detached["head"].clone(),
            detached["stashes"].clone()
        ),
        (json!(null), json!(false), json!(first), json!(0))
    );
    git(&tree, &["symbolic-ref", "HEAD", "refs/heads/unborn"]);
    let unborn = counted_json(&s, &tree, Some(false));
    assert_eq!(
        (
            unborn["branch"].clone(),
            unborn["branch_exists"].clone(),
            unborn["head"].clone()
        ),
        (json!("unborn"), json!(false), json!(null))
    );
    // `HEAD` on a symbolic branch still refuses, as in the full read: no primitive acts through one.
    git(
        &tree,
        &["symbolic-ref", "refs/heads/alias", "refs/heads/main"],
    );
    git(&tree, &["symbolic-ref", "HEAD", "refs/heads/alias"]);
    assert_eq!(
        code(git_fixture!(
            worktree_read,
            &s.system,
            &json!({"worktree": tree, "counts_only": true})
        )),
        "git.ref_symbolic"
    );
    for input in [
        json!({"worktree": tree, "counts_only": true, "against": "refs/heads/main"}),
        json!({"worktree": tree, "counts_only": null}),
    ] {
        assert_eq!(
            code(git_fixture!(worktree_read, &s.system, &input)),
            "git.input_invalid",
            "{input}"
        );
    }
}

#[test]
fn without_counts_only_the_answer_is_unchanged() {
    let s = scratch();
    let (tree, _, _) = work(&s);
    std::fs::write(tree.join("a.txt"), "three\n").expect("change");
    std::fs::write(tree.join("u.txt"), "x").expect("untracked");
    let plain = serde_json::to_string(
        &git_fixture!(worktree_read, &s.system, &json!({"worktree": tree})).expect("read"),
    )
    .expect("json");
    let off = git_fixture!(
        worktree_read,
        &s.system,
        &json!({"worktree": tree, "counts_only": false})
    )
    .expect("read");
    assert_eq!(serde_json::to_string(&off).expect("json"), plain);
    // Both texts come from the same struct serialization, whose field order serde_json's `preserve_order` does not change; the
    // listing is checked as a value.
    let value: serde_json::Value = serde_json::from_str(&plain).expect("json");
    assert!(value["heads"]["refs/heads/main"].is_string(), "{plain}");
}

#[cfg(target_os = "linux")]
#[test]
fn with_at_counts_only_reads_the_configuration_first_and_lists_no_branch() {
    let oid = "1111111111111111111111111111111111111111";
    let status = format!(
        "# branch.oid {oid}\0# branch.head task-6485\0\
         1 .M N... 100644 100644 100644 {oid} {oid} raw\0? new\0"
    );
    let system = recording(&[
        ("incus query", Some(0), RUNNING, ""),
        ("-printf %y%Y", Some(0), "dd", ""),
        ("--show-toplevel", Some(0), "/srv/workspace\n", ""),
        ("--absolute-git-dir", Some(0), "/srv/workspace/.git\n", ""),
        ("-name sharedindex.*", Some(0), "", ""),
        (
            "symbolic-ref --quiet --no-recurse HEAD",
            Some(0),
            "refs/heads/task-6485\n",
            "",
        ),
        (
            "symbolic-ref --quiet -- refs/heads/task-6485",
            Some(1),
            "",
            "",
        ),
        (
            "show-ref --verify --hash -- refs/heads/task-6485",
            Some(0),
            &format!("{oid}\n"),
            "",
        ),
        (
            "symbolic-ref --quiet --short HEAD",
            Some(0),
            "heads/task-6485\n",
            "",
        ),
        ("symbolic-ref --quiet -- refs/stash", Some(1), "", ""),
        (
            "show-ref --verify --hash -- refs/stash",
            Some(0),
            &format!("{oid}\n"),
            "",
        ),
        ("--walk-reflogs", Some(0), &format!("{oid}\0{oid}\0"), ""),
        ("status --porcelain=v2", Some(0), status.as_str(), ""),
    ]);
    let input = json!({"worktree": "/srv/workspace", "at": at(), "budget_ms": 2000, "counts_only": true, "renames": true});
    let read = serde_json::to_value(git_fixture!(worktree_read, &system, &input).expect("read"))
        .expect("json");
    assert_eq!(
        read,
        json!({"state": "present", "head": oid, "branch": "heads/task-6485", "branch_exists": true,
            "toplevel": "/srv/workspace", "modified": 1, "untracked": 1, "stashes": 2})
    );
    let calls = calls(&system);
    let gits: Vec<&Vec<String>> = calls
        .iter()
        .filter(|argv| argv.iter().any(|part| part == "/usr/bin/git"))
        .collect();
    assert!(
        gits[0].ends_with(&["--show-scope".to_owned(), "--includes".to_owned()]),
        "the configuration is read first: {gits:?}"
    );
    for argv in &gits {
        assert_eq!(
            argv[..4],
            ["/usr/bin/incus", "--project", "orbit-instances", "exec"]
        );
        assert!(
            !argv.iter().any(|part| part == "for-each-ref"),
            "no branch is listed: {argv:?}"
        );
    }
    let status = gits
        .iter()
        .find(|argv| argv.iter().any(|part| part == "status"))
        .expect("status");
    assert_eq!(settings_of(status), trusted(&[]), "only the fixed settings");
    assert!(
        !status.iter().any(|part| part == "--no-renames"),
        "renames is honoured"
    );
}

#[test]
fn counts_only_counts_a_work_tree_only_rename_and_copy_as_the_renames_option_does_not_as_main_sync()
{
    type Setup = fn(&Path);
    // Each case with `renames` on and off: the count of `counts_only`, which is the full read's, then main's tasks.sync count.
    // Main's counter skips a source only after a leading `R` or `C`, so it counts the source of ` R` and ` C` as an entry: the
    // known difference of #4312 (ORB-6470), which this read does not copy.
    /// `counts_only` with `renames`, without it, and main's count.
    type Counts = (u32, u32, u32);
    let cases: [(&str, Setup, &[u8], Counts); 2] = [
        (
            "a rename only in the work tree",
            |tree| {
                std::fs::rename(tree.join("a.txt"), tree.join("b.txt")).expect("move");
                git(tree, &["add", "-N", "b.txt"]);
            },
            b" R b.txt\0a.txt\0",
            (1, 2, 2),
        ),
        (
            "a copy only in the work tree",
            |tree| {
                git(tree, &["config", "status.renames", "copies"]);
                std::fs::copy(tree.join("a.txt"), tree.join("c.txt")).expect("copy");
                std::fs::write(tree.join("a.txt"), "two\nmore\n").expect("change");
                git(tree, &["add", "-N", "c.txt"]);
            },
            b" M a.txt\0 C c.txt\0a.txt\0",
            (2, 2, 3),
        ),
    ];
    for (case, setup, porcelain, (with, without, main)) in cases {
        let s = scratch();
        let (tree, _, _) = work(&s);
        setup(&tree);
        assert_eq!(
            git_raw(&tree, &["status", "--porcelain=v1", "-z"]),
            porcelain,
            "{case}"
        );
        for (renames, expected) in [(true, with), (false, without)] {
            let read = counted_json(&s, &tree, Some(renames));
            assert_eq!(
                read["modified"],
                json!(expected),
                "{case}, renames {renames}"
            );
            assert_eq!(
                read["modified"],
                read_json(&s, &tree, Some(renames))["modified"]["count"],
                "{case}, renames {renames}: the full read's count"
            );
            assert_eq!(read["untracked"], json!(0), "{case}, renames {renames}");
        }
        assert_eq!(v1_counts(&tree).0, main, "{case}: main's tasks.sync count");
    }
}

#[test]
fn counts_only_gives_the_branch_raw_where_main_trims_unicode_white_space() {
    let s = scratch();
    let (tree, _, second) = work(&s);
    let raw = "\u{2003}task-6485\u{a0}";
    git(&tree, &["checkout", "--quiet", "-b", raw]);
    let read = counted_json(&s, &tree, Some(true));
    // Only Git's line terminator is dropped, and the exact, untrimmed ref is the one that exists.
    assert_eq!(read["branch"], json!(raw));
    assert_eq!(read["branch_exists"], json!(true));
    assert_eq!(read["head"], json!(second));
    assert_eq!(
        git_raw(
            &tree,
            &["show-ref", "--verify", "--hash", "refs/heads/task-6485"]
        ),
        b"",
        "no trimmed branch exists"
    );
    // Main's `Copy::text` trims Unicode white space, so its comparison sees the task branch itself.
    assert_eq!(main_sync(&tree)["branch"], json!("task-6485"));
    assert_eq!(read["branch"].as_str().map(str::trim), Some("task-6485"));
}

/// A name from raw bytes, which need not be UTF-8.
fn os(bytes: &[u8]) -> &std::ffi::OsStr {
    std::ffi::OsStr::from_bytes(bytes)
}

fn raw_git(tree: &Path, args: &[&std::ffi::OsStr]) {
    let out = Command::new(GIT)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .args(["-c", "user.name=T", "-c", "user.email=t@t", "-C"])
        .arg(tree)
        .args(args)
        .output()
        .expect("git");
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
}

fn worktree_json(s: &Scratch, input: &serde_json::Value) -> serde_json::Value {
    serde_json::to_value(git_fixture!(worktree_read, &s.system, input).expect("read"))
        .expect("json")
}

#[test]
fn the_new_options_refuse_counts_only_and_null_and_change_nothing_when_off() {
    let s = scratch();
    let (tree, _, _) = work(&s);
    std::fs::write(tree.join("a.txt"), "three\n").expect("change");
    std::fs::write(tree.join("u.txt"), "x").expect("untracked");
    git(&tree, &["stash", "--quiet", "--include-untracked"]);
    std::fs::write(tree.join("v.txt"), "x").expect("untracked");
    let plain = serde_json::to_string(
        &git_fixture!(worktree_read, &s.system, &json!({"worktree": tree})).expect("read"),
    )
    .expect("json");
    for off in [
        json!({"worktree": tree, "lossy_names": false}),
        json!({"worktree": tree, "untracked_except": []}),
        json!({"worktree": tree, "untracked_except": ["absent.txt"]}),
    ] {
        let read = git_fixture!(worktree_read, &s.system, &off).expect("read");
        assert_eq!(serde_json::to_string(&read).expect("json"), plain, "{off}");
    }
    // The texts come from one struct serialization, whose order `preserve_order` does not change; the shape is a value.
    let value: serde_json::Value = serde_json::from_str(&plain).expect("json");
    assert!(value["heads"]["refs/heads/main"].is_string(), "{plain}");
    assert!(value["stashes"].is_array(), "{plain}");
    for input in [
        json!({"worktree": tree, "counts_only": true, "lossy_names": true}),
        json!({"worktree": tree, "counts_only": true, "untracked_except": []}),
        json!({"worktree": tree, "counts_only": true, "heads_bound": {"first": 1}}),
        json!({"worktree": tree, "lossy_names": null}),
        json!({"worktree": tree, "untracked_except": null}),
        json!({"worktree": tree, "untracked_except": [1]}),
    ] {
        assert_eq!(
            code(git_fixture!(worktree_read, &s.system, &input)),
            "git.input_invalid",
            "{input}"
        );
    }
    assert_eq!(
        code(git_fixture!(
            worktree_read,
            &s.system,
            &json!({"worktree": tree, "untracked_except": {"blob": {"sha256": "a".repeat(64)}}})
        )),
        "git.read_failed",
        "a blob the executor does not hold"
    );
}

#[cfg(target_os = "linux")]
#[test]
fn with_at_the_new_options_read_the_configuration_first_and_take_only_the_fixed_settings() {
    let oid = "1111111111111111111111111111111111111111";
    let other = "2222222222222222222222222222222222222222";
    let status = format!(
        "# branch.oid {oid}\0# branch.head task-1\0\
         1 .M N... 100644 100644 100644 {oid} {oid} kept.txt\0? base.txt\0? new.txt\0"
    );
    let heads = format!("{oid} \0refs/heads/task-1\0\n{other} \0refs/heads/zz\0\n");
    let stashes =
        format!("{oid} stash@{{0}}: On task-1: one\0{other} stash@{{1}}: On task-1: two\0");
    let system = recording(&[
        ("incus query", Some(0), RUNNING, ""),
        ("-printf %y%Y", Some(0), "dd", ""),
        ("--show-toplevel", Some(0), "/srv/workspace\n", ""),
        ("--absolute-git-dir", Some(0), "/srv/workspace/.git\n", ""),
        ("-name sharedindex.*", Some(0), "", ""),
        (
            "symbolic-ref --quiet --no-recurse HEAD",
            Some(0),
            "refs/heads/task-1\n",
            "",
        ),
        ("symbolic-ref --quiet -- refs/heads/task-1", Some(1), "", ""),
        (
            "show-ref --verify --hash -- refs/heads/task-1",
            Some(0),
            &format!("{oid}\n"),
            "",
        ),
        ("status --porcelain=v2", Some(0), status.as_str(), ""),
        ("for-each-ref", Some(0), heads.as_str(), ""),
        ("symbolic-ref --quiet -- refs/stash", Some(1), "", ""),
        (
            "show-ref --verify --hash -- refs/stash",
            Some(0),
            &format!("{oid}\n"),
            "",
        ),
        ("--walk-reflogs", Some(0), stashes.as_str(), ""),
    ]);
    let input = json!({"worktree": "/srv/workspace", "at": at(), "budget_ms": 2000, "lossy_names": true,
        "untracked_except": ["base.txt"], "heads_bound": {"first": 1, "heads": ["refs/heads/task-1"], "stashes": [other]}});
    let read = serde_json::to_value(git_fixture!(worktree_read, &system, &input).expect("read"))
        .expect("json");
    assert_eq!(read["branch"], "task-1");
    assert_eq!(
        read["untracked"],
        json!({"count": 1, "paths": ["new.txt"], "truncated": false})
    );
    assert_eq!(
        read["heads"],
        json!({"count": 2, "first": [{"ref": "refs/heads/task-1", "commit": oid}],
            "named": [{"ref": "refs/heads/task-1", "commit": oid}]})
    );
    assert_eq!(read["stashes"]["count"], 2);
    assert_eq!(read["stashes"]["named"][0]["commit"], other);
    let calls = calls(&system);
    let gits: Vec<&Vec<String>> = calls
        .iter()
        .filter(|argv| argv.iter().any(|part| part == "/usr/bin/git"))
        .collect();
    assert!(
        gits[0].ends_with(&["--show-scope".to_owned(), "--includes".to_owned()]),
        "the configuration is read first: {gits:?}"
    );
    for argv in &gits {
        assert_eq!(
            argv[..4],
            ["/usr/bin/incus", "--project", "orbit-instances", "exec"]
        );
    }
    for call in ["status", "for-each-ref"] {
        let argv = gits
            .iter()
            .find(|argv| argv.iter().any(|part| part == call))
            .expect("the call ran");
        assert_eq!(
            settings_of(argv),
            trusted(&[]),
            "{call}: only the fixed settings"
        );
    }
}

#[test]
#[cfg_attr(
    not(target_os = "linux"),
    ignore = "APFS refuses file and ref names that are not UTF-8"
)]
fn every_branch_the_read_lists_round_trips_through_the_heads_bound_selector() {
    let s = scratch();
    let (tree, first, _) = work(&s);
    let nested = format!("{}/{}", "n".repeat(120), "m".repeat(130));
    assert_eq!(nested.len(), 251);
    for name in [
        b"refs/heads/x-\xff\xfe".to_vec(),
        format!("refs/heads/{nested}").into_bytes(),
        b"refs/heads/project.LOCK".to_vec(),
    ] {
        raw_git(&tree, &[os(b"update-ref"), os(&name), os(first.as_bytes())]);
    }
    let listed =
        worktree_json(&s, &json!({"worktree": tree, "lossy_names": true}))["heads"].clone();
    let refs: Vec<serde_json::Value> = listed
        .as_array()
        .expect("pairs")
        .iter()
        .map(|head| head["ref"].clone())
        .collect();
    assert!(
        refs.contains(&json!("refs/heads/x-\u{fffd}\u{fffd}")),
        "{listed}"
    );
    assert!(
        refs.contains(&json!(format!("refs/heads/{nested}"))),
        "{listed}"
    );
    assert!(refs.contains(&json!("refs/heads/project.LOCK")), "{listed}");
    let read = worktree_json(
        &s,
        &json!({"worktree": tree, "lossy_names": true, "heads_bound": {"first": 0, "heads": refs}}),
    );
    assert_eq!(
        read["heads"]["named"], listed,
        "each listed name selects itself"
    );
    for heads in [
        json!(["refs/heads/"]),
        json!(["refs/tags/v1"]),
        json!(["main"]),
    ] {
        assert_eq!(
            code(git_fixture!(
                worktree_read,
                &s.system,
                &json!({"worktree": tree, "heads_bound": {"first": 0, "heads": heads}})
            )),
            "git.input_invalid"
        );
    }
}

#[test]
#[cfg_attr(
    not(target_os = "linux"),
    ignore = "APFS refuses file and ref names that are not UTF-8"
)]
fn lossy_names_refuses_a_non_utf8_symbolic_head_branch_existing_or_dangling() {
    for target in ["refs/heads/main", "refs/heads/missing"] {
        let s = scratch();
        let (tree, _, _) = work(&s);
        raw_git(
            &tree,
            &[
                os(b"symbolic-ref"),
                os(b"refs/heads/alias-\xff"),
                os(target.as_bytes()),
            ],
        );
        raw_git(
            &tree,
            &[
                os(b"symbolic-ref"),
                os(b"HEAD"),
                os(b"refs/heads/alias-\xff"),
            ],
        );
        assert_eq!(
            code(git_fixture!(
                worktree_read,
                &s.system,
                &json!({"worktree": tree, "lossy_names": true})
            )),
            "git.ref_symbolic",
            "{target}"
        );
    }
    // An unborn branch that is not UTF-8 is no symbolic ref, and reads.
    let s = scratch();
    let (tree, _, _) = work(&s);
    raw_git(
        &tree,
        &[
            os(b"symbolic-ref"),
            os(b"HEAD"),
            os(b"refs/heads/unborn-\xff"),
        ],
    );
    let read = worktree_json(&s, &json!({"worktree": tree, "lossy_names": true}));
    assert_eq!(read["branch"], "unborn-\u{fffd}");
    assert_eq!(read["head"], json!(null));
}

#[test]
#[cfg_attr(
    not(target_os = "linux"),
    ignore = "APFS refuses file and ref names that are not UTF-8"
)]
fn without_the_options_branches_are_read_before_stashes_as_before() {
    let s = scratch();
    let (tree, first, _) = work(&s);
    raw_git(
        &tree,
        &[
            os(b"update-ref"),
            os(b"refs/heads/raw-\xff"),
            os(first.as_bytes()),
        ],
    );
    raw_git(
        &tree,
        &[
            os(b"symbolic-ref"),
            os(b"refs/stash"),
            os(b"refs/heads/raw-\xff"),
        ],
    );
    // The branch name fails first, as the read without options always answered; the symbolic stash is never reached.
    let failure =
        git_fixture!(worktree_read, &s.system, &json!({"worktree": tree})).expect_err("refused");
    assert_eq!(
        (failure.code, failure.detail.as_str()),
        ("git.read_failed", "a branch name is not UTF-8")
    );
    // With `lossy_names` the branch reads, and the symbolic stash refuses.
    assert_eq!(
        code(git_fixture!(
            worktree_read,
            &s.system,
            &json!({"worktree": tree, "lossy_names": true})
        )),
        "git.ref_symbolic"
    );
}

#[test]
fn repositories_whose_configuration_can_redirect_or_run_a_program_refuse() {
    for (key, value) in [
        (
            "url.https://evil.example/.insteadOf",
            "https://example.com/",
        ),
        ("protocol.ext.allow", "always"),
        ("filter.x.smudge", "touch /tmp/pwned"),
        ("core.gitProxy", "touch /tmp/pwned"),
        // Longer names under the four overridden keys stay refused: only the exact keys are let through.
        ("core.fsmonitorHookVersion", "2"),
        ("core.hooksPathBackup", "/tmp/hooks"),
        ("core.sshCommandBackup", "touch /tmp/pwned"),
        ("core.askPassBackup", "touch /tmp/pwned"),
        ("diff.external", "touch /tmp/pwned"),
        ("credential.helper", "!touch /tmp/pwned"),
        ("include.path", "/tmp/other"),
    ] {
        let s = scratch();
        let (tree, _, _) = work(&s);
        git(&tree, &["config", key, value]);
        assert_eq!(
            code(git_fixture!(
                worktree_read,
                &s.system,
                &json!({"worktree": tree})
            )),
            "git.repository_refused",
            "{key}"
        );
        assert_eq!(
            code(git_fixture!(
                checkout,
                &s.system,
                &json!({"worktree": tree, "branch": "main"})
            )),
            "git.repository_refused",
            "{key}"
        );
    }
}

#[cfg(target_os = "linux")]
#[test]
fn every_git_call_of_every_action_on_every_placement_carries_the_four_overriding_settings() {
    let s = scratch();
    let (tree, first, second) = work(&s);
    git(&tree, &["branch", "other", &first]);
    git(&tree, &["update-ref", "refs/remotes/origin/main", &second]);
    // The repository sets all four keys, so a call that lacked an override would run what they name.
    let marker = s.at("marker");
    let program = s.at("program");
    marking(&program, &marker);
    let hooks = tree.join(".vite-hooks/_");
    std::fs::create_dir_all(&hooks).expect("hooks");
    std::fs::write(tree.join(".git/info/exclude"), ".vite-hooks/\n").expect("exclude");
    for hook in [
        "post-checkout",
        "reference-transaction",
        "post-index-change",
        "pre-auto-gc",
    ] {
        marking(&hooks.join(hook), &marker);
    }
    git(&tree, &["config", "core.hooksPath", ".vite-hooks/_"]);
    for key in ["core.fsmonitor", "core.sshCommand", "core.askPass"] {
        git(
            &tree,
            &["config", key, program.to_str().expect("UTF-8 path")],
        );
    }
    let path = tree.to_str().expect("UTF-8 path").to_owned();
    let bundle = s.at("main.bundle");
    git(
        &tree,
        &[
            "bundle",
            "create",
            "--quiet",
            bundle.to_str().expect("path"),
            "main",
        ],
    );
    // The URL's remote names `main` at the commit `refs/remotes/origin/main` already holds, and its fetch succeeds.
    let listed = format!("{second}\trefs/heads/main\n");
    let remote = [
        ("ls-remote", Some(0), listed.as_str(), ""),
        ("fetch --quiet", Some(0), "", ""),
    ];
    let tree_json = |read: read::Worktree| serde_json::to_value(read).expect("json");

    for placement in [Place::Node, Place::Instance] {
        let guest = placement == Place::Instance;
        let place = if guest { "with at" } else { "on the Node" };
        let with_at = |mut input: serde_json::Value| {
            if guest {
                input["at"] = at();
            }
            input
        };
        let system = real_system(placement, &[]);
        let read = git_fixture!(
            worktree_read,
            &system,
            &with_at(json!({"worktree": path, "budget_ms": 5000})),
        )
        .expect("worktree.read");
        assert_eq!(tree_json(read)["state"], "present", "{place}");
        assert_overriding_on_every_call(&format!("worktree.read {place}"), &system, &["status"]);

        let system = real_system(placement, &[]);
        let branch = if guest { "main" } else { "other" };
        let switched = git_fixture!(
            checkout,
            &system,
            &with_at(json!({"worktree": path, "branch": branch})),
        )
        .expect("checkout");
        assert_eq!(
            (switched.branch.as_deref(), switched.changes),
            (Some(branch), 1),
            "{place}"
        );
        assert_overriding_on_every_call(&format!("checkout {place}"), &system, &["switch"]);

        let system = real_system(placement, &[]);
        let into = format!("refs/heads/bundled-{guest}");
        let fetched = git_fixture!(
            fetch,
            &system,
            &with_at(
                json!({"repository": path, "ref": "refs/heads/main", "into": into,
            "source": {"bundle": {"path": bundle}}}),
            ),
        )
        .expect("bundle fetch");
        assert_eq!(
            (fetched.commit.as_deref(), fetched.changes),
            (Some(second.as_str()), 1),
            "{place}"
        );
        assert_overriding_on_every_call(
            &format!("bundle fetch {place}"),
            &system,
            &["fetch", "--quiet"],
        );

        let system = real_system(placement, &remote);
        let fetched = git_fixture!(fetch, &system, &with_at(json!({"repository": path, "ref": "refs/heads/main", "into": "refs/remotes/origin/main",
            "source": {"url": {"url": "https://example.invalid/r.git"}}})))
        .expect("URL fetch");
        assert_eq!(
            (fetched.commit.as_deref(), fetched.changes),
            (Some(second.as_str()), 0),
            "{place}"
        );
        assert_overriding_on_every_call(
            &format!("URL fetch {place}"),
            &system,
            &["fetch", "--quiet"],
        );
        assert_overriding_on_every_call(&format!("URL fetch {place}"), &system, &["ls-remote"]);
    }
    // `git.bundle.ensure` takes no `at`: it writes a bundle on the Node only.
    let system = real_system(Place::Node, &[]);
    let written = s.at("written.bundle");
    git_fixture!(
        bundle_ensure,
        &system,
        &json!({"repository": path, "ref": "refs/heads/main", "path": written, "mode": "0644"}),
    )
    .expect("bundle.ensure");
    assert!(written.is_file());
    assert_overriding_on_every_call("bundle.ensure on the Node", &system, &["bundle", "create"]);

    assert!(!marker.exists(), "nothing the repository names ran");
}

#[cfg(target_os = "linux")]
#[test]
fn at_refuses_bad_names_and_root_before_anything_runs() {
    for bad in [
        json!({"instance": {"project": "-x", "name": "instance-12"}, "user": "agent"}),
        json!({"instance": {"project": "orbit-instances", "name": "123"}, "user": "agent"}),
        json!({"instance": {"project": "orbit-instances", "name": "ab-"}, "user": "agent"}),
        json!({"instance": {"project": "a_b", "name": "instance-12"}, "user": "agent"}),
        json!({"instance": {"project": "ab.", "name": "instance-12"}, "user": "agent"}),
        json!({"instance": {"project": "ab-", "name": "instance-12"}, "user": "agent"}),
        json!({"instance": {"project": "a".repeat(65), "name": "instance-12"}, "user": "agent"}),
        json!({"instance": {"project": "a+b", "name": "instance-12"}, "user": "agent"}),
        json!({"instance": {"project": "a b", "name": "instance-12"}, "user": "agent"}),
        json!({"instance": {"project": "a/b", "name": "instance-12"}, "user": "agent"}),
        // Unicode white space Incus refuses, and NUL, which no argument list carries.
        json!({"instance": {"project": "a\u{a0}b", "name": "instance-12"}, "user": "agent"}),
        json!({"instance": {"project": "a\u{2003}b", "name": "instance-12"}, "user": "agent"}),
        json!({"instance": {"project": "a\u{0}b", "name": "instance-12"}, "user": "agent"}),
        json!(null),
        json!({"instance": {"project": "orbit-instances", "name": "a;b"}, "user": "agent"}),
        json!({"instance": {"project": "orbit-instances", "name": "instance-12"}, "user": "root"}),
        json!({"instance": {"project": "orbit-instances", "name": "instance-12"}, "user": "Agent"}),
        json!({"instance": {"project": "orbit-instances", "name": "instance-12"}, "user": "-u"}),
        json!({"instance": {"project": "orbit-instances", "name": "instance-12"}, "user": "a".repeat(33)}),
        json!({"instance": {"project": "orbit-instances", "name": "instance-12"}, "user": "agent", "uid": 0}),
    ] {
        let system = recording(&[]);
        for input in [
            json!({"worktree": "/srv/workspace", "at": bad}),
            json!({"worktree": "/srv/workspace", "branch": "main", "at": bad}),
            json!({"repository": "/r", "ref": "refs/heads/x", "into": "refs/heads/x", "source": {"bundle": {"path": "/b"}}, "at": bad}),
        ] {
            let failure = if input.get("into").is_some() {
                git_fixture!(fetch, &system, &input).map(|_| ())
            } else if input.get("branch").is_some() {
                git_fixture!(checkout, &system, &input).map(|_| ())
            } else {
                git_fixture!(worktree_read, &system, &input).map(|_| ())
            };
            assert_eq!(code(failure), "git.input_invalid", "{input}");
        }
        assert_eq!(calls(&system).len(), 0, "nothing ran for {bad}");
    }
    let system = recording(&[]);
    for budget in [json!(0), json!(10_001), json!(null)] {
        assert_eq!(
            code(git_fixture!(
                worktree_read,
                &system,
                &json!({"worktree": "/srv/workspace", "budget_ms": budget})
            )),
            "git.input_invalid"
        );
    }
    assert_eq!(
        code(git_fixture!(
            fetch,
            &system,
            &json!({"repository": "/r", "ref": "refs/heads/x", "into": "refs/heads/x", "create": true,
            "source": {"bundle": {"path": "/b"}}, "at": at()})
        )),
        "git.input_invalid"
    );
    assert_eq!(calls(&system).len(), 0);
}

#[cfg(target_os = "linux")]
#[test]
fn a_stopped_instance_is_unavailable_and_an_exec_failure_is_unreachable() {
    let stopped = recording(&[("incus query", Some(0), r#"{"status": "Stopped"}"#, "")]);
    assert_eq!(
        code(git_fixture!(
            worktree_read,
            &stopped,
            &json!({"worktree": "/w", "at": at()})
        )),
        "git.instance_unavailable"
    );
    assert_eq!(
        calls(&stopped).len(),
        1,
        "a stopped instance is never woken"
    );
    let missing = recording(&[("incus query", Some(1), "", "Error: Instance not found")]);
    assert_eq!(
        code(git_fixture!(
            worktree_read,
            &missing,
            &json!({"worktree": "/w", "at": at()})
        )),
        "git.instance_unreachable"
    );
    let refused = recording(&[
        ("incus query", Some(0), RUNNING, ""),
        ("exec", Some(1), "", "runuser: user agent does not exist"),
    ]);
    assert_eq!(
        code(git_fixture!(
            checkout,
            &refused,
            &json!({"worktree": "/w", "branch": "main", "at": at()})
        )),
        "git.instance_unreachable"
    );
}

#[test]
fn host_checkout_pins_the_account_and_refuses_a_held_worktree_lock() {
    use std::os::fd::AsRawFd as _;

    let s = scratch();
    let (tree, first, before) = work(&s);
    // SAFETY: this reads the current effective uid without changing it.
    let uid = unsafe { libc::geteuid() };
    assert_ne!(
        uid, 0,
        "run the checkout identity tests as a non-root account"
    );
    let user = Command::new("/usr/bin/id").arg("-un").output().unwrap();
    assert!(user.status.success());
    let user = String::from_utf8(user.stdout).unwrap();
    let entry = passwd_by_name(user.trim()).expect("the running account has a passwd entry");
    assert_eq!(entry.uid, uid);
    let mut order = json!({
        "worktree": tree, "branch": "deployment", "start": first,
        "account": {"name": entry.name, "uid": uid, "gid": entry.gid, "home": entry.home},
        "lock_worktree": true,
    });
    let hold = std::fs::File::open(&tree).unwrap();
    // SAFETY: the live directory descriptor belongs to this test.
    let locked = unsafe { libc::flock(hold.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
    assert_eq!(locked, 0);
    assert_eq!(
        code(git_fixture!(checkout, &s.system, &order)),
        "git.checkout_busy"
    );
    assert_eq!(git(&tree, &["rev-parse", "HEAD"]), before);
    drop(hold);

    let stored_home = order["account"]["home"].clone();
    order["account"]["home"] = json!("/does-not-match");
    assert_eq!(
        code(git_fixture!(checkout, &s.system, &order)),
        "git.account_changed"
    );
    assert_eq!(git(&tree, &["rev-parse", "HEAD"]), before);

    order["account"]["home"] = stored_home;
    let current_branch = git(&tree, &["branch", "--show-current"]);
    order["recreate"] = json!(true);
    order["from_checkout"] = json!({"branch": current_branch, "head": first});
    assert_eq!(
        code(git_fixture!(checkout, &s.system, &order)),
        "git.checkout_changed"
    );
    order["from_checkout"]["head"] = json!(before);
    std::fs::write(tree.join("a.txt"), "a local change\n").unwrap();
    assert_eq!(
        code(git_fixture!(checkout, &s.system, &order)),
        "git.checkout_changed"
    );
    assert_eq!(git(&tree, &["rev-parse", "HEAD"]), before);
    git(&tree, &["restore", "--", "a.txt"]);

    let done = git_fixture!(checkout, &s.system, &order).unwrap();
    assert_eq!(done.head.as_deref(), Some(first.as_str()));
    assert_eq!(
        git_fixture!(checkout, &s.system, &order).unwrap().changes,
        0
    );
}

#[test]
fn counts_only_reports_hidden_index_flags_when_asked() {
    let s = scratch();
    let (tree, _, _) = work(&s);
    let input = json!({"worktree": tree, "counts_only": true, "index_flags": true});
    let read =
        || serde_json::to_value(git_fixture!(worktree_read, &s.system, &input).unwrap()).unwrap();

    assert_eq!(read()["hidden_index_flags"], false);
    for (set, clear) in [
        ("--skip-worktree", "--no-skip-worktree"),
        ("--assume-unchanged", "--no-assume-unchanged"),
    ] {
        git(&tree, &["update-index", set, "--", "a.txt"]);
        assert_eq!(read()["hidden_index_flags"], true, "{set}");
        git(&tree, &["update-index", clear, "--", "a.txt"]);
    }
    assert_eq!(read()["hidden_index_flags"], false);
    assert!(counted_json(&s, &tree, None)
        .get("hidden_index_flags")
        .is_none());
    assert!(git_fixture!(
        worktree_read,
        &s.system,
        &json!({"worktree": tree, "index_flags": true})
    )
    .is_err());
}

#[test]
fn an_exactly_clean_work_tree_hides_no_change() {
    let s = scratch();
    let (tree, _, _) = work(&s);
    let name = tree.to_str().expect("UTF-8 path");
    let clean = || crate::worktree_exactly_clean(&s.system, name, None).expect("read");
    git(&tree, &["reset", "-q", "--hard"]);
    git(&tree, &["clean", "-qfd"]);
    assert!(clean());

    let held = std::fs::read(tree.join("a.txt")).expect("file");
    let other = vec![b'x'; held.len()];
    for (set, clear) in [
        ("--skip-worktree", "--no-skip-worktree"),
        ("--assume-unchanged", "--no-assume-unchanged"),
    ] {
        git(&tree, &["update-index", set, "--", "a.txt"]);
        std::fs::write(tree.join("a.txt"), &other).expect("write");
        assert_eq!(git(&tree, &["status", "--porcelain"]), "", "{set}");
        assert!(!clean(), "{set}");
        std::fs::write(tree.join("a.txt"), &held).expect("write");
        git(&tree, &["update-index", clear, "--", "a.txt"]);
        assert!(clean(), "{clear}");
    }

    // The repository asks Git to trust size and time alone, and the change keeps both.
    git(&tree, &["config", "core.checkStat", "minimal"]);
    git(&tree, &["config", "core.trustctime", "false"]);
    let old = std::time::SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(1_000_000_000);
    let write = |bytes: &[u8]| {
        std::fs::write(tree.join("a.txt"), bytes).expect("write");
        std::fs::File::options()
            .write(true)
            .open(tree.join("a.txt"))
            .and_then(|file| file.set_modified(old))
            .expect("time");
    };
    write(&held);
    git(&tree, &["update-index", "--refresh"]);
    // Git compares the change time, which nothing can set back, in whole seconds.
    std::thread::sleep(std::time::Duration::from_millis(1100));
    write(&other);
    assert_eq!(git(&tree, &["status", "--porcelain"]), "");
    assert!(!clean());
}

#[test]
fn worktree_read_tracked_answers_only_whether_the_index_holds_each_path() {
    let s = scratch();
    let (tree, _, _) = work(&s);
    std::fs::create_dir(tree.join("app")).expect("app");
    std::fs::write(tree.join("app/.env.testing"), "APP_ENV=testing\n").expect("file");
    git(&tree, &["add", "app/.env.testing"]);
    git(&tree, &["commit", "--quiet", "-m", "testing env"]);
    std::fs::write(tree.join(".env.testing"), "UNTRACKED=1\n").expect("file");
    let read = git_fixture!(
        worktree_read,
        &s.system,
        &json!({"worktree": tree, "tracked": [".env.testing", "app/.env.testing", "a*"]}),
    )
    .expect("read");
    assert_eq!(
        serde_json::to_value(read).expect("json"),
        json!({"state": "present", "tracked": {".env.testing": false, "a*": false, "app/.env.testing": true}}),
        "a name is a literal path, never a pattern"
    );
    for bad in [
        json!([]),
        json!(["/abs"]),
        json!(["../up"]),
        json!(["a/./b"]),
    ] {
        assert_eq!(
            code(git_fixture!(
                worktree_read,
                &s.system,
                &json!({"worktree": tree, "tracked": bad})
            )),
            "git.input_invalid"
        );
    }
    assert_eq!(
        code(git_fixture!(
            worktree_read,
            &s.system,
            &json!({"worktree": tree, "tracked": ["a.txt"], "counts_only": true})
        )),
        "git.input_invalid"
    );
    assert_eq!(
        git_fixture!(
            worktree_read,
            &s.system,
            &json!({"worktree": s.at("none"), "tracked": ["a.txt"]})
        )
        .expect("absent"),
        read::Worktree::Absent
    );
}

#[test]
fn a_full_ref_bounds_a_branch_below_its_namespace_and_every_component() {
    let b = |n: usize| "b".repeat(n);
    let two = |left: usize, right: usize| format!("{}/{}", "a".repeat(left), "c".repeat(right));
    for ok in [
        "refs/heads/main".to_owned(),
        format!("refs/remotes/origin/{}", b(241)),
        format!("refs/remotes/origin/{}", two(120, 120)),
        format!("refs/heads/{}", b(250)),
        format!("refs/heads/{}", b(255)),
        format!("refs/heads/{}", two(127, 127)),
        format!("refs/remotes/origin/{}", b(255)),
        format!("refs/tags/{}", b(255)),
        // Any other ref is bounded as a whole below `refs/`.
        format!("refs/notes/{}", b(249)),
    ] {
        assert!(full_ref(&ok).is_ok(), "{} bytes refused", ok.len());
    }
    for bad in [
        format!("refs/heads/{}", b(256)),
        format!("refs/heads/{}", two(128, 127)),
        format!("refs/remotes/origin/{}", b(256)),
        format!("refs/tags/{}", b(256)),
        format!("refs/notes/{}", b(250)),
        format!("refs/remotes/{}/main", b(256)),
        "refs/heads/".to_owned(),
        "refs/heads/a..b".to_owned(),
        "refs/heads/.x".to_owned(),
        "refs/heads/x.lock".to_owned(),
        "refs/heads/x y".to_owned(),
        "refs/heads/x@{1}".to_owned(),
        "refs/remotes/origin/a:b".to_owned(),
        "heads/main".to_owned(),
        "refs/-x".to_owned(),
    ] {
        assert!(full_ref(&bad).is_err(), "{bad} accepted");
    }
    // Branch names keep their own bound.
    assert!(branch_name(&b(255)) && !branch_name(&b(256)));
    // Real Git holds long names as loose refs; its lock file, `<component>.lock`, keeps a written component to 250 bytes.
    let s = scratch();
    let (tree, _, _) = work(&s);
    for name in [
        format!("refs/remotes/origin/{}", b(250)),
        format!("refs/heads/{}", two(127, 127)),
    ] {
        git(&tree, &["update-ref", &name, "HEAD"]);
        assert_eq!(
            git(&tree, &["for-each-ref", "--format=%(refname)", &name]),
            name
        );
    }
}
