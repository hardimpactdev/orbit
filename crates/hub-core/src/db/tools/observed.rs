//! What the nodes' Tool Managers say is installed, kept on the `tools` record of each node, manager and package. It never
//! touches what Orbit wants there: a package that was only seen has `managed = 0`, and no function of [`super`] that
//! management uses returns it. Installing or adopting it makes the same record a Tool ([`super::insert`]).

use std::collections::{BTreeMap, BTreeSet};

use chrono::{DateTime, Utc};
use orbit_extension::ObservedPackage;
use orbit_proto::packages::{Installed, unpack};
use orbit_proto::rpc::{ManagerScan, ScanState};
use orbit_proto::state::ToolUpdateState;
use serde::Serialize;
use serde_json::{Value, json};

use super::is_orbit_or_agent_manager;
use crate::db::{self, Result, sql, ts};
use crate::realtime::{self, Record};

#[derive(Debug, Clone, PartialEq)]
struct Seen {
    display_name: Option<String>,
    installed: Vec<Installed>,
}

/// The packages of each manager that a scan read completely, by manager and package.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Packages {
    complete: BTreeMap<String, BTreeMap<String, Seen>>,
    /// Managers that are on the node and could not be read or did not arrive whole.
    incomplete: BTreeSet<String>,
}

/// One version that a scan found and the scan before it did not, or the other way around.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Change {
    pub manager: String,
    pub package: String,
    pub architecture: Option<String>,
    pub old_version: Option<String>,
    pub new_version: Option<String>,
}

impl Packages {
    /// Reads `scans`. Of a manager whose answer is cut off or not understood nothing is known, which is not the same as no
    /// packages: it becomes [`ScanState::Incomplete`] in `scans` too.
    pub fn read(scans: &mut [ManagerScan]) -> Self {
        let mut out = Self::default();
        for scan in scans.iter_mut() {
            if scan.scan_state == ScanState::Complete {
                match read_one(scan) {
                    Ok(lists) => out.complete.extend(lists),
                    Err(error) => {
                        tracing::warn!(manager = %scan.manager, error, "a package scan did not arrive whole");
                        scan.fail();
                    }
                }
            }
            if scan.scan_state == ScanState::Incomplete {
                out.incomplete.insert(scan.manager.clone());
            }
        }
        out
    }

    /// The managers whose changes since `before` are unknown: one of the two scans did not read them whole.
    pub fn unverified_since(&self, before: &Self) -> Vec<String> {
        let known = |one: &Self| one.complete.keys().cloned().collect::<BTreeSet<_>>();
        let (before_known, now_known) = (known(before), known(self));
        let mut out: BTreeSet<String> = before_known
            .symmetric_difference(&now_known)
            .cloned()
            .collect();
        out.extend(before.incomplete.iter().chain(&self.incomplete).cloned());
        out.into_iter().collect()
    }

    /// What changed since `before`, for the managers both scans read.
    pub fn changes_since(&self, before: &Self) -> Vec<Change> {
        let mut out = Vec::new();
        for (manager, after) in &self.complete {
            let Some(before) = before.complete.get(manager) else {
                continue;
            };
            let names: BTreeSet<&String> = before.keys().chain(after.keys()).collect();
            for package in names {
                let (old, new) = (before.get(package), after.get(package));
                // Where a read does not name every architecture, only the versions compare.
                let apart = [old, new]
                    .into_iter()
                    .flatten()
                    .all(|seen| seen.installed.iter().all(|one| one.architecture.is_some()));
                let (old, new) = (versions(old, apart), versions(new, apart));
                let architectures: BTreeSet<_> = old.keys().chain(new.keys()).copied().collect();
                for architecture in architectures {
                    let none = BTreeSet::new();
                    let old = old.get(&architecture).unwrap_or(&none);
                    let new = new.get(&architecture).unwrap_or(&none);
                    let mut gone = old.difference(new);
                    let mut came = new.difference(old);
                    loop {
                        let (old, new) = (gone.next(), came.next());
                        if old.is_none() && new.is_none() {
                            break;
                        }
                        out.push(Change {
                            manager: manager.clone(),
                            package: package.clone(),
                            architecture: architecture.map(str::to_owned),
                            old_version: old.map(|version| (*version).to_owned()),
                            new_version: new.map(|version| (*version).to_owned()),
                        });
                    }
                }
            }
        }
        out
    }
}

/// The package lists of `manager`'s answer. On Linux, Homebrew's formulae and casks are in one answer.
fn lists(manager: &str) -> Vec<(&'static str, &str)> {
    if manager == "brew" {
        vec![
            ("packages", "brew"),
            ("formulae", "brew"),
            ("casks", "brew-cask"),
        ]
    } else {
        vec![("packages", manager)]
    }
}

fn versions(seen: Option<&Seen>, apart: bool) -> BTreeMap<Option<&str>, BTreeSet<&str>> {
    let mut out: BTreeMap<_, BTreeSet<_>> = BTreeMap::new();
    for one in seen.into_iter().flat_map(|seen| &seen.installed) {
        out.entry(one.architecture.as_deref().filter(|_| apart))
            .or_default()
            .insert(one.version.as_str());
    }
    out
}

/// The package lists of one complete scan, by manager.
fn read_one(
    scan: &mut ManagerScan,
) -> std::result::Result<BTreeMap<String, BTreeMap<String, Seen>>, &'static str> {
    unpack(&mut scan.facts)?;
    let release = scan.facts.get("release").and_then(Value::as_str);
    let mut out = BTreeMap::new();
    for (list, manager) in lists(&scan.manager) {
        if manager == "release" || is_orbit_or_agent_manager(manager) {
            return Ok(BTreeMap::new());
        }
        if let Some(rows) = scan.facts.get(list) {
            let packages = rows
                .as_array()
                .and_then(|rows| rows.iter().map(|row| seen(row, release)).collect())
                .ok_or("a package is unreadable")?;
            out.insert(manager.to_owned(), packages);
        }
    }
    if out.is_empty() {
        return Err("it lists no packages");
    }
    Ok(out)
}

