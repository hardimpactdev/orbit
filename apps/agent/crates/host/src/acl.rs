//! `posix.acl.ensure`: one user or group entry of the access or default list of one path, or, with `scope: tree`, of one
//! folder tree: the root and every folder and file below it. The tree scope is the one exception to "one resource" (Nick,
//! 2026-11-28), widened by `hard_links: change` to a plain file whose other names lie outside the tree (Nick, 2026-11-29;
//! docs/reference/executor.md#primitives). The subject, the path, the permissions and the scope come from input.
//!
//! Every path is opened without following a link, relative to its parent's descriptor from `/` down, and its list is read
//! and written as the `system.posix_acl_*` attribute of that descriptor, so the path that was checked is the one that
//! changes. No command runs, and names stay the bytes the folder holds.

use std::ffi::{CString, OsStr};
use std::fmt::Write as _;
use std::os::fd::{AsFd, BorrowedFd, OwnedFd};
use std::os::unix::ffi::OsStrExt as _;
use std::path::PathBuf;
use std::sync::LazyLock;

use regex::Regex;
use rustix::fs::{AtFlags, Dir, FileType, Mode, OFlags, Stat};
use serde::{Deserialize, Serialize};

use crate::{absolute, invalid, parse, Failure, System, NAME};

static PERMS: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^[r-][w-][xX-]$").expect("a valid pattern"));

/// The access list's attribute.
pub(crate) const ACCESS: &str = "system.posix_acl_access";
/// The default list's attribute, on folders only.
pub(crate) const DEFAULT: &str = "system.posix_acl_default";

const USER_OBJ: u16 = 0x01;
const USER: u16 = 0x02;
const GROUP_OBJ: u16 = 0x04;
const GROUP: u16 = 0x08;
const MASK: u16 = 0x10;
const OTHER: u16 = 0x20;
const UNDEFINED: u32 = u32::MAX;
/// The only version of the kernel's `posix_acl_xattr` format.
const VERSION: u32 = 2;

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Input {
    path: String,
    /// The user the entry is for; exactly one of `user` and `group`.
    #[serde(default)]
    user: Option<String>,
    /// The group the entry is for; exactly one of `user` and `group`.
    #[serde(default)]
    group: Option<String>,
    /// `rwx` form; `X` grants search on folders, and on files only when some execute bit is set.
    perms: String,
    /// The default entry that new folders and files inherit, instead of the access entry.
    #[serde(default)]
    default: bool,
    /// A missing path is left out and changes nothing, instead of failing.
    #[serde(default)]
    optional: bool,
    /// The one path, or the folder tree below it too.
    #[serde(default)]
    scope: Scope,
    /// How a changed list's mask is set.
    #[serde(default)]
    mask: MaskRule,
    /// What else the tree walk changes; only with the tree scope.
    #[serde(default)]
    walk: Option<Walk>,
    /// The user every changed path must belong to: a path of another owner is left as it is and reported, as `setfacl`
    /// run as that user fails on it. Without it, every path changes.
    #[serde(default)]
    owner: Option<String>,
}

/// What a tree walk changes beyond folders and plain files. A symbolic link is never followed or changed, and nothing
/// but a folder with more than one name is, since another name may lie outside the tree, unless [`HardLinks::Change`]
/// admits a plain file.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
struct Walk {
    /// FIFOs, sockets and device nodes, which take an access entry as `setfacl -R` gives it.
    #[serde(default)]
    special_files: bool,
}

/// What a tree walk does with a plain file of more than one name, whose other names may lie outside the tree. The order's
/// `hard_links` is read by name alone, never by position, so an order without it decodes as before it existed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum HardLinks {
    /// Left as it is and reported; also when the order has no `hard_links`.
    Skip,
    /// Changed as `setfacl -R -m` changes it: the list belongs to the file, so every name of it shows the entry, also one
    /// outside the tree. A file met under two names changes once; the second name reads the entry as held.
    Change,
}

/// How the mask of a changed list is set; owner and other entries never change.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
enum MaskRule {
    /// Widened by the bits the entry needs, so it takes effect. For one path, only where no other entry holds a bit the
    /// mask cut.
    #[default]
    Widen,
    /// Left as it is, as `setfacl -n` leaves it; a list without one gets the owning group's bits, so the entry can be cut.
    Keep,
    /// The union of every group-class entry, as `setfacl -m` without `-n` sets it; it may narrow or widen.
    Recalculate,
}

/// What the entry is converged on.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Scope {
    /// The path alone, a folder or a plain file; nothing below it changes.
    #[default]
    Path,
    /// The folder and every folder below it, and for an access entry every plain file below it, on the root's file system.
    Tree,
}

/// The most skipped paths an answer names, and the most bytes they take once the answer is itself a JSON string in the
/// receipt, so the receipt stays well under the relay's 65,536 bytes; the counts cover every one.
const NAMED: usize = 32;
const NAMED_BYTES: usize = 16_384;

