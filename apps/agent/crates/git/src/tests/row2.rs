//! ADR 0271 row 2's options of `git.checkout` and `git.worktree.read`, and `git.config.ensure`, on real Git.

use super::*;

fn head_of(tree: &Path) -> String {
    git(tree, &["rev-parse", "HEAD"])
}

/// A work tree on `main` (two commits) with a branch `other` at the first commit.
fn with_other(s: &Scratch) -> (PathBuf, String, String) {
    let (tree, first, second) = work(s);
    git(&tree, &["branch", "other", &first]);
    (tree, first, second)
}

/// The Git operands of every call a recorded system made, after `-C <path>`.
fn operands(system: &NodeSystem) -> Vec<String> {
    calls(system)
        .into_iter()
        .filter_map(|argv| {
            let tail = argv.iter().position(|part| part == "-C")?;
            Some(argv[tail + 2..].join(" "))
        })
        .collect()
}

fn real_node() -> NodeSystem {
    let mut node = NodeSystem::new("/nonexistent");
    node.script = Some(Script {
        real: Some(Vec::new()),
        ..Script::default()
    });
    node
}

// B16: recreate.

#[test]
fn recreate_makes_an_existing_branch_again_at_start_carrying_local_changes_and_repeats_with_no_change(
) {
    let s = scratch();
    let (tree, first, second) = with_other(&s);
    // `other` exists at the first commit; recreate it at the second, carrying an untracked file and a staged new file.
    std::fs::write(tree.join("note.txt"), "mine\n").expect("untracked");
    std::fs::write(tree.join("staged.txt"), "staged\n").expect("staged");
    git(&tree, &["add", "staged.txt"]);
    let order = json!({"worktree": tree, "branch": "other", "start": second, "recreate": true});
    let done = checkout(&s.system, &order).expect("recreated");
    assert_eq!(
        (done.branch.as_str(), done.head.as_str(), done.changes),
        ("other", second.as_str(), 1)
    );
    assert_eq!(git(&tree, &["rev-parse", "refs/heads/other"]), second);
    assert_eq!(
        std::fs::read_to_string(tree.join("note.txt")).expect("kept"),
        "mine\n"
    );
    assert!(
        git(&tree, &["diff", "--cached", "--name-only"]).contains("staged.txt"),
        "the staged file carries over"
    );
    // A repeat at `start` answers 0, and a full ref as start resolves to the same commit.
    assert_eq!(checkout(&s.system, &order).expect("repeat").changes, 0);
    let by_ref =
        json!({"worktree": tree, "branch": "other", "start": "refs/heads/main", "recreate": true});
    assert_eq!(
        checkout(&s.system, &by_ref).expect("repeat by ref").changes,
        0
    );
    // On the branch already, recreate at another commit moves it, as `checkout -B` does.
    git(&tree, &["reset", "--quiet"]);
    std::fs::remove_file(tree.join("staged.txt")).expect("gone");
    let back = json!({"worktree": tree, "branch": "other", "start": first, "recreate": true});
    assert_eq!(checkout(&s.system, &back).expect("moved").changes, 1);
    assert_eq!(head_of(&tree), first);
    // A missing branch is made at start.
    let fresh = json!({"worktree": tree, "branch": "fresh", "start": second, "recreate": true});
    assert_eq!(checkout(&s.system, &fresh).expect("made").head, second);
}

#[test]
fn recreate_never_discards_a_local_change_git_cannot_carry() {
    let s = scratch();
    let (tree, first, second) = with_other(&s);
    git(&tree, &["switch", "--quiet", "other"]);
    // `a.txt` differs between the commits, so a local edit of it cannot carry to the second.
    std::fs::write(tree.join("a.txt"), "local\n").expect("edit");
    assert_eq!(
        code(checkout(
            &s.system,
            &json!({"worktree": tree, "branch": "other", "start": second, "recreate": true})
        )),
        "git.checkout_failed"
    );
    assert_eq!(
        std::fs::read_to_string(tree.join("a.txt")).expect("kept"),
        "local\n"
    );
    assert_eq!(
        git(&tree, &["rev-parse", "refs/heads/other"]),
        first,
        "the branch did not move"
    );
}

