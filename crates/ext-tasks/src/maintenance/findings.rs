//! Keeps one finding for each public advisory and place that it affects ([`Place`]): what the default branch of a Project has locked,
//! what a production or default Instance was deployed with, and what the Tool Managers of a node installed.
//!
//! [`tick`] matches a place again when its recorded observation or a catalog of the Metrics node is another one. Only that node is
//! asked: no feed has a place observed again. All IDs and explicit aliases of an advisory are one. What is only related to it, or the
//! vulnerability that several are about, is not.
//!
//! Nothing counts as gone, clean or current without evidence that covers it. A finding is closed only by a confirmed observation and a
//! current catalog that say why ([`proof`]). A place that could not be read again, a record of what is installed that is not told, and a
//! catalog that is stale close nothing. A package that nothing can be compared with is counted as such. It keeps its row, its history and when it was first seen for good, and
//! opens again when the advisory affects the place again.
//!
//! Who can reach it is not kept. A read works that out from the Routes of now ([`exposure`]).

mod exposure;
mod place;
mod report;

use std::collections::{BTreeMap, BTreeSet};

use chrono::{SecondsFormat, Utc};
use laravel::db::{Query, default_connection};
use orbit_extension::{Host, HostResult, Refusal};
use orbit_proto::advisories::{Catalog, CatalogState, FeedState, Record, Ruling, Subject, Verdict};
use serde::{Serialize, de::DeserializeOwned};
use serde_json::{Value, json};

use self::place::{Component, Part, Place, Scan};
pub(super) use self::report::{Findings, of_instance, of_project};
use super::{
    advisories::{self, Assessed},
    dependencies::Standing,
    insights,
};
use crate::SLUG;

pub(crate) use self::report::OfTools;

/// How often the places are looked at. While nothing changed that reads a few indexed rows and asks the node once.
pub(crate) const PERIOD: std::time::Duration = std::time::Duration::from_mins(1);
/// How many advisories one transaction writes. A node can have thousands, and the Hub writes for others in between.
const BATCH: usize = 200;

/// Matches each place whose observation or catalogs changed since it was matched.
pub(crate) async fn tick() -> HostResult<()> {
    let host = laravel::resolve::<dyn Host>()
        .await
        .map_err(database_error)?;
    let Some(node) = insights::node(&*host).await? else {
        return Ok(());
    };
    // Whoever holds it does the same.
    let _hold = match host.try_lock(SLUG, "advisory-findings") {
        Err(error) if error.code == "extension.busy" => return Ok(()),
        hold => hold?,
    };
    let catalogs = advisories::assess(&*host, &node, &[]).await?.catalogs;
    let mut failed = None;
    for (place, revision) in place::all(&*host).await? {
        if let Err(error) = follow(&*host, &node, &place, &revision, &catalogs).await {
            // The same node has the answer for every other place.
            if error.code == "dependencies.advisories_unavailable" {
                return Err(error);
            }
            tracing::warn!(
                code = error.code,
                "Could not match the advisories of a place"
            );
            failed = Some(error);
        }
    }
    failed.map_or(Ok(()), Err)
}

/// What is recorded of `project` is another inventory, whatever its commit.
pub(super) async fn changed(project: i64) -> HostResult<()> {
    sql("UPDATE task_advisory_places SET matched = NULL WHERE project_id = ?1")?
        .bind(project)
        .statement()
        .await
        .map_err(database_error)?;
    Ok(())
}

/// What a place was matched with. Another observation or another copy of a catalog makes another one.
fn key(place: &Place, revision: &str, catalogs: &[CatalogState]) -> HostResult<String> {
    let of = |state: &&CatalogState| {
        state.catalog == Catalog::KnownExploited || place.catalogs().contains(&state.catalog)
    };
    let catalogs = catalogs.iter().filter(of);
    let catalogs: Vec<_> = catalogs
        .map(|state| (state.catalog, state.state, &state.revision, &state.source))
        .collect();
    encode(&(revision, catalogs))
}

