//! `git.export.scan`: whether the objects between two commits hold a source value or a private key.

use std::collections::HashSet;
use std::path::{Path, PathBuf};

use serde::Deserialize;
use serde_json::Value;

use crate::{
    commit, invalid, parse, path, require_repository, Beneath, Failure, NodeSystem, LOCAL_SECONDS,
    OUTPUT_LIMIT,
};

const FAILED: &str = "git.export_failed";
const UNAVAILABLE: &str = "git.export_unavailable";
/// A value shorter than this matches by chance. It is skipped.
const MINIMUM: usize = 16;
/// How much of one source file is read. The rest is not a value.
const SOURCE_BYTES: u64 = 1 << 20;
/// How much of a proposed body is read.
const BODY_LIMIT: usize = 65_536;
/// A private-key body, with its white space removed, must be at least this long.
const PRIVATE_KEY_BODY: usize = 100;
const SOURCES: usize = 64;
/// The most objects one range may name. More than this fails closed.
const MAX_OBJECTS: usize = 100_000;
/// The most bytes of one object. A larger object fails closed before it is stored.
const MAX_OBJECT: usize = 8 * 1024 * 1024;
/// The most bytes of one Git listing, `rev-list` or `ls-tree`.
const MAX_LISTING: usize = 16 * 1024 * 1024;
/// Standard error kept from one Git call. Past this the call is killed.
const STDERR_CAP: usize = 64 * 1024;

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct ExportInput {
    /// The admitted directory. Every repository, source and discovery path is opened beneath it.
    root: String,
    repository: String,
    head: String,
    start: String,
    /// The workspace account. Git and the proposed body run as this uid and gid.
    user: User,
    /// SHA-256 of the sorted unique object ids the caller expects, one id and a newline each.
    objects_sha256: String,
    #[serde(default)]
    sources: Vec<Source>,
    /// A path inside the repository whose bytes are scanned with the objects. Left out, or absent, no body is scanned.
    #[serde(default, deserialize_with = "crate::given")]
    body: Option<String>,
    /// When set, the scan must find at least one inner machine under this directory.
    #[serde(default, deserialize_with = "crate::given")]
    discover: Option<Discover>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct User {
    uid: u32,
    gid: u32,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Discover {
    path: String,
    /// A child directory counts only when its name contains this fragment.
    #[serde(default, deserialize_with = "crate::given")]
    contains: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Source {
    path: String,
    kind: Kind,
    /// Left out, a confirmed absence is skipped. `required` must be a plain file.
    #[serde(default)]
    presence: Presence,
    /// `inner` is a path relative to each discovered child. Left out, `path` is absolute inside `root`.
    #[serde(default)]
    scope: Scope,
}

/// Where a source path is read from.
#[derive(Debug, Clone, Copy, Default, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
enum Scope {
    /// An absolute path inside the admitted directory.
    #[default]
    Copy,
    /// A relative path under each directory `discover` accepts.
    Inner,
}

/// Whether a missing source is a skip or an incomplete scan.
#[derive(Debug, Clone, Copy, Default, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
enum Presence {
    #[default]
    Optional,
    Required,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "lowercase")]
enum Kind {
    File,
    Env,
    Wireguard,
}

/// What `git.export.scan` answers. A refused verdict is the whole result: the count is how many hits remain after the
/// start tree's public values are dropped, and neither field holds a value, a line or a file's bytes.
#[derive(Debug, PartialEq, Eq, serde::Serialize)]
pub struct Export {
    /// `clean` when `count` is 0, otherwise `refused`.
    pub verdict: &'static str,
    /// The hits, in the scan's order: each source value's first occurrence in an object or the body, then each private-key
    /// block. A value the start tree already holds is not a hit.
    pub count: u32,
}

/// Reads the objects `start..head` would publish and the source files the order names. It answers `clean` or `refused`
/// and a count. It writes nothing and returns no value, no matched line and no file bytes.
///
/// # Errors
///
/// `git.input_invalid`, `git.repository_missing`, `git.repository_refused`, `git.export_unavailable`,
/// `git.export_failed`, `git.read_timeout`, `git.read_failed` or `git.run_failed`. A detail is one fixed sentence, never
/// Git's own text and never a key the repository set.
pub fn export_scan(system: &NodeSystem, input: &Value) -> Result<Export, Failure> {
    scan(system, input).map_err(|failure| exposed(&failure))
}

/// The system `git.export.scan` runs on: bound to the order's `root`, stopped at `deadline`, with Git's standard error capped.
///
/// # Errors
///
/// `git.input_invalid` when `root` is missing or not a directory. The detail is one fixed sentence.
pub fn bind_export(
    blobs: impl Into<std::path::PathBuf>,
    deadline: std::time::Instant,
    input: &Value,
) -> Result<NodeSystem, Failure> {
    bind(blobs, deadline, input).map_err(|failure| exposed(&failure))
}

fn bind(
    blobs: impl Into<std::path::PathBuf>,
    deadline: std::time::Instant,
    input: &Value,
) -> Result<NodeSystem, Failure> {
    let root = input
        .get("root")
        .and_then(Value::as_str)
        .ok_or_else(|| invalid("root is not a directory"))?;
    let root = path(root, "root")?;
    let meta = std::fs::symlink_metadata(&root).map_err(|_| invalid("root is not a directory"))?;
    if meta.file_type().is_symlink() || !meta.is_dir() {
        return Err(invalid("root is not a directory"));
    }
    // The handle stays open for the scan. Later reads use it, so a renamed ancestor cannot retarget them.
    let opened = crate::open_directory(&root)?;
    Ok(NodeSystem::new(blobs)
        .until(deadline)
        .beneath(root)
        .hold(opened)
        .limit_stderr(STDERR_CAP))
}

/// One fixed sentence for each code, so a log of the failure cannot carry the repository's text.
fn exposed(failure: &Failure) -> Failure {
    let detail = match failure.code {
        "git.input_invalid" => "the input does not match the action",
        "git.repository_missing" => "the repository is not there",
        "git.repository_refused" => "the repository is refused",
        "git.read_timeout" => "stopped at the order's budget",
        UNAVAILABLE => "the export cannot be scanned",
        _ => "the export scan failed",
    };
    Failure::new(failure.code, detail)
}

fn scan(system: &NodeSystem, input: &Value) -> Result<Export, Failure> {
    let input: ExportInput = parse(input)?;
    if input.sources.len() > SOURCES {
        return Err(invalid("sources holds at most 64 files"));
    }
    if input.user.uid == 0 || input.user.gid == 0 {
        return Err(invalid("user is not a non-root account"));
    }
    digest_field(&input.objects_sha256)?;
    let root = path(&input.root, "root")?;
    let bound = system
        .root()
        .ok_or_else(|| Failure::new(FAILED, "the scan is not bound to a directory"))?;
    same_directory(&root, bound)?;
    let system = system.pin_directory(&root)?;
    let repository = path(&input.repository, "repository")?;
    no_wildcard(&repository)?;
    relative_under(&root, &repository)?;
    let head = commit(&input.head)?;
    let start = commit(&input.start)?;
    let user = system.as_user(input.user.uid, input.user.gid);
    user.within_budget()?;
    if !user.exists(UNAVAILABLE, &repository)? {
        return Err(Failure::new(
            "git.repository_missing",
            "the repository is not there",
        ));
    }
    require_repository(&user, FAILED, &repository, crate::Kind::Root)?;
    no_wildcard(&repository)?;
    relative_under(&root, &repository)?;
    // Source files are read as the executor; Git and the proposed body run as `user`.
    let values = sources(&system, &root, &input.sources, input.discover.as_ref())?;
    let body = input
        .body
        .as_deref()
        .map(|body| read_body(&user, &root, &repository, body))
        .transpose()?
        .flatten();
    if !commit_exists(&user, &repository, head)? || !commit_exists(&user, &repository, start)? {
        return Err(Failure::new(
            UNAVAILABLE,
            "the head or the start is not a commit in the repository",
        ));
    }
    let objects = checked_objects(&user, &repository, head, start, &input.objects_sha256)?;
    // The signed deadline covers the walk, not only the Git calls above it.
    user.mark("objects");
    user.within_budget()?;
    let (counts, mut count) = tally(&user, &repository, &objects, &values, body.as_deref())?;
    let shown = public(&user, &repository, start, &values, &counts)?;
    for (index, hits) in counts.iter().enumerate() {
        if !shown.contains(&index) {
            count = count
                .checked_add(*hits)
                .ok_or_else(|| Failure::new(FAILED, "the count does not fit"))?;
        }
    }
    // A scan that found nothing still must not answer after the deadline.
    user.mark("verdict");
    user.within_budget()?;
    Ok(Export {
        verdict: if count == 0 { "clean" } else { "refused" },
        count,
    })
}

/// Hits in the named objects and the proposed body. Each value is checked against the deadline on its own.
fn tally(
    system: &NodeSystem,
    repository: &Path,
    objects: &[String],
    values: &[Vec<u8>],
    body: Option<&[u8]>,
) -> Result<(Vec<u32>, u32), Failure> {
    let mut counts = vec![0_u32; values.len()];
    let mut keys = 0_u32;
    for id in objects {
        system.within_budget()?;
        let (kind, data) = object(system, repository, id)?;
        for (index, value) in values.iter().enumerate() {
            // The match itself can outlast the order. Checked per value, not only per object.
            system.mark("match");
            system.within_budget()?;
            if find_at(&data, value).is_some() {
                bump(&mut counts[index])?;
            }
        }
        if matches!(kind.as_str(), "blob" | "commit") {
            system.mark("match");
            system.within_budget()?;
            keys = keys
                .checked_add(private_key_count(&data))
                .ok_or_else(|| Failure::new(FAILED, "the count does not fit"))?;
        }
    }
    if let Some(body) = body {
        for (index, value) in values.iter().enumerate() {
            system.mark("match");
            system.within_budget()?;
            if find_at(body, value).is_some() {
                bump(&mut counts[index])?;
            }
        }
    }
    Ok((counts, keys))
}

fn bump(slot: &mut u32) -> Result<(), Failure> {
    *slot = slot
        .checked_add(1)
        .ok_or_else(|| Failure::new(FAILED, "the count does not fit"))?;
    Ok(())
}

pub(crate) fn digest_field(value: &str) -> Result<(), Failure> {
    if value.len() == 64
        && value
            .bytes()
            .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
    {
        Ok(())
    } else {
        Err(invalid("objects_sha256 is not a sha256 digest"))
    }
}

/// `safe.directory` reads `*` as every repository, so a path that contains one is refused.
fn no_wildcard(path: &Path) -> Result<(), Failure> {
    if path.components().any(|part| part.as_os_str() == "*") {
        Err(invalid(
            "repository has no `*` component, which safe.directory reads as a wildcard",
        ))
    } else {
        Ok(())
    }
}

/// SHA-256 of the sorted unique ids, each followed by a newline, as the publish's bundle check computes it.
fn object_digest(ids: &[String]) -> String {
    use sha2::Digest;
    let mut ordered: Vec<&str> = ids.iter().map(String::as_str).collect();
    ordered.sort_unstable();
    ordered.dedup();
    let mut hasher = sha2::Sha256::new();
    for id in &ordered {
        hasher.update(id.as_bytes());
        hasher.update(b"\n");
    }
    hex(&hasher.finalize())
}

pub(crate) fn checked_objects(
    system: &NodeSystem,
    repository: &Path,
    head: &str,
    start: &str,
    digest: &str,
) -> Result<Vec<String>, Failure> {
    let objects = rev_list(system, repository, head, start)?;
    if objects.len() > MAX_OBJECTS {
        return Err(Failure::new(
            UNAVAILABLE,
            "the export is larger than the scan allows",
        ));
    }
    if object_digest(&objects) != digest {
        return Err(Failure::new(UNAVAILABLE, "the object set does not match the order"));
    }
    Ok(objects)
}

/// Source values in the order the files are named, then the order each file yields them. The first copy of a byte
/// string wins. A missing optional file, a link and a value under 16 bytes are skipped. A required file that is not
/// there, and any source that cannot be read, fail closed.
///
/// Copy sources are absolute paths inside `root`. When `discover` is set, each inner source is read under every
/// matching child. A discover block with no inner source is incomplete, and so is a child list that matches nothing.
fn sources(
    system: &NodeSystem,
    root: &Path,
    listed: &[Source],
    discover: Option<&Discover>,
) -> Result<Vec<Vec<u8>>, Failure> {
    system.within_budget()?;
    let mut values = Vec::new();
    let mut seen = HashSet::new();
    for source in listed {
        if source.scope == Scope::Inner {
            continue;
        }
        system.mark("sources");
        system.within_budget()?;
        let file = path(&source.path, "source")?;
        take(
            system,
            root,
            &file,
            &source.kind,
            source.presence,
            &mut values,
            &mut seen,
        )?;
    }
    match discover {
        Some(spec) => inner_sources(system, root, spec, listed, &mut values, &mut seen)?,
        None if listed.iter().any(|source| source.scope == Scope::Inner) => {
            return Err(invalid("an inner source needs discover"));
        }
        None => {}
    }
    Ok(values)
}

/// Inner sources from the order, read under each real child of `spec` whose name matches. The child list alone is not
/// coverage: with no inner source the scan is incomplete.
fn inner_sources(
    system: &NodeSystem,
    root: &Path,
    spec: &Discover,
    listed: &[Source],
    values: &mut Vec<Vec<u8>>,
    seen: &mut HashSet<Vec<u8>>,
) -> Result<(), Failure> {
    if let Some(fragment) = &spec.contains {
        let plain = !fragment.is_empty()
            && fragment.len() <= 32
            && fragment
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-');
        if !plain {
            return Err(invalid("discover.contains is not a name fragment"));
        }
    }
    let inners: Vec<&Source> = listed
        .iter()
        .filter(|source| source.scope == Scope::Inner)
        .collect();
    if inners.is_empty() {
        return Err(Failure::new(
            UNAVAILABLE,
            "the nested copy shows no inner machine",
        ));
    }
    for source in &inners {
        relative_parts(&source.path)?;
    }
    let directory = path(&spec.path, "discover")?;
    relative_under(root, &directory)?;
    let children = child_directories(system, root, &directory)?;
    let mut found = 0_u32;
    for name in children {
        if let Some(fragment) = &spec.contains {
            if !name.to_string_lossy().contains(fragment.as_str()) {
                continue;
            }
        }
        // A name match is not a machine. The child counts only when an inner source is a plain file there.
        system.reading("discover")?;
        if !child_has_source(system, root, &directory, &name, &inners)? {
            continue;
        }
        found = found.saturating_add(1);
        for source in &inners {
            let file = directory.join(&name).join(&source.path);
            take(
                system,
                root,
                &file,
                &source.kind,
                source.presence,
                values,
                seen,
            )?;
        }
    }
    if found == 0 {
        return Err(Failure::new(
            UNAVAILABLE,
            "the nested copy shows no inner machine",
        ));
    }
    Ok(())
}

/// At least one inner source of the order is a plain file in this child. A missing file, a link or a directory is not.
/// An error stating the source, including access and I/O, fails the scan.
fn child_has_source(
    system: &NodeSystem,
    root: &Path,
    directory: &Path,
    name: &std::ffi::OsStr,
    inners: &[&Source],
) -> Result<bool, Failure> {
    for source in inners {
        let relative = relative_under(root, &directory.join(name).join(&source.path))?;
        match system.plain_file(&relative) {
            Ok(Some(true)) => return Ok(true),
            Ok(Some(false) | None) => {}
            Err(failure) => return Err(failure),
        }
    }
    Ok(false)
}

fn take(
    system: &NodeSystem,
    root: &Path,
    file: &Path,
    kind: &Kind,
    presence: Presence,
    values: &mut Vec<Vec<u8>>,
    seen: &mut HashSet<Vec<u8>>,
) -> Result<(), Failure> {
    let relative = relative_under(root, file)?;
    let raw = match system.read_beneath(
        root,
        &relative,
        usize::try_from(SOURCE_BYTES).expect("source limit fits"),
    ) {
        Ok(Beneath::Bytes(raw)) => raw,
        Ok(Beneath::Missing | Beneath::NotPlain) if presence == Presence::Optional => return Ok(()),
        Ok(Beneath::Missing | Beneath::NotPlain) => {
            return Err(Failure::new(
                UNAVAILABLE,
                "a required source is not a plain file",
            ));
        }
        Err(failure) if failure.code == "git.read_timeout" => return Err(failure),
        Err(_) => return Err(Failure::new(UNAVAILABLE, "a source could not be read")),
    };
    // The bytes are in hand. A budget spent while they were read is still a timeout, not a clean verdict.
    system.reading("source")?;
    for value in kind_values(kind, &raw) {
        let bytes = value.into_bytes();
        if bytes.len() < MINIMUM || !seen.insert(bytes.clone()) {
            continue;
        }
        values.push(bytes);
    }
    Ok(())
}

fn kind_values(kind: &Kind, raw: &[u8]) -> Vec<String> {
    let text = String::from_utf8_lossy(raw);
    match kind {
        Kind::Env => env_values(&text)
            .into_iter()
            .map(|(_, value)| value)
            .collect(),
        Kind::Wireguard => wireguard_values(&text),
        Kind::File => {
            let mut values = vec![text.trim().to_owned()];
            values.extend(text.lines().map(|line| line.trim().to_owned()));
            values
        }
    }
}

/// Each value of a `KEY=VALUE` line, a commented-out line included, with quotes and an inline comment removed.
fn env_values(text: &str) -> Vec<(String, String)> {
    let mut out = Vec::new();
    for mut line in text.lines() {
        line = line.trim();
        if let Some(rest) = line.strip_prefix('#') {
            line = rest.trim();
        }
        let Some(value) = env_assignment(line) else {
            continue;
        };
        let Some(name) = line.split('=').next() else {
            continue;
        };
        let name = name.replace("export", "").trim().to_owned();
        let value = if matches!(value.chars().next(), Some('"' | '\'')) {
            let quote = value.chars().next().unwrap_or('"');
            let inner = &value[1..];
            match inner.find(quote) {
                Some(end) => inner[..end].to_owned(),
                None => inner.to_owned(),
            }
        } else {
            strip_inline_comment(value)
        };
        out.push((name, value));
    }
    out
}

/// The value of one assignment, when the line is `export KEY=VALUE` or `KEY=VALUE`.
fn env_assignment(line: &str) -> Option<&str> {
    let rest = match line.strip_prefix("export") {
        Some(rest) if rest.starts_with(|byte: char| byte.is_whitespace()) => rest.trim_start(),
        _ => line,
    };
    let (name, value) = rest.split_once('=')?;
    let name = name.trim_end();
    let mut bytes = name.bytes();
    let first = bytes.next()?;
    if !(first.is_ascii_alphabetic() || first == b'_')
        || !bytes.all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'.' | b'-'))
        || name.bytes().any(|byte| byte.is_ascii_whitespace())
    {
        return None;
    }
    Some(value.trim_start())
}