#[test]
fn recreate_needs_start_and_takes_no_rename_from() {
    let s = scratch();
    let (tree, first, _) = with_other(&s);
    for order in [
        json!({"worktree": tree, "branch": "other", "recreate": true}),
        json!({"worktree": tree, "branch": "other", "recreate": true, "start": first, "rename_from": "main"}),
        json!({"worktree": tree, "branch": "other", "recreate": "yes", "start": first}),
    ] {
        assert_eq!(
            code(checkout(&s.system, &order)),
            "git.input_invalid",
            "{order}"
        );
    }
}

// B17: clear_index_flags.

#[test]
fn clear_index_flags_clears_skip_worktree_and_assume_unchanged_before_a_reset_or_clean() {
    let s = scratch();
    let (tree, first, second) = work(&s);
    git(&tree, &["update-index", "--skip-worktree", "a.txt"]);
    let reset = json!({"worktree": tree, "branch": "main", "reset": first, "destructive": true});
    assert_eq!(
        code(checkout(&s.system, &reset)),
        "git.checkout_refused",
        "without the option: refused as today"
    );
    let mut cleared = reset;
    cleared["clear_index_flags"] = json!(true);
    let done = checkout(&s.system, &cleared).expect("cleared and reset");
    assert_eq!((done.head.as_str(), done.changes), (first.as_str(), 2));
    assert_eq!(git(&tree, &["ls-files", "-v"]), "H a.txt");
    assert_eq!(head_of(&tree), first);
    // assume-unchanged before a clean.
    git(&tree, &["reset", "--quiet", "--hard", &second]);
    git(&tree, &["update-index", "--assume-unchanged", "a.txt"]);
    std::fs::write(tree.join("junk"), "x").expect("junk");
    let clean = json!({"worktree": tree, "branch": "main", "clean": true, "destructive": true});
    assert_eq!(code(checkout(&s.system, &clean)), "git.checkout_refused");
    let mut cleared = clean;
    cleared["clear_index_flags"] = json!(true);
    assert_eq!(checkout(&s.system, &cleared).expect("cleaned").changes, 2);
    assert!(!tree.join("junk").exists());
    assert_eq!(git(&tree, &["ls-files", "-v"]), "H a.txt");
    // A repeat answers 0.
    assert_eq!(checkout(&s.system, &cleared).expect("repeat").changes, 0);
    // Without a reset or clean it is invalid.
    assert_eq!(
        code(checkout(
            &s.system,
            &json!({"worktree": tree, "branch": "main", "clear_index_flags": true})
        )),
        "git.input_invalid"
    );
}

// B18 and B19: excludes_file.

#[test]
fn a_clean_with_excludes_file_keeps_what_that_file_hides() {
    let s = scratch();
    let (tree, _, _) = work(&s);
    let ignore = s.at("ignore");
    std::fs::write(&ignore, "*.local\n").expect("ignore file");
    std::fs::write(tree.join("keep.local"), "mine\n").expect("hidden");
    std::fs::write(tree.join("junk"), "x").expect("junk");
    let order = json!({"worktree": tree, "branch": "main", "clean": true, "destructive": true, "excludes_file": ignore});
    assert_eq!(checkout(&s.system, &order).expect("cleaned").changes, 1);
    assert!(
        tree.join("keep.local").exists(),
        "the excludes file hides it"
    );
    assert!(!tree.join("junk").exists());
    assert_eq!(checkout(&s.system, &order).expect("repeat").changes, 0);
    // Without the option the same clean removes it.
    let plain = json!({"worktree": tree, "branch": "main", "clean": true, "destructive": true});
    assert_eq!(checkout(&s.system, &plain).expect("cleaned").changes, 1);
    assert!(!tree.join("keep.local").exists());
    for bad in [
        json!({"worktree": tree, "branch": "main", "excludes_file": ignore}),
        json!({"worktree": tree, "branch": "main", "clean": true, "destructive": true, "excludes_file": "relative"}),
        json!({"worktree": tree, "branch": "main", "clean": true, "destructive": true, "excludes_file": null}),
    ] {
        assert_eq!(
            code(checkout(&s.system, &bad)),
            "git.input_invalid",
            "{bad}"
        );
    }
}