/// What an order changed and what its walk left out, by reason. A caller that needs every path compares the counts to `0`.
/// A path order answers `changes`, `skipped_mounts` and `skipped_hard_links` alone, as before the walk counted more.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Acl {
    /// Whether the order walked a tree; only then does the answer carry the walk's other counts and named skips.
    pub tree: bool,
    /// Paths whose list changed; `0` on a repeat.
    pub changes: u32,
    /// Folders and files on another mount than the root, such as a bind mount, that the walk did not enter or change.
    pub skipped_mounts: u32,
    /// Files, FIFOs, sockets and devices with more than one name, which may be outside the tree, left as they were.
    pub skipped_hard_links: u32,
    /// Symbolic links below the root, never followed or changed.
    pub skipped_links: u32,
    /// FIFOs, sockets and device nodes below the root that an access entry left as they were.
    pub skipped_special_files: u32,
    /// Paths of another owner than `owner`, left as they were; a folder's contents are still walked.
    pub skipped_foreign_owner: u32,
    /// Folders `owner` cannot list and search, whose contents the walk left as they were.
    pub skipped_inaccessible: u32,
    /// Tree roots `owner` cannot reach through their ancestors, which the order left as they were.
    pub skipped_unreachable: u32,
    /// The first skipped paths, in walk order, each with its reason, as many as fit the byte bound.
    pub skipped: Vec<Skipped>,
}

impl Serialize for Acl {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        use serde::ser::SerializeMap as _;
        let mut map = serializer.serialize_map(None)?;
        map.serialize_entry("changes", &self.changes)?;
        map.serialize_entry("skipped_mounts", &self.skipped_mounts)?;
        map.serialize_entry("skipped_hard_links", &self.skipped_hard_links)?;
        if self.tree {
            map.serialize_entry("skipped_links", &self.skipped_links)?;
            map.serialize_entry("skipped_special_files", &self.skipped_special_files)?;
            map.serialize_entry("skipped_foreign_owner", &self.skipped_foreign_owner)?;
            map.serialize_entry("skipped_inaccessible", &self.skipped_inaccessible)?;
            map.serialize_entry("skipped_unreachable", &self.skipped_unreachable)?;
            map.serialize_entry("skipped", &self.skipped)?;
        }
        map.end()
    }
}

/// One path the walk left out.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Skipped {
    /// The path, with any bytes that are not UTF-8 replaced.
    pub path: String,
    /// Why it was left out.
    pub reason: Reason,
}

/// Why a path was left out.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum Reason {
    /// On another mount than the root.
    Mount,
    /// A plain file with more than one name.
    HardLink,
    /// A symbolic link.
    Link,
    /// A FIFO, socket or device node.
    SpecialFile,
    /// Not owned by `owner`.
    ForeignOwner,
    /// A folder `owner` cannot list and search; it may change, nothing below it is walked.
    Inaccessible,
    /// A tree root `owner` cannot reach, because it may not search one of its ancestors; nothing changes.
    Unreachable,
}

impl Acl {
    fn skip(&mut self, reason: Reason, path: &std::path::Path) {
        let count = match reason {
            Reason::Mount => &mut self.skipped_mounts,
            Reason::HardLink => &mut self.skipped_hard_links,
            Reason::Link => &mut self.skipped_links,
            Reason::SpecialFile => &mut self.skipped_special_files,
            Reason::ForeignOwner => &mut self.skipped_foreign_owner,
            Reason::Inaccessible => &mut self.skipped_inaccessible,
            Reason::Unreachable => &mut self.skipped_unreachable,
        };
        *count = count.saturating_add(1);
        let skipped = Skipped { path: path.to_string_lossy().into_owned(), reason };
        // Escaped twice: once in the answer, once more when the answer is the receipt's output string.
        let bytes = |skipped: &Skipped| serde_json::to_string(skipped).and_then(|once| serde_json::to_string(&once)).map_or(usize::MAX, |twice| twice.len());
        let named = self.skipped.iter().map(bytes).fold(0, usize::saturating_add);
        if self.skipped.len() < NAMED && named.saturating_add(bytes(&skipped)) <= NAMED_BYTES {
            self.skipped.push(skipped);
        }
    }
}

/// The account an owner guard acts as: its uid and every group it is in.
struct Account {
    uid: u32,
    groups: Vec<u32>,
}

