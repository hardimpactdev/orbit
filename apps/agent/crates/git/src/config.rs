//! `git.config.ensure`: one key of one Git configuration file inside an instance, as desired state.

use std::path::Path;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::{invalid, parse, path, Failure, NodeSystem, LOCAL_SECONDS};

const CODE: &str = "git.config_failed";

/// The keys this action writes: the trusted work tree and the identity of commits.
const KEYS: [&str; 3] = ["safe.directory", "user.name", "user.email"];

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct ConfigInput {
    /// The configuration file inside the instance, an absolute path.
    file: String,
    /// One of `safe.directory`, `user.name` and `user.email`.
    key: String,
    /// The values the key holds, in order, as literal data; empty for `absent`.
    #[serde(default)]
    values: Vec<String>,
    state: State,
    /// With `present`: the key keeps every value it holds, and each requested value it lacks is added.
    #[serde(default)]
    keep_existing: bool,
    /// The instance and user Git runs as: required, as the file is a guest's.
    at: crate::At,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
enum State {
    Present,
    Absent,
}

/// What `git.config.ensure` answers: the values the key holds afterwards and the steps that changed something.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Configured {
    /// The key's values, in the file's order, read back.
    pub values: Vec<String>,
    /// The `git config` writes this run made: 0 on a repeat.
    pub changes: u32,
}

/// Puts one key of one configuration file inside an instance into its desired state through Git's own
/// `git config --file` writes, each under Git's lockfile: `present` makes the key hold exactly `values` (with
/// `keep_existing`, the values it holds plus each requested one it lacks), `absent` removes every value. Each run reads the
/// key first and does only the missing work: when the values held are the first of the wanted ones, it adds the rest;
/// otherwise it removes them all and adds the wanted ones. So a run after an interruption completes the set, and answers 0
/// only when the file holds it.
///
/// # Errors
///
/// `git.input_invalid`, `git.config_failed`, or the instance failures.
pub fn config_ensure(system: &NodeSystem, input: &Value) -> Result<Configured, Failure> {
    let input: ConfigInput = parse(input)?;
    let file = path(&input.file, "file")?;
    crate::trustable(Some(&input.at), &file)?;
    if !KEYS.contains(&input.key.as_str()) {
        return Err(invalid(
            "key is not safe.directory, user.name or user.email",
        ));
    }
    if input.values.iter().any(|value| value.contains('\0')) {
        return Err(invalid("a value holds a NUL byte"));
    }
    match input.state {
        State::Present if input.values.is_empty() => return Err(invalid("present needs values")),
        State::Absent if !input.values.is_empty() || input.keep_existing => {
            return Err(invalid("absent takes no values and no keep_existing"))
        }
        _ => {}
    }
    let folder = file
        .parent()
        .ok_or_else(|| invalid("file has no folder"))?
        .to_path_buf();
    let system = &system.targeted(Some(&input.at), None)?;
    let key = input.key.as_str();
    let name = file.display().to_string();
    let before = read(system, &folder, &file, key)?;
    let wanted: Vec<String> = match input.state {
        State::Absent => Vec::new(),
        State::Present if input.keep_existing => {
            let mut union = before.clone();
            for value in &input.values {
                if !union.contains(value) {
                    union.push(value.clone());
                }
            }
            union
        }
        State::Present => input.values.clone(),
    };
    let mut changes = 0;
    let missing = if wanted.starts_with(&before) {
        &wanted[before.len()..]
    } else {
        system.bytes(
            CODE,
            &folder,
            &["config", "--file", &name, "--unset-all", "--", key],
        )?;
        changes += 1;
        &wanted[..]
    };
    for value in missing {
        system.bytes(
            CODE,
            &folder,
            &["config", "--file", &name, "--add", "--", key, value],
        )?;
        changes += 1;
    }
    let after = read(system, &folder, &file, key)?;
    let converged = if input.keep_existing {
        input.values.iter().all(|value| after.contains(value))
    } else {
        after == wanted
    };
    if !converged {
        return Err(Failure::new(CODE, "the key does not read back as asked"));
    }
    Ok(Configured {
        values: after,
        changes,
    })
}

/// Every value of the key in the file, NUL-delimited and never following an include; an empty value stays a value. A
/// missing file holds none.
fn read(
    system: &NodeSystem,
    folder: &Path,
    file: &Path,
    key: &str,
) -> Result<Vec<String>, Failure> {
    if !system.exists(CODE, file)? {
        return Ok(Vec::new());
    }
    let name = file.display().to_string();
    let ran = system.git(
        LOCAL_SECONDS,
        folder,
        &[
            "config",
            "--file",
            &name,
            "--no-includes",
            "--null",
            "--get-all",
            "--",
            key,
        ],
    )?;
    match ran.code {
        Some(0) => {
            let mut values = Vec::new();
            let mut rest = ran.stdout.as_slice();
            while let Some(end) = rest.iter().position(|byte| *byte == 0) {
                values.push(
                    String::from_utf8(rest[..end].to_vec())
                        .map_err(|_| Failure::new(CODE, "a value is not UTF-8"))?,
                );
                rest = &rest[end + 1..];
            }
            if !rest.is_empty() {
                return Err(Failure::new(
                    CODE,
                    "git config answered an unterminated value",
                ));
            }
            Ok(values)
        }
        Some(1) => Ok(Vec::new()),
        _ => Err(Failure::new(
            CODE,
            format!("git config: {}", ran.stderr.trim()),
        )),
    }
}
