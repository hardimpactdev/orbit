//! `git.history.read`: answers about one repository's commit graph, read only.

use std::path::Path;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::read::{embedded, fill, Listed, ANSWER_BYTES};
use crate::{
    commit, entries, full_ref, invalid, parse, path, resolve, BlobRef, Failure, NodeSystem,
};

const CODE: &str = "git.read_failed";
const QUERIES: usize = 64;
/// The refusal of a list with no tip, or of more than 5,000 commits.
const NO_TIP: &str = "a list names no commit or more than 5000";
/// How many commits one list may name, and how many `reachable` answers.
const COMMITS: usize = 5000;
/// How many paths `common_paths` names at most.
const NAMES: u8 = 5;
/// How many paths an in-memory loop of a read with `ref` or `common_paths` handles between two budget checks.
const BATCH: usize = 4096;

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct HistoryInput {
    repository: String,
    #[serde(default, deserialize_with = "crate::given")]
    at: Option<crate::At>,
    #[serde(default, deserialize_with = "crate::given")]
    account: Option<crate::HostAccount>,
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
    /// The commits `tips` and `tips_refs` reach and `not` do not, newest first; a missing commit is skipped.
    Reachable {
        tips: Set,
        not: Set,
        /// Tips named by kind, never listed, as `count_set`'s: every branch, sorted by object id as main's tips are, and
        /// the stash ref.
        #[serde(default)]
        tips_refs: Vec<TipsRef>,
        /// Whether every ref under `refs/remotes/` excludes what it reaches too, as `count_set`'s does.
        #[serde(default)]
        not_remotes: bool,
        /// How many commits of the list to pass over first; the answer then says where the next page starts.
        #[serde(default, deserialize_with = "crate::given")]
        skip: Option<u32>,
        /// Whether `tips` or `not` was a blob list, recorded before [`check`] reads it.
        #[serde(skip)]
        set_form: bool,
    },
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
    /// How many commits `tips` reach that neither `not` nor, with `not_remotes`, any ref under `refs/remotes/` reaches, less
    /// the commits of `minus`: exact, with no list.
    CountSet {
        tips: Set,
        /// Tips named by kind, never listed: every branch (`--branches`) and the stash ref.
        #[serde(default)]
        tips_refs: Vec<TipsRef>,
        #[serde(default)]
        not: Set,
        not_remotes: bool,
        ignore_missing: bool,
        #[serde(default)]
        minus: Set,
    },
    /// Which of `commits` the repository holds and `from` reaches but `not` does not, as a mask over `commits`.
    Reached {
        commits: Set,
        from: Set,
        #[serde(default)]
        not: Set,
    },
}

/// The revisions of `common_paths`: a list in the order, or a blob that holds a JSON list of full object ids.
#[derive(Debug, Deserialize)]
#[serde(untagged)]
enum Against {
    Listed(Vec<String>),
    Blob(BlobRef),
}

/// The refs `tips_refs` of `count_set` names by kind: only the strings `"heads"` and `"stash"`, never an object.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TipsRef {
    /// Every ref under `refs/heads/`, as `--branches` reads them.
    Heads,
    /// `refs/stash`, when it exists.
    Stash,
}

impl<'de> Deserialize<'de> for TipsRef {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        use serde::de::Error as _;
        match Value::deserialize(deserializer)? {
            Value::String(kind) if kind == "heads" => Ok(Self::Heads),
            Value::String(kind) if kind == "stash" => Ok(Self::Stash),
            _ => Err(D::Error::custom("a tip kind is \"heads\" or \"stash\"")),
        }
    }
}

/// A list of the set queries: an inline JSON list of strings, or exactly `{"blob": {"sha256": "<64 lowercase hex>"}}`
/// whose blob holds one. Either form takes the same entries, at most 5,000. Any other shape refuses as the input is parsed,
/// before any blob is looked up.
#[derive(Debug)]
enum Set {
    Listed(Vec<String>),
    Blob(BlobRef),
}

impl<'de> Deserialize<'de> for Set {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        use serde::de::Error as _;
        match Value::deserialize(deserializer)? {
            Value::Array(items) => items
                .into_iter()
                .map(|item| match item {
                    Value::String(entry) => Ok(entry),
                    _ => Err(D::Error::custom("a list holds strings only")),
                })
                .collect::<Result<_, _>>()
                .map(Self::Listed),
            Value::Object(outer) => {
                let digest = Some(&outer)
                    .filter(|outer| outer.len() == 1)
                    .and_then(|outer| outer.get("blob"))
                    .and_then(Value::as_object)
                    .filter(|inner| inner.len() == 1)
                    .and_then(|inner| inner.get("sha256"))
                    .and_then(Value::as_str)
                    .filter(|digest| {
                        digest.len() == 64
                            && digest
                                .bytes()
                                .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
                    });
                digest
                    .map(|sha256| {
                        Self::Blob(BlobRef {
                            blob: crate::BlobDigest {
                                sha256: sha256.to_owned(),
                            },
                        })
                    })
                    .ok_or_else(|| D::Error::custom("a blob list is {\"blob\": {\"sha256\"}}"))
            }
            _ => Err(D::Error::custom("a list is an array or a blob")),
        }
    }
}

