//! `git.export.scan`: whether the objects between two commits hold a source value or a private key.

use std::collections::HashSet;
use std::io::Read;
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;

use serde::Deserialize;
use serde_json::Value;

use crate::{commit, invalid, parse, path, require_repository, Failure, NodeSystem, LOCAL_SECONDS};

const FAILED: &str = "git.export_failed";
const UNAVAILABLE: &str = "git.export_unavailable";
/// A value shorter than this matches by chance. It is skipped.
const MINIMUM: usize = 16;
/// How much of one source file is read. The rest is not a value.
const SOURCE_BYTES: u64 = 1 << 20;
/// How much of a proposed body is read.
const BODY_BYTES: u64 = 65_536;
/// A private-key body, with its white space removed, must be at least this long.
const PRIVATE_KEY_BODY: usize = 100;
const SOURCES: usize = 64;

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct ExportInput {
    repository: String,
    head: String,
    start: String,
    #[serde(default)]
    sources: Vec<Source>,
    /// A path inside the repository whose bytes are scanned with the objects. Left out, no body is scanned.
    #[serde(default, deserialize_with = "crate::given")]
    body: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Source {
    path: String,
    kind: Kind,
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
/// `git.input_invalid`, `git.repository_missing`, `git.repository_refused`, `git.export_unavailable` or `git.export_failed`.
/// A detail is a fixed sentence.
pub fn export_scan(system: &NodeSystem, input: &Value) -> Result<Export, Failure> {
    let input: ExportInput = parse(input)?;
    if input.sources.len() > SOURCES {
        return Err(invalid("sources holds at most 64 files"));
    }
    let repository = path(&input.repository, "repository")?;
    let head = commit(&input.head)?;
    let start = commit(&input.start)?;
    if !system.exists(UNAVAILABLE, &repository)? {
        return Err(Failure::new(
            "git.repository_missing",
            "the repository is not there",
        ));
    }
    require_repository(system, FAILED, &repository, crate::Kind::Root)?;
    let repository = std::fs::canonicalize(&repository)
        .map_err(|_| Failure::new(UNAVAILABLE, "the repository is not there"))?;
    let values = sources(&input.sources)?;
    let body = input
        .body
        .as_deref()
        .map(|body| read_body(&repository, body))
        .transpose()?;
    if !commit_exists(system, &repository, head)? || !commit_exists(system, &repository, start)? {
        return Err(Failure::new(
            UNAVAILABLE,
            "the head or the start is not a commit in the repository",
        ));
    }
    let objects = rev_list(system, &repository, head, start)?;
    let mut hits = Vec::new();
    for id in &objects {
        let (kind, data) = object(system, &repository, id)?;
        for (index, value) in values.iter().enumerate() {
            if find_at(&data, value).is_some() {
                hits.push(Hit::Value(index));
            }
        }
        if matches!(kind.as_str(), "blob" | "commit") {
            for _ in 0..private_key_count(&data) {
                hits.push(Hit::Key);
            }
        }
    }
    if let Some(body) = &body {
        for (index, value) in values.iter().enumerate() {
            if find_at(body, value).is_some() {
                hits.push(Hit::Value(index));
            }
        }
    }
    let shown = public(system, &repository, start, &values, &hits)?;
    let count = hits
        .iter()
        .filter(|hit| match hit {
            Hit::Key => true,
            Hit::Value(index) => !shown.contains(index),
        })
        .count();
    let count = u32::try_from(count).map_err(|_| Failure::new(FAILED, "the count does not fit"))?;
    Ok(Export {
        verdict: if count == 0 { "clean" } else { "refused" },
        count,
    })
}

enum Hit {
    Value(usize),
    Key,
}

/// Source values in the order the files are named, then the order each file yields them. The first copy of a byte
/// string wins. A missing file, a link and a value under 16 bytes are skipped.
fn sources(listed: &[Source]) -> Result<Vec<Vec<u8>>, Failure> {
    let mut values = Vec::new();
    let mut seen = HashSet::new();
    for source in listed {
        let file = path(&source.path, "source")?;
        let Some(raw) = read_regular(&file, SOURCE_BYTES) else {
            continue;
        };
        for value in kind_values(&source.kind, &raw) {
            let bytes = value.into_bytes();
            if bytes.len() < MINIMUM || !seen.insert(bytes.clone()) {
                continue;
            }
            values.push(bytes);
        }
    }
    Ok(values)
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
            return value[..index].to_owned();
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

fn read_regular(path: &Path, limit: u64) -> Option<Vec<u8>> {
    let mut opened = std::fs::OpenOptions::new();
    opened.read(true);
    opened.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    let file = opened.open(path).ok()?;
    if !file.metadata().ok()?.is_file() {
        return None;
    }
    let mut taken = file.take(limit);
    let mut bytes = Vec::new();
    std::io::Read::read_to_end(&mut taken, &mut bytes).ok()?;
    Some(bytes)
}

fn read_body(repository: &Path, relative: &str) -> Result<Vec<u8>, Failure> {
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
    for part in relative.split('/') {
        let meta = std::fs::symlink_metadata(&at)
            .map_err(|_| Failure::new(UNAVAILABLE, "the proposed body is not a plain file"))?;
        if meta.file_type().is_symlink() || !meta.is_dir() {
            return Err(Failure::new(
                UNAVAILABLE,
                "the proposed body is not a plain file",
            ));
        }
        at.push(part);
    }
    read_regular(&at, BODY_BYTES)
        .ok_or_else(|| Failure::new(UNAVAILABLE, "the proposed body is not a plain file"))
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
    let kind = git_text(system, repository, &["cat-file", "-t", "--end-of-options", id])?;
    if !matches!(kind.as_str(), "blob" | "tree" | "commit" | "tag") {
        return Err(Failure::new(FAILED, "cat-file returned another object"));
    }
    let data = git_ok(
        system,
        repository,
        &["cat-file", &kind, "--end-of-options", id],
    )?;
    if !object_matches(id, &kind, &data) {
        return Err(Failure::new(FAILED, "an object does not match its id"));
    }
    Ok((kind, data))
}

fn object_matches(id: &str, kind: &str, data: &[u8]) -> bool {
    let mut header = Vec::with_capacity(kind.len() + data.len() + 24);
    header.extend(kind.as_bytes());
    header.push(b' ');
    header.extend(data.len().to_string().as_bytes());
    header.push(0);
    header.extend(data);
    let digest = if id.len() == 64 {
        sha256_hex(&header)
    } else {
        sha1_hex(&header)
    };
    digest == id
}

fn sha1_hex(bytes: &[u8]) -> String {
    use sha1::Digest;
    hex(&sha1::Sha1::digest(bytes))
}

fn sha256_hex(bytes: &[u8]) -> String {
    use sha2::Digest;
    hex(&sha2::Sha256::digest(bytes))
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
    hits: &[Hit],
) -> Result<HashSet<usize>, Failure> {
    let mut wanted = HashSet::new();
    for hit in hits {
        if let Hit::Value(index) = hit {
            wanted.insert(*index);
        }
    }
    if wanted.is_empty() {
        return Ok(wanted);
    }
    let listed = git_ok(
        system,
        repository,
        &["ls-tree", "-r", "-z", "--end-of-options", start, "--"],
    )?;
    let mut shown = HashSet::new();
    for entry in listed.split(|byte| *byte == 0) {
        if entry.is_empty() {
            continue;
        }
        let Some(id) = blob_id(entry) else {
            continue;
        };
        let data = git_ok(
            system,
            repository,
            &["cat-file", "blob", "--end-of-options", &id],
        )?;
        if !object_matches(&id, "blob", &data) {
            return Err(Failure::new(FAILED, "an object does not match its id"));
        }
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

fn git_ok(system: &NodeSystem, repository: &Path, args: &[&str]) -> Result<Vec<u8>, Failure> {
    let mut full = Vec::with_capacity(args.len() + 1);
    full.push("--no-replace-objects");
    full.extend_from_slice(args);
    let ran = system.git(LOCAL_SECONDS, repository, &full)?;
    if ran.code != Some(0) {
        return Err(Failure::new(FAILED, "git failed"));
    }
    Ok(ran.stdout)
}

fn git_text(system: &NodeSystem, repository: &Path, args: &[&str]) -> Result<String, Failure> {
    let bytes = git_ok(system, repository, args)?;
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

    fn answered(system: &NodeSystem, order: &Value) -> Export {
        export_scan(system, order).expect("scanned")
    }

    #[test]
    fn a_clean_export_a_refused_export_and_a_missing_revision() {
        let (dir, system) = scratch();
        let (tree, first, second) = work(dir.path());
        let source = dir.path().join("secret.txt");
        std::fs::write(&source, format!("{}\n", secret())).expect("source");
        let clean = json!({"repository": tree, "head": second, "start": first, "sources": [{"path": source, "kind": "file"}]});
        let done = answered(&system, &clean);
        assert_eq!(done, Export { verdict: "clean", count: 0 });
        let encoded = serde_json::to_string(&done).expect("json");
        assert_eq!(encoded, r#"{"verdict":"clean","count":0}"#);
        assert!(!encoded.contains(secret()));

        std::fs::write(tree.join("a.txt"), format!("{}\n", secret())).expect("blob");
        git(&tree, &["commit", "--quiet", "-am", "holds it"]);
        let third = git(&tree, &["rev-parse", "HEAD"]);
        let refused = json!({"repository": tree, "head": third, "start": second, "sources": [{"path": source, "kind": "file"}]});
        let done = answered(&system, &refused);
        assert_eq!(done.verdict, "refused");
        assert!(done.count >= 1);
        let encoded = serde_json::to_string(&done).expect("json");
        assert!(!encoded.contains(secret()));
        assert!(!encoded.contains("a.txt"));
        assert!(encoded.starts_with("{\"verdict\":\"refused\",\"count\":"));

        let missing = "0123456789abcdef0123456789abcdef01234567";
        let failure = export_scan(
            &system,
            &json!({"repository": tree, "head": missing, "start": first, "sources": []}),
        )
        .expect_err("missing");
        assert_eq!(failure.code, UNAVAILABLE);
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
        let order = json!({"repository": tree, "head": second, "start": first, "sources": [
            {"path": held, "kind": "file"},
            {"path": short, "kind": "file"}
        ]});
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
        let order = json!({"repository": tree, "head": third, "start": second, "sources": [
            {"path": held, "kind": "file"},
            {"path": fresh, "kind": "file"}
        ]});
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
                &json!({"repository": tree, "head": repeated, "start": published, "sources": [{"path": again, "kind": "file"}]})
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
            &json!({"repository": tree, "head": third, "start": second, "sources": []}),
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
        let order = json!({"repository": tree, "head": second, "start": first, "body": "note.txt", "sources": [
            {"path": dir.path().join("linked.txt"), "kind": "file"},
            {"path": source, "kind": "file"}
        ]});
        let done = answered(&system, &order);
        assert_eq!(done.verdict, "refused");
        assert_eq!(done.count, 1);
        assert_eq!(
            export_scan(&system, &json!({"repository": tree, "head": second, "start": first, "body": "../secret.txt", "sources": []}))
                .expect_err("escaped")
                .code,
            "git.input_invalid"
        );
    }
}
