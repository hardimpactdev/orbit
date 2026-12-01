//! Detached checkout, linked work trees, a non-bare init and removal of one config value.

use std::path::Path;

use serde_json::json;

use super::*;

fn tips(repository: &Path) -> String {
    git(
        repository,
        &[
            "for-each-ref",
            "--format=%(refname) %(objectname)",
            "refs/heads",
        ],
    )
}

fn detached(tree: &Path) -> bool {
    let ran = std::process::Command::new(GIT)
        .args([
            "-C",
            tree.to_str().expect("path"),
            "symbolic-ref",
            "-q",
            "HEAD",
        ])
        .output()
        .expect("git");
    !ran.status.success()
}

#[test]
fn detach_checks_out_a_revision_and_a_repeat_moves_no_ref() {
    let s = scratch();
    let (tree, first, second) = work(&s);
    git(&tree, &["branch", "kept", &second]);
    let before = tips(&tree);
    let order = json!({"worktree": tree, "detach": first});
    let done = checkout(&s.system, &order).expect("detached");
    assert_eq!(done.changes, 1);
    assert_eq!(done.branch, None);
    assert_eq!(done.head.as_deref(), Some(first.as_str()));
    assert!(detached(&tree));
    assert_eq!(
        git(&tree, &["rev-parse", "main"]),
        second,
        "the branch stays"
    );
    assert_eq!(tips(&tree), before);
    assert_eq!(checkout(&s.system, &order).expect("repeat").changes, 0);
    assert_eq!(tips(&tree), before);
    // A full ref peels to the same commit and is a repeat.
    let by_ref = json!({"worktree": tree, "detach": "refs/heads/main"});
    let moved = checkout(&s.system, &by_ref).expect("detached at main");
    assert_eq!(moved.changes, 1);
    assert_eq!(moved.head.as_deref(), Some(second.as_str()));
    assert_eq!(git(&tree, &["rev-parse", "kept"]), second);
    assert_eq!(checkout(&s.system, &by_ref).expect("repeat").changes, 0);
}

#[test]
fn detach_without_destructive_keeps_a_change_it_cannot_carry() {
    let s = scratch();
    let (tree, first, second) = work(&s);
    std::fs::write(tree.join("a.txt"), "local\n").expect("edit");
    assert_eq!(
        code(checkout(
            &s.system,
            &json!({"worktree": tree, "detach": first})
        )),
        "git.checkout_failed"
    );
    assert_eq!(git(&tree, &["rev-parse", "HEAD"]), second);
    assert_eq!(
        std::fs::read_to_string(tree.join("a.txt")).expect("kept"),
        "local\n"
    );
    assert!(!detached(&tree));
    let forced = checkout(
        &s.system,
        &json!({"worktree": tree, "detach": first, "destructive": true}),
    )
    .expect("forced");
    assert_eq!(forced.changes, 1);
    assert_eq!(forced.head.as_deref(), Some(first.as_str()));
    assert_eq!(
        std::fs::read_to_string(tree.join("a.txt")).expect("restored"),
        "one\n"
    );
    assert_eq!(git(&tree, &["rev-parse", "main"]), second);
    assert_eq!(
        checkout(
            &s.system,
            &json!({"worktree": tree, "detach": first, "destructive": true})
        )
        .expect("repeat")
        .changes,
        0
    );
}

#[test]
fn detach_refuses_a_missing_revision_and_a_branch_in_the_same_order() {
    let s = scratch();
    let (tree, first, second) = work(&s);
    for order in [
        json!({"worktree": tree, "detach": first, "branch": "main"}),
        json!({"worktree": tree, "detach": "abc"}),
        json!({"worktree": tree, "detach": null}),
    ] {
        assert_eq!(
            code(checkout(&s.system, &order)),
            "git.input_invalid",
            "{order}"
        );
    }
    assert_eq!(
        code(checkout(
            &s.system,
            &json!({"worktree": tree, "detach": "refs/heads/missing-branch"})
        )),
        "git.checkout_failed"
    );
    assert_eq!(git(&tree, &["rev-parse", "HEAD"]), second);
}

