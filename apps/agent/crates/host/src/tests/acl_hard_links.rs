//! `posix.acl.ensure` with `hard_links: change`: the tree walk changes a plain file of more than one name as `setfacl -R -m`
//! does, also where another name lies outside the tree.

use super::*;

/// `app_tree` with `/srv/app/a/twin`, a second name of `top.txt` in the tree, `/srv/app/shared`, a name of
/// `/outside/shared`, and `/srv/app/zz`, the last path the walk meets.
fn linked_tree(fake: &Fake) -> Vec<&'static str> {
    let mut paths = app_tree(fake);
    fs::hard_link(fake.path("/srv/app/top.txt"), fake.path("/srv/app/a/twin")).expect("twin");
    fs::create_dir_all(fake.path("/outside")).expect("outside");
    fs::write(fake.path("/outside/shared"), "s").expect("shared");
    fs::hard_link(fake.path("/outside/shared"), fake.path("/srv/app/shared")).expect("hard link");
    fs::write(fake.path("/srv/app/zz"), "z").expect("last");
    paths.extend(["/srv/app/a/twin", "/srv/app/shared", "/outside/shared", "/srv/app/zz"]);
    paths
}

fn order(extra: &serde_json::Value) -> serde_json::Value {
    let mut input = json!({"path": "/srv/app", "user": "web", "perms": "r-X", "scope": "tree"});
    input.as_object_mut().expect("object").extend(extra.as_object().expect("object").clone());
    input
}

#[test]
fn acl_ensure_tree_skips_hard_links_by_default_and_with_skip_alike() {
    let skipped = |path: &str| Skipped { path: path.to_owned(), reason: Reason::HardLink };
    let mut answers = Vec::new();
    for extra in [json!({}), json!({"hard_links": "skip"})] {
        let fake = Fake::new();
        linked_tree(&fake);
        let held = acl_ensure(&fake, &order(&extra)).expect("applied");
        assert_eq!(held, Acl { tree: true, changes: 6, skipped_hard_links: 3, skipped: vec![skipped("/srv/app/a/twin"), skipped("/srv/app/shared"), skipped("/srv/app/top.txt")], ..Acl::default() }, "{extra}");
        for path in ["/srv/app/a/twin", "/srv/app/top.txt", "/srv/app/shared", "/outside/shared"] {
            assert!(listed(&fake, path, acl::ACCESS).is_none(), "{path}");
        }
        answers.push(serde_json::to_string(&held).expect("json"));
    }
    assert_eq!(answers[0], answers[1], "an explicit skip answers the bytes an absent input does");
}

#[test]
fn acl_ensure_tree_changes_hard_linked_files_as_setfacl_r_does() {
    let fake = Fake::new();
    let paths = linked_tree(&fake);
    let input = order(&json!({"hard_links": "change"}));
    // Six paths of one name, the inode of `top.txt` and `a/twin` once, and the inode `/outside/shared` shares.
    assert_eq!(acl_ensure(&fake, &input), Ok(Acl { tree: true, changes: 8, ..Acl::default() }));
    assert_eq!(fake.sets.get(), 8, "one write per inode");
    for path in &paths {
        let search = ["/srv/app", "/srv/app/a", "/srv/app/a/b", "/srv/app/a/run.sh"].contains(path);
        assert_eq!(listed(&fake, path, acl::ACCESS).expect("acl")[1], (2, WEB, if search { 5 } else { 4 }), "{path}");
    }
    // The list belongs to the file, so the name outside the tree holds the entry too, as after `setfacl -R -m`.
    assert_eq!(listed(&fake, "/outside/shared", acl::ACCESS), listed(&fake, "/srv/app/shared", acl::ACCESS));
    assert!(listed(&fake, "/outside", acl::ACCESS).is_none(), "the folder outside stays");
    assert_eq!(acl_ensure(&fake, &input), Ok(Acl { tree: true, changes: 0, ..Acl::default() }), "a repeat changes nothing");
    let output: serde_json::Value = serde_json::from_str(&serde_json::to_string(&acl_ensure(&fake, &input).expect("applied")).expect("json")).expect("parse");
    assert_eq!(output["skipped_hard_links"], json!(0));
}

