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
        (done.branch.as_deref(), done.head.as_deref(), done.changes),
        (Some("other"), Some(second.as_str()), 1)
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
    assert_eq!(
        checkout(&s.system, &fresh).expect("made").head.as_deref(),
        Some(second.as_str())
    );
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
    assert_eq!(
        (done.head.as_deref(), done.changes),
        (Some(first.as_str()), 1)
    );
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
    assert_eq!(
        checkout(&s.system, &order).expect("made").head.as_deref(),
        Some(second.as_str())
    );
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
    assert_eq!(
        (done.head.as_deref(), done.changes),
        (Some(first.as_str()), 1)
    );
    assert_eq!(checkout(&s.system, &order).expect("repeat").changes, 0);
    // A reset to start's own commit goes with it.
    let order = json!({"worktree": tree, "branch": "other", "start": "refs/tags/v1", "recreate": true,
        "reset": first, "destructive": true});
    assert_eq!(
        checkout(&s.system, &order)
            .expect("recreated")
            .head
            .as_deref(),
        Some(first.as_str())
    );
}

// B20: git.config.ensure, inside an instance only.

/// A home directory for the order's user, and its global Git file `.gitconfig`, which the guest's `getent` names.
fn global(s: &Scratch, name: &str) -> (PathBuf, PathBuf) {
    let home = s.at(name);
    std::fs::create_dir(&home).expect("home");
    let file = home.join(".gitconfig");
    (home, file)
}

/// A real folder in the scratch directory, by its canonical path, for a `safe.directory` value to trust.
fn tree(s: &Scratch, name: &str) -> String {
    let at = s.at(name);
    std::fs::create_dir_all(&at).expect("tree");
    std::fs::canonicalize(&at)
        .expect("canonical")
        .display()
        .to_string()
}

/// A guest whose user `agent` has `home` as its home directory, and whose every other call runs for real.
fn guest_at(home: &Path) -> NodeSystem {
    let mut guest = foreign_guest();
    let script = guest.script.as_mut().expect("script");
    script.rules.push((
        "getent passwd -- agent".to_owned(),
        Some(0),
        format!("agent:x:1000:1000::{}:/bin/sh\n", home.display()),
        String::new(),
    ));
    guest
}

fn ensure(
    guest: &NodeSystem,
    rest: &serde_json::Value,
) -> Result<crate::config::Configured, Failure> {
    let mut input = json!({"scope": "global", "at": at()});
    for (key, value) in rest.as_object().expect("object") {
        input[key] = value.clone();
    }
    config_ensure(guest, &input)
}

/// The `git config` writes a recorded system made.
fn writes(system: &NodeSystem) -> Vec<String> {
    operands(system)
        .into_iter()
        .filter(|call| {
            ["--add", "--unset-all", "--replace-all"]
                .iter()
                .any(|write| call.contains(write))
        })
        .collect()
}

/// What Git itself makes of the key for the user at `home`: every value, or the effective one with `--get`.
fn git_reads(home: &Path, get: &str, key: &str) -> String {
    let ran = std::process::Command::new("git")
        .env_clear()
        .env("HOME", home)
        .env("PATH", "/usr/bin:/bin")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .args(["-C", "/", "config", "--includes", get, key])
        .output()
        .expect("git");
    String::from_utf8(ran.stdout).expect("UTF-8")
}

/// Whether Git trusts `tree` for the user at `home`, as `safe.directory` decides for a repository another account owns:
/// the list's own walk, with `*` trusting every path and an empty entry cancelling every entry before it.
fn trusts(home: &Path, tree: &str) -> bool {
    let all = git_reads(home, "--get-all", "safe.directory");
    let mut trusted = false;
    for entry in all.lines() {
        match entry {
            "" => trusted = false,
            "*" => trusted = true,
            path if path == tree => trusted = true,
            _ => {}
        }
    }
    trusted
}

