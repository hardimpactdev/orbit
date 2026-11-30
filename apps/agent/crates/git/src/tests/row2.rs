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

// B16: the destination, the peeled start, the upstream and a reset.

#[test]
fn recreate_refuses_a_symbolic_or_dangling_destination_before_anything_moves() {
    let s = scratch();
    let (tree, first, second) = with_other(&s);
    git(
        &tree,
        &["symbolic-ref", "refs/heads/alias", "refs/heads/other"],
    );
    git(
        &tree,
        &["symbolic-ref", "refs/heads/dangling", "refs/heads/nothing"],
    );
    for branch in ["alias", "dangling"] {
        // HEAD is on main, so the destination is not the current branch.
        let order = json!({"worktree": tree, "branch": branch, "start": second, "recreate": true});
        assert_eq!(
            code(checkout(&s.system, &order)),
            "git.ref_symbolic",
            "{branch}"
        );
        assert_eq!(
            git(&tree, &["rev-parse", "refs/heads/other"]),
            first,
            "{branch}: the referent stayed"
        );
        assert_eq!(git(&tree, &["symbolic-ref", "HEAD"]), "refs/heads/main");
        assert_eq!(head_of(&tree), second);
    }
    assert_eq!(
        git(&tree, &["symbolic-ref", "refs/heads/dangling"]),
        "refs/heads/nothing"
    );
}

#[test]
fn recreate_compares_with_the_peeled_commit_so_an_annotated_tag_repeats_with_no_change() {
    let s = scratch();
    let (tree, first, second) = with_other(&s);
    git(&tree, &["tag", "-a", "v1", "-m", "v1", &first]);
    let order =
        json!({"worktree": tree, "branch": "main", "start": "refs/tags/v1", "recreate": true});
    let done = checkout(&s.system, &order).expect("recreated");
    assert_eq!((done.head.as_str(), done.changes), (first.as_str(), 1));
    assert_eq!(checkout(&s.system, &order).expect("repeat").changes, 0);
    // A start that names no ref, or no commit, refuses before anything moves.
    for start in [
        json!("refs/tags/none"),
        json!(second.replace(&second[..4], "0000")),
    ] {
        let order = json!({"worktree": tree, "branch": "main", "start": start, "recreate": true});
        assert_eq!(
            code(checkout(&s.system, &order)),
            "git.checkout_failed",
            "{start}"
        );
        assert_eq!(head_of(&tree), first);
    }
}

#[test]
fn recreate_at_a_remote_tracking_start_sets_its_upstream_as_git_does() {
    let s = scratch();
    let (tree, _, second) = with_other(&s);
    git(&tree, &["remote", "add", "origin", "/nonexistent"]);
    git(
        &tree,
        &["update-ref", "refs/remotes/origin/feature", &second],
    );
    let order = json!({"worktree": tree, "branch": "feature", "start": "refs/remotes/origin/feature", "recreate": true});
    assert_eq!(checkout(&s.system, &order).expect("made").head, second);
    assert_eq!(
        git(&tree, &["config", "branch.feature.merge"]),
        "refs/heads/feature"
    );
    assert_eq!(git(&tree, &["config", "branch.feature.remote"]), "origin");
    assert_eq!(checkout(&s.system, &order).expect("repeat").changes, 0);
}