#[test]
fn acl_ensure_tree_changes_an_inode_met_under_two_names_once_by_every_mask_rule() {
    for mask in ["widen", "keep", "recalculate"] {
        let fake = Fake::new();
        linked_tree(&fake);
        put(&fake, "/srv/app/top.txt", acl::ACCESS, &[(1, NONE, 6), (2, OTHER_USER, 6), (4, NONE, 4), (0x10, NONE, 4), (0x20, NONE, 4)]);
        let input = order(&json!({"hard_links": "change", "mask": mask}));
        assert_eq!(changes(acl_ensure(&fake, &input)), 8, "{mask}");
        // `a/twin` comes first in the walk and changes the inode; `top.txt` reads the entry as held and writes nothing,
        // where `setfacl -R -m` sets the same list a second time.
        assert_eq!(fake.sets.get(), 8, "{mask}: the second name writes nothing");
        assert_eq!(listed(&fake, "/srv/app/top.txt", acl::ACCESS), listed(&fake, "/srv/app/a/twin", acl::ACCESS), "{mask}");
        assert_eq!(listed(&fake, "/srv/app/top.txt", acl::ACCESS).expect("acl")[1], (2, WEB, 4), "{mask}");
        assert_eq!(changes(acl_ensure(&fake, &input)), 0, "{mask}");
    }
}

#[test]
fn acl_ensure_tree_still_leaves_hard_linked_fifos_and_foreign_files() {
    let fake = Fake::new();
    linked_tree(&fake);
    fs::create_dir_all(fake.path("/outside")).expect("outside");
    assert!(std::process::Command::new("mkfifo").arg(fake.path("/outside/fifo")).status().expect("mkfifo").success());
    fs::hard_link(fake.path("/outside/fifo"), fake.path("/srv/app/fifo")).expect("hard-linked fifo");
    let held = acl_ensure(&fake, &order(&json!({"hard_links": "change", "walk": {"special_files": true}}))).expect("applied");
    // Only a plain file changes: a FIFO, socket or device of more than one name is left as before.
    assert_eq!((held.changes, held.skipped_hard_links), (8, 1));
    assert_eq!(held.skipped, vec![Skipped { path: "/srv/app/fifo".to_owned(), reason: Reason::HardLink }]);
    let held = acl_ensure(&fake, &order(&json!({"hard_links": "change"}))).expect("applied");
    assert_eq!((held.changes, held.skipped_hard_links, held.skipped_special_files), (0, 0, 1));
    // An owner guard leaves a hard-linked file of another owner, as `setfacl` run as that owner fails on it.
    let fake = Fake::new();
    linked_tree(&fake);
    reachable_root(&fake);
    let held = acl_ensure(&fake, &order(&json!({"hard_links": "change", "owner": "other"}))).expect("applied");
    assert_eq!((held.changes, held.skipped_foreign_owner, held.skipped_hard_links), (0, 9, 0));
}

#[test]
fn acl_ensure_refuses_hard_links_outside_the_tree_scope_and_unknown_values() {
    let fake = Fake::new();
    linked_tree(&fake);
    for hard_links in ["change", "skip"] {
        let input = json!({"path": "/srv/app", "user": "web", "perms": "r-X", "hard_links": hard_links});
        assert_eq!(acl_ensure(&fake, &input).expect_err("tree only").code, "host.input_invalid", "{hard_links}");
    }
    for bad in [json!("follow"), json!(true), json!("Change"), json!({"change": true})] {
        assert_eq!(acl_ensure(&fake, &order(&json!({"hard_links": bad}))).expect_err("unknown").code, "host.input_invalid", "{bad}");
    }
    assert!(listed(&fake, "/srv/app", acl::ACCESS).is_none(), "nothing changes before the input is admitted");
}

#[test]
fn acl_ensure_tree_puts_a_changed_hard_linked_file_back_when_the_walk_fails() {
    let fake = Fake::new();
    let paths = linked_tree(&fake);
    let before = snapshot(&fake, &paths);
    let input = order(&json!({"hard_links": "change"}));
    // The walk writes `/srv/app`, `a`, `a/b`, `a/b/file`, `a/run.sh`, `a/twin` and `shared`, then fails on `zz`.
    fake.fail_set.set(Some(8));
    let failure = acl_ensure(&fake, &input).expect_err("write");
    assert_eq!(failure.code, "acl.ensure_failed");
    assert!(failure.detail.contains("/srv/app/zz"), "{}", failure.detail);
    assert_eq!(snapshot(&fake, &paths), before, "every changed path is put back, the name outside the tree included");
    fake.fail_set.set(None);
    fake.sets.set(0);
    fake.fail_read_after.set(Some(7));
    assert!(acl_ensure(&fake, &input).expect_err("read-back").detail.contains("/srv/app/shared"));
    assert_eq!(snapshot(&fake, &paths), before, "a failed read-back of the shared inode leaves no write behind");
    fake.fail_read_after.set(None);
    assert_eq!(changes(acl_ensure(&fake, &input)), 8);
}

