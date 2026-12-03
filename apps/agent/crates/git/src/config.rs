//! `git.config.ensure`: one key of the `at` user's global Git configuration inside an instance, as desired state.

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::{invalid, parse, path, Entry, Failure, NodeSystem, LOCAL_SECONDS};

const CODE: &str = "git.config_failed";

/// The longest `user.name` or `user.email` value, in bytes.
const IDENTITY_BYTES: usize = 256;

/// The components below the home directory of each global file Git may write for a user with no `XDG_CONFIG_HOME`.
const GLOBAL_PATHS: [&[&str]; 2] = [&[".gitconfig"], &[".config", "git", "config"]];

/// The keys this action writes: the trusted work tree and the identity of commits.
const SAFE_DIRECTORY: &str = "safe.directory";
const KEYS: [&str; 3] = [SAFE_DIRECTORY, "user.name", "user.email"];

/// `git config`'s exit when the value to unset is not in the file it writes.
const NOTHING_TO_UNSET: i32 = 5;

/// The `reason` of a `keep_existing` no-op: a global file has an `includeIf` section, whose condition a work tree may
/// meet, so the identity cannot be proved missing from `/`.
pub(crate) const CONDITIONAL_INCLUDE: &str = "include_if";

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct ReadInput {
    at: crate::At,
    key: String,
}

/// Whether one global guest Git identity key has a nonblank value.
#[derive(Debug, Eq, PartialEq, Serialize)]
pub struct IdentityPresent {
    present: bool,
}