/// Python's `\s`: Unicode white space, plus the file separators `str.isspace` counts and Rust's `is_whitespace` does not.
fn python_space(ch: char) -> bool {
    ch.is_whitespace() || ('\u{1c}'..='\u{1f}').contains(&ch)
}

fn strip_inline_comment(value: &str) -> String {
    let mut chars = value.char_indices().peekable();
    while let Some((index, ch)) = chars.next() {
        if !python_space(ch) {
            continue;
        }
        let mut ahead = chars.clone();
        while ahead.peek().is_some_and(|(_, next)| python_space(*next)) {
            ahead.next();
        }
        if ahead.peek().is_some_and(|(_, next)| *next == '#') {
            return value[..index].to_owned();
        }
    }
    value.to_owned()
}

fn wireguard_values(text: &str) -> Vec<String> {
    text.lines()
        .filter_map(|line| {
            let line = line.trim();
            let rest = line
                .strip_prefix("PrivateKey")
                .or_else(|| line.strip_prefix("PresharedKey"))?;
            let rest = rest.trim_start();
            let rest = rest.strip_prefix('=')?;
            let value = rest.split_whitespace().next()?;
            Some(value.to_owned())
        })
        .collect()
}

/// The proposed body, opened beneath the admitted directory as the workspace user and read from that handle.
/// A confirmed absence is `Ok(None)`. A link, a directory or a failed read stays an error.
fn read_body(
    system: &NodeSystem,
    root: &Path,
    repository: &Path,
    relative: &str,
) -> Result<Option<Vec<u8>>, Failure> {
    relative_parts(relative).map_err(|_| invalid("body is not a path inside the repository"))?;
    let relative = relative_under(root, &repository.join(relative))?;
    match system.read_beneath(root, &relative, BODY_LIMIT) {
        Ok(Beneath::Bytes(bytes)) => Ok(Some(bytes)),
        Ok(Beneath::Missing) => Ok(None),
        Ok(Beneath::NotPlain) => Err(Failure::new(
            UNAVAILABLE,
            "the proposed body is not a plain file",
        )),
        Err(failure) if failure.code == "git.read_timeout" => Err(failure),
        Err(_) => Err(Failure::new(
            UNAVAILABLE,
            "the proposed body could not be read",
        )),
    }
}

fn same_directory(left: &Path, right: &Path) -> Result<(), Failure> {
    // The opened handle is the directory. A renamed ancestor still names the same path string.
    if left == right {
        return Ok(());
    }
    let left = std::fs::canonicalize(left)
        .map_err(|_| Failure::new(UNAVAILABLE, "the admitted directory is not there"))?;
    let right = std::fs::canonicalize(right)
        .map_err(|_| Failure::new(UNAVAILABLE, "the admitted directory is not there"))?;
    if left == right {
        Ok(())
    } else {
        Err(invalid("root is not the admitted directory"))
    }
}

/// `full` as a path beneath `root`, with no `.` or `..` component. The opened handle resolves it; the path is not walked again.
fn relative_under(root: &Path, full: &Path) -> Result<PathBuf, Failure> {
    let relative = full
        .strip_prefix(root)
        .map_err(|_| invalid("the path is outside the admitted directory"))?;
    if relative
        .components()
        .any(|part| !matches!(part, std::path::Component::Normal(_)))
    {
        return Err(invalid("the path is outside the admitted directory"));
    }
    Ok(relative.to_path_buf())
}

