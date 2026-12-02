//! `file.read`: the digest, type, owner and mode of one path, read only, and a plain file's bytes only when asked, by range. It
//! never follows a final link: the Gateway sends the digest back as a guard (`from_sha256`) on the write that follows, and
//! joins the ranges of a file larger than one reply against that one digest.
//!
//! With `at`, the path is inside one Incus instance on the Node, read through `incus file` alone ([`crate::at`]): what the
//! entry itself is, and a plain file's digest, owner, mode and range from one `--archive` copy.

use std::fs as stdfs;
use std::os::unix::fs::{FileTypeExt as _, MetadataExt as _, OpenOptionsExt as _};

use serde::{Deserialize, Serialize};

use crate::at::{At, Kind};
use crate::fs::NOFOLLOW;
use crate::{absolute, invalid, parse, Failure, System};

/// `O_PATH`: the descriptor names the path itself, a link included, and opens nothing for reading.
const PATH: i32 = 0o10_000_000;
/// `O_NONBLOCK`: a pipe swapped in for the file never holds the open.
const NONBLOCK: i32 = 0o4000;
/// `O_NOATIME`: reading the bytes leaves the access time as it was. The kernel refuses it (`EPERM`) to a caller that neither
/// owns the file nor holds `CAP_FOWNER`; that read fails rather than open plainly, so a read never writes.
const NOATIME: i32 = 0o1_000_000;
/// The most bytes one range holds: its base64 (about 43.7 KiB) and the rest of the answer fit one reply.
const MOST: u32 = 32 * 1024;
/// With `at`, the most bytes one `incus file pull` may write on the Node: 1 MiB, and one byte more that marks a larger entry.
const STAGED: u64 = 1024 * 1024 + 1;
/// The most bytes a sealed read inside a container reads: 1 MiB.
const SEALED_BOUND: usize = 1024 * 1024;

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Input {
    path: String,
}

/// The range `content` asks for. It is read by name only, from an object, so a positional order decodes as before it existed.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Range {
    offset: u64,
    length: u32,
}

/// The bytes of the asked range: `length` of them from `offset`, fewer at the end of the file, none at or past it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Content {
    /// Where the range starts, as asked.
    pub offset: u64,
    /// How many bytes it holds.
    pub length: u32,
    /// The bytes, in standard base64 with padding; `None` when the order names `seal_to`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub base64: Option<String>,
    /// With `seal_to`, the bytes sealed to that key (an X25519 sealed box, in standard base64); never their clear form.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sealed: Option<String>,
}

/// What the path holds. `sha256` is set for a plain file only; owner, group and mode are those of the path itself, also of
/// a link.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "state", rename_all = "snake_case")]
#[non_exhaustive]
pub enum Read {
    /// Nothing is at the path.
    Absent,
    /// Something is at the path.
    Present {
        /// `file`, `directory`, `symlink`, `fifo`, `socket`, `char_device` or `block_device`.
        #[serde(rename = "type")]
        kind: &'static str,
        /// The SHA-256 of a plain file's bytes, in lower-case hex; `None` for anything else.
        #[serde(skip_serializing_if = "Option::is_none")]
        sha256: Option<String>,
        /// The digest of a final link's target spelling, when a link revision was requested.
        #[cfg(feature = "caddy-staged-publication")]
        #[serde(skip_serializing_if = "Option::is_none")]
        link_sha256: Option<String>,
        /// The owner's user id.
        uid: u32,
        /// The owner's group id.
        gid: u32,
        /// Octal permission bits, such as `0644`.
        mode: String,
        /// The asked range of a plain file, read in the open that `sha256` digests; `None` when the order asks none.
        #[serde(skip_serializing_if = "Option::is_none")]
        content: Option<Content>,
        /// The plain file's length in bytes, with `content` only.
        #[serde(skip_serializing_if = "Option::is_none")]
        size: Option<u64>,
    },
    /// With `filesystem: true`: the type of the file system that holds the path, from `fstatfs`, such as `tmpfs`, or the
    /// magic number in hex for a type without a name here.
    #[serde(rename = "present")]
    Filesystem {
        /// The file system's type.
        filesystem: String,
    },
    /// Something is at the path inside an instance (`at`): `file`, `directory` or `symlink`, the entry itself. Only a plain
    /// file has a digest, owner, group and mode, which no `incus file` subcommand reads for a folder or a link.
    #[serde(rename = "present")]
    Inside {
        /// `file`, `directory` or `symlink`; a device or a pipe reads as a file.
        #[serde(rename = "type")]
        kind: &'static str,
        /// The SHA-256 of a plain file's bytes, in lower-case hex.
        #[serde(skip_serializing_if = "Option::is_none")]
        sha256: Option<String>,
        /// A plain file's numeric owner inside the instance.
        #[serde(skip_serializing_if = "Option::is_none")]
        uid: Option<u32>,
        /// A plain file's numeric group inside the instance.
        #[serde(skip_serializing_if = "Option::is_none")]
        gid: Option<u32>,
        /// A plain file's octal permission bits.
        #[serde(skip_serializing_if = "Option::is_none")]
        mode: Option<String>,
        /// The asked range of a plain file, read from the copy that `sha256` digests.
        #[serde(skip_serializing_if = "Option::is_none")]
        content: Option<Content>,
        /// The plain file's length in bytes, with `content` only.
        #[serde(skip_serializing_if = "Option::is_none")]
        size: Option<u64>,
    },
}