impl Account {
    /// Whether the kernel's access check grants the account `need` on a path of `stat` whose access list is `list`, as
    /// `acl_permission_check` in the kernel's `fs/namei.c` decides it for an account without capabilities.
    fn may(&self, list: &List, stat: &Stat, need: u16) -> bool {
        let held = |perm: u16| perm & need == need;
        let mode = |shift: u32| u16::try_from((stat.st_mode >> shift) & 7).unwrap_or(0);
        if self.uid == stat.st_uid {
            return held(mode(6));
        }
        // The kernel reads the list only when the mode's group bits, the mask, are not empty; else the mode alone decides,
        // so with `mask::---` a named entry counts for nothing and `other` still grants.
        if list.mask().is_none() || mode(3) == 0 {
            return held(if self.groups.contains(&stat.st_gid) { mode(3) } else { mode(0) });
        }
        let mask = list.mask().unwrap_or(7);
        if let Some(perm) = list.get(USER, self.uid) {
            return held(perm & mask);
        }
        let groups: Vec<u16> = list
            .0
            .iter()
            .filter(|(tag, id, _)| (*tag == GROUP_OBJ && self.groups.contains(&stat.st_gid)) || (*tag == GROUP && self.groups.contains(id)))
            .map(|(_, _, perm)| perm & mask)
            .collect();
        if groups.is_empty() {
            list.get(OTHER, UNDEFINED).is_some_and(held)
        } else {
            groups.into_iter().any(held)
        }
    }
}

/// One list: `(tag, id, perm)` entries, sorted by tag and id as the kernel requires.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct List(Vec<(u16, u32, u16)>);

impl List {
    /// The list a path's mode stands for when it has no access attribute.
    fn from_mode(mode: u32) -> Self {
        let bits = |shift: u32| u16::try_from((mode >> shift) & 7).unwrap_or(0);
        Self(vec![(USER_OBJ, UNDEFINED, bits(6)), (GROUP_OBJ, UNDEFINED, bits(3)), (OTHER, UNDEFINED, bits(0))])
    }

    fn decode(bytes: &[u8]) -> Result<Self, String> {
        let word = |at: usize| u32::from_le_bytes([bytes[at], bytes[at + 1], bytes[at + 2], bytes[at + 3]]);
        if bytes.len() < 4 || !(bytes.len() - 4).is_multiple_of(8) || word(0) != VERSION {
            return Err("an access list in an unknown format".to_owned());
        }
        let mut entries = Vec::new();
        for at in (4..bytes.len()).step_by(8) {
            let tag = u16::from_le_bytes([bytes[at], bytes[at + 1]]);
            let perm = u16::from_le_bytes([bytes[at + 2], bytes[at + 3]]);
            if ![USER_OBJ, USER, GROUP_OBJ, GROUP, MASK, OTHER].contains(&tag) || perm > 7 {
                return Err("an access list entry in an unknown format".to_owned());
            }
            entries.push((tag, word(at + 4), perm));
        }
        let mut list = Self(entries);
        list.0.sort_unstable();
        Ok(list)
    }

    fn encode(&self) -> Vec<u8> {
        let mut bytes = VERSION.to_le_bytes().to_vec();
        for (tag, id, perm) in &self.0 {
            bytes.extend(tag.to_le_bytes());
            bytes.extend(perm.to_le_bytes());
            bytes.extend(id.to_le_bytes());
        }
        bytes
    }

    fn get(&self, tag: u16, id: u32) -> Option<u16> {
        self.0.iter().find(|(held, at, _)| *held == tag && *at == id).map(|(_, _, perm)| *perm)
    }

    fn set(&mut self, tag: u16, id: u32, perm: u16) {
        self.0.retain(|(held, at, _)| !(*held == tag && *at == id));
        self.0.push((tag, id, perm));
        self.0.sort_unstable();
    }

    fn mask(&self) -> Option<u16> {
        self.get(MASK, UNDEFINED)
    }

    /// The union of every group-class entry, the mask `setfacl` calculates.
    fn union(&self) -> u16 {
        self.0.iter().filter(|(tag, _, _)| [GROUP_OBJ, USER, GROUP].contains(tag)).fold(0, |held, (_, _, perm)| held | perm)
    }

    /// Whether `subject` holds exactly `want`, also after the mask.
    fn holds(&self, subject: (u16, u32), want: u16) -> bool {
        self.get(subject.0, subject.1).is_some_and(|perm| perm == want && self.mask().is_none_or(|mask| perm & mask == want))
    }

    /// Every group-class entry but the subject's, with its permissions.
    fn others(&self, subject: (u16, u32)) -> Vec<(u16, u32, u16)> {
        self.0.iter().copied().filter(|(tag, id, _)| [GROUP_OBJ, USER, GROUP].contains(tag) && (*tag, *id) != subject).collect()
    }
}

/// The subject's tag and id, the wanted bits as given, and what the walk applies them to.
struct Run<'a, S: System> {
    system: &'a S,
    subject: (u16, u32),
    perms: &'a str,
    default: bool,
    tree: bool,
    mask: MaskRule,
    walk: Walk,
    hard_links: HardLinks,
    /// The account every changed path must belong to; the walk enters only what it can list and search.
    owner: Option<Account>,
    /// The root's file system and mount; the walk never leaves them.
    device: u64,
    mount: u64,
    /// Each changed path, with what it held before, so a failed order puts every one back.
    changed: Vec<Changed>,
    acl: Acl,
}

