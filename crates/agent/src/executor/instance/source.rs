//! `project.source`: a Project's source files at its branch head or at a commit, read from the node's mirror of its
//! repository (Orbit's `ProjectSourceReader`). The Gateway classifies them (`project.detect`); the agent only fetches
//! and reads.

use std::process::{Command, Stdio};

use orbit_git::Answer;
use serde::Deserialize;
use serde_json::{Map, Value, json};

use super::machine::is_commit;
use super::{fetch, git_error, parse, remote_head, valid_branch};
use crate::executor::Context;

/// The most files one read takes.
const MAX_PATHS: usize = 8;
/// The largest file a read answers with.
const MAX_FILE: u64 = 256 * 1024;

/// Params of `project.source`.
#[derive(Debug, Deserialize)]
struct SourceParams {
    project_id: u64,
    repository_url: String,
    /// The GitHub App's read token for a private repository. A secret: never in an error or a log.
    #[serde(default)]
    source_token: Option<String>,
    /// The branch to read; none reads the origin's default branch.
    #[serde(default)]
    branch: Option<String>,
    /// A commit on the branch to read in place of its head.
    #[serde(default)]
    commit: Option<String>,
    paths: Vec<String>,
}

/// The node's bare mirror of a Project's repository, apart from the Instances' mirrors.
fn mirror(ctx: &Context, project_id: u64) -> String {
    format!("{}/project-repositories/{project_id}.git", ctx.roles.lib())
}

/// A repository path: relative, without `..`, an empty segment or a control character.
fn valid_path(p: &str) -> bool {
    (1..=1024).contains(&p.len())
        && !p.starts_with('/')
        && !p.split('/').any(|s| s.is_empty() || s == "." || s == "..")
        && !p.bytes().any(|b| b.is_ascii_control())
}

fn check(p: &SourceParams) -> Result<(), String> {
    if p.paths.is_empty() || p.paths.len() > MAX_PATHS || !p.paths.iter().all(|x| valid_path(x)) {
        return Err(format!(
            "params.paths must be 1 to {MAX_PATHS} relative repository paths"
        ));
    }
    if p.branch.as_deref().is_some_and(|b| !valid_branch(b)) {
        return Err("params.branch is not a branch name".into());
    }
    if p.commit.as_deref().is_some_and(|c| !is_commit(c)) {
        return Err("params.commit is not a full commit id".into());
    }
    if !p.repository_url.starts_with("https://") || p.repository_url.contains(['\n', '\0', ' ']) {
        return Err("params.repository_url must be an https URL".into());
    }
    Ok(())
}

/// One `ls-tree` line, `<mode> <type> <object>\t<path>`: the mode and object of a blob.
fn tree_entry(line: &str) -> Option<(&str, &str)> {
    let (meta, _) = line.split_once('\t')?;
    let mut fields = meta.split(' ');
    match (fields.next(), fields.next(), fields.next()) {
        (Some(mode), Some("blob"), Some(object)) => Some((mode, object)),
        _ => None,
    }
}

/// Read-only Git call in the Project mirror for blob listing and content (up to `MAX_FILE`, with mode and object id,
/// which can exceed 4 KiB).
fn source_git(mirror: &str, args: &[&str]) -> Result<(i32, String), String> {
    let out = Command::new("timeout")
        .args([
            "120",
            "git",
            "-c",
            "core.hooksPath=/dev/null",
            "-c",
            "core.fsmonitor=false",
            "--no-optional-locks",
            "-C",
            mirror,
        ])
        .args(args)
        .env_clear()
        .env("PATH", "/usr/sbin:/usr/bin:/sbin:/bin")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_TERMINAL_PROMPT", "0")
        .stdin(Stdio::null())
        .output()
        .map_err(|e| format!("git: {e}"))?;
    Ok((
        out.status.code().unwrap_or(-1),
        String::from_utf8_lossy(&out.stdout).trim().to_owned(),
    ))
}

/// The file at `path` in `commit`: its mode and text, or null when the commit has no blob there.
fn read_file(mirror: &str, commit: &str, path: &str) -> Result<Value, String> {
    let (code, listed) = source_git(mirror, &["ls-tree", "--full-tree", commit, "--", path])?;
    if code != 0 {
        return Err(format!(
            "project.source_unavailable: git ls-tree exited with {code}"
        ));
    }
    let Some((mode, object)) = listed.lines().find_map(tree_entry) else {
        return Ok(Value::Null);
    };
    let (code, size) = source_git(mirror, &["cat-file", "-s", object])?;
    let size: u64 = size.parse().unwrap_or(u64::MAX);
    if code != 0 || size > MAX_FILE {
        return Err(format!(
            "project.source_unavailable: {path} is larger than {MAX_FILE} bytes"
        ));
    }
    let (code, text) = source_git(mirror, &["cat-file", "blob", object])?;
    if code != 0 {
        return Err(format!(
            "project.source_unavailable: git cat-file exited with {code}"
        ));
    }
    Ok(json!({"mode": mode, "object": object, "content": text}))
}