async fn follow(
    host: &dyn Host,
    node: &str,
    place: &Place,
    revision: &str,
    catalogs: &[CatalogState],
) -> HostResult<()> {
    if matched(place).await?.as_deref() == Some(&*key(place, revision, catalogs)?) {
        return Ok(());
    }
    let Some(scan) = place::scan(host, place).await? else {
        return Ok(());
    };
    let known = findings(place).await?;
    let question = Question::of(&scan.parts, &known);
    let assessed = advisories::assess(host, node, &question.subjects).await?;
    let key = key(place, revision, &assessed.catalogs)?;
    // The next tick looks at what came in meanwhile.
    let is_same = async || {
        let all = place::all(host).await?;
        let mut same = all.iter().filter(|(of, _)| of == place);
        Ok::<_, Refusal>(same.any(|(_, now)| now == revision))
    };
    if !is_same().await? {
        return Ok(());
    }
    record(place, &scan, &question, &assessed, &key).await
}

/// What is asked at a place: each version of a package once, of those that are there and of those that its open findings have. A record
/// that a finding has of a package is ruled on also if it does not affect that version: only that tells why it can be closed.
struct Question {
    subjects: Vec<Subject>,
    /// The place of each among them, by what it is without the IDs.
    places: BTreeMap<Subject, usize>,
}

impl Question {
    fn of(parts: &[Part], known: &[Finding]) -> Self {
        let open = known.iter().filter(|finding| finding.is_open);
        let open = open.flat_map(|finding| &finding.components);
        let mut ids: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
        for component in open.clone() {
            if let Some(package) = component.package() {
                let of = ids.entry(package).or_default();
                of.extend(component.advisories.keys().cloned());
            }
        }
        let parts = parts.iter().filter_map(|part| part.subject.clone());
        let all: BTreeSet<_> = parts.chain(open.filter_map(Component::asked)).collect();
        let subjects = all.iter().map(|subject| Subject {
            ids: ids
                .get(&place::package(subject))
                .cloned()
                .unwrap_or_default(),
            ..subject.clone()
        });
        Self {
            subjects: subjects.collect(),
            places: all.into_iter().zip(0..).collect(),
        }
    }

    fn place(&self, subject: &Subject) -> Option<usize> {
        self.places.get(subject).copied()
    }
}

/// A stored finding.
#[derive(Debug, Clone)]
struct Finding {
    id: i64,
    advisory: i64,
    components: Vec<Component>,
    is_open: bool,
    /// What it was last seen in, as [`Scan::evidence`] has it.
    observation: Value,
}

async fn findings(place: &Place) -> HostResult<Vec<Finding>> {
    let (project, instance, node) = place.columns();
    let rows = sql(
        "SELECT id, advisory_id, components, closed_at IS NULL, json_extract(evidence, '$.observation')
         FROM task_advisory_findings
         WHERE project_id IS ?1 AND instance_id IS ?2 AND node_id IS ?3 ORDER BY id",
    )?
    .bind(project)
    .bind(instance)
    .bind(node)
    .select()
    .await
    .map_err(database_error)?;
    rows.iter()
        .map(|row| {
            let components: String = row.try_get(2).map_err(database_error)?;
            let observation: String = row.try_get(4).map_err(database_error)?;
            Ok(Finding {
                observation: decode(&observation)?,
                id: row.try_get(0).map_err(database_error)?,
                advisory: row.try_get(1).map_err(database_error)?,
                components: decode(&components)?,
                is_open: row.try_get(3).map_err(database_error)?,
            })
        })
        .collect()
}

