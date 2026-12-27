//! `git.history.read`: answers about one repository's commit graph, read only.
//!
//! Ported from `apps/agent/crates/git/src/history.rs` on `feat/gateway-rust-migration`, keeping the
//! commit-graph queries used by Instance deploys (`holds`, `count`, `merge_base`, `is_ancestor`,
//! `ref`), adding `first_parent` for first-parent branch membership checks, and `changed_paths` for
//! the UI classification of a delivery. The relay-bounded work-read queries (`reachable`,
//! `common_paths`, `count_set`, `reached`) are left out until a caller needs them.

use std::path::Path;

use serde::{Deserialize, Serialize};

use crate::{
    commit, full_ref, invalid, path, require_repository, resolve, Failure, Kind, NodeSystem,
};

const CODE: &str = "git.read_failed";
const QUERIES: usize = 64;
const COMMITS: usize = 5000;

/// Queries that share one repository and read deadline.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HistoryInput {
    repository: String,
    #[serde(default, deserialize_with = "crate::given")]
    at: Option<crate::At>,
    #[serde(default, deserialize_with = "crate::given")]
    account: Option<crate::HostAccount>,
    /// The read's budget, 1 ms to 10 s: every call is killed at it.
    budget_ms: u64,
    queries: Vec<Query>,
}

impl HistoryInput {
    /// Reads the repository's history within ten seconds.
    ///
    /// # Errors
    ///
    /// Returns `git.input_invalid` for an invalid path or query operand.
    pub fn new(repository: &str, queries: Vec<Query>) -> Result<Self, Failure> {
        path(repository, "repository")?;
        for query in &queries {
            check(query)?;
        }
        Ok(Self {
            repository: repository.into(),
            at: None,
            account: None,
            budget_ms: 10_000,
            queries,
        })
    }

    /// Runs the read in a guest when specified.
    #[must_use]
    pub fn at(mut self, guest: Option<crate::At>) -> Self {
        self.at = guest;
        self
    }
}

/// One question about the graph. A commit is a full object id; a revision is a full object id or a full ref.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "snake_case")]
#[non_exhaustive]
pub enum Query {
    /// Which of these commits the repository holds.
    Holds(Vec<String>),
    /// How many commits `to` reaches that `from` does not.
    Count {
        /// The revision to exclude.
        from: String,
        /// The revision to count from.
        to: String,
    },
    /// The best common ancestor of two revisions, or none.
    MergeBase([String; 2]),
    /// Whether the first revision is an ancestor of the second.
    IsAncestor([String; 2]),
    /// The object a full ref names, or none.
    Ref(String),
    /// Whether `commit` lies on `reference`'s first-parent chain.
    FirstParent {
        /// The full ref or commit ID where the walk starts.
        #[serde(rename = "ref")]
        reference: String,
        /// The commit the walk looks for.
        commit: String,
    },
    /// Every path that differs between the merge base of two revisions and the second one, as a pull request shows it.
    /// A move is its old and its new path.
    ChangedPaths([String; 2]),
    /// The text of `paths` in both commits. A path that a commit does not hold, or whose file is empty there, is left out.
    Files {
        /// Full object ids.
        commits: [String; 2],
        /// At most 200 files below the repository root.
        paths: Vec<String>,
    },
}

/// The answer to one query, in the same order as `queries`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(untagged)]
#[non_exhaustive]
pub enum Answer {
    /// For `holds`: the commits held, in the order asked.
    Commits(Vec<String>),
    /// For `count`.
    Count(u32),
    /// For `merge_base` and `ref`: a commit id or null.
    Commit(Option<String>),
    /// For `is_ancestor` and `first_parent`.
    Bool(bool),
    /// For `changed_paths`. Bytes that are not UTF-8 are replaced.
    Paths(Vec<String>),
    /// For `files`: each path with its text, once for each commit that holds it. Bytes that are not UTF-8 are replaced.
    Files(Vec<(String, String)>),
}