#[test]
fn config_ensure_adds_a_safe_directory_reads_it_back_and_repeats_with_no_change() {
    let s = scratch();
    let (home, file) = global(&s, "home");
    let (w, a, b) = (tree(&s, "workspace"), tree(&s, "a"), tree(&s, "b"));
    let guest = guest_at(&home);
    let safe = json!({"key": "safe.directory", "values": [w], "state": "present"});
    let done = ensure(&guest, &safe).expect("written");
    assert_eq!((done.values, done.changes), (vec![w.clone()], 1));
    assert_eq!(
        writes(&guest),
        [format!("config --global --add -- safe.directory {w}")]
    );
    let guest = guest_at(&home);
    assert_eq!(ensure(&guest, &safe).expect("repeat").changes, 0);
    assert_eq!(writes(&guest), Vec::<String>::new());
    assert_eq!(
        std::fs::read_to_string(&file).expect("file"),
        format!("[safe]\n\tdirectory = {w}\n")
    );
    // Several values: each missing one is added once, in order, and a duplicate in the order is added once.
    let two = json!({"key": "safe.directory", "values": [a, b, a], "state": "present"});
    let done = ensure(&guest, &two).expect("two");
    assert_eq!(
        (done.values, done.changes),
        (vec![w.clone(), a.clone(), b.clone()], 2)
    );
    assert_eq!(ensure(&guest, &two).expect("repeat").changes, 0);
    // absent removes only the exact value, with a fixed-value match, and repeats with no change.
    let guest = guest_at(&home);
    let absent = json!({"key": "safe.directory", "values": [a], "state": "absent"});
    let gone = ensure(&guest, &absent).expect("removed");
    assert_eq!((gone.values, gone.changes), (vec![w, b], 1));
    assert_eq!(
        writes(&guest),
        [format!(
            "config --global --unset-all --fixed-value -- safe.directory {a}"
        )]
    );
    assert_eq!(ensure(&guest, &absent).expect("repeat").changes, 0);
    // A missing file stays missing after absent.
    let (none, missing) = global(&s, "none");
    assert_eq!(
        ensure(&guest_at(&none), &absent).expect("nothing").changes,
        0
    );
    assert!(!missing.exists());
}

#[test]
fn config_ensure_never_removes_another_safe_directory_entry_so_an_empty_entry_keeps_cancelling_an_inherited_wildcard(
) {
    let s = scratch();
    let (home, file) = global(&s, "home");
    // The XDG file, which Git reads first, trusts every repository; `.gitconfig`, read after it, cancels that with an
    // empty entry and trusts one other path, behind a comment and another key.
    std::fs::create_dir_all(home.join(".config/git")).expect("xdg");
    let xdg = home.join(".config/git/config");
    std::fs::write(&xdg, "[safe]\n\tdirectory = *\n").expect("xdg");
    std::fs::write(
        &file,
        "# mine\n[core]\n\tabbrev = 9\n[safe]\n\tdirectory =\n\tdirectory = /other\n",
    )
    .expect("file");
    assert!(!trusts(&home, "/anywhere"), "the wildcard is cancelled");
    let guest = guest_at(&home);
    let w = tree(&s, "workspace");
    let present = json!({"key": "safe.directory", "values": [w], "state": "present"});
    let done = ensure(&guest, &present).expect("added");
    assert_eq!(
        (done.values, done.changes),
        (
            vec![
                "*".to_owned(),
                String::new(),
                "/other".to_owned(),
                w.clone()
            ],
            1
        )
    );
    assert_eq!(
        writes(&guest),
        [format!("config --global --add -- safe.directory {w}")]
    );
    assert_eq!(
        std::fs::read_to_string(&file).expect("file"),
        format!("# mine\n[core]\n\tabbrev = 9\n[safe]\n\tdirectory =\n\tdirectory = /other\n\tdirectory = {w}\n")
    );
    assert!(trusts(&home, &w));
    assert!(!trusts(&home, "/anywhere"), "still cancelled after present");
    // absent of another path removes that path alone: the empty entry stays, so `*` stays cancelled.
    let guest = guest_at(&home);
    let absent = json!({"key": "safe.directory", "values": ["/other"], "state": "absent"});
    assert_eq!(ensure(&guest, &absent).expect("removed").changes, 1);
    assert_eq!(
        std::fs::read_to_string(&file).expect("file"),
        format!("# mine\n[core]\n\tabbrev = 9\n[safe]\n\tdirectory =\n\tdirectory = {w}\n")
    );
    assert!(!trusts(&home, "/other"));
    assert!(!trusts(&home, "/anywhere"), "still cancelled after absent");
    assert_eq!(
        std::fs::read_to_string(&xdg).expect("xdg"),
        "[safe]\n\tdirectory = *\n"
    );
    // A path held only before the empty entry is cancelled, so present adds it after it.
    std::fs::write(&file, format!("[safe]\n\tdirectory = {w}\n\tdirectory =\n")).expect("file");
    let guest = guest_at(&home);
    assert_eq!(ensure(&guest, &present).expect("added").changes, 1);
    assert_eq!(
        std::fs::read_to_string(&file).expect("file"),
        format!("[safe]\n\tdirectory = {w}\n\tdirectory =\n\tdirectory = {w}\n")
    );
    assert!(trusts(&home, &w));
    assert!(!trusts(&home, "/anywhere"));
}

