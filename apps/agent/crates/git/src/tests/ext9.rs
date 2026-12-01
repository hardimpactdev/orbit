//! Detached checkout, linked work trees, a non-bare init and removal of one config value.

use std::path::{Path, PathBuf};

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

fn porcelain(repository: &Path) -> String {
    git(repository, &["worktree", "list", "--porcelain"])
}

#[test]
fn worktree_add_replay_and_remove_on_a_bare_repository() {
    let s = scratch();
    let (tree, first, second) = work(&s);
    let bare = s.at("origin.git");
    git(
        &tree,
        &[
            "clone",
            "--bare",
            "--quiet",
            tree.to_str().expect("path"),
            bare.to_str().expect("path"),
        ],
    );
    assert!(
        porcelain(&bare).contains("bare"),
        "the owner is the bare main record"
    );
    let linked = s.at("linked");
    let add = json!({"worktree": linked, "add": {"repository": bare, "start": first}});
    let made = checkout(&s.system, &add).expect("added");
    assert_eq!(made.changes, 1);
    assert_eq!(made.head.as_deref(), Some(first.as_str()));
    assert!(detached(&linked));
    assert!(!linked.join("a.txt").exists(), "files stay unchecked");
    assert!(porcelain(&bare).contains("bare"));
    assert_eq!(checkout(&s.system, &add).expect("replay").changes, 0);
    assert_eq!(git(&bare, &["rev-parse", "refs/heads/main"]), second);
    // No checkout leaves the tracked files deleted, so Git keeps the work tree unless removal is destructive.
    let remove = json!({"worktree": linked, "remove": true, "repository": bare});
    assert_eq!(code(checkout(&s.system, &remove)), "git.checkout_failed");
    assert!(linked.exists());
    let forced =
        json!({"worktree": linked, "remove": true, "repository": bare, "destructive": true});
    assert_eq!(checkout(&s.system, &forced).expect("removed").changes, 1);
    assert!(!linked.exists());
    assert!(porcelain(&bare).contains("bare"));
    assert!(!porcelain(&bare).contains(linked.to_str().expect("path")));
    assert_eq!(checkout(&s.system, &remove).expect("repeat").changes, 0);
    assert_eq!(git(&bare, &["rev-parse", "--is-bare-repository"]), "true");
}

#[test]
fn worktree_replay_refuses_a_missing_tree_and_removal_refuses_another_checkout() {
    let s = scratch();
    let (tree, _, second) = work(&s);
    let linked = s.at("linked");
    let add = json!({"worktree": linked, "add": {"repository": tree, "start": second}});
    assert_eq!(checkout(&s.system, &add).expect("added").changes, 1);
    std::fs::remove_dir_all(&linked).expect("drop the tree");
    let stale = porcelain(&tree);
    assert_eq!(
        code(checkout(&s.system, &add)),
        "git.checkout_refused",
        "a missing tree is not a successful replay"
    );
    assert!(!linked.exists());
    assert_eq!(porcelain(&tree), stale);
    std::fs::create_dir(&linked).expect("foreign");
    git(&linked, &["init", "--quiet"]);
    std::fs::write(linked.join("keep.txt"), "stay\n").expect("file");
    git(&linked, &["add", "keep.txt"]);
    git(&linked, &["commit", "--quiet", "-m", "keep"]);
    let foreign = git(&linked, &["rev-parse", "HEAD"]);
    let occupied = porcelain(&tree);
    assert_eq!(
        code(checkout(
            &s.system,
            &json!({"worktree": linked, "add": {"repository": tree, "start": second, "checkout": true}})
        )),
        "git.checkout_refused"
    );
    assert_eq!(
        std::fs::read_to_string(linked.join("keep.txt")).expect("kept"),
        "stay\n"
    );
    assert_eq!(git(&linked, &["rev-parse", "HEAD"]), foreign);
    assert_eq!(
        code(checkout(
            &s.system,
            &json!({"worktree": linked, "remove": true, "repository": tree, "destructive": true})
        )),
        "git.checkout_refused"
    );
    assert_eq!(
        std::fs::read_to_string(linked.join("keep.txt")).expect("kept"),
        "stay\n"
    );
    assert_eq!(git(&linked, &["rev-parse", "HEAD"]), foreign);
    assert_eq!(porcelain(&tree), occupied);
    assert_eq!(git(&tree, &["rev-parse", "HEAD"]), second);
}