/// Check one admitted guest account's global Git identity without reading the whole configuration.
///
/// # Errors
/// Refuses unsupported keys, unavailable guests and failed or oversized Git output.
pub fn config_read(system: &NodeSystem, input: &Value) -> Result<IdentityPresent, Failure> {
    let input: ReadInput = parse(input)?;
    if !matches!(input.key.as_str(), "user.name" | "user.email") {
        return Err(invalid("key is not user.name or user.email"));
    }
    let failed = || Failure::new(CODE, "cannot read the guest's global Git identity");
    let system = system.capped(4096).limit_stderr(1024);
    let guest = system.targeted(Some(&input.at), None).map_err(|_| failed())?;
    let home = guest.home().map_err(|_| failed())?;
    let ran = guest.with_home(&home)
        .git(LOCAL_SECONDS, Path::new("/"), &["config", "--global", "--get", "--", &input.key])
        .map_err(|_| failed())?;
    let present = match ran.code {
        Some(0) => !std::str::from_utf8(&ran.stdout).map_err(|_| failed())?.trim().is_empty(),
        Some(1) => false,
        _ => return Err(failed()),
    };
    Ok(IdentityPresent { present })
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct ConfigInput {
    /// The configuration Git writes: the user's global one, which Git itself locates, or one file the order names.
    scope: Scope,
    /// One of `safe.directory`, `user.name` and `user.email`, or, for a file and `absent`, also `core.worktree` or
    /// `core.bare`.
    key: String,
    /// The values, as literal data: exactly one for an identity key, one or more for `safe.directory`. Empty only for a
    /// file removal of `core.worktree` or `core.bare`, which then removes every value of that key.
    #[serde(default)]
    values: Vec<String>,
    state: State,
    /// With `present` and an identity key: a key that holds any effective value keeps it, and only a missing key is
    /// written.
    #[serde(default)]
    keep_existing: bool,
    /// The instance and user Git runs as. Required for `global`, and absent for `file`.
    #[serde(default, deserialize_with = "crate::given")]
    at: Option<crate::At>,
    /// The configuration file `scope: file` reads and writes. An absolute path of a plain file.
    #[serde(default, deserialize_with = "crate::given")]
    file: Option<String>,
    /// The non-root account that writes a repository origin on the Node.
    #[serde(default, deserialize_with = "crate::given")]
    user: Option<crate::HostUser>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
enum Scope {
    Global,
    File,
}

/// Keys a file-scoped removal may name. The three global keys, plus the two a recovery config drops.
const FILE_KEYS: [&str; 5] = [
    SAFE_DIRECTORY,
    "user.name",
    "user.email",
    "core.worktree",
    "core.bare",
];

/// Keys a copied repository drops entirely. The caller has no list of their old values, so an empty `values` removes
/// every one.
const RECOVERY_KEYS: [&str; 2] = ["core.worktree", "core.bare"];

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
enum State {
    Present,
    Absent,
}

/// What `git.config.ensure` answers: the values the key holds afterwards and the writes that changed something.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Configured {
    /// Read back as Git reads the key, both global files and their includes: every `safe.directory` entry in order, or
    /// the one effective identity value, or none.
    pub values: Vec<String>,
    /// The `git config` writes this run made: 0 on a repeat.
    pub changes: u32,
    /// Why a `keep_existing` write was not made, when it was not: only [`CONDITIONAL_INCLUDE`].
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<&'static str>,
}

/// Puts one key of the `at` user's global Git configuration inside an instance into its desired state through Git's own
/// `git config --global` writes, each under Git's lockfile, run as that user with the home directory the guest's
/// `getent passwd` names. Before any write, every component from the home directory to each global file Git may write
/// is read without following a link; a link anywhere on those paths, the final file included and even when it is
/// missing, refuses `git.config_link`.
///
/// `safe.directory` `present` adds each value Git does not trust yet (one after the list's last empty entry) with
/// `--add`, and `absent` removes only the exact value with `--unset-all --fixed-value`: no other entry, an empty one
/// that cancels an inherited `*` included, is ever removed. An identity key's `present` sets its one value with
/// `--replace-all` unless Git's effective value is it already, or, with `keep_existing`, any value; `absent` removes
/// only the exact value. With `keep_existing`, a missing identity is written only when no global file, include
/// included, has an `includeIf` section: such a section may set it in a work tree, so the run writes nothing and
/// answers the reason. Each run reads the key as Git does, both global files and their includes, writes only what is
/// missing, and reads it back, so a repeat answers 0.
///
/// # Errors
///
/// `git.input_invalid`, `git.config_link`, `git.config_failed`, or the instance failures.
#[expect(
    clippy::too_many_lines,
    reason = "Keep validation, execution, and settlement of this primitive together"
)]
pub fn config_ensure(system: &NodeSystem, input: &Value) -> Result<Configured, Failure> {
    let input: ConfigInput = parse(input)?;
    if input.scope == Scope::File && input.state == State::Present {
        return file_origin(system, &input);
    }
    if input.user.is_some() {
        return Err(invalid("user goes only with the file-scoped origin"));
    }
    if input.scope == Scope::File {
        return file_absent(system, &input);
    }
    let at = input.at.as_ref().ok_or_else(|| invalid("at is required"))?;
    if input.file.is_some() {
        return Err(invalid("file goes only with scope file"));
    }
    let key = input.key.as_str();
    if !KEYS.contains(&key) {
        return Err(invalid(
            "key is not safe.directory, user.name or user.email",
        ));
    }
    for value in &input.values {
        checked(key, value, at)?;
    }
    let identity = key != SAFE_DIRECTORY;
    if input.values.is_empty() || identity && input.values.len() != 1 {
        return Err(invalid(
            "an identity key takes exactly one value, safe.directory one or more",
        ));
    }
    if input.keep_existing && (input.state == State::Absent || !identity) {
        return Err(invalid(
            "keep_existing goes only with present and an identity key",
        ));
    }
    let guest = system.targeted(Some(at), None)?;
    let home = guest.home()?;
    unlinked(&guest, &home)?;
    if !identity && input.state == State::Present {
        for value in &input.values {
            real_folder(&guest, Path::new(value))?;
        }
    }
    let system = &guest.with_home(&home);
    let mut changes = 0;
    let mut reason = None;
    if identity {
        let value = &input.values[0];
        let before = effective(system, key)?;
        match input.state {
            State::Present if before.as_ref() == Some(value) => {}
            State::Present if input.keep_existing && before.is_some() => {}
            State::Present if input.keep_existing && conditional(system)? => {
                reason = Some(CONDITIONAL_INCLUDE);
            }
            State::Present => {
                write(system, &["--replace-all", "--", key, value])?;
                changes += 1;
                if effective(system, key)?.as_ref() != Some(value) {
                    return Err(Failure::new(CODE, "the key does not read back as asked"));
                }
            }
            State::Absent => {
                if all(system, key)?.contains(value) {
                    changes += unset(system, key, value)?;
                }
                if all(system, key)?.contains(value) {
                    return Err(Failure::new(CODE, "the key does not read back as asked"));
                }
            }
        }
        return Ok(Configured {
            values: effective(system, key)?.into_iter().collect(),
            changes,
            reason,
        });
    }
    let mut held = all(system, key)?;
    for value in &input.values {
        match input.state {
            State::Present if !trusted(&held).contains(&value) => {
                write(system, &["--add", "--", key, value])?;
                changes += 1;
                held.push(value.clone());
            }
            State::Absent if held.contains(value) => {
                changes += unset(system, key, value)?;
                held.retain(|entry| entry != value);
            }
            _ => {}
        }
    }
    let after = all(system, key)?;
    let held = trusted(&after);
    if input
        .values
        .iter()
        .any(|value| held.contains(&value) != (input.state == State::Present))
    {
        return Err(Failure::new(CODE, "the key does not read back as asked"));
    }
    Ok(Configured {
        values: after,
        changes,
        reason,
    })
}

