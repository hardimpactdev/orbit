//! `project.source`: a Project's source files at its branch head or at a commit, read from the node's mirror of its
//! repository (Orbit's `ProjectSourceReader`). The Gateway classifies them (`project.detect`); the agent only fetches
//! and reads.

use orbit_git::Answer;
use serde::Deserialize;
use serde_json::{Value, json};

use super::machine::is_commit;
use super::{fetch, git_error, parse, remote_head, valid_branch};
use crate::executor::Context;

/// The most files one read takes.
const MAX_PATHS: usize = 8;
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

fn check(p: &SourceParams) -> Result<(), String> {
    if p.paths.is_empty()
        || p.paths.len() > MAX_PATHS
        || !p.paths.iter().all(|x| orbit_git::is_tree_path(x))
    {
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

/// Whether `commit` is reachable from `refs/heads/<branch>` in `mirror`, read through `orbit_git::history_read`.
fn commit_at_head(mirror: &str, head: &str, commit: &str) -> Result<bool, String> {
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
    let ancestry = orbit_git::history_read(
        &system,
        &orbit_git::HistoryInput::new(
            mirror,
            vec![orbit_git::HistoryQuery::IsAncestor([
                commit.to_string(),
                head.to_string(),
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
    let commit = p.commit.as_deref().unwrap_or(&head);
    if p.commit.is_some() && !commit_at_head(&mirror, &head, commit)? {
        return Err(format!(
            "project.source_commit_unknown: {commit} is not on {branch}"
        ));
    }
    read_revision(&mirror, &branch, commit, &p.paths)
}

fn read_revision(
    mirror: &str,
    branch: &str,
    commit: &str,
    paths: &[String],
) -> Result<Value, String> {
    let files = orbit_git::source_files(&orbit_git::NodeSystem::new(), mirror, commit, paths)
        .map_err(|e| format!("project.source_unavailable: {e}"))?;
    Ok(json!({"branch": branch, "head": commit, "files": files}))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{fs, path::Path, process::Command};

    fn git(at: &Path, args: &[&str]) -> String {
        let out = Command::new("/usr/bin/git")
            .current_dir(at)
            .args([
                "-c",
                "user.name=Orbit test",
                "-c",
                "user.email=orbit@example.test",
            ])
            .args(args)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8(out.stdout).unwrap().trim().to_owned()
    }

    #[test]
    fn source_reads_laravel_generic_and_invalid_revisions_from_a_real_mirror() {
        let repo = tempfile::tempdir().unwrap();
        let dir = repo.path();
        git(dir, &["init", "-b", "main"]);
        fs::write(dir.join("README"), "A generic repository\n").unwrap();
        git(dir, &["add", "README"]);
        git(dir, &["commit", "-m", "generic"]);
        let generic = git(dir, &["rev-parse", "HEAD"]);
        fs::create_dir(dir.join("site")).unwrap();
        let composer =
            " {\n  \"require\": {\"php\": \"^8.5\", \"laravel/framework\": \"^12\"}\n}\n";
        fs::write(dir.join("site/composer.json"), composer).unwrap();
        fs::write(dir.join("site/artisan"), "#!/usr/bin/env php\n").unwrap();
        fs::write(dir.join("site/.env.example"), "APP_NAME=Shop\n").unwrap();
        git(dir, &["add", "site"]);
        git(dir, &["commit", "-m", "laravel"]);
        let laravel = git(dir, &["rev-parse", "HEAD"]);
        fs::remove_file(dir.join("site/artisan")).unwrap();
        std::os::unix::fs::symlink("composer.json", dir.join("site/artisan")).unwrap();
        git(dir, &["add", "site/artisan"]);
        git(dir, &["commit", "-m", "invalid entry point"]);
        let invalid = git(dir, &["rev-parse", "HEAD"]);
        let mirror = tempfile::tempdir().unwrap();
        let mirror_path = mirror.path().join("mirror.git");
        let mirror_path = mirror_path.to_str().unwrap();
        git(dir, &["clone", "--mirror", ".", mirror_path]);
        let paths = [
            "site/composer.json",
            "site/artisan",
            "site/.env.example",
            "site/*",
        ]
        .map(str::to_owned);

        assert!(commit_at_head(mirror_path, &invalid, &generic).unwrap());
        assert!(!commit_at_head(mirror_path, &laravel, &invalid).unwrap());
        let generic = read_revision(mirror_path, "main", &generic, &paths).unwrap();
        assert_eq!(generic["files"]["site/composer.json"], Value::Null);
        let laravel = read_revision(mirror_path, "main", &laravel, &paths).unwrap();
        assert_eq!(laravel["files"]["site/composer.json"]["content"], composer);
        assert_eq!(
            laravel["files"]["site/.env.example"]["content"],
            "APP_NAME=Shop\n"
        );
        assert_eq!(laravel["files"]["site/*"], Value::Null);

        let invalid = read_revision(mirror_path, "main", &invalid, &paths).unwrap();
        assert_eq!(invalid["files"]["site/artisan"]["mode"], "120000");
        assert_eq!(invalid["files"]["site/artisan"]["content"], Value::Null);
        assert!(read_revision(mirror_path, "main", &"f".repeat(40), &paths).is_err());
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
