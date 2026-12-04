mod carrier;
mod ref_locks;

pub(super) use carrier::{invoke, GuardedRename};

use ref_locks::{fd_path, folders, pin_directory, NativeLocks, PublishMode};
use std::fs;
use std::io::{self, Write as _};
use std::os::unix::fs::{MetadataExt as _, OpenOptionsExt as _};

use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use std::process::Command;

#[cfg(test)]
const MAX_FILE: u64 = 16 * 1024 * 1024;

#[derive(Clone, Debug)]
struct Mutation {
    path: String,
    before: Option<Vec<u8>>,
    after: Option<Vec<u8>>,
}

impl Mutation {
    fn new(path: impl Into<String>, before: Option<Vec<u8>>, after: Option<Vec<u8>>) -> Self {
        Self {
            path: path.into(),
            before,
            after,
        }
    }
}

fn invalid(message: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, message)
}

#[cfg(test)]
fn read(tree: &Path, path: &str) -> io::Result<Option<Vec<u8>>> {
    let path = tree.join(path);
    match fs::symlink_metadata(&path) {
        Ok(meta) if meta.is_file() && meta.len() <= MAX_FILE => fs::read(path).map(Some),
        Ok(_) => Err(invalid("expected a bounded ordinary Git file")),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

fn git(tree: &Path, args: &[&str], home: Option<&Path>) -> io::Result<std::process::Output> {
    let mut command = Command::new(super::TIMEOUT);
    if let Some(home) = home {
        command.env_clear().env("HOME", home);
    } else {
        command.env_clear().env("GIT_CONFIG_GLOBAL", "/dev/null");
    }
    command
        .args([super::KILL, "10", super::GIT])
        .current_dir(tree)
        .env("PATH", "/usr/bin:/bin")
        .env("LC_ALL", "C")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .args([
            "-c",
            "core.hooksPath=/dev/null",
            "-c",
            "core.fsmonitor=false",
        ])
        .args(args)
        .output()
}

fn branch(name: &str) -> io::Result<()> {
    let good = !name.starts_with('-')
        && !name.is_empty()
        && name.len() < 95
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"/_-.".contains(&b))
        && name.split('/').all(|part| {
            !part.is_empty()
                && !part.starts_with('.')
                && !part.ends_with('.')
                && !part.as_bytes().ends_with(b".lock")
                && !part.contains("..")
        });
    if good {
        Ok(())
    } else {
        Err(invalid("invalid branch name"))
    }
}

fn object_id(oid: &str) -> bool {
    [40, 64].contains(&oid.len())
        && oid
            .bytes()
            .all(|byte| byte.is_ascii_hexdigit() && !byte.is_ascii_uppercase())
}

fn rewrite_packed(
    packed: &[u8],
    source: &str,
    destination: &str,
) -> io::Result<(Vec<u8>, Option<String>, bool)> {
    let mut desired = Vec::new();
    let mut source_oid = None;
    let mut destination_packed = false;
    let mut previous_source = false;
    for raw in packed.split_inclusive(|byte| *byte == b'\n') {
        let line = raw.strip_suffix(b"\n").unwrap_or(raw);
        if line.starts_with(b"^") {
            if previous_source {
                return Err(invalid("branch has a peeled packed reference"));
            }
            desired.extend_from_slice(raw);
            continue;
        }
        previous_source = false;
        if !line.starts_with(b"#") && !line.is_empty() {
            let at = line
                .iter()
                .position(|byte| *byte == b' ')
                .ok_or_else(|| invalid("invalid packed reference"))?;
            let key = &line[at + 1..];
            if key == source.as_bytes() {
                let oid = std::str::from_utf8(&line[..at])
                    .map_err(|_| invalid("invalid packed object id"))?;
                if !object_id(oid) || source_oid.replace(oid.to_owned()).is_some() {
                    return Err(invalid("invalid source packed reference"));
                }
                previous_source = true;
                continue;
            }
            if key == destination.as_bytes() {
                destination_packed = true;
            }
        }
        desired.extend_from_slice(raw);
    }
    Ok((desired, source_oid, destination_packed))
}

fn rewrite_config(contents: &[u8], source: &str, destination: &str) -> io::Result<Vec<u8>> {
    // Use Git's own config parser and serializer on a private scratch file.
    let scratch = tempfile::tempdir()?;
    let scratch_path = scratch.path();
    let result = (|| {
        let config = scratch_path.join("config");
        fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&config)?
            .write_all(contents)?;
        let config_name = config
            .to_str()
            .ok_or_else(|| invalid("invalid Git config scratch path"))?;
        let source = format!("branch.{source}");
        let mut candidates = git(
            scratch_path,
            &[
                "config",
                "--file",
                config_name,
                "--no-includes",
                "--name-only",
                "--get-regexp",
                &format!("^{}\\.", source.replace('.', "\\.")),
            ],
            None,
        )?;
        if candidates.status.code() == Some(1) {
            return Ok(contents.to_owned());
        }
        if !candidates.status.success() {
            return Err(invalid("branch configuration cannot be read"));
        }
        candidates = git(
            scratch_path,
            &[
                "config",
                "--file",
                config_name,
                "--no-includes",
                "--rename-section",
                &source,
                &format!("branch.{destination}"),
            ],
            None,
        )?;
        if !candidates.status.success() {
            return Err(invalid("branch configuration could not be renamed"));
        }
        fs::read(config)
    })();
    let cleanup = scratch.close();
    let bytes = result?;
    cleanup?;
    Ok(bytes)
}