#[test]
fn worktree_add_and_remove_leave_other_worktrees_and_refs() {
    let s = scratch();
    let (tree, first, second) = work(&s);
    git(&tree, &["branch", "kept", &second]);
    let linked = s.at("linked");
    let sibling = s.at("sibling");
    git(
        &tree,
        &[
            "worktree",
            "add",
            "--quiet",
            "-b",
            "sibling",
            sibling.to_str().expect("path"),
        ],
    );
    let before = tips(&tree);
    let add =
        json!({"worktree": linked, "add": {"repository": tree, "start": first, "checkout": true}});
    let made = checkout(&s.system, &add).expect("added");
    assert_eq!(made.changes, 1);
    assert_eq!(made.head.as_deref(), Some(first.as_str()));
    assert!(detached(&linked));
    assert_eq!(
        std::fs::read_to_string(linked.join("a.txt")).expect("file"),
        "one\n"
    );
    assert_eq!(tips(&tree), before);
    assert!(sibling.join("a.txt").exists(), "the other work tree stays");
    assert_eq!(checkout(&s.system, &add).expect("repeat").changes, 0);
    assert_eq!(tips(&tree), before);

    let no_checkout = s.at("bare-link");
    let registered = json!({"worktree": no_checkout, "add": {"repository": tree, "start": second}});
    assert_eq!(
        checkout(&s.system, &registered)
            .expect("registered")
            .changes,
        1
    );
    assert!(!no_checkout.join("a.txt").exists(), "files stay unchecked");
    assert_eq!(checkout(&s.system, &registered).expect("repeat").changes, 0);

    let remove = json!({"worktree": linked, "remove": true, "repository": tree});
    assert_eq!(checkout(&s.system, &remove).expect("removed").changes, 1);
    assert!(!linked.exists());
    assert!(sibling.exists());
    assert!(no_checkout.exists());
    assert_eq!(tips(&tree), before);
    assert_eq!(checkout(&s.system, &remove).expect("repeat").changes, 0);
    assert_eq!(
        code(checkout(
            &s.system,
            &json!({"worktree": tree, "remove": true, "repository": tree})
        )),
        "git.checkout_refused"
    );
    assert!(tree.join("a.txt").exists());
    assert_eq!(
        git(&sibling, &["rev-parse", "--abbrev-ref", "HEAD"]),
        "sibling"
    );
}

#[test]
fn worktree_remove_without_destructive_keeps_a_dirty_tree() {
    let s = scratch();
    let (tree, _, second) = work(&s);
    let linked = s.at("linked");
    checkout(
        &s.system,
        &json!({"worktree": linked, "add": {"repository": tree, "start": second, "checkout": true}}),
    )
    .expect("added");
    std::fs::write(linked.join("mine.txt"), "keep\n").expect("untracked");
    assert_eq!(
        code(checkout(
            &s.system,
            &json!({"worktree": linked, "remove": true, "repository": tree})
        )),
        "git.checkout_failed"
    );
    assert!(linked.join("mine.txt").exists());
    assert_eq!(
        checkout(
            &s.system,
            &json!({"worktree": linked, "remove": true, "repository": tree, "destructive": true})
        )
        .expect("forced")
        .changes,
        1
    );
    assert!(!linked.exists());
    assert_eq!(git(&tree, &["rev-parse", "main"]), second);
}