#[test]
fn recreate_with_a_reset_to_another_commit_refuses_before_any_change() {
    let s = scratch();
    let (tree, first, second) = with_other(&s);
    git(&tree, &["tag", "-a", "v1", "-m", "v1", &first]);
    for start in [json!(first), json!("refs/tags/v1")] {
        let order = json!({"worktree": tree, "branch": "other", "start": start, "recreate": true,
            "reset": second, "destructive": true});
        assert_eq!(
            code(checkout(&s.system, &order)),
            "git.input_invalid",
            "{start}"
        );
        assert_eq!(git(&tree, &["symbolic-ref", "HEAD"]), "refs/heads/main");
        assert_eq!(git(&tree, &["rev-parse", "refs/heads/other"]), first);
    }
    // start as a tag's object id: the reset is compared with the commit it peels to.
    let tag_object = git(&tree, &["rev-parse", "refs/tags/v1"]);
    assert_ne!(tag_object, first);
    let order = json!({"worktree": tree, "branch": "other", "start": tag_object, "recreate": true,
        "reset": second, "destructive": true});
    assert_eq!(
        code(checkout(&s.system, &order)),
        "git.input_invalid",
        "a tag object id"
    );
    assert_eq!(git(&tree, &["rev-parse", "refs/heads/other"]), first);
    let order = json!({"worktree": tree, "branch": "other", "start": tag_object, "recreate": true,
        "reset": first, "destructive": true});
    let done = checkout(&s.system, &order).expect("a tag object id with its own commit");
    assert_eq!((done.head.as_str(), done.changes), (first.as_str(), 1));
    assert_eq!(checkout(&s.system, &order).expect("repeat").changes, 0);
    // A reset to start's own commit goes with it.
    let order = json!({"worktree": tree, "branch": "other", "start": "refs/tags/v1", "recreate": true,
        "reset": first, "destructive": true});
    assert_eq!(checkout(&s.system, &order).expect("recreated").head, first);
}

// B20: git.config.ensure, inside an instance only.

fn ensure(
    guest: &NodeSystem,
    file: &Path,
    rest: &serde_json::Value,
) -> Result<crate::config::Configured, Failure> {
    let mut input = json!({"file": file, "at": at()});
    for (key, value) in rest.as_object().expect("object") {
        input[key] = value.clone();
    }
    config_ensure(guest, &input)
}

#[test]
fn config_ensure_writes_one_key_reads_it_back_and_repeats_with_no_change() {
    let s = scratch();
    let file = s.at("gitconfig");
    let guest = foreign_guest();
    let safe = json!({"key": "safe.directory", "values": ["/srv/workspace"], "state": "present"});
    let done = ensure(&guest, &file, &safe).expect("written");
    assert_eq!(
        (done.values, done.changes),
        (vec!["/srv/workspace".to_owned()], 1)
    );
    assert_eq!(ensure(&guest, &file, &safe).expect("repeat").changes, 0);
    assert_eq!(
        std::fs::read_to_string(&file).expect("file"),
        "[safe]\n\tdirectory = /srv/workspace\n"
    );
    // Exactly the values, in order.
    let two = json!({"key": "safe.directory", "values": ["/a", "/b"], "state": "present"});
    assert_eq!(
        ensure(&guest, &file, &two).expect("two").values,
        ["/a", "/b"]
    );
    assert_eq!(ensure(&guest, &file, &two).expect("repeat").changes, 0);
    // Values are literal data: a leading `-` and an empty string stay values, read back NUL-delimited.
    let literal = json!({"key": "user.name", "values": ["-Team", ""], "state": "present"});
    let done = ensure(&guest, &file, &literal).expect("literal");
    assert_eq!(
        (done.values, done.changes),
        (vec!["-Team".to_owned(), String::new()], 2)
    );
    assert_eq!(ensure(&guest, &file, &literal).expect("repeat").changes, 0);
    // keep_existing keeps any value, an empty one included; a missing key is written.
    let kept = ensure(&guest, &file, &json!({"key": "user.name", "values": ["Agent"], "state": "present", "keep_existing": true}),
    )
    .expect("kept");
    assert_eq!(
        (kept.values, kept.changes),
        (vec!["-Team".to_owned(), String::new()], 0)
    );
    let email =
        json!({"key": "user.email", "values": ["a@b"], "state": "present", "keep_existing": true});
    assert_eq!(ensure(&guest, &file, &email).expect("written").changes, 1);
    assert_eq!(ensure(&guest, &file, &email).expect("repeat").changes, 0);
    // absent removes every value, empty ones too, then repeats with no change; a missing file stays missing.
    let absent = json!({"key": "user.name", "state": "absent"});
    let gone = ensure(&guest, &file, &absent).expect("removed");
    assert_eq!((gone.values.len(), gone.changes), (0, 1));
    assert_eq!(ensure(&guest, &file, &absent).expect("repeat").changes, 0);
    assert_eq!(
        ensure(&guest, &s.at("none"), &absent)
            .expect("nothing")
            .changes,
        0
    );
    assert!(!s.at("none").exists());
}

