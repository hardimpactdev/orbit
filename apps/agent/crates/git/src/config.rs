//! `git.config.ensure`: one key of the `at` user's global Git configuration inside an instance, as desired state.

use std::path::Path;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::{invalid, parse, path, Entry, Failure, NodeSystem, LOCAL_SECONDS};

const CODE: &str = "git.config_failed";

/// The longest `user.name` or `user.email` value, in bytes.
const IDENTITY_BYTES: usize = 256;

/// The global files Git reads for a user with no `XDG_CONFIG_HOME`, relative to the home directory.
const GLOBAL_FILES: [&str; 2] = [".gitconfig", ".config/git/config"];

/// The keys this action writes: the trusted work tree and the identity of commits.
const KEYS: [&str; 3] = ["safe.directory", "user.name", "user.email"];

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct ConfigInput {
    /// The configuration Git writes: only the user's global one, which Git itself locates.
    scope: Scope,
    /// One of `safe.directory`, `user.name` and `user.email`.
    key: String,
    /// The values the key holds, in order, as literal data; empty for `absent`.
    #[serde(default)]
    values: Vec<String>,
    state: State,
    /// With `present` and exactly one value: a key that holds any value keeps it, and only a missing key is written.
    #[serde(default)]
    keep_existing: bool,
    /// The instance and user Git runs as: required, as the file is a guest's.
    at: crate::At,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
enum Scope {
    Global,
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

/// Puts one key of the `at` user's global Git configuration inside an instance into its desired state through Git's own
/// `git config --global` writes, each under Git's lockfile, run as that user with the home directory the guest's
/// `getent passwd` names. A global file that is a link or no plain file refuses `git.config_link` before any write.
/// `present` makes the key hold exactly `values` (with `keep_existing` and its one value, only when it holds none),
/// `absent` removes every value. Each run reads the key first and does only the missing work: when the values held are
/// the first of the wanted ones, it adds the rest; otherwise it removes them all and adds the wanted ones. So a run after
/// an interruption completes the set, and answers 0 only when the file holds it.
///
/// # Errors
///
/// `git.input_invalid`, `git.config_link`, `git.config_failed`, or the instance failures.
pub fn config_ensure(system: &NodeSystem, input: &Value) -> Result<Configured, Failure> {
    let input: ConfigInput = parse(input)?;
    let Scope::Global = input.scope;
    if !KEYS.contains(&input.key.as_str()) {
        return Err(invalid(
            "key is not safe.directory, user.name or user.email",
        ));
    }
    for value in &input.values {
        checked(&input.key, value, &input.at)?;
    }
    match input.state {
        State::Present if input.values.is_empty() => return Err(invalid("present needs values")),
        State::Present if input.keep_existing && input.values.len() != 1 => {
            return Err(invalid("keep_existing takes exactly one value"))
        }
        State::Absent if !input.values.is_empty() || input.keep_existing => {
            return Err(invalid("absent takes no values and no keep_existing"))
        }
        _ => {}
    }
    let guest = system.targeted(Some(&input.at), None)?;
    let home = guest.home()?;
    // Git writes through a link: a global file that is one, or any other non-plain file, refuses before any write.
    for file in GLOBAL_FILES {
        let file = home.join(file);
        if !matches!(guest.probe(CODE, &file)?.0, Entry::Missing | Entry::File) {
            return Err(Failure::new(
                "git.config_link",
                format!("{} is a link or no plain file", file.display()),
            ));
        }
    }
    let system = &guest.with_home(&home);
    let folder = Path::new("/");
    let key = input.key.as_str();
    let before = read(system, folder, key)?;
    let wanted: Vec<String> = match input.state {
        State::Absent => Vec::new(),
        State::Present if input.keep_existing && !before.is_empty() => before.clone(),
        State::Present => input.values.clone(),
    };
    let mut changes = 0;
    let missing = if wanted.starts_with(&before) {
        &wanted[before.len()..]
    } else {
        system.bytes(
            CODE,
            folder,
            &["config", "--global", "--unset-all", "--", key],
        )?;
        changes += 1;
        &wanted[..]
    };
    for value in missing {
        system.bytes(
            CODE,
            folder,
            &["config", "--global", "--add", "--", key, value],
        )?;
        changes += 1;
    }
    let after = read(system, folder, key)?;
    if after != wanted {
        return Err(Failure::new(CODE, "the key does not read back as asked"));
    }
    Ok(Configured {
        values: after,
        changes,
    })
}

/// One value for its key, refused (`git.input_invalid`) before anything runs. A `safe.directory` value is an absolute,
/// normal path with no `*` anywhere, as `*` and a final `/*` trust every repository. A `user.name` or `user.email` value
/// holds no control byte and at most 256 bytes.
fn checked(key: &str, value: &str, at: &crate::At) -> Result<(), Failure> {
    if key == "safe.directory" {
        let trusted = path(value, "a safe.directory value")?;
        crate::trustable(Some(at), &trusted)?;
        if value.contains('*') {
            return Err(invalid("a safe.directory value holds no `*`"));
        }
    } else if value.len() > IDENTITY_BYTES || value.chars().any(char::is_control) {
        return Err(invalid(
            "an identity value holds at most 256 bytes and no control byte",
        ));
    }
    Ok(())
}

/// Every value of the key in the user's global configuration, NUL-delimited and never following an include; an empty
/// value stays a value. No global file holds none.
fn read(system: &NodeSystem, folder: &Path, key: &str) -> Result<Vec<String>, Failure> {
    let ran = system.git(
        LOCAL_SECONDS,
        folder,
        &[
            "config",
            "--global",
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