impl Default for Set {
    fn default() -> Self {
        Self::Listed(Vec::new())
    }
}

impl Set {
    /// The list, once [`check`] has read a blob into it.
    fn listed(&self) -> Result<&[String], Failure> {
        match self {
            Self::Listed(listed) => Ok(listed),
            Self::Blob(_) => Err(Failure::new(CODE, "a blob list was not read")),
        }
    }
}

/// One answer, in the order of the queries.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(untagged)]
pub enum Answer {
    /// `holds` and `reachable` without truncation flags are lists of commits; `reachable` adds its flag.
    Commits(Vec<String>),
    /// `count`.
    Count(u32),
    /// `count_set`, never cut to 32 bits.
    Total(u64),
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
        /// With `skip`, the `skip` of the next page: `skip` plus the commits answered. Left out without `skip`.
        #[serde(skip_serializing_if = "Option::is_none")]
        next_skip: Option<u64>,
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
    /// `reached`.
    Reached {
        /// How many of the given commits are reached.
        count: u32,
        /// One bit per given commit, in order and most significant first, as lowercase hex padded with zero bits to a
        /// whole digit.
        mask: String,
    },
}

/// What a history read answers.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct History {
    /// One answer per query, in order.
    pub answers: Vec<Answer>,
}

/// Whether a `count_set`, `reached` or `reachable` query of a `git.history.read` input has a shape the read refuses, its
/// lists and `tips_refs` included, or a `reachable` query breaks any other rule its order shows. The executor then fetches
/// no blob for the order, so the read itself refuses it (`git.input_invalid`) before any blob is looked up, whatever the
/// cache or the store holds. Every other query is left to the read.
#[must_use]
pub fn history_shape_refused(input: &Value) -> bool {
    input
        .get("queries")
        .and_then(Value::as_array)
        .is_some_and(|queries| {
            queries.iter().any(|query| {
                query.as_object().is_some_and(|map| {
                    map.keys()
                        .any(|key| matches!(key.as_str(), "count_set" | "reached" | "reachable"))
                }) && serde_json::from_value::<Query>(query.clone())
                    .map_or(true, |query| reachable_shape(&query).is_err())
            })
        })
}

/// Answers every query on one repository within the budget. Every call takes no lock and writes nothing. A ref is resolved
/// first, one level: a symbolic ref refuses.
///
/// # Errors
///
/// `git.input_invalid`, `git.repository_refused`, `git.ref_symbolic`, `git.read_failed`, `git.read_timeout`,
/// `git.instance_unavailable` or `git.instance_unreachable`.
pub fn history_read(system: &NodeSystem, input: &Value) -> Result<History, Failure> {
    read_since(system, input, std::time::Instant::now())
}

/// [`history_read`] with its budget counted from `since`. A read that asks `ref`, `common_paths`, `count_set`, `reached`
/// or a `reachable` in its set form takes one budget rule here: whatever it answers, an error or a success, once its deadline has passed the answer is
/// `git.read_timeout`. Every other read is bounded as on main.
pub(crate) fn read_since(
    system: &NodeSystem,
    input: &Value,
    since: std::time::Instant,
) -> Result<History, Failure> {
    let input: HistoryInput = parse(input)?;
    if !input.queries.iter().any(Query::timed) {
        return read(system, input, since);
    }
    let deadline = crate::budget(input.budget_ms)
        .ok()
        .map(|ms| since + std::time::Duration::from_millis(ms));
    let answered = read(system, input, since);
    if deadline.is_some_and(|deadline| system.now() >= deadline) {
        return Err(Failure::new(
            "git.read_timeout",
            "the order's budget is spent",
        ));
    }
    answered
}