/// What a history read answers.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct History {
    /// One answer per query, in order.
    pub answers: Vec<Answer>,
}

/// Answers every query on one repository within the budget. Every call takes no lock and writes nothing. A ref is resolved
/// first, one level: a symbolic ref refuses.
///
/// # Errors
///
/// `git.input_invalid`, `git.repository_missing`, `git.repository_refused`, `git.ref_symbolic`, `git.commit_missing`
/// (a `merge_base` or `is_ancestor` operand the readable repository does not hold), `git.read_failed`,
/// `git.read_timeout`, `git.instance_unavailable` or `git.instance_unreachable`.
pub fn history_read(system: &NodeSystem, input: &HistoryInput) -> Result<History, Failure> {
    let since = std::time::Instant::now();
    let repository = path(&input.repository, "repository")?;
    crate::trustable(input.at.as_ref(), &repository)?;
    if input.queries.is_empty() || input.queries.len() > QUERIES {
        return Err(invalid("queries holds 1 to 64 questions"));
    }
    for query in &input.queries {
        check(query)?;
    }
    let system = &system
        .checkout_account(input.account.as_ref(), input.at.as_ref())?
        .targeted_since(input.at.as_ref(), Some(input.budget_ms), since)?;
    if !system.exists(CODE, &repository)? {
        return Err(Failure::new(
            "git.repository_missing",
            repository.display().to_string(),
        ));
    }
    require_repository(system, CODE, &repository, Kind::Root)?;
    let mut answers = Vec::with_capacity(input.queries.len());
    for query in &input.queries {
        answers.push(answer(system, &repository, query)?);
    }
    system.within_budget()?;
    Ok(History { answers })
}

fn check(query: &Query) -> Result<(), Failure> {
    match query {
        Query::Holds(commits) if commits.len() <= COMMITS => commits
            .iter()
            .try_for_each(|value| commit(value).map(|_| ())),
        Query::Holds(_) => Err(invalid("a list names more than 5000 entries")),
        Query::Count { from, to } => operand(from).and_then(|()| operand(to)),
        Query::MergeBase([x, y]) | Query::IsAncestor([x, y]) | Query::ChangedPaths([x, y]) => {
            operand(x).and_then(|()| operand(y))
        }
        Query::Ref(value) => full_ref(value).map(|_| ()),
        Query::FirstParent {
            reference,
            commit: wanted,
        } => operand(reference).and_then(|()| commit(wanted).map(|_| ())),
        Query::Files { commits, paths } => {
            for value in commits {
                commit(value)?;
            }
            if paths.is_empty() || paths.len() > 200 || paths.iter().any(String::is_empty) {
                return Err(invalid("paths names 1 to 200 files"));
            }
            Ok(())
        }
    }
}

fn operand(value: &str) -> Result<(), Failure> {
    if value.starts_with("refs/") {
        full_ref(value).map(|_| ())
    } else {
        commit(value).map(|_| ())
    }
}

fn answer(system: &NodeSystem, repository: &Path, query: &Query) -> Result<Answer, Failure> {
    Ok(match query {
        Query::Holds(commits) => Answer::Commits(holds(system, repository, commits)?),
        Query::Count { from, to } => {
            let (from, to) = (
                object(system, repository, from)?,
                object(system, repository, to)?,
            );
            let excluded = format!("^{from}");
            let counted = system.text(
                CODE,
                repository,
                &[
                    "rev-list",
                    "--count",
                    "--end-of-options",
                    &excluded,
                    &to,
                    "--",
                ],
            )?;
            Answer::Count(
                counted
                    .trim()
                    .parse()
                    .map_err(|_| Failure::new(CODE, "rev-list answered no count"))?,
            )
        }
        Query::MergeBase([x, y]) => match merge_base(system, repository, x, y, &[])? {
            (Some(0), out) => Answer::Commit(Some(commit(out.trim())?.to_owned())),
            _ => Answer::Commit(None),
        },
        Query::IsAncestor([x, y]) => {
            Answer::Bool(merge_base(system, repository, x, y, &["--is-ancestor"])?.0 == Some(0))
        }
        Query::Ref(reference) => Answer::Commit(resolve(system, CODE, repository, reference)?),
        Query::FirstParent {
            reference,
            commit: wanted,
        } => Answer::Bool(first_parent(system, repository, reference, wanted)?),
        Query::ChangedPaths([from, to]) => {
            Answer::Paths(changed_paths(system, repository, from, to)?)
        }
        Query::Files { commits, paths } => {
            Answer::Files(files(system, repository, commits, paths)?)
        }
    })
}