/// Whether `commit` is reachable from `refs/heads/<branch>` in `mirror`, read through `orbit_git::history_read`.
fn commit_on_branch(mirror: &str, branch: &str, commit: &str) -> Result<bool, String> {
    let system = orbit_git::NodeSystem::new();
    let held = orbit_git::history_read(
        &system,
        &orbit_git::HistoryInput::new(
            mirror,
            vec![orbit_git::HistoryQuery::Holds(vec![commit.to_string()])],
        )
        .map_err(git_error)?,
    )
    .map_err(git_error)?;
    if !matches!(held.answers.as_slice(), [Answer::Commits(found)] if !found.is_empty()) {
        return Ok(false);
    }
    let refname = format!("refs/heads/{branch}");
    let ancestry = orbit_git::history_read(
        &system,
        &orbit_git::HistoryInput::new(
            mirror,
            vec![orbit_git::HistoryQuery::IsAncestor([
                commit.to_string(),
                refname.to_string(),
            ])],
        )
        .map_err(git_error)?,
    )
    .map_err(git_error)?;
    Ok(matches!(ancestry.answers.as_slice(), [Answer::Bool(true)]))
}

/// Params [`SourceParams`]. Answers `{branch, head, files: {<path>: {mode, object, content} | null}}`.
pub fn project_source(ctx: &Context, params: &Value) -> Result<Value, String> {
    let p: SourceParams = parse(params)?;
    check(&p)?;
    let branch = match p.branch {
        Some(b) => b,
        None => remote_head(&p.repository_url, p.source_token.as_deref())
            .map_err(|e| format!("project.source_unavailable: {e}"))?,
    };
    let mirror = mirror(ctx, p.project_id);
    let head = fetch(
        &mirror,
        &p.repository_url,
        &branch,
        true,
        p.source_token.as_deref(),
    )
    .map_err(|e| format!("project.source_unavailable: {e}"))?
    .ok_or_else(|| format!("project.source_unavailable: the origin has no branch {branch}"))?;
    let commit = match p.commit {
        None => head.clone(),
        Some(c) => {
            if !commit_on_branch(&mirror, &branch, &c)? {
                return Err(format!(
                    "project.source_commit_unknown: {c} is not on {branch}"
                ));
            }
            c
        }
    };
    let mut files = Map::new();
    for path in &p.paths {
        files.insert(path.clone(), read_file(&mirror, &commit, path)?);
    }
    Ok(json!({"branch": branch, "head": commit, "files": files}))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ls_tree_lines_give_the_mode_and_object_of_a_blob() {
        assert_eq!(
            tree_entry("100644 blob 3b18e512dba79e4c8300dd08aeb37f8e728b8dad\tcomposer.json"),
            Some(("100644", "3b18e512dba79e4c8300dd08aeb37f8e728b8dad"))
        );
        assert_eq!(
            tree_entry("120000 blob 0123abcd\tartisan"),
            Some(("120000", "0123abcd"))
        );
        assert_eq!(tree_entry("040000 tree 0123abcd\tapp"), None);
        assert_eq!(tree_entry("garbage"), None);
    }

    #[test]
    fn params_refuse_bad_shapes_before_any_fetch() {
        let ctx = crate::executor::tests::ctx();
        let base = json!({"project_id": 1, "repository_url": "https://github.com/a/b.git",
            "paths": ["composer.json"]});
        let refused = |change: Value| {
            let mut p = base.clone();
            for (k, v) in change.as_object().unwrap() {
                p[k] = v.clone();
            }
            project_source(&ctx, &p).unwrap_err()
        };
        assert!(refused(json!({"paths": []})).starts_with("params.paths"));
        assert!(refused(json!({"paths": ["../etc/passwd"]})).starts_with("params.paths"));
        assert!(refused(json!({"paths": ["/abs"]})).starts_with("params.paths"));
        assert!(refused(json!({"branch": "-x"})).starts_with("params.branch"));
        assert!(refused(json!({"commit": "abc"})).starts_with("params.commit"));
        assert!(
            refused(json!({"repository_url": "git@github.com:a/b"}))
                .starts_with("params.repository_url")
        );
    }
}
