//! Unmounted, pair-owned refresh volumes. Only a restored source can be offered,
//! and only an explicit destination snapshot can become a generation.
use super::{
    ActionError, MARK, Part, Plan, Store, Ticket, deadline, digest, incus_error, invalid,
    nested_fleet, replica,
};
use serde_json::{Value, json};
use sha2::{Digest as _, Sha256};
use std::{
    collections::BTreeMap,
    sync::{Arc, Mutex, Weak},
};

type Volume = (String, String, String);
static MIGRATIONS: Mutex<BTreeMap<Volume, Weak<Mutex<()>>>> = Mutex::new(BTreeMap::new());

fn migration_lock(key: Volume) -> Arc<Mutex<()>> {
    let mut locks = MIGRATIONS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    locks.retain(|_, lock| lock.strong_count() != 0);
    let entry = locks.entry(key).or_default();
    entry.upgrade().unwrap_or_else(|| {
        let lock = Arc::new(Mutex::new(()));
        *entry = Arc::downgrade(&lock);
        lock
    })
}

const OWNER: &str = "user.orbit.replica_stage";
const INCOMPLETE: &str = "user.orbit.replica_incomplete";

pub(super) enum Side {
    Source,
    Destination,
}

pub(super) struct Stage<'a> {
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
        let (role, name) = match side {
            Side::Source => {
                let hash = format!("{:x}", Sha256::digest(&plan.destination));
                ("source", format!("inner-stage-src-{id}-{}", &hash[..12]))
            }
            Side::Destination => ("destination", format!("inner-stage-{id}")),
        };
        Ok(Self {
            store,
            plan,
            name,
            owner: json!([role, id, plan.source, plan.destination]).to_string(),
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
                    actual
                        .as_str()
                        .and_then(orbit_incus::parse_size_bytes)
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
        let removed = self.store.local.change::<Value>(
            "DELETE",
            &self.path(&self.name),
            None,
            Some(&tag),
            deadline(600),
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

    fn prepare(&self) -> Result<bool, ActionError> {
        let Some((mut meta, tag)) = self.owned()? else {
            return Ok(false);
        };
        if !self.compatible(&meta) || meta["config"].get(INCOMPLETE).is_some() {
            self.remove()?;
            return Ok(false);
        }
        meta["config"][INCOMPLETE] = json!("true");
        self.update(&self.name, &meta, &tag)?;
        // A retake has the same name but a different ZFS GUID.
        if self.snapshots(&self.name)?.contains(&self.plan.snapshot) {
            self.prune(&self.plan.snapshot)?;
        }
        Ok(true)
    }

    fn receiver(&self, refresh: bool) -> Value {
        let mut config = self.geometry.clone();
        config.insert(OWNER.into(), self.owner.clone());
        config.insert(INCOMPLETE.into(), "true".into());
        json!({"name":self.name, "config":config, "type":"custom","content_type":"filesystem",
            "source":{"type":"migration","mode":"push","live":false,"volume_only":false,"refresh":refresh}})
    }

    fn checked_snapshots(&self, meta: &Value) -> Result<Vec<String>, ActionError> {
        let snapshots = self.snapshots(&self.name)?;
        if !self.compatible(meta)
            || snapshots.len() > 2
            || !snapshots.contains(&self.plan.snapshot)
            || snapshots.iter().any(|name| !super::super::valid_seed(name))
        {
            return Err(invalid());
        }
        Ok(snapshots)
    }

    pub(super) fn ready_snapshots(&self) -> Result<Vec<String>, ActionError> {
        let (meta, _) = self.owned()?.ok_or_else(invalid)?;
        if meta["config"].get(INCOMPLETE).is_some() {
            return Err(invalid());
        }
        self.checked_snapshots(&meta)
    }

    fn finish(&self) -> Result<(), ActionError> {
        let (mut meta, tag) = self.owned()?.ok_or_else(invalid)?;
        self.checked_snapshots(&meta)?;
        meta["config"]
            .as_object_mut()
            .ok_or_else(invalid)?
            .remove(INCOMPLETE);
        self.update(&self.name, &meta, &tag)
    }

    fn sanitize(&self, base_snapshot: Option<&str>) -> Result<(), ActionError> {
        self.owned()?.ok_or_else(invalid)?;
        let seed = &self.plan.snapshot;
        let snapshots = self.snapshots(&self.name)?;
        if !snapshots.contains(seed) {
            return Err(invalid());
        }
        let created = |name: &str| {
            let meta = self.store.read(Part::Inner, &self.name, name)?;
            chrono::DateTime::parse_from_rfc3339(meta["created_at"].as_str().ok_or_else(invalid)?)
                .map_err(|_| invalid())
        };
        let cutoff = created(seed)?;
        let mut previous = None;
        for name in &snapshots {
            if name != seed && super::super::valid_seed(name) {
                let time = created(name)?;
                // Rank only valid, earlier snapshots from this stage. A match outranks recency.
                let rank = (base_snapshot == Some(name.as_str()), time);
                if time < cutoff && previous.is_none_or(|(best, _)| rank > best) {
                    previous = Some((rank, name));
                }
            }
        }
        for name in &snapshots {
            if name != seed && !previous.is_some_and(|(_, prev)| prev == name) {
                self.prune(name)?;
            }
        }
        self.store
            .local
            .volume_restore(
                &self.store.project,
                &self.store.pool,
                &self.name,
                seed,
                &self.owned()?.ok_or_else(invalid)?.1,
                deadline(600),
            )
            .map_err(incus_error)?;
        self.finish()
    }

    pub(super) fn source(
        &self,
        expected: &str,
        base_snapshot: Option<&str>,
    ) -> Result<bool, ActionError> {
        let until = deadline(7000);
        self.source_with(expected, base_snapshot, |live, body| {
            self.store.local.migrate_volume(
                &self.store.project,
                &self.store.pool,
                live,
                body,
                until,
            )
        })
    }

    fn source_with(
        &self,
        expected: &str,
        base_snapshot: Option<&str>,
        mut migrate: impl FnMut(&str, &Value) -> Result<(), orbit_incus::Failure>,
    ) -> Result<bool, ActionError> {
        if self.store.driver()? != "zfs" {
            return Ok(false);
        }
        let live = nested_fleet::volume(self.plan.instance_id);
        let meta = self
            .store
            .local
            .query(&self.path(&live), deadline(30))
            .map_err(incus_error)?;
        if !self.compatible(&meta) {
            return Ok(false);
        }
        let snapshot = self.store.read(Part::Inner, &live, &self.plan.snapshot)?;
        if digest(&snapshot, &self.plan.snapshot)? != expected {
            return Err(invalid());
        }
        // No instance lock during a potentially full local copy. Gateway rechecks both halves.
        let lock = migration_lock((
            self.store.project.clone(),
            self.store.pool.clone(),
            live.clone(),
        ));
        self.copy_local(base_snapshot, |body| {
            // Incus freezes the live filesystem on each attempt, including a cold retry.
            let _guard = lock
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            migrate(&live, body)
        })?;
        Ok(true)
    }

    pub(super) fn copy_local(
        &self,
        base_snapshot: Option<&str>,
        mut migrate: impl FnMut(&Value) -> Result<(), orbit_incus::Failure>,
    ) -> Result<(), ActionError> {
        let refresh = self.prepare()?;
        match migrate(&self.receiver(refresh)) {
            Err(e) if refresh && e.code == "incus.guid_mismatch" => {
                self.remove()?;
                migrate(&self.receiver(false)).map_err(incus_error)?;
            }
            result => result.map_err(incus_error)?,
        }
        self.sanitize(base_snapshot)
    }

    pub(super) fn pull(&self, ticket: &Ticket) -> Result<(), ActionError> {
        if self.store.driver()? != "zfs" {
            return Err(invalid());
        }
        self.receive(|path, body| self.store.receive(ticket, path, body, deadline(7000)))
    }

    pub(super) fn receive(
        &self,
        receive: impl FnOnce(&str, &Value) -> Result<(), ActionError>,
    ) -> Result<(), ActionError> {
        let refresh = self.prepare()?;
        let path = format!(
            "/1.0/storage-pools/{}/volumes/custom?project={}",
            self.store.pool, self.store.project
        );
        receive(&path, &self.receiver(refresh))?;
        self.finish()?;
        self.materialize(&path)
    }

    fn materialize(&self, path: &str) -> Result<(), ActionError> {
        let name = replica::volume(self.plan.generation);
        let mut config = self.geometry.clone();
        config.insert(MARK.into(), self.plan.generation.to_string());
        // A tip copy leaves an internal @copy snapshot blocking the next refresh.
        let body = json!({"name":name,"type":"custom","content_type":"filesystem","config":config,
            "source":{"type":"copy","pool":self.store.pool,"name":format!("{}/{}",self.name,self.plan.snapshot),"volume_only":true}});
        self.store
            .local
            .change("POST", path, Some(&body), None, deadline(1800))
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

#[cfg(test)]
mod tests {
    use super::super::tests::{plan, put_receive, source_pair};
    use super::*;
    use std::sync::{
        Barrier,
        atomic::{AtomicBool, Ordering},
    };

    #[test]
    fn source_serializes_only_migrations_from_the_same_live_volume() {
        let fake = orbit_incus::fake::Fake::new();
        let p = plan();
        let (store, identity) = source_pair(&fake, &p);
        fake.insert(
            "/1.0/storage-pools/pool",
            json!({"name":"pool","driver":"zfs","config":{}}),
        );
        let stage = Stage::new(&store, &p, Side::Source).unwrap();
        fake.insert(&stage.path("inner-1"), stage.receiver(false));
        let key = |live: &str| (store.project.clone(), store.pool.clone(), live.to_owned());
        let start = Barrier::new(2);
        let active = AtomicBool::new(false);
        let copy = |destination: &str| {
            let mut plan = p.clone();
            plan.destination = destination.into();
            let stage = Stage::new(&store, &plan, Side::Source).unwrap();
            start.wait();
            assert!(
                stage
                    .source_with(identity.inner.as_deref().unwrap(), None, |live, body| {
                        assert!(!active.swap(true, Ordering::SeqCst));
                        assert!(migration_lock(key(live)).try_lock().is_err());
                        assert!(migration_lock(key("inner-2")).try_lock().is_ok());
                        put_receive(&fake, body, &[(&p.snapshot, 1)]);
                        active.store(false, Ordering::SeqCst);
                        Ok(())
                    })
                    .unwrap()
            );
        };
        std::thread::scope(|scope| {
            scope.spawn(|| copy("two"));
            copy("three");
        });
        let _other = migration_lock(key("inner-2"));
        assert!(!MIGRATIONS.lock().unwrap().contains_key(&key("inner-1")));
    }
}