async fn matched(place: &Place) -> HostResult<Option<String>> {
    let (project, instance, node) = place.columns();
    let matched = sql("SELECT matched FROM task_advisory_places
         WHERE project_id IS ?1 AND instance_id IS ?2 AND node_id IS ?3")?
    .bind(project)
    .bind(instance)
    .bind(node)
    .scalar::<Option<String>>()
    .await
    .map_err(database_error)?;
    Ok(matched.flatten())
}

/// Writes what `assessed` says of the parts of `scan`. It can be cut off between two batches: each leaves findings that are right, and
/// the place counts as matched only after the last one.
async fn record(
    place: &Place,
    scan: &Scan,
    question: &Question,
    assessed: &Assessed,
    key: &str,
) -> HostResult<()> {
    let now = Utc::now().to_rfc3339_opts(SecondsFormat::Millis, true);
    let signal = state(assessed, Catalog::KnownExploited);
    let packages: Vec<_> = question.subjects.iter().map(place::package).collect();
    let mut facts: BTreeMap<(&str, &str), &Record> = BTreeMap::new();
    for ruling in &assessed.rulings {
        if let (Some(record), Some(package)) = (&ruling.record, packages.get(ruling.subject)) {
            facts.insert((ruling.id.as_str(), package.as_str()), record);
        }
    }
    let facts: Vec<_> = facts.into_iter().collect();
    for batch in facts.chunks(BATCH) {
        crate::tasks::transaction(async {
            for ((id, package), record) in batch {
                learn(id, package, record, signal, &now).await?;
            }
            Ok(())
        })
        .await?;
    }

    // Names that came together since have put findings together too, so they are read again.
    let known = findings(place).await?;
    let owners = owners(assessed).await?;
    let mut affected: BTreeMap<i64, Vec<Component>> = BTreeMap::new();
    let mut uncovered = Vec::new();
    for part in &scan.parts {
        let subject = part.subject.as_ref();
        let subject = subject.and_then(|subject| question.place(subject));
        let Some(subject) = subject.filter(|subject| assessed.comparable[*subject]) else {
            uncovered.push(part.component.tool_id);
            continue;
        };
        let mut of_part: BTreeMap<i64, Component> = BTreeMap::new();
        for ruling in rulings(assessed, subject) {
            if let (Verdict::Affected, Some(advisory)) = (ruling.verdict, owners.get(&ruling.id)) {
                let component = of_part
                    .entry(*advisory)
                    .or_insert_with(|| part.component.clone());
                let fixed = ruling.fixed_version.clone();
                component.advisories.insert(ruling.id.clone(), fixed);
            }
        }
        for (advisory, component) in of_part {
            affected.entry(advisory).or_default().push(component);
        }
    }
    let catalogs: BTreeMap<_, _> = assessed
        .catalogs
        .iter()
        .filter(|state| state.revision.is_some())
        .map(|state| (catalog_name(state.catalog), &state.revision))
        .collect();
    let evidence = encode(&json!({"observation": scan.evidence, "catalogs": catalogs}))?;
    let evidence = Evidence {
        place,
        now: &now,
        text: &evidence,
    };
    let mut steps = Vec::new();
    let mut seen_again = Vec::new();
    for finding in &known {
        let found = affected.remove(&finding.advisory).unwrap_or_default();
        if !finding.is_open && found.is_empty() {
            continue;
        }
        let is_seen = !found.is_empty();
        let step = settle(finding, found, scan, question, assessed);
        if is_seen && scan.standing == Standing::Confirmed {
            seen_again.push(finding.id);
        }
        steps.extend(step.map(|step| (finding.advisory, Some(finding), step)));
    }
    let new = affected.into_iter();
    steps.extend(new.map(|(advisory, components)| (advisory, None, Step::Open(components))));
    for batch in steps.chunks(BATCH) {
        crate::tasks::transaction(async {
            for (advisory, finding, step) in batch {
                evidence.take(*advisory, *finding, step).await?;
            }
            Ok(())
        })
        .await?;
    }
    // Also the catalog of a package that is gone has to say so.
    let asked: BTreeSet<_> = question.subjects.iter().map(|one| one.catalog).collect();
    let mut states = asked.into_iter().map(|catalog| state(assessed, catalog));
    let worst = states.find(|state| *state != FeedState::Current);
    let worst = worst.unwrap_or(FeedState::Current);
    crate::tasks::transaction(async {
        evidence.see(&seen_again).await?;
        evidence.end(key, worst, &uncovered).await
    })
    .await
}

fn state(assessed: &Assessed, catalog: Catalog) -> FeedState {
    let mut states = assessed.catalogs.iter();
    let state = states.find(|state| state.catalog == catalog);
    state.map_or(FeedState::Missing, |state| state.state)
}

/// The rulings on one subject. They come in the order of the subjects.
fn rulings(assessed: &Assessed, subject: usize) -> &[Ruling] {
    let all = &assessed.rulings;
    let start = all.partition_point(|ruling| ruling.subject < subject);
    let end = all.partition_point(|ruling| ruling.subject <= subject);
    &all[start..end]
}

/// The advisory that each ruled record is of, as far as it is known.
async fn owners(assessed: &Assessed) -> HostResult<BTreeMap<String, i64>> {
    let ids: BTreeSet<_> = assessed.rulings.iter().map(|ruling| &ruling.id).collect();
    let rows = sql(
        "SELECT name, advisory_id FROM task_advisory_names WHERE name IN (SELECT value FROM json_each(?1))",
    )?
    .bind(encode(&ids)?)
    .select()
    .await
    .map_err(database_error)?;
    rows.iter()
        .map(|row| Ok((row.try_get(0)?, row.try_get(1)?)))
        .collect::<laravel::Result<_>>()
        .map_err(database_error)
}

/// What becomes of a finding.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Step {
    Open(Vec<Component>),
    /// It was closed and is there again.
    Reopen(Vec<Component>),
    /// Its components are others, or known in another way.
    Change(Vec<Component>),
    Close(Reason),
}

