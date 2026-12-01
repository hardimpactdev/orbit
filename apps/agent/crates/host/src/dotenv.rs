//! `dotenv.ensure`: keys of one dotenv file. Lifted from `Site::url_line` of the route family, for any key.
//!
//! With `at`, the file is inside one Incus instance on the Node ([`crate::at`]).

use std::fs as stdfs;
use std::os::unix::fs::MetadataExt as _;
use std::sync::LazyLock;

use regex::Regex;
use serde::Deserialize;

use crate::at::{self, Kind};
use crate::fs;
use crate::{absolute, invalid, parse, Failure, Ids, System, NAME};

static KEY: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^[A-Za-z_][A-Za-z0-9_]{0,127}$").expect("a valid pattern"));

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Input {
    path: String,
    /// The user the file must belong to: a link to another user's file is refused.
    user: String,
    /// Each key's desired value, in order.
    values: Vec<Pair>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Pair {
    key: String,
    value: String,
}

/// Sets each key in an existing file: the last `KEY=` line is replaced, or the line is appended. The file keeps its owner
/// and mode, and a missing file fails. Answers `1` when the file changed and `0` on a repeat.
///
/// # Errors
///
/// `host.input_invalid` for an input outside the admitted shape, and `dotenv.ensure_failed` for a missing file, a file of
/// another user, or a failed write.
pub fn dotenv_ensure(system: &impl System, input: &serde_json::Value) -> Result<u32, Failure> {
    let (body, at) = at::take(input)?;
    let input: Input = parse(&body)?;
    if !absolute(&input.path)
        || !NAME.is_match(&input.user)
        || input.values.is_empty()
        || !input.values.iter().all(|pair| KEY.is_match(&pair.key) && !pair.value.contains(['\n', '\r', '\0']))
    {
        return Err(invalid("dotenv"));
    }
    let mut keys: Vec<&str> = input.values.iter().map(|pair| pair.key.as_str()).collect();
    keys.sort_unstable();
    keys.dedup();
    if keys.len() != input.values.len() {
        return Err(invalid("a key named twice"));
    }
    match at {
        Some(at) => dotenv_at(system, &input, &at),
        None => dotenv_node(system, &input),
    }
}

/// The file on the Node.
fn dotenv_node(system: &impl System, input: &Input) -> Result<u32, Failure> {
    let failed = |detail: String| Failure::new("dotenv.ensure_failed", detail);
    let real = stdfs::canonicalize(system.path(&input.path)).map_err(|error| failed(error.to_string()))?;
    let uid = system.user(&input.user).map_err(failed)?;
    let meta = stdfs::metadata(&real).map_err(|error| failed(error.to_string()))?;
    if meta.uid() != uid {
        return Err(failed(format!("{} is not the user's own file", input.path)));
    }
    let text = stdfs::read_to_string(&real).map_err(|error| failed(error.to_string()))?;
    let Some(content) = revised(&text, &input.values) else {
        return Ok(0);
    };
    fs::replace(&real, content.as_bytes(), Ids { uid: meta.uid(), gid: meta.gid(), mode: meta.mode() & 0o7777 }).map_err(|error| failed(error.to_string()))?;
    if stdfs::read(&real).map_err(|error| failed(error.to_string()))? != content.as_bytes() {
        return Err(failed(format!("{} read-back", input.path)));
    }
    Ok(1)
}

/// The file inside the instance. A path that is not that user's plain file fails before any write. The user is resolved
/// from the instance's `/etc/passwd`, and a changed file is staged beside the target, verified, and atomically renamed into
/// place so a failed transfer never truncates the live file.
fn dotenv_at(system: &impl System, input: &Input, at: &at::At) -> Result<u32, Failure> {
    let failed = |detail: String| Failure::new("dotenv.ensure_failed", detail);
    if at.kind(system, &input.path).map_err(failed)? != Some(Kind::File) {
        return Err(failed(format!("{} is not the user's own file", input.path)));
    }
    let Some((bytes, uid, gid, mode)) = at
        .archived(system, &input.path, None, |copy| {
            let (uid, gid, mode) = system.owner_of(copy)?;
            Ok((std::fs::read(copy).map_err(|error| error.to_string())?, uid, gid, mode))
        })
        .map_err(failed)?
    else {
        return Err(failed(format!("{} is not the user's own file", input.path)));
    };
    let expected_uid = crate::account::passwd_in(system, at, &input.user)
        .map_err(failed)?
        .ok_or_else(|| failed(format!("no user {}", input.user)))?
        .uid;
    if uid != expected_uid {
        return Err(failed(format!("{} is not the user's own file", input.path)));
    }
    let text = String::from_utf8(bytes).map_err(|_| failed(format!("{} is not UTF-8", input.path)))?;
    let Some(content) = revised(&text, &input.values) else {
        return Ok(0);
    };
    at.replace(system, &input.path, content.as_bytes(), uid, gid, mode).map_err(failed)?;
    if at.kind(system, &input.path).map_err(failed)? != Some(Kind::File) {
        return Err(failed(format!("{} read-back", input.path)));
    }
    let read = at
        .archived(system, &input.path, None, |copy| {
            let owner = system.owner_of(copy)?;
            Ok((std::fs::read(copy).map_err(|error| error.to_string())?, owner))
        })
        .map_err(failed)?;
    if read != Some((content.into_bytes(), (uid, gid, mode))) {
        return Err(failed(format!("{} read-back", input.path)));
    }
    Ok(1)
}

/// The file with each named key's last line replaced, or the line appended. A value is copied as text, so `$VAR` and
/// `${VAR}` stay those characters. Keys the order does not name stay. `None` when the bytes already hold the keys.
fn revised(text: &str, values: &[Pair]) -> Option<String> {
    let mut lines: Vec<String> = text.lines().map(str::to_owned).collect();
    let mut changed = false;
    for pair in values {
        let wanted = format!("{}={}", pair.key, pair.value);
        let prefix = format!("{}=", pair.key);
        match lines.iter().rposition(|line| line.starts_with(&prefix)) {
            Some(index) if lines[index] == wanted => {}
            Some(index) => {
                lines[index] = wanted;
                changed = true;
            }
            None => {
                lines.push(wanted);
                changed = true;
            }
        }
    }
    if !changed {
        return None;
    }
    let mut content = lines.join("\n");
    content.push('\n');
    (content.as_bytes() != text.as_bytes()).then_some(content)
}