/// Sets an HTTPS origin only when absent, as the account that owns the configuration.
fn file_origin(system: &NodeSystem, input: &ConfigInput) -> Result<Configured, Failure> {
    let key = "remote.origin.url";
    let [url] = input.values.as_slice() else {
        return Err(invalid("a file-scoped origin takes one URL"));
    };
    if input.key != key || !input.keep_existing {
        return Err(invalid("a file write only initializes remote.origin.url with keep_existing"));
    }
    crate::fetch::https(url)?;
    let user = input
        .user
        .as_ref()
        .ok_or_else(|| invalid("a file-scoped origin requires user"))?;
    let system = user.apply(system, input.at.as_ref())?;
    let file = path(
        input.file.as_deref().ok_or_else(|| invalid("file is required"))?,
        "file",
    )?;
    if file_place(&file)? != FilePlace::Plain {
        return Err(Failure::new(CODE, "the repository configuration is missing"));
    }
    let file = file.to_str().ok_or_else(|| invalid("file is not UTF-8"))?;
    let read = || {
        let ran = system.git(
            LOCAL_SECONDS,
            Path::new("/"),
            &["config", "--file", file, "--get", "--", key],
        )?;
        match ran.code {
            Some(0) if ran.stdout.strip_suffix(b"\n") == Some(url.as_bytes()) => Ok(true),
            Some(1) => Ok(false),
            Some(0) => Err(Failure::new(CODE, "a different origin is already configured")),
            _ => Err(Failure::new(CODE, "could not read the repository origin")),
        }
    };
    let changes = if read()? {
        0
    } else {
        let write = system.git(
            LOCAL_SECONDS,
            Path::new("/"),
            &["config", "--file", file, "--", key, url],
        )?;
        if write.code != Some(0) || !read()? {
            return Err(Failure::new(CODE, "the repository origin could not be set"));
        }
        1
    };
    Ok(Configured { values: input.values.clone(), changes, reason: None })
}

/// Removes values of one key from the file the order names. Every other key stays, a valueless boolean included. Exact
/// values are removed one by one. For `core.worktree` and `core.bare`, an empty `values` removes every value of the key.
/// A missing file whose existing prefix has no link answers 0. A link on that prefix, a dangling link or a link loop
/// refuses `git.config_link`.
fn file_absent(system: &NodeSystem, input: &ConfigInput) -> Result<Configured, Failure> {
    if input.at.is_some() || input.keep_existing || input.state != State::Absent {
        return Err(invalid(
            "scope file removes values and takes no at or keep_existing",
        ));
    }
    let key = input.key.as_str();
    if !FILE_KEYS.contains(&key) {
        return Err(invalid(
            "key is not safe.directory, user.name, user.email, core.worktree or core.bare",
        ));
    }
    if input.values.is_empty() {
        if !RECOVERY_KEYS.contains(&key) {
            return Err(invalid("absent names the value to remove"));
        }
    } else {
        for value in &input.values {
            if value.is_empty()
                || value.len() > 4096
                || value
                    .bytes()
                    .any(|byte| byte == 0 || byte == b'\n' || byte == b'\r')
            {
                return Err(invalid(
                    "a value holds no NUL or line break and at most 4096 bytes",
                ));
            }
        }
    }
    let file = path(
        input
            .file
            .as_deref()
            .ok_or_else(|| invalid("file is required"))?,
        "file",
    )?;
    match file_place(&file)? {
        FilePlace::Missing => {
            return Ok(Configured {
                values: Vec::new(),
                changes: 0,
                reason: None,
            });
        }
        FilePlace::Plain => {}
    }
    let before = file_list(system, &file)?;
    let mut changes = 0;
    if input.values.is_empty() {
        if !file_values(system, &file, key)?.is_empty() {
            changes += file_unset_key(system, &file, key)?;
        }
    } else {
        for value in &input.values {
            if file_values(system, &file, key)?
                .iter()
                .any(|held| held == value)
            {
                changes += file_unset(system, &file, key, value)?;
            }
        }
    }
    let after_values = file_values(system, &file, key)?;
    let lingering = if input.values.is_empty() {
        !after_values.is_empty()
    } else {
        input
            .values
            .iter()
            .any(|value| after_values.iter().any(|held| held == value))
    };
    if lingering {
        return Err(Failure::new(CODE, "the key does not read back as asked"));
    }
    let after = file_list(system, &file)?;
    if before
        .iter()
        .filter(|(held, _)| held != key)
        .ne(after.iter().filter(|(held, _)| held != key))
    {
        return Err(Failure::new(CODE, "another key changed"));
    }
    Ok(Configured {
        values: after_values,
        changes,
        reason: None,
    })
}