/// Why a finding is closed. Where its components differ in that, the first one of these counts.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Reason {
    Withdrawn,
    /// The catalog no longer has the advisory for the package.
    Unlisted,
    /// The installed or locked version is another one, which is not affected.
    Updated,
    /// The package is gone.
    Removed,
    /// The advisory no longer names the version.
    Revised,
}

impl Reason {
    fn name(self) -> &'static str {
        match self {
            Self::Withdrawn => "withdrawn",
            Self::Unlisted => "unlisted",
            Self::Updated => "updated",
            Self::Removed => "removed",
            Self::Revised => "revised",
        }
    }
}

/// What becomes of `finding` now that `found` of its components are affected. Each other one that it has stays, as unverified and with
/// the observation that saw it, until something proves that it is not affected any more. So does one that was installed where only a
/// lockfile names that version now: that is another observation, and not of the installation.
fn settle(
    finding: &Finding,
    mut found: Vec<Component>,
    scan: &Scan,
    question: &Question,
    assessed: &Assessed,
) -> Option<Step> {
    if !finding.is_open {
        return (!found.is_empty()).then_some(Step::Reopen(found));
    }
    let mut reasons = BTreeSet::new();
    for before in &finding.components {
        let is_told = scan.standing == Standing::Confirmed && scan.covers(before);
        let replaces = |one: &Component| {
            let mut manifests = before.manifests.iter();
            one.is(before)
                && one.version == before.version
                && (is_told || manifests.all(|path| one.manifests.contains(path)))
        };
        if found.iter().any(replaces) {
            continue;
        }
        match proof(before, scan, question, assessed) {
            Some(reason) => {
                reasons.insert(reason);
            }
            None => found.push(Component {
                unverified: true,
                observation: before
                    .observation
                    .clone()
                    .or_else(|| Some(finding.observation.clone())),
                ..before.clone()
            }),
        }
    }
    if let Some(reason) = reasons.first().filter(|_| found.is_empty()) {
        return Some(Step::Close(*reason));
    }
    (found != finding.components).then_some(Step::Change(found))
}

