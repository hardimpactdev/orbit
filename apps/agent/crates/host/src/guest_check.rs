//! Reads of one task check's private files inside a verified local guest (`task.check.output.read`,
//! `task.check.receipt.read`). Each file must be a regular file that the check's own non-root account owns, reached with no
//! link on the way. Only the redacted tail of a command's output, or the validated part table of the delivery receipt,
//! leaves the Node: raw bytes never do.

use std::os::fd::{AsRawFd, OwnedFd};

use orbit_agent_contract::redact::redact_text;
use rustix::fs::{FileType, Mode, OFlags};
use rustix::io::Errno;
use serde::Deserialize;
use serde_json::{json, Value};

use crate::at::At;
use crate::guest::{split, Guest};
use crate::{bounded, invalid, Failure, System};

/// The most bytes of a command's output that are read: its last MiB. Older bytes are discarded before redaction.
const CAPTURE_BYTES: u64 = 1024 * 1024;
/// The most bytes of the redacted tail one output answers.
const TAIL_BYTES: usize = 16 * 1024;
/// The largest delivery receipt that is read.
const RECEIPT_BYTES: u64 = 64 * 1024;
const RESULTS: [&str; 4] = ["passed", "FAILED", "skipped", "not selected"];

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Input {
    at: At,
    /// The check's own guest account: never root, never an unmapped or overflow id.
    uid: u32,
    gid: u32,
    path: String,
}

fn parse(input: &Value) -> Result<Input, Failure> {
    let input: Input = serde_json::from_value(input.clone()).map_err(|_| invalid("task check read input"))?;
    if !input.at.valid()
        || input.uid < 1000
        || input.gid < 1000
        || [u32::MAX, 65534].contains(&input.uid)
        || !bounded(&input.path)
        || !input.path.starts_with('/')
        || input.path.split('/').any(|part| part == "..")
    {
        return Err(invalid("task check read input"));
    }
    Ok(input)
}

fn failed(detail: impl Into<String>) -> Failure {
    Failure::new("task.check_read_failed", detail)
}

/// The file at `path`, reached from the guest root with no link on the way and opened only after `fstat` saw a regular
/// file that `uid` owns. `None` when nothing is there.
fn open(system: &impl System, at: &At, path: &str, uid: u32) -> Result<Option<(Guest, std::fs::File, u64)>, Failure> {
    let (parent, leaf) = split(path).ok_or_else(|| invalid("path"))?;
    let guest = at.guest(system).map_err(failed)?;
    let Some(folder) = guest.folder_across_mounts(parent).map_err(failed)? else {
        return Ok(None);
    };
    let Some((file, size, (uid_seen, gid_seen))) = regular(&folder, leaf).map_err(failed)? else {
        return Ok(None);
    };
    let (owner, _) = guest.guest_ids(uid_seen, gid_seen).map_err(failed)?;
    if owner != uid {
        return Err(failed(format!("{path} is not the check account's file")));
    }
    Ok(Some((guest, file, size)))
}

fn regular(folder: &OwnedFd, leaf: &str) -> Result<Option<(std::fs::File, u64, (u32, u32))>, String> {
    let entry = match rustix::fs::openat(folder, leaf, OFlags::PATH | OFlags::NOFOLLOW | OFlags::CLOEXEC, Mode::empty()) {
        Ok(entry) => entry,
        Err(Errno::NOENT) => return Ok(None),
        Err(error) => return Err(format!("{leaf}: {error}")),
    };
    let stat = rustix::fs::fstat(&entry).map_err(|error| format!("{leaf}: {error}"))?;
    if FileType::from_raw_mode(stat.st_mode) != FileType::RegularFile {
        return Err(format!("{leaf} is not a regular file"));
    }
    // The descriptor's own magic link names exactly the inode just looked at, so it is followed, once.
    let file = rustix::fs::open(
        format!("/proc/self/fd/{}", entry.as_raw_fd()),
        OFlags::RDONLY | OFlags::NOCTTY | OFlags::NONBLOCK | OFlags::CLOEXEC,
        Mode::empty(),
    )
    .map_err(|error| format!("{leaf}: {error}"))?;
    let again = rustix::fs::fstat(&file).map_err(|error| format!("{leaf}: {error}"))?;
    if (again.st_dev, again.st_ino) != (stat.st_dev, stat.st_ino) {
        return Err(format!("{leaf} changed during the read"));
    }
    let size = u64::try_from(again.st_size).map_err(|_| format!("{leaf}: size"))?;
    Ok(Some((std::fs::File::from(file), size, (again.st_uid, again.st_gid))))
}