#[test]
fn a_read_with_excludes_file_leaves_out_what_that_file_hides() {
    let s = scratch();
    let (tree, _, _) = work(&s);
    let ignore = s.at("ignore");
    std::fs::write(&ignore, "*.local\n").expect("ignore file");
    std::fs::write(tree.join("keep.local"), "mine\n").expect("hidden");
    std::fs::write(tree.join("seen"), "x").expect("seen");
    let untracked = |input: serde_json::Value| {
        let read =
            serde_json::to_value(worktree_read(&s.system, &input).expect("read")).expect("json");
        read["untracked"]["paths"].clone()
    };
    assert_eq!(
        untracked(json!({"worktree": tree, "excludes_file": ignore})),
        json!(["seen"])
    );
    assert_eq!(
        untracked(json!({"worktree": tree})),
        json!(["keep.local", "seen"])
    );
    for bad in [
        json!({"worktree": tree, "excludes_file": "x"}),
        json!({"worktree": tree, "excludes_file": null}),
    ] {
        assert_eq!(code(worktree_read(&s.system, &bad)), "git.input_invalid");
    }
    // Each call of the read carries exactly the one setting after the fixed ones.
    let node = real_node();
    worktree_read(&node, &json!({"worktree": tree, "excludes_file": ignore})).expect("read");
    let setting = format!("core.excludesFile={}", ignore.display());
    for argv in calls(&node)
        .iter()
        .filter(|argv| argv.iter().any(|part| part == "/usr/bin/git"))
    {
        let at = argv.iter().position(|part| part == "-C").expect("-C");
        assert_eq!(
            argv[at - 2..at],
            ["-c".to_owned(), setting.clone()],
            "{argv:?}"
        );
    }
}

// Without any new option every call is main's.

#[test]
fn without_the_options_a_checkout_runs_mains_calls_byte_for_byte() {
    let s = scratch();
    let (tree, first, second) = with_other(&s);
    std::fs::write(tree.join("junk"), "x").expect("junk");
    let path = tree.to_str().expect("UTF-8").to_owned();
    let node = real_node();
    for order in [
        json!({"worktree": path, "branch": "fresh", "start": first}),
        json!({"worktree": path, "branch": "main"}),
        json!({"worktree": path, "branch": "main", "reset": second, "destructive": true}),
        json!({"worktree": path, "branch": "main", "clean": true, "destructive": true}),
    ] {
        checkout(&node, &order).expect("ran");
    }
    // Main's argv: `timeout 60 git --no-optional-locks`, then exactly the fixed settings, then `-C <path>`.
    let mut head: Vec<String> = [
        "/usr/bin/timeout",
        "60",
        "/usr/bin/git",
        "--no-optional-locks",
    ]
    .map(str::to_owned)
    .to_vec();
    for setting in FIXED {
        head.extend(["-c".to_owned(), setting.to_owned()]);
    }
    head.extend(["-C".to_owned(), path.clone()]);
    for argv in calls(&node) {
        assert_eq!(argv[..head.len()], head[..], "{argv:?}");
    }
    if std::env::var_os("ROW2_PRINT").is_some() {
        println!(
            "{}",
            operands(&node)
                .join("\n")
                .replace(&first, "{first}")
                .replace(&second, "{second}")
                .replace(&path, "{path}")
        );
    }
    let ran = operands(&node).join("\n");
    for new in [
        "--force-create",
        "update-index",
        "core.excludesFile",
        "-ff",
        "--ignored",
    ] {
        assert!(!ran.contains(new), "{new} in\n{ran}");
    }
    let expected = include_str!("row2-mains-checkout-calls.txt")
        .replace("{first}", &first)
        .replace("{second}", &second)
        .replace("{path}", &path);
    assert_eq!(ran, expected.trim_end());
}