/// A changed path: its descriptor, the attribute that changed, its bytes and the mode before.
struct Changed {
    fd: OwnedFd,
    attribute: &'static str,
    prior: Option<Vec<u8>>,
    mode: u32,
}

/// Sets the entry on each path where it differs and answers how many paths changed: `0` on a repeat. Each path is read
/// first; a path changes when its entry differs from the wanted permissions, `X` resolved as `setfacl` does, or when its mask
/// cuts the entry. Every change is read back through the same descriptor. A failed write or read-back puts every changed path
/// back to its prior bytes and mode, so a failed order leaves no write behind.
///
/// # Errors
///
/// `host.input_invalid` for an input outside the admitted shape or a tree root that is `/`, a plain file or anything but a
/// folder, and `acl.ensure_failed` for a missing path, a link among the ancestors, or a failed read, walk, change or
/// read-back anywhere in the tree.
pub fn acl_ensure(system: &impl System, input: &serde_json::Value) -> Result<Acl, Failure> {
    let (input, hard_links) = match input {
        serde_json::Value::Object(fields) if fields.contains_key("hard_links") => {
            let mut fields = fields.clone();
            let hard_links = fields.remove("hard_links");
            (serde_json::Value::Object(fields), hard_links)
        }
        _ => (input.clone(), None),
    };
    let input: Input = parse(&input)?;
    let ((Some(name), None) | (None, Some(name))) = (&input.user, &input.group) else {
        return Err(invalid("acl subject"));
    };
    if !absolute(&input.path) || !NAME.is_match(name) || !PERMS.is_match(&input.perms) || input.owner.as_deref().is_some_and(|owner| !NAME.is_match(owner)) {
        return Err(invalid("acl"));
    }
    if input.scope == Scope::Path && (input.walk.is_some() || input.owner.is_some() || input.mask == MaskRule::Keep) {
        return Err(invalid("acl walk, owner or kept mask without the tree scope"));
    }
    // Present at all, `null` included, it takes the tree scope and exactly `skip` or `change`.
    let hard_links = match (input.scope, hard_links.as_ref().map(|value| value.as_str())) {
        (_, None) | (Scope::Tree, Some(Some("skip"))) => HardLinks::Skip,
        (Scope::Path, Some(_)) => return Err(invalid("acl hard links without the tree scope")),
        (Scope::Tree, Some(Some("change"))) => HardLinks::Change,
        (Scope::Tree, Some(_)) => return Err(invalid("acl hard links: skip or change")),
    };
    let failed = |detail: String| Failure::new("acl.ensure_failed", detail);
    let tree = input.scope == Scope::Tree;
    crate::own::outside(system, &input.path, if tree { crate::own::Reach::Below } else { crate::own::Reach::Path })?;
    // A guarded order acts as the account would: a root below an ancestor it may not search is reported and nothing changes,
    // before the root is opened.
    let owner = match input.owner.as_deref() {
        Some(owner) => Some(Account { uid: system.user(owner).map_err(failed)?, groups: system.groups(owner).map_err(failed)? }),
        None => None,
    };
    if let Some(account) = &owner {
        if !reachable(system, &input.path, account).map_err(|error| failed(format!("{}: {error}", input.path)))? {
            let mut acl = Acl { tree, ..Acl::default() };
            acl.skip(Reason::Unreachable, std::path::Path::new(&input.path));
            return Ok(acl);
        }
    }
    let (fd, stat) = match open_root(system, &input.path, input.scope).map_err(|error| failed(format!("{}: {error}", input.path)))? {
        Root::Missing if input.optional => return Ok(Acl { tree, ..Acl::default() }),
        Root::Missing => return Err(failed(format!("{}: not found", input.path))),
        // A tree root that is a link is reported, never followed: the caller asked for a tree that is not there.
        Root::Link if tree => {
            let mut acl = Acl { tree, ..Acl::default() };
            acl.skip(Reason::Link, std::path::Path::new(&input.path));
            return Ok(acl);
        }
        Root::Link => return Ok(Acl::default()),
        Root::Found(fd, stat) => (fd, stat),
    };
    let kind = FileType::from_raw_mode(stat.st_mode);
    if tree {
        let top = rustix::fs::stat(system.root()).map_err(|error| failed(error.to_string()))?;
        if !kind.is_dir() || (top.st_dev, top.st_ino) == (stat.st_dev, stat.st_ino) {
            return Err(invalid("acl tree root"));
        }
    } else if input.default && !kind.is_dir() {
        // Only a folder has a default list: anything else is left as it is.
        return Ok(Acl::default());
    }
    // The subject is resolved only once there is a path its entry applies to.
    let subject = if input.user.is_some() { (USER, system.user(name).map_err(failed)?) } else { (GROUP, system.group(name).map_err(failed)?) };
    let mount = mount_of(&fd, c"").map_err(|error| failed(format!("{}: {error}", input.path)))?;
    let mut run = Run {
        system,
        subject,
        perms: &input.perms,
        default: input.default,
        tree,
        mask: input.mask,
        walk: input.walk.unwrap_or_default(),
        hard_links,
        owner,
        device: stat.st_dev,
        mount,
        changed: Vec::new(),
        acl: Acl { tree, ..Acl::default() },
    };
    let root = PathBuf::from(&input.path);
    let result = if kind.is_dir() { run.folder(&fd, &stat, &root) } else { run.path(&fd, &stat, &root) };
    match result {
        Ok(()) => {
            run.acl.changes = u32::try_from(run.changed.len()).unwrap_or(u32::MAX);
            Ok(run.acl)
        }
        Err(detail) => Err(failed(run.restore(detail))),
    }
}