#[test]
fn config_ensure_converges_by_read_back_and_writes_through_gits_own_config_edits() {
    let s = scratch();
    let file = s.at("gitconfig");
    // Another key and a comment, which Git's own edit of this one key keeps.
    std::fs::write(
        &file,
        "# mine\n[core]\n\tabbrev = 9\n[safe]\n\tdirectory = /a\n",
    )
    .expect("file");
    let guest = foreign_guest();
    let order = json!({"key": "safe.directory", "values": ["/a", "/b", "/c"], "state": "present"});
    // The held values are the first of the wanted ones, as after an interrupted run: only the rest are added.
    let done = ensure(&guest, &file, &order).expect("completed");
    assert_eq!((done.values.len(), done.changes), (3, 2));
    let writes: Vec<String> = operands(&guest)
        .into_iter()
        .filter(|call| call.contains("--add") || call.contains("--unset-all"))
        .collect();
    let name = file.display();
    assert_eq!(
        writes,
        [
            format!("config --file {name} --add -- safe.directory /b"),
            format!("config --file {name} --add -- safe.directory /c"),
        ]
    );
    assert_eq!(
        std::fs::read_to_string(&file).expect("file"),
        "# mine\n[core]\n\tabbrev = 9\n[safe]\n\tdirectory = /a\n\tdirectory = /b\n\tdirectory = /c\n"
    );
    assert_eq!(ensure(&guest, &file, &order).expect("repeat").changes, 0);
    // Values that are not the start of the wanted set are removed, then the set is written whole.
    std::fs::write(&file, "[safe]\n\tdirectory = /c\n\tdirectory = /x\n").expect("file");
    let done = ensure(&guest, &file, &order).expect("rewritten");
    assert_eq!(
        (done.values, done.changes),
        (vec!["/a".to_owned(), "/b".to_owned(), "/c".to_owned()], 4)
    );
    // A run after only the removal completes the set and never answers 0 while a value is missing.
    std::fs::write(&file, "[safe]\n").expect("file");
    assert_eq!(ensure(&guest, &file, &order).expect("completed").changes, 3);
    assert_eq!(ensure(&guest, &file, &order).expect("repeat").changes, 0);
    // Git's lockfile is in the way: the write fails and the file stays as it was.
    std::fs::write(PathBuf::from(format!("{}.lock", file.display())), "").expect("lock");
    let other = json!({"key": "user.name", "values": ["A"], "state": "present"});
    // Git exits 255 on a held lock, which the family reads inside an instance as an exec failure.
    ensure(&guest, &file, &other).expect_err("the lock refuses");
    assert!(!std::fs::read_to_string(&file)
        .expect("file")
        .contains("[user]"));
}

#[test]
fn config_ensure_keep_existing_takes_exactly_one_value() {
    let s = scratch();
    let file = s.at("gitconfig");
    let held = "[user]\n\tname = Someone\n";
    std::fs::write(&file, held).expect("file");
    for values in [json!(["Agent", "Other"]), json!([])] {
        let guest = foreign_guest();
        let order = json!({"file": file, "key": "user.name", "values": values, "state": "present",
            "keep_existing": true, "at": at()});
        assert_eq!(
            code(config_ensure(&guest, &order)),
            "git.input_invalid",
            "{order}"
        );
        assert!(calls(&guest).is_empty(), "nothing ran: {order}");
        assert_eq!(std::fs::read_to_string(&file).expect("file"), held);
    }
}