/// One row of a package list. An agent from before the evidence names versions only, and the rest stays unknown.
fn seen(row: &Value, release: Option<&str>) -> Option<(String, Seen)> {
    let name = row.get("name")?.as_str().filter(|name| !name.is_empty())?;
    let bare = |version: &Value| {
        Some(Installed {
            version: version.as_str()?.to_owned(),
            ..Installed::default()
        })
    };
    let mut installed: Vec<Installed> = match (row.get("installed"), row.get("versions")) {
        (Some(installed), _) => serde_json::from_value(installed.clone()).ok()?,
        (None, Some(versions)) => versions
            .as_array()?
            .iter()
            .map(bare)
            .collect::<Option<_>>()?,
        (None, None) => vec![bare(row.get("version")?)?],
    };
    if installed.is_empty() {
        return None;
    }
    for one in &mut installed {
        if one.release.is_none() {
            one.release = release.map(str::to_owned);
        }
    }
    let display_name = row
        .get("display_name")
        .and_then(Value::as_str)
        .map(str::to_owned);
    Some((
        name.to_owned(),
        Seen {
            display_name,
            installed,
        },
    ))
}

/// Keeps what `scans` found on `node`, asked at `at`, and returns it. Each `installed` in `scans` becomes what is kept.
///
/// A manager that the scan did not read whole keeps its evidence with its age, and so does a candidate that could not be checked
/// again. A package that is gone loses its record, or as a Tool keeps an observation with no installed version.
///
/// # Errors
/// The database could not be read or written.
pub async fn record_scan(
    node: &str,
    scans: &mut [ManagerScan],
    at: DateTime<Utc>,
) -> Result<Packages> {
    let mut packages = Packages::read(scans);
    db::transaction(async |_| {
        for (manager, seen) in &mut packages.complete {
            let stored = stored(node, manager).await?;
            for (package, seen) in seen.iter_mut() {
                if let Some(before) = stored.get(package) {
                    keep_unchecked(&before.installed, &mut seen.installed);
                }
            }
            save(node, manager, seen.iter(), at).await?;
            forget_absent(node, manager, seen.keys(), at).await?;
            if manager == "apt" {
                offer_updates(node, manager).await?;
            }
        }
        Ok(())
    })
    .await?;
    for scan in scans {
        for (list, manager) in lists(&scan.manager) {
            let Some(seen) = packages.complete.get(manager) else {
                continue;
            };
            for row in scan
                .facts
                .get_mut(list)
                .and_then(Value::as_array_mut)
                .into_iter()
                .flatten()
            {
                if let Some(seen) = row["name"].as_str().and_then(|name| seen.get(name)) {
                    row["installed"] = json!(seen.installed);
                }
            }
        }
    }
    Ok(packages)
}

/// Keeps what a Mac's state report says of `manager`'s packages: `versions` has every installed version of each, the one in
/// use first. The report has no more than that and the last check, so a version that is still there keeps its evidence, and
/// a package of which nothing changed keeps its age.
pub(super) async fn record_versions(
    node: &str,
    manager: &str,
    versions: &BTreeMap<String, Vec<String>>,
    names: Option<&BTreeMap<String, String>>,
    checks: Option<(&BTreeMap<String, ToolUpdateState>, DateTime<Utc>)>,
    at: DateTime<Utc>,
) -> Result<()> {
    let stored = stored(node, manager).await?;
    let mut changed = BTreeMap::new();
    for (package, versions) in versions {
        let before = stored
            .get(package)
            .map_or(&[][..], |seen| seen.installed.as_slice());
        let mut installed: Vec<Installed> = versions
            .iter()
            .enumerate()
            .map(|(index, version)| {
                let known = before.iter().find(|one| one.version == *version).cloned();
                Installed {
                    version: version.clone(),
                    inactive: index > 0,
                    candidate: None,
                    ..known.unwrap_or_default()
                }
            })
            .collect();
        let Some(used) = installed.first_mut() else {
            continue;
        };
        used.candidate = checks
            .and_then(|(updates, at)| updates.get(package)?.candidate(&used.version, at))
            .map(Some);
        keep_unchecked(before, &mut installed);
        if before != installed {
            let display_name = names.and_then(|names| names.get(package)).cloned();
            changed.insert(
                package.clone(),
                Seen {
                    display_name,
                    installed,
                },
            );
        }
    }
    if !changed.is_empty() {
        save(node, manager, changed.iter(), at).await?;
    }
    if stored
        .iter()
        .any(|(package, seen)| !seen.installed.is_empty() && !versions.contains_key(package))
    {
        forget_absent(node, manager, versions.keys(), at).await?;
    }
    Ok(())
}

/// A package that no check answered for keeps what the last one said, with its age, unless it moved past that. An answer,
/// also that nothing is offered, always replaces the one before.
fn keep_unchecked(before: &[Installed], now: &mut [Installed]) {
    for one in now
        .iter_mut()
        .filter(|one| one.candidate.is_none() && !one.inactive)
    {
        let same = |old: &&Installed| {
            !old.inactive
                && (old.architecture == one.architecture
                    || old.architecture.is_none()
                    || one.architecture.is_none())
        };
        let Some(old) = before.iter().find(same) else {
            continue;
        };
        let holds = old.version == one.version
            || matches!(&old.candidate, Some(Some(offer)) if offer.version == one.version);
        if holds {
            one.candidate.clone_from(&old.candidate);
        }
        // apt names the archives of an installed version in the same answer.
        if old.version == one.version && one.provenance.is_empty() {
            one.provenance.clone_from(&old.provenance);
        }
    }
}

/// Each node whose managers told of their packages, by its identity, with a text that changes whenever that does.
///
/// # Errors
/// The database could not be read.
pub async fn revisions() -> Result<Vec<(String, String)>> {
    let rows = sql(
        "SELECT node, max(observed_at) || ' ' || count(*) FROM tools WHERE observation IS NOT NULL GROUP BY node",
    )?;
    let rows = rows.select().await?;
    rows.iter()
        .map(|row| Ok((row.try_get(0)?, row.try_get(1)?)))
        .collect()
}