fn read(
    system: &NodeSystem,
    mut input: HistoryInput,
    since: std::time::Instant,
) -> Result<History, Failure> {
    let repository = path(&input.repository, "repository")?;
    crate::trustable(input.at.as_ref(), &repository)?;
    if input.queries.is_empty() || input.queries.len() > QUERIES {
        return Err(invalid("queries holds 1 to 64 questions"));
    }
    // Only a read that asks `ref`, `common_paths`, `count_set`, `reached` or a `reachable` in its set form counts its budget
    // from the read's start, its blob lists included, and checks it in its in-memory work; every other read is bounded from
    // after its checks, as on main.
    let timed = input.queries.iter().any(Query::timed);
    // What any `reachable` of the order shows refuses before any query reads a blob, so neither the cache nor the order of
    // the queries changes the refusal; the executor's prefetch check runs the same rule over every query.
    input.queries.iter().try_for_each(reachable_shape)?;
    for query in &mut input.queries {
        check(system, query)?;
    }
    let typed = input.queries.iter().any(Query::constant);
    let since = if timed {
        since
    } else {
        std::time::Instant::now()
    };
    let system = &system.checkout_account(input.account.as_ref(), input.at.as_ref())?.targeted_since(input.at.as_ref(), Some(input.budget_ms), since)?;
    // A read that asks `ref`, `common_paths`, `count_set` or `reached` tells a missing repository apart, so a caller can
    // read a missing mirror as holding no ref; every other read fails as before.
    if typed && !present(system, &repository)? {
        return Err(Failure::new(
            "git.repository_missing",
            repository.display().to_string(),
        ));
    }
    let identity = crate::identified(system, CODE, &repository, crate::Kind::Root)?;
    let width = if input.queries.iter().any(|query| {
        matches!(
            query,
            Query::CommonPaths { .. } | Query::CountSet { .. } | Query::Reached { .. }
        ) || query.set_form()
    }) {
        match identity.format {
            Some(format) => width_of(&format)?,
            None => width(system, &repository)?,
        }
    } else {
        0
    };
    let mut answers = Vec::with_capacity(input.queries.len());
    let mut changed = Vec::new();
    let mut reached = Vec::new();
    for query in &input.queries {
        let answer = answer(
            system,
            &repository,
            query,
            answers.len(),
            width,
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
    system.mark("sizing");
    // `ref`, `count_set`, `common_paths` and `reached` answers are constant in size apart from at most 5 names or a mask of
    // at most 1,250 digits: they take nothing from the lists' share, and the whole answer is held to the receipt's own
    // bound below.
    let shared = History {
        answers: history
            .answers
            .iter()
            .zip(&input.queries)
            .filter(|(_, query)| !query.constant())
            .map(|(answer, _)| answer.clone())
            .collect(),
    };
    let shared_left = ANSWER_BYTES
        .checked_sub(embedded(&shared))
        .ok_or_else(|| Failure::new(CODE, "the answers exceed the answer's bound"))?;
    // Only when the names are so long that the lists' share would pass the receipt's bound do the lists give way.
    let receipt_left = orbit_executor_core::relay::MAX_OUTPUT_BYTES
        .checked_sub(embedded(&history))
        .ok_or_else(|| Failure::new(CODE, "the answers exceed the receipt's bound"))?;
    fill_lists(
        &mut history,
        changed.into_iter().chain(reached).collect(),
        shared_left.min(receipt_left),
    );
    let fits = serde_json::to_string(&history)
        .is_ok_and(|output| orbit_executor_core::relay::output_fits(&output));
    if !fits {
        return Err(Failure::new(CODE, "the answers exceed the receipt's bound"));
    }
    Ok(history)
}

/// Fills the lists' items in, within `left` bytes. Every list shares the bound in query order, whatever its kind: an
/// earlier answer is never cut for a later one. A `reachable` page's `next_skip` was sized for every listed commit, so it
/// only shrinks here, to `skip` plus the commits that fit.
fn fill_lists(history: &mut History, mut pending: Vec<(usize, Vec<String>)>, mut left: usize) {
    pending.sort_by_key(|(at, _)| *at);
    for (at, items) in pending {
        match &mut history.answers[at] {
            Answer::Paths(list) => fill(list, items, &mut left),
            Answer::Reachable {
                commits: held,
                truncated,
                next_skip,
            } => {
                if let Some(next) = next_skip {
                    *next -= length(items.len());
                }
                for commit in items {
                    let cost = embedded(&commit).saturating_sub(2) + 1;
                    if cost > left {
                        *truncated = true;
                        break;
                    }
                    left -= cost;
                    held.push(commit);
                    if let Some(next) = next_skip {
                        *next += 1;
                    }
                }
            }
            _ => {}
        }
    }
}

/// How many hex digits a full object id has in the repository's object format.
fn width(system: &NodeSystem, repository: &Path) -> Result<usize, Failure> {
    width_of(&system.text(CODE, repository, &["rev-parse", "--show-object-format"])?)
}

/// How many hex digits a full object id has in the object format `rev-parse --show-object-format` printed.
fn width_of(format: &str) -> Result<usize, Failure> {
    match format.trim() {
        "sha1" => Ok(40),
        "sha256" => Ok(64),
        other => Err(Failure::new(CODE, format!("object format {other}"))),
    }
}

impl Query {
    /// Whether the query's answer is constant in size: `ref`, `count_set`, `common_paths` apart from its at most 5 names, and
    /// `reached` apart from its mask of at most 1,250 digits.
    fn constant(&self) -> bool {
        matches!(
            self,
            Self::Ref(_) | Self::CommonPaths { .. } | Self::CountSet { .. } | Self::Reached { .. }
        )
    }

    /// Whether the query is a `reachable` in its set form: a blob list or a tip kind. Its object ids are then full in the
    /// repository's own format, and its budget counts from the read's start, as `count_set`'s are and does.
    fn set_form(&self) -> bool {
        matches!(
            self,
            Self::Reachable { tips, not, tips_refs, set_form, .. }
                if *set_form
                    || !tips_refs.is_empty()
                    || matches!(tips, Set::Blob(_))
                    || matches!(not, Set::Blob(_))
        )
    }

    /// Whether the read's budget counts from its start: [`Self::constant`] or [`Self::set_form`].
    fn timed(&self) -> bool {
        self.constant() || self.set_form()
    }
}

/// Whether a repository is there to read. Only genuine absence answers no: the path itself is missing, or neither its
/// `HEAD` nor its `.git` entry is, each looked up without following a final link, so a `HEAD` that links to an unborn
/// branch is a repository. Any other lookup failure fails `git.read_failed`.
fn present(system: &NodeSystem, repository: &Path) -> Result<bool, Failure> {
    // Inside an instance one `find` of the folder answers all three lookups, when it can.
    if let Some(children) = system.children(repository, &["HEAD", ".git"])? {
        return Ok(matches!(children, crate::Children::Folder(held) if !held.is_empty()));
    }
    let missing = |path: &Path| -> Result<bool, Failure> {
        Ok(system.probe(CODE, path)?.0 == crate::Entry::Missing)
    };
    Ok(!missing(repository)?
        && (!missing(&repository.join("HEAD"))? || !missing(&repository.join(".git"))?))
}

/// Keeps the paths of `common` that `other` holds, checking the budget every [`BATCH`] paths.
pub(crate) fn narrow(
    system: &NodeSystem,
    common: &mut std::collections::HashSet<Vec<u8>>,
    other: &std::collections::HashSet<Vec<u8>>,
) -> Result<(), Failure> {
    let mut kept = std::collections::HashSet::new();
    for (index, path) in common.drain().enumerate() {
        if index % BATCH == 0 {
            system.within_budget()?;
        }
        if other.contains(&path) {
            kept.insert(path);
        }
    }
    *common = kept;
    system.within_budget()
}

/// The first `names` paths of `common`, decoded as lossy UTF-8 and sorted, checking the budget every [`BATCH`] paths and
/// around the sort. With no names asked, nothing is decoded or sorted.
pub(crate) fn named(
    system: &NodeSystem,
    common: &std::collections::HashSet<Vec<u8>>,
    names: u8,
) -> Result<Vec<String>, Failure> {
    if names == 0 {
        return Ok(Vec::new());
    }
    let mut shown = Vec::with_capacity(common.len());
    for (index, path) in common.iter().enumerate() {
        if index % BATCH == 0 {
            system.within_budget()?;
        }
        shown.push(String::from_utf8_lossy(path).into_owned());
    }
    system.within_budget()?;
    shown.sort();
    system.within_budget()?;
    shown.truncate(usize::from(names));
    Ok(shown)
}

/// One query's answer. `changed_paths` and `reachable` answer empty lists here and leave their items in `changed` and
/// `reached`, which share the answer's byte bound once every answer is known.
fn answer(
    system: &NodeSystem,
    repository: &Path,
    query: &Query,
    index: usize,
    width: usize,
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
        Query::Reachable { .. } => {
            let (commits, answer) = page(system, repository, query, width)?;
            reached.push((index, commits));
            answer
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
            common_paths(system, repository, [to, base], against, *names, width)?
        }
        Query::CountSet { .. } | Query::Reached { .. } => sets(system, repository, query, width)?,
    })
}

