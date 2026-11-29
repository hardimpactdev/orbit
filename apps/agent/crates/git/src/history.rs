//! `git.history.read`: answers about one repository's commit graph, read only.

use std::path::Path;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::read::{embedded, fill, Listed, ANSWER_BYTES};
use crate::{
    commit, entries, full_ref, invalid, parse, path, require_repository, resolve, BlobRef, Failure,
    NodeSystem,
};

const CODE: &str = "git.read_failed";
const QUERIES: usize = 64;
/// How many commits one list may name, and how many `reachable` answers.
const COMMITS: usize = 5000;
/// How many paths `common_paths` names at most.
const NAMES: u8 = 5;

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct HistoryInput {
    repository: String,
    #[serde(default, deserialize_with = "crate::given")]
    at: Option<crate::At>,
    /// The read's budget, 1 ms to 10 s: every call is killed at it.
    budget_ms: u64,
    queries: Vec<Query>,
}

/// One question about the graph. A commit is a full object id; a revision is a full object id or a full ref.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "snake_case")]
enum Query {
    /// Which of these commits the repository holds.
    Holds(Vec<String>),
    /// How many commits `to` reaches that `from` does not.
    Count { from: String, to: String },
    /// The best common ancestor of two revisions, or none.
    MergeBase([String; 2]),
    /// Whether the first revision is an ancestor of the second.
    IsAncestor([String; 2]),
    /// The paths that differ between two revisions.
    ChangedPaths { from: String, to: String },
    /// The commits `tips` reach and `not` do not, newest first; a missing commit is skipped.
    Reachable { tips: Vec<String>, not: Vec<String> },
    /// The object a full ref names, or none.
    Ref(String),
    /// The paths `to` changed since `base` that also differ from `to` in every revision of `against` the repository
    /// holds, counted in full; a missing revision of `against` is skipped.
    CommonPaths {
        to: String,
        base: String,
        against: Against,
        names: u8,
    },
}

/// The revisions of `common_paths`: a list in the order, or a blob that holds a JSON list of full object ids.
#[derive(Debug, Deserialize)]
#[serde(untagged)]
enum Against {
    Listed(Vec<String>),
    Blob(BlobRef),
}