/// Whether `account` may search the system root and every ancestor of `path`, each opened without following a link,
/// by its mode and access list.
fn reachable(system: &impl System, path: &str, account: &Account) -> std::io::Result<bool> {
    let flags = OFlags::PATH | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC;
    let mut at = rustix::fs::open(system.root(), flags, Mode::empty())?;
    let parts: Vec<&str> = path.trim_start_matches('/').split('/').collect();
    let (_, ancestors) = parts.split_last().ok_or_else(|| std::io::Error::other("no path"))?;
    for part in std::iter::once(None).chain(ancestors.iter().map(Some)) {
        if let Some(part) = part {
            at = match rustix::fs::openat(&at, *part, flags, Mode::empty()) {
                Ok(next) => next,
                // A missing ancestor or a link among them is the root's own answer, as the order opens it.
                Err(rustix::io::Errno::NOENT | rustix::io::Errno::LOOP | rustix::io::Errno::NOTDIR) => return Ok(true),
                Err(error) => return Err(error.into()),
            };
        }
        let stat = rustix::fs::fstat(&at)?;
        // A file system without ACLs, such as ramfs, checks the mode alone.
        let access = match system.xattr(at.as_fd(), ACCESS) {
            Err(error) if error.raw_os_error() == Some(rustix::io::Errno::NOTSUP.raw_os_error()) => None,
            held => held?,
        };
        let list = access.as_deref().map_or_else(|| Ok(List::from_mode(stat.st_mode)), List::decode).map_err(std::io::Error::other)?;
        if !account.may(&list, &stat, 1) {
            return Ok(false);
        }
    }
    Ok(true)
}

/// The root as the walk from `/` found it.
enum Root {
    Missing,
    Link,
    Found(OwnedFd, Stat),
}

/// Opens every ancestor from the system's root with `O_NOFOLLOW`, then the path itself: a link among the ancestors fails, a
/// link at the path answers [`Root::Link`].
fn open_root(system: &impl System, path: &str, scope: Scope) -> std::io::Result<Root> {
    let mut at = rustix::fs::open(system.root(), OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC, Mode::empty())?;
    let parts: Vec<&str> = path.trim_start_matches('/').split('/').collect();
    let (last, ancestors) = parts.split_last().ok_or_else(|| std::io::Error::other("no path"))?;
    for part in ancestors {
        at = match rustix::fs::openat(&at, *part, OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC, Mode::empty()) {
            Ok(next) => next,
            Err(rustix::io::Errno::NOENT) => return Ok(Root::Missing),
            Err(rustix::io::Errno::LOOP) => return Err(std::io::Error::other(format!("{part} is a link among the ancestors"))),
            Err(error) => return Err(error.into()),
        };
    }
    let stat = match rustix::fs::statat(&at, *last, AtFlags::SYMLINK_NOFOLLOW) {
        Ok(stat) => stat,
        Err(rustix::io::Errno::NOENT) => return Ok(Root::Missing),
        Err(error) => return Err(error.into()),
    };
    let kind = FileType::from_raw_mode(stat.st_mode);
    if kind == FileType::Symlink {
        return Ok(Root::Link);
    }
    Ok(Root::Found(open(&at, OsStr::new(last), &stat, if scope == Scope::Tree && kind.is_dir() { Open::List } else { Open::Path })?, stat))
}

/// The mount `name` relative to `at` is on, never through a link; `""` is `at` itself.
fn mount_of(at: impl AsFd, name: &std::ffi::CStr) -> std::io::Result<u64> {
    let flags = AtFlags::SYMLINK_NOFOLLOW | if name.is_empty() { AtFlags::EMPTY_PATH } else { AtFlags::empty() };
    let held = rustix::fs::statx(at, name, flags, rustix::fs::StatxFlags::MNT_ID)?;
    if held.stx_mask & rustix::fs::StatxFlags::MNT_ID.bits() == 0 {
        return Err(std::io::Error::other("the kernel reports no mount id"));
    }
    Ok(held.stx_mnt_id)
}

/// How a path is opened: a folder the walk lists, or any path whose lists alone are read and written.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Open {
    List,
    Path,
}

