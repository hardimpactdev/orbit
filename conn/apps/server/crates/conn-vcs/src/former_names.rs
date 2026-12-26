//! The names an older server left in a repository: its refs under `refs/t3` and `refs/t3code`,
//! the `t3-` keys of a branch's config, and the branches it named itself. [`rename`] and
//! [`rename_branch`] give them Conn's names, so checkpoints, recorded bases, pull request links
//! and worktrees made before stay usable. Nothing else reads them.

use std::{
    collections::HashSet,
    fmt::Write as _,
    path::{Path, PathBuf},
};

use crate::{
    VcsResult,
    naming::worktree_branch,
    process::OnLimit,
    repo::{git, optional_text},
};

const OPERATION: &str = "FormerNames.rename";
/// A repository's checkpoint refs, about 150 bytes each.
const MAX_LISTING: usize = 64 * 1024 * 1024;

/// The folder a repository's refs and config are in, which its worktrees share. `None` while no
/// repository can be read at `cwd`: it is none, or its volume or folder is not there now.
pub async fn repository(cwd: &Path) -> VcsResult<Option<PathBuf>> {
    let folder = cwd.to_owned();
    // Without a `.git` in sight there is nothing to ask Git, so waiting for a folder is cheap.
    let found = tokio::task::spawn_blocking(move || {
        folder.is_dir()
            && (folder.join("HEAD").is_file()
                || folder.ancestors().any(|dir| dir.join(".git").exists()))
    })
    .await
    .unwrap_or(false);
    if !found {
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

/// The branches the older server named itself, each with the name Conn gives that branch now:
/// `t3/<8 hex>`, and a fork's pull request as `t3code/pr-<n>/<head>` or `t3code-pr-<n>-<head>`.
/// A branch whose new name is taken keeps the one it has.
pub async fn branches(cwd: &Path) -> VcsResult<Vec<(String, String)>> {
    let listed = git(
        OPERATION,
        cwd,
        ["for-each-ref", "--format=%(refname:lstrip=2)", "refs/heads"],
    )
    .max_stdout(MAX_LISTING, OnLimit::Fail)
    .text()
    .await?;
    let mut names: Vec<String> = listed.lines().map(str::to_owned).collect();
    let former: Vec<String> = names
        .iter()
        .filter(|name| name.starts_with("t3/") || name.starts_with("t3code"))
        .cloned()
        .collect();
    if former.is_empty() {
        return Ok(vec![]);
    }
    let mut renames = vec![];
    for name in former {
        let Some(renamed) = renamed_branch(&name, &names) else {
            continue;
        };
        let blocked = names.iter().any(|taken| {
            *taken == renamed
                || renamed.starts_with(&format!("{taken}/"))
                || taken.starts_with(&format!("{renamed}/"))
        });
        if !blocked {
            names.push(renamed.clone());
            renames.push((name, renamed));
        }
    }
    Ok(renames)
}

/// Conn's name for the branch `name`, or `None` when the older server did not name it.
fn renamed_branch(name: &str, names: &[String]) -> Option<String> {
    if let Some(hex) = name.strip_prefix("t3/") {
        let generated = hex.len() == 8
            && hex
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b));
        return generated.then(|| format!("conn/{hex}"));
    }
    let rest = name.strip_prefix("t3code")?;
    let (separator, rest) = match rest.strip_prefix("/pr-") {
        Some(rest) => ('/', rest),
        None => ('-', rest.strip_prefix("-pr-")?),
    };
    let (number, head) = rest.split_once(separator)?;
    let number: i64 = number.parse().ok()?;
    if head.is_empty() {
        return None;
    }
    Some(if separator == '/' {
        worktree_branch(number, head, true, names)
    } else {
        format!("conn-pr-{number}-{head}")
    })
}

/// Renames the branch, its reflog and config, and the `HEAD` of each worktree that has it checked
/// out. No file in a worktree changes.
pub async fn rename_branch(cwd: &Path, name: &str, renamed: &str) -> VcsResult<()> {
    git(OPERATION, cwd, ["branch", "-m", "--", name, renamed])
        .run()
        .await?;
    Ok(())
}