fn relative_parts(relative: &str) -> Result<(), Failure> {
    if relative.is_empty()
        || relative.starts_with('/')
        || relative
            .bytes()
            .any(|byte| byte == 0 || byte == b'\n' || byte == b'\r')
        || relative
            .split('/')
            .any(|part| part.is_empty() || part == "." || part == "..")
    {
        Err(invalid("the path is not a relative path"))
    } else {
        Ok(())
    }
}

fn errno_location() -> *mut i32 {
    // SAFETY: `errno` is a process-wide location the C library owns.
    unsafe { libc::__errno_location() }
}

/// Real child directories of `path`, opened from the admitted handle without following a link. Names are the directory's own.
/// `EACCES`, `EIO`, a failed open, or a failed read fails `git.read_failed`. A missing directory is absence.
fn child_directories(
    system: &NodeSystem,
    root: &Path,
    path: &Path,
) -> Result<Vec<std::ffi::OsString>, Failure> {
    use std::os::fd::IntoRawFd;
    use std::os::unix::ffi::OsStrExt;
    let absent = || Failure::new(UNAVAILABLE, "the nested copy shows no inner machine");
    system.reading("discover")?;
    let relative = relative_under(root, path)?;
    let directory = match system.open_held(&relative) {
        Ok(directory) => directory,
        Err(failure) if failure.detail == crate::DIRECTORY_MISSING => return Err(absent()),
        Err(failure) => return Err(failure),
    };
    // `fdopendir` owns the descriptor from here. `closedir` releases it.
    let raw = directory.into_raw_fd();
    // SAFETY: `fdopendir` takes ownership of a directory descriptor this function opened.
    let dir = unsafe { libc::fdopendir(raw) };
    if dir.is_null() {
        // SAFETY: `fdopendir` failed, so the descriptor is still owned here.
        unsafe { libc::close(raw) };
        return Err(Failure::new(
            "git.read_failed",
            "the directory could not be read",
        ));
    }
    let mut names = Vec::new();
    loop {
        // SAFETY: `errno` is cleared before `readdir`, which sets it on failure.
        unsafe { *errno_location() = 0 };
        // SAFETY: `readdir` walks the directory this function owns.
        let entry = unsafe { libc::readdir(dir) };
        if entry.is_null() {
            // SAFETY: `errno` reports whether `readdir` failed or the walk ended.
            let error = unsafe { *errno_location() };
            if error != 0 {
                // SAFETY: `closedir` releases the directory this function owns.
                unsafe { libc::closedir(dir) };
                return Err(Failure::new(
                    "git.read_failed",
                    "the directory could not be read",
                ));
            }
            break;
        }
        // SAFETY: `readdir` returned an entry.
        let item = unsafe { &*entry };
        // SAFETY: `d_name` is a NUL-terminated name.
        let name = unsafe { std::ffi::CStr::from_ptr(item.d_name.as_ptr()) };
        let bytes = name.to_bytes();
        if bytes == b"." || bytes == b".." {
            continue;
        }
        if let Err(failure) = system.reading("discover") {
            // SAFETY: `closedir` releases the directory this function owns.
            unsafe { libc::closedir(dir) };
            return Err(failure);
        }
        // SAFETY: `dirfd` returns the descriptor of the open directory.
        let dirfd = unsafe { libc::dirfd(dir) };
        let mut stat = std::mem::MaybeUninit::<libc::stat>::uninit();
        // SAFETY: `fstatat` with `AT_SYMLINK_NOFOLLOW` stats the entry itself.
        let rc = unsafe {
            libc::fstatat(
                dirfd,
                name.as_ptr(),
                stat.as_mut_ptr(),
                libc::AT_SYMLINK_NOFOLLOW,
            )
        };
        if rc < 0 {
            // SAFETY: `errno` is the `fstatat` failure. A vanished entry is absence. Access and I/O fail the scan.
            let error = unsafe { *errno_location() };
            let failure = walk_failure(error);
            if failure.code == UNAVAILABLE {
                continue;
            }
            // SAFETY: `closedir` releases the directory this function owns.
            unsafe { libc::closedir(dir) };
            return Err(failure);
        }
        // SAFETY: `fstatat` succeeded, so `stat` is initialized.
        let stat = unsafe { stat.assume_init() };
        if stat.st_mode & libc::S_IFMT == libc::S_IFDIR {
            names.push(std::ffi::OsStr::from_bytes(bytes).to_os_string());
        }
    }
    // SAFETY: `closedir` releases the directory this function owns.
    unsafe { libc::closedir(dir) };
    Ok(names)
}

/// A directory walk that did not finish. Only `ENOENT` is absence. `EACCES`, `EIO`, and every other errno fail the scan.
fn walk_failure(errno: i32) -> Failure {
    if errno == libc::ENOENT {
        Failure::new(UNAVAILABLE, "the nested copy shows no inner machine")
    } else {
        Failure::new("git.read_failed", "the directory could not be read")
    }
}

fn commit_exists(system: &NodeSystem, repository: &Path, id: &str) -> Result<bool, Failure> {
    let peeled = format!("{id}^{{commit}}");
    let ran = system.git(
        LOCAL_SECONDS,
        repository,
        &[
            "--no-replace-objects",
            "rev-parse",
            "--verify",
            "--quiet",
            "--end-of-options",
            &peeled,
        ],
    )?;
    match ran.code {
        Some(0) => Ok(true),
        Some(_) => Ok(false),
        None => Err(Failure::new(FAILED, "git failed")),
    }
}

fn rev_list(
    system: &NodeSystem,
    repository: &Path,
    head: &str,
    start: &str,
) -> Result<Vec<String>, Failure> {
    let bytes = git_ok(
        system,
        repository,
        &["rev-list", "--objects", head, "--not", start, "--"],
        MAX_LISTING,
    )?;
    let mut ids = Vec::new();
    for line in bytes.split(|byte| *byte == b'\n') {
        if line.is_empty() {
            continue;
        }
        let id = line.split(|byte| *byte == b' ').next().unwrap_or(line);
        let id = std::str::from_utf8(id)
            .map_err(|_| Failure::new(FAILED, "rev-list returned an unexpected object"))?;
        commit(id).map_err(|_| Failure::new(FAILED, "rev-list returned an unexpected object"))?;
        ids.push(id.to_owned());
    }
    Ok(ids)
}

fn object(system: &NodeSystem, repository: &Path, id: &str) -> Result<(String, Vec<u8>), Failure> {
    let kind = git_text(
        system,
        repository,
        &["cat-file", "-t", "--end-of-options", id],
        64,
    )?;
    if !matches!(kind.as_str(), "blob" | "tree" | "commit" | "tag") {
        return Err(Failure::new(FAILED, "cat-file returned another object"));
    }
    let size = git_text(
        system,
        repository,
        &["cat-file", "-s", "--end-of-options", id],
        32,
    )?;
    let size: usize = size
        .parse()
        .map_err(|_| Failure::new(FAILED, "cat-file returned another object"))?;
    if size > MAX_OBJECT {
        return Err(Failure::new(
            UNAVAILABLE,
            "the export is larger than the scan allows",
        ));
    }
    let data = git_ok(
        system,
        repository,
        &["cat-file", &kind, "--end-of-options", id],
        MAX_OBJECT,
    )?;
    if data.len() != size || !object_matches(id, &kind, &data) {
        return Err(Failure::new(FAILED, "an object does not match its id"));
    }
    Ok((kind, data))
}

fn object_matches(id: &str, kind: &str, data: &[u8]) -> bool {
    let size = data.len().to_string();
    let digest = if id.len() == 64 {
        sha256_object(kind.as_bytes(), size.as_bytes(), data)
    } else {
        sha1_object(kind.as_bytes(), size.as_bytes(), data)
    };
    digest == id
}

/// The object id Git would store, hashed over the header and the bytes without copying them into one buffer.
fn sha1_object(kind: &[u8], size: &[u8], data: &[u8]) -> String {
    use sha1::Digest;
    let mut hasher = sha1::Sha1::new();
    hasher.update(kind);
    hasher.update(b" ");
    hasher.update(size);
    hasher.update([0]);
    hasher.update(data);
    hex(&hasher.finalize())
}

fn sha256_object(kind: &[u8], size: &[u8], data: &[u8]) -> String {
    use sha2::Digest;
    let mut hasher = sha2::Sha256::new();
    hasher.update(kind);
    hasher.update(b" ");
    hasher.update(size);
    hasher.update([0]);
    hasher.update(data);
    hex(&hasher.finalize())
}

fn hex(bytes: &[u8]) -> String {
    const DIGITS: [char; 16] = [
        '0', '1', '2', '3', '4', '5', '6', '7', '8', '9', 'a', 'b', 'c', 'd', 'e', 'f',
    ];
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        out.push(DIGITS[usize::from(byte >> 4)]);
        out.push(DIGITS[usize::from(byte & 0xf)]);
    }
    out
}

/// Of the values that hit, the ones a blob of `start` already holds.
fn public(
    system: &NodeSystem,
    repository: &Path,
    start: &str,
    values: &[Vec<u8>],
    counts: &[u32],
) -> Result<HashSet<usize>, Failure> {
    let wanted: HashSet<usize> = counts
        .iter()
        .enumerate()
        .filter(|(_, count)| **count > 0)
        .map(|(index, _)| index)
        .collect();
    if wanted.is_empty() {
        system.within_budget()?;
        return Ok(wanted);
    }
    system.within_budget()?;
    let listed = git_ok(
        system,
        repository,
        &["ls-tree", "-r", "-z", "--end-of-options", start, "--"],
        MAX_LISTING,
    )?;
    let mut shown = HashSet::new();
    for entry in listed.split(|byte| *byte == 0) {
        if entry.is_empty() {
            continue;
        }
        let Some(id) = blob_id(entry) else {
            continue;
        };
        system.within_budget()?;
        let (_, data) = object(system, repository, &id)?;
        for index in &wanted {
            system.mark("match");
            system.within_budget()?;
            if !shown.contains(index) && find_at(&data, &values[*index]).is_some() {
                shown.insert(*index);
            }
        }
        if shown.len() == wanted.len() {
            break;
        }
    }
    Ok(shown)
}

/// The object id of one `ls-tree -z` blob record, or none when the record is not a blob.
fn blob_id(entry: &[u8]) -> Option<String> {
    let head = entry.split(|byte| *byte == b'\t').next()?;
    let mut fields = head.split(|byte| *byte == b' ');
    let _mode = fields.next()?;
    let kind = fields.next()?;
    let id = fields.next()?;
    if kind != b"blob" {
        return None;
    }
    let id = std::str::from_utf8(id).ok()?;
    commit(id).ok()?;
    Some(id.to_owned())
}

fn git_ok(
    system: &NodeSystem,
    repository: &Path,
    args: &[&str],
    limit: usize,
) -> Result<Vec<u8>, Failure> {
    let mut full = Vec::with_capacity(args.len() + 1);
    full.push("--no-replace-objects");
    full.extend_from_slice(args);
    let ran = match system.capped(limit).git(LOCAL_SECONDS, repository, &full) {
        Ok(ran) => ran,
        Err(failure) if failure.code == "git.read_failed" && failure.detail == OUTPUT_LIMIT => {
            return Err(Failure::new(
                UNAVAILABLE,
                "the export is larger than the scan allows",
            ));
        }
        Err(failure) => return Err(failure),
    };
    if ran.code != Some(0) {
        return Err(Failure::new(FAILED, "git failed"));
    }
    Ok(ran.stdout)
}