/// Opens `name` relative to `at`, never through a link, and only when it is still what `stat` read. A folder the walk lists
/// opens for reading; anything else opens as `O_PATH`, which needs no permission on the path and opens no FIFO, socket or
/// device, and its lists are read and written through `/proc/self/fd`.
fn open(at: impl AsFd, name: &OsStr, stat: &Stat, how: Open) -> std::io::Result<OwnedFd> {
    let flags = OFlags::NOFOLLOW | OFlags::CLOEXEC | if how == Open::List { OFlags::RDONLY | OFlags::DIRECTORY } else { OFlags::PATH };
    let fd = rustix::fs::openat(at, name, flags, Mode::empty())?;
    let held = rustix::fs::fstat(&fd)?;
    if (held.st_dev, held.st_ino) != (stat.st_dev, stat.st_ino) {
        return Err(std::io::Error::other("it changed while it was read"));
    }
    Ok(fd)
}

impl<S: System> Run<'_, S> {
    /// The folder `fd` at `name`, then, with the tree scope, every folder and plain file below it, depth first, in name order.
    fn folder(&mut self, fd: &OwnedFd, stat: &Stat, name: &std::path::Path) -> Result<(), String> {
        self.path(fd, stat, name)?;
        if !self.tree || !self.may_list(fd, name)? {
            return Ok(());
        }
        self.entries(fd, name)
    }

    /// With an owner guard, whether that account can list and search the folder `fd` as it is now, as a walk run as it
    /// does after it changed the folder; a folder it cannot is reported. Without one, every folder is listed.
    fn may_list(&mut self, fd: &OwnedFd, name: &std::path::Path) -> Result<bool, String> {
        let Some(account) = &self.owner else {
            return Ok(true);
        };
        let shown = |error: &dyn std::fmt::Display| format!("{}: {error}", name.display());
        let now = rustix::fs::fstat(fd).map_err(|error| shown(&error))?;
        let access = self.system.xattr(fd.as_fd(), ACCESS).map_err(|error| shown(&error))?;
        let list = access.as_deref().map_or_else(|| Ok(List::from_mode(now.st_mode)), List::decode).map_err(|error| shown(&error))?;
        // Listing needs read and each name below needs search, each checked on its own as the kernel does.
        if account.may(&list, &now, 4) && account.may(&list, &now, 1) {
            return Ok(true);
        }
        self.acl.skip(Reason::Inaccessible, name);
        Ok(false)
    }

    /// Every folder and file below the listed folder `fd`, depth first, in name order.
    fn entries(&mut self, fd: &OwnedFd, name: &std::path::Path) -> Result<(), String> {
        let shown = |error: &dyn std::fmt::Display| format!("{}: {error}", name.display());
        let mut children: Vec<CString> = Vec::new();
        let mut entries = Dir::read_from(fd).map_err(|error| shown(&error))?;
        while let Some(entry) = entries.read() {
            let entry = entry.map_err(|error| shown(&error))?;
            let child = entry.file_name();
            if child.to_bytes() != b"." && child.to_bytes() != b".." {
                children.push(child.to_owned());
            }
        }
        children.sort();
        for child in children {
            let named = name.join(OsStr::from_bytes(child.to_bytes()));
            let shown = |error: &dyn std::fmt::Display| format!("{}: {error}", named.display());
            let stat = rustix::fs::statat(fd, child.as_c_str(), AtFlags::SYMLINK_NOFOLLOW).map_err(|error| shown(&error))?;
            let kind = FileType::from_raw_mode(stat.st_mode);
            // A link is never followed or changed.
            if kind == FileType::Symlink {
                self.acl.skip(Reason::Link, &named);
                continue;
            }
            // Folders always; plain files, and FIFOs, sockets and devices when asked, for an access entry only.
            if !kind.is_dir() && self.default {
                continue;
            }
            if !kind.is_dir() && !kind.is_file() && !self.walk.special_files {
                self.acl.skip(Reason::SpecialFile, &named);
                continue;
            }
            // Anything but a folder with another name, of any type, is left: that name may be outside the tree. A plain file
            // changes when asked, as `setfacl -R` changes it; a mount is still left below.
            if !kind.is_dir() && stat.st_nlink > 1 && !(kind.is_file() && self.hard_links == HardLinks::Change) {
                self.acl.skip(Reason::HardLink, &named);
                continue;
            }
            // A mount point, also a bind mount from the same file system, is not entered or changed.
            if stat.st_dev != self.device || mount_of(fd, child.as_c_str()).map_err(|error| shown(&error))? != self.mount {
                self.acl.skip(Reason::Mount, &named);
                continue;
            }
            if kind.is_dir() {
                // The folder changes through a descriptor that needs no permission on it, and is listed only if it may be.
                let probe = open(fd, OsStr::from_bytes(child.to_bytes()), &stat, Open::Path).map_err(|error| shown(&error))?;
                self.path(&probe, &stat, &named)?;
                if self.may_list(&probe, &named)? {
                    let below = open(fd, OsStr::from_bytes(child.to_bytes()), &stat, Open::List).map_err(|error| shown(&error))?;
                    self.entries(&below, &named)?;
                }
            } else {
                let file = open(fd, OsStr::from_bytes(child.to_bytes()), &stat, Open::Path).map_err(|error| shown(&error))?;
                self.path(&file, &stat, &named)?;
            }
        }
        Ok(())
    }

    /// One path: read its list, and where the entry differs, write it and read it back through the same descriptor.
    fn path(&mut self, fd: &OwnedFd, stat: &Stat, name: &std::path::Path) -> Result<(), String> {
        let shown = |error: &dyn std::fmt::Display| format!("{}: {error}", name.display());
        let folder = FileType::from_raw_mode(stat.st_mode).is_dir();
        if self.default && !folder {
            return Ok(());
        }
        if self.owner.as_ref().is_some_and(|account| account.uid != stat.st_uid) {
            self.acl.skip(Reason::ForeignOwner, name);
            return Ok(());
        }
        let mode = stat.st_mode;
        let attribute = if self.default { DEFAULT } else { ACCESS };
        let access = self.system.xattr(fd.as_fd(), ACCESS).map_err(|error| shown(&error))?;
        let access_list = access.as_deref().map_or_else(|| Ok(List::from_mode(mode)), List::decode).map_err(|error| shown(&error))?;
        // `X` is search on a folder and where the mode has an execute bit; `setfacl` also takes one in any entry of the
        // list, the mask included, even where the mask hides it.
        let executable = self.mask != MaskRule::Widen && access_list.0.iter().any(|(_, _, perm)| perm & 1 != 0);
        let want = bits(self.perms, if executable { mode | 0o100 } else { mode });
        let prior = if self.default { self.system.xattr(fd.as_fd(), DEFAULT).map_err(|error| shown(&error))? } else { access };
        let list = match (&prior, self.default) {
            (Some(bytes), _) => List::decode(bytes).map_err(|error| shown(&error))?,
            (None, false) => access_list,
            // The first default entry of a folder starts a default list: it is seeded from the access list (owner, group,
            // other, and the group-class bits as the mask), so every other subject keeps what new files inherit.
            (None, true) => {
                let base = |tag: u16| access_list.get(tag, UNDEFINED).ok_or_else(|| shown(&"no owner, group or other entry"));
                // `setfacl` starts it from the owner, group and other entries alone, and sets the mask by its own rule.
                let group = base(GROUP_OBJ)?;
                let mut seed = List(vec![(USER_OBJ, UNDEFINED, base(USER_OBJ)?), (GROUP_OBJ, UNDEFINED, group), (OTHER, UNDEFINED, base(OTHER)?)]);
                if self.mask == MaskRule::Widen {
                    seed.set(MASK, UNDEFINED, access_list.mask().unwrap_or(group));
                }
                seed
            }
        };
        let wanted = match self.mask {
            MaskRule::Widen => {
                if list.holds(self.subject, want) {
                    return Ok(());
                }
                self.widened(&list, want).map_err(|error| shown(&error))?
            }
            MaskRule::Keep | MaskRule::Recalculate => {
                let mut wanted = list.clone();
                wanted.set(self.subject.0, self.subject.1, want);
                let group = wanted.get(GROUP_OBJ, UNDEFINED).ok_or_else(|| shown(&"no group entry"))?;
                let mask = if self.mask == MaskRule::Keep { wanted.mask().unwrap_or(group) } else { wanted.union() };
                wanted.set(MASK, UNDEFINED, mask);
                if wanted == list {
                    return Ok(());
                }
                wanted
            }
        };
        let fd = fd.try_clone().map_err(|error| shown(&error))?;
        self.changed.push(Changed { fd, attribute, prior, mode });
        let fd = &self.changed.last().expect("just pushed").fd;
        self.system.set_xattr(fd.as_fd(), attribute, Some(&wanted.encode())).map_err(|error| shown(&error))?;
        // An account that is not in the path's group loses setgid when it writes the access list, as the kernel clears it.
        let setgid = 0o2000;
        let cleared = !self.default && mode & setgid != 0 && self.owner.as_ref().is_some_and(|account| !account.groups.contains(&stat.st_gid));
        if cleared {
            let now = rustix::fs::fstat(fd).map_err(|error| shown(&error))?;
            chmod(fd.as_fd(), now.st_mode & 0o7777 & !setgid).map_err(|error| shown(&error))?;
        }
        let expected = if cleared { mode & !setgid } else { mode };
        // Read back: the list is the one written, and the owner and other bits of the mode are as expected.
        let held = self.system.xattr(fd.as_fd(), attribute).map_err(|error| shown(&error))?;
        let after = rustix::fs::fstat(fd).map_err(|error| shown(&error))?;
        if held.as_deref().map(List::decode) != Some(Ok(wanted)) || after.st_mode & 0o7707 != expected & 0o7707 {
            return Err(shown(&"read-back"));
        }
        Ok(())
    }

    /// `list` with the entry set and the mask widened, which is shared by every group-class entry and written explicitly. It
    /// only widens, by the bits this entry needs. For one path it widens only where no other entry holds a bit the mask cut;
    /// a tree grant may widen it so the entry takes effect, as `setfacl -R -m` does.
    fn widened(&self, list: &List, want: u16) -> Result<List, &'static str> {
        let others = list.others(self.subject);
        let current = list.mask().unwrap_or_else(|| others.iter().fold(0, |held, (_, _, perm)| held | perm));
        let widened = current | want;
        if !self.tree && list.mask().is_some() && others.iter().any(|(_, _, perm)| perm & current != perm & widened) {
            return Err("the mask would widen another entry's permissions");
        }
        let mut wanted = list.clone();
        wanted.set(self.subject.0, self.subject.1, want);
        wanted.set(MASK, UNDEFINED, widened);
        Ok(wanted)
    }

    /// Puts every changed path back to its prior bytes and mode, last first, and answers the failure's detail.
    fn restore(&mut self, detail: String) -> String {
        let mut detail = detail;
        for changed in self.changed.drain(..).rev() {
            let back = self.system.set_xattr(changed.fd.as_fd(), changed.attribute, changed.prior.as_deref()).and_then(|()| {
                if changed.attribute == ACCESS {
                    chmod(changed.fd.as_fd(), changed.mode & 0o7777)
                } else {
                    Ok(())
                }
            });
            if let Err(error) = back {
                let _ = write!(detail, "; a path could not be put back: {error}");
            }
        }
        detail
    }
}

