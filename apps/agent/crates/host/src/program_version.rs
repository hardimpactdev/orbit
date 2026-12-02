//! Read a single shipped executable's version as a numeric account in a verified local guest.

use std::{path::Path, time::Duration};

use rustix::fs::{
    FileType, Mode, OFlags, ResolveFlags, Stat, StatVfsMountFlags, fstat, fstatvfs, openat2,
};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::{Failure, System, at::At, bounded, invalid, parse, strings};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Input {
    path: String,
    trusted_root: String,
    home: String,
    uid: u32,
    gid: u32,
    budget_seconds: u32,
}

/// Read `--version` from a known executable inside a root-owned, read-only guest mount.
///
/// # Errors
///
/// Refuses malformed selectors with `host.input_invalid`. Answers `program.version_unreadable`
/// when the guest, mount, executable, invocation or output cannot be verified.
pub fn program_version_read(system: &impl System, raw: &Value) -> Result<Value, Failure> {
    let version = read(
        system,
        raw,
        &["conn-server", "t3"],
        "--version",
        512,
        "program.version_unreadable",
    )?;
    let version = version.trim();
    if version.is_empty() || !version.bytes().all(|byte| matches!(byte, b' '..=b'~')) {
        return Err(unreadable("program.version_unreadable"));
    }
    Ok(json!({"version": version}))
}

/// Read the loaded PHP CLI extensions as the admitted guest account.
///
/// # Errors
///
/// Refuses malformed selectors with `host.input_invalid`. Answers `php.extensions_unreadable`
/// when the pinned interpreter or its module list cannot be verified.
pub fn php_extensions_read(system: &impl System, raw: &Value) -> Result<Value, Failure> {
    let output = read(
        system,
        raw,
        &["php"],
        "-m",
        8192,
        "php.extensions_unreadable",
    )?;
    let modules = php_modules(&output).ok_or_else(|| unreadable("php.extensions_unreadable"))?;
    Ok(json!({"extensions": modules}))
}

fn php_modules(output: &str) -> Option<Vec<String>> {
    let mut lines = output.lines();
    if lines.next()? != "[PHP Modules]" {
        return None;
    }
    let mut modules = Vec::new();
    for line in lines.filter(|line| !line.is_empty() && *line != "[Zend Modules]") {
        if line.len() > 128
            || !line
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || b"_-.+ ".contains(&byte))
        {
            return None;
        }
        modules.push(line.to_ascii_lowercase());
    }
    modules.sort_unstable();
    modules.dedup();
    Some(modules)
}

fn unreadable(code: &'static str) -> Failure {
    Failure::new(code, "the pinned guest executable gave no verified output")
}

fn read(
    system: &impl System,
    raw: &Value,
    names: &[&str],
    arg: &str,
    output_limit: usize,
    code: &'static str,
) -> Result<String, Failure> {
    let (input, at) = crate::at::take(raw)?;
    let at = at.ok_or_else(|| invalid("a guest is required"))?;
    if !input.is_object() {
        return Err(invalid("program version input"));
    }
    let input: Input = parse(&input)?;
    let path = Path::new(&input.path);
    let rel = path
        .strip_prefix(&input.trusted_root)
        .ok()
        .filter(|relative| !relative.as_os_str().is_empty())
        .ok_or_else(|| invalid("program must be inside trusted_root"))?;
    if ![&input.path, &input.trusted_root, &input.home]
        .into_iter()
        .all(|path| bounded(path))
        || path
            .file_name()
            .and_then(|name| name.to_str())
            .is_none_or(|name| !names.contains(&name))
        || [0, u32::MAX].contains(&input.uid)
        || [0, u32::MAX].contains(&input.gid)
        || !(1..=30).contains(&input.budget_seconds)
    {
        return Err(invalid("program version path, account or budget"));
    }
    let failed = || unreadable(code);
    let limit = Duration::from_secs(u64::from(input.budget_seconds));
    let query = |argv: &[String]| At::query_local(system, limit, argv);
    let guest = at.guest_with(system, query).map_err(|_| failed())?;
    let executable = || -> Result<Stat, Failure> {
        let root = guest
            .entry_across_mounts(&input.trusted_root)
            .map_err(|_| failed())?
            .ok_or_else(failed)?;
        let info = fstat(&root).map_err(|_| failed())?;
        if FileType::from_raw_mode(info.st_mode) != FileType::Directory || !trusted(&info, &root) {
            return Err(failed());
        }
        let file = openat2(
            &root,
            rel,
            OFlags::PATH | OFlags::CLOEXEC,
            Mode::empty(),
            ResolveFlags::BENEATH | ResolveFlags::NO_MAGICLINKS | ResolveFlags::NO_XDEV,
        )
        .map_err(|_| failed())?;
        let info = fstat(&file).map_err(|_| failed())?;
        if FileType::from_raw_mode(info.st_mode) != FileType::RegularFile
            || !trusted(&info, &file)
            || info.st_mode & 0o111 == 0
        {
            return Err(failed());
        }
        Ok(info)
    };
    let before = identity(&executable()?);
    at.still_with(&guest, query).map_err(|_| failed())?;
    let argv = at.exec_account_in(
        limit,
        input.uid,
        input.gid,
        &input.home,
        &strings(&[
            "/usr/bin/env",
            &format!("HOME={}", input.home),
            &input.path,
            arg,
        ]),
    );
    let answer = system
        .exec_bounded(input.budget_seconds, &argv, output_limit)
        .map_err(|_| failed())?;
    at.still_with(&guest, query).map_err(|_| failed())?;
    if answer.code != Some(0) || identity(&executable()?) != before {
        return Err(failed());
    }
    String::from_utf8(answer.stdout).map_err(|_| failed())
}

fn trusted(info: &Stat, fd: &impl std::os::fd::AsFd) -> bool {
    info.st_uid == 0
        && info.st_mode & 0o022 == 0
        && fstatvfs(fd).is_ok_and(|fs| fs.f_flag.contains(StatVfsMountFlags::RDONLY))
}

fn identity(info: &Stat) -> (u64, u64, i64, u64) {
    (info.st_dev, info.st_ino, info.st_ctime, info.st_ctime_nsec)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn php_extensions_keep_the_cli_and_zend_module_names() {
        let listing = "[PHP Modules]\npcov\njson\nZend OPcache\n\n[Zend Modules]\nZend OPcache\n";
        assert_eq!(
            php_modules(listing).unwrap(),
            ["json", "pcov", "zend opcache"]
        );
        assert!(php_modules("PHP Startup warning\n[PHP Modules]\njson\n").is_none());
    }
}
