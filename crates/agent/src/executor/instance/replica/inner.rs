//! Unmounted refresh volumes: one per default on its source, one per pair on a destination. Only a restored
//! source can be offered, and only an explicit destination snapshot can become a generation.
use super::{
    ActionError, MARK, Part, Plan, Store, Ticket, ZfsSnapshot, deadline, digest, incus_error,
    invalid, lease::Lease, nested_fleet, replica, size_bytes, stale, zfs_volume_lock,
};
use chrono::{DateTime, FixedOffset};
use orbit_incus::KeptSnapshot;
use serde_json::{Value, json};
use sha2::{Digest as _, Sha256};
use std::{collections::BTreeMap, time::Instant};

const OWNER: &str = "user.orbit.replica_stage";
const INCOMPLETE: &str = "user.orbit.replica_incomplete";

pub(super) enum Side {
    /// The one stage all destinations of a default receive from.
    Source,
    /// The stage an older agent made for one destination. It is only ever removed.
    LegacySource,
    Destination,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Preparation {
    Cold,
    Refresh,
    Recover,
}

pub(super) struct Stage<'a> {
    side: Side,
    store: &'a Store,
    plan: &'a Plan,
    pub(super) name: String,
    owner: String,
    geometry: BTreeMap<String, String>,
}

impl<'a> Stage<'a> {
    pub(super) fn new(store: &'a Store, plan: &'a Plan, side: Side) -> Result<Self, ActionError> {
        let fleet = plan.nested.as_ref().ok_or_else(invalid)?;
        let id = plan.instance_id;
        let (name, owner) = match side {
            Side::Source => (source_stage(id), json!(["source", id, plan.source])),
            Side::LegacySource => {
                let hash = format!("{:x}", Sha256::digest(&plan.destination));
                (
                    format!("inner-stage-src-{id}-{}", &hash[..12]),
                    json!(["source", id, plan.source, plan.destination]),
                )
            }
            Side::Destination => (
                format!("inner-stage-{id}"),
                json!(["destination", id, plan.source, plan.destination]),
            ),
        };
        Ok(Self {
            side,
            store,
            plan,
            name,
            owner: owner.to_string(),
            geometry: super::super::nested::volume_config("zfs", fleet)?,
        })
    }

    fn path(&self, name: &str) -> String {
        format!(
            "/1.0/storage-pools/{}/volumes/custom/{name}?project={}",
            self.store.pool, self.store.project
        )
    }

    fn compatible(&self, meta: &Value) -> bool {
        meta["content_type"] == "filesystem"
            && self.geometry.iter().all(|(key, value)| {
                let actual = &meta["config"][key];
                if key == "size" {
                    size_bytes(meta)
                        .is_some_and(|bytes| Some(bytes) == orbit_incus::parse_size_bytes(value))
                } else {
                    actual == value
                }
            })
    }

    fn owned(&self) -> Result<Option<(Value, String)>, ActionError> {
        let Some((meta, tag)) = self
            .store
            .local
            .query_tagged::<Value>(&self.path(&self.name), deadline(30))
            .map_err(incus_error)?
        else {
            return Ok(None);
        };
        if meta["name"] != self.name
            || meta["type"] != "custom"
            || meta["config"][OWNER] != self.owner
            || meta["config"].get(MARK).is_some()
            || meta["used_by"] != json!([])
        {
            return Err(invalid());
        }
        Ok(Some((
            meta,
            tag.filter(|tag| !tag.is_empty()).ok_or_else(invalid)?,
        )))
    }

    pub(super) fn remove(&self) -> Result<(), ActionError> {
        let Some((_, tag)) = self.owned()? else {
            return Ok(());
        };
        let removed = zfs_volume_lock(
            &self.store.driver()?,
            &self.store.pool,
            "remove_stage",
            || {
                self.store.local.change::<Value>(
                    "DELETE",
                    &self.path(&self.name),
                    None,
                    Some(&tag),
                    deadline(600),
                )
            },
        );
        // A concurrent 404 or a lost delete receipt is clean only after a fresh read.
        if self.owned()?.is_some() {
            removed.map_err(incus_error)?;
            return Err(invalid());
        }
        Ok(())
    }

    fn snapshots(&self, volume: &str) -> Result<Vec<String>, ActionError> {
        self.store
            .local
            .volume_snapshot_list(&self.store.project, &self.store.pool, volume, deadline(30))
            .map_err(incus_error)
            .map_err(Into::into)
    }