#[test]
fn fetch_create_can_init_a_worktree_and_a_repeat_changes_nothing() {
    let s = scratch();
    let (tree, _, second) = work(&s);
    git(&tree, &["branch", "side", &second]);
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
    let repository = s.at("copy");
    let input = json!({"repository": repository, "source": {"bundle": {"path": bundle}}, "ref": "refs/heads/main", "into": "refs/remotes/origin/main", "create": true, "layout": "worktree"});
    let fetched = fetch(&s.system, &input).expect("created");
    assert_eq!(fetched.changes, 2);
    assert_eq!(fetched.commit.as_deref(), Some(second.as_str()));
    assert_eq!(
        git(&repository, &["rev-parse", "--is-bare-repository"]),
        "false"
    );
    assert_eq!(
        git(&repository, &["rev-parse", "refs/remotes/origin/main"]),
        second
    );
    git(&repository, &["update-ref", "refs/heads/kept", &second]);
    assert_eq!(fetch(&s.system, &input).expect("repeat").changes, 0);
    assert_eq!(git(&repository, &["rev-parse", "refs/heads/kept"]), second);
    assert_eq!(git(&tree, &["rev-parse", "refs/heads/side"]), second);
    assert_eq!(
        code(fetch(
            &s.system,
            &json!({"repository": repository, "source": {"bundle": {"path": bundle}}, "ref": "refs/heads/main", "into": "refs/remotes/origin/main", "layout": "worktree"})
        )),
        "git.input_invalid"
    );
}

#[test]
fn worktree_add_refuses_a_path_that_is_not_its_worktree() {
    let s = scratch();
    let (tree, _, second) = work(&s);
    let linked = s.at("linked");
    std::fs::create_dir(&linked).expect("dir");
    std::fs::write(linked.join("keep.txt"), "stay\n").expect("file");
    assert_eq!(
        code(checkout(
            &s.system,
            &json!({"worktree": linked, "add": {"repository": tree, "start": second}})
        )),
        "git.checkout_refused"
    );
    assert_eq!(
        std::fs::read_to_string(linked.join("keep.txt")).expect("kept"),
        "stay\n"
    );
    assert_eq!(git(&tree, &["rev-parse", "HEAD"]), second);
}

#[test]
fn config_file_removes_one_value_and_leaves_other_keys() {
    let s = scratch();
    let file = s.at("repo.config");
    git(
        &s.at("."),
        &[
            "config",
            "--file",
            file.to_str().expect("path"),
            "core.worktree",
            "/tmp/old",
        ],
    );
    git(
        &s.at("."),
        &[
            "config",
            "--file",
            file.to_str().expect("path"),
            "user.name",
            "Kept",
        ],
    );
    git(
        &s.at("."),
        &[
            "config",
            "--file",
            file.to_str().expect("path"),
            "core.bare",
            "false",
        ],
    );
    let order = json!({"scope": "file", "file": file, "key": "core.worktree", "state": "absent", "values": ["/tmp/old"]});
    let removed = config_ensure(&s.system, &order).expect("removed");
    assert_eq!(removed.changes, 1);
    assert_eq!(removed.values, Vec::<String>::new());
    let listed = std::fs::read_to_string(&file).expect("file");
    assert!(!listed.contains("worktree"));
    assert!(listed.contains("Kept"));
    assert!(listed.contains("core.bare") || listed.contains("bare"));
    assert_eq!(config_ensure(&s.system, &order).expect("repeat").changes, 0);
    assert_eq!(
        code(config_ensure(
            &s.system,
            &json!({"scope": "file", "file": file, "key": "core.hooksPath", "state": "absent", "values": ["/dev/null"]})
        )),
        "git.input_invalid"
    );
    assert!(std::fs::read_to_string(&file)
        .expect("file")
        .contains("Kept"));
    let link = s.at("link.config");
    std::os::unix::fs::symlink(&file, &link).expect("link");
    assert_eq!(
        code(config_ensure(
            &s.system,
            &json!({"scope": "file", "file": link, "key": "user.name", "state": "absent", "values": ["Kept"]})
        )),
        "git.config_link"
    );
    assert!(std::fs::read_to_string(&file)
        .expect("file")
        .contains("Kept"));
}