/// Reads the path without following a final link and answers what it holds, with `content` also the bytes of one range of a
/// plain file. Changes nothing. With `at`, see [`read_in`]. With `seal_to`, which takes `content`, the range comes back sealed
/// to that X25519 key in `content.sealed`, and its bytes appear in no clear answer or detail.
///
/// # Errors
///
/// `host.input_invalid` for an input outside the admitted shape, and `file.read_failed` for any read that fails or `content`
/// on anything but a plain file: only a path that is not there answers absent. `seal_to` without `content`, or a key that is
/// not a contributory X25519 key, is `host.input_invalid`; a range that cannot be sealed is `file.read_failed`.
pub fn file_read(system: &impl System, input: &serde_json::Value) -> Result<Read, Failure> {
    let (input, at) = crate::at::take(input)?;
    #[cfg(feature = "caddy-staged-publication")]
    if let Some(revision) = input.get("link_revision") {
        let path = input.get("path").and_then(serde_json::Value::as_str);
        if revision != &true || at.is_some() || input.as_object().is_none_or(|fields| fields.len() != 2) {
            return Err(invalid("link_revision: true needs a Node path alone"));
        }
        let path = path.filter(|path| absolute(path)).ok_or_else(|| invalid("path"))?;
        return read_node(system, path, None, true);
    }
    let (input, range, seal_to, filesystem) = match &input {
        serde_json::Value::Object(fields) if ["content", "seal_to", "filesystem"].iter().any(|field| fields.contains_key(*field)) => {
            let mut fields = fields.clone();
            let filesystem = fields.remove("filesystem");
            let range = fields.remove("content");
            let seal_to = fields.remove("seal_to");
            (serde_json::Value::Object(fields), range, seal_to, filesystem)
        }
        _ => (input, None, None, None),
    };
    // Present at all, `filesystem` is `true`, alone: no range and no seal.
    match filesystem {
        None => {}
        Some(serde_json::Value::Bool(true)) if range.is_none() && seal_to.is_none() => {
            let input: Input = parse(&input)?;
            if !crate::bounded(&input.path) {
                return Err(invalid("path"));
            }
            return crate::statfs::filesystem(system, at.as_ref(), &input.path);
        }
        Some(_) => return Err(invalid("filesystem: true, without content or seal_to")),
    }
    // Present at all, `seal_to` is a contributory X25519 key, and asks for a range to seal.
    let seal_to = match seal_to {
        None => None,
        Some(serde_json::Value::String(key)) if range.is_some() && orbit_executor_core::seal::contributory(&key) => Some(key),
        Some(_) => return Err(invalid("seal_to: an X25519 key, with content")),
    };
    let input: Input = parse(&input)?;
    if !absolute(&input.path) || (seal_to.is_some() && !crate::bounded(&input.path)) {
        return Err(invalid("path"));
    }
    // Present at all, `null` included, it is an object of `offset` and a `length` of 1 to 32 KiB.
    let range = match range {
        None => None,
        Some(range @ serde_json::Value::Object(_)) => Some(parse::<Range>(&range)?),
        Some(_) => return Err(invalid("content: an object")),
    };
    if range.as_ref().is_some_and(|range| range.length == 0 || range.length > MOST) {
        return Err(invalid("content length: 1 to 32768"));
    }
    let Some(key) = seal_to else {
        return match at {
            Some(at) => read_in(system, &at, &input.path, range.as_ref()),
            None => read_node(system, &input.path, range.as_ref(), false),
        };
    };
    // A sealed read's failure carries its step alone: no guest diagnostic, which could quote the content, reaches the log.
    let sealed_failure = |step: &'static str| move |failure: Failure| Failure::new(failure.code, format!("the sealed read failed at {step}"));
    let read = match at {
        Some(at) => read_sealed_in(system, &at, &input.path, range.as_ref()).map_err(sealed_failure("the guest read"))?,
        None => read_node(system, &input.path, range.as_ref(), false).map_err(sealed_failure("the Node read"))?,
    };
    seal(read, &key).map_err(sealed_failure("the seal"))
}