fn git_text(
    system: &NodeSystem,
    repository: &Path,
    args: &[&str],
    limit: usize,
) -> Result<String, Failure> {
    let bytes = git_ok(system, repository, args, limit)?;
    let text = String::from_utf8(bytes)
        .map_err(|_| Failure::new(FAILED, "git answered bytes that are not UTF-8"))?;
    Ok(text.trim_end_matches(['\n', '\r']).to_owned())
}

fn find_at(data: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.is_empty() || needle.len() > data.len() {
        return None;
    }
    data.windows(needle.len())
        .position(|window| window == needle)
}

/// How many private-key blocks `data` holds. A block needs two body lines and 100 body bytes with white space removed.
/// A marker alone, or a short stub, is not a key.
fn private_key_count(data: &[u8]) -> u32 {
    let mut count = 0;
    let mut rest = data;
    while let Some(at) = find_at(rest, b"-----BEGIN ") {
        let after = &rest[at + b"-----BEGIN ".len()..];
        match private_key_at(after) {
            Some(consumed) => {
                count += 1;
                rest = &after[consumed..];
            }
            None => rest = &rest[at + 1..],
        }
    }
    count
}

/// When `data` starts at the label of a private-key block, how many of its bytes the block uses.
fn private_key_at(data: &[u8]) -> Option<usize> {
    let (label, mut at) = key_label(data)?;
    at = newline(data, at)?;
    while let Some(next) = header_line(data, at) {
        at = next;
    }
    if let Some(next) = newline(data, at) {
        at = next;
    }
    let body_at = at;
    let mut lines = 0;
    while let Some(next) = body_line(data, at) {
        at = next;
        lines += 1;
    }
    if lines < 2 {
        return None;
    }
    let body = &data[body_at..at];
    if body
        .iter()
        .filter(|byte| !byte.is_ascii_whitespace())
        .count()
        < PRIVATE_KEY_BODY
    {
        return None;
    }
    let end = [b"-----END ".as_slice(), label, b"PRIVATE KEY-----"].concat();
    if !data[at..].starts_with(&end) {
        return None;
    }
    Some(at + end.len())
}

/// The label before `PRIVATE KEY-----`: zero or more `WORD ` pieces, and the index just after the marker.
fn key_label(data: &[u8]) -> Option<(&[u8], usize)> {
    let marker = b"PRIVATE KEY-----";
    let at = find_at(data, marker)?;
    let label = &data[..at];
    let mut index = 0;
    while index < label.len() {
        let word = label[index..]
            .iter()
            .take_while(|byte| byte.is_ascii_uppercase() || byte.is_ascii_digit())
            .count();
        if word == 0 || label.get(index + word) != Some(&b' ') {
            return None;
        }
        index += word + 1;
    }
    Some((label, at + marker.len()))
}

fn newline(data: &[u8], at: usize) -> Option<usize> {
    if data.get(at) == Some(&b'\r') && data.get(at + 1) == Some(&b'\n') {
        Some(at + 2)
    } else if data.get(at) == Some(&b'\n') {
        Some(at + 1)
    } else {
        None
    }
}

fn header_line(data: &[u8], at: usize) -> Option<usize> {
    let rest = data.get(at..)?;
    let colon = rest.iter().position(|byte| *byte == b':')?;
    if colon == 0
        || !rest[..colon]
            .iter()
            .all(|byte| byte.is_ascii_alphanumeric() || *byte == b'-')
    {
        return None;
    }
    if rest.get(colon + 1) != Some(&b' ') {
        return None;
    }
    let line = rest
        .iter()
        .skip(colon + 2)
        .position(|byte| *byte == b'\n')?;
    Some(at + colon + 2 + line + 1)
}