/// `count_set` and `reached`, once every object id is checked to be full.
fn sets(
    system: &NodeSystem,
    repository: &Path,
    query: &Query,
    width: usize,
) -> Result<Answer, Failure> {
    match query {
        Query::CountSet {
            tips,
            tips_refs,
            not,
            not_remotes,
            ignore_missing,
            minus,
        } => {
            let lists = [tips.listed()?, not.listed()?, minus.listed()?];
            full(lists.iter().flat_map(|list| list.iter()), width)?;
            let missing = if *ignore_missing {
                Missing::Skip
            } else {
                Missing::Fail
            };
            Ok(Answer::Total(count_set(
                system,
                repository,
                lists,
                tips_refs,
                Remotes::from(*not_remotes),
                missing,
            )?))
        }
        Query::Reached { commits, from, not } => {
            let lists = [commits.listed()?, from.listed()?, not.listed()?];
            full(lists.iter().flat_map(|list| list.iter()), width)?;
            membership(system, repository, lists)
        }
        _ => Err(Failure::new(CODE, "no set query")),
    }
}

/// What a revision that names nothing does: skipped, or the read fails.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Missing {
    Skip,
    Fail,
}

/// Whether `count_set` or `reachable` excludes what every ref under `refs/remotes/` reaches.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Remotes {
    Excluded,
    Ignored,
}