#[test]
fn config_ensure_sets_an_identity_to_its_one_value_and_repeats_with_no_change() {
    let s = scratch();
    let (home, file) = global(&s, "home");
    std::fs::write(&file, "[user]\n\tname = Old\n\tname = Older\n").expect("file");
    let guest = guest_at(&home);
    // Values are literal data: a leading `-` stays a value.
    let order = json!({"key": "user.name", "values": ["-Team"], "state": "present"});
    let done = ensure(&guest, &order).expect("set");
    assert_eq!((done.values, done.changes), (vec!["-Team".to_owned()], 1));
    assert_eq!(
        writes(&guest),
        ["config --global --replace-all -- user.name -Team"]
    );
    assert_eq!(
        std::fs::read_to_string(&file).expect("file"),
        "[user]\n\tname = -Team\n"
    );
    let guest = guest_at(&home);
    assert_eq!(ensure(&guest, &order).expect("repeat").changes, 0);
    assert_eq!(writes(&guest), Vec::<String>::new());
    // absent removes the exact value only; another value stays.
    std::fs::write(&file, "[user]\n\temail = a@b\n\temail = c@d\n").expect("file");
    let guest = guest_at(&home);
    let absent = json!({"key": "user.email", "values": ["a@b"], "state": "absent"});
    let gone = ensure(&guest, &absent).expect("removed");
    assert_eq!((gone.values, gone.changes), (vec!["c@d".to_owned()], 1));
    assert_eq!(ensure(&guest, &absent).expect("repeat").changes, 0);
    assert_eq!(
        std::fs::read_to_string(&file).expect("file"),
        "[user]\n\temail = c@d\n"
    );
}

#[test]
fn config_ensure_keep_existing_keeps_an_effective_identity_from_the_xdg_file_or_an_include_with_zero_writes(
) {
    let s = scratch();
    let order = |key: &str, value: &str| json!({"key": key, "values": [value], "state": "present", "keep_existing": true});
    // The identity is in the XDG file, and `.gitconfig`, which Git writes, is present and holds none.
    let (home, file) = global(&s, "xdg");
    std::fs::create_dir_all(home.join(".config/git")).expect("xdg");
    let xdg = home.join(".config/git/config");
    let identity = "[user]\n\tname = Someone\n\temail = someone@example.test\n";
    std::fs::write(&xdg, identity).expect("xdg");
    let held = "[core]\n\tabbrev = 9\n";
    std::fs::write(&file, held).expect("file");
    for (key, value, kept) in [
        ("user.name", "Agent", "Someone"),
        ("user.email", "agent@example.test", "someone@example.test"),
    ] {
        let guest = guest_at(&home);
        let done = ensure(&guest, &order(key, value)).expect("kept");
        assert_eq!((done.values, done.changes), (vec![kept.to_owned()], 0));
        assert!(writes(&guest).is_empty(), "{key}");
        assert_eq!(git_reads(&home, "--get", key), format!("{kept}\n"));
    }
    assert_eq!(std::fs::read_to_string(&file).expect("file"), held);
    assert_eq!(std::fs::read_to_string(&xdg).expect("xdg"), identity);
    // The identity comes through an include of `.gitconfig`.
    let (home, file) = global(&s, "include");
    let included = home.join("identity");
    std::fs::write(&included, identity).expect("included");
    let held = format!("[include]\n\tpath = {}\n", included.display());
    std::fs::write(&file, &held).expect("file");
    for (key, value, kept) in [
        ("user.name", "Agent", "Someone"),
        ("user.email", "agent@example.test", "someone@example.test"),
    ] {
        let guest = guest_at(&home);
        let done = ensure(&guest, &order(key, value)).expect("kept");
        assert_eq!((done.values, done.changes), (vec![kept.to_owned()], 0));
        assert!(writes(&guest).is_empty(), "{key}");
        assert_eq!(git_reads(&home, "--get", key), format!("{kept}\n"));
    }
    assert_eq!(std::fs::read_to_string(&file).expect("file"), held);
    // An empty value is a value, and stays.
    std::fs::write(&file, "[user]\n\tname =\n").expect("file");
    let guest = guest_at(&home);
    let done = ensure(&guest, &order("user.name", "Agent")).expect("kept");
    assert_eq!((done.values, done.changes), (vec![String::new()], 0));
    // The reads go through Git's own includes; nothing names a file.
    for call in operands(&guest) {
        assert!(
            !call.contains("--no-includes") && !call.contains("--file"),
            "{call}"
        );
    }
}