    /// The seeds of `self.name`, oldest first.
    fn seeds(&self) -> Result<Vec<(DateTime<FixedOffset>, String)>, ActionError> {
        let mut seeds = self
            .snapshots(&self.name)?
            .into_iter()
            .filter(|name| super::super::valid_seed(name))
            .map(|name| {
                let meta = self.store.read(Part::Inner, &self.name, &name)?;
                Ok((created(&meta)?, name))
            })
            .collect::<Result<Vec<_>, ActionError>>()?;
        seeds.sort_unstable();
        Ok(seeds)
    }

    /// The requested seed's time, if no other seed of the stage is newer.
    fn newest(&self) -> Result<Option<DateTime<FixedOffset>>, ActionError> {
        let seeds = self.seeds()?;
        let last = seeds.last().map(|(time, _)| *time);
        Ok(seeds
            .into_iter()
            .find(|(time, name)| *name == self.plan.snapshot && Some(*time) == last)
            .map(|(time, _)| time))
    }

    fn prune(&self, snapshot: &str) -> Result<(), ActionError> {
        self.store
            .local
            .volume_snapshot_delete(
                &self.store.project,
                &self.store.pool,
                &self.name,
                snapshot,
                deadline(600),
            )
            .map_err(incus_error)?;
        Ok(())
    }

    fn update(&self, name: &str, meta: &Value, tag: &str) -> Result<(), ActionError> {
        self.store
            .local
            .change(
                "PUT",
                &self.path(name),
                Some(&json!({"config":meta["config"],"description":meta["description"].as_str().unwrap_or_default()})),
                Some(tag),
                deadline(60),
            )
            .map_err(incus_error)?;
        Ok(())
    }

    /// Marks the stage incomplete. A snapshot with the requested name goes, unless it is known to be the offered one.
    fn prepare(&self, held: bool) -> Result<Preparation, ActionError> {
        let start = Instant::now();
        let result = self.prepare_owned(held);
        tracing::info!(stage = %self.name, stage_prepare_ms = start.elapsed().as_millis(), "prepare inner stage");
        result
    }

    fn prepare_owned(&self, held: bool) -> Result<Preparation, ActionError> {
        let Some((mut meta, tag)) = self.owned()? else {
            return Ok(Preparation::Cold);
        };
        let incomplete = meta["config"].get(INCOMPLETE).is_some();
        // Destination generations can pin snapshots and prevent rollback.
        if !self.compatible(&meta) || (incomplete && matches!(self.side, Side::Destination)) {
            self.remove()?;
            return Ok(Preparation::Cold);
        }
        if meta["config"][INCOMPLETE] != "true" {
            let config = meta["config"].as_object_mut().ok_or_else(invalid)?;
            config.insert(INCOMPLETE.into(), json!("true"));
            self.update(&self.name, &meta, &tag)?;
        }
        if !held && let Err(error) = self.prune_retake() {
            if !incomplete {
                return Err(error);
            }
            tracing::warn!(stage = %self.name, code = error.code(), "cannot prepare incomplete source snapshots, rebuilding");
            self.remove()?;
            return Ok(Preparation::Cold);
        }
        Ok(if incomplete {
            Preparation::Recover
        } else {
            Preparation::Refresh
        })
    }

    fn prune_retake(&self) -> Result<(), ActionError> {
        // A retake has the same name but a different ZFS GUID.
        if self.snapshots(&self.name)?.contains(&self.plan.snapshot) {
            self.prune(&self.plan.snapshot)?;
        }
        Ok(())
    }

    pub(super) fn receiver(&self, refresh: bool) -> Value {
        let mut config = self.geometry.clone();
        config.insert(OWNER.into(), self.owner.clone());
        config.insert(INCOMPLETE.into(), "true".into());
        // The stage can hold seeds older than the receiver's. A refresh cannot insert those, and without the
        // exclusion Incus would record them without their data.
        json!({"name":self.name, "config":config, "type":"custom","content_type":"filesystem",
            "source":{"type":"migration","mode":"push","live":false,"volume_only":false,
                "refresh":refresh,"refresh_exclude_older":refresh}})
    }