fn body_line(data: &[u8], at: usize) -> Option<usize> {
    let rest = data.get(at..)?;
    let end = rest.iter().position(|byte| *byte == b'\n')?;
    let mut line = &rest[..end];
    if line.last() == Some(&b'\r') {
        line = &line[..line.len() - 1];
    }
    if line.len() < 16
        || !line
            .iter()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(*byte, b'+' | b'/' | b'='))
    {
        return None;
    }
    Some(at + end + 1)
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::{MetadataExt, PermissionsExt};
    use std::path::{Path, PathBuf};
    use std::process::Command;

    use serde_json::json;

    use super::*;

    fn scratch() -> (tempfile::TempDir, PathBuf, NodeSystem) {
        let base = tempfile::tempdir().expect("scratch");
        let copy = base.path().join("copy");
        std::fs::create_dir(&copy).expect("copy");
        std::fs::create_dir(base.path().join("blobs")).expect("blobs");
        let system = NodeSystem::new(base.path().join("blobs"))
            .beneath(&copy)
            .limit_stderr(STDERR_CAP);
        (base, copy, system)
    }

    fn git(at: &Path, args: &[&str]) -> String {
        let out = Command::new(crate::GIT)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .args([
                "-c",
                "user.name=T",
                "-c",
                "user.email=t@t",
                "-c",
                "init.defaultBranch=main",
                "-C",
            ])
            .arg(at)
            .args(args)
            .output()
            .expect("git");
        assert!(
            out.status.success(),
            "git {args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8_lossy(&out.stdout).trim().to_owned()
    }

    fn work(dir: &Path) -> (PathBuf, String, String) {
        let tree = dir.join("work");
        std::fs::create_dir(&tree).expect("work");
        git(&tree, &["init", "--quiet"]);
        std::fs::write(tree.join("a.txt"), "one\n").expect("file");
        git(&tree, &["add", "a.txt"]);
        git(&tree, &["commit", "--quiet", "-m", "one"]);
        let first = git(&tree, &["rev-parse", "HEAD"]);
        std::fs::write(tree.join("a.txt"), "two\n").expect("file");
        git(&tree, &["commit", "--quiet", "-am", "two"]);
        (tree.clone(), first, git(&tree, &["rev-parse", "HEAD"]))
    }

    fn secret() -> &'static str {
        "source-value-0123456789"
    }

    fn ids() -> (u32, u32) {
        let status = std::fs::read_to_string("/proc/self/status").expect("status");
        let id = |prefix: &str| {
            status
                .lines()
                .find(|line| line.starts_with(prefix))
                .expect(prefix)
                .split_whitespace()
                .nth(2)
                .expect("effective id")
                .parse()
                .expect("number")
        };
        (id("Uid:"), id("Gid:"))
    }

    fn digest_of(tree: &Path, head: &str, start: &str) -> String {
        let listed = git(tree, &["rev-list", "--objects", head, "--not", start, "--"]);
        let mut object_ids = Vec::new();
        for line in listed.lines() {
            let id = line.split(' ').next().unwrap_or(line);
            if !id.is_empty() {
                object_ids.push(id.to_owned());
            }
        }
        super::object_digest(&object_ids)
    }

    fn prepared(tree: &Path, head: &str, start: &str, sources: Value) -> Value {
        let (uid, gid) = ids();
        let mut value = json!({
            "root": tree.parent().expect("copy"),
            "repository": tree,
            "head": head,
            "start": start,
            "user": {"uid": uid, "gid": gid},
            "objects_sha256": digest_of(tree, head, start),
        });
        value["sources"] = sources;
        value
    }

    fn answered(system: &NodeSystem, order: &Value) -> Export {
        export_scan(system, order).expect("scanned")
    }

    /// Python's `re.sub(r'\s+#.*$', '', value)`: the whole Unicode white-space run before `#` goes.
    fn reference_comment(value: &str) -> String {
        let mut chars = value.char_indices().peekable();
        while let Some((index, ch)) = chars.next() {
            if !python_space(ch) {
                continue;
            }
            let mut ahead = chars.clone();
            while ahead.peek().is_some_and(|(_, next)| python_space(*next)) {
                ahead.next();
            }
            if ahead.peek().is_some_and(|(_, next)| *next == '#') {
                return value[..index].to_owned();
            }
        }
        value.to_owned()
    }

    #[test]
    fn a_clean_export_a_refused_export_and_a_missing_revision() {
        let (_base, copy, system) = scratch();
        let (tree, first, second) = work(&copy);
        let source = copy.join("secret.txt");
        std::fs::write(&source, format!("{}\n", secret())).expect("source");
        let clean = prepared(
            &tree,
            &second,
            &first,
            json!([{"path": source, "kind": "file"}]),
        );
        let done = answered(&system, &clean);
        assert_eq!(
            done,
            Export {
                verdict: "clean",
                count: 0
            }
        );
        let encoded = serde_json::to_string(&done).expect("json");
        assert_eq!(encoded, r#"{"verdict":"clean","count":0}"#);
        assert!(!encoded.contains(secret()));

        std::fs::write(tree.join("a.txt"), format!("{}\n", secret())).expect("blob");
        git(&tree, &["commit", "--quiet", "-am", "holds it"]);
        let third = git(&tree, &["rev-parse", "HEAD"]);
        let refused = prepared(
            &tree,
            &third,
            &second,
            json!([{"path": source, "kind": "file"}]),
        );
        let done = answered(&system, &refused);
        assert_eq!(done.verdict, "refused");
        assert!(done.count >= 1);
        let encoded = serde_json::to_string(&done).expect("json");
        assert!(!encoded.contains(secret()));
        assert!(!encoded.contains("a.txt"));
        assert!(encoded.starts_with("{\"verdict\":\"refused\",\"count\":"));

        let missing = "0123456789abcdef0123456789abcdef01234567";
        let (uid, gid) = ids();
        let failure = export_scan(
            &system,
            &json!({"root": copy, "repository": tree, "head": missing, "start": first, "user": {"uid": uid, "gid": gid},
                "objects_sha256": "ab".repeat(32), "sources": []}),
        )
        .expect_err("missing");
        assert_eq!(failure.code, UNAVAILABLE);
        assert_eq!(failure.detail, "the export cannot be scanned");
        assert!(!failure.detail.contains(secret()));
    }

    #[test]
    fn a_value_the_start_tree_holds_is_not_a_hit_and_a_short_value_is_skipped() {
        let (_base, copy, system) = scratch();
        let (tree, first, second) = work(&copy);
        let held = copy.join("held.txt");
        std::fs::write(&held, "one\n").expect("held");
        let short = copy.join("short.txt");
        std::fs::write(&short, "too-short\n").expect("short");
        let order = prepared(
            &tree,
            &second,
            &first,
            json!([
                {"path": held, "kind": "file"},
                {"path": short, "kind": "file"}
            ]),
        );
        assert_eq!(
            answered(&system, &order),
            Export {
                verdict: "clean",
                count: 0
            }
        );
        let fresh = copy.join("fresh.txt");
        let value = "another-value-0123456789";
        std::fs::write(&fresh, format!("{value}\n")).expect("fresh");
        std::fs::write(tree.join("b.txt"), format!("{value}\n")).expect("new");
        git(&tree, &["add", "b.txt"]);
        git(&tree, &["commit", "--quiet", "-m", "adds it"]);
        let third = git(&tree, &["rev-parse", "HEAD"]);
        let order = prepared(
            &tree,
            &third,
            &second,
            json!([
                {"path": held, "kind": "file"},
                {"path": fresh, "kind": "file"}
            ]),
        );
        let done = answered(&system, &order);
        assert_eq!(done.verdict, "refused");
        assert_eq!(done.count, 1, "the public value is not counted");
        // The same bytes in a new blob and in the start tree are public, so they add no hit.
        let public_value = "public-value-0123456789";
        std::fs::write(tree.join("a.txt"), format!("{public_value}\n")).expect("public");
        git(&tree, &["commit", "--quiet", "-am", "publishes it"]);
        let published = git(&tree, &["rev-parse", "HEAD"]);
        std::fs::write(tree.join("c.txt"), format!("{public_value}\n")).expect("again");
        git(&tree, &["add", "c.txt"]);
        git(&tree, &["commit", "--quiet", "-m", "repeats it"]);
        let repeated = git(&tree, &["rev-parse", "HEAD"]);
        let again = copy.join("public.txt");
        std::fs::write(&again, format!("{public_value}\n")).expect("source");
        assert_eq!(
            answered(
                &system,
                &prepared(
                    &tree,
                    &repeated,
                    &published,
                    json!([{"path": again, "kind": "file"}])
                )
            ),
            Export {
                verdict: "clean",
                count: 0
            }
        );
    }

    #[test]
    fn a_private_key_block_refuses_and_a_short_stub_does_not() {
        let (_base, copy, system) = scratch();
        let (tree, first, second) = work(&copy);
        let line = "A".repeat(64);
        let block =
            format!("-----BEGIN PRIVATE KEY-----\n{line}\n{line}\n-----END PRIVATE KEY-----\n");
        assert_eq!(private_key_count(block.as_bytes()), 1);
        let rsa = format!(
            "-----BEGIN RSA PRIVATE KEY-----\n{line}\n{line}\n-----END RSA PRIVATE KEY-----\n"
        );
        let header = format!("-----BEGIN PRIVATE KEY-----\nProc-Type: 4,ENCRYPTED\n\n{line}\n{line}\n-----END PRIVATE KEY-----\n");
        let crlf = format!(
            "-----BEGIN PRIVATE KEY-----\r\n{line}\r\n{line}\r\n-----END PRIVATE KEY-----\r\n"
        );
        assert_eq!(private_key_count(rsa.as_bytes()), 1);
        assert_eq!(private_key_count(header.as_bytes()), 1);
        assert_eq!(private_key_count(crlf.as_bytes()), 1);
        assert_eq!(
            private_key_count(
                format!("-----BEGIN PRIVATE KEY-----\n{line}\n-----END PRIVATE KEY-----\n")
                    .as_bytes()
            ),
            0
        );
        assert_eq!(
            private_key_count(b"-----BEGIN PRIVATE KEY-----\nshort\n-----END PRIVATE KEY-----\n"),
            0
        );
        std::fs::write(tree.join("key.pem"), &block).expect("key");
        git(&tree, &["add", "key.pem"]);
        git(&tree, &["commit", "--quiet", "-m", "key"]);
        let third = git(&tree, &["rev-parse", "HEAD"]);
        let done = answered(&system, &prepared(&tree, &third, &second, json!([])));
        assert_eq!(done.verdict, "refused");
        assert!(done.count >= 1);
        let encoded = serde_json::to_string(&done).expect("json");
        assert!(!encoded.contains("BEGIN"));
        assert!(!encoded.contains(&line));
        let _ = first;
    }

    #[test]
    fn a_proposed_body_is_scanned_and_a_link_source_is_skipped() {
        let (_base, copy, system) = scratch();
        let (tree, first, second) = work(&copy);
        let source = copy.join("secret.txt");
        std::fs::write(&source, format!("{}\n", secret())).expect("source");
        std::os::unix::fs::symlink(&source, copy.join("linked.txt")).expect("link");
        std::fs::create_dir(tree.join("notes")).expect("notes");
        std::fs::write(tree.join("notes/note.txt"), format!("see {}\n", secret())).expect("body");
        let mut order = prepared(
            &tree,
            &second,
            &first,
            json!([
                {"path": copy.join("linked.txt"), "kind": "file"},
                {"path": source, "kind": "file"}
            ]),
        );
        order["body"] = json!("notes/note.txt");
        let done = answered(&system, &order);
        assert_eq!(done.verdict, "refused");
        assert_eq!(done.count, 1);
        let mut escaped = order.clone();
        escaped["body"] = json!("../secret.txt");
        assert_eq!(
            export_scan(&system, &escaped).expect_err("escaped").code,
            "git.input_invalid"
        );
    }

    #[test]
    fn an_inline_comment_drops_the_whole_white_space_run_like_the_copy_check() {
        for value in [
            "source-value-0123456789   # note",
            "source-value-0123456789\t\t# note",
            "source-value-0123456789 # a # b",
            "source-value-0123456789#not",
            "source-value-0123456789",
            "kept  trailing",
            "source-value-0123456789\u{00A0}# note",
        ] {
            assert_eq!(
                strip_inline_comment("source-value-0123456789\u{00A0}# note"),
                "source-value-0123456789"
            );
            assert_eq!(
                strip_inline_comment(value),
                reference_comment(value),
                "{value:?}"
            );
        }
        let (_base, copy, system) = scratch();
        let (tree, first, _second) = work(&copy);
        let value = secret();
        let env = copy.join("app.env");
        std::fs::write(&env, format!("TOKEN={value}   # note\n")).expect("env");
        std::fs::write(tree.join("a.txt"), format!("{value}\n")).expect("blob");
        git(
            &tree,
            &["commit", "--quiet", "-am", "holds the stripped value"],
        );
        let third = git(&tree, &["rev-parse", "HEAD"]);
        let done = answered(
            &system,
            &prepared(&tree, &third, &first, json!([{"path": env, "kind": "env"}])),
        );
        assert_eq!(done.verdict, "refused");
        assert!(done.count >= 1);
        let encoded = serde_json::to_string(&done).expect("json");
        assert!(!encoded.contains(value));
    }

    #[test]
    fn an_absent_proposed_body_is_a_clean_publication_and_a_link_is_not() {
        let (_base, copy, system) = scratch();
        let (tree, first, second) = work(&copy);
        let mut absent = prepared(&tree, &second, &first, json!([]));
        absent["body"] = json!(".git/orbit/proposed-pr-bodies/missing.md");
        assert_eq!(
            answered(&system, &absent),
            Export {
                verdict: "clean",
                count: 0
            }
        );
        std::os::unix::fs::symlink("a.txt", tree.join("linked.md")).expect("link");
        let mut linked = prepared(&tree, &second, &first, json!([]));
        linked["body"] = json!("linked.md");
        let failure = export_scan(&system, &linked).expect_err("link");
        assert_eq!(failure.code, UNAVAILABLE);
        assert_eq!(failure.detail, "the export cannot be scanned");
    }

    #[test]
    fn a_digest_that_is_not_the_scanned_set_fails_closed() {
        let (_base, copy, system) = scratch();
        let (tree, first, second) = work(&copy);
        let mut wrong = prepared(&tree, &second, &first, json!([]));
        wrong["objects_sha256"] = json!("ab".repeat(32));
        let failure = export_scan(&system, &wrong).expect_err("digest");
        assert_eq!(failure.code, UNAVAILABLE);
        assert_eq!(failure.detail, "the export cannot be scanned");
        assert!(!failure.detail.contains("ab"));
        let mut bad = wrong.clone();
        bad["objects_sha256"] = json!("zz".repeat(32));
        assert_eq!(
            export_scan(&system, &bad).expect_err("shape").code,
            "git.input_invalid"
        );
    }

    #[test]
    fn another_account_cannot_scan_and_a_spent_deadline_fails_before_a_verdict() {
        let (_base, copy, system) = scratch();
        let (tree, first, second) = work(&copy);
        let (uid, gid) = ids();
        assert_eq!(
            std::fs::metadata(&tree).expect("owner").uid(),
            uid,
            "the workspace is owned by the copy user"
        );
        let mut other = prepared(&tree, &second, &first, json!([]));
        other["user"]["uid"] = json!(if uid == 1 { 2 } else { 1 });
        other["user"]["gid"] = json!(gid);
        let failure = export_scan(&system, &other).expect_err("other user");
        assert!(
            matches!(
                failure.code,
                "git.run_failed" | "git.export_failed" | "git.read_failed"
            ),
            "{}",
            failure.code
        );
        assert_eq!(failure.detail, "the export scan failed");
        assert!(!failure.detail.contains("fatal"));
        assert!(!failure.detail.contains("dubious"));

        let mut spent = system;
        spent.deadline = Some(std::time::Instant::now() + std::time::Duration::from_secs(60));
        spent.expire_at = Some((
            "objects",
            std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
        ));
        let failure = export_scan(&spent, &prepared(&tree, &second, &first, json!([])))
            .expect_err("deadline");
        assert_eq!(failure.code, "git.read_timeout");
        assert_eq!(failure.detail, "stopped at the order's budget");
    }

    fn expires(system: NodeSystem, phase: &'static str) -> NodeSystem {
        let mut system = system;
        system.deadline = Some(std::time::Instant::now() + std::time::Duration::from_secs(60));
        system.expire_at = Some((
            phase,
            std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
        ));
        system
    }

    #[test]
    fn a_scan_outside_the_admitted_directory_or_after_the_deadline_is_not_clean() {
        let (base, copy, system) = scratch();
        let (tree, first, second) = work(&copy);
        let unbound = NodeSystem::new(base.path().join("blobs")).limit_stderr(STDERR_CAP);
        let order = prepared(&tree, &second, &first, json!([]));
        let failure = export_scan(&unbound, &order).expect_err("unbound");
        assert_eq!(failure.code, FAILED);
        assert_eq!(failure.detail, "the export scan failed");

        let outside = base.path().join("outside.txt");
        std::fs::write(&outside, format!("{}\n", secret())).expect("outside");
        let failure = export_scan(
            &system,
            &prepared(
                &tree,
                &second,
                &first,
                json!([{"path": outside, "kind": "file"}]),
            ),
        )
        .expect_err("outside");
        assert_eq!(failure.code, "git.input_invalid");
        assert_eq!(failure.detail, "the input does not match the action");

        let env = copy.join("app.env");
        std::fs::write(&env, format!("TOKEN={}\n", secret())).expect("env");
        let quiet = prepared(
            &tree,
            &second,
            &first,
            json!([{"path": env, "kind": "env"}]),
        );
        for phase in ["sources", "match", "verdict"] {
            let failure = export_scan(&expires(system.clone(), phase), &quiet).expect_err(phase);
            assert_eq!(failure.code, "git.read_timeout", "{phase}");
            assert_eq!(failure.detail, "stopped at the order's budget");
        }

        let machines = copy.join("machines");
        std::fs::create_dir(&machines).expect("machines");
        std::fs::create_dir(machines.join("demo-nested-1")).expect("machine");
        std::fs::write(
            machines.join("demo-nested-1/app.env"),
            format!("TOKEN={}\n", secret()),
        )
        .expect("inner");
        let mut nested = prepared(
            &tree,
            &second,
            &first,
            json!([{"path": "app.env", "kind": "env", "scope": "inner"}]),
        );
        nested["discover"] = json!({"path": machines, "contains": "nested"});
        let failure =
            export_scan(&expires(system.clone(), "discover"), &nested).expect_err("discover");
        assert_eq!(failure.code, "git.read_timeout");

        let tight = system.limit_stderr(8);
        let failure = tight
            .git(
                LOCAL_SECONDS,
                &tree,
                &["rev-parse", "--verify", "--end-of-options", "not-a-ref"],
            )
            .expect_err("stderr");
        assert_eq!(failure.detail, OUTPUT_LIMIT);
        assert!(!failure.detail.contains("fatal"));

        let outside_dir = base.path().join("out");
        std::fs::create_dir(&outside_dir).expect("out");
        std::fs::write(outside_dir.join("note.txt"), format!("{}\n", secret())).expect("note");
        std::os::unix::fs::symlink(&outside_dir, tree.join("out")).expect("link");
        let mut linked = order;
        linked["body"] = json!("out/note.txt");
        let failure = export_scan(&system, &linked).expect_err("body link");
        assert!(
            matches!(failure.code, "git.input_invalid" | "git.export_unavailable"),
            "{}",
            failure.code
        );
        assert!(!failure.detail.contains(secret()));
    }

    #[test]
    fn an_unreadable_source_and_a_nested_copy_without_a_machine_are_incomplete() {
        let (_base, copy, system) = scratch();
        let (tree, first, second) = work(&copy);
        let missing = copy.join("missing.env");
        assert_eq!(
            answered(
                &system,
                &prepared(
                    &tree,
                    &second,
                    &first,
                    json!([{"path": missing, "kind": "env"}])
                )
            ),
            Export {
                verdict: "clean",
                count: 0
            },
            "an optional absence is a normal source"
        );
        let blocked = copy.join("blocked.env");
        std::fs::write(&blocked, format!("TOKEN={}\n", secret())).expect("blocked");
        let mut permissions = std::fs::metadata(&blocked).expect("meta").permissions();
        permissions.set_mode(0o0);
        std::fs::set_permissions(&blocked, permissions).expect("mode");
        if std::fs::read(&blocked).is_err() {
            let failure = export_scan(
                &system,
                &prepared(
                    &tree,
                    &second,
                    &first,
                    json!([{"path": blocked, "kind": "env"}]),
                ),
            )
            .expect_err("unreadable");
            assert_eq!(failure.code, UNAVAILABLE);
            assert!(!failure.detail.contains(secret()));
        }
        let folder = copy.join("folder");
        std::fs::create_dir(&folder).expect("folder");
        let required = prepared(
            &tree,
            &second,
            &first,
            json!([{"path": folder, "kind": "file", "presence": "required"}]),
        );
        let failure = export_scan(&system, &required).expect_err("required");
        assert_eq!(failure.code, UNAVAILABLE);

        let machines = copy.join("machines");
        std::fs::create_dir(&machines).expect("machines");
        let mut nested = prepared(&tree, &second, &first, json!([]));
        nested["discover"] = json!({"path": machines, "contains": "nested"});
        assert_eq!(
            export_scan(&system, &nested).expect_err("empty").code,
            UNAVAILABLE
        );
        std::fs::create_dir(machines.join("demo-nested-1")).expect("machine");
        assert_eq!(
            export_scan(&system, &nested)
                .expect_err("no inner source")
                .code,
            UNAVAILABLE,
            "a child directory with no inner source is not coverage"
        );
        let machine = machines.join("demo-nested-1");
        let value = secret();
        std::fs::write(machine.join("app.env"), format!("TOKEN={value}\n")).expect("inner");
        std::fs::write(tree.join("a.txt"), format!("{value}\n")).expect("blob");
        git(
            &tree,
            &["commit", "--quiet", "-am", "holds the inner value"],
        );
        let third = git(&tree, &["rev-parse", "HEAD"]);
        let mut found = prepared(
            &tree,
            &third,
            &second,
            json!([{"path": "app.env", "kind": "env", "scope": "inner", "presence": "required"}]),
        );
        found["discover"] = json!({"path": machines, "contains": "nested"});
        let done = answered(&system, &found);
        assert_eq!(done.verdict, "refused");
        assert!(done.count >= 1);
        assert!(!serde_json::to_string(&done).expect("json").contains(value));
    }

    #[test]
    fn an_object_over_the_scan_limit_fails_closed_without_a_verdict() {
        let (_base, copy, system) = scratch();
        let (tree, first, _second) = work(&copy);
        let mut bytes = vec![b'a'; MAX_OBJECT + 1];
        bytes[0] = b'b';
        std::fs::write(tree.join("large.bin"), &bytes).expect("large");
        git(&tree, &["add", "large.bin"]);
        git(&tree, &["commit", "--quiet", "-m", "large"]);
        let third = git(&tree, &["rev-parse", "HEAD"]);
        let failure =
            export_scan(&system, &prepared(&tree, &third, &first, json!([]))).expect_err("large");
        assert_eq!(failure.code, UNAVAILABLE);
        assert_eq!(failure.detail, "the export cannot be scanned");
        assert!(!failure.detail.contains("large.bin"));
    }

    #[test]
    fn a_refused_repository_keeps_its_configuration_key_out_of_the_detail() {
        let (_base, copy, system) = scratch();
        let (tree, first, second) = work(&copy);
        git(
            &tree,
            &[
                "config",
                "url.http://review-marker-key/.insteadOf",
                "review-marker-value",
            ],
        );
        let failure = export_scan(&system, &prepared(&tree, &second, &first, json!([])))
            .expect_err("refused");
        assert_eq!(failure.code, "git.repository_refused");
        assert_eq!(failure.detail, "the repository is refused");
        assert!(!failure.detail.contains("review-marker"));
        assert!(!failure.detail.contains("instead"));
    }

    #[test]
    fn source_reads_keep_executor_identity_while_body_reads_use_the_user_identity() {
        let (_base, copy, mut system) = scratch();
        let (tree, first, second) = work(&copy);
        let (uid, gid) = ids();
        let source = copy.join("secret.txt");
        std::fs::write(&source, format!("{}\n", secret())).expect("source");
        let machines = copy.join("machines");
        std::fs::create_dir(&machines).expect("machines");
        std::fs::create_dir(machines.join("demo-nested-1")).expect("machine");
        std::fs::write(
            machines.join("demo-nested-1/inner.env"),
            "INNER=inner-source-0123456789\n",
        )
        .expect("inner");
        std::fs::create_dir(tree.join("notes")).expect("notes");
        std::fs::write(tree.join("notes/body.txt"), format!("see {}\n", secret())).expect("body");

        let log = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        system.read_identities = Some(std::sync::Arc::clone(&log));

        let mut order = prepared(
            &tree,
            &second,
            &first,
            json!([
                {"path": source, "kind": "file"},
                {"path": "inner.env", "kind": "env", "scope": "inner"}
            ]),
        );
        order["discover"] = json!({"path": machines, "contains": "nested"});
        order["body"] = json!("notes/body.txt");

        let done = answered(&system, &order);
        assert_eq!(
            done,
            Export {
                verdict: "refused",
                count: 1
            }
        );
        assert_eq!(
            *log.lock().expect("read log"),
            vec![
                crate::ReadRecord {
                    relative: PathBuf::from("secret.txt"),
                    identity: None,
                },
                crate::ReadRecord {
                    relative: PathBuf::from("machines/demo-nested-1/inner.env"),
                    identity: None,
                },
                crate::ReadRecord {
                    relative: PathBuf::from("work/notes/body.txt"),
                    identity: Some((uid, gid)),
                },
            ]
        );

        let other_uid = if uid == 1 { 2 } else { 1 };
        let other_user = system.as_user(other_uid, gid);
        let listed = vec![Source {
            path: source.display().to_string(),
            kind: Kind::File,
            presence: Presence::Optional,
            scope: Scope::Copy,
        }];
        let values = sources(&system, &copy, &listed, None).expect("executor reads source");
        assert_eq!(values, vec![secret().as_bytes().to_vec()]);
        let failure =
            read_body(&other_user, &copy, &tree, "notes/body.txt").expect_err("user drop fails");
        assert_eq!(failure.code, UNAVAILABLE);
    }

    #[test]
    fn a_renamed_ancestor_does_not_retarget_the_scan() {
        let base = tempfile::tempdir().expect("base");
        let blobs = base.path().join("blobs");
        std::fs::create_dir(&blobs).expect("blobs");
        let ancestor = base.path().join("ancestor");
        let copy = ancestor.join("copy");
        std::fs::create_dir_all(&copy).expect("copy");
        let (tree, first, second) = work(&copy);
        let value = secret();
        std::fs::write(tree.join("a.txt"), format!("{value}\n")).expect("blob");
        git(&tree, &["commit", "--quiet", "-am", "holds the value"]);
        let third = git(&tree, &["rev-parse", "HEAD"]);
        std::fs::write(copy.join("secret.txt"), format!("{value}\n")).expect("source");
        let machines = copy.join("machines");
        std::fs::create_dir_all(machines.join("demo-nested-1")).expect("machine");
        std::fs::write(
            machines.join("demo-nested-1/app.env"),
            format!("TOKEN={value}\n"),
        )
        .expect("inner");
        std::fs::create_dir(tree.join("notes")).expect("notes");
        std::fs::write(tree.join("notes/body.txt"), format!("see {value}\n")).expect("body");

        let source_order = prepared(
            &tree,
            &third,
            &second,
            json!([{"path": copy.join("secret.txt"), "kind": "file"}]),
        );
        let mut discover_order = prepared(
            &tree,
            &third,
            &second,
            json!([{"path": "app.env", "kind": "env", "scope": "inner"}]),
        );
        discover_order["discover"] = json!({"path": &machines, "contains": "nested"});
        // The value is not in this range. It refuses only when the body is read from the opened directory.
        let mut body_order = prepared(
            &tree,
            &second,
            &first,
            json!([{"path": copy.join("secret.txt"), "kind": "file"}]),
        );
        body_order["body"] = json!("notes/body.txt");

        let system = bind_export(
            &blobs,
            std::time::Instant::now() + std::time::Duration::from_secs(60),
            &source_order,
        )
        .expect("bound");
        std::fs::rename(&ancestor, base.path().join("moved")).expect("rename");
        let decoy = base.path().join("ancestor/copy");
        std::fs::create_dir_all(decoy.join("work/notes")).expect("decoy");
        std::fs::create_dir_all(decoy.join("machines/demo-nested-1")).expect("decoy machine");
        std::fs::write(decoy.join("work/a.txt"), "clean\n").expect("decoy file");
        git(&decoy.join("work"), &["init", "--quiet"]);

        for (label, order) in [
            ("source", &source_order),
            ("discover", &discover_order),
            ("body", &body_order),
        ] {
            let done = export_scan(&system, order)
                .unwrap_or_else(|failure| panic!("{label}: {} {}", failure.code, failure.detail));
            assert_eq!(done.verdict, "refused", "{label}");
            assert!(done.count >= 1, "{label}");
            assert!(
                !serde_json::to_string(&done).expect("json").contains(value),
                "{label}"
            );
        }
    }

    #[test]
    fn a_source_read_or_a_discover_walk_past_the_deadline_is_not_clean() {
        let (_base, copy, mut system) = scratch();
        let (tree, first, second) = work(&copy);
        let env = copy.join("app.env");
        std::fs::write(&env, format!("TOKEN={}\n", secret())).expect("env");
        let quiet = prepared(
            &tree,
            &second,
            &first,
            json!([{"path": env, "kind": "env"}]),
        );
        system.fail_at = Some("source");
        let failure = export_scan(&system, &quiet).expect_err("source");
        assert_eq!(failure.code, "git.read_timeout");
        assert_eq!(failure.detail, "stopped at the order's budget");

        let machines = copy.join("machines");
        std::fs::create_dir_all(machines.join("demo-nested-1")).expect("machine");
        std::fs::write(
            machines.join("demo-nested-1/app.env"),
            format!("TOKEN={}\n", secret()),
        )
        .expect("inner");
        let mut nested = prepared(
            &tree,
            &second,
            &first,
            json!([{"path": "app.env", "kind": "env", "scope": "inner"}]),
        );
        nested["discover"] = json!({"path": machines, "contains": "nested"});
        system.fail_at = Some("discover");
        let failure = export_scan(&system, &nested).expect_err("discover");
        assert_eq!(failure.code, "git.read_timeout");
        assert_eq!(failure.detail, "stopped at the order's budget");
    }

    #[test]
    fn an_empty_matching_child_is_not_a_nested_source() {
        let (_base, copy, system) = scratch();
        let (tree, _first, second) = work(&copy);
        let value = secret();
        std::fs::write(tree.join("a.txt"), format!("{value}\n")).expect("blob");
        git(&tree, &["commit", "--quiet", "-am", "holds the value"]);
        let third = git(&tree, &["rev-parse", "HEAD"]);
        let machines = copy.join("machines");
        std::fs::create_dir_all(machines.join("demo-nested-1")).expect("empty");
        std::fs::create_dir_all(machines.join("demo-nested-link")).expect("link dir");
        let real = copy.join("real.env");
        std::fs::write(&real, format!("TOKEN={value}\n")).expect("real");
        std::os::unix::fs::symlink(&real, machines.join("demo-nested-link/app.env")).expect("link");
        std::fs::create_dir_all(machines.join("other")).expect("other");
        std::fs::write(machines.join("other/app.env"), format!("TOKEN={value}\n"))
            .expect("other file");
        let mut nested = prepared(
            &tree,
            &third,
            &second,
            json!([{"path": "app.env", "kind": "env", "scope": "inner"}]),
        );
        nested["discover"] = json!({"path": machines, "contains": "nested"});
        let failure = export_scan(&system, &nested).expect_err("empty");
        assert_eq!(failure.code, UNAVAILABLE);
        assert_eq!(failure.detail, "the export cannot be scanned");
        assert!(!failure.detail.contains(value));
    }

    fn mode(path: &Path, bits: u32) {
        let mut permissions = std::fs::symlink_metadata(path).expect("meta").permissions();
        permissions.set_mode(bits);
        std::fs::set_permissions(path, permissions).expect("mode");
    }

    fn inner_order(tree: &Path, head: &str, start: &str, discover: &Path) -> Value {
        let mut order = prepared(
            tree,
            head,
            start,
            json!([{"path": "app.env", "kind": "env", "scope": "inner"}]),
        );
        order["discover"] = json!({"path": discover, "contains": "nested"});
        order
    }

    #[test]
    fn a_directory_scan_access_or_io_error_is_not_swallowed() {
        assert_eq!(walk_failure(libc::EACCES).code, "git.read_failed");
        assert_eq!(walk_failure(libc::EIO).code, "git.read_failed");
        assert_eq!(walk_failure(libc::ENOENT).code, UNAVAILABLE);

        let (_base, copy, system) = scratch();
        let (tree, first, second) = work(&copy);
        let listed = copy.join("listed");
        std::fs::create_dir_all(listed.join("demo-nested-1")).expect("child");
        std::fs::write(
            listed.join("demo-nested-1/app.env"),
            format!("TOKEN={}\n", secret()),
        )
        .expect("listed env");
        mode(&listed, 0o444);
        assert!(
            std::fs::read_dir(&listed).is_ok(),
            "the directory can be listed"
        );
        assert_eq!(
            std::fs::metadata(listed.join("demo-nested-1"))
                .expect_err("stat")
                .raw_os_error(),
            Some(libc::EACCES),
            "a listed child that cannot be stated"
        );
        let failure = export_scan(&system, &inner_order(&tree, &second, &first, &listed))
            .expect_err("unstatable");
        assert_eq!(failure.code, "git.read_failed");
        assert_eq!(failure.detail, "the export scan failed");
        mode(&listed, 0o755);

        let closed = copy.join("closed");
        std::fs::create_dir_all(closed.join("demo-nested-1")).expect("closed child");
        std::fs::write(
            closed.join("demo-nested-1/app.env"),
            format!("TOKEN={}\n", secret()),
        )
        .expect("closed env");
        mode(&closed, 0o0);
        assert_eq!(
            std::fs::File::open(&closed)
                .expect_err("open")
                .raw_os_error(),
            Some(libc::EACCES)
        );
        let failure =
            export_scan(&system, &inner_order(&tree, &second, &first, &closed)).expect_err("open");
        assert_eq!(failure.code, "git.read_failed");
        mode(&closed, 0o755);

        let machines = copy.join("machines");
        std::fs::create_dir_all(machines.join("demo-nested-open")).expect("open machine");
        std::fs::create_dir_all(machines.join("demo-nested-shut")).expect("shut machine");
        std::fs::write(
            machines.join("demo-nested-open/app.env"),
            "TOKEN=harmless-token-0123456789\n",
        )
        .expect("open env");
        let value = secret();
        std::fs::write(
            machines.join("demo-nested-shut/app.env"),
            format!("TOKEN={value}\n"),
        )
        .expect("shut env");
        std::fs::write(tree.join("a.txt"), format!("{value}\n")).expect("blob");
        git(&tree, &["commit", "--quiet", "-am", "holds the value"]);
        let third = git(&tree, &["rev-parse", "HEAD"]);
        mode(&machines.join("demo-nested-shut"), 0o0);
        let failure = export_scan(&system, &inner_order(&tree, &third, &second, &machines))
            .expect_err("closed child");
        assert_eq!(failure.code, "git.read_failed");
        assert!(!failure.detail.contains(value));
        mode(&machines.join("demo-nested-shut"), 0o755);

        let blocked = copy.join("blocked");
        let hidden = blocked.join("workspace");
        std::fs::create_dir_all(&hidden).expect("hidden");
        git(&hidden, &["init", "--quiet"]);
        std::fs::write(hidden.join("a.txt"), "one\n").expect("file");
        git(&hidden, &["add", "a.txt"]);
        git(&hidden, &["commit", "--quiet", "-m", "one"]);
        let start = git(&hidden, &["rev-parse", "HEAD"]);
        std::fs::write(hidden.join("a.txt"), "two\n").expect("file");
        git(&hidden, &["commit", "--quiet", "-am", "two"]);
        let head = git(&hidden, &["rev-parse", "HEAD"]);
        let mut repository = prepared(&hidden, &head, &start, json!([]));
        repository["root"] = json!(&copy);
        mode(&blocked, 0o0);
        let failure = export_scan(&system, &repository).expect_err("repository");
        assert_eq!(failure.code, "git.read_failed");
        assert_ne!(failure.code, "git.repository_missing");
        mode(&blocked, 0o755);
    }

    #[test]
    fn a_signed_export_keeps_the_opened_directory_after_its_ancestor_moves() {
        // The directory is a scratch directory owned by the test process. `bind_export` opens the path the
        // order names, and the scan keeps that handle after the ancestor is renamed.
        let base = tempfile::tempdir().expect("base");
        let blobs = base.path().join("blobs");
        std::fs::create_dir(&blobs).expect("blobs");
        let ancestor = base.path().join("ancestor");
        let root = ancestor.join("rootfs");
        let tree = root.join("srv/workspace");
        std::fs::create_dir_all(&tree).expect("workspace");
        git(&tree, &["init", "--quiet"]);
        std::fs::write(tree.join("a.txt"), "one\n").expect("file");
        git(&tree, &["add", "a.txt"]);
        git(&tree, &["commit", "--quiet", "-m", "one"]);
        let first = git(&tree, &["rev-parse", "HEAD"]);
        std::fs::write(tree.join("a.txt"), "two\n").expect("file");
        git(&tree, &["commit", "--quiet", "-am", "two"]);
        let second = git(&tree, &["rev-parse", "HEAD"]);
        let value = secret();
        let gateway = root.join(
            "var/lib/incus/storage-pools/inner/containers/nested-gateway/rootfs/var/lib/orbit-checkout-state/apps/gateway",
        );
        std::fs::create_dir_all(&gateway).expect("gateway");
        std::fs::write(
            gateway.join(".env"),
            format!("ORBIT_SWAMP_RUN_TOKEN={value}\n"),
        )
        .expect("env");
        let containers = root.join("var/lib/incus/storage-pools/inner/containers");
        let mut clean = prepared(
            &tree,
            &second,
            &first,
            json!([{
                "path": "rootfs/var/lib/orbit-checkout-state/apps/gateway/.env",
                "kind": "env",
                "scope": "inner"
            }]),
        );
        clean["root"] = json!(&root);
        clean["discover"] = json!({"path": &containers, "contains": "nested"});
        let system = bind_export(
            &blobs,
            std::time::Instant::now() + std::time::Duration::from_secs(60),
            &clean,
        )
        .expect("admitted");
        assert_eq!(system.root(), Some(root.as_path()));
        let done = answered(&system, &clean);
        assert_eq!(
            done,
            Export {
                verdict: "clean",
                count: 0
            }
        );

        std::fs::write(tree.join("a.txt"), format!("{value}\n")).expect("leak");
        git(
            &tree,
            &["commit", "--quiet", "-am", "holds the inner value"],
        );
        let third = git(&tree, &["rev-parse", "HEAD"]);
        let mut refused = clean.clone();
        refused["head"] = json!(third);
        refused["start"] = json!(second);
        refused["objects_sha256"] = json!(digest_of(&tree, &third, &second));
        let done = answered(&system, &refused);
        assert_eq!(done.verdict, "refused");
        assert!(done.count >= 1);
        assert!(!serde_json::to_string(&done).expect("json").contains(value));

        std::fs::rename(&ancestor, base.path().join("moved")).expect("rename");
        let decoy = ancestor.join("rootfs");
        std::fs::create_dir_all(decoy.join("srv/workspace")).expect("decoy");
        std::fs::create_dir_all(containers.join("nested-gateway/rootfs")).expect("decoy machine");
        std::fs::write(decoy.join("srv/workspace/a.txt"), "clean\n").expect("decoy file");
        git(&decoy.join("srv/workspace"), &["init", "--quiet"]);
        let again = answered(&system, &refused);
        assert_eq!(again.verdict, "refused");
        assert!(again.count >= 1);
    }

    /// `nobody` from the password database owns the workspace. The scan starts as root through `sudo -n`.
    /// Git and the proposed body then run as `nobody` through the handle `bind_export` opened.
    /// The mode 0600 body is read by that scan. The same file stays closed when opened as the test uid.
    #[test]
    fn a_signed_export_reads_a_private_body_as_the_copy_user() {
        let caller = Account::process();
        let status = Command::new("sudo")
            .args(["-n", "true"])
            .status()
            .unwrap_or_else(|error| panic!("sudo -n true failed: {error}"));
        assert!(status.success(), "sudo -n true failed: {status}");
        let output = Command::new("sudo")
            .args(["-n", "--preserve-env=COPY_TEST_UID,COPY_TEST_GID"])
            .arg(std::env::current_exe().expect("test binary"))
            .args([
                "--ignored",
                "--exact",
                "export::tests::signed_export_as_the_copy_user",
                "--nocapture",
                "--test-threads=1",
            ])
            .env("COPY_TEST_UID", caller.user.to_string())
            .env("COPY_TEST_GID", caller.group.to_string())
            .output()
            .unwrap_or_else(|error| panic!("sudo -n test binary failed: {error}"));
        let stdout = String::from_utf8_lossy(&output.stdout);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            output.status.success(),
            "sudo -n signed_export_as_the_copy_user failed: {stdout}{stderr}"
        );
        assert!(
            stdout.contains("1 passed"),
            "sudo -n signed_export_as_the_copy_user ran no proof: {stdout}{stderr}"
        );
        let copy = Account::from_marker(&stdout, &stderr);
        assert_ne!(copy.user, 0, "the copy user is root");
        assert_ne!(copy.group, 0, "the copy group is root");
        assert_ne!(copy.user, caller.user, "the copy user is the test process");
        assert_ne!(
            copy.group, caller.group,
            "the copy group is the test process"
        );
    }

    /// Runs as root from [`a_signed_export_reads_a_private_body_as_the_copy_user`].
    #[test]
    #[ignore = "runs as root from a_signed_export_reads_a_private_body_as_the_copy_user"]
    fn signed_export_as_the_copy_user() {
        let caller = Account::from_env();
        // SAFETY: `geteuid` returns this process's effective user id.
        let euid = unsafe { libc::geteuid() };
        assert_eq!(
            euid, 0,
            "sudo -n must run this proof as root, euid is {euid}"
        );
        let copy = account("nobody");
        copy.distinct_from(caller);
        let held = owned_export(copy);
        private_file(&held, copy, caller);
        let order = held.order(copy);
        let log = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let mut system = bind_export(
            &held.blobs,
            std::time::Instant::now() + std::time::Duration::from_secs(60),
            &order,
        )
        .unwrap_or_else(|failure| {
            panic!("bind_export failed: {} {}", failure.code, failure.detail)
        });
        system.read_identities = Some(std::sync::Arc::clone(&log));
        let done = export_scan(&system, &order).unwrap_or_else(|failure| {
            panic!(
                "export_scan as uid {} failed: {} {}",
                copy.user, failure.code, failure.detail
            )
        });
        assert_eq!(done.verdict, "refused");
        assert!(done.count >= 1, "the body was not scanned");
        assert!(!serde_json::to_string(&done)
            .expect("json")
            .contains(held.value));
        let reads = log.lock().expect("read log").clone();
        assert!(
            reads.iter().any(|record| {
                record.relative == Path::new("secret.txt") && record.identity.is_none()
            }),
            "the source read left the executor: {reads:?}"
        );
        assert!(
            reads.iter().any(|record| {
                record.relative.ends_with("notes/body.txt") && record.identity == Some(copy.pair())
            }),
            "the body was not read as the copy user: {reads:?}"
        );
        let mut other = order;
        other["user"] = json!({"uid": caller.user, "gid": caller.group});
        let failure = export_scan(&system, &other).expect_err("the test uid reads the body");
        assert_eq!(failure.code, UNAVAILABLE);
        assert_eq!(failure.detail, "the export cannot be scanned");
        assert!(!failure.detail.contains(held.value));
        println!("copy-user uid={} gid={}", copy.user, copy.group);
    }

    #[derive(Clone, Copy)]
    struct Account {
        user: u32,
        group: u32,
    }

    impl Account {
        fn process() -> Self {
            let (user, group) = ids();
            Self { user, group }
        }

        fn from_env() -> Self {
            Self {
                user: env_id("COPY_TEST_UID"),
                group: env_id("COPY_TEST_GID"),
            }
        }

        fn pair(self) -> (u32, u32) {
            (self.user, self.group)
        }

        fn distinct_from(self, caller: Self) {
            assert_ne!(self.user, 0, "nobody is root");
            assert_ne!(self.group, 0, "nobody's group is root");
            assert_ne!(self.user, caller.user, "nobody is the test process");
            assert_ne!(
                self.group, caller.group,
                "nobody's group is the test process"
            );
        }

        fn from_marker(stdout: &str, stderr: &str) -> Self {
            let marker = stdout
                .lines()
                .find_map(|line| line.split("copy-user ").nth(1))
                .unwrap_or_else(|| panic!("the copy-user line is missing: {stdout}{stderr}"));
            let mut words = marker.split_whitespace();
            Self {
                user: marker_id(words.next(), "uid", marker),
                group: marker_id(words.next(), "gid", marker),
            }
        }
    }

    fn env_id(name: &str) -> u32 {
        std::env::var(name)
            .unwrap_or_else(|error| panic!("{name} failed: {error}"))
            .parse()
            .unwrap_or_else(|error| panic!("{name} failed: {error}"))
    }

    fn marker_id(word: Option<&str>, key: &str, marker: &str) -> u32 {
        word.and_then(|word| word.strip_prefix(&format!("{key}=")))
            .unwrap_or_else(|| panic!("copy-user {key} is missing: {marker}"))
            .parse()
            .unwrap_or_else(|error| panic!("copy-user {key} failed: {error}"))
    }

    struct OwnedExport {
        _base: tempfile::TempDir,
        blobs: PathBuf,
        root: PathBuf,
        tree: PathBuf,
        body: PathBuf,
        source: PathBuf,
        first: String,
        second: String,
        digest: String,
        value: &'static str,
    }

    impl OwnedExport {
        fn order(&self, copy: Account) -> Value {
            json!({
                "root": &self.root,
                "repository": &self.tree,
                "head": &self.second,
                "start": &self.first,
                "user": {"uid": copy.user, "gid": copy.group},
                "objects_sha256": &self.digest,
                "sources": [{"path": &self.source, "kind": "file"}],
                "body": "notes/body.txt",
            })
        }
    }

    /// `root` is the directory the order names. `bind_export` opens it. The workspace belongs to `copy`.
    fn owned_export(copy: Account) -> OwnedExport {
        let base = tempfile::tempdir().expect("base");
        let blobs = base.path().join("blobs");
        std::fs::create_dir(&blobs).expect("blobs");
        let root = base.path().join("admitted");
        let tree = root.join("srv/workspace");
        std::fs::create_dir_all(&tree).expect("workspace");
        mode(base.path(), 0o755);
        mode(&root, 0o755);
        mode(&root.join("srv"), 0o755);
        git(&tree, &["init", "--quiet"]);
        std::fs::write(tree.join("a.txt"), "one\n").expect("file");
        git(&tree, &["add", "a.txt"]);
        git(&tree, &["commit", "--quiet", "-m", "one"]);
        let first = git(&tree, &["rev-parse", "HEAD"]);
        std::fs::write(tree.join("a.txt"), "two\n").expect("file");
        git(&tree, &["commit", "--quiet", "-am", "two"]);
        let second = git(&tree, &["rev-parse", "HEAD"]);
        let value = secret();
        std::fs::create_dir(tree.join("notes")).expect("notes");
        let body = tree.join("notes/body.txt");
        std::fs::write(&body, format!("see {value}\n")).expect("body");
        mode(&body, 0o600);
        let source = root.join("secret.txt");
        std::fs::write(&source, format!("{value}\n")).expect("source");
        mode(&source, 0o644);
        let digest = digest_of(&tree, &second, &first);
        give(&tree, copy.user, copy.group);
        let owned = std::fs::metadata(&tree).expect("workspace owner");
        assert_eq!(
            owned.uid(),
            copy.user,
            "the workspace is owned by the copy user"
        );
        assert_eq!(
            owned.gid(),
            copy.group,
            "the workspace group is the copy user"
        );
        OwnedExport {
            _base: base,
            blobs,
            root,
            tree,
            body,
            source,
            first,
            second,
            digest,
            value,
        }
    }

    fn private_file(held: &OwnedExport, copy: Account, caller: Account) {
        let private = std::fs::metadata(&held.body).expect("body owner");
        assert_eq!(
            private.uid(),
            copy.user,
            "the body is owned by the copy user"
        );
        assert_eq!(private.gid(), copy.group, "the body group is the copy user");
        assert_eq!(private.mode() & 0o777, 0o600, "the body is mode 0600");
        let seen = run_as(copy, "/bin/cat", &held.body);
        assert!(
            seen.status.success(),
            "setuid {} cat failed: {}",
            copy.user,
            String::from_utf8_lossy(&seen.stderr)
        );
        assert!(String::from_utf8_lossy(&seen.stdout).contains(held.value));
        let stated = run_as(caller, "/usr/bin/stat", &held.body);
        assert!(
            stated.status.success(),
            "setuid {} stat failed: {}",
            caller.user,
            String::from_utf8_lossy(&stated.stderr)
        );
        let denied = run_as(caller, "/bin/cat", &held.body);
        assert!(
            !denied.status.success(),
            "setuid {} read the mode 0600 body",
            caller.user
        );
        assert!(!String::from_utf8_lossy(&denied.stdout).contains(held.value));
        assert!(
            String::from_utf8_lossy(&denied.stderr).contains("Permission denied"),
            "{}",
            String::from_utf8_lossy(&denied.stderr)
        );
    }

    fn account(name: &str) -> Account {
        let output = Command::new("getent")
            .args(["passwd", name])
            .output()
            .unwrap_or_else(|error| panic!("getent passwd {name} failed: {error}"));
        assert!(
            output.status.success(),
            "getent passwd {name} failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        let line = String::from_utf8(output.stdout).expect("passwd is utf-8");
        let mut fields = line.trim().split(':');
        assert_eq!(
            fields.next(),
            Some(name),
            "getent passwd {name} returned {line}"
        );
        let user = fields
            .nth(1)
            .unwrap_or("")
            .parse::<u32>()
            .unwrap_or_else(|error| panic!("getent passwd {name} uid failed: {error}"));
        let group = fields
            .next()
            .unwrap_or("")
            .parse::<u32>()
            .unwrap_or_else(|error| panic!("getent passwd {name} gid failed: {error}"));
        Account { user, group }
    }

    fn give(path: &Path, uid: u32, gid: u32) {
        if let Ok(entries) = std::fs::read_dir(path) {
            for entry in entries {
                let entry = entry
                    .unwrap_or_else(|error| panic!("read_dir {} failed: {error}", path.display()));
                give(&entry.path(), uid, gid);
            }
        }
        std::os::unix::fs::chown(path, Some(uid), Some(gid))
            .unwrap_or_else(|error| panic!("chown {} failed: {error}", path.display()));
    }

    fn run_as(account: Account, program: &str, path: &Path) -> std::process::Output {
        use std::os::unix::process::CommandExt as _;
        let mut command = Command::new(program);
        command.arg(path);
        // SAFETY: `pre_exec` runs in the child after `fork` and before `exec`, and drops to the account.
        unsafe {
            command.pre_exec(move || crate::drop_to(account.user, account.group));
        }
        command.output().unwrap_or_else(|error| {
            panic!(
                "setuid {}:{} for {program} failed: {error}",
                account.user, account.group
            )
        })
    }
}