/// One answer, in the order of the queries.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(untagged)]
pub enum Answer {
    /// `holds` and `reachable` without truncation flags are lists of commits; `reachable` adds its flag.
    Commits(Vec<String>),
    /// `count`.
    Count(u32),
    /// `merge_base` and `ref`.
    Commit(Option<String>),
    /// `is_ancestor`.
    Bool(bool),
    /// `changed_paths`.
    Paths(Listed),
    /// `reachable`.
    Reachable {
        /// The commits, at most 5,000 and within the answer's byte bound.
        commits: Vec<String>,
        /// Whether more were reachable than `commits` holds.
        truncated: bool,
    },
    /// `common_paths`.
    Common {
        /// How many paths differ between `base` and `to`.
        base_count: u32,
        /// How many of them also differ from `to` in every held revision of `against`, never truncated.
        count: u32,
        /// The first of those paths, decoded as lossy UTF-8 and sorted.
        names: Vec<String>,
    },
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
/// `git.input_invalid`, `git.repository_refused`, `git.ref_symbolic`, `git.read_failed`, `git.read_timeout`,
/// `git.instance_unavailable` or `git.instance_unreachable`.
pub fn history_read(system: &NodeSystem, input: &Value) -> Result<History, Failure> {
    let mut input: HistoryInput = parse(input)?;
    let repository = path(&input.repository, "repository")?;
    if input.queries.is_empty() || input.queries.len() > QUERIES {
        return Err(invalid("queries holds 1 to 64 questions"));
    }
    for query in &mut input.queries {
        check(system, query)?;
    }
    let system = &system.targeted(input.at.as_ref(), Some(input.budget_ms))?;
    require_repository(system, CODE, &repository, crate::Kind::Root)?;
    let mut answers = Vec::with_capacity(input.queries.len());
    let mut changed = Vec::new();
    let mut reached = Vec::new();
    for query in &input.queries {
        let answer = answer(
            system,
            &repository,
            query,
            answers.len(),
            &mut changed,
            &mut reached,
        )?;
        answers.push(answer);
    }
    for (at, paths) in &changed {
        if let Answer::Paths(list) = &mut answers[*at] {
            list.count = u32::try_from(paths.len()).unwrap_or(u32::MAX);
            list.truncated = !paths.is_empty();
        }
    }
    let mut history = History { answers };
    let mut left = ANSWER_BYTES
        .checked_sub(embedded(&history))
        .ok_or_else(|| Failure::new(CODE, "the answers exceed the answer's bound"))?;
    // Every list shares the bound in query order, whatever its kind: an earlier answer is never cut for a later one.
    let mut pending: Vec<(usize, Vec<String>)> = changed.into_iter().chain(reached).collect();
    pending.sort_by_key(|(at, _)| *at);
    for (at, items) in pending {
        match &mut history.answers[at] {
            Answer::Paths(list) => fill(list, items, &mut left),
            Answer::Reachable {
                commits: held,
                truncated,
            } => {
                for commit in items {
                    let cost = embedded(&commit).saturating_sub(2) + 1;
                    if cost > left {
                        *truncated = true;
                        break;
                    }
                    left -= cost;
                    held.push(commit);
                }
            }
            _ => {}
        }
    }
    Ok(history)
}

/// One query's answer. `changed_paths` and `reachable` answer empty lists here and leave their items in `changed` and
/// `reached`, which share the answer's byte bound once every answer is known.
fn answer(
    system: &NodeSystem,
    repository: &Path,
    query: &Query,
    index: usize,
    changed: &mut Vec<(usize, Vec<String>)>,
    reached: &mut Vec<(usize, Vec<String>)>,
) -> Result<Answer, Failure> {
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
        Query::ChangedPaths { from, to } => {
            let (from, to) = (
                object(system, repository, from)?,
                object(system, repository, to)?,
            );
            let listed = system.bytes(
                CODE,
                repository,
                &[
                    "diff-tree",
                    "-r",
                    "-z",
                    "--name-only",
                    "--no-renames",
                    "--end-of-options",
                    &from,
                    &to,
                    "--",
                ],
            )?;
            let paths = entries(&listed)
                .map(|path| {
                    String::from_utf8(path.to_vec())
                        .map_err(|_| Failure::new(CODE, "a path is not UTF-8"))
                })
                .collect::<Result<Vec<_>, _>>()?;
            changed.push((index, paths));
            Answer::Paths(Listed {
                count: 0,
                paths: Vec::new(),
                truncated: false,
            })
        }
        Query::Reachable { tips, not } => {
            let (commits, truncated) = reachable(system, repository, tips, not)?;
            reached.push((index, commits));
            Answer::Reachable {
                commits: Vec::new(),
                truncated,
            }
        }
        Query::Ref(reference) => Answer::Commit(resolve(system, CODE, repository, reference)?),
        Query::CommonPaths {
            to,
            base,
            against,
            names,
        } => {
            let Against::Listed(against) = against else {
                return Err(Failure::new(CODE, "against's blob was not read"));
            };
            common_paths(system, repository, to, base, against, *names)?
        }
    })
}

/// `common_paths`: Δ(base, to), then its intersection with Δ(a, to) for each held revision a of `against` in order, until
/// the intersection is empty. Paths are compared as the raw bytes Git names them; only the names shown are decoded.
fn common_paths(
    system: &NodeSystem,
    repository: &Path,
    to: &str,
    base: &str,
    against: &[String],
    names: u8,
) -> Result<Answer, Failure> {
    let (to, base) = (
        object(system, repository, to)?,
        object(system, repository, base)?,
    );
    let delta = |from: &str| -> Result<std::collections::HashSet<Vec<u8>>, Failure> {
        let listed = system.bytes(
            CODE,
            repository,
            &[
                "diff-tree",
                "-r",
                "-z",
                "--name-only",
                "--no-renames",
                "--end-of-options",
                from,
                &to,
                "--",
            ],
        )?;
        Ok(entries(&listed).map(<[u8]>::to_vec).collect())
    };
    let mut common = delta(&base)?;
    let base_count = u32::try_from(common.len()).unwrap_or(u32::MAX);
    let mut revisions = Vec::with_capacity(against.len());
    for value in against {
        if value.starts_with("refs/") {
            revisions.extend(resolve(system, CODE, repository, value)?);
        } else {
            revisions.push(value.clone());
        }
    }
    for from in holds(system, repository, &revisions)? {
        if common.is_empty() {
            break;
        }
        let other = delta(&from)?;
        common.retain(|path| other.contains(path));
    }
    let mut shown: Vec<String> = common
        .iter()
        .map(|path| String::from_utf8_lossy(path).into_owned())
        .collect();
    shown.sort();
    shown.truncate(usize::from(names));
    Ok(Answer::Common {
        base_count,
        count: u32::try_from(common.len()).unwrap_or(u32::MAX),
        names: shown,
    })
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
        _ => Err(Failure::new(
            CODE,
            format!("merge-base: {}", ran.stderr.trim()),
        )),
    }
}