#[test]
fn worktree_add_refused_by_a_submodule_drops_only_its_registration() {
    let s = scratch();
    let (tree, _, second) = work(&s);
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
    git(
        &tree,
        &[
            "update-index",
            "--add",
            "--cacheinfo",
            &format!("160000,{second},sub"),
        ],
    );
    git(&tree, &["commit", "--quiet", "-m", "sub"]);
    let sub = git(&tree, &["rev-parse", "HEAD"]);
    let before = porcelain(&tree);
    let registered = registrations(&tree);
    let linked = s.at("linked");
    assert_eq!(
        code(checkout(
            &s.system,
            &json!({"worktree": linked, "add": {"repository": tree, "start": sub, "checkout": true}})
        )),
        "git.checkout_refused"
    );
    assert!(!linked.exists(), "the refused registration is gone");
    assert_eq!(porcelain(&tree), before);
    assert_eq!(
        registrations(&tree),
        registered,
        "the registration this order created is removed, and the sibling stays"
    );
    assert!(registrations(&tree)
        .iter()
        .all(|(_, gitdir)| { gitdir.trim() != linked.join(".git").to_str().expect("path") }));
    assert!(sibling.exists());
    assert_eq!(git(&tree, &["rev-parse", "refs/heads/sibling"]), second);
}

/// Each linked registration as its directory name and the `gitdir` file that names its work tree.
fn registrations(repository: &Path) -> Vec<(String, String)> {
    let mut listed = Vec::new();
    let Ok(read) = std::fs::read_dir(repository.join(".git/worktrees")) else {
        return listed;
    };
    for entry in read {
        let entry = entry.expect("entry");
        let gitdir =
            std::fs::read_to_string(entry.path().join("gitdir")).unwrap_or_else(|_| String::new());
        listed.push((entry.file_name().to_string_lossy().into_owned(), gitdir));
    }
    listed.sort();
    listed
}

#[test]
fn replay_population_and_removal_require_the_owners_administrative_directory() {
    let s = scratch();
    let (tree, _, second) = work(&s);
    let linked = s.at("linked");
    let add = json!({"worktree": linked, "add": {"repository": tree, "start": second}});
    assert_eq!(checkout(&s.system, &add).expect("added").changes, 1);
    let admin = std::path::PathBuf::from(git(&linked, &["rev-parse", "--absolute-git-dir"]));
    let owner_gitdir = std::fs::read_to_string(admin.join("gitdir")).expect("gitdir");
    let forged = s.at("forged");
    std::fs::create_dir(&forged).expect("forged");
    let common = git(
        &tree,
        &["rev-parse", "--path-format=absolute", "--git-common-dir"],
    );
    std::fs::write(forged.join("commondir"), format!("{common}\n")).expect("commondir");
    std::fs::write(forged.join("gitdir"), &owner_gitdir).expect("backlink");
    std::fs::write(
        forged.join("HEAD"),
        std::fs::read(admin.join("HEAD")).expect("head"),
    )
    .expect("head");
    std::fs::write(
        linked.join(".git"),
        format!("gitdir: {}\n", forged.display()),
    )
    .expect("redirect");
    std::fs::write(linked.join("keep.txt"), "stay\n").expect("marker");
    assert_ne!(
        git(&linked, &["rev-parse", "--absolute-git-dir"]),
        admin.display().to_string(),
        "the live gitdir is not the owner's registration"
    );
    let occupied = porcelain(&tree);
    assert_eq!(
        code(checkout(&s.system, &add)),
        "git.checkout_refused",
        "replay"
    );
    assert_eq!(
        code(checkout(
            &s.system,
            &json!({"worktree": linked, "add": {"repository": tree, "start": second, "checkout": true}})
        )),
        "git.checkout_refused",
        "population"
    );
    assert!(
        !linked.join("a.txt").exists(),
        "a different administrative directory is not checked out"
    );
    assert_eq!(
        code(checkout(
            &s.system,
            &json!({"worktree": linked, "remove": true, "repository": tree, "destructive": true})
        )),
        "git.checkout_refused",
        "removal"
    );
    assert_eq!(
        std::fs::read_to_string(linked.join("keep.txt")).expect("kept"),
        "stay\n"
    );
    assert_eq!(
        git(&linked, &["rev-parse", "--absolute-git-dir"]),
        forged.display().to_string()
    );
    assert_eq!(
        std::fs::read_to_string(admin.join("gitdir")).expect("owner"),
        owner_gitdir,
        "the owner's registration stays"
    );
    assert_eq!(porcelain(&tree), occupied);
    std::fs::write(
        linked.join(".git"),
        format!("gitdir: {}\n", admin.display()),
    )
    .expect("restore");
    assert_eq!(checkout(&s.system, &add).expect("replay").changes, 0);
    assert_eq!(
        checkout(
            &s.system,
            &json!({"worktree": linked, "remove": true, "repository": tree, "destructive": true})
        )
        .expect("removed")
        .changes,
        1
    );
    assert!(!linked.exists());
    assert!(
        !admin.exists(),
        "removal drops the owner's administrative directory"
    );
}