/// Where the named file is, read without following a link. A missing leaf whose existing prefix has no link is
/// [`FilePlace::Missing`]. A link anywhere on the prefix, the file included, refuses `git.config_link`.
fn file_place(file: &Path) -> Result<FilePlace, Failure> {
    let mut at = PathBuf::from("/");
    let mut parts = file.components().skip(1).peekable();
    if parts.peek().is_none() {
        return Err(invalid("file is not a plain file"));
    }
    while let Some(component) = parts.next() {
        at.push(component);
        let last = parts.peek().is_none();
        match std::fs::symlink_metadata(&at) {
            Ok(meta) if meta.file_type().is_symlink() => {
                return Err(Failure::new(
                    "git.config_link",
                    format!("{} is a link", at.display()),
                ));
            }
            Ok(meta) if last && meta.is_file() => return Ok(FilePlace::Plain),
            Ok(_) if last => return Err(invalid("file is not a plain file")),
            Ok(meta) if !last && meta.is_dir() => {}
            Ok(_) => return Ok(FilePlace::Missing),
            Err(error)
                if error.kind() == std::io::ErrorKind::NotFound
                    || error.kind() == std::io::ErrorKind::NotADirectory =>
            {
                return Ok(FilePlace::Missing);
            }
            Err(error) => return Err(Failure::new(CODE, error.to_string())),
        }
    }
    Ok(FilePlace::Missing)
}

/// Whether the configuration file is present as a plain file.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FilePlace {
    Missing,
    Plain,
}

/// Every entry of the file, in Git's order. A valueless boolean has no value.
fn file_list(system: &NodeSystem, file: &Path) -> Result<Vec<(String, Option<String>)>, Failure> {
    let path = file.display().to_string();
    let ran = system.git(
        LOCAL_SECONDS,
        Path::new("/"),
        &["config", "--file", &path, "--list", "--null"],
    )?;
    let fields = nul_fields(&ran, "git config")?;
    fields
        .iter()
        .map(|field| {
            let text = String::from_utf8(field.clone())
                .map_err(|_| Failure::new(CODE, "a value is not UTF-8"))?;
            if text.is_empty() {
                return Err(Failure::new(CODE, "git config answered no key"));
            }
            Ok(match text.split_once('\n') {
                Some((key, value)) => (key.to_owned(), Some(value.to_owned())),
                None => (text, None),
            })
        })
        .collect()
}

/// Every value of one key in the file, in order.
fn file_values(system: &NodeSystem, file: &Path, key: &str) -> Result<Vec<String>, Failure> {
    let path = file.display().to_string();
    let ran = system.git(
        LOCAL_SECONDS,
        Path::new("/"),
        &["config", "--file", &path, "--null", "--get-all", "--", key],
    )?;
    match ran.code {
        Some(0 | 1) => {}
        _ => {
            return Err(Failure::new(
                CODE,
                format!("git config: {}", ran.stderr.trim()),
            ))
        }
    }
    nul_fields(&ran, "git config")?
        .into_iter()
        .map(|value| {
            String::from_utf8(value).map_err(|_| Failure::new(CODE, "a value is not UTF-8"))
        })
        .collect()
}