impl From<bool> for Remotes {
    fn from(not_remotes: bool) -> Self {
        if not_remotes {
            Self::Excluded
        } else {
            Self::Ignored
        }
    }
}

impl Remotes {
    /// The `rev-list` options before `--end-of-options`: `--not --remotes --not` excludes what every ref under
    /// `refs/remotes/` reaches, a symbolic one through its target, names none of them, and leaves the revisions after it
    /// as they are.
    fn arguments(self) -> &'static [&'static str] {
        match self {
            Self::Excluded => &["--not", "--remotes", "--not"],
            Self::Ignored => &[],
        }
    }
}

/// Refuses an object id that is not full in the repository's object format (`width` hex digits), so no shorter one resolves
/// as an abbreviation.
fn full<'a>(values: impl IntoIterator<Item = &'a String>, width: usize) -> Result<(), Failure> {
    if values
        .into_iter()
        .any(|value| !value.starts_with("refs/") && value.len() != width)
    {
        return Err(invalid(
            "an object id is not full in the repository's object format",
        ));
    }
    Ok(())
}

/// The objects a list of revisions names, in order: an object id as given, a ref resolved one level. A ref that names
/// nothing is skipped or fails, as `missing` says.
fn objects(
    system: &NodeSystem,
    repository: &Path,
    values: &[String],
    missing: Missing,
) -> Result<Vec<String>, Failure> {
    let mut objects = Vec::with_capacity(values.len());
    for value in values {
        if !value.starts_with("refs/") {
            objects.push(value.clone());
        } else if let Some(object) = resolve(system, CODE, repository, value)? {
            objects.push(object);
        } else if missing == Missing::Fail {
            return Err(Failure::new(CODE, format!("{value} names no object")));
        }
    }
    Ok(objects)
}

/// The commits `tips` reach and `not` does not, missing ones skipped (`--ignore-missing`), as a set, checking the budget
/// every [`BATCH`] commits.
fn walked(
    system: &NodeSystem,
    repository: &Path,
    tips: &[String],
    not: &[String],
) -> Result<std::collections::HashSet<String>, Failure> {
    let excluded: Vec<String> = not.iter().map(|object| format!("^{object}")).collect();
    let mut args = vec!["rev-list", "--ignore-missing", "--end-of-options"];
    args.extend(tips.iter().chain(&excluded).map(String::as_str));
    args.push("--");
    let listed = system.text(CODE, repository, &args)?;
    let mut walked = std::collections::HashSet::new();
    for (index, commit) in listed.lines().enumerate() {
        if index % BATCH == 0 {
            system.within_budget()?;
        }
        walked.insert(commit.to_owned());
    }
    system.within_budget()?;
    Ok(walked)
}

/// `count_set`: `rev-list [--ignore-missing] [--count] [--branches] [--not --remotes --not] <tips> ^<not>…`, with
/// `--count` when `minus` is empty, else listed and counted without the commits of `minus`, checking the budget every
/// [`BATCH`] commits. Every revision of `tips` and `not` is resolved first, whatever is left to count. `--remotes` reads
/// every ref under `refs/remotes/`, a symbolic one through its target, and names none of them; `--branches` reads every
/// ref under `refs/heads/` once none of them is symbolic.
fn count_set(
    system: &NodeSystem,
    repository: &Path,
    [tips, not, minus]: [&[String]; 3],
    tips_refs: &[TipsRef],
    remotes: Remotes,
    missing: Missing,
) -> Result<u64, Failure> {
    let mut tips = objects(system, repository, tips, missing)?;
    let excluded: Vec<String> = objects(system, repository, not, missing)?
        .into_iter()
        .map(|object| format!("^{object}"))
        .collect();
    let branches = tips_refs.contains(&TipsRef::Heads);
    if branches {
        plain_branches(system, repository)?;
    }
    // A missing stash is no tip, whatever `ignore_missing` says: the kind names the ref only when it exists.
    if tips_refs.contains(&TipsRef::Stash) {
        tips.extend(resolve(system, CODE, repository, "refs/stash")?);
    }
    if tips.is_empty() && excluded.is_empty() && !branches && remotes == Remotes::Ignored {
        return Ok(0);
    }
    let mut args = vec!["rev-list"];
    if missing == Missing::Skip {
        args.push("--ignore-missing");
    }
    if minus.is_empty() {
        args.push("--count");
    }
    if branches {
        args.push("--branches");
    }
    args.extend(remotes.arguments());
    args.push("--end-of-options");
    args.extend(tips.iter().chain(&excluded).map(String::as_str));
    args.push("--");
    let listed = system.text(CODE, repository, &args)?;
    let count = if minus.is_empty() {
        listed
            .trim()
            .parse::<u64>()
            .map_err(|_| Failure::new(CODE, "rev-list answered no count"))?
    } else {
        let minus: std::collections::HashSet<&str> = minus.iter().map(String::as_str).collect();
        let mut count: u64 = 0;
        for (index, commit) in listed.lines().enumerate() {
            if index % BATCH == 0 {
                system.within_budget()?;
            }
            count += u64::from(!minus.contains(commit));
        }
        system.within_budget()?;
        count
    };
    Ok(count)
}