#[test]
fn a_failed_rollback_returns_the_removal_and_keeps_the_new_registration() {
    let s = scratch();
    let (tree, _, second) = work(&s);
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
    git(
        &tree,
        &[
            "update-index",
            "--add",
            "--cacheinfo",
            &format!("160000,{second},sub"),
        ],
    );
    git(&tree, &["commit", "--quiet", "-m", "sub"]);
    let sub = git(&tree, &["rev-parse", "HEAD"]);
    let before = registrations(&tree);
    let mut system = s.system.clone();
    system.script = Some(Script {
        rules: vec![(
            "worktree remove".to_owned(),
            Some(1),
            String::new(),
            "cannot remove".to_owned(),
        )],
        real: Some(Vec::new()),
        ..Script::default()
    });
    let linked = s.at("linked");
    let error = checkout(
        &system,
        &json!({"worktree": linked, "add": {"repository": tree, "start": sub, "checkout": true}}),
    )
    .expect_err("rollback");
    assert_eq!(error.code, "git.checkout_failed");
    assert!(
        error.detail.contains("cannot remove"),
        "the rollback failure is returned, not only the checkout refusal: {}",
        error.detail
    );
    let after = registrations(&tree);
    let created = after
        .iter()
        .filter(|entry| !before.contains(entry))
        .collect::<Vec<_>>();
    assert_eq!(created.len(), 1, "{after:?}");
    assert_eq!(
        created[0].1.trim(),
        linked.join(".git").to_str().expect("path"),
        "the registration left behind is the one this order created"
    );
    assert!(linked.join(".git").is_file(), "the new work tree stays");
    assert!(
        before.iter().all(|entry| after.contains(entry)),
        "older registrations stay"
    );
}

/// An owner with one older linked work tree, its commit, and the registrations from before the order.
fn owner_with_sibling(s: &Scratch) -> (PathBuf, String, Vec<(String, String)>) {
    let (tree, _, second) = work(s);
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
    let registered = registrations(&tree);
    (tree, second, registered)
}

fn saw_worktree_add(system: &NodeSystem) -> bool {
    system
        .script
        .as_ref()
        .expect("script")
        .calls
        .lock()
        .expect("calls")
        .iter()
        .any(|argv| {
            argv.windows(2)
                .any(|pair| pair[0] == "worktree" && pair[1] == "add")
        })
}