#[test]
fn config_ensure_keep_existing_writes_a_missing_identity_once() {
    let s = scratch();
    let (home, file) = global(&s, "home");
    std::fs::write(&file, "[user]\n\temail = a@b\n").expect("file");
    let order =
        json!({"key": "user.name", "values": ["Agent"], "state": "present", "keep_existing": true});
    let guest = guest_at(&home);
    let done = ensure(&guest, &order).expect("written");
    assert_eq!((done.values, done.changes), (vec!["Agent".to_owned()], 1));
    assert_eq!(
        writes(&guest),
        ["config --global --replace-all -- user.name Agent"]
    );
    assert_eq!(
        std::fs::read_to_string(&file).expect("file"),
        "[user]\n\temail = a@b\n\tname = Agent\n"
    );
    let guest = guest_at(&home);
    assert_eq!(ensure(&guest, &order).expect("repeat").changes, 0);
    assert_eq!(writes(&guest), Vec::<String>::new());
    // A user whose only global file is Git's XDG one gets the value there, and no `.gitconfig`.
    let xdg = s.at("xdg");
    std::fs::create_dir_all(xdg.join(".config/git")).expect("xdg");
    std::fs::write(xdg.join(".config/git/config"), "[core]\n\tabbrev = 9\n").expect("file");
    assert_eq!(ensure(&guest_at(&xdg), &order).expect("written").changes, 1);
    assert_eq!(
        std::fs::read_to_string(xdg.join(".config/git/config")).expect("file"),
        "[core]\n\tabbrev = 9\n[user]\n\tname = Agent\n"
    );
    assert!(!xdg.join(".gitconfig").exists());
}

#[test]
fn config_ensure_keep_existing_writes_nothing_when_a_global_include_if_may_set_the_identity() {
    let s = scratch();
    let order =
        json!({"key": "user.name", "values": ["Agent"], "state": "present", "keep_existing": true});
    let included = "[user]\n\tname = Someone\n\temail = someone@example.test\n";
    // Each condition Git reads against the repository it runs in, which `/` is not: the identity reads as missing
    // there, yet the work tree may have it.
    for (index, condition) in [
        "gitdir:/srv/workspace/",
        "gitdir/i:/SRV/WORKSPACE/",
        "onbranch:main",
        "hasconfig:remote.*.url:https://example.test/**",
    ]
    .into_iter()
    .enumerate()
    {
        let (home, file) = global(&s, &format!("home{index}"));
        let identity = home.join("identity");
        std::fs::write(&identity, included).expect("identity");
        let held = format!(
            "[includeIf \"{condition}\"]\n\tpath = {}\n",
            identity.display()
        );
        std::fs::write(&file, &held).expect("file");
        assert_eq!(git_reads(&home, "--get", "user.name"), "", "{condition}");
        let guest = guest_at(&home);
        let done = ensure(&guest, &order).expect("kept");
        assert_eq!(
            (done.values, done.changes, done.reason),
            (
                Vec::<String>::new(),
                0,
                Some(crate::config::CONDITIONAL_INCLUDE)
            ),
            "{condition}"
        );
        assert!(writes(&guest).is_empty(), "{condition}");
        assert_eq!(std::fs::read_to_string(&file).expect("file"), held);
        assert_eq!(
            serde_json::to_value(ensure(&guest_at(&home), &order).expect("repeat")).expect("json"),
            json!({"values": [], "changes": 0, "reason": "include_if"}),
            "{condition}"
        );
    }
    // A section in the XDG file, or in a file a plain include names, is a global one too.
    let (home, file) = global(&s, "xdg");
    std::fs::create_dir_all(home.join(".config/git")).expect("xdg");
    std::fs::write(
        home.join(".config/git/config"),
        "[includeIf \"gitdir:/srv/workspace/\"]\n\tpath = identity\n",
    )
    .expect("xdg");
    let guest = guest_at(&home);
    assert_eq!(
        ensure(&guest, &order).expect("kept").reason,
        Some(crate::config::CONDITIONAL_INCLUDE)
    );
    assert_eq!(writes(&guest), Vec::<String>::new());
    assert!(!file.exists());
    let (home, file) = global(&s, "nested");
    let plain = home.join("plain");
    std::fs::write(&plain, "[includeIf \"onbranch:main\"]\n\tpath = identity\n").expect("plain");
    std::fs::write(&file, format!("[include]\n\tpath = {}\n", plain.display())).expect("file");
    let guest = guest_at(&home);
    assert_eq!(
        ensure(&guest, &order).expect("kept").reason,
        Some(crate::config::CONDITIONAL_INCLUDE)
    );
    assert_eq!(writes(&guest), Vec::<String>::new());
    // Without `keep_existing`, the given value is set as before.
    let guest = guest_at(&home);
    let set = json!({"key": "user.name", "values": ["Agent"], "state": "present"});
    let done = ensure(&guest, &set).expect("set");
    assert_eq!(
        (done.values, done.changes, done.reason),
        (vec!["Agent".to_owned()], 1, None)
    );
}