/// Runs [`mounts_in_a_namespace`] as root of a new user and mount namespace, where a bind mount needs no privilege.
#[test]
fn acl_ensure_tree_changing_hard_links_still_leaves_mounts() {
    let held = std::process::Command::new("unshare")
        .args(["--user", "--map-root-user", "--mount", "--"])
        .arg(std::env::current_exe().expect("the test binary"))
        .args(["--exact", "tests::acl_hard_links::mounts_in_a_namespace", "--ignored", "--nocapture", "--test-threads=1"])
        .output()
        .expect("unshare");
    let (out, err) = (String::from_utf8_lossy(&held.stdout), String::from_utf8_lossy(&held.stderr));
    assert!(held.status.success(), "{out}{err}");
    assert!(out.contains("1 passed"), "{out}{err}");
    assert!(out.contains("bind mounts made"), "the namespace could make no bind mount: {out}{err}");
}

/// A folder and a hard-linked file bind-mounted into the tree are left as mounts, with and without `hard_links: change`.
#[test]
#[ignore = "runs inside the namespace that acl_ensure_tree_changing_hard_links_still_leaves_mounts makes"]
fn mounts_in_a_namespace() {
    let fake = Fake::new();
    app_tree(&fake);
    fs::create_dir_all(fake.path("/elsewhere/inner")).expect("elsewhere");
    fs::write(fake.path("/elsewhere/inner/file"), "e").expect("file");
    fs::create_dir(fake.path("/srv/app/mnt")).expect("mount point");
    fs::create_dir_all(fake.path("/outside")).expect("outside");
    fs::write(fake.path("/outside/bound"), "b").expect("bound");
    fs::hard_link(fake.path("/outside/bound"), fake.path("/outside/bound-twin")).expect("second name");
    fs::write(fake.path("/srv/app/bound"), "").expect("file mount point");
    let bind = |source: &str, point: &str| assert!(std::process::Command::new("mount").arg("--bind").arg(fake.path(source)).arg(fake.path(point)).status().expect("mount").success(), "{point}");
    bind("/elsewhere", "/srv/app/mnt");
    bind("/outside/bound", "/srv/app/bound");
    println!("bind mounts made");
    let outside = ["/elsewhere", "/elsewhere/inner", "/elsewhere/inner/file", "/outside/bound"];
    let before = snapshot(&fake, &outside);
    // The namespace maps the test's own user alone, so the entry is for that user.
    let input = json!({"path": "/srv/app", "user": "app", "perms": "r-X", "scope": "tree"});
    let mounts = |path: &str| Skipped { path: path.to_owned(), reason: Reason::Mount };
    // Without the option the bind-mounted file, which has two names, is a hard link first.
    let held = acl_ensure(&fake, &input).expect("applied");
    assert_eq!((held.changes, held.skipped_mounts, held.skipped_hard_links), (6, 1, 1));
    assert_eq!(held.skipped, vec![Skipped { path: "/srv/app/bound".to_owned(), reason: Reason::HardLink }, mounts("/srv/app/mnt")]);
    let mut input = input;
    input["hard_links"] = json!("change");
    let held = acl_ensure(&fake, &input).expect("applied");
    assert_eq!((held.changes, held.skipped_mounts, held.skipped_hard_links), (0, 2, 0));
    assert_eq!(held.skipped, vec![mounts("/srv/app/bound"), mounts("/srv/app/mnt")]);
    assert_eq!(snapshot(&fake, &outside), before, "nothing on a mount changes");
    for point in ["/srv/app/bound", "/srv/app/mnt"] {
        assert!(std::process::Command::new("umount").arg(fake.path(point)).status().expect("umount").success(), "{point}");
    }
}