/// `perms` as `r=4, w=2, x=1` for a path of `mode` (`st_mode`): `X` is search on a folder, and on a file only when some
/// execute bit is set.
fn bits(perms: &str, mode: u32) -> u16 {
    let search = mode & 0o170_000 == 0o040_000 || mode & 0o111 != 0;
    perms.chars().zip([4, 2, 1]).map(|(bit, value)| if bit == 'r' || bit == 'w' || bit == 'x' || (bit == 'X' && search) { value } else { 0 }).sum()
}

/// The path that names an `O_PATH` descriptor's own file, or `None` for a descriptor the `f*` calls take.
fn proc_path(fd: BorrowedFd<'_>) -> std::io::Result<Option<String>> {
    use std::os::fd::AsRawFd as _;
    Ok(rustix::fs::fcntl_getfl(fd)?.contains(OFlags::PATH).then(|| format!("/proc/self/fd/{}", fd.as_raw_fd())))
}

/// A descriptor's attribute, `None` when it has none, in a buffer of exactly its size.
pub(crate) fn read_xattr(fd: BorrowedFd<'_>, name: &str) -> std::io::Result<Option<Vec<u8>>> {
    let path = proc_path(fd)?;
    let get = |buffer: &mut [u8]| match &path {
        Some(path) => rustix::fs::getxattr(path.as_str(), name, buffer),
        None => rustix::fs::fgetxattr(fd, name, buffer),
    };
    loop {
        let size = match get(&mut []) {
            Ok(size) => size,
            Err(rustix::io::Errno::NODATA) => return Ok(None),
            Err(error) => return Err(error.into()),
        };
        let mut buffer = vec![0_u8; size];
        match get(&mut buffer[..]) {
            Ok(length) if length == size => return Ok(Some(buffer)),
            // The attribute changed size between the two calls: ask again.
            Ok(_) | Err(rustix::io::Errno::RANGE) => {}
            Err(rustix::io::Errno::NODATA) => return Ok(None),
            Err(error) => return Err(error.into()),
        }
    }
}