#[test]
fn config_ensure_refuses_bad_input_before_anything_runs() {
    let s = scratch();
    let (home, file) = global(&s, "home");
    let base = json!({"scope": "global", "key": "user.name", "values": ["A"], "state": "present", "at": at()});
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
        with("scope", json!("local")),
        with("scope", json!(null)),
        with("file", json!("/home/agent/.gitconfig")),
        with("key", json!("core.hooksPath")),
        with("key", json!("include.path")),
        with("key", json!("user.signingkey")),
        with("key", json!("User.Name")),
        with("key", json!("safe.directory.x")),
        with("values", json!([])),
        with("values", json!(["A", "B"])),
        with("values", json!(["nul\u{0}byte"])),
        with("state", json!("other")),
        with("unknown", json!(1)),
        json!({"scope": "global", "key": "user.name", "state": "absent", "at": at()}),
        json!({"scope": "global", "key": "user.name", "values": ["A"], "state": "absent", "keep_existing": true, "at": at()}),
        json!({"scope": "global", "key": "user.name", "values": ["A", "B"], "state": "present", "keep_existing": true, "at": at()}),
        json!({"scope": "global", "key": "safe.directory", "values": ["/srv/workspace"], "state": "present", "keep_existing": true, "at": at()}),
        json!({"scope": "global", "key": "safe.directory", "state": "absent", "at": at()}),
    ] {
        let guest = guest_at(&home);
        assert_eq!(
            code(config_ensure(&guest, &bad)),
            "git.input_invalid",
            "{bad}"
        );
        assert!(calls(&guest).is_empty(), "nothing ran: {bad}");
    }
    assert!(!file.exists());
}

#[test]
fn config_ensure_refuses_a_wildcard_relative_or_empty_safe_directory_and_a_long_or_controlled_identity(
) {
    let s = scratch();
    let (home, file) = global(&s, "home");
    let order = |key: &str, value: &str| json!({"scope": "global", "key": key, "values": [value], "state": "present", "at": at()});
    let long = "n".repeat(257);
    for bad in [
        order("safe.directory", "*"),
        order("safe.directory", "/srv/*"),
        order("safe.directory", "/srv/work*"),
        order("safe.directory", "/srv/*/x"),
        order("safe.directory", "srv/workspace"),
        order("safe.directory", ""),
        order("safe.directory", "/"),
        order("safe.directory", "/srv/../etc"),
        order("safe.directory", "/srv/workspace/"),
        order("user.name", &long),
        order("user.name", "a\nb"),
        order("user.email", "a\u{7f}b"),
    ] {
        let guest = guest_at(&home);
        assert_eq!(
            code(config_ensure(&guest, &bad)),
            "git.input_invalid",
            "{bad}"
        );
        assert!(calls(&guest).is_empty(), "nothing ran: {bad}");
    }
    assert!(!file.exists());
    // 256 bytes is the bound itself.
    let guest = guest_at(&home);
    assert_eq!(
        ensure(
            &guest,
            &json!({"key": "user.name", "values": ["n".repeat(256)], "state": "present"})
        )
        .expect("at the bound")
        .changes,
        1
    );
}