#[expect(
    clippy::fn_params_excessive_bools,
    reason = "The flags represent independent properties of the request"
)]
fn append_log(
    existing: &[u8],
    oid: &str,
    ident: &str,
    source: &str,
    destination: &str,
    head_log: bool,
) -> io::Result<Vec<u8>> {
    if (!existing.is_empty() && !existing.ends_with(b"\n"))
        || ident.contains(['\n', '\r', '\t', '\0'])
        || !ident.contains("> ")
    {
        return Err(invalid("invalid reflog baseline or committer identity"));
    }
    let mut result = existing.to_vec();
    let mut write = |before: &str, after: &str| {
        result.extend_from_slice(
            format!("{before} {after} {ident}\tBranch: renamed {source} to {destination}\n")
                .as_bytes(),
        );
    };
    if head_log {
        let missing = "0".repeat(oid.len());
        write(oid, &missing);
        write(&missing, oid);
    } else {
        write(oid, oid);
    }
    Ok(result)
}

fn shared_mode(tree: &Path, home: Option<&Path>) -> io::Result<PublishMode> {
    let output = git(tree, &["config", "--get", "core.sharedRepository"], home)?;
    if output.status.code() == Some(1) {
        return Ok(PublishMode::Inherit);
    }
    if !output.status.success() {
        return Err(invalid("cannot read repository file mode"));
    }
    let value =
        std::str::from_utf8(&output.stdout).map_err(|_| invalid("invalid repository file mode"))?;
    match value.trim_end().to_ascii_lowercase().as_str() {
        "0" | "false" | "off" | "no" | "umask" => Ok(PublishMode::Inherit),
        "1" | "true" | "on" | "yes" | "group" => Ok(PublishMode::Shared(0o660)),
        "2" | "all" | "world" | "everybody" => Ok(PublishMode::Shared(0o664)),
        value => value
            .strip_prefix('0')
            .and_then(|mode| u32::from_str_radix(mode, 8).ok())
            .filter(|mode| *mode <= 0o777 && mode & 0o600 == 0o600)
            .map(PublishMode::Explicit)
            .ok_or_else(|| invalid("invalid repository file mode")),
    }
}

fn publication_mode(
    held: &NativeLocks,
    path: &str,
    old_ref: &str,
    new_ref: &str,
    shared: PublishMode,
) -> io::Result<PublishMode> {
    let source = if path == ["logs/", new_ref].concat() {
        ["logs/", old_ref].concat()
    } else {
        path.to_owned()
    };
    let mode = |defaults| {
        held.resource_mode(Path::new(&source))
            .map(|mode| mode.map_or(defaults, PublishMode::Preserve))
    };
    if path == "config" {
        return mode(PublishMode::Inherit);
    }
    if path.starts_with("logs/") {
        return match (mode(shared)?, shared) {
            (PublishMode::Preserve(mode), PublishMode::Shared(bits)) => {
                Ok(PublishMode::Preserve(mode | bits))
            }
            (PublishMode::Preserve(_), PublishMode::Explicit(_)) => Ok(shared),
            (mode, _) => Ok(mode),
        };
    }
    Ok(shared)
}