fn tail(file: &mut std::fs::File, size: u64, limit: u64) -> std::io::Result<Vec<u8>> {
    use std::io::{Read, Seek, SeekFrom};
    file.seek(SeekFrom::Start(size.saturating_sub(limit)))?;
    let mut bytes = Vec::new();
    file.take(limit).read_to_end(&mut bytes)?;
    Ok(bytes)
}

/// `task.check.output.read`: the redacted tail of one command's output file. `{"state":"absent"}` when the command wrote
/// none; otherwise whole redacted lines, at most 16 KiB, and whether older output was left out.
///
/// # Errors
///
/// The input, guest or file is not what the check admitted.
pub fn check_output_read(system: &impl System, input: &Value) -> Result<Value, Failure> {
    let input = parse(input)?;
    let Some((guest, mut file, size)) = open(system, &input.at, &input.path, input.uid)? else {
        return Ok(json!({"state": "absent"}));
    };
    let bytes = tail(&mut file, size, CAPTURE_BYTES).map_err(|error| failed(error.to_string()))?;
    input.at.still(system, &guest).map_err(failed)?;
    let (output, truncated) = public_tail(&bytes, size > CAPTURE_BYTES, TAIL_BYTES);
    Ok(json!({"state": "present", "output": output, "truncated": truncated || size > CAPTURE_BYTES}))
}

/// The redacted tail of `raw`, bounded by whole lines, as the Gateway's `publicTail` cuts it: the whole capture is
/// redacted at once, a first line after discarded older bytes is dropped, and a line longer than the room left is named,
/// not cut.
pub(crate) fn public_tail(raw: &[u8], discarded: bool, limit: usize) -> (String, bool) {
    let text = redact_text(&String::from_utf8_lossy(raw));
    let mut lines: Vec<&str> = text.split('\n').collect();
    if discarded && !lines.is_empty() {
        lines.remove(0);
    }
    let mut kept: Vec<String> = Vec::new();
    let mut used = 0;
    for line in lines.iter().rev() {
        let separator = usize::from(!kept.is_empty());
        if used + separator + line.len() <= limit {
            kept.push((*line).to_owned());
            used += separator + line.len();
            continue;
        }
        let marker = format!("[a line of {} bytes omitted]", line.len());
        if used + separator + marker.len() > limit {
            break;
        }
        used += separator + marker.len();
        kept.push(marker);
    }
    kept.reverse();
    (kept.join("\n"), raw.len() > limit)
}

/// `task.check.receipt.read`: the part table of the delivery receipt the Project check wrote. `{"parts": null}` without a
/// usable table: a missing, oversized or malformed receipt is no table, never a failed read. Each part keeps only its
/// redacted name, its result and its seconds.
///
/// # Errors
///
/// The input or guest is not what the check admitted, or the receipt is not the check account's regular file.
pub fn check_receipt_read(system: &impl System, input: &Value) -> Result<Value, Failure> {
    let input = parse(input)?;
    let Some((guest, mut file, size)) = open(system, &input.at, &input.path, input.uid)? else {
        return Ok(json!({"parts": null}));
    };
    if size > RECEIPT_BYTES {
        return Ok(json!({"parts": null}));
    }
    let bytes = tail(&mut file, size, RECEIPT_BYTES).map_err(|error| failed(error.to_string()))?;
    input.at.still(system, &guest).map_err(failed)?;
    Ok(json!({"parts": parts(&bytes)}))
}