fn file_unset_key(system: &NodeSystem, file: &Path, key: &str) -> Result<u32, Failure> {
    let path = file.display().to_string();
    let ran = system.git(
        LOCAL_SECONDS,
        Path::new("/"),
        &["config", "--file", &path, "--unset-all", "--", key],
    )?;
    match ran.code {
        Some(0) => Ok(1),
        Some(NOTHING_TO_UNSET) => Ok(0),
        _ => Err(Failure::new(
            CODE,
            format!("git config: {}", ran.stderr.trim()),
        )),
    }
}

fn file_unset(system: &NodeSystem, file: &Path, key: &str, value: &str) -> Result<u32, Failure> {
    let path = file.display().to_string();
    let ran = system.git(
        LOCAL_SECONDS,
        Path::new("/"),
        &[
            "config",
            "--file",
            &path,
            "--unset-all",
            "--fixed-value",
            "--",
            key,
            value,
        ],
    )?;
    match ran.code {
        Some(0) => Ok(1),
        Some(NOTHING_TO_UNSET) => Ok(0),
        _ => Err(Failure::new(
            CODE,
            format!("git config: {}", ran.stderr.trim()),
        )),
    }
}

/// The NUL-separated fields of a successful config read, or none when Git found nothing.
fn nul_fields(ran: &crate::Ran, what: &str) -> Result<Vec<Vec<u8>>, Failure> {
    match ran.code {
        Some(0 | 1) => {
            let mut fields = Vec::new();
            let mut rest = ran.stdout.as_slice();
            while let Some(end) = rest.iter().position(|byte| *byte == 0) {
                fields.push(rest[..end].to_vec());
                rest = &rest[end + 1..];
            }
            if !rest.is_empty() {
                return Err(Failure::new(
                    CODE,
                    format!("{what} answered an unterminated value"),
                ));
            }
            Ok(fields)
        }
        _ => Err(Failure::new(CODE, format!("{what}: {}", ran.stderr.trim()))),
    }
}