/// A sealed range inside a verified local container ([`At::guest`]): the parent folder opens from the init's root with no
/// link on the way and no mount crossed, and the entry itself is read with [`crate::guest::read_plain`], never followed and
/// only as a regular file of at most 1 MiB, so a link, device, FIFO or folder at the path is refused and nothing else is read.
/// It answers no owner or mode.
fn read_sealed_in(system: &impl System, at: &At, shown: &str, range: Option<&Range>) -> Result<Read, Failure> {
    let failed = |detail: String| Failure::new("file.read_failed", format!("{shown}: {detail}"));
    let (parent, leaf) = crate::guest::split(shown).ok_or_else(|| failed("not a file".to_owned()))?;
    let guest = at.guest(system).map_err(failed)?;
    let found = match guest.folder(parent).map_err(failed)? {
        None => crate::guest::Found::Absent,
        Some(folder) => crate::guest::read_plain(&folder, leaf, SEALED_BOUND).map_err(failed)?,
    };
    at.still(system, &guest).map_err(failed)?;
    let bytes = match found {
        crate::guest::Found::Absent => return Ok(Read::Absent),
        crate::guest::Found::Other(kind) => return Err(failed(format!("content of a {kind}"))),
        crate::guest::Found::Plain(plain) => plain.bytes,
    };
    let (sha256, content, size) = pass(&mut bytes.as_slice(), range).map_err(|error| failed(error.to_string()))?;
    Ok(Read::Inside { kind: "file", sha256: Some(sha256), uid: None, gid: None, mode: None, content, size })
}

/// The read with its range's bytes sealed to `key`, and their clear form dropped.
fn seal(mut read: Read, key: &str) -> Result<Read, Failure> {
    if let Read::Present { content: Some(content), .. } | Read::Inside { content: Some(content), .. } = &mut read {
        let clear = content.base64.take().unwrap_or_default();
        let bytes = base64::Engine::decode(&base64::engine::general_purpose::STANDARD, clear).map_err(|_| Failure::new("file.read_failed", "the range does not decode"))?;
        content.sealed = Some(orbit_executor_core::seal::seal(key, &bytes).map_err(|_| Failure::new("file.read_failed", "the range cannot be sealed"))?);
    }
    Ok(read)
}