fn prepare(
    locks: &NativeLocks,
    source: &str,
    destination: &str,
    oid: &str,
    ident: &str,
) -> io::Result<Vec<Mutation>> {
    let old_ref = format!("refs/heads/{source}");
    let new_ref = format!("refs/heads/{destination}");
    let expected_head = format!("ref: {old_ref}\n");
    let committed = format!("{oid}\n").into_bytes();
    let head = locks.resource(Path::new("HEAD"))?;
    let old_loose = locks.resource(Path::new(&old_ref))?;
    let new_loose = locks.resource(Path::new(&new_ref))?;
    let packed = locks.resource(Path::new("packed-refs"))?;
    let (new_packed, old_packed, new_exists) =
        rewrite_packed(packed.as_deref().unwrap_or_default(), &old_ref, &new_ref)?;
    let old_oid = old_loose
        .as_deref()
        .map(|value| value.strip_suffix(b"\n").unwrap_or(value));
    let same = if let Some(old_oid) = old_oid {
        old_oid == oid.as_bytes()
    } else {
        old_packed.as_deref() == Some(oid)
    };
    if head.as_deref() != Some(expected_head.as_bytes())
        || !same
        || new_loose.is_some()
        || new_exists
    {
        return Err(invalid(
            "source branch, commit or destination changed before native rename",
        ));
    }
    let head_log = locks.resource(Path::new("logs/HEAD"))?;
    let old_log_path = format!("logs/{old_ref}");
    let new_log_path = format!("logs/{new_ref}");
    let old_log = locks.resource(Path::new(&old_log_path))?;
    let new_log = locks.resource(Path::new(&new_log_path))?;
    if new_log.is_some() {
        return Err(invalid("the destination already has a reflog"));
    }
    let new_head_log = head_log
        .as_ref()
        .map(|log| append_log(log, oid, ident, &old_ref, &new_ref, true))
        .transpose()?;
    let moved_log = old_log
        .as_ref()
        .map(|log| append_log(log, oid, ident, &old_ref, &new_ref, false))
        .transpose()?;
    let config = locks.resource(Path::new("config"))?;
    let rendered = config
        .as_ref()
        .map(|file| rewrite_config(file, source, destination))
        .transpose()?;
    let after_packed = packed.as_ref().map(|_| new_packed);
    Ok(vec![
        Mutation::new(new_ref.clone(), new_loose, Some(committed)),
        Mutation::new("config", config, rendered),
        Mutation::new(new_log_path, new_log, moved_log),
        Mutation::new("logs/HEAD", head_log, new_head_log),
        Mutation::new("HEAD", head, Some(format!("ref: {new_ref}\n").into_bytes())),
        Mutation::new(old_ref, old_loose, None),
        Mutation::new("packed-refs", packed, after_packed),
        Mutation::new(old_log_path, old_log, None),
    ])
}

fn encode(mutations: &[Mutation]) -> Vec<u8> {
    let mut result = Vec::new();
    let mut save = |bytes: Option<&[u8]>| {
        let length = bytes.map_or(u64::MAX, |value| {
            u64::try_from(value.len()).expect("record length fits in u64 on supported hosts")
        });
        result.extend_from_slice(&length.to_le_bytes());
        if let Some(bytes) = bytes {
            result.extend_from_slice(bytes);
        }
    };
    for row in mutations {
        save(Some(row.path.as_bytes()));
        save(row.before.as_deref());
        save(row.after.as_deref());
    }
    result
}

fn decode(mut data: &[u8], paths: &[String]) -> io::Result<Vec<Mutation>> {
    let mut take = || -> io::Result<Option<Vec<u8>>> {
        let length = u64::from_le_bytes(
            data.get(..8)
                .ok_or_else(|| invalid("truncated transaction record"))?
                .try_into()
                .map_err(|_| invalid("truncated transaction record"))?,
        );
        data = &data[8..];
        if length == u64::MAX {
            return Ok(None);
        }
        let length =
            usize::try_from(length).map_err(|_| invalid("transaction record is oversized"))?;
        let value = data
            .get(..length)
            .ok_or_else(|| invalid("truncated transaction resource"))?;
        data = &data[length..];
        Ok(Some(value.to_vec()))
    };
    let mut rows = Vec::new();
    for path in paths {
        if take()?.as_deref() != Some(path.as_bytes()) {
            return Err(invalid(
                "durable transaction resource does not match the typed plan",
            ));
        }
        rows.push(Mutation::new(path, take()?, take()?));
    }
    if !data.is_empty() {
        return Err(invalid("unexpected durable transaction resources"));
    }
    Ok(rows)
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct RenameRequest<'a> {
    tree: &'a str,
    sequence: &'a str,
    source: &'a str,
    destination: &'a str,
    oid: &'a str,
}