/// What proves that `component` is not affected any more by what a finding has of it. `None` without a proof. Either the advisory no
/// longer says so of that very version, or the version is gone and an observation that would have it does not.
fn proof(
    component: &Component,
    scan: &Scan,
    question: &Question,
    assessed: &Assessed,
) -> Option<Reason> {
    // An observation that may be of something else than what is there proves nothing, and neither does a catalog that may lack something.
    let subject = component.asked()?;
    if scan.standing != Standing::Confirmed
        || state(assessed, subject.catalog) != FeedState::Current
    {
        return None;
    }
    let verdicts = |subject: &Subject| {
        let rulings = rulings(assessed, question.place(subject)?);
        let ids = component.advisories.keys();
        let verdicts = ids.map(|id| {
            let ruling = rulings.iter().find(|ruling| ruling.id == *id)?;
            Some(ruling.verdict)
        });
        verdicts.collect::<Option<Vec<_>>>()
    };
    let over = verdicts(&subject)?
        .into_iter()
        .map(|verdict| match verdict {
            Verdict::Withdrawn => Some(Reason::Withdrawn),
            Verdict::Unlisted => Some(Reason::Unlisted),
            Verdict::NotAffected => Some(Reason::Revised),
            Verdict::Affected | Verdict::Unknown => None,
        });
    if let Some(reasons) = over.collect::<Option<BTreeSet<_>>>() {
        return reasons.first().copied();
    }
    let parts = scan.parts.iter();
    let now: Vec<_> = parts.filter(|part| part.component.is(component)).collect();
    let is_there = |part: &&Part| part.component.version == component.version;
    if now.iter().any(is_there) || !scan.covers(component) {
        return None;
    }
    // Another version that is there has to be known. If it is affected, it is a component of its own in the same finding.
    for part in &now {
        if verdicts(part.subject.as_ref()?)?.contains(&Verdict::Unknown) {
            return None;
        }
    }
    Some(if now.is_empty() {
        Reason::Removed
    } else {
        Reason::Updated
    })
}

/// What the writes of one match have in common.
struct Evidence<'a> {
    place: &'a Place,
    now: &'a str,
    text: &'a str,
}

impl Evidence<'_> {
    async fn take(&self, advisory: i64, known: Option<&Finding>, step: &Step) -> HostResult<()> {
        let (closed, components) = match step {
            Step::Open(components) => {
                let (project, instance, node) = self.place.columns();
                return sql(
                    "INSERT INTO task_advisory_findings
                        (advisory_id, project_id, instance_id, node_id, components, evidence, first_seen_at, last_seen_at)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?7)",
                )?
                .bind(advisory)
                .bind(project)
                .bind(instance)
                .bind(node)
                .bind(encode(components)?)
                .bind(self.text)
                .bind(self.now)
                .statement()
                .await
                .map(drop)
                .map_err(database_error);
            }
            Step::Reopen(components) | Step::Change(components) => (None, Some(components)),
            Step::Close(reason) => (Some(reason.name()), None),
        };
        let Some(finding) = known else { return Ok(()) };
        sql(
            "UPDATE task_advisory_findings
             SET components = coalesce(?2, components), evidence = coalesce(?3, evidence), closed_reason = ?4, closed_at = iif(?4 IS NULL, NULL, ?5)
             WHERE id = ?1",
        )?
        .bind(finding.id)
        .bind(components.map(encode).transpose()?)
        // That a component is not known any more is no evidence. Where it was seen again, [`Self::see`] says what that is from.
        .bind((!matches!(step, Step::Change(_))).then_some(self.text))
        .bind(closed)
        .bind(self.now)
        .statement()
        .await
        .map_err(database_error)?;
        let versions = |components: &[Component]| {
            let all: BTreeSet<_> = components
                .iter()
                .map(|one| (one.name.clone(), one.version.clone()))
                .collect();
            let named = all.into_iter();
            let named = named.map(|(name, version)| json!({"name": name, "version": version}));
            named.collect::<Vec<_>>()
        };
        let (kind, before, after) = match step {
            Step::Close(reason) => ("closed", Value::Null, json!(reason.name())),
            Step::Reopen(components) => ("reopened", Value::Null, versions(components).into()),
            Step::Open(components) | Step::Change(components) => {
                let (before, after) = (versions(&finding.components), versions(components));
                // That it is unverified is how it is now, and no change of what is there.
                if before == after {
                    return Ok(());
                }
                ("components", before.into(), after.into())
            }
        };
        let change = Change {
            advisory,
            finding: Some(finding.id),
            of: None,
            kind,
            before,
            after,
        };
        change.write(self.now).await
    }

    /// The findings that a confirmed observation has seen once more.
    async fn see(&self, findings: &[i64]) -> HostResult<()> {
        sql(
            "UPDATE task_advisory_findings SET last_seen_at = ?2, evidence = ?3
             WHERE id IN (SELECT value FROM json_each(?1))",
        )?
        .bind(encode(&findings)?)
        .bind(self.now)
        .bind(self.text)
        .statement()
        .await
        .map_err(database_error)?;
        Ok(())
    }

    /// The place counts as matched with `key` from here on, in catalogs of which the worst is `state`. `uncovered` has an entry for each
    /// package that nothing can be compared with: its Tool, if it is one.
    async fn end(&self, key: &str, state: FeedState, uncovered: &[Option<i64>]) -> HostResult<()> {
        let (project, instance, node) = self.place.columns();
        sql(
            "INSERT OR REPLACE INTO task_advisory_places (project_id, instance_id, node_id, matched, matched_at, is_current, uncovered)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
        )?
        .bind(project)
        .bind(instance)
        .bind(node)
        .bind(key)
        .bind(self.now)
        .bind(state == FeedState::Current)
        .bind(encode(&uncovered)?)
        .statement()
        .await
        .map_err(database_error)?;
        Ok(())
    }
}