    /// Whether the complete source stage can be offered: the requested seed is its newest and is the very snapshot the
    /// default has now.
    pub(super) fn ready(&self) -> Result<(), ActionError> {
        let (meta, _) = self.owned()?.ok_or_else(invalid)?;
        if meta["config"].get(INCOMPLETE).is_some() || !self.compatible(&meta) {
            return Err(invalid());
        }
        let live = self
            .store
            .guids(&nested_fleet::volume(self.plan.instance_id))?;
        let live = live.get(&self.plan.snapshot).ok_or_else(stale)?;
        if self.newest()?.is_none() || self.guid()?.as_ref() != Some(live) {
            return Err(stale());
        }
        Ok(())
    }

    /// The ZFS GUID of the requested seed on this stage. A stream keeps the GUID, and a retake has another one even when
    /// Incus reports the same metadata.
    fn guid(&self) -> Result<Option<String>, ActionError> {
        Ok(self.store.guids(&self.name)?.remove(&self.plan.snapshot))
    }

    /// Clears the marker of a checked stage.
    fn finish(&self) -> Result<(), ActionError> {
        let (mut meta, tag) = self.owned()?.ok_or_else(invalid)?;
        if !self.compatible(&meta)
            || self
                .snapshots(&self.name)?
                .iter()
                .any(|name| !super::super::valid_seed(name))
            || self.newest()?.is_none()
        {
            return Err(invalid());
        }
        meta["config"]
            .as_object_mut()
            .ok_or_else(invalid)?
            .remove(INCOMPLETE);
        self.update(&self.name, &meta, &tag)
    }

    /// The seeds older than the requested one, oldest first.
    fn earlier(&self) -> Result<Vec<String>, ActionError> {
        let seeds = self.seeds()?;
        let cutoff = seeds
            .iter()
            .find(|(_, name)| *name == self.plan.snapshot)
            .map(|(time, _)| *time)
            .ok_or_else(invalid)?;
        Ok(seeds
            .into_iter()
            .filter(|(time, _)| *time < cutoff)
            .map(|(_, name)| name)
            .collect())
    }

    fn prune_except(&self, keep: &[&str]) -> Result<(), ActionError> {
        for name in self.snapshots(&self.name)? {
            if name != self.plan.snapshot && !keep.contains(&name.as_str()) {
                self.prune(&name)?;
            }
        }
        Ok(())
    }

    /// Keeps the requested seed, every ancestor a destination last verified and the newest earlier seed, which a
    /// destination can hold from a transfer that was never published. Then restores the stage to the requested seed.
    fn sanitize(&self, guid: &str, ancestors: &[String]) -> Result<(), ActionError> {
        self.owned()?.ok_or_else(invalid)?;
        let seed = &self.plan.snapshot;
        let earlier = self.earlier()?;
        // The default was retaken during the copy. The stage stays incomplete.
        if self.guid()?.as_deref() != Some(guid) {
            return Err(stale());
        }
        let gone = ancestors
            .iter()
            .filter(|name| *name != seed && !earlier.contains(name))
            .count();
        if gone > 0 {
            tracing::info!(stage = %self.name, gone, "ancestors are neither on the default nor on the stage, their destinations receive a full copy");
        }
        let last = earlier.last();
        let keep: Vec<_> = earlier
            .iter()
            .filter(|name| Some(*name) == last || ancestors.contains(name))
            .map(String::as_str)
            .collect();
        self.prune_except(&keep)?;
        let (_, tag) = self.owned()?.ok_or_else(invalid)?;
        zfs_volume_lock("zfs", &self.store.pool, "restore", || {
            self.store.local.volume_restore(
                &self.store.project,
                &self.store.pool,
                &self.name,
                seed,
                &tag,
                deadline(600),
            )
        })
        .map_err(incus_error)?;
        self.finish()
    }

    /// Whether the complete stage's newest seed is the default's snapshot with this `guid`, taken at `time`. Refuses to
    /// take the stage back to an older seed while the default still has the newer one.
    fn current(
        &self,
        live: &BTreeMap<String, String>,
        guid: &str,
        time: DateTime<FixedOffset>,
    ) -> Result<bool, ActionError> {
        let Some((meta, _)) = self.owned()? else {
            return Ok(false);
        };
        if meta["config"].get(INCOMPLETE).is_some() || !self.compatible(&meta) {
            return Ok(false);
        }
        let held = self.store.guids(&self.name)?;
        let newer = |(at, name): &(DateTime<FixedOffset>, String)| {
            *at > time && live.contains_key(name) && live.get(name) == held.get(name)
        };
        if self.seeds()?.iter().any(newer) {
            return Err(stale());
        }
        Ok(
            held.get(&self.plan.snapshot).map(String::as_str) == Some(guid)
                && self.newest()?.is_some(),
        )
    }