/// Sets a descriptor's attribute to `value`, or removes it for `None`.
pub(crate) fn write_xattr(fd: BorrowedFd<'_>, name: &str, value: Option<&[u8]>) -> std::io::Result<()> {
    let path = proc_path(fd)?;
    let done = match (value, &path) {
        (Some(bytes), Some(path)) => rustix::fs::setxattr(path.as_str(), name, bytes, rustix::fs::XattrFlags::empty()),
        (Some(bytes), None) => rustix::fs::fsetxattr(fd, name, bytes, rustix::fs::XattrFlags::empty()),
        (None, Some(path)) => rustix::fs::removexattr(path.as_str(), name),
        (None, None) => rustix::fs::fremovexattr(fd, name),
    };
    match done {
        Ok(()) => Ok(()),
        // Removing an attribute that is not there leaves the path as asked.
        Err(rustix::io::Errno::NODATA) if value.is_none() => Ok(()),
        Err(error) => Err(error.into()),
    }
}

/// Sets a descriptor's permission bits, also of an `O_PATH` descriptor.
fn chmod(fd: BorrowedFd<'_>, mode: u32) -> std::io::Result<()> {
    match proc_path(fd)? {
        Some(path) => rustix::fs::chmod(path.as_str(), Mode::from_raw_mode(mode)),
        None => rustix::fs::fchmod(fd, Mode::from_raw_mode(mode)),
    }
    .map_err(std::io::Error::from)
}