/// The Node's own path, read without following a final link.
fn read_node(system: &impl System, shown: &str, range: Option<&Range>, _link_revision: bool) -> Result<Read, Failure> {
    let failed = |error: std::io::Error| Failure::new("file.read_failed", format!("{shown}: {error}"));
    let path = system.path(shown);
    let held = match stdfs::File::options().read(true).custom_flags(PATH | NOFOLLOW).open(&path) {
        Ok(held) => held,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Read::Absent),
        Err(error) => return Err(failed(error)),
    };
    let meta = held.metadata().map_err(failed)?;
    let kind = meta.file_type();
    let kind = if kind.is_file() {
        "file"
    } else if kind.is_dir() {
        "directory"
    } else if kind.is_symlink() {
        "symlink"
    } else if kind.is_fifo() {
        "fifo"
    } else if kind.is_socket() {
        "socket"
    } else if kind.is_char_device() {
        "char_device"
    } else {
        "block_device"
    };
    if range.is_some() && kind != "file" {
        return Err(failed(std::io::Error::other(format!("content of a {kind}"))));
    }
    let (sha256, content, size) = if kind == "file" {
        // A path descriptor cannot be read: the file opens again, and it must still be the file just looked at.
        let mut stream = stdfs::File::options().read(true).custom_flags(NOFOLLOW | NONBLOCK | NOATIME).open(&path).map_err(failed)?;
        let again = stream.metadata().map_err(failed)?;
        if (again.dev(), again.ino()) != (meta.dev(), meta.ino()) {
            return Err(failed(std::io::Error::other("the path changed during the read")));
        }
        let (sha256, content, size) = pass(&mut stream, range).map_err(failed)?;
        (Some(sha256), content, size)
    } else {
        (None, None, None)
    };
    #[cfg(feature = "caddy-staged-publication")]
    let link_sha256 = if kind == "symlink" && _link_revision {
        let target = rustix::fs::readlinkat(&held, "", Vec::new()).map_err(|error| failed(error.into()))?;
        Some(crate::sha256(target.as_bytes()))
    } else {
        None
    };
    Ok(Read::Present { kind, sha256, #[cfg(feature = "caddy-staged-publication")] link_sha256, uid: meta.uid(), gid: meta.gid(), mode: format!("{:04o}", meta.mode() & 0o7777), content, size })
}

/// Reads what the entry at `path` inside the instance is, itself, with [`At::kind`], and changes nothing there: `absent`, or
/// `present` with `type` `file`, `directory` or `symlink`. A final link is never followed. A plain file is copied once with
/// `incus file pull --archive` into a private folder on the Node, and its digest, numeric owner, mode and asked range come
/// from that one copy; a folder or a link answers its type alone. Each pull writes at most [`STAGED`] bytes on the Node.
///
/// # Errors
///
/// `file.read_failed` for a failed `incus file` call, a copy that is not a plain file or that reaches [`STAGED`] bytes, a
/// staged copy whose owner or bytes cannot be read, and `content` on a folder or a link.
fn read_in(system: &impl System, at: &At, shown: &str, range: Option<&Range>) -> Result<Read, Failure> {
    let failed = |detail: String| Failure::new("file.read_failed", format!("{shown}: {detail}"));
    let kind = match at.kind_within(system, shown, Some(STAGED)).map_err(failed)? {
        None => return Ok(Read::Absent),
        Some(Kind::File) => "file",
        Some(Kind::Folder) => "directory",
        Some(Kind::Link) => "symlink",
    };
    if kind != "file" {
        if range.is_some() {
            return Err(failed(format!("content of a {kind}")));
        }
        return Ok(Read::Inside { kind, sha256: None, uid: None, gid: None, mode: None, content: None, size: None });
    }
    let read = at
        .archived(system, shown, Some(STAGED), |copy| {
            let (uid, gid, mode) = system.owner_of(copy)?;
            let mut stream = stdfs::File::open(copy).map_err(|error| error.to_string())?;
            let (sha256, content, size) = pass(&mut stream, range).map_err(|error| error.to_string())?;
            Ok(Read::Inside { kind, sha256: Some(sha256), uid: Some(uid), gid: Some(gid), mode: Some(format!("{:04o}", mode & 0o7777)), content, size })
        })
        .map_err(failed)?;
    // The entry went between the two calls: nothing is there now.
    Ok(read.unwrap_or(Read::Absent))
}

/// The digest of every byte of `stream`, the asked range of them, and with a range the length read.
fn pass(stream: &mut impl std::io::Read, range: Option<&Range>) -> std::io::Result<(String, Option<Content>, Option<u64>)> {
    let mut tee = Tee { hasher: sha2::Sha256::default(), at: 0, range, bytes: Vec::new() };
    std::io::copy(stream, &mut tee)?;
    let content = match range {
        Some(range) => Some(Content {
            offset: range.offset,
            length: u32::try_from(tee.bytes.len()).map_err(std::io::Error::other)?,
            base64: Some(base64::Engine::encode(&base64::engine::general_purpose::STANDARD, &tee.bytes)),
            sealed: None,
        }),
        None => None,
    };
    let size = range.is_some().then_some(tee.at);
    Ok((hex(tee.hasher), content, size))
}

/// One pass over a file's bytes: every byte goes to the digest, and those inside the asked range are kept, so the range and
/// the digest come from the same bytes. The file is read in pieces, so a large file never sits in memory.
struct Tee<'a> {
    hasher: sha2::Sha256,
    /// How many bytes have passed: the file's length once the pass ends.
    at: u64,
    range: Option<&'a Range>,
    bytes: Vec<u8>,
}

impl std::io::Write for Tee<'_> {
    fn write(&mut self, piece: &[u8]) -> std::io::Result<usize> {
        sha2::Digest::update(&mut self.hasher, piece);
        let after = self.at.saturating_add(u64::try_from(piece.len()).map_err(std::io::Error::other)?);
        if let Some(range) = self.range {
            let end = range.offset.saturating_add(u64::from(range.length));
            let start = range.offset.max(self.at);
            let stop = end.min(after);
            if start < stop {
                let from = usize::try_from(start - self.at).map_err(std::io::Error::other)?;
                let to = usize::try_from(stop - self.at).map_err(std::io::Error::other)?;
                self.bytes.extend_from_slice(&piece[from..to]);
            }
        }
        self.at = after;
        Ok(piece.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// The lower-case hex of a finished digest.
fn hex(hasher: sha2::Sha256) -> String {
    use sha2::Digest as _;
    use std::fmt::Write as _;
    hasher.finalize().iter().fold(String::with_capacity(64), |mut text, byte| {
        let _ = write!(text, "{byte:02x}");
        text
    })
}