// B23: nested.

/// A work tree whose `.gitignore` ignores `ignored/`, with another repository at `at` below it.
fn nested_at(s: &Scratch, at: &str) -> (PathBuf, String, String) {
    let (tree, first, second) = with_other(s);
    std::fs::write(tree.join(".git/info/exclude"), "ignored/\n").expect("exclude");
    let inner = tree.join(at);
    std::fs::create_dir_all(&inner).expect("folder");
    git(&inner, &["init", "--quiet"]);
    std::fs::write(inner.join("keep"), "x").expect("inner file");
    (tree, first, second)
}

const SWITCH: &str = r#"{"switch": "ignored"}"#;
const REMOVE: &str = r#"{"clean": "remove"}"#;

fn nested(value: &str) -> serde_json::Value {
    serde_json::from_str(value).expect("nested")
}

#[test]
fn a_switch_with_nested_ignored_passes_a_repository_under_an_ignored_folder() {
    let s = scratch();
    let (tree, first, _) = nested_at(&s, "ignored/inner");
    let order = json!({"worktree": tree, "branch": "other", "nested": nested(SWITCH)});
    assert_eq!(checkout(&s.system, &order).expect("switched").head, first);
    assert!(tree.join("ignored/inner/keep").exists());
    // `nested` also goes with recreate: finalize's names switch.
    let again = json!({"worktree": tree, "branch": "main", "start": first, "recreate": true, "nested": nested(SWITCH)});
    assert_eq!(checkout(&s.system, &again).expect("recreated").head, first);
}

#[test]
fn a_switch_with_nested_ignored_refuses_a_repository_in_a_tracked_or_an_unignored_untracked_folder()
{
    // In a tracked folder: `lib` holds a tracked file and another repository below it.
    let s = scratch();
    let (tree, _, _) = with_other(&s);
    std::fs::create_dir(tree.join("lib")).expect("lib");
    std::fs::write(tree.join("lib/t.txt"), "t\n").expect("tracked");
    git(&tree, &["add", "lib/t.txt"]);
    git(&tree, &["commit", "--quiet", "-m", "lib"]);
    git(&tree.join("lib"), &["init", "--quiet"]);
    let order = json!({"worktree": tree, "branch": "other", "nested": nested(SWITCH)});
    assert_eq!(
        code(checkout(&s.system, &order)),
        "git.nested_repository",
        "a tracked folder"
    );
    // In an untracked folder that is not ignored.
    let s = scratch();
    let (tree, _, second) = nested_at(&s, "plain/inner");
    let order = json!({"worktree": tree, "branch": "other", "nested": nested(SWITCH)});
    assert_eq!(
        code(checkout(&s.system, &order)),
        "git.nested_repository",
        "an untracked folder"
    );
    assert_eq!(head_of(&tree), second, "nothing moved");
}

#[test]
fn without_nested_every_repository_below_refuses_as_today() {
    for at in ["ignored/inner", "plain/inner"] {
        let s = scratch();
        let (tree, first, second) = nested_at(&s, at);
        for order in [
            json!({"worktree": tree, "branch": "other"}),
            json!({"worktree": tree, "branch": "main", "reset": first, "destructive": true}),
            json!({"worktree": tree, "branch": "main", "clean": true, "destructive": true}),
            json!({"worktree": tree, "branch": "other", "start": first, "recreate": true}),
        ] {
            assert_eq!(
                code(checkout(&s.system, &order)),
                "git.nested_repository",
                "{at}: {order}"
            );
        }
        assert_eq!(head_of(&tree), second);
    }
}