/// Refuses (`git.ref_symbolic`) a repository with a symbolic ref under `refs/heads/`, so `--branches` never reads through
/// one. The refs are read once, in memory, and none is named in the answer.
fn plain_branches(system: &NodeSystem, repository: &Path) -> Result<(), Failure> {
    let listed = system.bytes(
        CODE,
        repository,
        &["for-each-ref", "--format=%(symref)", "refs/heads/"],
    )?;
    if listed
        .split(|byte| *byte == b'\n')
        .any(|line| !line.is_empty())
    {
        return Err(Failure::new(
            "git.ref_symbolic",
            "a ref under refs/heads/ is symbolic",
        ));
    }
    Ok(())
}

/// The object of every ref under `refs/heads/`, once each and sorted, after [`plain_branches`] refuses a symbolic one. Git
/// leaves a dangling symbolic branch out of both listings.
fn branch_objects(system: &NodeSystem, repository: &Path) -> Result<Vec<String>, Failure> {
    plain_branches(system, repository)?;
    let listed = system.text(
        CODE,
        repository,
        &["for-each-ref", "--format=%(objectname)", "refs/heads/"],
    )?;
    Ok(listed
        .lines()
        .map(str::to_owned)
        .collect::<std::collections::BTreeSet<_>>()
        .into_iter()
        .collect())
}

/// `reached`: the commits of `commits` the repository holds (`rev-list --no-walk --ignore-missing`), less those not
/// reached from `from` (`rev-list --ignore-missing <held> ^<from>…`), less those reached from `not`. A ref of `from` or
/// `not` that names nothing, and a missing object id, is skipped.
fn membership(
    system: &NodeSystem,
    repository: &Path,
    [commits, from, not]: [&[String]; 3],
) -> Result<Answer, Failure> {
    let from = objects(system, repository, from, Missing::Skip)?;
    let not = objects(system, repository, not, Missing::Skip)?;
    let mut held = std::collections::HashSet::new();
    if !from.is_empty() && !commits.is_empty() {
        let mut seen = std::collections::HashSet::new();
        let found: Vec<String> = holds(system, repository, commits)?
            .into_iter()
            .filter(|commit| seen.insert(commit.clone()))
            .collect();
        if !found.is_empty() {
            let beyond = walked(system, repository, &found, &from)?;
            held = found
                .into_iter()
                .filter(|commit| !beyond.contains(commit))
                .collect();
        }
        if !not.is_empty() && !held.is_empty() {
            let tips: Vec<String> = held.iter().cloned().collect();
            let outside = walked(system, repository, &tips, &not)?;
            held.retain(|commit| outside.contains(commit));
        }
    }
    let (count, mask) = mask(commits, &held);
    Ok(Answer::Reached { count, mask })
}

/// One bit per commit of the list, in order: bit `i` is the `8 >> (i % 4)` bit of hex digit `i / 4`, set when `held` holds
/// commit `i`. The last digit's unused bits are zero, so `n` commits make `⌈n / 4⌉` lowercase digits. Answers the set bits too.
fn mask(commits: &[String], held: &std::collections::HashSet<String>) -> (u32, String) {
    let mut count = 0;
    let mut digits = String::with_capacity(commits.len().div_ceil(4));
    for group in commits.chunks(4) {
        let mut digit = 0;
        for (bit, commit) in group.iter().enumerate() {
            if held.contains(commit) {
                digit |= 8 >> bit;
                count += 1;
            }
        }
        digits.extend(char::from_digit(digit, 16));
    }
    (count, digits)
}