#[test]
fn a_failed_read_after_add_removes_only_the_new_registration() {
    let s = scratch();
    let (tree, second, before) = owner_with_sibling(&s);
    let mut system = s.system.clone();
    system.script = Some(Script {
        once: std::sync::Arc::new(std::sync::Mutex::new(vec![Once {
            needle: "worktree list".to_owned(),
            skip: 1,
            code: Some(1),
            stdout: String::new(),
            stderr: "cannot list".to_owned(),
            used: false,
        }])),
        real: Some(Vec::new()),
        ..Script::default()
    });
    let linked = s.at("linked");
    let error = checkout(
        &system,
        &json!({"worktree": linked, "add": {"repository": tree, "start": second}}),
    )
    .expect_err("read");
    assert!(saw_worktree_add(&system), "git created the registration");
    assert_eq!(error.code, "git.checkout_failed");
    assert!(error.detail.contains("cannot list"), "{}", error.detail);
    assert!(
        !error.detail.contains("could not safely finish"),
        "{}",
        error.detail
    );
    assert!(!linked.exists(), "the new registration is gone");
    assert_eq!(registrations(&tree), before, "older registrations stay");
    assert_eq!(git(&tree, &["rev-parse", "refs/heads/sibling"]), second);
}

#[test]
fn an_unidentified_post_add_registration_is_removed_and_older_ones_stay() {
    let s = scratch();
    let (tree, second, before) = owner_with_sibling(&s);
    let real = s.at("real");
    std::fs::create_dir(&real).expect("real");
    std::os::unix::fs::symlink(&real, s.at("via")).expect("via");
    // Git records the resolved path, so the owner's list does not name the order's path.
    let linked = s.at("via").join("linked");
    let error = checkout(
        &s.system,
        &json!({"worktree": linked, "add": {"repository": tree, "start": second}}),
    )
    .expect_err("identity");
    assert_eq!(error.code, "git.checkout_failed");
    assert_eq!(
        error.detail,
        "the registration this order created cannot be read"
    );
    assert!(!linked.exists(), "the new registration is gone");
    assert!(!real.join("linked").exists(), "the resolved path is gone");
    assert_eq!(registrations(&tree), before, "older registrations stay");
    assert_eq!(git(&tree, &["rev-parse", "refs/heads/sibling"]), second);
}

#[test]
fn a_post_add_recovery_that_cannot_finish_is_reported() {
    let s = scratch();
    let (tree, second, before) = owner_with_sibling(&s);
    let real = s.at("real");
    std::fs::create_dir(&real).expect("real");
    std::os::unix::fs::symlink(&real, s.at("via")).expect("via");
    let linked = s.at("via").join("linked");
    let mut system = s.system;
    system.script = Some(Script {
        rules: vec![(
            "worktree remove".to_owned(),
            Some(1),
            String::new(),
            "cannot remove".to_owned(),
        )],
        real: Some(Vec::new()),
        ..Script::default()
    });
    let error = checkout(
        &system,
        &json!({"worktree": linked, "add": {"repository": tree, "start": second}}),
    )
    .expect_err("recovery");
    assert_eq!(error.code, "git.checkout_failed");
    assert!(
        error.detail.contains("could not safely finish"),
        "{}",
        error.detail
    );
    assert!(error.detail.contains("cannot remove"), "{}", error.detail);
    assert!(!error.detail.contains("was removed"), "{}", error.detail);
    let after = registrations(&tree);
    let created = after
        .iter()
        .filter(|entry| !before.contains(entry))
        .collect::<Vec<_>>();
    assert_eq!(created.len(), 1, "{after:?}");
    assert_eq!(
        created[0].1.trim(),
        real.join("linked").join(".git").to_str().expect("path"),
        "the registration left behind is the one this order created"
    );
    assert!(
        before.iter().all(|entry| after.contains(entry)),
        "older registrations stay"
    );
    assert_eq!(git(&tree, &["rev-parse", "refs/heads/sibling"]), second);
}