#[test]
fn config_ensure_trusts_only_a_real_folder_by_its_own_path_so_no_link_reaches_a_folder_named_star()
{
    let s = scratch();
    let (home, file) = global(&s, "home");
    let held = "[safe]\n\tdirectory = /other\n";
    let root = tree(&s, "trees");
    let root = Path::new(&root);
    // A folder literally named `*`: Git's `real_pathdup` of a link to it ends in `/*`, which trusts every sibling.
    std::fs::create_dir_all(root.join("parent/*")).expect("star");
    std::fs::create_dir_all(root.join("parent/sibling")).expect("sibling");
    std::os::unix::fs::symlink(root.join("parent/*"), root.join("to-star")).expect("link");
    std::fs::create_dir_all(root.join("real/child")).expect("real");
    std::os::unix::fs::symlink(root.join("real"), root.join("linked")).expect("link");
    std::fs::write(root.join("plain"), "").expect("plain");
    for (case, value) in [
        ("a link to a folder named *", root.join("to-star")),
        ("a link as the last component", root.join("linked")),
        ("a link in the middle", root.join("linked/child")),
        ("a missing path", root.join("missing")),
        ("below a missing folder", root.join("missing/child")),
        ("a file", root.join("plain")),
    ] {
        std::fs::write(&file, held).expect("file");
        let guest = guest_at(&home);
        let order = json!({"key": "safe.directory", "values": [value.display().to_string()], "state": "present"});
        assert_eq!(code(ensure(&guest, &order)), "git.input_invalid", "{case}");
        assert_eq!(writes(&guest), Vec::<String>::new(), "{case}");
        assert_eq!(
            std::fs::read_to_string(&file).expect("file"),
            held,
            "{case}"
        );
        assert!(
            !trusts(&home, &root.join("parent/sibling").display().to_string()),
            "{case}"
        );
    }
    // A later value that fails refuses before the first one is written.
    let real = root.join("real").display().to_string();
    let order = json!({"key": "safe.directory", "values": [real, root.join("linked").display().to_string()], "state": "present"});
    let guest = guest_at(&home);
    assert_eq!(code(ensure(&guest, &order)), "git.input_invalid");
    assert_eq!(writes(&guest), Vec::<String>::new());
    // A real folder converges, and a repeat writes nothing.
    let order = json!({"key": "safe.directory", "values": [real], "state": "present"});
    let guest = guest_at(&home);
    let done = ensure(&guest, &order).expect("written");
    assert_eq!(
        (done.values, done.changes),
        (vec!["/other".to_owned(), real.clone()], 1)
    );
    let resolve = [
        "/usr/bin/realpath".to_owned(),
        "-e".to_owned(),
        "-z".to_owned(),
        "--".to_owned(),
        real.clone(),
    ];
    assert!(calls(&guest).iter().any(|argv| argv.ends_with(&resolve)));
    let guest = guest_at(&home);
    assert_eq!(ensure(&guest, &order).expect("repeat").changes, 0);
    assert_eq!(writes(&guest), Vec::<String>::new());
    // absent removes the exact value with no resolution: a link or a missing path is removed as written.
    let gone = root.join("linked").display().to_string();
    std::fs::write(
        &file,
        format!("[safe]\n\tdirectory = {gone}\n\tdirectory = {real}\n"),
    )
    .expect("file");
    let guest = guest_at(&home);
    let absent = json!({"key": "safe.directory", "values": [gone], "state": "absent"});
    assert_eq!(ensure(&guest, &absent).expect("removed").changes, 1);
    assert!(!calls(&guest)
        .iter()
        .flatten()
        .any(|part| part == "/usr/bin/realpath"));
    assert_eq!(
        std::fs::read_to_string(&file).expect("file"),
        format!("[safe]\n\tdirectory = {real}\n")
    );
}