    /// The ancestors the default no longer has. A refresh would remove them from the stage, and a destination that is
    /// away for more than the default's retained seeds needs one to continue from. Without a newer seed in common the
    /// stage is rebuilt and they are lost.
    fn kept(
        &self,
        live: &BTreeMap<String, String>,
        ancestors: &[String],
    ) -> Result<Vec<KeptSnapshot>, ActionError> {
        if self.owned()?.is_none() {
            return Ok(Vec::new());
        }
        let held = self.store.guids(&self.name)?;
        let seeds = self.seeds()?;
        let common = seeds.iter().rposition(|(_, name)| {
            *name != self.plan.snapshot
                && held.contains_key(name)
                && held.get(name) == live.get(name)
        });
        Ok(seeds[..common.unwrap_or_default()]
            .iter()
            .filter(|(_, name)| ancestors.contains(name) && !live.contains_key(name))
            .filter_map(|(time, name)| {
                Some(KeptSnapshot {
                    name: name.clone(),
                    guid: held.get(name)?.clone(),
                    created_at: time.timestamp_nanos_opt()?,
                })
            })
            .collect())
    }

    /// Brings the shared stage to the default's seed with identity `expected`, unless it is there already. The lease
    /// keeps every other generation off the stage.
    pub(super) fn source(
        &self,
        _lease: &Lease,
        expected: &str,
        ancestors: &[String],
    ) -> Result<bool, ActionError> {
        let until = deadline(7000);
        self.source_with(expected, ancestors, |live, body, kept| {
            self.store.local.migrate_volume(
                &self.store.project,
                &self.store.pool,
                live,
                body,
                kept,
                until,
            )
        })
    }

    pub(super) fn source_with(
        &self,
        expected: &str,
        ancestors: &[String],
        mut migrate: impl FnMut(&str, &Value, &[KeptSnapshot]) -> Result<(), orbit_incus::Failure>,
    ) -> Result<bool, ActionError> {
        if self.store.driver()? != "zfs" {
            return Ok(false);
        }
        // Never shrink: a seed can grow past the plan between its inspection and this lease.
        let fleet = self.plan.nested.as_ref().ok_or_else(invalid)?;
        self.store.seed_fits(self.plan, fleet)?;
        let live = nested_fleet::volume(self.plan.instance_id);
        let meta = self
            .store
            .local
            .query(&self.path(&live), deadline(30))
            .map_err(incus_error)?;
        if !self.compatible(&meta) {
            let plan_size = &self.geometry["size"];
            if let (Some(have), Some(want)) =
                (size_bytes(&meta), orbit_incus::parse_size_bytes(plan_size))
                && have < want
            {
                let live_size = meta["config"]["size"].as_str().unwrap_or_default();
                tracing::warn!(volume = %live, live_size, plan_size, "inner volume is smaller than the plan until the next deployment grows it, skipping the incremental refresh");
            }
            return Ok(false);
        }
        let guids = self.store.guids(&live)?;
        let guid = guids.get(&self.plan.snapshot).ok_or_else(stale)?;
        let snapshot = self.store.read(Part::Inner, &live, &self.plan.snapshot)?;
        if source_identity(&digest(&snapshot, &self.plan.snapshot)?, guid) != expected {
            return Err(stale());
        }
        if self.current(&guids, guid, created(&snapshot)?)? {
            tracing::info!(stage = %self.name, "inner stage already holds the seed");
            return Ok(true);
        }
        let kept = self.kept(&guids, ancestors).or_else(|error| {
            // An interrupted refresh can leave a stage that only a rebuild repairs.
            let incomplete = self
                .owned()?
                .is_some_and(|(meta, _)| meta["config"].get(INCOMPLETE).is_some());
            if incomplete {
                Ok(Vec::new())
            } else {
                Err(error)
            }
        })?;
        // Only ZFS reaches here. The host-wide lock also serializes freezes of the same live volume.
        self.copy_local(guid, ancestors, &kept, |body, kept| {
            migrate(&live, body, kept)
        })?;
        Ok(true)
    }