/// One thing that became another.
struct Change<'a> {
    advisory: i64,
    finding: Option<i64>,
    /// The record and the package that it says something else of.
    of: Option<(&'a str, &'a str)>,
    kind: &'a str,
    before: Value,
    after: Value,
}

impl Change<'_> {
    async fn write(self, now: &str) -> HostResult<()> {
        let text = |value: &Value| (!value.is_null()).then(|| value.to_string());
        sql(
            "INSERT INTO task_advisory_changes (advisory_id, finding_id, record, package, at, kind, before, after)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
        )?
        .bind(self.advisory)
        .bind(self.finding)
        .bind(self.of.map(|(record, _)| record))
        .bind(self.of.map(|(_, package)| package))
        .bind(now)
        .bind(self.kind)
        .bind(text(&self.before))
        .bind(text(&self.after))
        .statement()
        .await
        .map_err(database_error)?;
        Ok(())
    }
}

/// Takes in what the record `id` says of `package`, and what of that is new. While the `signal` of what is exploited
/// is missing, what was known of that before stays.
async fn learn(
    id: &str,
    package: &str,
    record: &Record,
    signal: FeedState,
    now: &str,
) -> HostResult<()> {
    let advisory = identify(id, record, now).await?;
    let before = sql("SELECT facts FROM task_advisory_records WHERE record = ?1 AND package = ?2")?
        .bind(id)
        .bind(package)
        .scalar::<String>()
        .await
        .map_err(database_error)?;
    let before: Option<Record> = before.as_deref().map(decode).transpose()?;
    let mut record = record.clone();
    if let Some(before) = &before {
        if signal == FeedState::Missing {
            record.known_exploited.clone_from(&before.known_exploited);
        }
        keep_unsaid(&mut record, before);
        if *before == record {
            return Ok(());
        }
        let affected = |one: &Record| json!([one.affected_ranges, one.affected_versions]);
        for (kind, old, new) in [
            ("severity", json!(before.severity), json!(record.severity)),
            (
                "fixed_versions",
                json!(before.fixed_versions),
                json!(record.fixed_versions),
            ),
            ("affected", affected(before), affected(&record)),
            (
                "withdrawn",
                json!(before.withdrawn_at),
                json!(record.withdrawn_at),
            ),
            ("aliases", json!(before.aliases), json!(record.aliases)),
            (
                "known_exploited",
                json!(before.known_exploited),
                json!(record.known_exploited),
            ),
        ] {
            if old != new {
                let change = Change {
                    advisory,
                    finding: None,
                    of: Some((id, package)),
                    kind,
                    before: old,
                    after: new,
                };
                change.write(now).await?;
            }
        }
    }
    sql(
        "INSERT INTO task_advisory_records (record, package, advisory_id, facts) VALUES (?1, ?2, ?3, ?4)
         ON CONFLICT (record, package) DO UPDATE SET advisory_id = excluded.advisory_id, facts = excluded.facts",
    )?
    .bind(id)
    .bind(package)
    .bind(advisory)
    .bind(encode(&record)?)
    .statement()
    .await
    .map_err(database_error)?;
    Ok(())
}