/// `reachable`: its commits, and its answer with no commit yet. In its set form every object id is full first, as for
/// `count_set`. With `skip`, `next_skip` is sized for every listed commit
/// here, and the fill lowers it to the commits that fit.
fn page(
    system: &NodeSystem,
    repository: &Path,
    query: &Query,
    width: usize,
) -> Result<(Vec<String>, Answer), Failure> {
    let Query::Reachable {
        tips,
        not,
        tips_refs,
        not_remotes,
        skip,
        ..
    } = query
    else {
        return Err(Failure::new(CODE, "no reachable query"));
    };
    if query.set_form() {
        full(tips.listed()?.iter().chain(not.listed()?), width)?;
    }
    let (commits, truncated) = reachable(
        system,
        repository,
        [tips.listed()?, not.listed()?],
        tips_refs,
        Remotes::from(*not_remotes),
        *skip,
    )?;
    let next_skip = skip.map(|skip| u64::from(skip) + length(commits.len()));
    Ok((
        commits,
        Answer::Reachable {
            commits: Vec::new(),
            truncated,
            next_skip,
        },
    ))
}

/// A list's length as a JSON count.
fn length(items: usize) -> u64 {
    u64::try_from(items).unwrap_or(u64::MAX)
}

/// `common_paths`: Δ(base, to), then its intersection with Δ(c, to) for the commit c each held revision of `against` names,
/// in order, until the intersection is empty. Paths are compared as the raw bytes Git names them; only the names shown are
/// decoded. Every object id is full in the repository's own format (`width` hex digits), so no shorter one resolves.
fn common_paths(
    system: &NodeSystem,
    repository: &Path,
    [to, base]: [&str; 2],
    against: &[String],
    names: u8,
    width: usize,
) -> Result<Answer, Failure> {
    if [to, base]
        .into_iter()
        .chain(against.iter().map(String::as_str))
        .any(|value| !value.starts_with("refs/") && value.len() != width)
    {
        return Err(invalid(
            "an object id is not full in the repository's object format",
        ));
    }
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
        let paths = entries(&listed).map(<[u8]>::to_vec).collect();
        system.within_budget()?;
        Ok(paths)
    };
    let mut common = delta(&base)?;
    let base_count = u32::try_from(common.len()).unwrap_or(u32::MAX);
    // A ref that names nothing fails, as `to` and `base` do; a missing object id is skipped below.
    let revisions = against
        .iter()
        .map(|value| object(system, repository, value))
        .collect::<Result<Vec<_>, _>>()?;
    for from in commits(system, repository, &revisions)? {
        if common.is_empty() {
            break;
        }
        let other = delta(&from)?;
        narrow(system, &mut common, &other)?;
    }
    let shown = named(system, &common, names)?;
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

/// Every operand of a query, checked before anything runs, once every `reachable` passed [`reachable_shape`] in [`read`].
/// A blob of `against` is read here, from the executor's cache, into the list it holds.
fn check(system: &NodeSystem, query: &mut Query) -> Result<(), Failure> {
    let revision = |value: &String| operand(value);
    match query {
        Query::Holds(commits) if commits.len() <= COMMITS => commits
            .iter()
            .try_for_each(|value| commit(value).map(|_| ())),
        Query::Reachable {
            tips,
            not,
            tips_refs,
            set_form,
            ..
        } => {
            *set_form = matches!(tips, Set::Blob(_)) || matches!(not, Set::Blob(_));
            let mut listed = 0;
            for list in [&mut *tips, &mut *not] {
                let list = bounded(load(system, list)?)?;
                list.iter().try_for_each(revision)?;
                listed += list.len();
            }
            if (tips.listed()?.is_empty() && tips_refs.is_empty()) || listed > COMMITS {
                return Err(invalid(NO_TIP));
            }
            Ok(())
        }
        Query::Holds(_) => Err(invalid(NO_TIP)),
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
        Query::CountSet {
            tips, not, minus, ..
        } => {
            for list in [&mut *tips, &mut *not] {
                bounded(load(system, list)?)?
                    .iter()
                    .try_for_each(revision)?;
            }
            bounded(load(system, minus)?)?
                .iter()
                .try_for_each(|value| commit(value).map(|_| ()))
        }
        Query::Reached { commits, from, not } => {
            bounded(load(system, commits)?)?
                .iter()
                .try_for_each(|value| commit(value).map(|_| ()))?;
            for list in [&mut *from, &mut *not] {
                bounded(load(system, list)?)?
                    .iter()
                    .try_for_each(revision)?;
            }
            Ok(())
        }
    }
}

/// A revision: a full ref, or a full object id.
fn operand(value: &str) -> Result<(), Failure> {
    if value.starts_with("refs/") {
        full_ref(value).map(|_| ())
    } else {
        commit(value).map(|_| ())
    }
}

