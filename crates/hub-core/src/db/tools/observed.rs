//! What the nodes' Tool Managers say is installed, kept on the `tools` record of each node, manager and package. It never
//! touches what Orbit wants there: a package that was only seen has `managed = 0`, and no function of [`super`] that
//! management uses returns it. Installing or adopting it makes the same record a Tool ([`super::insert`]).

use std::collections::{BTreeMap, BTreeSet};

use chrono::{DateTime, Utc};
use orbit_proto::packages::{Candidate, Installed, expand_origins};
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
pub struct Packages(BTreeMap<String, BTreeMap<String, Seen>>);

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
    /// Reads `scans`. A manager that was not observed, or whose answer is not understood, is left out: nothing is known
    /// of its packages, which is not the same as none.
    pub fn read(scans: &mut [ManagerScan]) -> Self {
        let mut out = BTreeMap::new();
        for scan in scans
            .iter_mut()
            .filter(|scan| scan.scan_state == ScanState::Complete)
        {
            expand_origins(&mut scan.facts);
            for (list, manager) in lists(&scan.manager) {
                if manager == "release" || is_orbit_or_agent_manager(manager) {
                    continue;
                }
                let release = scan.facts.get("release").and_then(Value::as_str);
                let packages = scan
                    .facts
                    .get(list)
                    .and_then(Value::as_array)
                    .and_then(|rows| rows.iter().map(|row| seen(row, release)).collect());
                if let Some(packages) = packages {
                    out.insert(manager.to_owned(), packages);
                }
            }
        }
        Self(out)
    }

    /// What changed since `before`, for the managers both scans read.
    pub fn changes_since(&self, before: &Self) -> Vec<Change> {
        let mut out = Vec::new();
        for (manager, after) in &self.0 {
            let Some(before) = before.0.get(manager) else {
                continue;
            };
            let names: BTreeSet<&String> = before.keys().chain(after.keys()).collect();
            for package in names {
                let (old, new) = (versions(before.get(package)), versions(after.get(package)));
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

fn versions(seen: Option<&Seen>) -> BTreeMap<Option<&str>, BTreeSet<&str>> {
    let mut out: BTreeMap<_, BTreeSet<_>> = BTreeMap::new();
    for one in seen.into_iter().flat_map(|seen| &seen.installed) {
        out.entry(one.architecture.as_deref())
            .or_default()
            .insert(one.version.as_str());
    }
    out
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
/// A manager that the scan did not read keeps its evidence with its age, and so does a candidate that could not be checked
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
        for (manager, seen) in &mut packages.0 {
            let stored = stored(node, manager).await?;
            for (package, seen) in seen.iter_mut() {
                if let Some(before) = stored.get(package) {
                    keep_candidates(&before.installed, &mut seen.installed);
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
            let Some(seen) = packages.0.get(manager) else {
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

/// Keeps what a Mac's state report says of `manager`'s packages. It names versions and updates only, so a package whose
/// version is the same keeps its evidence and its age.
pub(super) async fn record_versions(
    node: &str,
    manager: &str,
    versions: &BTreeMap<String, String>,
    names: Option<&BTreeMap<String, String>>,
    updates: Option<(&BTreeMap<String, ToolUpdateState>, DateTime<Utc>)>,
    at: DateTime<Utc>,
) -> Result<()> {
    let stored = stored(node, manager).await?;
    let mut changed = BTreeMap::new();
    for (package, version) in versions.iter().filter(|(_, version)| !version.is_empty()) {
        let before = stored.get(package).map(|seen| seen.installed.as_slice());
        let same =
            before.filter(|installed| installed.first().is_some_and(|one| one.version == *version));
        let mut installed = same.map_or_else(
            || {
                vec![Installed {
                    version: version.clone(),
                    ..Installed::default()
                }]
            },
            <[Installed]>::to_vec,
        );
        if let Some((updates, checked_at)) = updates {
            let version = updates
                .get(package)
                .and_then(|update| update.available_version.as_ref())
                .unwrap_or(version);
            installed[0].candidate = Some(Candidate {
                version: version.clone(),
                checked_at: Some(checked_at),
                provenance: Vec::new(),
            });
        } else if same.is_none() {
            keep_candidates(before.unwrap_or_default(), &mut installed);
        }
        if before != Some(installed.as_slice()) {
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

/// A candidate stays with its age when this read has none for the same architecture, unless the package moved past it.
fn keep_candidates(before: &[Installed], now: &mut [Installed]) {
    for one in now.iter_mut().filter(|one| one.candidate.is_none()) {
        one.candidate = before
            .iter()
            .filter(|old| old.architecture == one.architecture || one.architecture.is_none())
            .find_map(|old| {
                old.candidate.clone().filter(|candidate| {
                    old.version == one.version || candidate.version == one.version
                })
            });
    }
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
            let offer = offer(&seen.installed);
            let checked_at = seen
                .installed
                .iter()
                .find_map(|one| one.candidate.as_ref()?.checked_at);
            json!({
                "package": package,
                "display_name": seen.display_name,
                "version": seen.installed[0].version,
                "available": offer,
                "checked_at": checked_at.map(ts),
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

/// The candidate of the first installed version that has another one.
fn offer(installed: &[Installed]) -> Option<&str> {
    installed.iter().find_map(|one| {
        let candidate = one.candidate.as_ref()?;
        (candidate.version != one.version).then_some(candidate.version.as_str())
    })
}

/// Shows what was observed as `available_version` on the installed Tools of `manager`, whose installed version the evidence
/// is about. It changes no version, intent or status.
async fn offer_updates(node: &str, manager: &str) -> Result<()> {
    for tool in super::list(node)
        .await?
        .iter()
        .filter(|tool| tool.manager == manager && tool.owned && tool.status == "installed")
    {
        let Some(seen) = &tool.observation else {
            continue;
        };
        let current = seen
            .installed
            .first()
            .filter(|one| Some(&one.version) == tool.installed_version.as_ref());
        let checked_at = seen
            .installed
            .iter()
            .find_map(|one| one.candidate.as_ref()?.checked_at);
        if current.is_none() || seen.installed.iter().all(|one| one.candidate.is_none()) {
            continue;
        }
        let available = offer(&seen.installed);
        if tool.available_version.as_deref() == available && tool.updates_checked_at == checked_at {
            continue;
        }
        sql("UPDATE tools SET available_version = ?2, updates_checked_at = ?3 WHERE id = ?1")?
            .bind(tool.id)
            .bind(available)
            .bind(checked_at.map(ts))
            .update()
            .await?;
        if tool.available_version.as_deref() != available || tool.updates_checked_at.is_none() {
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

        // Not observed, not understood, or older: nothing changes, and the age stays.
        let mut absent = scan("apt", json!([]));
        absent.scan_state = ScanState::NotObserved;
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
        let candidate = seen.installed[0].candidate.clone().unwrap();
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
    }
}
