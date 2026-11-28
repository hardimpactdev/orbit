use std::fs;
use std::os::unix::fs::{FileTypeExt as _, MetadataExt as _, PermissionsExt as _};
use std::path::Path;

use serde_json::json;

use super::*;

/// What a test does to the scratch root while a replacement is staged: the first `set_xattr` is on the new file.
type Staging = Box<dyn FnOnce(&Path)>;

/// A change to the scratch root, by name.
type Change = (&'static str, fn(&Path));

/// A scratch root and nothing else: `file.line.ensure` runs no command and reads no blob, so each would fail.
struct Root(tempfile::TempDir, std::cell::RefCell<Option<Staging>>);

impl System for Root {
    fn root(&self) -> &Path {
        self.0.path()
    }

    fn set_xattr(&self, fd: std::os::fd::BorrowedFd<'_>, name: &str, value: Option<&[u8]>) -> std::io::Result<()> {
        if let Some(staging) = self.1.borrow_mut().take() {
            staging(self.0.path());
        }
        crate::acl::write_xattr(fd, name, value)
    }

    fn run(&self, _: u32, argv: &[String]) -> Result<String, String> {
        Err(format!("file.line.ensure ran {argv:?}"))
    }

    fn status(&self, _: u32, argv: &[String]) -> Result<(Option<i32>, Vec<u8>), String> {
        Err(format!("file.line.ensure ran {argv:?}"))
    }

    fn change(&self, _: u32, argv: &[String]) -> Result<String, String> {
        Err(format!("file.line.ensure ran {argv:?}"))
    }

    fn run_clean(&self, _: std::time::Duration, argv: &[String]) -> Result<String, String> {
        Err(format!("file.line.ensure ran {argv:?}"))
    }

    fn blob(&self, sha256: &str) -> Result<Vec<u8>, String> {
        Err(format!("file.line.ensure read blob {sha256}"))
    }
}

const HOSTS: &str = "127.0.0.1\tlocalhost\n  ::1   localhost ip6-localhost\n\n# The following lines are desirable for IPv6\n127.0.1.1 old-name\nff02::1 ip6-allnodes";
const NSSWITCH: &str = "# /etc/nsswitch.conf\npasswd:         files systemd\ngroup:          files systemd\nhosts:          files dns\nnetworks:       files\n";

fn root(path: &str, content: &str) -> Root {
    let root = Root(tempfile::tempdir().expect("a scratch root"), std::cell::RefCell::default());
    let dest = root.path(path);
    fs::create_dir_all(dest.parent().expect("a parent")).expect("parent");
    fs::write(&dest, content).expect("write");
    fs::set_permissions(&dest, fs::Permissions::from_mode(0o640)).expect("mode");
    root
}

fn text(root: &Root, path: &str) -> String {
    String::from_utf8(fs::read(root.path(path)).expect("read")).expect("utf-8")
}

/// The run, then its repeat, which must change nothing.
fn twice(root: &Root, input: &serde_json::Value) -> u32 {
    let changes = line_ensure(root, input).expect("first run");
    let after = fs::read(root.path(input["path"].as_str().expect("path"))).expect("read");
    assert_eq!(line_ensure(root, input), Ok(0), "a repeat changes nothing");
    assert_eq!(fs::read(root.path(input["path"].as_str().expect("path"))).expect("read"), after, "a repeat writes nothing");
    changes
}

#[test]
fn a_keyed_hosts_line_is_replaced_in_place_and_every_other_byte_stays() {
    let root = root("/etc/hosts", HOSTS);
    let before = fs::metadata(root.path("/etc/hosts")).expect("meta");
    let input = json!({"path": "/etc/hosts", "state": "present", "key": "127.0.1.1", "line": "127.0.1.1\tfix-login.orbit fix-login instance-12"});
    assert_eq!(twice(&root, &input), 1);
    assert_eq!(text(&root, "/etc/hosts"), HOSTS.replace("127.0.1.1 old-name", "127.0.1.1\tfix-login.orbit fix-login instance-12"));
    let after = fs::metadata(root.path("/etc/hosts")).expect("meta");
    assert_eq!((after.uid(), after.gid(), after.mode() & 0o7777), (before.uid(), before.gid(), 0o640), "owner and mode stay");
}

#[test]
fn a_keyed_line_that_is_missing_is_appended_after_a_last_line_without_a_newline() {
    let root = root("/etc/hosts", "127.0.0.1 localhost");
    let input = json!({"path": "/etc/hosts", "state": "present", "key": "127.0.1.1", "line": "127.0.1.1 box"});
    assert_eq!(twice(&root, &input), 1);
    assert_eq!(text(&root, "/etc/hosts"), "127.0.0.1 localhost\n127.0.1.1 box\n");
}

#[test]
fn a_replaced_last_line_keeps_its_missing_newline() {
    let root = root("/etc/hosts", HOSTS);
    let input = json!({"path": "/etc/hosts", "state": "present", "key": "ff02::1", "line": "ff02::1 ip6-allnodes ip6-mcast"});
    assert_eq!(twice(&root, &input), 1);
    assert_eq!(text(&root, "/etc/hosts"), HOSTS.replace("ff02::1 ip6-allnodes", "ff02::1 ip6-allnodes ip6-mcast"));
}

#[test]
fn an_nsswitch_line_changes_alone() {
    let root = root("/etc/nsswitch.conf", NSSWITCH);
    let input = json!({"path": "/etc/nsswitch.conf", "state": "present", "key": "hosts:", "line": "hosts:          files resolve [!UNAVAIL=return] dns"});
    assert_eq!(twice(&root, &input), 1);
    assert_eq!(text(&root, "/etc/nsswitch.conf"), NSSWITCH.replace("hosts:          files dns", "hosts:          files resolve [!UNAVAIL=return] dns"));
}

#[test]
fn an_exact_line_is_appended_once_and_removed_with_every_copy() {
    let root = root("/etc/nsswitch.conf", NSSWITCH);
    let present = json!({"path": "/etc/nsswitch.conf", "state": "present", "line": "sudoers: files"});
    assert_eq!(twice(&root, &present), 1);
    assert_eq!(text(&root, "/etc/nsswitch.conf"), format!("{NSSWITCH}sudoers: files\n"));
    fs::write(root.path("/etc/nsswitch.conf"), format!("sudoers: files\n{NSSWITCH}sudoers: files\n")).expect("two copies");
    let absent = json!({"path": "/etc/nsswitch.conf", "state": "absent", "line": "sudoers: files"});
    assert_eq!(twice(&root, &absent), 1);
    assert_eq!(text(&root, "/etc/nsswitch.conf"), NSSWITCH);
}

#[test]
fn an_absent_key_removes_every_line_it_starts_and_only_those() {
    let root = root("/etc/hosts", "10.0.0.1 a\n10.0.0.10 b\n 10.0.0.1 c\n");
    let input = json!({"path": "/etc/hosts", "state": "absent", "key": "10.0.0.1"});
    assert_eq!(twice(&root, &input), 1);
    assert_eq!(text(&root, "/etc/hosts"), "10.0.0.10 b\n");
}

#[test]
fn a_block_is_appended_replaced_between_its_markers_and_removed() {
    let root = root("/etc/hosts", HOSTS);
    let block = |lines: &[&str]| json!({"path": "/etc/hosts", "state": "present", "block": {"begin": "# BEGIN orbit", "end": "# END orbit", "lines": lines}});
    assert_eq!(twice(&root, &block(&["10.1.0.2 db", "10.1.0.3 cache"])), 1);
    assert_eq!(text(&root, "/etc/hosts"), format!("{HOSTS}\n# BEGIN orbit\n10.1.0.2 db\n10.1.0.3 cache\n# END orbit\n"));
    // A line after the block stays after it.
    let mut held = text(&root, "/etc/hosts");
    held.push_str("10.9.9.9 after");
    fs::write(root.path("/etc/hosts"), &held).expect("a line after");
    assert_eq!(twice(&root, &block(&["10.1.0.4 queue"])), 1);
    assert_eq!(text(&root, "/etc/hosts"), format!("{HOSTS}\n# BEGIN orbit\n10.1.0.4 queue\n# END orbit\n10.9.9.9 after"));
    let absent = json!({"path": "/etc/hosts", "state": "absent", "block": {"begin": "# BEGIN orbit", "end": "# END orbit"}});
    assert_eq!(twice(&root, &absent), 1);
    assert_eq!(text(&root, "/etc/hosts"), format!("{HOSTS}\n10.9.9.9 after"));
}

#[test]
fn a_block_at_the_end_keeps_the_last_byte_it_had() {
    let root = root("/etc/hosts", "a\n# B\nold\n# E");
    let input = json!({"path": "/etc/hosts", "state": "present", "block": {"begin": "# B", "end": "# E", "lines": ["new"]}});
    assert_eq!(twice(&root, &input), 1);
    assert_eq!(text(&root, "/etc/hosts"), "a\n# B\nnew\n# E");
}

#[test]
fn markers_that_do_not_make_one_block_refuse_before_any_write() {
    for held in ["# B\nx\n", "x\n# E\n", "# E\n# B\n", "# B\n# E\n# B\n# E\n", "# B\n# B\n# E\n"] {
        let root = root("/etc/hosts", held);
        for state in ["present", "absent"] {
            let mut input = json!({"path": "/etc/hosts", "state": state, "block": {"begin": "# B", "end": "# E"}});
            if state == "present" {
                input["block"]["lines"] = json!(["y"]);
            }
            assert_eq!(line_ensure(&root, &input).map_err(|failure| failure.code), Err("file.line_ambiguous"), "{held:?} {state}");
            assert_eq!(text(&root, "/etc/hosts"), held, "{held:?} {state}: nothing changes");
        }
    }
}

#[test]
fn two_lines_with_the_key_refuse_a_present_line() {
    let root = root("/etc/hosts", "127.0.1.1 a\n127.0.1.1 b\n");
    let input = json!({"path": "/etc/hosts", "state": "present", "key": "127.0.1.1", "line": "127.0.1.1 c"});
    assert_eq!(line_ensure(&root, &input).map_err(|failure| failure.code), Err("file.line_ambiguous"));
    assert_eq!(text(&root, "/etc/hosts"), "127.0.1.1 a\n127.0.1.1 b\n");
}

#[test]
fn a_link_a_shared_inode_a_folder_and_a_missing_file_refuse() {
    let root = root("/etc/real", "a\n");
    std::os::unix::fs::symlink(root.path("/etc/real"), root.path("/etc/hosts")).expect("link");
    let input = |path: &str| json!({"path": path, "state": "present", "line": "b"});
    assert_eq!(line_ensure(&root, &input("/etc/hosts")).map_err(|failure| failure.code), Err("file.line_link"));
    fs::hard_link(root.path("/etc/real"), root.path("/etc/other")).expect("hard link");
    assert_eq!(line_ensure(&root, &input("/etc/real")).map_err(|failure| failure.code), Err("file.line_shared"));
    assert_eq!(text(&root, "/etc/real"), "a\n", "a shared inode never changes");
    assert_eq!(line_ensure(&root, &input("/etc")).map_err(|failure| failure.code), Err("file.line_not_file"));
    assert_eq!(line_ensure(&root, &input("/etc/none")).map_err(|failure| failure.code), Err("file.line_missing"));
    assert_eq!(line_ensure(&root, &json!({"path": "/etc/none", "state": "absent", "line": "b"})), Ok(0), "a missing file holds no line");
}

#[test]
fn a_guard_digest_refuses_a_changed_file_and_admits_the_result() {
    let root = root("/etc/hosts", "a\n");
    let input = |from: &str| json!({"path": "/etc/hosts", "state": "present", "line": "b", "from_sha256": from});
    assert_eq!(line_ensure(&root, &input(&sha256(b"other"))).map_err(|failure| failure.code), Err("owned_revision_conflict"));
    assert_eq!(text(&root, "/etc/hosts"), "a\n");
    assert_eq!(line_ensure(&root, &input(&sha256(b"a\n"))), Ok(1));
    assert_eq!(line_ensure(&root, &input(&sha256(b"a\n"))), Ok(0), "a file that holds the result answers 0 under its old digest");
}

#[test]
fn input_outside_the_shape_refuses() {
    let root = root("/etc/hosts", "a\n");
    for input in [
        json!({"path": "etc/hosts", "state": "present", "line": "b"}),
        json!({"path": "/etc/hosts", "state": "present", "line": "b\nc"}),
        json!({"path": "/etc/hosts", "state": "present", "line": ""}),
        json!({"path": "/etc/hosts", "state": "present", "key": "x"}),
        json!({"path": "/etc/hosts", "state": "present", "key": "x", "line": "y 1"}),
        json!({"path": "/etc/hosts", "state": "absent", "key": "x", "line": "x 1"}),
        json!({"path": "/etc/hosts", "state": "absent", "key": "x y"}),
        json!({"path": "/etc/hosts", "state": "present", "line": "b", "block": {"begin": "B", "end": "E", "lines": []}}),
        json!({"path": "/etc/hosts", "state": "present", "block": {"begin": "B", "end": "B", "lines": []}}),
        json!({"path": "/etc/hosts", "state": "present", "block": {"begin": "B", "end": "E", "lines": ["E"]}}),
        json!({"path": "/etc/hosts", "state": "present", "block": {"begin": "B", "end": "E"}}),
        json!({"path": "/etc/hosts", "state": "absent", "block": {"begin": "B", "end": "E", "lines": []}}),
        json!({"path": "/etc/hosts", "state": "present", "line": "b", "from_sha256": "nope"}),
        json!({"path": "/etc/hosts", "state": "present", "line": "b", "mode": "0644"}),
        json!({"path": "/etc/hosts", "state": "kept", "line": "b"}),
    ] {
        assert_eq!(line_ensure(&root, &input).map_err(|failure| failure.code), Err("host.input_invalid"), "{input}");
    }
    assert_eq!(text(&root, "/etc/hosts"), "a\n");
}

#[test]
fn bytes_that_are_not_utf8_stay_as_they_are() {
    let root = root("/etc/hosts", "");
    fs::write(root.path("/etc/hosts"), b"\xff\xfe raw\r\nkeep\n").expect("raw");
    let input = json!({"path": "/etc/hosts", "state": "present", "line": "added"});
    assert_eq!(twice(&root, &input), 1);
    assert_eq!(fs::read(root.path("/etc/hosts")).expect("read"), b"\xff\xfe raw\r\nkeep\nadded\n");
}

/// An access or default list in the kernel's version 2 format: owner `rw`, user 65534 `r`, group `r`, mask `r`, other none.
fn named_reader() -> Vec<u8> {
    let entries: [(u16, u16, u32); 5] = [(0x01, 6, u32::MAX), (0x02, 4, 65534), (0x04, 4, u32::MAX), (0x10, 4, u32::MAX), (0x20, 0, u32::MAX)];
    entries.iter().fold(2_u32.to_le_bytes().to_vec(), |mut bytes, (tag, perm, id)| {
        bytes.extend_from_slice(&tag.to_le_bytes());
        bytes.extend_from_slice(&perm.to_le_bytes());
        bytes.extend_from_slice(&id.to_le_bytes());
        bytes
    })
}

fn attribute(path: &Path, name: &str) -> Option<Vec<u8>> {
    let file = fs::File::open(path).expect("open");
    crate::acl::read_xattr(std::os::fd::AsFd::as_fd(&file), name).expect("xattr")
}

fn set_attribute(path: &Path, name: &str, value: &[u8]) {
    let file = fs::File::open(path).expect("open");
    crate::acl::write_xattr(std::os::fd::AsFd::as_fd(&file), name, Some(value)).expect("set xattr");
}

#[test]
fn an_edit_keeps_the_access_list_the_file_had() {
    let root = root("/etc/hosts", "a\n");
    set_attribute(&root.path("/etc/hosts"), crate::acl::ACCESS, &named_reader());
    let mode = fs::metadata(root.path("/etc/hosts")).expect("meta").mode() & 0o7777;
    assert_eq!(twice(&root, &json!({"path": "/etc/hosts", "state": "present", "line": "b"})), 1);
    assert_eq!(text(&root, "/etc/hosts"), "a\nb\n");
    assert_eq!(attribute(&root.path("/etc/hosts"), crate::acl::ACCESS), Some(named_reader()), "the named reader stays");
    assert_eq!(fs::metadata(root.path("/etc/hosts")).expect("meta").mode() & 0o7777, mode);
}

#[test]
fn an_edit_takes_no_access_list_from_the_folders_default_list() {
    let root = root("/etc/hosts", "a\n");
    set_attribute(&root.path("/etc"), crate::acl::DEFAULT, &named_reader());
    assert_eq!(attribute(&root.path("/etc/hosts"), crate::acl::ACCESS), None);
    assert_eq!(twice(&root, &json!({"path": "/etc/hosts", "state": "absent", "line": "a"})), 1);
    assert_eq!(text(&root, "/etc/hosts"), "");
    assert_eq!(attribute(&root.path("/etc/hosts"), crate::acl::ACCESS), None, "no named reader joins");
    assert_eq!(fs::metadata(root.path("/etc/hosts")).expect("meta").mode() & 0o7777, 0o640);
}

#[test]
fn a_file_that_changes_while_its_replacement_is_staged_is_never_replaced() {
    let held = "127.0.1.1 a\nhosts: files\n# B\nx\n# E\n";
    let block = |lines: Option<&[&str]>| {
        let mut block = json!({"begin": "# B", "end": "# E"});
        if let Some(lines) = lines {
            block["lines"] = json!(lines);
        }
        block
    };
    let inputs = [
        json!({"path": "/etc/hosts", "state": "present", "line": "new"}),
        json!({"path": "/etc/hosts", "state": "absent", "line": "hosts: files"}),
        json!({"path": "/etc/hosts", "state": "present", "key": "127.0.1.1", "line": "127.0.1.1 b"}),
        json!({"path": "/etc/hosts", "state": "absent", "key": "127.0.1.1"}),
        json!({"path": "/etc/hosts", "state": "present", "block": block(Some(&["y"]))}),
        json!({"path": "/etc/hosts", "state": "absent", "block": block(None)}),
    ];
    let changes: [Change; 4] = [
        ("bytes", |root| fs::write(root.join("etc/hosts"), "changed\n").expect("write")),
        ("mode", |root| fs::set_permissions(root.join("etc/hosts"), fs::Permissions::from_mode(0o644)).expect("chmod")),
        ("access list", |root| set_attribute(&root.join("etc/hosts"), crate::acl::ACCESS, &named_reader())),
        ("hard link", |root| fs::hard_link(root.join("etc/hosts"), root.join("etc/other")).expect("link")),
    ];
    for input in &inputs {
        for (what, change) in changes {
            let root = root("/etc/hosts", held);
            *root.1.borrow_mut() = Some(Box::new(change));
            assert_eq!(line_ensure(&root, input).map_err(|failure| failure.code), Err("owned_revision_conflict"), "{what}: {input}");
            let after = text(&root, "/etc/hosts");
            assert!(after == held || after == "changed\n", "{what}: {input}: the replacement never moved in");
            let left: Vec<_> = fs::read_dir(root.path("/etc")).expect("list").map(|entry| entry.expect("entry").file_name()).collect();
            assert!(left.iter().all(|name| !name.to_string_lossy().contains("partial")), "{what}: {input}: no scratch file stays");
        }
    }
}

/// Each staged run in [`a_file_that_changes_while_its_replacement_is_staged_is_never_replaced`]'s shape: the hook acts during
/// staging, the order answers `code`, and no scratch file stays. Answers the root for a look at the live file.
fn staged(change: impl FnOnce(&Path) + 'static, code: &'static str, what: &str) -> Root {
    let root = root("/etc/hosts", "a\n");
    *root.1.borrow_mut() = Some(Box::new(change));
    let result = line_ensure(&root, &json!({"path": "/etc/hosts", "state": "present", "line": "b"}));
    crate::line::FAULT.with(|fault| fault.set(None));
    assert_eq!(result.map_err(|failure| failure.code), Err(code), "{what}");
    let left: Vec<_> = fs::read_dir(root.path("/etc")).expect("list").map(|entry| entry.expect("entry").file_name()).collect();
    assert!(left.iter().all(|name| !name.to_string_lossy().contains("partial")), "{what}: no scratch file stays");
    root
}

#[test]
fn a_fifo_swapped_in_during_staging_is_a_change_and_never_waits() {
    let root = staged(
        |root| {
            let path = root.join("etc/hosts");
            fs::remove_file(&path).expect("remove");
            rustix::fs::mknodat(rustix::fs::CWD, &path, rustix::fs::FileType::Fifo, rustix::fs::Mode::from_raw_mode(0o640), 0).expect("fifo");
        },
        "owned_revision_conflict",
        "fifo",
    );
    assert!(fs::symlink_metadata(root.path("/etc/hosts")).expect("meta").file_type().is_fifo(), "the fifo stays");
    staged(
        |root| {
            let path = root.join("etc/hosts");
            fs::remove_file(&path).expect("remove");
            std::os::unix::fs::symlink(root.join("etc/elsewhere"), &path).expect("link");
        },
        "owned_revision_conflict",
        "link",
    );
}

#[test]
fn a_live_file_that_cannot_be_read_at_the_last_check_fails_as_a_read_and_is_left_as_it_was() {
    for step in [crate::line::Step::Open, crate::line::Step::Metadata, crate::line::Step::Content, crate::line::Step::Acl] {
        let root = staged(move |_| crate::line::FAULT.with(|fault| fault.set(Some(step))), "file.line_failed", &format!("{step:?}"));
        assert_eq!(text(&root, "/etc/hosts"), "a\n", "{step:?}: the live file is untouched");
    }
    // A socket in the file's place fails the open itself (`ENXIO`), before any `fstat`: it is a change, not a read failure.
    let root = staged(
        |root| {
            let path = root.join("etc/hosts");
            fs::remove_file(&path).expect("remove");
            drop(std::os::unix::net::UnixListener::bind(&path).expect("socket"));
        },
        "owned_revision_conflict",
        "socket",
    );
    assert!(fs::symlink_metadata(root.path("/etc/hosts")).expect("meta").file_type().is_socket(), "the socket stays");
}