/// Every rule of a `reachable` query its order shows, without its blobs: `skip`, each inline list's bound and entries,
/// both inline lists' bound together, and a tip to start from when `tips` is an empty inline list. Any other query passes.
fn reachable_shape(query: &Query) -> Result<(), Failure> {
    let Query::Reachable {
        tips,
        not,
        tips_refs,
        skip,
        ..
    } = query
    else {
        return Ok(());
    };
    // `rev-list --skip` takes a C `int`: a larger skip would fail in Git, so it refuses here.
    if skip.is_some_and(|skip| i32::try_from(skip).is_err()) {
        return Err(invalid("skip is at most 2147483647"));
    }
    let mut listed = 0;
    for list in [tips, not] {
        if let Set::Listed(list) = list {
            bounded(list)?.iter().try_for_each(|value| operand(value))?;
            listed += list.len();
        }
    }
    let no_tip = matches!(tips, Set::Listed(tips) if tips.is_empty()) && tips_refs.is_empty();
    if no_tip || listed > COMMITS {
        return Err(invalid(NO_TIP));
    }
    Ok(())
}

/// A list of at most 5,000 entries.
fn bounded(list: &[String]) -> Result<&[String], Failure> {
    if list.len() > COMMITS {
        return Err(invalid("a list names more than 5000 entries"));
    }
    Ok(list)
}

/// The list a [`Set`] holds: a blob is read here, from the executor's cache, into the JSON list of strings it holds. Its
/// entries then take the same rules as an inline list's.
fn load<'a>(system: &NodeSystem, set: &'a mut Set) -> Result<&'a mut Vec<String>, Failure> {
    if let Set::Blob(blob) = set {
        let listed: Vec<String> = serde_json::from_slice(&blob.bytes(system, CODE)?)
            .map_err(|_| invalid("a blob holds no JSON list of strings"))?;
        *set = Set::Listed(listed);
    }
    match set {
        Set::Listed(listed) => Ok(listed),
        Set::Blob(_) => Err(invalid("a blob list was not read")),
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

/// The commits the objects of a list name, peeled (a tag to the commit it names), in the list's order and once each; an
/// object the repository lacks is skipped.
fn commits(
    system: &NodeSystem,
    repository: &Path,
    objects: &[String],
) -> Result<Vec<String>, Failure> {
    if objects.is_empty() {
        return Ok(Vec::new());
    }
    let mut args = vec![
        "rev-list",
        "--no-walk=unsorted",
        "--ignore-missing",
        "--end-of-options",
    ];
    args.extend(objects.iter().map(String::as_str));
    args.push("--");
    let listed = system.text(CODE, repository, &args)?;
    let mut seen = std::collections::HashSet::new();
    Ok(listed
        .lines()
        .filter(|commit| seen.insert(*commit))
        .map(str::to_owned)
        .collect())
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

/// The commits `tips` and `tips_refs` reach and `not` do not, at most 5,000, newest first, and whether more were
/// reachable. A missing ref or commit is skipped. The tips are the listed ones in order, then with `heads` the object of
/// every branch once each, sorted by id as main's tips of a work read are, then with `stash` the stash's. With `remotes`
/// excluded, no commit a ref under `refs/remotes/` reaches is listed either, as main's
/// `rev-list <tips> --not --remotes <negatives>` lists them; with `skip`, the first `skip` of the list are passed over
/// (`--skip`), so pages of one list read in its order.
fn reachable(
    system: &NodeSystem,
    repository: &Path,
    [tips, not]: [&[String]; 2],
    tips_refs: &[TipsRef],
    remotes: Remotes,
    skip: Option<u32>,
) -> Result<(Vec<String>, bool), Failure> {
    let mut revisions = objects(system, repository, tips, Missing::Skip)?;
    if tips_refs.contains(&TipsRef::Heads) {
        revisions.extend(branch_objects(system, repository)?);
    }
    if tips_refs.contains(&TipsRef::Stash) {
        revisions.extend(resolve(system, CODE, repository, "refs/stash")?);
    }
    revisions.extend(
        objects(system, repository, not, Missing::Skip)?
            .into_iter()
            .map(|object| format!("^{object}")),
    );
    if !revisions.iter().any(|revision| !revision.starts_with('^')) {
        return Ok((Vec::new(), false));
    }
    let limit = format!("--max-count={}", COMMITS + 1);
    let skipped = skip.map(|skip| format!("--skip={skip}"));
    let mut args = vec!["rev-list", "--ignore-missing", limit.as_str()];
    args.extend(skipped.as_deref());
    args.extend(remotes.arguments());
    args.push("--end-of-options");
    args.extend(revisions.iter().map(String::as_str));
    args.push("--");
    let listed = system.text(CODE, repository, &args)?;
    let mut commits: Vec<String> = listed.lines().map(str::to_owned).collect();
    let truncated = commits.len() > COMMITS;
    commits.truncate(COMMITS);
    Ok((commits, truncated))
}