    pub(super) fn copy_local(
        &self,
        guid: &str,
        ancestors: &[String],
        kept: &[KeptSnapshot],
        mut migrate: impl FnMut(&Value, &[KeptSnapshot]) -> Result<(), orbit_incus::Failure>,
    ) -> Result<(), ActionError> {
        let preparation = self.prepare(false)?;
        let mut attempt = |refresh| {
            let body = self.receiver(refresh);
            let start = Instant::now();
            let kept = if refresh { kept } else { &[] };
            let result =
                zfs_volume_lock("zfs", &self.store.pool, "migrate", || migrate(&body, kept));
            tracing::info!(stage = %self.name, refresh, stage_migrate_ms = start.elapsed().as_millis(), "migrate inner stage");
            result
        };
        let was_incomplete = preparation == Preparation::Recover;
        let refresh = preparation != Preparation::Cold;
        let recovered = match attempt(refresh) {
            Ok(()) => was_incomplete,
            Err(e) if was_incomplete || (refresh && e.code == "incus.guid_mismatch") => {
                tracing::warn!(stage = %self.name, code = e.code, was_incomplete, "source refresh failed, rebuilding once");
                self.remove()?;
                attempt(false).map_err(incus_error)?;
                false
            }
            Err(e) => return Err(incus_error(e).into()),
        };
        let start = Instant::now();
        let result = self.sanitize(guid, ancestors);
        tracing::info!(stage = %self.name, stage_sanitize_ms = start.elapsed().as_millis(), incomplete_recovered = recovered && result.is_ok(), "sanitize inner stage");
        result
    }

    pub(super) fn pull(&self, ticket: &Ticket, base: Option<&str>) -> Result<(), ActionError> {
        if self.store.driver()? != "zfs" {
            return Err(invalid());
        }
        self.receive(base, ticket.inner_seeds.as_ref(), |path, body| {
            self.store.receive(ticket, path, body, deadline(7000))
        })
    }

    pub(super) fn receive(
        &self,
        base: Option<&str>,
        offered: Option<&BTreeMap<String, String>>,
        receive: impl FnOnce(&str, &Value) -> Result<(), ActionError>,
    ) -> Result<(), ActionError> {
        // Decide before the one-use offer is spent. Incus would fail in the middle of the refresh.
        let mut held = false;
        if let Some(offered) = offered
            && self.owned()?.is_some()
        {
            let history = self.store.history(&self.name)?;
            if continues(&history, offered) {
                let seed = offered.get(&self.plan.snapshot);
                held = seed.is_some() && self.guid()?.as_ref() == seed;
            } else {
                tracing::warn!(stage = %self.name, "the stage cannot go back to a seed the source has, receiving a full copy");
                self.remove()?;
            }
        }
        let body = self.receiver(self.prepare(held)? != Preparation::Cold);
        let path = format!(
            "/1.0/storage-pools/{}/volumes/custom?project={}",
            self.store.pool, self.store.project
        );
        let start = Instant::now();
        let result = receive(&path, &body);
        tracing::info!(stage = %self.name, stage_receive_ms = start.elapsed().as_millis(), "receive inner stage");
        result?;
        self.finish()?;
        let start = Instant::now();
        let result = self.materialize(&path);
        tracing::info!(stage = %self.name, stage_materialize_ms = start.elapsed().as_millis(), "materialize inner stage");
        result?;
        // The generation is complete. Incus removes a seed the source no longer has at the next refresh anyway.
        if let Err(error) = self.retain(base) {
            tracing::warn!(stage = %self.name, code = error.code(), "cannot remove other destinations' seeds");
        }
        Ok(())
    }

    /// Drops the seeds this destination received for others. It keeps its last verified seed `base`, which the source
    /// keeps until this generation is published, or else the newest earlier one.
    fn retain(&self, base: Option<&str>) -> Result<(), ActionError> {
        let earlier = self.earlier()?;
        let keep = earlier
            .iter()
            .find(|name| Some(name.as_str()) == base)
            .or(earlier.last());
        self.prune_except(keep.map(String::as_str).as_slice())
    }

