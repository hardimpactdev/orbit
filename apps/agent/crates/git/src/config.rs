//! `git.config.ensure`: one key of one Git configuration file, as desired state.

use std::path::Path;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::{invalid, parse, path, Failure, NodeSystem, LOCAL_SECONDS};

const CODE: &str = "git.config_failed";

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct ConfigInput {
    /// The configuration file, an absolute path; `git config --file` makes it when a value is added.
    file: String,
    /// One key, `section.name`, with no subsection.
    key: String,
    /// The values the key holds, in order; empty for `absent`.
    #[serde(default)]
    values: Vec<String>,
    state: State,
    /// With `present`: a key that holds any value keeps it, and only a missing key is written.
    #[serde(default)]
    keep_existing: bool,
    /// The instance and user Git runs as, instead of the Node.
    #[serde(default, deserialize_with = "crate::given")]
    at: Option<crate::At>,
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
    /// 1 when the key was rewritten or removed, 0 on a repeat.
    pub changes: u32,
}

/// A key `section.name`: each part an ASCII letter followed by letters, digits and `-`, as Git admits them. A key that
/// can redirect a transport, start a program or include another file refuses, as a repository holding it would.
fn key(value: &str) -> Result<String, Failure> {
    let part = |part: &str| {
        part.bytes()
            .next()
            .is_some_and(|byte| byte.is_ascii_alphabetic())
            && part
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
    };
    let lower = value.to_ascii_lowercase();
    match value.split_once('.') {
        Some((section, name)) if part(section) && part(name) && !crate::refused_key(&lower) => {
            Ok(value.to_owned())
        }
        _ => Err(invalid("key is not section.name, or names a refused key")),
    }
}

/// A value Git stores as it is: no control byte but a tab, and nothing that reads as an option.
fn value(value: &str) -> Result<&str, Failure> {
    if value.starts_with('-')
        || value
            .bytes()
            .any(|byte| byte.is_ascii_control() && byte != b'\t')
    {
        Err(invalid("a value holds a control byte or starts with -"))
    } else {
        Ok(value)
    }
}

/// Puts one key of one configuration file into its desired state through `git config --file`: `present` makes the key hold
/// exactly `values` (with `keep_existing`, only when it holds none), `absent` removes every value of it. Each change is
/// read back.
///
/// # Errors
///
/// `git.input_invalid` or `git.config_failed`, and with `at` the instance failures.
pub fn config_ensure(system: &NodeSystem, input: &Value) -> Result<Configured, Failure> {
    let input: ConfigInput = parse(input)?;
    let file = path(&input.file, "file")?;
    crate::trustable(input.at.as_ref(), &file)?;
    let key = key(&input.key)?;
    let values = input
        .values
        .iter()
        .map(|item| value(item))
        .collect::<Result<Vec<_>, _>>()?;
    match input.state {
        State::Present if values.is_empty() => return Err(invalid("present needs values")),
        State::Absent if !values.is_empty() || input.keep_existing => {
            return Err(invalid("absent takes no values and no keep_existing"))
        }
        _ => {}
    }
    let folder = file
        .parent()
        .ok_or_else(|| invalid("file has no folder"))?
        .to_path_buf();
    let system = &system.targeted(input.at.as_ref(), None)?;
    let before = read(system, &folder, &file, &key)?;
    let wanted: Vec<String> = match input.state {
        State::Absent => Vec::new(),
        State::Present if input.keep_existing && !before.is_empty() => before.clone(),
        State::Present => values.iter().map(|item| (*item).to_owned()).collect(),
    };
    if before == wanted {
        return Ok(Configured {
            values: before,
            changes: 0,
        });
    }
    let name = file.display().to_string();
    if !before.is_empty() {
        write(
            system,
            &folder,
            &["config", "--file", &name, "--unset-all", "--", &key],
        )?;
    }
    for item in &wanted {
        write(
            system,
            &folder,
            &["config", "--file", &name, "--add", "--", &key, item],
        )?;
    }
    let after = read(system, &folder, &file, &key)?;
    if after != wanted {
        return Err(Failure::new(CODE, "the key does not read back as asked"));
    }
    Ok(Configured {
        values: after,
        changes: 1,
    })
}

/// Every value of the key in the file, never following an include: empty when the file or the key is missing.
fn read(
    system: &NodeSystem,
    folder: &Path,
    file: &Path,
    key: &str,
) -> Result<Vec<String>, Failure> {
    let name = file.display().to_string();
    if !system.exists(CODE, file)? {
        return Ok(Vec::new());
    }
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
        Some(0) => crate::entries(&ran.stdout)
            .map(|entry| {
                String::from_utf8(entry.to_vec())
                    .map_err(|_| Failure::new(CODE, "a value is not UTF-8"))
            })
            .collect(),
        Some(1) => Ok(Vec::new()),
        _ => Err(Failure::new(
            CODE,
            format!("git config: {}", ran.stderr.trim()),
        )),
    }
}

fn write(system: &NodeSystem, folder: &Path, args: &[&str]) -> Result<(), Failure> {
    system.bytes(CODE, folder, args).map(drop)
}