/// One `git grep` for every line of every file, so any number of them costs one process.
fn files(
    system: &NodeSystem,
    repository: &Path,
    commits: &[String; 2],
    paths: &[String],
) -> Result<Vec<(String, String)>, Failure> {
    let mut args = vec![
        "--literal-pathspecs",
        "grep",
        "-z",
        "-a",
        "--full-name",
        "--no-color",
        "--no-column",
        "--no-line-number",
        "--no-textconv",
        "--no-recurse-submodules",
        "-e",
        "",
    ];
    args.extend(commits.iter().map(String::as_str));
    args.push("--");
    args.extend(paths.iter().map(String::as_str));
    let ran = system.git(crate::LOCAL_SECONDS, repository, &args)?;
    // 1 says that neither commit holds a line of them.
    if !matches!(ran.code, Some(0 | 1)) || !ran.stderr.trim().is_empty() {
        return Err(Failure::new(CODE, format!("grep: {}", ran.stderr.trim())));
    }
    // Each line reads `<commit>:<path>`, NUL and the text.
    let mut found: Vec<(&[u8], Vec<u8>)> = Vec::new();
    for line in ran.stdout.split_inclusive(|byte| *byte == b'\n') {
        let Some(at) = line.iter().position(|byte| *byte == 0) else {
            return Err(Failure::new(CODE, "grep answered a line without its file"));
        };
        let (name, text) = (&line[..at], &line[at + 1..]);
        match found.last_mut() {
            Some((last, kept)) if *last == name => kept.extend_from_slice(text),
            _ => found.push((name, text.to_vec())),
        }
    }
    let readable = |bytes: &[u8]| String::from_utf8_lossy(bytes).into_owned();
    Ok(found
        .into_iter()
        .filter_map(|(name, text)| {
            let name = readable(name);
            let (_, path) = name.split_once(':')?;
            Some((path.to_owned(), readable(&text)))
        })
        .collect())
}

fn changed_paths(
    system: &NodeSystem,
    repository: &Path,
    from: &str,
    to: &str,
) -> Result<Vec<String>, Failure> {
    let range = format!(
        "{}...{}",
        object(system, repository, from)?,
        object(system, repository, to)?
    );
    let listed = system.bytes(
        CODE,
        repository,
        &[
            "diff",
            "--name-only",
            "--no-renames",
            "--no-ext-diff",
            "--no-textconv",
            "--no-relative",
            "--ignore-submodules=none",
            "-z",
            "--end-of-options",
            &range,
            "--",
        ],
    )?;
    Ok(listed
        .split(|byte| *byte == 0)
        .filter(|path| !path.is_empty())
        .map(|path| String::from_utf8_lossy(path).into_owned())
        .collect())
}

/// The object a revision names: an object id as given, a ref resolved one level. A ref that names nothing fails.
fn object(system: &NodeSystem, repository: &Path, value: &str) -> Result<String, Failure> {
    if !value.starts_with("refs/") {
        return Ok(value.to_owned());
    }
    resolve(system, CODE, repository, value)?
        .ok_or_else(|| Failure::new(CODE, format!("{value} names no object")))
}

