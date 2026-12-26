//! The names an older server left in a repository: its refs under `refs/t3` and `refs/t3code`, and
//! the `t3-` keys of a branch's config. [`rename`] gives them Conn's names, so checkpoints,
//! recorded bases and pull request links made before stay usable. Nothing else reads them.

use std::{collections::HashSet, fmt::Write as _, path::Path, path::PathBuf};

use crate::{
    VcsResult,
    process::OnLimit,
    repo::{git, is_dir, optional_text},
};

const OPERATION: &str = "FormerNames.rename";
/// A repository's checkpoint refs, about 150 bytes each.
const MAX_LISTING: usize = 64 * 1024 * 1024;

/// The folder a repository's refs and config are in, which its worktrees share. `None` when `cwd`
/// is gone or in no repository.
pub async fn repository(cwd: &Path) -> VcsResult<Option<PathBuf>> {
    if !is_dir(cwd).await {
        return Ok(None);
    }
    let folder = optional_text(git(
        OPERATION,
        cwd,
        ["rev-parse", "--path-format=absolute", "--git-common-dir"],
    ))
    .await?;
    Ok(folder.filter(|f| !f.is_empty()).map(PathBuf::from))
}

/// Renames the refs in one transaction, then the config keys. A name Conn already wrote wins over
/// the former one. Running it again changes nothing.
pub async fn rename(cwd: &Path) -> VcsResult<()> {
    rename_refs(cwd).await?;
    rename_config(cwd).await
}

async fn rename_refs(cwd: &Path) -> VcsResult<()> {
    let listed = git(
        OPERATION,
        cwd,
        [
            "for-each-ref",
            "--format=%(objectname) %(refname)",
            "refs/t3/",
            "refs/t3code/",
            "refs/conn/",
        ],
    )
    .max_stdout(MAX_LISTING, OnLimit::Fail)
    .text()
    .await?;
    let refs: Vec<(&str, &str)> = listed
        .lines()
        .filter_map(|line| line.split_once(' '))
        .collect();
    let mut taken: HashSet<String> = refs.iter().map(|(_, name)| (*name).to_owned()).collect();
    let mut update = String::new();
    for (object, name) in refs {
        let Some(rest) = name
            .strip_prefix("refs/t3/")
            .or_else(|| name.strip_prefix("refs/t3code/"))
        else {
            continue;
        };
        let renamed = format!("refs/conn/{rest}");
        if !taken.contains(&renamed) {
            let _ = writeln!(update, "create {renamed} {object}");
            taken.insert(renamed);
        }
        let _ = writeln!(update, "delete {name} {object}");
    }
    if !update.is_empty() {
        git(OPERATION, cwd, ["update-ref", "--stdin"])
            .stdin(update.into_bytes())
            .run()
            .await?;
    }
    Ok(())
}

async fn rename_config(cwd: &Path) -> VcsResult<()> {
    let listed = git(
        OPERATION,
        cwd,
        [
            "config",
            "--local",
            "--null",
            "--get-regexp",
            r"^branch\..*\.(t3|conn)-(merge-base|merge-base-ref|pull-request)$",
        ],
    )
    .allow_exit(&[1])
    .text()
    .await?;
    let entries: Vec<(&str, &str)> = listed
        .split('\0')
        .filter_map(|entry| entry.split_once('\n'))
        .collect();
    for (key, value) in &entries {
        let Some((branch, name)) = key.rsplit_once(".t3-") else {
            continue;
        };
        let renamed = format!("{branch}.conn-{name}");
        if !entries.iter().any(|(key, _)| *key == renamed) {
            git(OPERATION, cwd, ["config", "--local", &renamed, value])
                .run()
                .await?;
        }
        // Exit 5: a key listed twice is already gone.
        git(OPERATION, cwd, ["config", "--local", "--unset-all", key])
            .allow_exit(&[5])
            .run()
            .await?;
    }
    Ok(())
}