/// What is observed of every package on the node with the identity `node`, or of the one whose record is `id`.
///
/// # Errors
/// The database could not be read.
pub async fn packages(node: Option<&str>, id: Option<i64>) -> Result<Vec<ObservedPackage>> {
    let rows = sql(
        "SELECT id, node, manager, package, observed_at, observation FROM tools
         WHERE observation IS NOT NULL AND observed_at IS NOT NULL
           AND (?1 IS NULL OR node = ?1) AND (?2 IS NULL OR id = ?2)
         ORDER BY id",
    )?
    .bind(node)
    .bind(id)
    .select()
    .await?;
    rows.iter()
        .map(|row| {
            Ok(ObservedPackage {
                tool_id: row.try_get(0)?,
                node_id: row.try_get(1)?,
                manager: row.try_get(2)?,
                name: row.try_get(3)?,
                observed_at: db::time(row, 4)?,
                installed: db::json(row, 5)?,
            })
        })
        .collect()
}

async fn stored(node: &str, manager: &str) -> Result<BTreeMap<String, Seen>> {
    let rows = sql(
        "SELECT package, observation FROM tools
         WHERE node = (SELECT id FROM nodes WHERE name = ?1) AND manager = ?2 AND observation IS NOT NULL",
    )?
    .bind(node)
    .bind(manager)
    .select()
    .await?;
    rows.iter()
        .map(|row| {
            let installed = db::json(row, 1)?;
            Ok((
                row.try_get(0)?,
                Seen {
                    display_name: None,
                    installed,
                },
            ))
        })
        .collect()
}

/// Writes the evidence of `seen`, unless a later read already did. A Tool keeps everything else it has.
async fn save(
    node: &str,
    manager: &str,
    seen: impl Iterator<Item = (&String, &Seen)>,
    at: DateTime<Utc>,
) -> Result<()> {
    let rows: Vec<Value> = seen
        .map(|(package, seen)| {
            let offer = offer(&seen.installed).unwrap_or_default();
            json!({
                "package": package,
                "display_name": seen.display_name,
                "version": seen.installed[0].version,
                "available": offer.version,
                "checked_at": offer.checked_at.map(ts),
                "installed": seen.installed,
            })
        })
        .collect();
    sql(
        "INSERT INTO tools (node, manager, package, display_name, status, failed_operation, installed_version,
             available_version, updates_checked_at, owned, managed, observed_at, observation, created_at, updated_at)
         SELECT n.id, ?2, r.value ->> '$.package', r.value ->> '$.display_name', 'observed', 'remove',
             r.value ->> '$.version', r.value ->> '$.available', r.value ->> '$.checked_at', 0, 0, ?4,
             r.value -> '$.installed', ?4, ?4
         FROM nodes n, json_each(?3) r WHERE n.name = ?1
         ON CONFLICT (node, manager, package) DO UPDATE SET
             observed_at = excluded.observed_at,
             observation = excluded.observation,
             display_name = iif(managed, display_name, excluded.display_name),
             installed_version = iif(managed, installed_version, excluded.installed_version),
             available_version = iif(managed, available_version, excluded.available_version),
             updates_checked_at = iif(managed, updates_checked_at, excluded.updates_checked_at),
             updated_at = iif(managed, updated_at, excluded.updated_at)
         WHERE observed_at IS NULL OR observed_at <= excluded.observed_at",
    )?
    .bind(node)
    .bind(manager)
    .bind(json!(rows).to_string())
    .bind(ts(at))
    .statement()
    .await?;
    Ok(())
}

/// Takes back the evidence of the packages that a complete list no longer has.
async fn forget_absent(
    node: &str,
    manager: &str,
    present: impl Iterator<Item = &String>,
    at: DateTime<Utc>,
) -> Result<()> {
    let present = json!(present.collect::<Vec<_>>()).to_string();
    for statement in [
        "DELETE FROM tools
         WHERE node = (SELECT id FROM nodes WHERE name = ?1) AND manager = ?2 AND managed = 0 AND observed_at <= ?4
           AND package NOT IN (SELECT value FROM json_each(?3))",
        "UPDATE tools SET observation = '[]', observed_at = ?4
         WHERE node = (SELECT id FROM nodes WHERE name = ?1) AND manager = ?2 AND managed = 1
           AND (observed_at IS NULL OR observed_at <= ?4)
           AND package NOT IN (SELECT value FROM json_each(?3))",
    ] {
        sql(statement)?
            .bind(node)
            .bind(manager)
            .bind(&present)
            .bind(ts(at))
            .statement()
            .await?;
    }
    Ok(())
}

/// What a record shows of its package's updates: one version, and when that very offer was checked.
#[derive(Debug, Default, PartialEq)]
struct Offer<'a> {
    version: Option<&'a str>,
    checked_at: Option<DateTime<Utc>>,
}

/// The offer of the versions in use, in whatever order they come: the first by architecture that has another version, or
/// else that there is none, which is as old as the oldest check behind it. Nothing when no check answered for any of them.
fn offer(installed: &[Installed]) -> Option<Offer<'_>> {
    let used = || installed.iter().filter(|one| !one.inactive);
    let newer = used()
        .filter_map(|one| {
            let offer = one.candidate.as_ref()?.as_ref()?;
            (offer.version != one.version).then_some((&one.architecture, &one.version, offer))
        })
        .min_by_key(|(architecture, version, _)| (*architecture, *version));
    if let Some((_, _, offer)) = newer {
        return Some(Offer {
            version: Some(&offer.version),
            checked_at: offer.checked_at,
        });
    }
    if used().all(|one| one.candidate.is_none()) {
        return None;
    }
    let times: Option<Vec<DateTime<Utc>>> = used()
        .map(|one| one.candidate.as_ref()?.as_ref()?.checked_at)
        .collect();
    Some(Offer {
        version: None,
        checked_at: times.and_then(|times| times.into_iter().min()),
    })
}