/// `merge-base` on two revisions with its fixed `flags` (none, or `--is-ancestor`): exit 0 or 1 with no message, and standard output.
fn merge_base(
    system: &NodeSystem,
    repository: &Path,
    x: &str,
    y: &str,
    flags: &[&str],
) -> Result<(Option<i32>, String), Failure> {
    let (x, y) = (
        object(system, repository, x)?,
        object(system, repository, y)?,
    );
    let mut args = vec!["merge-base"];
    args.extend(flags);
    args.extend(["--end-of-options", &x, &y]);
    let ran = system.git(crate::LOCAL_SECONDS, repository, &args)?;
    match ran.code {
        Some(0 | 1) if ran.stderr.trim().is_empty() => {
            Ok((ran.code, String::from_utf8_lossy(&ran.stdout).into_owned()))
        }
        _ => Err(absent(system, repository, [&x, &y])?.map_or_else(
            || Failure::new(CODE, format!("merge-base: {}", ran.stderr.trim())),
            |object| Failure::new("git.commit_missing", object),
        )),
    }
}

/// After a failed `merge-base`: the first of `objects` the repository does not hold, which `cat-file -e` answers with exit
/// 1 and no message. Any other answer, such as a message about an unreachable alternate object store, is the repository
/// failing to read.
fn absent(
    system: &NodeSystem,
    repository: &Path,
    objects: [&str; 2],
) -> Result<Option<String>, Failure> {
    for object in objects {
        let ran = system.git(
            crate::LOCAL_SECONDS,
            repository,
            &["cat-file", "-e", "--end-of-options", object],
        )?;
        match ran.code {
            Some(0) if ran.stderr.trim().is_empty() => {}
            Some(1) if ran.stderr.trim().is_empty() => return Ok(Some(object.to_owned())),
            _ => {
                return Err(Failure::new(
                    CODE,
                    format!("cat-file: {}", ran.stderr.trim()),
                ));
            }
        }
    }
    Ok(None)
}

/// The commits of a list the repository holds, in the list's order.
fn holds(
    system: &NodeSystem,
    repository: &Path,
    commits: &[String],
) -> Result<Vec<String>, Failure> {
    if commits.is_empty() {
        return Ok(Vec::new());
    }
    let mut args = vec![
        "rev-list",
        "--no-walk=unsorted",
        "--ignore-missing",
        "--end-of-options",
    ];
    args.extend(commits.iter().map(String::as_str));
    args.push("--");
    let listed = system.text(CODE, repository, &args)?;
    let present: std::collections::HashSet<&str> = listed.lines().collect();
    Ok(commits
        .iter()
        .filter(|value| present.contains(value.as_str()))
        .cloned()
        .collect())
}

