//! The executor's self-protection: no Node file order acts on its own configuration folder, where the link policy lives, or on
//! anything under it, as spelled or through a link, and each family refuses before any change.

use super::*;

const POLICY: &[u8] = b"/etc/ssl/certs/*.pem\n";

/// A scratch root whose executor keeps its configuration in `/etc/exec`, with the link policy in it, and two links into it.
fn guarded() -> Fake {
    let mut fake = Fake::new();
    fake.own = Some("/etc/exec");
    fake.write("/etc/exec/link-destinations", POLICY);
    fs::create_dir_all(fake.path("/srv")).expect("srv");
    std::os::unix::fs::symlink(fake.path("/etc/exec"), fake.path("/srv/alias")).expect("a folder link");
    std::os::unix::fs::symlink(fake.path("/etc/exec/link-destinations"), fake.path("/srv/policy")).expect("a file link");
    std::os::unix::fs::symlink(fake.path("/etc/exec/new"), fake.path("/srv/dangling")).expect("a dangling link");
    fake
}

/// The folder as it was: the policy's bytes and mode, and no other entry.
fn untouched(fake: &Fake) {
    assert_eq!(fake.read("/etc/exec/link-destinations"), POLICY);
    let names: Vec<_> = fs::read_dir(fake.path("/etc/exec")).expect("the folder").map(|entry| entry.expect("entry").file_name()).collect();
    assert_eq!(names, ["link-destinations"]);
    assert!(fake.ran.borrow().is_empty(), "no program ran");
}

fn refused(result: Result<impl std::fmt::Debug, Failure>, what: &str) {
    assert_eq!(result.expect_err(what).code, "host.own_config", "{what}");
}

#[test]
fn file_ensure_refuses_every_state_on_the_executor_configuration_before_any_change() {
    let mut fake = guarded();
    let content = fake.put(b"/etc/sudoers.d/*\n");
    for path in ["/etc/exec/link-destinations", "/etc/exec/new", "/srv/alias/link-destinations", "/srv/policy", "/srv/dangling"] {
        refused(file_ensure(&fake, &json!({"state": "file", "path": path, "content": content, "owner": owner()})), path);
        refused(file_ensure(&fake, &json!({"state": "link", "path": path, "target": "/tmp/x", "user": "u", "group": "g"})), path);
        refused(file_ensure(&fake, &json!({"state": "absent", "path": path})), path);
    }
    for path in ["/etc/exec", "/etc/exec/sub", "/srv/alias"] {
        refused(file_ensure(&fake, &json!({"state": "directory", "path": path, "owner": owner()})), path);
    }
    // A recursive removal of a folder that holds it.
    refused(file_ensure(&fake, &json!({"state": "absent", "path": "/etc", "recursive": true})), "/etc");
    untouched(&fake);
    // A neighbour whose name only starts the same is no part of it.
    assert_eq!(file_ensure(&fake, &json!({"state": "file", "path": "/etc/exec-other", "content": content, "owner": owner()})), Ok(1));
}

#[test]
fn file_line_ensure_refuses_the_executor_configuration() {
    let fake = guarded();
    for path in ["/etc/exec/link-destinations", "/srv/policy", "/srv/alias/link-destinations"] {
        refused(line_ensure(&fake, &json!({"path": path, "state": "present", "line": "/etc/sudoers.d/*"})), path);
    }
    untouched(&fake);
}

#[test]
fn json_and_dotenv_ensure_refuse_the_executor_configuration() {
    let fake = guarded();
    for path in ["/etc/exec/link-destinations", "/srv/policy"] {
        refused(json_ensure(&fake, &json!({"path": path, "owner": owner(), "keys": [{"pointer": "/a", "state": "present", "value": 1}]})), path);
        refused(dotenv_ensure(&fake, &json!({"path": path, "user": "u", "values": [{"key": "A", "value": "1"}]})), path);
    }
    untouched(&fake);
}

#[test]
fn config_apply_refuses_a_file_a_lock_or_a_record_folder_in_the_executor_configuration() {
    let mut fake = guarded();
    lock_folder(&fake);
    let content = fake.put(b"x\n");
    let file = |path: &str| json!({"path": path, "content": content.clone(), "from_sha256": null, "owner": owner()});
    for (lock, recovery, files) in [
        ("/tmp-lock/given.lock", "/recovery", vec![file("/etc/exec/link-destinations")]),
        ("/tmp-lock/given.lock", "/recovery", vec![file("/srv/conf"), file("/srv/alias/other")]),
        ("/etc/exec/lock", "/recovery", vec![file("/srv/conf")]),
        ("/tmp-lock/given.lock", "/etc/exec/records", vec![file("/srv/conf")]),
    ] {
        refused(config_apply(&fake, &json!({"lock": lock, "recovery_dir": recovery, "files": files})), lock);
    }
    untouched(&fake);
    assert!(!fake.path("/srv/conf").exists(), "no other file of the order is written");
}

#[test]
fn posix_acl_ensure_refuses_the_executor_configuration_and_a_tree_that_holds_it() {
    let fake = guarded();
    refused(acl_ensure(&fake, &json!({"path": "/etc/exec/link-destinations", "user": "web", "perms": "rw-"})), "the policy");
    refused(acl_ensure(&fake, &json!({"path": "/srv/policy", "user": "web", "perms": "rw-"})), "through a link");
    refused(acl_ensure(&fake, &json!({"path": "/etc", "user": "web", "perms": "rwX", "scope": "tree"})), "a tree that holds it");
    untouched(&fake);
}