/// Shows what was observed as `available_version` on the Tools of `manager` that nothing is writing now, also where the last
/// write failed. It changes no version, intent or status. An answer about another version than the Tool's makes no offer for
/// it, and the last offer goes: the manager no longer makes that one.
async fn offer_updates(node: &str, manager: &str) -> Result<()> {
    for tool in super::list(node).await?.iter().filter(|tool| {
        tool.manager == manager
            && tool.owned
            && matches!(tool.status.as_str(), "installed" | "failed")
    }) {
        let installed = tool
            .observation
            .as_ref()
            .map_or(&[][..], |seen| seen.installed.as_slice());
        let about = installed
            .iter()
            .any(|one| !one.inactive && Some(&one.version) == tool.installed_version.as_ref());
        let Some(answer) = offer(installed) else {
            continue;
        };
        let offer = if about { answer } else { Offer::default() };
        let version_changed = tool.available_version.as_deref() != offer.version;
        if !version_changed && tool.updates_checked_at == offer.checked_at {
            continue;
        }
        sql("UPDATE tools SET available_version = ?2, updates_checked_at = ?3 WHERE id = ?1")?
            .bind(tool.id)
            .bind(offer.version)
            .bind(offer.checked_at.map(ts))
            .update()
            .await?;
        if version_changed || tool.updates_checked_at.is_none() != offer.checked_at.is_none() {
            realtime::updated_observed(Record::Tool(tool.id)).await?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use crate::db::tools::{self as tdb, NewTool, Tool};

    use super::*;

    fn at(minute: u32) -> DateTime<Utc> {
        format!("2027-01-01T08:{minute:02}:00Z").parse().unwrap()
    }

    fn scan(manager: &str, packages: Value) -> ManagerScan {
        serde_json::from_value(json!({
            "manager": manager, "scan_state": "complete", "release": "Ubuntu 26.04", "packages": packages,
        }))
        .unwrap()
    }

    fn apt(arch: &str, version: &str, candidate: Option<(&str, u32)>) -> Value {
        let mut one = json!({"version": version, "architecture": arch});
        if let Some((version, checked)) = candidate {
            one["candidate"] = json!({"version": version, "checked_at": at(checked)});
        }
        one
    }

    fn row(name: &str, installed: &[Value]) -> Value {
        json!({"name": name, "version": installed[0]["version"], "installed": installed})
    }

    async fn all(node: &str) -> Vec<Tool> {
        tdb::list_all(node).await.unwrap()
    }

    async fn managed(node: &str, manager: &str, package: &str) -> Tool {
        let new = NewTool {
            node,
            manager,
            package,
            desired_version: Some("1"),
            version_constraint: None,
            apt_repository_id: None,
            release: None,
            status: "installed",
            installed_version: Some("1"),
            owned: true,
        };
        tdb::insert(&new, at(0)).await.unwrap()
    }

    #[laravel::test(app = crate::testing::testing)]
    async fn a_scan_keeps_evidence_apart_from_management(_app: laravel::Application) {
        db::insert_node("n1", "h", &[], at(0)).await.unwrap();
        managed("n1", "apt", "jq").await;
        tdb::set_pinned(
            tdb::find("n1", "apt", "jq").await.unwrap().unwrap().id,
            true,
        )
        .await
        .unwrap();
        let before = tdb::list("n1").await.unwrap();

        let rows = json!([
            row("jq", &[apt("amd64", "1", Some(("2", 1)))]),
            row(
                "libfoo",
                &[
                    apt("amd64", "1.0", Some(("1.1", 1))),
                    apt("i386", "0.9", Some(("0.9", 1)))
                ]
            ),
        ]);
        // The same scan twice: one record for each package.
        for minute in [2, 3] {
            record_scan("n1", &mut [scan("apt", rows.clone())], at(minute))
                .await
                .unwrap();
        }
        let libfoo = all("n1")
            .await
            .into_iter()
            .filter(|t| t.package == "libfoo")
            .collect::<Vec<_>>();
        let [libfoo] = libfoo.as_slice() else {
            panic!("{libfoo:?}");
        };
        assert!(!libfoo.managed && !libfoo.owned && !libfoo.pinned);
        assert_eq!(
            (libfoo.status.as_str(), &libfoo.failed_operation),
            ("observed", &None)
        );
        assert_eq!(libfoo.available_version.as_deref(), Some("1.1"));
        let seen = libfoo.observation.as_ref().unwrap();
        assert_eq!(seen.observed_at, at(3));
        let apart: Vec<_> = seen
            .installed
            .iter()
            .map(|one| {
                (
                    one.architecture.as_deref().unwrap(),
                    one.version.as_str(),
                    one.release.as_deref().unwrap(),
                )
            })
            .collect();
        assert_eq!(
            apart,
            [
                ("amd64", "1.0", "Ubuntu 26.04"),
                ("i386", "0.9", "Ubuntu 26.04")
            ]
        );

        // The previous release, which does not know `managed`, leaves a record with this mark alone.
        let mark = sql("SELECT failed_operation FROM tools WHERE id = ?1")
            .unwrap()
            .bind(libfoo.id);
        assert_eq!(
            mark.scalar::<String>().await.unwrap().as_deref(),
            Some("remove")
        );

        // Nothing that manages Tools sees it.
        assert!(tdb::find("n1", "apt", "libfoo").await.unwrap().is_none());
        assert!(tdb::get(libfoo.id).await.unwrap().is_none());
        let after = tdb::list("n1").await.unwrap();
        assert_eq!(after.len(), before.len());
        let jq = after.iter().find(|tool| tool.package == "jq").unwrap();
        assert_eq!(jq.available_version.as_deref(), Some("2"));
        assert_eq!(jq.updates_checked_at, Some(at(1)));
        let was = before.iter().find(|tool| tool.package == "jq").unwrap();
        assert_eq!(
            *jq,
            Tool {
                available_version: jq.available_version.clone(),
                updates_checked_at: jq.updates_checked_at,
                observation: jq.observation.clone(),
                ..was.clone()
            }
        );

        // Adopting it makes the same record a Tool and keeps its evidence.
        let adopted = managed("n1", "apt", "libfoo").await;
        assert_eq!(adopted.id, libfoo.id);
        assert!(adopted.managed && adopted.owned && adopted.failed_operation.is_none());
        assert_eq!(adopted.observation, libfoo.observation);
        assert!(
            tdb::insert(
                &NewTool {
                    node: "n1",
                    manager: "apt",
                    package: "libfoo",
                    desired_version: None,
                    version_constraint: None,
                    apt_repository_id: None,
                    release: None,
                    status: "installing",
                    installed_version: None,
                    owned: false,
                },
                at(4)
            )
            .await
            .is_err()
        );
        assert_eq!(tdb::get(adopted.id).await.unwrap().unwrap(), adopted);
    }

    #[laravel::test(app = crate::testing::testing)]
    async fn a_failed_read_keeps_the_last_evidence_and_an_absent_package_goes(
        _app: laravel::Application,
    ) {
        db::insert_node("n1", "h", &[], at(0)).await.unwrap();
        let tool = managed("n1", "apt", "jq").await;
        let of = async |package: &str| {
            all("n1")
                .await
                .into_iter()
                .find(|tool| tool.package == package)
        };
        let record = async |scans: &mut [ManagerScan], minute| {
            record_scan("n1", scans, at(minute)).await.unwrap()
        };
        let both = |candidate| {
            json!([
                row("jq", &[apt("amd64", "1", candidate)]),
                row("curl", &[apt("amd64", "8", candidate)])
            ])
        };
        record(&mut [scan("apt", both(Some(("9", 1))))], 2).await;
        let first = of("curl").await.unwrap();

        // Not observed, not read or sent whole, not understood, or older: nothing changes, and the age stays.
        let mut absent = scan("apt", json!([]));
        absent.scan_state = ScanState::NotObserved;
        let mut failed = scan("apt", json!([]));
        failed.fail();
        assert_eq!(
            record(&mut [failed], 5)
                .await
                .unverified_since(&Packages::default()),
            ["apt"]
        );
        let mut cut = [scan("apt", both(Some(("9", 1))))];
        orbit_proto::packages::pack(&mut cut, usize::MAX);
        cut[0].facts["evidence"] = json!(cut[0].facts["evidence"].as_str().unwrap()[..40]);
        record(&mut cut, 5).await;
        assert_eq!(cut[0].scan_state, ScanState::Incomplete);
        record(&mut [absent, scan("vp", json!({"x": "1"}))], 5).await;
        record(&mut [scan("apt", json!({"curl": "8"}))], 5).await;
        record(&mut [scan("apt", json!([{"version": "8"}]))], 5).await;
        record(
            &mut [scan(
                "apt",
                json!([row("curl", &[apt("amd64", "7", None)])]),
            )],
            1,
        )
        .await;
        assert_eq!(of("curl").await.unwrap(), first);

        // The packages were read again, but no candidate: the stale one stays and says when it was checked.
        let mut scans = [scan("apt", both(None))];
        record(&mut scans, 6).await;
        let seen = of("curl").await.unwrap().observation.unwrap();
        assert_eq!(seen.observed_at, at(6));
        let candidate = seen.installed[0].candidate.clone().unwrap().unwrap();
        assert_eq!(
            (candidate.version.as_str(), candidate.checked_at),
            ("9", Some(at(1)))
        );
        // The inventory answers with what the record holds.
        assert_eq!(
            scans[0].facts["packages"][1]["installed"],
            json!(seen.installed)
        );

        // A complete scan without them: the package's record goes, the Tool's stays and says that nothing is there.
        record(&mut [scan("apt", json!([]))], 7).await;
        assert!(of("curl").await.is_none());
        let jq = of("jq").await.unwrap();
        assert_eq!(jq.observation.clone().unwrap().installed, []);
        assert_eq!(
            (jq.id, jq.status, jq.installed_version),
            (tool.id, tool.status, tool.installed_version)
        );
    }

    #[test]
    fn changes_are_named_for_each_architecture_that_both_scans_read() {
        let read = |scans: &mut [ManagerScan]| Packages::read(scans);
        let before = read(&mut [
            scan(
                "apt",
                json!([
                    row("libfoo", &[apt("amd64", "1", None), apt("i386", "1", None)]),
                    row("gone", &[apt("amd64", "1", None)]),
                ]),
            ),
            scan("vp", json!([{"name": "a", "version": "1"}])),
        ]);
        let after = read(&mut [scan(
            "apt",
            json!([
                row("libfoo", &[apt("amd64", "2", None), apt("i386", "1", None)]),
                row("new", &[apt("all", "3", None)]),
            ]),
        )]);
        let change = |package: &str, arch: &str, old: Option<&str>, new: Option<&str>| Change {
            manager: "apt".into(),
            package: package.into(),
            architecture: Some(arch.into()),
            old_version: old.map(str::to_owned),
            new_version: new.map(str::to_owned),
        };
        assert_eq!(
            after.changes_since(&before),
            [
                change("gone", "amd64", Some("1"), None),
                change("libfoo", "amd64", Some("1"), Some("2")),
                change("new", "all", None, Some("3")),
            ]
        );
        assert!(after.changes_since(&after).is_empty());
        assert_eq!(after.unverified_since(&before), ["vp"]);

        // A failed read after the pass: nothing was removed as far as anyone knows.
        let mut failed = scan("apt", json!([]));
        failed.fail();
        let failed = read(&mut [failed]);
        assert!(failed.changes_since(&before).is_empty());
        assert_eq!(failed.unverified_since(&before), ["apt", "vp"]);
        // A complete empty one is an answer.
        assert_eq!(
            read(&mut [scan("apt", json!([]))])
                .changes_since(&before)
                .len(),
            3
        );
        // One read names versions only. The same packages are no change, whatever the other knows of them.
        let bare = read(&mut [scan(
            "apt",
            json!([{"name": "libfoo", "version": "1"}, {"name": "gone", "version": "1"}]),
        )]);
        assert!(bare.changes_since(&before).is_empty() && before.changes_since(&bare).is_empty());
    }

    /// The same packages as one scan and as one that only fits packed.
    #[test]
    fn a_scan_past_the_transport_limit_is_the_same_scan() {
        use orbit_proto::packages::{ANSWER_BYTES, pack};
        let rows: Vec<Value> = (0..5000)
            .map(|i| {
                let mut one = apt("amd64", &format!("1.{i}-1"), Some((&format!("1.{i}-2"), 1)));
                one["provenance"] = json!([{"origin": "http://archive.ubuntu.com/ubuntu", "channel": "resolute-updates/main"}]);
                row(&format!("synthetic-library-package-{i}"), &[one, apt("i386", &format!("1.{i}-1"), None)])
            })
            .collect();
        let mut plain = [scan("apt", json!(rows))];
        let mut sent = plain.clone();
        assert!(serde_json::to_vec(&sent).unwrap().len() > ANSWER_BYTES);
        pack(&mut sent, ANSWER_BYTES);
        assert!(serde_json::to_vec(&sent).unwrap().len() <= ANSWER_BYTES);
        let (plain, sent) = (Packages::read(&mut plain), Packages::read(&mut sent));
        assert_eq!(sent, plain);
        assert_eq!(
            sent.complete["apt"]["synthetic-library-package-9"]
                .installed
                .len(),
            2
        );
        assert!(sent.changes_since(&plain).is_empty() && sent.unverified_since(&plain).is_empty());
    }

    /// The summary of a record is one offer: its version and its own check time, whichever architecture comes first.
    #[laravel::test(app = crate::testing::testing)]
    async fn an_offer_and_its_time_are_of_the_same_architecture(_app: laravel::Application) {
        db::insert_node("n1", "h", &[], at(0)).await.unwrap();
        managed("n1", "apt", "jq").await;
        let current = apt("amd64", "1", Some(("1", 9)));
        let dated = apt("i386", "1", Some(("2", 3)));
        let mut undated = dated.clone();
        undated["candidate"]
            .as_object_mut()
            .unwrap()
            .remove("checked_at");
        let mut minute = 10;
        for (old, time) in [(&dated, Some(at(3))), (&undated, None)] {
            for order in [
                [current.clone(), old.clone()],
                [old.clone(), current.clone()],
            ] {
                minute += 1;
                let rows = json!([row("jq", &order), row("curl", &order)]);
                record_scan("n1", &mut [scan("apt", rows)], at(minute))
                    .await
                    .unwrap();
                for tool in all("n1").await.iter().filter(|tool| tool.manager == "apt") {
                    let shown = (tool.available_version.as_deref(), tool.updates_checked_at);
                    assert_eq!(shown, (Some("2"), time), "{} {order:?}", tool.package);
                }
            }
        }
    }

    /// An explicit `null` is an answer: apt was asked and offers nothing. Only a read without an answer keeps the old one.
    #[laravel::test(app = crate::testing::testing)]
    async fn a_withdrawn_candidate_goes_and_an_unread_one_stays(_app: laravel::Application) {
        db::insert_node("n1", "h", &[], at(0)).await.unwrap();
        managed("n1", "apt", "jq").await;
        let scanned = async |one: Value, minute| {
            let rows = json!([
                row("jq", std::slice::from_ref(&one)),
                row("curl", std::slice::from_ref(&one))
            ]);
            let mut scans = [scan("apt", rows)];
            record_scan("n1", &mut scans, at(minute)).await.unwrap();
            scans[0].facts["packages"][0]["installed"][0].clone()
        };
        let offered = async || {
            let tools = all("n1").await;
            let mut shown = tools
                .iter()
                .filter(|tool| tool.manager == "apt")
                .map(|tool| (tool.available_version.clone(), tool.updates_checked_at));
            let first = shown.next().unwrap();
            assert!(shown.all(|other| other == first), "{tools:?}");
            first
        };
        scanned(apt("amd64", "1", Some(("2", 1))), 2).await;
        assert_eq!(offered().await, (Some("2".into()), Some(at(1))));
        scanned(apt("amd64", "1", None), 3).await;
        assert_eq!(offered().await, (Some("2".into()), Some(at(1))));

        let mut withdrawn = apt("amd64", "1", None);
        withdrawn["candidate"] = Value::Null;
        let kept = scanned(withdrawn, 4).await;
        assert_eq!(kept.get("candidate"), Some(&Value::Null));
        assert_eq!(offered().await, (None, None));
        // A later failed read does not bring it back.
        scanned(apt("amd64", "1", None), 5).await;
        assert_eq!(offered().await, (None, None));
    }

    /// A managed Tool takes an offer or a confirmation only from a check that looked at it.
    #[laravel::test(app = crate::testing::testing)]
    async fn a_managed_tool_outside_a_check_keeps_its_last_one(_app: laravel::Application) {
        db::insert_node("mac", "h", &[], at(0)).await.unwrap();
        let tool = managed("mac", "brew", "git").await;
        tdb::set_update_availability(tool.id, Some("2"), false, Some(at(1)))
            .await
            .unwrap();
        let one = |name: &str| BTreeMap::from([(name.to_owned(), "1".to_owned())]);
        let tools = BTreeMap::from([("brew".to_owned(), one("git"))]);
        let none = BTreeMap::new();
        for (covered, shown) in [("libdep", (Some("2"), at(1))), ("git", (None, at(5)))] {
            let check = ToolUpdateState {
                checked_version: Some("1".into()),
                ..ToolUpdateState::default()
            };
            let checks = BTreeMap::from([(
                "brew".to_owned(),
                BTreeMap::from([(covered.to_owned(), check)]),
            )]);
            tdb::refresh_macos_observed(
                "mac",
                &tools,
                &none,
                &BTreeMap::new(),
                &checks,
                Some(at(5)),
                at(5),
            )
            .await
            .unwrap();
            let tool = tdb::get(tool.id).await.unwrap().unwrap();
            assert_eq!(
                (tool.available_version.as_deref(), tool.updates_checked_at),
                (shown.0, Some(shown.1)),
                "{covered}"
            );
        }
    }

    /// What a record shows of updates is about the version it shows. A version that no check looked at or offered has neither
    /// an offer nor a time, whoever installed it, and both reads say the same.
    #[laravel::test(app = crate::testing::testing)]
    async fn a_managed_tool_that_moved_past_its_check_shows_no_offer(_app: laravel::Application) {
        db::insert_node("mac", "h", &[], at(0)).await.unwrap();
        let heartbeat =
            async |package: &str, version: &str, check: Option<&ToolUpdateState>, minute| {
                let brew = |one| BTreeMap::from([("brew".to_owned(), one)]);
                let tools = brew(BTreeMap::from([(package.to_owned(), version.to_owned())]));
                let packages = BTreeMap::from([(
                    "brew".to_owned(),
                    BTreeMap::from([(package.to_owned(), vec![version.to_owned()])]),
                )]);
                let checks = check.map_or_else(BTreeMap::new, |check| {
                    BTreeMap::from([(
                        "brew".to_owned(),
                        BTreeMap::from([(package.to_owned(), check.clone())]),
                    )])
                });
                tdb::refresh_macos_observed(
                    "mac",
                    &tools,
                    &packages,
                    &BTreeMap::new(),
                    &checks,
                    check.map(|_| at(1)),
                    at(minute),
                )
                .await
                .unwrap();
                let tool = tdb::find("mac", "brew", package).await.unwrap().unwrap();
                let seen = tool.observation.clone().unwrap();
                assert_eq!(seen.installed[0].version, version);
                let row = Offer {
                    version: tool.available_version.as_deref(),
                    checked_at: tool.updates_checked_at,
                };
                assert_eq!(
                    row,
                    offer(&seen.installed).unwrap_or_default(),
                    "{package} {version}"
                );
                (
                    tool.installed_version,
                    tool.available_version,
                    tool.updates_checked_at,
                )
            };
        let shows = |installed: &str, offer: Option<&str>, checked: Option<u32>| {
            (
                Some(installed.to_owned()),
                offer.map(str::to_owned),
                checked.map(at),
            )
        };
        for (package, offered, moved, after) in [
            // Checked as current, then upgraded outside Orbit.
            ("current", None, "2", shows("2", None, None)),
            // Offered 2, then upgraded past it, and to it: that check did name 2.
            ("past", Some("2"), "3", shows("3", None, None)),
            ("offered", Some("2"), "2", shows("2", None, Some(1))),
        ] {
            // The agent still sends its last check, or leaves the manager out after a failed one.
            for resent in [true, false] {
                let package = format!("{package}-{resent}");
                managed("mac", "brew", &package).await;
                let check = ToolUpdateState {
                    available_version: offered.map(str::to_owned),
                    needs_quit: offered.is_some(),
                    checked_version: Some("1".into()),
                };
                let resent = resent.then_some(&check);
                assert_eq!(
                    heartbeat(&package, "1", Some(&check), 2).await,
                    shows("1", offered, Some(1))
                );
                // The same version, whose recheck fails: what the last one said stays, as old as it is.
                assert_eq!(
                    heartbeat(&package, "1", None, 3).await,
                    shows("1", offered, Some(1))
                );
                assert_eq!(
                    heartbeat(&package, moved, resent, 4).await,
                    after,
                    "{package}"
                );
                assert_eq!(
                    heartbeat(&package, moved, resent, 5).await,
                    after,
                    "{package}"
                );
                let tool = tdb::find("mac", "brew", &package).await.unwrap().unwrap();
                assert!(!tool.needs_quit && tool.owned && tool.status == "installed");
            }
        }

        // The same when Orbit itself installs or adopts a version that the check does not know.
        for (write, package) in [("update", "w"), ("adopt", "a")] {
            for (version, checked) in [("1", Some(1)), ("2", Some(1)), ("3", None)] {
                let tool = managed("mac", "brew", &format!("{package}-{version}")).await;
                tdb::set_update_availability(tool.id, Some("2"), true, Some(at(1)))
                    .await
                    .unwrap();
                if write == "update" {
                    tdb::set_installed(tool.id, Some(version), None, at(2))
                        .await
                        .unwrap();
                } else {
                    tdb::adopt(tool.id, None, None, version, at(2))
                        .await
                        .unwrap();
                }
                let tool = tdb::get(tool.id).await.unwrap().unwrap();
                let offer = (version == "1").then_some("2");
                assert_eq!(
                    (
                        tool.available_version.as_deref(),
                        tool.updates_checked_at,
                        tool.needs_quit
                    ),
                    (offer, checked.map(at), offer.is_some()),
                    "{write} {version}"
                );
            }
        }
    }

    /// A Tool whose update failed still shows what apt offers now: a withdrawn offer goes, an unread one stays. Nothing else
    /// of the Tool changes.
    #[laravel::test(app = crate::testing::testing)]
    async fn a_failed_tool_follows_apts_answer_and_stays_failed(_app: laravel::Application) {
        db::insert_node("n1", "h", &[], at(0)).await.unwrap();
        let withdrawn = |version: &str| {
            let mut one = apt("amd64", version, None);
            one["candidate"] = Value::Null;
            one
        };
        let scanned = async |package: &str, one: Value, minute| {
            let mut scans = [scan("apt", json!([row(package, &[one])]))];
            record_scan("n1", &mut scans, at(minute)).await.unwrap();
            tdb::find("n1", "apt", package).await.unwrap().unwrap()
        };
        let shown = |tool: &Tool| (tool.available_version.clone(), tool.updates_checked_at);
        let mut minute = 1;
        for failure in [None, Some("update"), Some("install"), Some("remove")] {
            let package = format!("jq-{}", failure.unwrap_or("installed"));
            let tool = managed("n1", "apt", &package).await;
            tdb::set_pinned(tool.id, true).await.unwrap();
            scanned(&package, apt("amd64", "1", Some(("2", 1))), minute + 1).await;
            if let Some(operation) = failure {
                tdb::set_failed(
                    tool.id,
                    operation,
                    "tool.desired_version_unavailable",
                    at(2),
                )
                .await
                .unwrap();
            }
            let before = tdb::get(tool.id).await.unwrap().unwrap();
            let offered = (Some("2".to_owned()), Some(at(1)));
            assert_eq!(shown(&before), offered, "{package}");

            // apt could not be asked.
            let unread = scanned(&package, apt("amd64", "1", None), minute + 2).await;
            assert_eq!(shown(&unread), offered, "{package}");
            // Another version is offered, and then none.
            let other = scanned(&package, apt("amd64", "1", Some(("3", 4))), minute + 3).await;
            assert_eq!(shown(&other), (Some("3".into()), Some(at(4))), "{package}");
            let gone = scanned(&package, withdrawn("1"), minute + 4).await;
            assert_eq!(shown(&gone), (None, None), "{package}");
            let again = scanned(&package, apt("amd64", "1", None), minute + 5).await;
            assert_eq!(shown(&again), (None, None), "{package}");
            assert_eq!(
                again,
                Tool {
                    available_version: None,
                    updates_checked_at: None,
                    observation: again.observation.clone(),
                    ..before
                }
            );
            minute += 6;
        }

        // The package moved without Orbit: the record keeps its version, and an offer that apt no longer makes goes too.
        let tool = managed("n1", "apt", "drifted").await;
        scanned("drifted", apt("amd64", "1", Some(("2", 1))), minute + 1).await;
        let drifted = scanned("drifted", withdrawn("3"), minute + 2).await;
        assert_eq!(shown(&drifted), (None, None));
        assert_eq!(
            (drifted.id, drifted.installed_version.as_deref()),
            (tool.id, Some("1"))
        );
    }

    /// The heartbeat names every keg and dependency beside the Tools a Mac's user asked for, and each check covers what it
    /// looked at.
    #[laravel::test(app = crate::testing::testing)]
    async fn a_heartbeat_keeps_dependencies_every_keg_and_only_real_checks(
        _app: laravel::Application,
    ) {
        db::insert_node("mac", "h", &[], at(0)).await.unwrap();
        let keg = |version: &str, inactive: bool| {
            let mut keg = apt("arm64", version, None);
            keg["inactive"] = json!(inactive);
            keg
        };
        let rows = json!([
            row("git", &[keg("2", false), keg("1", true)]),
            row("libdep", &[keg("1", false)]),
        ]);
        let mut first = [scan("brew", rows)];
        let first = record_scan("mac", &mut first, at(1)).await.unwrap();
        let before = all("mac").await;

        // What is managed comes from `tools`, as before: the dependency is not in it.
        let tools = BTreeMap::from([(
            "brew".to_owned(),
            BTreeMap::from([("git".to_owned(), "2".to_owned())]),
        )]);
        let heartbeat = async |packages: &[(&str, &[&str])],
                               checks: &[(&str, ToolUpdateState)],
                               minute| {
            let versions = |versions: &[&str]| versions.iter().map(|v| (*v).to_owned()).collect();
            let packages = packages
                .iter()
                .map(|(name, of)| ((*name).to_owned(), versions(of)))
                .collect();
            let checks: BTreeMap<_, _> = checks
                .iter()
                .map(|(name, check)| ((*name).to_owned(), check.clone()))
                .collect();
            let updates = if checks.is_empty() {
                BTreeMap::new()
            } else {
                BTreeMap::from([("brew".to_owned(), checks)])
            };
            let packages = BTreeMap::from([("brew".to_owned(), packages)]);
            tdb::refresh_macos_observed(
                "mac",
                &tools,
                &packages,
                &BTreeMap::new(),
                &updates,
                Some(at(minute)),
                at(minute),
            )
            .await
            .unwrap();
            all("mac").await
        };
        let installed: &[(&str, &[&str])] = &[("git", &["2", "1"]), ("libdep", &["1"])];
        assert_eq!(heartbeat(installed, &[], 2).await, before);

        let check = |available: Option<&str>, checked: &str| ToolUpdateState {
            available_version: available.map(str::to_owned),
            needs_quit: false,
            checked_version: Some(checked.into()),
        };
        let candidate = |tools: &[Tool], name: &str| {
            let tool = tools.iter().find(|tool| tool.package == name).unwrap();
            let seen = tool.observation.as_ref().unwrap();
            let offer = seen.installed[0].candidate.clone().flatten();
            offer.map(|offer| (offer.version, offer.checked_at.unwrap()))
        };
        // `new` was installed after the check, which looked at the other two.
        let with_new: &[(&str, &[&str])] =
            &[("git", &["2", "1"]), ("libdep", &["1"]), ("new", &["5"])];
        let checks = [("git", check(Some("3"), "2")), ("libdep", check(None, "1"))];
        let seen = heartbeat(with_new, &checks, 3).await;
        assert_eq!(candidate(&seen, "git"), Some(("3".into(), at(3))));
        assert_eq!(candidate(&seen, "libdep"), Some(("1".into(), at(3))));
        assert_eq!(candidate(&seen, "new"), None);
        let new = seen.iter().find(|tool| tool.package == "new").unwrap();
        assert_eq!(
            (new.managed, &new.available_version, new.updates_checked_at),
            (false, &None, None)
        );
        // The next check fails, or no longer covers `libdep`: what it said stays as old as it is.
        for (checks, minute) in [(vec![], 4), (vec![("git", check(Some("3"), "2"))], 3)] {
            let seen = heartbeat(with_new, &checks, minute).await;
            assert_eq!(candidate(&seen, "git"), Some(("3".into(), at(3))));
            assert_eq!(candidate(&seen, "libdep"), Some(("1".into(), at(3))));
        }

        // Homebrew switched `git` to a new keg and dropped the oldest, and `libdep` is gone.
        let moved = heartbeat(&[("git", &["3", "2"]), ("new", &["5"])], &[], 6).await;
        assert!(!moved.iter().any(|tool| tool.package == "libdep"));
        let git = moved.iter().find(|tool| tool.package == "git").unwrap();
        let kegs: Vec<_> = git
            .observation
            .as_ref()
            .unwrap()
            .installed
            .iter()
            .map(|one| {
                (
                    one.version.as_str(),
                    one.inactive,
                    one.architecture.as_deref(),
                )
            })
            .collect();
        assert_eq!(kegs, [("3", false, None), ("2", true, Some("arm64"))]);
        assert_eq!(
            (git.installed_version.as_deref(), &git.available_version),
            (Some("3"), &None)
        );
        // A maintenance pass over the same change sees it too.
        let mut after = [scan(
            "brew",
            json!([
                row("git", &[keg("3", false), keg("2", true)]),
                row("libdep", &[keg("1", false)])
            ]),
        )];
        let changes = Packages::read(&mut after).changes_since(&first);
        assert_eq!(changes.len(), 1, "{changes:?}");
        assert_eq!(
            (
                changes[0].old_version.as_deref(),
                changes[0].new_version.as_deref()
            ),
            (Some("1"), Some("3"))
        );
    }
}