/// One value for its key, refused (`git.input_invalid`) before anything runs. A `safe.directory` value is an absolute,
/// normal path with no `*` anywhere, as `*` and a final `/*` trust every repository. A `user.name` or `user.email` value
/// holds no control byte and at most 256 bytes.
fn checked(key: &str, value: &str, at: &crate::At) -> Result<(), Failure> {
    if key == SAFE_DIRECTORY {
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

/// Refuses (`git.input_invalid`) a `safe.directory` value to trust that is not a real folder by its own path. Git reads
/// each value through `real_pathdup`, and a canonical path that ends in `/*` trusts every repository below it, so a
/// value with no `*` that reached a folder named `*` through a link would trust its siblings. Every component from `/`
/// down is read without following a link and must be a folder, so no link, missing path or file passes; then the
/// guest's `realpath` of the value must be the value itself. `checked` already refused any `*` in it.
fn real_folder(guest: &NodeSystem, value: &Path) -> Result<(), Failure> {
    let mut at = PathBuf::from("/");
    for component in value.components().skip(1) {
        at.push(component);
        if guest.probe(CODE, &at)?.0 != Entry::Folder {
            return Err(invalid(format!(
                "a safe.directory value is a real folder, and {} is a link, missing or no folder",
                at.display()
            )));
        }
    }
    if guest.canonical(CODE, value)? != value {
        return Err(invalid("a safe.directory value is its own real path"));
    }
    Ok(())
}

/// Refuses `git.config_link` when the home directory is no folder, or any component below it on the way to a global
/// file is a link: each folder must be a folder and each file a plain file, read without following a link. A missing
/// component ends that path's walk, as Git makes what is missing itself.
fn unlinked(guest: &NodeSystem, home: &Path) -> Result<(), Failure> {
    let refused = |at: &Path, what: &str| {
        Failure::new(
            "git.config_link",
            format!("{} is a link or no {what}", at.display()),
        )
    };
    if guest.probe(CODE, home)?.0 != Entry::Folder {
        return Err(refused(home, "folder"));
    }
    for components in GLOBAL_PATHS {
        let mut at = home.to_path_buf();
        for (index, component) in components.iter().enumerate() {
            at.push(component);
            let file = index + 1 == components.len();
            match guest.probe(CODE, &at)?.0 {
                Entry::Missing => break,
                Entry::Folder if !file => {}
                Entry::File if file => {}
                _ => return Err(refused(&at, if file { "plain file" } else { "folder" })),
            }
        }
    }
    Ok(())
}

/// The `safe.directory` values Git trusts from this list: those after its last empty entry, which cancels every
/// entry before it, an inherited `*` included.
fn trusted(values: &[String]) -> Vec<&String> {
    let start = values
        .iter()
        .rposition(String::is_empty)
        .map_or(0, |reset| reset + 1);
    values[start..].iter().collect()
}

/// One write of the user's global file, under Git's lockfile.
fn write(system: &NodeSystem, operands: &[&str]) -> Result<(), Failure> {
    let mut argv = vec!["config", "--global"];
    argv.extend_from_slice(operands);
    system.bytes(CODE, Path::new("/"), &argv).map(drop)
}

/// Removes every line of the key whose value is exactly `value` from the file Git writes: 1 when it removed one, 0 when
/// that file holds none.
fn unset(system: &NodeSystem, key: &str, value: &str) -> Result<u32, Failure> {
    let ran = system.git(
        LOCAL_SECONDS,
        Path::new("/"),
        &[
            "config",
            "--global",
            "--unset-all",
            "--fixed-value",
            "--",
            key,
            value,
        ],
    )?;
    match ran.code {
        Some(0) => Ok(1),
        Some(NOTHING_TO_UNSET) => Ok(0),
        _ => Err(Failure::new(
            CODE,
            format!("git config: {}", ran.stderr.trim()),
        )),
    }
}

/// Git's effective value of the key, the last one it reads from both global files and their includes, or none.
fn effective(system: &NodeSystem, key: &str) -> Result<Option<String>, Failure> {
    Ok(all(system, key)?.pop())
}

/// Every value of the key in the user's global configuration as Git reads it, in order: both global files and their
/// includes, as `git config --global` reads only the one file it writes. An empty value stays a value.
fn all(system: &NodeSystem, key: &str) -> Result<Vec<String>, Failure> {
    global(system, &["--get-all", "--", key])?
        .into_iter()
        .map(|value| {
            String::from_utf8(value).map_err(|_| Failure::new(CODE, "a value is not UTF-8"))
        })
        .collect()
}

/// Whether any global file, or a file it includes, has an `includeIf` section: Git reads each one's condition (`gitdir`,
/// `gitdir/i`, `onbranch`, `hasconfig:remote.*.url`) against the repository it runs in, which `/` is not.
fn conditional(system: &NodeSystem) -> Result<bool, Failure> {
    Ok(!global(system, &["--get-regexp", "--", r"^includeif\."])?.is_empty())
}

/// The answers of one scoped read of every file Git reads, with the system file off and no repository at `/`, that come
/// from the `global` scope, in order; none when Git finds nothing. With `--null`, each answer is the scope and the
/// value, or the name, a newline and the value, each ended by NUL.
fn global(system: &NodeSystem, operands: &[&str]) -> Result<Vec<Vec<u8>>, Failure> {
    let mut argv = vec!["config", "--includes", "--show-scope", "--null"];
    argv.extend_from_slice(operands);
    let ran = system.git(LOCAL_SECONDS, Path::new("/"), &argv)?;
    match ran.code {
        Some(0) => {
            let mut fields = Vec::new();
            let mut rest = ran.stdout.as_slice();
            while let Some(end) = rest.iter().position(|byte| *byte == 0) {
                fields.push(rest[..end].to_vec());
                rest = &rest[end + 1..];
            }
            if !rest.is_empty() || fields.len() % 2 != 0 {
                return Err(Failure::new(
                    CODE,
                    "git config answered an unterminated value",
                ));
            }
            Ok(fields
                .as_chunks::<2>()
                .0
                .iter()
                .filter(|[scope, _]| scope == b"global")
                .map(|[_, value]| value.clone())
                .collect())
        }
        Some(1) => Ok(Vec::new()),
        _ => Err(Failure::new(
            CODE,
            format!("git config: {}", ran.stderr.trim()),
        )),
    }
}