/// Has `record` say what it leaves out as `before` did. A date does not change because it is not repeated. A withdrawal can have nothing
/// but its ID and dates, and everything else that the advisory said stays what it said.
fn keep_unsaid(record: &mut Record, before: &Record) {
    record.published_at = record.published_at.or(before.published_at);
    record.modified_at = record.modified_at.or(before.modified_at);
    let is_sparse = record.withdrawn_at.is_some()
        && record.affected_ranges.is_empty()
        && record.affected_versions.is_empty();
    if !is_sparse {
        return;
    }
    record.affected_ranges.clone_from(&before.affected_ranges);
    record
        .affected_versions
        .clone_from(&before.affected_versions);
    record.fixed_versions.clone_from(&before.fixed_versions);
    if record.severity.is_none() {
        record.severity.clone_from(&before.severity);
    }
    if record.aliases.is_empty() {
        record.aliases.clone_from(&before.aliases);
    }
    if record.upstream.is_empty() {
        record.upstream.clone_from(&before.upstream);
    }
    // That is looked up by those names.
    if record.known_exploited.is_none() {
        record.known_exploited.clone_from(&before.known_exploited);
    }
}

/// The advisory that `record` is of. Its ID and explicit aliases name one and the same, so those that had another one until now are put
/// together. They stay so if an alias is taken back: a finding then still has each record apart.
async fn identify(id: &str, record: &Record, now: &str) -> HostResult<i64> {
    let names: BTreeSet<&str> = record
        .aliases
        .iter()
        .map(String::as_str)
        .chain([id])
        .collect();
    let names = encode(&names)?;
    let rows = sql(
        "SELECT name, advisory_id FROM task_advisory_names WHERE name IN (SELECT value FROM json_each(?1))",
    )?
    .bind(&names)
    .select()
    .await
    .map_err(database_error)?;
    let known: BTreeSet<i64> = rows
        .iter()
        .map(|row| row.try_get(1))
        .collect::<laravel::Result<_>>()
        .map_err(database_error)?;
    // The oldest stays.
    let advisory = match known.first() {
        Some(advisory) => *advisory,
        None => sql("INSERT INTO task_advisories (created_at) VALUES (?1) RETURNING id")?
            .bind(now)
            .scalar::<i64>()
            .await
            .map_err(database_error)?
            .ok_or_else(|| database_error(()))?,
    };
    for other in known.iter().skip(1) {
        unite(advisory, *other, now).await?;
    }
    if rows.len() < record.aliases.len() + usize::from(!record.aliases.contains(id)) {
        sql(
            "INSERT OR IGNORE INTO task_advisory_names (name, advisory_id)
             SELECT value, ?2 FROM json_each(?1)",
        )?
        .bind(&names)
        .bind(advisory)
        .statement()
        .await
        .map_err(database_error)?;
    }
    Ok(advisory)
}