#[test]
fn config_ensure_keep_existing_leaves_a_foreign_identity_alone() {
    let s = scratch();
    let file = s.at("gitconfig");
    let held = "[user]\n\tname = Someone\n";
    std::fs::write(&file, held).expect("file");
    let order =
        json!({"key": "user.name", "values": ["Agent"], "state": "present", "keep_existing": true});
    let guest = foreign_guest();
    let kept = ensure(&guest, &file, &order).expect("kept");
    assert_eq!((kept.values, kept.changes), (vec!["Someone".to_owned()], 0));
    assert!(!operands(&guest)
        .iter()
        .any(|call| call.contains("--add") || call.contains("--unset-all")));
    assert_eq!(std::fs::read_to_string(&file).expect("file"), held);
    // Git's effective user.name, the last value it reads, is still the foreign one.
    let effective = std::process::Command::new("git")
        .args(["config", "--file"])
        .arg(&file)
        .args(["--get", "user.name"])
        .output()
        .expect("git");
    assert_eq!(String::from_utf8_lossy(&effective.stdout), "Someone\n");
}

#[test]
fn config_ensure_keep_existing_writes_a_missing_key_once() {
    let s = scratch();
    let file = s.at("gitconfig");
    std::fs::write(&file, "[user]\n\temail = a@b\n").expect("file");
    let order =
        json!({"key": "user.name", "values": ["Agent"], "state": "present", "keep_existing": true});
    let guest = foreign_guest();
    let done = ensure(&guest, &file, &order).expect("written");
    assert_eq!((done.values, done.changes), (vec!["Agent".to_owned()], 1));
    let name = file.display();
    let writes: Vec<String> = operands(&guest)
        .into_iter()
        .filter(|call| call.contains("--add") || call.contains("--unset-all"))
        .collect();
    assert_eq!(
        writes,
        [format!("config --file {name} --add -- user.name Agent")]
    );
    assert_eq!(
        std::fs::read_to_string(&file).expect("file"),
        "[user]\n\temail = a@b\n\tname = Agent\n"
    );
    // A repeat changes nothing.
    let guest = foreign_guest();
    assert_eq!(ensure(&guest, &file, &order).expect("repeat").changes, 0);
    assert!(!operands(&guest)
        .iter()
        .any(|call| call.contains("--add") || call.contains("--unset-all")));
}

#[test]
fn config_ensure_refuses_bad_input_before_anything_runs() {
    let s = scratch();
    let file = s.at("gitconfig");
    let base =
        json!({"file": file, "key": "user.name", "values": ["A"], "state": "present", "at": at()});
    let with = |key: &str, value: serde_json::Value| {
        let mut input = base.clone();
        input[key] = value;
        input
    };
    let mut without_at = base.clone();
    without_at.as_object_mut().expect("object").remove("at");
    for bad in [
        without_at,
        with("at", json!(null)),
        with("file", json!("relative")),
        with("file", json!("/a/../b")),
        with("key", json!("core.hooksPath")),
        with("key", json!("include.path")),
        with("key", json!("user.signingkey")),
        with("key", json!("User.Name")),
        with("key", json!("safe.directory.x")),
        with("values", json!([])),
        with("values", json!(["nul\u{0}byte"])),
        with("state", json!("other")),
        with("unknown", json!(1)),
        with("state", json!("absent")),
        json!({"file": file, "key": "user.name", "state": "absent", "keep_existing": true, "at": at()}),
    ] {
        let guest = foreign_guest();
        assert_eq!(
            code(config_ensure(&guest, &bad)),
            "git.input_invalid",
            "{bad}"
        );
        assert!(calls(&guest).is_empty(), "nothing ran: {bad}");
    }
    assert!(!file.exists());
}