    fn materialize(&self, path: &str) -> Result<(), ActionError> {
        let name = replica::volume(self.plan.generation);
        let mut config = self.geometry.clone();
        config.insert(MARK.into(), self.plan.generation.to_string());
        // A tip copy leaves an internal @copy snapshot blocking the next refresh.
        let body = json!({"name":name,"type":"custom","content_type":"filesystem","config":config,
            "source":{"type":"copy","pool":self.store.pool,"name":format!("{}/{}",self.name,self.plan.snapshot),"volume_only":true}});
        zfs_volume_lock("zfs", &self.store.pool, "materialize", || {
            self.store
                .local
                .change("POST", path, Some(&body), None, deadline(1800))
        })
        .map_err(incus_error)?;
        let (mut meta, tag) = self
            .store
            .local
            .query_tagged::<Value>(&self.path(&name), deadline(30))
            .map_err(incus_error)?
            .ok_or_else(invalid)?;
        if meta["config"][MARK] != self.plan.generation.to_string()
            || !self.compatible(&meta)
            || meta["used_by"] != json!([])
            || !self.snapshots(&name)?.is_empty()
        {
            return Err(invalid());
        }
        // Some copy paths merge user keys from the snapshot with the supplied config.
        let config = meta["config"].as_object_mut().ok_or_else(invalid)?;
        let inherited = config.remove(OWNER).is_some() | config.remove(INCOMPLETE).is_some();
        if inherited {
            self.update(&name, &meta, tag.as_deref().ok_or_else(invalid)?)?;
        }
        Ok(())
    }
}

/// Whether a refresh from a stage with the seeds `offered` can continue this `history`. Incus rolls the volume back to
/// the newest snapshot both have. ZFS refuses that when a later one stays, and one that a generation was cloned from
/// does, such as the seed a retake replaces.
fn continues(history: &[ZfsSnapshot], offered: &BTreeMap<String, String>) -> bool {
    let common = history
        .iter()
        .rposition(|s| s.seed.is_some() && offered.values().any(|guid| *guid == s.guid));
    common.is_some_and(|at| {
        history[at + 1..]
            .iter()
            .all(|s| s.seed.is_some() && !s.pinned)
    })
}

pub(super) fn source_stage(id: u64) -> String {
    format!("inner-stage-src-{id}")
}

/// What identifies the default's inner seed: what Incus records about the snapshot and its ZFS GUID.
pub(super) fn source_identity(digest: &str, guid: &str) -> String {
    format!("{:x}", Sha256::digest(format!("{digest}:{guid}")))
}

fn created(meta: &Value) -> Result<DateTime<FixedOffset>, ActionError> {
    DateTime::parse_from_rfc3339(meta["created_at"].as_str().ok_or_else(invalid)?)
        .map_err(|_| invalid())
}

#[cfg(test)]
mod tests {
    use super::super::tests::{day, plan, put_receive, source_pair, stage_store};
    use super::*;
    use std::sync::{
        Barrier,
        atomic::{AtomicBool, Ordering},
    };

    #[test]
    fn incomplete_source_prunes_retake_and_clears_marker_only_after_restore() {
        let fake = orbit_incus::fake::Fake::new();
        let store = stage_store(&fake);
        let p = plan();
        let stage = Stage::new(&store, &p, Side::Source).unwrap();
        let path = stage.path(&stage.name);
        let previous = "seed-1111111";
        put_receive(
            &fake,
            &stage.receiver(false),
            &[(previous, 1), (&p.snapshot, 2)],
        );
        stage
            .copy_local(&day(3), &[], &[], |body, _| {
                assert_eq!(body["source"]["refresh"], true);
                assert_eq!(body["config"][INCOMPLETE], "true");
                assert_eq!(fake.doc(&path).unwrap()["config"][INCOMPLETE], "true");
                assert_eq!(stage.snapshots(&stage.name).unwrap(), [previous]);
                put_receive(&fake, body, &[(&p.snapshot, 3)]);
                Ok(())
            })
            .unwrap();
        let calls = fake.calls();
        let writes: Vec<_> = calls
            .iter()
            .filter(|c| c.target == path && c.method != "GET")
            .collect();
        assert_eq!(writes.len(), 2);
        assert_eq!(writes[0].body, json!({"restore": p.snapshot}));
        assert!(writes[1].body["config"].get(INCOMPLETE).is_none());
        assert!(
            fake.doc(&stage.path(&stage.name)).unwrap()["config"]
                .get(INCOMPLETE)
                .is_none()
        );
    }

