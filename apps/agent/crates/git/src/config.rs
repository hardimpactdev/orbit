//! `git.config.ensure`: one key of one Git configuration file inside an instance, as desired state.

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::{invalid, parse, path, Failure, NodeSystem, Tool, LOCAL_SECONDS};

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
    /// With `present`: a key that holds any value keeps it, and only a missing key is written.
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
    /// 1 when the file was replaced, 0 on a repeat.
    pub changes: u32,
}

/// Puts one key of one configuration file inside an instance into its desired state: `present` makes the key hold exactly
/// `values` (with `keep_existing`, only when it holds none), `absent` removes every value. A change is written to a full copy
/// of the file beside it (`cp --preserve=mode,ownership`), through fixed `git config --file <copy>` calls, read back, checked
/// to keep the file's owner and mode, and renamed into place (`mv`), so the file holds the prior or the full state.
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
    let held = system.owner_mode(CODE, &file)?;
    if held.as_deref().is_some_and(|held| !held.starts_with("f ")) {
        return Err(Failure::new(CODE, "the file is no plain file"));
    }
    let before = match held {
        Some(_) => read(system, &folder, &file, key)?,
        None => Vec::new(),
    };
    let wanted: Vec<String> = match input.state {
        State::Absent => Vec::new(),
        State::Present if input.keep_existing && !before.is_empty() => before.clone(),
        State::Present => input.values.clone(),
    };
    if before == wanted {
        return Ok(Configured {
            values: before,
            changes: 0,
        });
    }
    let copy = copy_path(&file)?;
    let published = publish(
        system,
        &folder,
        &file,
        &copy,
        held.as_deref(),
        key,
        &before,
        &wanted,
    );
    if published.is_err() {
        // The copy never replaced the file; a failure leaves the file as it was.
        let _ = system.tool(
            CODE,
            Tool::Remove,
            &["-f", "--", &copy.display().to_string()],
        );
    }
    published?;
    let after = read(system, &folder, &file, key)?;
    if after != wanted {
        return Err(Failure::new(CODE, "the key does not read back as asked"));
    }
    Ok(Configured {
        values: after,
        changes: 1,
    })
}

/// The copy's path beside the file, unique to this run.
fn copy_path(file: &Path) -> Result<PathBuf, Failure> {
    let name = file
        .file_name()
        .ok_or_else(|| invalid("file has no name"))?
        .to_string_lossy()
        .into_owned();
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |since| since.as_nanos());
    Ok(file.with_file_name(format!(".{name}.{}.{nanos}.tmp", std::process::id())))
}

/// Writes the full desired file as `copy`, reads it back, checks its owner and mode against the file's, and renames it into
/// place.
#[expect(
    clippy::too_many_arguments,
    reason = "one publish step over the order's checked operands"
)]
fn publish(
    system: &NodeSystem,
    folder: &Path,
    file: &Path,
    copy: &Path,
    held: Option<&str>,
    key: &str,
    before: &[String],
    wanted: &[String],
) -> Result<(), Failure> {
    let name = file.display().to_string();
    let copied = copy.display().to_string();
    if held.is_some() {
        system.tool(
            CODE,
            Tool::Copy,
            &[
                "--preserve=mode,ownership",
                "--no-dereference",
                "--no-target-directory",
                "--",
                &name,
                &copied,
            ],
        )?;
    }
    if !before.is_empty() {
        system.bytes(
            CODE,
            folder,
            &["config", "--file", &copied, "--unset-all", "--", key],
        )?;
    }
    for value in wanted {
        system.bytes(
            CODE,
            folder,
            &["config", "--file", &copied, "--add", "--", key, value],
        )?;
    }
    if read(system, folder, copy, key)? != wanted {
        return Err(Failure::new(CODE, "the copy does not read back as asked"));
    }
    if let Some(held) = held {
        if system.owner_mode(CODE, copy)?.as_deref() != Some(held) {
            return Err(Failure::new(
                CODE,
                "the copy would not keep the file's owner and mode",
            ));
        }
    }
    system.tool(
        CODE,
        Tool::Move,
        &["--force", "--no-target-directory", "--", &copied, &name],
    )
}

/// Every value of the key in a file, NUL-delimited and never following an include; an empty value stays a value.
fn read(
    system: &NodeSystem,
    folder: &Path,
    file: &Path,
    key: &str,
) -> Result<Vec<String>, Failure> {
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