/// Whether `wanted` appears on `reference`'s first-parent chain.
fn first_parent(
    system: &NodeSystem,
    repository: &Path,
    reference: &str,
    wanted: &str,
) -> Result<bool, Failure> {
    let tip = object(system, repository, reference)?;
    if tip == wanted {
        return Ok(true);
    }
    let chain = system.text(
        CODE,
        repository,
        &["rev-list", "--first-parent", "--end-of-options", &tip, "--"],
    )?;
    Ok(chain.lines().any(|line| line == wanted))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn git(at: &Path, args: &[&str]) -> String {
        let out = std::process::Command::new("/usr/bin/git")
            .args(["-c", "user.name=Test", "-c", "user.email=test@example.com"])
            .arg("-C")
            .arg(at)
            .args(args)
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .output()
            .expect("run git");
        assert!(
            out.status.success(),
            "git {args:?} failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8(out.stdout)
            .expect("utf-8")
            .trim()
            .to_owned()
    }

    #[test]
    fn history_read_answers_holds_ancestry_ref_and_first_parent() {
        let dir = tempfile::tempdir().expect("scratch");
        let repo = dir.path();
        git(repo, &["init", "--quiet", "-b", "main"]);
        std::fs::write(repo.join("f"), "1\n").expect("write");
        git(repo, &["add", "f"]);
        git(repo, &["commit", "--quiet", "-m", "c1"]);
        let c1 = git(repo, &["rev-parse", "HEAD"]);

        git(repo, &["checkout", "--quiet", "-b", "side"]);
        std::fs::write(repo.join("side"), "s\n").expect("write");
        git(repo, &["add", "side"]);
        git(repo, &["commit", "--quiet", "-m", "side"]);
        let side = git(repo, &["rev-parse", "HEAD"]);

        git(repo, &["checkout", "--quiet", "main"]);
        std::fs::write(repo.join("f"), "2\n").expect("write");
        git(repo, &["add", "f"]);
        git(repo, &["commit", "--quiet", "-m", "c2"]);
        let c2 = git(repo, &["rev-parse", "HEAD"]);

        git(
            repo,
            &["merge", "--quiet", "--no-ff", "-m", "merge", "side"],
        );
        let merged = git(repo, &["rev-parse", "HEAD"]);

        let missing = "1111111111111111111111111111111111111111";
        let system = NodeSystem::new();
        let out = git_fixture!(
            history_read,
            &system,
            &json!({
                "repository": repo,
                "budget_ms": 5000,
                "queries": [
                    {"holds": [c1, missing, merged]},
                    {"is_ancestor": [c1, merged]},
                    {"is_ancestor": [merged, c1]},
                    {"merge_base": [c2, side]},
                    {"count": {"from": c1, "to": merged}},
                    {"ref": "refs/heads/main"},
                    {"first_parent": {"ref": "refs/heads/main", "commit": c1}},
                    {"first_parent": {"ref": "refs/heads/main", "commit": c2}},
                    {"first_parent": {"ref": "refs/heads/main", "commit": merged}},
                    {"first_parent": {"ref": "refs/heads/main", "commit": side}},
                ],
            }),
        )
        .expect("history read");
        assert_eq!(
            out.answers,
            vec![
                Answer::Commits(vec![c1.clone(), merged.clone()]),
                Answer::Bool(true),
                Answer::Bool(false),
                Answer::Commit(Some(c1)),
                Answer::Count(3),
                Answer::Commit(Some(merged)),
                Answer::Bool(true),
                Answer::Bool(true),
                Answer::Bool(true),
                // `side` is on the merge's second parent, never on main's first-parent chain.
                Answer::Bool(false),
            ]
        );
    }

    #[test]
    fn changed_paths_are_the_pull_requests_own_with_both_ends_of_a_move() {
        let dir = tempfile::tempdir().expect("scratch");
        let repo = dir.path();
        let write = |path: &str, text: &str| {
            let path = repo.join(path);
            std::fs::create_dir_all(path.parent().expect("folder")).expect("folder");
            std::fs::write(path, text).expect("write");
        };
        let commit = |message: &str| {
            git(repo, &["add", "-A"]);
            git(repo, &["commit", "--quiet", "-m", message]);
            git(repo, &["rev-parse", "HEAD"])
        };
        git(repo, &["init", "--quiet", "-b", "main"]);
        write(
            "web/view.tsx",
            "a long enough body to be found as a rename\n",
        );
        write("web/gone.css", "x\n");
        let base = commit("base");
        git(repo, &["checkout", "--quiet", "-b", "task"]);
        std::fs::create_dir_all(repo.join("lib")).expect("folder");
        git(repo, &["mv", "web/view.tsx", "lib/view.tsx"]);
        git(repo, &["rm", "--quiet", "web/gone.css"]);
        write("with space\nand line.rs", "x\n");
        let head = commit("task");
        git(repo, &["checkout", "--quiet", "main"]);
        write("upstream.html", "x\n");
        let moved = commit("main moved on");
        let system = NodeSystem::new();
        let read = |from: &str| {
            git_fixture!(
                history_read,
                &system,
                &json!({"repository": repo, "budget_ms": 5000, "queries": [{"changed_paths": [from, head]}]}),
            )
        };
        let expected = [
            "lib/view.tsx",
            "web/gone.css",
            "web/view.tsx",
            "with space\nand line.rs",
        ];
        // A base that moved on adds none of its own changes.
        for from in [&base, &moved] {
            let answers = read(from).expect("diff").answers;
            assert_eq!(answers, [Answer::Paths(expected.map(str::to_owned).into())]);
        }
        // An unknown base is a failure, never an empty diff.
        assert!(read("1111111111111111111111111111111111111111").is_err());
    }

    #[test]
    fn files_are_read_whole_from_each_commit_that_holds_them() {
        let dir = tempfile::tempdir().expect("scratch");
        let repo = dir.path();
        let commit = |files: &[(&str, &str)]| {
            for (path, text) in files {
                std::fs::write(repo.join(path), text).expect("write");
            }
            git(repo, &["add", "-A"]);
            git(repo, &["commit", "--quiet", "-m", "c"]);
            git(repo, &["rev-parse", "HEAD"])
        };
        git(repo, &["init", "--quiet", "-b", "main"]);
        let base = commit(&[
            ("gone.js", "a\n\n  b:c"),
            ("both.js", "old\n"),
            ("empty.js", ""),
        ]);
        std::fs::remove_file(repo.join("gone.js")).expect("remove");
        let head = commit(&[
            ("both.js", "new\r\n"),
            ("[a].js", "x\n"),
            ("other.js", "y\n"),
        ]);
        let read = |paths: &[&str]| {
            git_fixture!(
                history_read,
                &NodeSystem::new(),
                &json!({"repository": repo, "budget_ms": 5000, "queries": [
                    {"files": {"commits": [base, head], "paths": paths}}
                ]}),
            )
        };
        let all = ["gone.js", "both.js", "empty.js", "[a].js", "absent.js"];
        let [Answer::Files(files)] = &read(&all).expect("read").answers[..] else {
            panic!("files")
        };
        let mut files: Vec<_> = files
            .iter()
            .map(|(path, text)| (path.as_str(), text.as_str()))
            .collect();
        files.sort_unstable();
        // Git ends a last line that has no end of its own.
        let expected = [
            ("[a].js", "x\n"),
            ("both.js", "new\r\n"),
            ("both.js", "old\n"),
            ("gone.js", "a\n\n  b:c\n"),
        ];
        assert_eq!(files, expected);
        assert_eq!(
            read(&["absent.js"]).expect("read").answers,
            [Answer::Files(Vec::new())]
        );
        assert!(read(&[]).is_err());
    }

    #[test]
    fn an_absent_operand_is_commit_missing_and_an_unreadable_store_is_a_read_failure() {
        let dir = tempfile::tempdir().expect("scratch");
        let repo = dir.path();
        git(repo, &["init", "--quiet", "-b", "main"]);
        git(repo, &["commit", "--quiet", "--allow-empty", "-m", "c1"]);
        let c1 = git(repo, &["rev-parse", "HEAD"]);
        let missing = "1111111111111111111111111111111111111111";
        let read = |query: serde_json::Value| {
            git_fixture!(
                history_read,
                &NodeSystem::new(),
                &json!({"repository": repo, "budget_ms": 5000, "queries": [query]}),
            )
        };
        for query in [
            json!({"is_ancestor": [missing, c1]}),
            json!({"is_ancestor": [c1, missing]}),
            json!({"merge_base": [c1, missing]}),
        ] {
            let failure = read(query.clone()).expect_err("absent");
            assert_eq!(failure.code, "git.commit_missing", "{query}");
            assert_eq!(failure.detail, missing, "{query}");
        }
        assert_eq!(
            read(json!({"is_ancestor": [c1, c1]}))
                .expect("held")
                .answers,
            [Answer::Bool(true)]
        );
        // An alternate object store Git cannot reach writes a message: the repository fails to read, whatever it holds.
        std::fs::write(
            repo.join(".git/objects/info/alternates"),
            "/nonexistent/objects\n",
        )
        .expect("alternates");
        let failure = read(json!({"is_ancestor": [missing, c1]})).expect_err("unreadable");
        assert_eq!(failure.code, CODE);
    }

    #[test]
    fn a_planted_replace_ref_cannot_make_a_stranger_an_ancestor() {
        let dir = tempfile::tempdir().expect("scratch");
        let repo = dir.path();
        git(repo, &["init", "--quiet", "-b", "main"]);
        std::fs::write(repo.join("f"), "1\n").expect("write");
        git(repo, &["add", "f"]);
        git(repo, &["commit", "--quiet", "-m", "c1"]);
        std::fs::write(repo.join("f"), "2\n").expect("write");
        git(repo, &["commit", "--quiet", "-am", "candidate"]);
        let candidate = git(repo, &["rev-parse", "HEAD"]);
        let tree = git(repo, &["rev-parse", "HEAD^{tree}"]);
        // A commit on no branch of main's history, and a forged twin of the candidate whose parent is that commit.
        let stranger = git(repo, &["commit-tree", "-m", "stranger", &tree]);
        let forged = git(
            repo,
            &["commit-tree", "-p", &stranger, "-m", "forged", &tree],
        );
        git(repo, &["replace", &candidate, &forged]);
        assert!(repo.join(".git/refs/replace").join(&candidate).is_file());
        // Plain Git follows the replace ref, so the guest's spoof works against an unprotected call.
        let spoofed = std::process::Command::new("/usr/bin/git")
            .arg("-C")
            .arg(repo)
            .args(["merge-base", "--is-ancestor", &stranger, &candidate])
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .status()
            .expect("run git");
        assert!(spoofed.success(), "the fixture's replace ref takes effect");

        let out = git_fixture!(
            history_read,
            &NodeSystem::new(),
            &json!({
                "repository": repo,
                "budget_ms": 5000,
                "queries": [
                    {"is_ancestor": [stranger, candidate]},
                    {"holds": [candidate]},
                    {"count": {"from": stranger, "to": candidate}},
                ],
            }),
        )
        .expect("history read");
        assert_eq!(out.answers[0], Answer::Bool(false));
        assert_eq!(out.answers[1], Answer::Commits(vec![candidate]));
        assert_ne!(out.answers[2], Answer::Count(1), "{:?}", out.answers);
    }

    #[test]
    fn history_read_refuses_symbolic_ref_and_dangerous_repo_config() {
        let dir = tempfile::tempdir().expect("scratch");
        let repo = dir.path();
        git(repo, &["init", "--quiet", "-b", "main"]);
        std::fs::write(repo.join("f"), "1\n").expect("write");
        git(repo, &["add", "f"]);
        git(repo, &["commit", "--quiet", "-m", "c1"]);
        let c1 = git(repo, &["rev-parse", "HEAD"]);
        git(
            repo,
            &["symbolic-ref", "refs/heads/alias", "refs/heads/main"],
        );

        let system = NodeSystem::new();
        let err = git_fixture!(
            history_read,
            &system,
            &json!({
                "repository": repo,
                "budget_ms": 5000,
                "queries": [{"first_parent": {"ref": "refs/heads/alias", "commit": c1}}],
            }),
        )
        .expect_err("symbolic ref refused");
        assert_eq!(err.code, "git.ref_symbolic");

        git(repo, &["config", "diff.external", "/bin/true"]);
        let err = git_fixture!(
            history_read,
            &system,
            &json!({
                "repository": repo,
                "budget_ms": 5000,
                "queries": [{"holds": [c1]}],
            }),
        )
        .expect_err("refused config");
        assert_eq!(err.code, "git.repository_refused");
    }
}