    #[test]
    fn incomplete_source_rebuilds_once_on_any_refresh_error() {
        for code in ["incus.guid_mismatch", "incus.api_failed"] {
            let fake = orbit_incus::fake::Fake::new();
            let store = stage_store(&fake);
            let p = plan();
            let stage = Stage::new(&store, &p, Side::Source).unwrap();
            let path = stage.path(&stage.name);
            put_receive(&fake, &stage.receiver(false), &[]);
            let mut attempts = Vec::new();
            stage
                .copy_local(&day(2), &[], &[], |body, _| {
                    let refresh = body["source"]["refresh"].as_bool().unwrap();
                    attempts.push(refresh);
                    assert_eq!(fake.doc(&path).is_some(), refresh);
                    if refresh {
                        return Err(orbit_incus::Failure {
                            code,
                            detail: String::new(),
                        });
                    }
                    put_receive(&fake, body, &[(&p.snapshot, 2)]);
                    Ok(())
                })
                .unwrap();
            assert_eq!(attempts, [true, false]);
            assert!(
                fake.doc(&stage.path(&stage.name)).unwrap()["config"]
                    .get(INCOMPLETE)
                    .is_none()
            );
        }
    }

    #[test]
    fn incomplete_source_with_unreadable_snapshots_rebuilds_cold() {
        let fake = orbit_incus::fake::Fake::new();
        let store = stage_store(&fake);
        let p = plan();
        let stage = Stage::new(&store, &p, Side::Source).unwrap();
        put_receive(&fake, &stage.receiver(false), &[]);
        let list = stage.path(&format!("{}/snapshots", stage.name));
        fake.insert(&list, json!(["invalid-snapshot-url"]));
        stage
            .copy_local(&day(1), &[], &[], |body, _| {
                assert_eq!(body["source"]["refresh"], false);
                assert!(fake.doc(&stage.path(&stage.name)).is_none());
                // The fake keeps the malformed listing separately from the deleted volume.
                store
                    .local
                    .change::<Value>("DELETE", &list, None, None, deadline(5))?;
                put_receive(&fake, body, &[(&p.snapshot, 1)]);
                Ok(())
            })
            .unwrap();
    }

    #[test]
    fn incompatible_source_and_incomplete_destination_are_replaced_before_transfer() {
        let fake = orbit_incus::fake::Fake::new();
        let store = stage_store(&fake);
        let p = plan();
        let source = Stage::new(&store, &p, Side::Source).unwrap();
        let mut bad = source.receiver(false);
        bad["config"]["size"] = json!("1MiB");
        put_receive(&fake, &bad, &[]);
        source
            .copy_local(&day(1), &[], &[], |body, _| {
                assert_eq!(body["source"]["refresh"], false);
                assert!(fake.doc(&source.path(&source.name)).is_none());
                put_receive(&fake, body, &[(&p.snapshot, 1)]);
                Ok(())
            })
            .unwrap();

        let destination = Stage::new(&store, &p, Side::Destination).unwrap();
        put_receive(&fake, &destination.receiver(false), &[]);
        destination
            .receive(None, None, |_, body| {
                assert_eq!(body["source"]["refresh"], false);
                assert!(fake.doc(&destination.path(&destination.name)).is_none());
                put_receive(&fake, body, &[(&p.snapshot, 1)]);
                Ok(())
            })
            .unwrap();
    }

    /// What `run` answers and what it logs on this thread.
    fn logged<T>(run: impl FnOnce() -> T) -> (T, String) {
        use std::io::{Read as _, Seek as _};
        let mut file = tempfile::tempfile().unwrap();
        let subscriber = tracing_subscriber::fmt()
            .with_ansi(false)
            .with_writer(std::sync::Mutex::new(file.try_clone().unwrap()))
            .finish();
        let answer = tracing::subscriber::with_default(subscriber, run);
        let mut log = String::new();
        file.rewind().unwrap();
        file.read_to_string(&mut log).unwrap();
        (answer, log)
    }