pub(crate) fn parts(bytes: &[u8]) -> Value {
    let Ok(receipt) = serde_json::from_slice::<Value>(bytes) else {
        return Value::Null;
    };
    let Some(parts) = receipt.get("parts").and_then(Value::as_array).filter(|parts| !parts.is_empty()) else {
        return Value::Null;
    };
    let mut table = Vec::with_capacity(parts.len());
    for part in parts {
        let name = part.get("name").and_then(Value::as_str).map(redact_text);
        let result = part.get("result").and_then(Value::as_str).filter(|result| RESULTS.contains(result));
        // A boolean is no number; a value too large for a float is no table.
        let seconds = part.get("seconds").filter(|seconds| seconds.is_number()).and_then(Value::as_f64);
        match (name, result, seconds) {
            (Some(name), Some(result), Some(seconds))
                if (1..=200).contains(&name.chars().count()) && seconds.is_finite() && seconds >= 0.0 =>
            {
                table.push(json!({"name": name, "result": result, "seconds": part["seconds"]}));
            }
            _ => return Value::Null,
        }
    }
    Value::Array(table)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Clear {
    at: At,
    uid: u32,
    gid: u32,
    path: String,
    /// `directory`: once the path is clear, a new private folder (0700) owned by the check account stands there.
    #[serde(default)]
    then: Option<String>,
}

/// `task.check.path.clear`: nothing of the check's at `path` anymore, and with `then: "directory"` a new private folder
/// there. The parent is reached from the guest root with no link on the way; an entry at the path must be the check
/// account's own, and a folder goes with its tree, whose links are removed, never followed. Answers how many entries went.
///
/// # Errors
///
/// The input or guest is not what the check admitted, a link is on the way, or the entry belongs to another account.
pub fn check_path_clear(system: &impl System, input: &Value) -> Result<Value, Failure> {
    let clear: Clear = serde_json::from_value(input.clone()).map_err(|_| invalid("task check clear input"))?;
    let checked = parse(&json!({"at": input["at"], "uid": clear.uid, "gid": clear.gid, "path": clear.path}))?;
    if !matches!(clear.then.as_deref(), None | Some("directory")) {
        return Err(invalid("then"));
    }
    let (parent, leaf) = split(&checked.path).ok_or_else(|| invalid("path"))?;
    let guest = clear.at.guest(system).map_err(failed)?;
    let Some(folder) = guest.folder_across_mounts(parent).map_err(failed)? else {
        // Nothing can be at the path: it is clear. A new folder needs its parent.
        if clear.then.is_some() {
            return Err(failed(format!("{parent} is not there")));
        }
        return Ok(json!({"removed": 0}));
    };
    let removed = match rustix::fs::statat(&folder, leaf, rustix::fs::AtFlags::SYMLINK_NOFOLLOW) {
        Err(Errno::NOENT) => 0,
        Err(error) => return Err(failed(format!("{leaf}: {error}"))),
        Ok(stat) => {
            let (owner, _) = guest.guest_ids(stat.st_uid, stat.st_gid).map_err(failed)?;
            if owner != clear.uid {
                return Err(failed(format!("{} is not the check account's", checked.path)));
            }
            remove(&folder, leaf, FileType::from_raw_mode(stat.st_mode) == FileType::Directory).map_err(failed)?
        }
    };
    if clear.then.is_some() {
        let ids = guest.host_ids(crate::Ids { uid: clear.uid, gid: clear.gid, mode: 0o700 }).map_err(failed)?;
        rustix::fs::mkdirat(&folder, leaf, Mode::from_raw_mode(0o700)).map_err(|error| failed(format!("{leaf}: {error}")))?;
        let created = rustix::fs::openat(&folder, leaf, OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC, Mode::empty())
            .map_err(|error| failed(format!("{leaf}: {error}")))?;
        rustix::fs::fchown(&created, Some(rustix::fs::Uid::from_raw(ids.uid)), Some(rustix::fs::Gid::from_raw(ids.gid)))
            .map_err(|error| failed(format!("{leaf}: {error}")))?;
        rustix::fs::fchmod(&created, Mode::from_raw_mode(0o700)).map_err(|error| failed(format!("{leaf}: {error}")))?;
    }
    clear.at.still(system, &guest).map_err(failed)?;
    Ok(json!({"removed": removed}))
}

/// Removes `leaf` in `folder`: a folder with its whole tree, entry by entry, never following a link.
fn remove(folder: &OwnedFd, leaf: &str, directory: bool) -> Result<u64, String> {
    if !directory {
        rustix::fs::unlinkat(folder, leaf, rustix::fs::AtFlags::empty()).map_err(|error| format!("{leaf}: {error}"))?;
        return Ok(1);
    }
    let inner = rustix::fs::openat(folder, leaf, OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC, Mode::empty())
        .map_err(|error| format!("{leaf}: {error}"))?;
    let mut removed = 0;
    let names: Vec<(String, bool)> = {
        let mut entries = rustix::fs::Dir::read_from(&inner).map_err(|error| format!("{leaf}: {error}"))?;
        let mut names = Vec::new();
        while let Some(entry) = entries.next() {
            let entry = entry.map_err(|error| format!("{leaf}: {error}"))?;
            let name = entry.file_name().to_string_lossy().into_owned();
            if name == "." || name == ".." {
                continue;
            }
            let stat = rustix::fs::statat(&inner, name.as_str(), rustix::fs::AtFlags::SYMLINK_NOFOLLOW)
                .map_err(|error| format!("{name}: {error}"))?;
            names.push((name, FileType::from_raw_mode(stat.st_mode) == FileType::Directory));
        }
        names
    };
    for (name, directory) in names {
        removed += remove(&inner, &name, directory)?;
    }
    rustix::fs::unlinkat(folder, leaf, rustix::fs::AtFlags::REMOVEDIR).map_err(|error| format!("{leaf}: {error}"))?;
    Ok(removed + 1)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keeps_whole_lines_from_the_end_and_names_a_long_line() {
        let (output, truncated) = public_tail(b"one\ntwo\nthree", false, 9);
        assert_eq!(output, "two\nthree");
        assert!(truncated);
        let long = format!("start\n{}\nend", "x".repeat(40));
        let (output, _) = public_tail(long.as_bytes(), false, 40);
        assert_eq!(output, "start\n[a line of 40 bytes omitted]\nend");
    }

    #[test]
    fn drops_the_first_line_after_discarded_bytes() {
        let (output, truncated) = public_tail(b"partial\nwhole", true, 1024);
        assert_eq!(output, "whole");
        assert!(!truncated);
    }

    #[test]
    fn redacts_before_cutting() {
        let (output, _) = public_tail(b"API_TOKEN=supersecretvalue123\nok", false, 1024);
        assert!(!output.contains("supersecretvalue123"), "{output}");
        assert!(output.ends_with("ok"));
    }

    #[test]
    fn validates_the_part_table_field_by_field() {
        assert_eq!(
            parts(br#"{"parts":[{"name":"Pest","result":"passed","seconds":1.5,"extra":1}],"other":2}"#),
            json!([{"name": "Pest", "result": "passed", "seconds": 1.5}])
        );
        for bad in [
            &br#"{"parts":[]}"#[..],
            br#"{"parts":[{"name":"","result":"passed","seconds":1}]}"#,
            br#"{"parts":[{"name":"a","result":"ok","seconds":1}]}"#,
            br#"{"parts":[{"name":"a","result":"passed","seconds":true}]}"#,
            br#"{"parts":[{"name":"a","result":"passed","seconds":-1}]}"#,
            b"not json",
        ] {
            assert_eq!(parts(bad), Value::Null, "{}", String::from_utf8_lossy(bad));
        }
    }

    #[test]
    fn removes_a_tree_without_following_its_links() {
        let root = tempfile::tempdir().unwrap();
        let outside = root.path().join("outside");
        std::fs::create_dir(&outside).unwrap();
        std::fs::write(outside.join("keep"), b"keep").unwrap();
        let scratch = root.path().join("scratch");
        std::fs::create_dir_all(scratch.join("output/deep")).unwrap();
        std::fs::write(scratch.join("output/project.out"), b"x").unwrap();
        std::os::unix::fs::symlink(&outside, scratch.join("output/link")).unwrap();
        let folder = rustix::fs::open(root.path(), OFlags::RDONLY | OFlags::DIRECTORY, Mode::empty()).unwrap();
        assert_eq!(remove(&folder, "scratch", true).unwrap(), 5);
        assert!(!scratch.exists());
        assert!(outside.join("keep").exists());
    }

    #[test]
    fn refuses_root_relative_and_parent_paths() {
        let at = json!({"instance": {"project": "copies", "name": "copy-1"}});
        for (uid, path) in [(0, "/tmp/x"), (1000, "tmp/x"), (1000, "/tmp/../etc/shadow"), (65534, "/tmp/x")] {
            let input = json!({"at": at, "uid": uid, "gid": 1000, "path": path});
            assert!(parse(&input).is_err(), "{uid} {path}");
        }
        assert!(parse(&json!({"at": at, "uid": 1000, "gid": 1000, "path": "/tmp/orbit-task-check-1/output/project"})).is_ok());
    }
}