/// Run a guarded branch move in the invoking non-root workspace account.
///
/// # Errors
/// Returns an error when the caller, request, or repository state fails the guards,
/// or when the branch move cannot be settled.
pub fn guarded_branch_rename(input: &str) -> Result<bool, &'static str> {
    // SAFETY: geteuid reads the process's effective user ID.
    let uid = unsafe { libc::geteuid() };
    // SAFETY: getegid reads the process's effective group ID.
    let gid = unsafe { libc::getegid() };
    if uid == 0 || gid == 0 {
        return Err("guarded branch rename requires a non-root account");
    }
    if input.len() > 4096 {
        return Err("guarded branch rename input is too large");
    }
    let request: RenameRequest<'_> =
        serde_json::from_str(input).map_err(|_| "invalid guarded branch rename input")?;
    let tree =
        super::path(request.tree, "tree").map_err(|_| "invalid guarded branch rename tree")?;
    rename(
        &tree,
        request.sequence,
        request.source,
        request.destination,
        request.oid,
        None,
        |_| {},
    )
    .map_err(|_| "guarded branch rename refused or could not settle")
}

#[expect(
    clippy::too_many_lines,
    reason = "Keep validation, execution, and settlement of this primitive together"
)]
fn rename(
    tree: &Path,
    sequence: &str,
    source: &str,
    destination: &str,
    oid: &str,
    ident: Option<&str>,
    after_publish: impl Fn(usize),
) -> io::Result<bool> {
    for name in [source, destination] {
        branch(name)?;
    }
    if source == destination || !object_id(oid) {
        return Err(invalid("invalid native rename identity"));
    }
    let checkout = pin_directory(tree)?;
    let checkout_path = fd_path(&checkout);
    let gitdir = folders(&checkout, Path::new(".git"), false)?;
    let gitdir_path = fd_path(&gitdir);
    if fs::symlink_metadata(gitdir_path.join("commondir")).is_ok() {
        return Err(invalid(
            "native rename requires the ordinary standalone Git directory",
        ));
    }
    let ref_format = git(&checkout_path, &["rev-parse", "--show-ref-format"], None)?;
    if !ref_format.status.success() || ref_format.stdout != b"files\n" {
        return Err(invalid("native rename requires the Git files backend"));
    }
    let home = ident.is_none().then(|| std::env::var_os("HOME")).flatten();
    let home = home.as_deref().map(Path::new);
    let actual_ident;
    let ident = if let Some(ident) = ident {
        ident
    } else {
        let output = git(&checkout_path, &["var", "GIT_COMMITTER_IDENT"], home)?;
        if !output.status.success() {
            return Err(invalid("could not read Git committer identity"));
        }
        actual_ident = String::from_utf8(output.stdout)
            .map_err(|_| invalid("invalid Git committer identity"))?;
        actual_ident
            .strip_suffix('\n')
            .ok_or_else(|| invalid("invalid Git committer identity"))?
    };
    let old_ref = format!("refs/heads/{source}");
    let new_ref = format!("refs/heads/{destination}");
    let names = vec![
        new_ref.clone(),
        "config".into(),
        format!("logs/{new_ref}"),
        "logs/HEAD".into(),
        "HEAD".into(),
        old_ref.clone(),
        "packed-refs".into(),
        format!("logs/{old_ref}"),
    ];
    let identity = checkout.metadata()?;
    let request = format!(
        "{}:{}\n{source}\n{destination}\n{oid}\n",
        identity.dev(),
        identity.ino()
    );
    let held = NativeLocks::for_directory(gitdir, sequence, request.as_bytes())?;
    if let Some(saved) = held.read_record("done")? {
        let expected_head = format!("ref: {new_ref}\n");
        let expected_oid = format!("{oid}\n");
        if saved != b"committed"
            || held.resource(Path::new("HEAD"))?.as_deref() != Some(expected_head.as_bytes())
            || held.resource(Path::new(&new_ref))?.as_deref() != Some(expected_oid.as_bytes())
        {
            return Err(invalid("the completed native ref transaction changed"));
        }
        for path in names.iter().rev() {
            held.release(Path::new(&format!("{path}.lock")))?;
        }
        held.remove_record("resources")?;
        return Ok(false);
    }

    // Ordinary followers of Git's native locks cannot write any resource from capture through verification.
    for name in ["refs/heads", "logs/refs/heads"] {
        held.ensure_dirs(Path::new(name))?;
    }
    for branch in [source, destination] {
        for parent in [
            format!("refs/heads/{branch}"),
            format!("logs/refs/heads/{branch}"),
        ] {
            held.ensure_dirs(
                Path::new(&parent)
                    .parent()
                    .ok_or_else(|| invalid("missing branch parent"))?,
            )?;
        }
    }
    let mut acquired = Vec::new();
    let result = (|| {
        for path in &names {
            let lock = PathBuf::from(format!("{path}.lock"));
            held.claim(&lock)?;
            acquired.push(lock);
        }
        let shared = shared_mode(&checkout_path, home)?;
        let journal = held.read_record("resources")?;
        let rows = if let Some(journal) = journal {
            decode(&journal, &names)?
        } else {
            let rows = prepare(&held, source, destination, oid, ident)?;
            held.write_record("resources", &encode(&rows))?;
            rows
        };
        for (index, row) in rows.iter().enumerate() {
            held.publish(
                Path::new(&row.path),
                row.before.as_deref(),
                row.after.as_deref(),
                publication_mode(&held, &row.path, &old_ref, &new_ref, shared)?,
            )?;
            after_publish(index);
        }
        for row in &rows {
            if held.resource(Path::new(&row.path))? != row.after {
                return Err(invalid("native ref transaction did not read back"));
            }
        }
        held.write_record("done", b"committed")
    })();
    // Before capturing resources, an ordinary refusal releases only the locks it acquired.
    // Once a mutation was captured, retain native locks across failure for another typed replay.
    if result.is_ok() || held.read_record("resources")?.is_none() {
        for lock in acquired.iter().rev() {
            held.release(lock)?;
        }
    }
    if result.is_ok() {
        held.remove_record("resources")?;
    }
    result.map(|()| true)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    const IDENT: &str = "Proof <proof@example.invalid> 1700000000 +0000";

    struct Temp(PathBuf);
    impl Temp {
        fn new() -> Self {
            let time = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos();
            let path =
                std::env::temp_dir().join(format!("rename-proof-{}-{time}", std::process::id()));
            fs::create_dir(&path).unwrap();
            Self(path)
        }
    }
    impl Drop for Temp {
        fn drop(&mut self) {
            fs::remove_dir_all(&self.0).unwrap();
        }
    }

    fn stock(tree: &Path, args: &[&str]) -> std::process::Output {
        Command::new("/usr/bin/git")
            .current_dir(tree)
            .env("GIT_COMMITTER_DATE", "1700000000 +0000")
            .env("GIT_AUTHOR_DATE", "1700000000 +0000")
            .args([
                "-c",
                "user.name=Proof",
                "-c",
                "user.email=proof@example.invalid",
            ])
            .args(args)
            .output()
            .unwrap()
    }

    #[expect(
        clippy::fn_params_excessive_bools,
        reason = "Exercise both packed and loose refs with the same fixture"
    )]
    fn repository(tree: &Path, packed: bool) -> String {
        assert!(stock(tree, &["init", "--ref-format=files", "-b", "draft"])
            .status
            .success());
        assert!(stock(tree, &["commit", "--allow-empty", "-m", "seed"])
            .status
            .success());
        assert!(stock(tree, &["config", "branch.draft.remote", "origin"])
            .status
            .success());
        assert!(
            stock(tree, &["config", "branch.draft.merge", "refs/heads/main"])
                .status
                .success()
        );
        assert!(stock(tree, &["config", "branch.other.remote", "elsewhere"])
            .status
            .success());
        assert!(stock(tree, &["tag", "-am", "seed-tag", "seed-tag"])
            .status
            .success());
        if packed {
            assert!(stock(tree, &["pack-refs", "--all"]).status.success());
        }
        fs::write(tree.join("local.txt"), b"preserve").unwrap();
        String::from_utf8(stock(tree, &["rev-parse", "HEAD"]).stdout)
            .unwrap()
            .trim()
            .into()
    }

    fn compare_git(left: &Path, right: &Path) {
        for resource in [
            "HEAD",
            "packed-refs",
            "config",
            "refs/heads/draft",
            "refs/heads/final",
            "logs/HEAD",
            "logs/refs/heads/draft",
            "logs/refs/heads/final",
        ] {
            assert_eq!(
                read(&left.join(".git"), resource).unwrap(),
                read(&right.join(".git"), resource).unwrap(),
                "{resource}"
            );
            let mode = |tree: &Path| {
                fs::metadata(tree.join(".git").join(resource))
                    .ok()
                    .map(|metadata| metadata.mode() & 0o777)
            };
            assert_eq!(mode(left), mode(right), "{resource} mode");
        }
        assert_eq!(
            fs::read(left.join("local.txt")).unwrap(),
            fs::read(right.join("local.txt")).unwrap()
        );
        for command in [
            &["rev-parse", "HEAD"][..],
            &["symbolic-ref", "HEAD"][..],
            &["show-ref"][..],
        ] {
            let actual = stock(left, command);
            let expected = stock(right, command);
            assert!(actual.status.success() && expected.status.success());
            assert_eq!(actual.stdout, expected.stdout);
        }
    }

    #[test]
    fn native_rename_matches_stock_packed_refs_config_and_reflogs() {
        use std::os::unix::fs::PermissionsExt as _;
        for (packed, shared) in [
            (false, "false"),
            (true, "false"),
            (true, "group"),
            (true, "all"),
            (true, "0640"),
        ] {
            let parent = Temp::new();
            let candidate = parent.0.join("candidate");
            let reference = parent.0.join("stock");
            fs::create_dir(&candidate).unwrap();
            let expected = repository(&candidate, packed);
            assert!(
                stock(&candidate, &["config", "core.sharedRepository", shared])
                    .status
                    .success()
            );
            for path in ["config", "logs/HEAD", "logs/refs/heads/draft"] {
                fs::set_permissions(
                    candidate.join(".git").join(path),
                    fs::Permissions::from_mode(0o640),
                )
                .unwrap();
            }
            assert!(Command::new("/bin/cp")
                .args(["-a"])
                .arg(&candidate)
                .arg(&reference)
                .status()
                .unwrap()
                .success());
            assert!(stock(&reference, &["branch", "--move", "draft", "final"])
                .status
                .success());
            rename(
                &candidate,
                "proof",
                "draft",
                "final",
                &expected,
                Some(IDENT),
                |_| {},
            )
            .unwrap();
            rename(
                &candidate,
                "proof",
                "draft",
                "final",
                &expected,
                Some(IDENT),
                |_| panic!("completed replay published again"),
            )
            .unwrap();
            compare_git(&candidate, &reference);
        }
    }

    #[test]
    fn same_commit_on_unrelated_branch_and_existing_destination_refuse() {
        let tree = Temp::new();
        let oid = repository(&tree.0, false);
        assert!(stock(&tree.0, &["switch", "-c", "other"]).status.success());
        assert!(rename(
            &tree.0,
            "wrong-source",
            "draft",
            "final",
            &oid,
            Some(IDENT),
            |_| panic!("changed source was published")
        )
        .is_err());
        assert_eq!(
            stock(&tree.0, &["symbolic-ref", "HEAD"]).stdout,
            b"refs/heads/other\n"
        );
        assert!(stock(&tree.0, &["switch", "draft"]).status.success());
        assert!(stock(&tree.0, &["branch", "final"]).status.success());
        assert!(rename(
            &tree.0,
            "existing-destination",
            "draft",
            "final",
            &oid,
            Some(IDENT),
            |_| panic!("existing destination was overwritten")
        )
        .is_err());
        assert_eq!(
            stock(&tree.0, &["symbolic-ref", "HEAD"]).stdout,
            b"refs/heads/draft\n"
        );
        assert!(stock(
            &tree.0,
            &["commit", "--allow-empty", "-m", "native after refusal"]
        )
        .status
        .success());
    }

    #[test]
    fn child_exits_during_typed_rename() {
        let Ok(path) = std::env::var("NATIVE_TYPED_CHILD") else {
            return;
        };
        let tree = Path::new(&path);
        let oid = String::from_utf8(stock(tree, &["rev-parse", "HEAD"]).stdout).unwrap();
        let step = std::env::var("NATIVE_TYPED_STEP")
            .unwrap()
            .parse::<usize>()
            .unwrap();
        rename(
            tree,
            "recovery",
            "draft",
            "final",
            oid.trim(),
            Some(IDENT),
            |index| {
                if index == step {
                    std::process::exit(0);
                }
            },
        )
        .unwrap();
        panic!("no crash phase observed");
    }

    #[test]
    fn native_replay_resumes_after_destination_or_head_publication() {
        for phase in ["0", "4", "6"] {
            let parent = Temp::new();
            let candidate = parent.0.join("candidate");
            let reference = parent.0.join("stock");
            fs::create_dir(&candidate).unwrap();
            let oid = repository(&candidate, true);
            assert!(Command::new("/bin/cp")
                .args(["-a"])
                .arg(&candidate)
                .arg(&reference)
                .status()
                .unwrap()
                .success());
            assert!(stock(&reference, &["branch", "--move", "draft", "final"])
                .status
                .success());

            let child = Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "ref_move::tests::child_exits_during_typed_rename",
                ])
                .env("NATIVE_TYPED_CHILD", &candidate)
                .env("NATIVE_TYPED_STEP", phase)
                .output()
                .unwrap();
            assert!(
                child.status.success(),
                "{}",
                String::from_utf8_lossy(&child.stdout)
            );
            let blocked = stock(&candidate, &["commit", "--allow-empty", "-m", "blocked"]);
            assert!(!blocked.status.success());
            assert!(String::from_utf8_lossy(&blocked.stderr).contains(".lock"));

            rename(
                &candidate,
                "recovery",
                "draft",
                "final",
                &oid,
                Some(IDENT),
                |_| {},
            )
            .unwrap();
            compare_git(&candidate, &reference);
        }
    }

    #[test]
    fn native_rename_refuses_stale_commit_and_linked_worktree() {
        let home = Temp::new();
        let tree = home.0.join("original");
        let linked = home.0.join("linked");
        fs::create_dir(&tree).unwrap();
        let commit = repository(&tree, true);
        assert!(stock(&tree, &["commit", "--allow-empty", "-m", "advanced"])
            .status
            .success());
        let advanced = stock(&tree, &["rev-parse", "HEAD"]).stdout;
        assert!(rename(
            &tree,
            "stale",
            "draft",
            "final",
            &commit,
            Some(IDENT),
            |_| panic!("stale commit published")
        )
        .is_err());
        assert_eq!(stock(&tree, &["rev-parse", "HEAD"]).stdout, advanced);
        assert!(stock(
            &tree,
            &["worktree", "add", "-b", "extra", linked.to_str().unwrap()]
        )
        .status
        .success());
        let actual = String::from_utf8(stock(&linked, &["rev-parse", "HEAD"]).stdout).unwrap();
        assert!(rename(
            &linked,
            "linked",
            "extra",
            "final",
            actual.trim(),
            Some(IDENT),
            |_| panic!("linked worktree published")
        )
        .is_err());
        assert_eq!(
            stock(&linked, &["symbolic-ref", "HEAD"]).stdout,
            b"refs/heads/extra\n"
        );
    }

    #[test]
    fn substituted_native_lock_parent_refuses_without_touching_the_replacement() {
        let parent = Temp::new();
        let tree = parent.0.join("git");
        fs::create_dir(&tree).unwrap();
        fs::create_dir_all(tree.join("refs/heads")).unwrap();
        let external = parent.0.join("outside");
        fs::create_dir(&external).unwrap();
        fs::write(external.join("final"), b"outside").unwrap();

        let locks = NativeLocks::open(&tree, "substitution", b"admitted plan").unwrap();
        locks.claim(Path::new("refs/heads/final.lock")).unwrap();
        fs::rename(tree.join("refs/heads"), tree.join("refs/displaced")).unwrap();
        std::os::unix::fs::symlink(&external, tree.join("refs/heads")).unwrap();
        assert!(locks
            .publish(
                Path::new("refs/heads/final"),
                None,
                Some(b"replacement"),
                PublishMode::Inherit
            )
            .is_err());
        assert!(locks.release(Path::new("refs/heads/final.lock")).is_err());
        assert_eq!(fs::read(external.join("final")).unwrap(), b"outside");
        assert!(!external.join("final.lock").exists());
        assert!(tree.join("refs/displaced/final.lock").is_file());
    }
}