#[test]
fn a_clean_with_nested_remove_removes_an_untracked_repository_and_keeps_ignored_files() {
    let s = scratch();
    let (tree, _, _) = nested_at(&s, "plain/inner");
    std::fs::create_dir(tree.join("ignored")).expect("ignored");
    std::fs::write(tree.join("ignored/cache"), "c").expect("ignored file");
    let order = json!({"worktree": tree, "branch": "main", "clean": true, "destructive": true, "nested": nested(REMOVE)});
    let without = json!({"worktree": tree, "branch": "main", "clean": true, "destructive": true});
    assert_eq!(
        code(checkout(&s.system, &without)),
        "git.nested_repository",
        "without it: refused as today"
    );
    assert_eq!(checkout(&s.system, &order).expect("cleaned").changes, 1);
    assert!(
        !tree.join("plain").exists(),
        "the untracked repository is gone"
    );
    assert!(tree.join("ignored/cache").exists(), "ignored files stay");
    assert_eq!(checkout(&s.system, &order).expect("repeat").changes, 0);
    // With both, an ignored repository stays and an untracked one goes.
    let s = scratch();
    let (tree, _, _) = nested_at(&s, "ignored/inner");
    git(&tree.join("ignored"), &["init", "--quiet", "../plain"]);
    let both = json!({"worktree": tree, "branch": "main", "clean": true, "destructive": true,
        "nested": {"switch": "ignored", "clean": "remove"}});
    assert_eq!(checkout(&s.system, &both).expect("cleaned").changes, 1);
    assert!(tree.join("ignored/inner/keep").exists());
    assert!(!tree.join("plain").exists());
}

#[test]
fn nested_remove_needs_clean_and_destructive_and_nested_takes_only_its_values() {
    let s = scratch();
    let (tree, first, _) = with_other(&s);
    for order in [
        json!({"worktree": tree, "branch": "main", "clean": true, "nested": nested(REMOVE)}),
        json!({"worktree": tree, "branch": "main", "nested": nested(REMOVE)}),
        json!({"worktree": tree, "branch": "main", "reset": first, "destructive": true, "nested": nested(REMOVE)}),
        json!({"worktree": tree, "branch": "main", "nested": {"switch": "all"}}),
        json!({"worktree": tree, "branch": "main", "nested": {"clean": "ignored"}}),
        json!({"worktree": tree, "branch": "main", "nested": {"other": 1}}),
        json!({"worktree": tree, "branch": "main", "nested": null}),
    ] {
        assert_eq!(
            code(checkout(&s.system, &order)),
            "git.input_invalid",
            "{order}"
        );
    }
}