#[test]
fn config_file_removes_every_recovery_value_and_replays() {
    let s = scratch();
    let file = s.at("repo.config");
    std::fs::write(
        &file,
        "[core]\n\tworktree = /tmp/one\n\tworktree = /tmp/two\n\tbare\n[user]\n\tname = Kept\n",
    )
    .expect("file");
    let worktree = json!({"scope": "file", "file": file, "key": "core.worktree", "state": "absent", "values": []});
    let removed = config_ensure(&s.system, &worktree).expect("worktree");
    assert_eq!(removed.changes, 1);
    assert_eq!(removed.values, Vec::<String>::new());
    let listed = std::fs::read_to_string(&file).expect("file");
    assert!(!listed.contains("worktree"));
    assert!(listed.contains("Kept"));
    assert!(listed.contains("bare"));
    assert_eq!(
        config_ensure(&s.system, &worktree).expect("replay").changes,
        0
    );
    let bare = json!({"scope": "file", "file": file, "key": "core.bare", "state": "absent"});
    let cleared = config_ensure(&s.system, &bare).expect("bare");
    assert_eq!(cleared.changes, 1);
    assert_eq!(cleared.values, Vec::<String>::new());
    let listed = std::fs::read_to_string(&file).expect("file");
    assert!(!listed.contains("bare"));
    assert!(listed.contains("Kept"));
    assert_eq!(config_ensure(&s.system, &bare).expect("replay").changes, 0);
    assert!(std::fs::read_to_string(&file)
        .expect("file")
        .contains("Kept"));
    assert_eq!(
        code(config_ensure(
            &s.system,
            &json!({"scope": "file", "file": file, "key": "user.name", "state": "absent", "values": []})
        )),
        "git.input_invalid"
    );
    assert!(std::fs::read_to_string(&file)
        .expect("file")
        .contains("Kept"));
}

#[test]
fn config_file_removes_a_value_beside_a_valueless_flag() {
    let s = scratch();
    let file = s.at("repo.config");
    std::fs::write(
        &file,
        "[status]\n\tshowUntrackedFiles\n[user]\n\tname = Kept\n",
    )
    .expect("file");
    let order = json!({"scope": "file", "file": file, "key": "user.name", "state": "absent", "values": ["Kept"]});
    let removed = config_ensure(&s.system, &order).expect("removed");
    assert_eq!(removed.changes, 1);
    assert_eq!(removed.values, Vec::<String>::new());
    let listed = std::fs::read_to_string(&file).expect("file");
    assert!(listed.contains("showUntrackedFiles"));
    assert!(!listed.contains("Kept"));
    assert_eq!(config_ensure(&s.system, &order).expect("replay").changes, 0);
    assert!(std::fs::read_to_string(&file)
        .expect("file")
        .contains("showUntrackedFiles"));
}

#[test]
fn config_file_refuses_a_link_before_treating_the_file_as_missing() {
    let s = scratch();
    let order = |file: &Path| json!({"scope": "file", "file": file, "key": "user.name", "state": "absent", "values": ["Kept"]});
    let dangling = s.at("dangling.config");
    std::os::unix::fs::symlink(s.at("missing-target.config"), &dangling).expect("dangling");
    assert_eq!(
        code(config_ensure(&s.system, &order(&dangling))),
        "git.config_link"
    );
    let looped = s.at("loop.config");
    std::os::unix::fs::symlink(&looped, &looped).expect("loop");
    assert_eq!(
        code(config_ensure(&s.system, &order(&looped))),
        "git.config_link"
    );
    let real = s.at("real");
    std::fs::create_dir(&real).expect("dir");
    let linked = s.at("linkdir");
    std::os::unix::fs::symlink(&real, &linked).expect("ancestor");
    let missing = linked.join("absent.config");
    assert_eq!(
        code(config_ensure(&s.system, &order(&missing))),
        "git.config_link"
    );
    let absent = s.at("absent.config");
    let done = config_ensure(&s.system, &order(&absent)).expect("missing");
    assert_eq!(done.changes, 0);
    assert_eq!(done.values, Vec::<String>::new());
}