/// Puts all that is known of advisory `other` under `advisory`. A place that had a finding of each keeps the components and the
/// history of both in one, which is as old as the older one.
async fn unite(advisory: i64, other: i64, now: &str) -> HostResult<()> {
    let twins = sql(
        "SELECT a.id, b.id, a.components, b.components, a.closed_at IS NULL, b.closed_at IS NULL
         FROM task_advisory_findings a JOIN task_advisory_findings b
           ON a.project_id IS b.project_id AND a.instance_id IS b.instance_id AND a.node_id IS b.node_id
         WHERE a.advisory_id = ?1 AND b.advisory_id = ?2",
    )?
    .bind(advisory)
    .bind(other)
    .select()
    .await
    .map_err(database_error)?;
    for twin in twins {
        let of = |column: usize| twin.try_get::<String>(column).map_err(database_error);
        let is_open = |column: usize| twin.try_get::<bool>(column).map_err(database_error);
        let (kept, gone): (i64, i64) = (
            twin.try_get(0).map_err(database_error)?,
            twin.try_get(1).map_err(database_error)?,
        );
        let (ours, theirs): (Vec<Component>, Vec<Component>) = (decode(&of(2)?)?, decode(&of(3)?)?);
        // What a closed one was about is over, unless both are.
        let components = match (is_open(4)?, is_open(5)?) {
            (true, false) => ours,
            (false, true) => theirs,
            _ => together(ours, theirs),
        };
        sql(
            "UPDATE task_advisory_findings AS a SET
                components = ?3,
                first_seen_at = min(a.first_seen_at, b.first_seen_at),
                last_seen_at = max(a.last_seen_at, b.last_seen_at),
                evidence = iif(b.last_seen_at > a.last_seen_at, b.evidence, a.evidence),
                closed_reason = iif(a.closed_at IS NULL OR b.closed_at IS NULL, NULL, iif(b.closed_at > a.closed_at, b.closed_reason, a.closed_reason)),
                closed_at = iif(a.closed_at IS NULL OR b.closed_at IS NULL, NULL, max(a.closed_at, b.closed_at))
             FROM task_advisory_findings b WHERE a.id = ?1 AND b.id = ?2",
        )?
        .bind(kept)
        .bind(gone)
        .bind(encode(&components)?)
        .statement()
        .await
        .map_err(database_error)?;
        for statement in [
            "UPDATE task_advisory_changes SET finding_id = ?1 WHERE finding_id = ?2",
            "DELETE FROM task_advisory_findings WHERE id = ?2 AND id <> ?1",
        ] {
            sql(statement)?
                .bind(kept)
                .bind(gone)
                .statement()
                .await
                .map_err(database_error)?;
        }
    }
    let names =
        sql("SELECT json_group_array(name) FROM task_advisory_names WHERE advisory_id = ?1")?
            .bind(other)
            .scalar::<String>()
            .await
            .map_err(database_error)?;
    for statement in [
        "UPDATE task_advisory_names SET advisory_id = ?1 WHERE advisory_id = ?2",
        "UPDATE task_advisory_records SET advisory_id = ?1 WHERE advisory_id = ?2",
        "UPDATE task_advisory_findings SET advisory_id = ?1 WHERE advisory_id = ?2",
        "UPDATE task_advisory_changes SET advisory_id = ?1 WHERE advisory_id = ?2",
        "DELETE FROM task_advisories WHERE id = ?2 AND id <> ?1",
    ] {
        sql(statement)?
            .bind(advisory)
            .bind(other)
            .statement()
            .await
            .map_err(database_error)?;
    }
    let change = Change {
        advisory,
        finding: None,
        of: None,
        kind: "united",
        before: Value::Null,
        after: names
            .as_deref()
            .map(decode)
            .transpose()?
            .unwrap_or_default(),
    };
    change.write(now).await
}

/// The components of two findings at one place, each once with the records of both. What was installed and what only a lockfile names
/// stay apart.
fn together(mut ours: Vec<Component>, theirs: Vec<Component>) -> Vec<Component> {
    for their in theirs {
        let same = |one: &&mut Component| {
            one.is(&their) && one.version == their.version && one.manifests == their.manifests
        };
        match ours.iter_mut().find(same) {
            Some(our) => {
                our.unverified &= their.unverified;
                if !our.unverified {
                    our.observation = None;
                }
                our.advisories.extend(their.advisories);
            }
            None => ours.push(their),
        }
    }
    ours
}

fn catalog_name(catalog: Catalog) -> String {
    match json!(catalog) {
        Value::String(name) => name,
        _ => String::new(),
    }
}

fn sql(statement: &'static str) -> HostResult<Query<'static>> {
    Ok(default_connection()
        .map_err(database_error)?
        .query(statement))
}

fn encode(value: &impl Serialize) -> HostResult<String> {
    serde_json::to_string(value).map_err(database_error)
}

fn decode<T: DeserializeOwned>(text: &str) -> HostResult<T> {
    serde_json::from_str(text).map_err(database_error)
}

fn database_error(_: impl Sized) -> Refusal {
    Refusal::new(500, "internal", "Could not access the advisory findings.")
}

#[cfg(test)]
mod tests;