#[test]
fn with_nested_a_collision_and_a_submodule_still_refuse() {
    // Collision: `other` tracks `ignored/inner/keep`, where the ignored repository's file sits.
    let s = scratch();
    let (tree, first, _) = nested_at(&s, "ignored/inner");
    let side = s.at("side");
    git(
        &tree,
        &[
            "worktree",
            "add",
            "--quiet",
            side.to_str().expect("path"),
            "other",
        ],
    );
    std::fs::create_dir_all(side.join("ignored/inner")).expect("folder");
    std::fs::write(side.join("ignored/inner/keep"), "tracked\n").expect("file");
    git(&side, &["add", "--force", "ignored/inner/keep"]);
    git(&side, &["commit", "--quiet", "-m", "collide"]);
    git(
        &tree,
        &[
            "worktree",
            "remove",
            "--force",
            side.to_str().expect("path"),
        ],
    );
    let order = json!({"worktree": tree, "branch": "other", "nested": nested(SWITCH)});
    assert_eq!(
        code(checkout(&s.system, &order)),
        "git.checkout_refused",
        "a collision"
    );
    assert_eq!(
        std::fs::read_to_string(tree.join("ignored/inner/keep")).expect("kept"),
        "x"
    );
    // A submodule in the target.
    let s = scratch();
    let (tree, _, second) = nested_at(&s, "ignored/inner");
    git(
        &tree,
        &[
            "update-index",
            "--add",
            "--cacheinfo",
            &format!("160000,{second},sub"),
        ],
    );
    git(&tree, &["commit", "--quiet", "-m", "submodule"]);
    let with_sub = head_of(&tree);
    git(&tree, &["switch", "--quiet", "other"]);
    let order = json!({"worktree": tree, "branch": "main", "nested": nested(SWITCH)});
    assert_eq!(
        code(checkout(&s.system, &order)),
        "git.checkout_refused",
        "a submodule in the target"
    );
    let clean = json!({"worktree": tree, "branch": "other", "start": with_sub, "recreate": true, "nested": nested(SWITCH)});
    assert_eq!(
        code(checkout(&s.system, &clean)),
        "git.checkout_refused",
        "a submodule with recreate"
    );
    assert_eq!(first.len(), 40);
}

#[test]
fn with_nested_a_tree_over_the_walk_bound_still_refuses() {
    let s = scratch();
    let (tree, _, _) = with_other(&s);
    let path = tree.to_str().expect("UTF-8").to_owned();
    // Inside an instance the listing names one entry more than the bound.
    let listing = (0..=1_000_000).fold(String::new(), |mut out, n| {
        let _ = std::fmt::Write::write_fmt(&mut out, format_args!("f f{n}\0"));
        out
    });
    let mut guest = foreign_guest();
    let script = guest.script.as_mut().expect("script");
    script.rules.insert(
        0,
        (
            "-mindepth 1 -path".to_owned(),
            Some(0),
            listing,
            String::new(),
        ),
    );
    for value in [
        SWITCH,
        REMOVE,
        r#"{"switch": "ignored", "clean": "remove"}"#,
    ] {
        let clean = value != SWITCH;
        let order = json!({"worktree": path, "branch": "main", "clean": clean, "destructive": clean, "nested": nested(value), "at": at()});
        let failure = checkout(&guest, &order).expect_err("refused");
        assert_eq!(
            (failure.code, failure.detail.as_str()),
            (
                "git.nested_repository",
                "the work tree is too large to prove it holds no other repository"
            ),
            "{value}"
        );
    }
}

// B20: git.config.ensure.

#[test]
fn config_ensure_writes_one_key_reads_it_back_and_repeats_with_no_change() {
    let s = scratch();
    let file = s.at("gitconfig");
    let ensure = |input: serde_json::Value| config_ensure(&s.system, &input);
    let safe = json!({"file": file, "key": "safe.directory", "values": ["/srv/workspace"], "state": "present"});
    let done = ensure(safe.clone()).expect("written");
    assert_eq!(
        (done.values, done.changes),
        (vec!["/srv/workspace".to_owned()], 1)
    );
    assert_eq!(ensure(safe).expect("repeat").changes, 0);
    assert_eq!(
        std::fs::read_to_string(&file).expect("file"),
        "[safe]\n\tdirectory = /srv/workspace\n"
    );
    // Exactly the values, in order.
    let two =
        json!({"file": file, "key": "safe.directory", "values": ["/a", "/b"], "state": "present"});
    assert_eq!(ensure(two.clone()).expect("two").values, ["/a", "/b"]);
    assert_eq!(ensure(two).expect("repeat").changes, 0);
    // keep_existing: a key that holds a value keeps it; a missing one is written.
    std::fs::write(&file, "[user]\n\tname = Someone\n").expect("file");
    let name = json!({"file": file, "key": "user.name", "values": ["Agent"], "state": "present", "keep_existing": true});
    let kept = ensure(name).expect("kept");
    assert_eq!((kept.values, kept.changes), (vec!["Someone".to_owned()], 0));
    let email = json!({"file": file, "key": "user.email", "values": ["a@b"], "state": "present", "keep_existing": true});
    assert_eq!(ensure(email.clone()).expect("written").changes, 1);
    assert_eq!(ensure(email).expect("repeat").changes, 0);
    assert_eq!(
        git(
            s.dir.path(),
            &[
                "config",
                "--file",
                file.to_str().expect("path"),
                "user.name"
            ]
        ),
        "Someone"
    );
    // absent removes every value, then repeats with no change, on a missing file too.
    let absent = json!({"file": file, "key": "user.name", "state": "absent"});
    assert_eq!(ensure(absent.clone()).expect("removed").changes, 1);
    assert_eq!(ensure(absent).expect("repeat").changes, 0);
    let missing = json!({"file": s.at("none"), "key": "user.name", "state": "absent"});
    assert_eq!(ensure(missing).expect("nothing").changes, 0);
    assert!(!s.at("none").exists());
}

