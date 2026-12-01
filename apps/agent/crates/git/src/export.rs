//! `git.export.scan`: whether the objects between two commits hold a source value or a private key.

use std::collections::HashSet;
use std::io::{ErrorKind, Read};
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};

use serde::Deserialize;
use serde_json::Value;

use crate::{
    commit, invalid, parse, path, require_repository, Failure, NodeSystem, OUTPUT_LIMIT, LOCAL_SECONDS,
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

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct ExportInput {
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
    let repository = path(&input.repository, "repository")?;
    no_wildcard(&repository)?;
    let head = commit(&input.head)?;
    let start = commit(&input.start)?;
    let system = system.as_user(input.user.uid, input.user.gid);
    system.within_budget()?;
    if !system.exists(UNAVAILABLE, &repository)? {
        return Err(Failure::new(
            "git.repository_missing",
            "the repository is not there",
        ));
    }
    require_repository(&system, FAILED, &repository, crate::Kind::Root)?;
    let repository = std::fs::canonicalize(&repository)
        .map_err(|_| Failure::new(UNAVAILABLE, "the repository is not there"))?;
    no_wildcard(&repository)?;
    let values = sources(&input.sources)?;
    if let Some(discover) = &input.discover {
        discovered(discover)?;
    }
    let body = input
        .body
        .as_deref()
        .map(|body| read_body(&system, &repository, body))
        .transpose()?
        .flatten();
    if !commit_exists(&system, &repository, head)? || !commit_exists(&system, &repository, start)? {
        return Err(Failure::new(
            UNAVAILABLE,
            "the head or the start is not a commit in the repository",
        ));
    }
    let objects = rev_list(&system, &repository, head, start)?;
    if objects.len() > MAX_OBJECTS {
        return Err(Failure::new(
            UNAVAILABLE,
            "the export is larger than the scan allows",
        ));
    }
    if object_digest(&objects) != input.objects_sha256 {
        return Err(Failure::new(
            UNAVAILABLE,
            "the object set does not match the order",
        ));
    }
    // The signed deadline covers the walk, not only the Git calls above it.
    system.mark("objects");
    system.within_budget()?;
    let mut counts = vec![0_u32; values.len()];
    let mut keys = 0_u32;
    for id in &objects {
        system.within_budget()?;
        let (kind, data) = object(&system, &repository, id)?;
        for (index, value) in values.iter().enumerate() {
            if find_at(&data, value).is_some() {
                bump(&mut counts[index])?;
            }
        }
        if matches!(kind.as_str(), "blob" | "commit") {
            keys = keys
                .checked_add(private_key_count(&data))
                .ok_or_else(|| Failure::new(FAILED, "the count does not fit"))?;
        }
    }
    if let Some(body) = &body {
        system.within_budget()?;
        for (index, value) in values.iter().enumerate() {
            if find_at(body, value).is_some() {
                bump(&mut counts[index])?;
            }
        }
    }
    let shown = public(&system, &repository, start, &values, &counts)?;
    let mut count = keys;
    for (index, hits) in counts.iter().enumerate() {
        if !shown.contains(&index) {
            count = count
                .checked_add(*hits)
                .ok_or_else(|| Failure::new(FAILED, "the count does not fit"))?;
        }
    }
    Ok(Export {
        verdict: if count == 0 { "clean" } else { "refused" },
        count,
    })
}

fn bump(slot: &mut u32) -> Result<(), Failure> {
    *slot = slot
        .checked_add(1)
        .ok_or_else(|| Failure::new(FAILED, "the count does not fit"))?;
    Ok(())
}

fn digest_field(value: &str) -> Result<(), Failure> {
    if value.len() == 64 && value.bytes().all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f')) {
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

/// Source values in the order the files are named, then the order each file yields them. The first copy of a byte
/// string wins. A missing optional file, a link and a value under 16 bytes are skipped. A required file that is not
/// there, and any source that cannot be read, fail closed.
fn sources(listed: &[Source]) -> Result<Vec<Vec<u8>>, Failure> {
    let mut values = Vec::new();
    let mut seen = HashSet::new();
    for source in listed {
        let file = path(&source.path, "source")?;
        match read_regular(&file, SOURCE_BYTES)? {
            Some(raw) => {
                for value in kind_values(&source.kind, &raw) {
                    let bytes = value.into_bytes();
                    if bytes.len() < MINIMUM || !seen.insert(bytes.clone()) {
                        continue;
                    }
                    values.push(bytes);
                }
            }
            None if source.presence == Presence::Required => {
                return Err(Failure::new(
                    UNAVAILABLE,
                    "a required source is not a plain file",
                ));
            }
            None => {}
        }
    }
    Ok(values)
}

/// At least one real child directory. A symlink is not a machine, and an empty directory is incomplete coverage.
fn discovered(spec: &Discover) -> Result<(), Failure> {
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
    let directory = path(&spec.path, "discover")?;
    let entries = std::fs::read_dir(&directory).map_err(|_| {
        Failure::new(UNAVAILABLE, "the nested copy shows no inner machine")
    })?;
    let mut found = 0_u32;
    for entry in entries {
        let entry = entry.map_err(|_| {
            Failure::new(UNAVAILABLE, "the nested copy shows no inner machine")
        })?;
        let kind = entry.file_type().map_err(|_| {
            Failure::new(UNAVAILABLE, "the nested copy shows no inner machine")
        })?;
        if kind.is_symlink() || !kind.is_dir() {
            continue;
        }
        if let Some(fragment) = &spec.contains {
            let name = entry.file_name();
            if !name.to_string_lossy().contains(fragment.as_str()) {
                continue;
            }
        }
        found = found.saturating_add(1);
    }
    if found == 0 {
        return Err(Failure::new(
            UNAVAILABLE,
            "the nested copy shows no inner machine",
        ));
    }
    Ok(())
}

fn kind_values(kind: &Kind, raw: &[u8]) -> Vec<String> {
    let text = String::from_utf8_lossy(raw);
    match kind {
        Kind::Env => env_values(&text).into_iter().map(|(_, value)| value).collect(),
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

fn strip_inline_comment(value: &str) -> String {
    let bytes = value.as_bytes();
    let mut index = 0;
    while index + 1 < bytes.len() {
        if bytes[index].is_ascii_whitespace() && bytes[index + 1] == b'#' {
            let mut start = index;
            while start > 0 && bytes[start - 1].is_ascii_whitespace() {
                start -= 1;
            }
            return value[..start].to_owned();
        }
        index += 1;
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

/// `Ok(None)` is a confirmed absence or a link, which an optional source skips. Any other open or read failure is
/// incomplete coverage.
fn read_regular(path: &Path, limit: u64) -> Result<Option<Vec<u8>>, Failure> {
    let mut opened = std::fs::OpenOptions::new();
    opened.read(true);
    opened.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    let file = match opened.open(path) {
        Ok(file) => file,
        Err(error) if error.kind() == ErrorKind::NotFound || error.raw_os_error() == Some(libc::ELOOP) => {
            return Ok(None);
        }
        Err(_) => return Err(Failure::new(UNAVAILABLE, "a source could not be read")),
    };
    let meta = file
        .metadata()
        .map_err(|_| Failure::new(UNAVAILABLE, "a source could not be read"))?;
    if !meta.is_file() {
        return Ok(None);
    }
    let mut taken = file.take(limit);
    let mut bytes = Vec::new();
    std::io::Read::read_to_end(&mut taken, &mut bytes)
        .map_err(|_| Failure::new(UNAVAILABLE, "a source could not be read"))?;
    Ok(Some(bytes))
}

/// The proposed body, read as the workspace user. A confirmed absence is `Ok(None)`. A link, a directory or a failed
/// read stays an error, so confinement and a real failure are not treated as an empty publication.
fn read_body(system: &NodeSystem, repository: &Path, relative: &str) -> Result<Option<Vec<u8>>, Failure> {
    let Some(at) = locate_body(repository, relative)? else {
        return Ok(None);
    };
    match system.read_limited(&at, BODY_LIMIT) {
        Ok(bytes) => Ok(Some(bytes)),
        Err(failure) if failure.code == "git.read_timeout" => Err(failure),
        Err(_) => Err(Failure::new(
            UNAVAILABLE,
            "the proposed body could not be read",
        )),
    }
}

fn locate_body(repository: &Path, relative: &str) -> Result<Option<PathBuf>, Failure> {
    if relative.is_empty()
        || relative.starts_with('/')
        || relative.bytes().any(|byte| byte == 0 || byte == b'\n' || byte == b'\r')
        || relative
            .split('/')
            .any(|part| part.is_empty() || part == "." || part == "..")
    {
        return Err(invalid("body is not a path inside the repository"));
    }
    let mut at = repository.to_path_buf();
    let parts: Vec<&str> = relative.split('/').collect();
    for (index, part) in parts.iter().enumerate() {
        match std::fs::symlink_metadata(&at) {
            Ok(meta) if meta.file_type().is_symlink() || !meta.is_dir() => {
                return Err(Failure::new(
                    UNAVAILABLE,
                    "the proposed body is not a plain file",
                ));
            }
            Ok(_) => {}
            Err(error) if error.kind() == ErrorKind::NotFound => return Ok(None),
            Err(_) => {
                return Err(Failure::new(
                    UNAVAILABLE,
                    "the proposed body is not a plain file",
                ))
            }
        }
        at.push(part);
        if index + 1 != parts.len() {
            continue;
        }
        match std::fs::symlink_metadata(&at) {
            Ok(meta) if meta.file_type().is_symlink() || !meta.is_file() => {
                return Err(Failure::new(
                    UNAVAILABLE,
                    "the proposed body is not a plain file",
                ));
            }
            Ok(_) => return Ok(Some(at)),
            Err(error) if error.kind() == ErrorKind::NotFound => return Ok(None),
            Err(_) => {
                return Err(Failure::new(
                    UNAVAILABLE,
                    "the proposed body is not a plain file",
                ))
            }
        }
    }
    Err(invalid("body is not a path inside the repository"))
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
        &[
            "rev-list",
            "--objects",
            head,
            "--not",
            start,
            "--",
        ],
        MAX_LISTING,
    )?;
    let mut ids = Vec::new();
    for line in bytes.split(|byte| *byte == b'\n') {
        if line.is_empty() {
            continue;
        }
        let id = line.split(|byte| *byte == b' ').next().unwrap_or(line);
        let id = std::str::from_utf8(id).map_err(|_| Failure::new(FAILED, "rev-list returned an unexpected object"))?;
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
    let text = String::from_utf8(bytes).map_err(|_| Failure::new(FAILED, "git answered bytes that are not UTF-8"))?;
    Ok(text.trim_end_matches(['\n', '\r']).to_owned())
}

fn find_at(data: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.is_empty() || needle.len() > data.len() {
        return None;
    }
    data.windows(needle.len()).position(|window| window == needle)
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
    if body.iter().filter(|byte| !byte.is_ascii_whitespace()).count() < PRIVATE_KEY_BODY {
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
    if colon == 0 || !rest[..colon].iter().all(|byte| byte.is_ascii_alphanumeric() || *byte == b'-') {
        return None;
    }
    if rest.get(colon + 1) != Some(&b' ') {
        return None;
    }
    let line = rest.iter().skip(colon + 2).position(|byte| *byte == b'\n')?;
    Some(at + colon + 2 + line + 1)
}

fn body_line(data: &[u8], at: usize) -> Option<usize> {
    let rest = data.get(at..)?;
    let end = rest.iter().position(|byte| *byte == b'\n')?;
    let mut line = &rest[..end];
    if line.last() == Some(&b'\r') {
        line = &line[..line.len() - 1];
    }
    if line.len() < 16 || !line.iter().all(|byte| byte.is_ascii_alphanumeric() || matches!(*byte, b'+' | b'/' | b'=')) {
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

    fn scratch() -> (tempfile::TempDir, NodeSystem) {
        let dir = tempfile::tempdir().expect("scratch");
        std::fs::create_dir(dir.path().join("blobs")).expect("blobs");
        let system = NodeSystem::new(dir.path().join("blobs"));
        (dir, system)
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

    /// Python's `re.sub(r'\s+#.*$', '', value)` for ASCII white space: the whole run before `#` goes.
    fn reference_comment(value: &str) -> String {
        let bytes = value.as_bytes();
        let mut index = 0;
        while index < bytes.len() {
            if bytes[index].is_ascii_whitespace() {
                let mut end = index;
                while end < bytes.len() && bytes[end].is_ascii_whitespace() {
                    end += 1;
                }
                if bytes.get(end) == Some(&b'#') {
                    return value[..index].to_owned();
                }
                index = end;
            } else {
                index += 1;
            }
        }
        value.to_owned()
    }

    #[test]
    fn a_clean_export_a_refused_export_and_a_missing_revision() {
        let (dir, system) = scratch();
        let (tree, first, second) = work(dir.path());
        let source = dir.path().join("secret.txt");
        std::fs::write(&source, format!("{}\n", secret())).expect("source");
        let clean = prepared(&tree, &second, &first, json!([{"path": source, "kind": "file"}]));
        let done = answered(&system, &clean);
        assert_eq!(done, Export { verdict: "clean", count: 0 });
        let encoded = serde_json::to_string(&done).expect("json");
        assert_eq!(encoded, r#"{"verdict":"clean","count":0}"#);
        assert!(!encoded.contains(secret()));

        std::fs::write(tree.join("a.txt"), format!("{}\n", secret())).expect("blob");
        git(&tree, &["commit", "--quiet", "-am", "holds it"]);
        let third = git(&tree, &["rev-parse", "HEAD"]);
        let refused = prepared(&tree, &third, &second, json!([{"path": source, "kind": "file"}]));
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
            &json!({"repository": tree, "head": missing, "start": first, "user": {"uid": uid, "gid": gid},
                "objects_sha256": "ab".repeat(32), "sources": []}),
        )
        .expect_err("missing");
        assert_eq!(failure.code, UNAVAILABLE);
        assert_eq!(failure.detail, "the export cannot be scanned");
        assert!(!failure.detail.contains(secret()));
    }

    #[test]
    fn a_value_the_start_tree_holds_is_not_a_hit_and_a_short_value_is_skipped() {
        let (dir, system) = scratch();
        let (tree, first, second) = work(dir.path());
        let held = dir.path().join("held.txt");
        std::fs::write(&held, "one\n").expect("held");
        let short = dir.path().join("short.txt");
        std::fs::write(&short, "too-short\n").expect("short");
        let order = prepared(&tree, &second, &first, json!([
            {"path": held, "kind": "file"},
            {"path": short, "kind": "file"}
        ]));
        assert_eq!(
            answered(&system, &order),
            Export { verdict: "clean", count: 0 }
        );
        let fresh = dir.path().join("fresh.txt");
        let value = "another-value-0123456789";
        std::fs::write(&fresh, format!("{value}\n")).expect("fresh");
        std::fs::write(tree.join("b.txt"), format!("{value}\n")).expect("new");
        git(&tree, &["add", "b.txt"]);
        git(&tree, &["commit", "--quiet", "-m", "adds it"]);
        let third = git(&tree, &["rev-parse", "HEAD"]);
        let order = prepared(&tree, &third, &second, json!([
            {"path": held, "kind": "file"},
            {"path": fresh, "kind": "file"}
        ]));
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
        let again = dir.path().join("public.txt");
        std::fs::write(&again, format!("{public_value}\n")).expect("source");
        assert_eq!(
            answered(
                &system,
                &prepared(&tree, &repeated, &published, json!([{"path": again, "kind": "file"}]))
            ),
            Export { verdict: "clean", count: 0 }
        );
    }

    #[test]
    fn a_private_key_block_refuses_and_a_short_stub_does_not() {
        let (dir, system) = scratch();
        let (tree, first, second) = work(dir.path());
        let line = "A".repeat(64);
        let block = format!("-----BEGIN PRIVATE KEY-----\n{line}\n{line}\n-----END PRIVATE KEY-----\n");
        assert_eq!(private_key_count(block.as_bytes()), 1);
        let rsa = format!("-----BEGIN RSA PRIVATE KEY-----\n{line}\n{line}\n-----END RSA PRIVATE KEY-----\n");
        let header = format!("-----BEGIN PRIVATE KEY-----\nProc-Type: 4,ENCRYPTED\n\n{line}\n{line}\n-----END PRIVATE KEY-----\n");
        let crlf = format!("-----BEGIN PRIVATE KEY-----\r\n{line}\r\n{line}\r\n-----END PRIVATE KEY-----\r\n");
        assert_eq!(private_key_count(rsa.as_bytes()), 1);
        assert_eq!(private_key_count(header.as_bytes()), 1);
        assert_eq!(private_key_count(crlf.as_bytes()), 1);
        assert_eq!(private_key_count(format!("-----BEGIN PRIVATE KEY-----\n{line}\n-----END PRIVATE KEY-----\n").as_bytes()), 0);
        assert_eq!(private_key_count(b"-----BEGIN PRIVATE KEY-----\nshort\n-----END PRIVATE KEY-----\n"), 0);
        std::fs::write(tree.join("key.pem"), &block).expect("key");
        git(&tree, &["add", "key.pem"]);
        git(&tree, &["commit", "--quiet", "-m", "key"]);
        let third = git(&tree, &["rev-parse", "HEAD"]);
        let done = answered(
            &system,
            &prepared(&tree, &third, &second, json!([])),
        );
        assert_eq!(done.verdict, "refused");
        assert!(done.count >= 1);
        let encoded = serde_json::to_string(&done).expect("json");
        assert!(!encoded.contains("BEGIN"));
        assert!(!encoded.contains(&line));
        let _ = first;
    }

    #[test]
    fn a_proposed_body_is_scanned_and_a_link_source_is_skipped() {
        let (dir, system) = scratch();
        let (tree, first, second) = work(dir.path());
        let source = dir.path().join("secret.txt");
        std::fs::write(&source, format!("{}\n", secret())).expect("source");
        std::os::unix::fs::symlink(&source, dir.path().join("linked.txt")).expect("link");
        std::fs::write(tree.join("note.txt"), format!("see {}\n", secret())).expect("body");
        let mut order = prepared(&tree, &second, &first, json!([
            {"path": dir.path().join("linked.txt"), "kind": "file"},
            {"path": source, "kind": "file"}
        ]));
        order["body"] = json!("note.txt");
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
        ] {
            assert_eq!(strip_inline_comment(value), reference_comment(value), "{value:?}");
        }
        let (dir, system) = scratch();
        let (tree, first, _second) = work(dir.path());
        let value = secret();
        let env = dir.path().join("app.env");
        std::fs::write(&env, format!("TOKEN={value}   # note\n")).expect("env");
        std::fs::write(tree.join("a.txt"), format!("{value}\n")).expect("blob");
        git(&tree, &["commit", "--quiet", "-am", "holds the stripped value"]);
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
        let (dir, system) = scratch();
        let (tree, first, second) = work(dir.path());
        let mut absent = prepared(&tree, &second, &first, json!([]));
        absent["body"] = json!(".git/orbit/proposed-pr-bodies/missing.md");
        assert_eq!(
            answered(&system, &absent),
            Export { verdict: "clean", count: 0 }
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
        let (dir, system) = scratch();
        let (tree, first, second) = work(dir.path());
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
        let (dir, system) = scratch();
        let (tree, first, second) = work(dir.path());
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
            matches!(failure.code, "git.run_failed" | "git.export_failed" | "git.read_failed"),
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
        let failure = export_scan(&spent, &prepared(&tree, &second, &first, json!([]))).expect_err("deadline");
        assert_eq!(failure.code, "git.read_timeout");
        assert_eq!(failure.detail, "stopped at the order's budget");
    }

    #[test]
    fn an_unreadable_source_and_a_nested_copy_without_a_machine_are_incomplete() {
        let (dir, system) = scratch();
        let (tree, first, second) = work(dir.path());
        let missing = dir.path().join("missing.env");
        assert_eq!(
            answered(
                &system,
                &prepared(&tree, &second, &first, json!([{"path": missing, "kind": "env"}]))
            ),
            Export { verdict: "clean", count: 0 },
            "an optional absence is a normal source"
        );
        let blocked = dir.path().join("blocked.env");
        std::fs::write(&blocked, format!("TOKEN={}\n", secret())).expect("blocked");
        let mut permissions = std::fs::metadata(&blocked).expect("meta").permissions();
        permissions.set_mode(0o0);
        std::fs::set_permissions(&blocked, permissions).expect("mode");
        if std::fs::read(&blocked).is_err() {
            let failure = export_scan(
                &system,
                &prepared(&tree, &second, &first, json!([{"path": blocked, "kind": "env"}])),
            )
            .expect_err("unreadable");
            assert_eq!(failure.code, UNAVAILABLE);
            assert!(!failure.detail.contains(secret()));
        }
        let folder = dir.path().join("folder");
        std::fs::create_dir(&folder).expect("folder");
        let required = prepared(&tree, &second, &first, json!([{"path": folder, "kind": "file", "presence": "required"}]));
        let failure = export_scan(&system, &required).expect_err("required");
        assert_eq!(failure.code, UNAVAILABLE);

        let machines = dir.path().join("machines");
        std::fs::create_dir(&machines).expect("machines");
        let mut nested = prepared(&tree, &second, &first, json!([]));
        nested["discover"] = json!({"path": machines, "contains": "nested"});
        assert_eq!(export_scan(&system, &nested).expect_err("empty").code, UNAVAILABLE);
        std::fs::create_dir(machines.join("demo-nested-1")).expect("machine");
        assert_eq!(
            answered(&system, &nested),
            Export { verdict: "clean", count: 0 }
        );
    }

    #[test]
    fn an_object_over_the_scan_limit_fails_closed_without_a_verdict() {
        let (dir, system) = scratch();
        let (tree, first, _second) = work(dir.path());
        let mut bytes = vec![b'a'; MAX_OBJECT + 1];
        bytes[0] = b'b';
        std::fs::write(tree.join("large.bin"), &bytes).expect("large");
        git(&tree, &["add", "large.bin"]);
        git(&tree, &["commit", "--quiet", "-m", "large"]);
        let third = git(&tree, &["rev-parse", "HEAD"]);
        let failure = export_scan(&system, &prepared(&tree, &third, &first, json!([]))).expect_err("large");
        assert_eq!(failure.code, UNAVAILABLE);
        assert_eq!(failure.detail, "the export cannot be scanned");
        assert!(!failure.detail.contains("large.bin"));
    }

    #[test]
    fn a_refused_repository_keeps_its_configuration_key_out_of_the_detail() {
        let (dir, system) = scratch();
        let (tree, first, second) = work(dir.path());
        git(
            &tree,
            &[
                "config",
                "url.http://review-marker-key/.insteadOf",
                "review-marker-value",
            ],
        );
        let failure = export_scan(&system, &prepared(&tree, &second, &first, json!([]))).expect_err("refused");
        assert_eq!(failure.code, "git.repository_refused");
        assert_eq!(failure.detail, "the repository is refused");
        assert!(!failure.detail.contains("review-marker"));
        assert!(!failure.detail.contains("instead"));
    }
}