/// Every operand of a query, checked before anything runs. A blob of `against` is read here, from the executor's cache,
/// into the list it holds.
fn check(system: &NodeSystem, query: &mut Query) -> Result<(), Failure> {
    let revision = |value: &String| {
        if value.starts_with("refs/") {
            full_ref(value).map(|_| ())
        } else {
            commit(value).map(|_| ())
        }
    };
    match query {
        Query::Holds(commits) if commits.len() <= COMMITS => commits
            .iter()
            .try_for_each(|value| commit(value).map(|_| ())),
        Query::Reachable { tips, not } if !tips.is_empty() && tips.len() + not.len() <= COMMITS => {
            tips.iter().chain(not.iter()).try_for_each(revision)
        }
        Query::Holds(_) | Query::Reachable { .. } => {
            Err(invalid("a list names no commit or more than 5000"))
        }
        Query::Count { from, to } | Query::ChangedPaths { from, to } => {
            revision(from).and_then(|()| revision(to))
        }
        Query::MergeBase([x, y]) | Query::IsAncestor([x, y]) => {
            revision(x).and_then(|()| revision(y))
        }
        Query::Ref(value) => full_ref(value).map(|_| ()),
        Query::CommonPaths {
            to,
            base,
            against,
            names,
        } => {
            if let Against::Blob(blob) = against {
                let listed: Vec<String> = serde_json::from_slice(&blob.bytes(system, CODE)?)
                    .map_err(|_| invalid("against's blob holds no JSON list of commits"))?;
                listed
                    .iter()
                    .try_for_each(|value| commit(value).map(|_| ()))?;
                *against = Against::Listed(listed);
            }
            let Against::Listed(against) = against else {
                return Err(invalid("against's blob was not read"));
            };
            if against.len() > COMMITS || *names > NAMES {
                return Err(invalid(
                    "against names more than 5000 revisions, or names is not 0 to 5",
                ));
            }
            revision(to)
                .and_then(|()| revision(base))
                .and_then(|()| against.iter().try_for_each(revision))
        }
    }
}

/// The object a revision names: an object id as given, a ref resolved one level. A ref that names nothing fails.
fn object(system: &NodeSystem, repository: &Path, value: &str) -> Result<String, Failure> {
    if !value.starts_with("refs/") {
        return Ok(value.to_owned());
    }
    resolve(system, CODE, repository, value)?
        .ok_or_else(|| Failure::new(CODE, format!("{value} names no object")))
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

/// The commits `tips` reach and `not` do not, at most 5,000, newest first, and whether more were reachable. A missing ref
/// or commit is skipped.
fn reachable(
    system: &NodeSystem,
    repository: &Path,
    tips: &[String],
    not: &[String],
) -> Result<(Vec<String>, bool), Failure> {
    let mut revisions = Vec::new();
    for (value, excluded) in tips
        .iter()
        .map(|tip| (tip, false))
        .chain(not.iter().map(|not| (not, true)))
    {
        let object = if value.starts_with("refs/") {
            match resolve(system, CODE, repository, value)? {
                Some(object) => object,
                None => continue,
            }
        } else {
            value.clone()
        };
        revisions.push(if excluded {
            format!("^{object}")
        } else {
            object
        });
    }
    if !revisions.iter().any(|revision| !revision.starts_with('^')) {
        return Ok((Vec::new(), false));
    }
    let limit = format!("--max-count={}", COMMITS + 1);
    let mut args = vec![
        "rev-list",
        "--ignore-missing",
        limit.as_str(),
        "--end-of-options",
    ];
    args.extend(revisions.iter().map(String::as_str));
    args.push("--");
    let listed = system.text(CODE, repository, &args)?;
    let mut commits: Vec<String> = listed.lines().map(str::to_owned).collect();
    let truncated = commits.len() > COMMITS;
    commits.truncate(COMMITS);
    Ok((commits, truncated))
}