#[test]
fn config_ensure_refuses_bad_input_before_anything_runs() {
    let s = scratch();
    let file = s.at("gitconfig");
    let base = json!({"file": file, "key": "user.name", "values": ["A"], "state": "present"});
    let with = |key: &str, value: serde_json::Value| {
        let mut input = base.clone();
        input[key] = value;
        input
    };
    for bad in [
        with("file", json!("relative")),
        with("file", json!("/a/../b")),
        with("key", json!("core.hooksPath")),
        with("key", json!("core.fsmonitor")),
        with("key", json!("include.path")),
        with("key", json!("url.x.insteadOf")),
        with("key", json!("nodot")),
        with("key", json!("a.b.c")),
        with("key", json!("-a.b")),
        with("values", json!([])),
        with("values", json!(["line\nbreak"])),
        with("values", json!(["--option"])),
        with("state", json!("other")),
        with("unknown", json!(1)),
        with("at", json!(null)),
        json!({"file": file, "key": "user.name", "values": ["A"], "state": "absent"}),
        json!({"file": file, "key": "user.name", "state": "absent", "keep_existing": true}),
    ] {
        assert_eq!(
            code(config_ensure(&s.system, &bad)),
            "git.input_invalid",
            "{bad}"
        );
    }
    assert!(!file.exists());
}

#[test]
fn config_ensure_runs_its_fixed_git_config_calls_inside_an_instance_as_the_user() {
    let s = scratch();
    let file = s.at("home/gitconfig");
    std::fs::create_dir(s.at("home")).expect("home");
    let path = file.to_str().expect("UTF-8").to_owned();
    let guest = foreign_guest();
    let input = json!({"file": path, "key": "safe.directory", "values": ["/srv/workspace"], "state": "present", "at": at()});
    assert_eq!(config_ensure(&guest, &input).expect("written").changes, 1);
    let git_calls: Vec<String> = operands(&guest);
    assert_eq!(
        git_calls,
        [
            format!("config --file {path} --add -- safe.directory /srv/workspace"),
            format!("config --file {path} --no-includes --null --get-all -- safe.directory"),
        ]
    );
    for argv in calls(&guest)
        .iter()
        .filter(|argv| argv.iter().any(|part| part == "/usr/bin/git"))
    {
        assert_eq!(
            argv[..13],
            [
                "/usr/bin/incus",
                "--project",
                "orbit-instances",
                "exec",
                "--disable-stdin",
                "--cwd",
                s.at("home").to_str().expect("path"),
                "instance-12",
                "--",
                "/usr/sbin/runuser",
                "-u",
                "agent",
                "--"
            ]
        );
    }
    assert_eq!(
        std::fs::read_to_string(&file).expect("file"),
        "[safe]\n\tdirectory = /srv/workspace\n"
    );
}