#[test]
fn config_ensure_runs_git_with_the_home_getent_names_and_no_path_in_any_argv() {
    let s = scratch();
    let (home, file) = global(&s, "home");
    let guest = guest_at(&home);
    let w = tree(&s, "workspace");
    let order = json!({"key": "safe.directory", "values": [w], "state": "present"});
    assert_eq!(ensure(&guest, &order).expect("written").changes, 1);
    assert_eq!(
        std::fs::read_to_string(&file).expect("file"),
        format!("[safe]\n\tdirectory = {w}\n")
    );
    let all = calls(&guest);
    assert!(all.iter().any(|argv| argv.ends_with(&[
        "/usr/bin/getent".to_owned(),
        "passwd".to_owned(),
        "--".to_owned(),
        "agent".to_owned()
    ])));
    let home_env = format!("HOME={}", home.display());
    for argv in all
        .iter()
        .filter(|argv| argv.iter().any(|part| part == "config"))
    {
        assert!(argv.contains(&home_env), "{argv:?}");
        assert!(
            !argv
                .iter()
                .any(|part| part.starts_with("GIT_CONFIG_GLOBAL=") || part.starts_with("XDG_")),
            "{argv:?}"
        );
        // A write goes to Git's own global file; a read keeps the global scope of every file Git reads.
        assert!(
            argv.contains(&"--global".to_owned()) || argv.contains(&"--show-scope".to_owned()),
            "{argv:?}"
        );
        assert!(!argv.iter().any(|part| part == "--file"), "{argv:?}");
    }
}

#[test]
fn config_ensure_refuses_a_link_anywhere_from_the_home_to_a_global_file_before_any_write() {
    let s = scratch();
    let elsewhere = s.at("elsewhere");
    let held = "[user]\n\tname = Someone\n";
    // A real folder of the test's own, so only the link decides each case.
    let w = tree(&s, "workspace");
    let order = json!({"key": "safe.directory", "values": [w], "state": "present"});
    // Each case links one component to a folder or file outside the home; the target holds `held` at the path Git
    // would write. `missing` leaves the final file absent below the linked folder.
    for (case, link, target, missing) in [
        ("config-folder", ".config", "outside-config", false),
        ("config-folder-missing", ".config", "outside-config", true),
        ("git-folder", ".config/git", "outside-git", false),
        ("git-folder-missing", ".config/git", "outside-git", true),
        ("xdg-file", ".config/git/config", "outside-file", false),
        ("gitconfig", ".gitconfig", "outside-file", false),
        ("dangling-xdg-file", ".config/git/config", "nowhere", true),
        ("dangling-gitconfig", ".gitconfig", "nowhere", true),
    ] {
        let _ = std::fs::remove_dir_all(&elsewhere);
        std::fs::create_dir_all(elsewhere.join("outside-config/git")).expect("outside");
        std::fs::create_dir_all(elsewhere.join("outside-git")).expect("outside");
        for file in [
            elsewhere.join("outside-config/git/config"),
            elsewhere.join("outside-git/config"),
            elsewhere.join("outside-file"),
        ] {
            if !missing {
                std::fs::write(&file, held).expect("target");
            }
        }
        let (home, _) = global(&s, case);
        let at = home.join(link);
        std::fs::create_dir_all(at.parent().expect("folder")).expect("parent");
        std::os::unix::fs::symlink(elsewhere.join(target), &at).expect("link");
        let guest = guest_at(&home);
        assert_eq!(code(ensure(&guest, &order)), "git.config_link", "{case}");
        assert!(
            !operands(&guest)
                .iter()
                .any(|call| call.starts_with("config")),
            "no git config ran: {case}"
        );
        for file in [
            elsewhere.join("outside-config/git/config"),
            elsewhere.join("outside-git/config"),
            elsewhere.join("outside-file"),
            elsewhere.join("nowhere"),
        ] {
            let now = std::fs::read_to_string(&file).ok();
            let was = (!missing && !file.ends_with("nowhere")).then(|| held.to_owned());
            assert_eq!(now, was, "{case}: {}", file.display());
        }
        assert!(
            !home.join(".gitconfig").exists() || link == ".gitconfig",
            "{case}"
        );
    }
    // A home directory that is itself a link refuses too.
    let real = s.at("real-home");
    std::fs::create_dir(&real).expect("real");
    let linked = s.at("linked-home");
    std::os::unix::fs::symlink(&real, &linked).expect("link");
    assert_eq!(code(ensure(&guest_at(&linked), &order)), "git.config_link");
    assert!(!real.join(".gitconfig").exists());
    // A plain `.config` folder with no `git` folder below it is no link: the walk stops there and Git writes `.gitconfig`.
    let (home, file) = global(&s, "plain");
    std::fs::create_dir(home.join(".config")).expect("config");
    assert_eq!(
        ensure(&guest_at(&home), &order).expect("written").changes,
        1
    );
    assert!(file.exists());
}