    /// A default made while the inner volume's default was 30 GiB is no geometry match for the fleet's 60 GiB, so its
    /// source offers no ZFS refresh. Its fleet phase grows the volume, and the next refresh is incremental again.
    #[test]
    fn a_30_gib_default_grows_to_the_fleets_size_and_refreshes_again() {
        let fake = orbit_incus::fake::Fake::new();
        let p = plan();
        let fleet = p.nested.as_ref().unwrap();
        assert_eq!(fleet.inner_size(), "60GiB");
        let (store, _) = source_pair(&fake, &p);
        fake.insert(
            "/1.0/storage-pools/pool",
            json!({"name":"pool","driver":"zfs","config":{}}),
        );
        let stage = Stage::new(&store, &p, Side::Source).unwrap();
        let live = stage.path("inner-1");
        let mut config = stage.geometry.clone();
        config.insert("size".into(), "30GiB".into());
        fake.insert(
            &live,
            json!({"name":"inner-1","type":"custom","content_type":"filesystem","config":config,
                "used_by":["/1.0/instances/instance-1?project=nested"]}),
        );
        // The seed of the smaller volume is no shrink, so the source is not refused.
        let seed = store.path(Part::Inner, "inner-1", &p.snapshot);
        let mut snapshot = fake.doc(&seed).unwrap();
        snapshot["config"]["size"] = json!("30GiB");
        fake.insert(&seed, snapshot);
        let identity = store.source(&p).unwrap();
        let refreshes = || {
            stage
                .source_with(
                    identity.inner.as_deref().unwrap(),
                    &[],
                    |volume, body, _| {
                        assert_eq!(volume, "inner-1");
                        put_receive(&fake, body, &[(&p.snapshot, 1)]);
                        Ok(())
                    },
                )
                .unwrap()
        };
        assert!(!stage.compatible(&fake.doc(&live).unwrap()));
        let (refreshed, log) = logged(refreshes);
        assert!(!refreshed, "a smaller volume is sent whole");
        let warning = log.lines().find(|line| line.contains("WARN")).unwrap();
        assert!(warning.contains(r#"live_size="30GiB""#), "{warning}");
        assert!(warning.contains(r#"plan_size="60GiB""#), "{warning}");
        assert!(fake.calls().iter().all(|c| c.method == "GET"));

        let inner = super::super::super::nested::Inner {
            project: store.project.clone(),
            pool: store.pool.clone(),
            id: p.instance_id,
        };
        let grown = inner
            .grow_at(&store.local, store.socket.as_deref(), fleet)
            .unwrap();
        assert_eq!(grown, Some(("30GiB".into(), "60GiB".into())));

        assert!(stage.compatible(&fake.doc(&live).unwrap()));
        let (refreshed, log) = logged(refreshes);
        assert!(refreshed, "the grown volume is a ZFS refresh source");
        assert!(!log.contains("WARN"), "{log}");
        assert!(
            fake.doc(&stage.path(&stage.name)).unwrap()["config"]
                .get(INCOMPLETE)
                .is_none()
        );
    }

    #[test]
    fn overlapping_destinations_share_one_migration_and_other_defaults_wait_for_the_zfs_lock() {
        let fake = orbit_incus::fake::Fake::new();
        let p = plan();
        let (store, _) = source_pair(&fake, &p);
        fake.insert(
            "/1.0/storage-pools/pool",
            json!({"name":"pool","driver":"zfs","config":{}}),
        );
        let identity = store.source(&p).unwrap();
        let stage = Stage::new(&store, &p, Side::Source).unwrap();
        fake.insert(&stage.path("inner-1"), stage.receiver(false));
        fake.insert(&stage.path("inner-2"), stage.receiver(false));
        let snapshot = store.read(Part::Inner, "inner-1", &p.snapshot).unwrap();
        fake.insert(&store.path(Part::Inner, "inner-2", &p.snapshot), snapshot);
        let start = Barrier::new(3);
        let active = AtomicBool::new(false);
        let migrations = std::sync::Mutex::new(Vec::new());
        let copy = |id, destination: &str| {
            let mut plan = p.clone();
            plan.instance_id = id;
            plan.destination = destination.into();
            plan.generation = uuid::Uuid::new_v4();
            let stage = Stage::new(&store, &plan, Side::Source).unwrap();
            start.wait();
            let _lease = Lease::take(&store, &plan, super::super::lease::WAIT).unwrap();
            assert!(
                stage
                    .source_with(identity.inner.as_deref().unwrap(), &[], |live, body, _| {
                        assert!(!active.swap(true, Ordering::SeqCst));
                        assert_eq!(live, nested_fleet::volume(id));
                        put_receive(&fake, body, &[(&p.snapshot, 1)]);
                        migrations.lock().unwrap().push(live.to_owned());
                        active.store(false, Ordering::SeqCst);
                        Ok(())
                    })
                    .unwrap()
            );
            stage.ready().unwrap();
        };
        std::thread::scope(|scope| {
            scope.spawn(|| copy(1, "shark"));
            scope.spawn(|| copy(1, "sabre"));
            copy(2, "shark");
        });
        let mut migrations = migrations.into_inner().unwrap();
        migrations.sort();
        assert_eq!(migrations, ["inner-1", "inner-2"]);
    }
}
