//! A stopped destination base receives only the ordinary scrubbed snapshot.
//! Bridge rebinding and publication always operate on a separate generation.
use super::{
    ActionError, BRIDGE, MARK, Part, Plan, Store, deadline, incus_error, invalid, replica,
};
use serde_json::{Value, json};
use sha2::{Digest as _, Sha256};

const OWNER: &str = "user.orbit.replica_stage";
const INCOMPLETE: &str = "user.orbit.replica_incomplete";

pub(super) struct Stage<'a> {
    store: &'a Store,
    plan: &'a Plan,
    name: String,
    owner: String,
}

impl<'a> Stage<'a> {
    pub(super) fn new(store: &'a Store, plan: &'a Plan) -> Self {
        // Old and new sources can coexist until cleanup after a move. Converge
        // skips private -build containers. The full owner still fences collisions.
        let hash = format!("{:x}", Sha256::digest(&plan.source));
        Self {
            store,
            plan,
            name: format!("replica-stage-{}-{}-build", plan.instance_id, &hash[..12]),
            owner: json!([
                "destination",
                plan.instance_id,
                plan.source,
                plan.destination
            ])
            .to_string(),
        }
    }

    fn path(&self, name: &str) -> String {
        format!("/1.0/instances/{name}?project={}", self.store.project)
    }

    fn read(&self, name: &str) -> Result<Option<(Value, String)>, ActionError> {
        let Some((meta, tag)) = self
            .store
            .local
            .query_tagged::<Value>(&self.path(name), deadline(30))
            .map_err(incus_error)?
        else {
            return Ok(None);
        };
        let config = &meta["config"];
        self.store.isolated(&meta)?;
        if meta["name"] != name
            || meta["type"] != "container"
            || meta["status"] != "Stopped"
            || meta["devices"]
                .as_object()
                .is_none_or(|devices| devices.len() != 1)
            || meta["devices"]["root"]["size"]
                .as_str()
                .and_then(orbit_incus::parse_size_bytes)
                != Some(40 * super::super::GIB)
            || config["security.idmap.isolated"] != "true"
            || config["boot.autostart"] != "false"
        {
            return Err(invalid());
        }
        Ok(Some((
            meta,
            tag.filter(|tag| !tag.is_empty()).ok_or_else(invalid)?,
        )))
    }

    fn owned(&self) -> Result<Option<(Value, String)>, ActionError> {
        let meta = self.read(&self.name)?;
        if let Some((m, _)) = &meta
            && (m["config"][OWNER] != self.owner || m["config"].get(MARK).is_some())
        {
            return Err(invalid());
        }
        Ok(meta)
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
        if self.owned()?.is_some() {
            removed.map_err(incus_error)?;
            return Err(invalid());
        }
        Ok(())
    }

    fn update(&self, name: &str, meta: &Value, tag: &str) -> Result<(), ActionError> {
        self.store
            .local
            .change("PUT", &self.path(name), Some(meta), Some(tag), deadline(60))
            .map_err(incus_error)?;
        Ok(())
    }

    fn prepare(&self, architecture: &Value) -> Result<bool, ActionError> {
        let Some((mut meta, tag)) = self.owned()? else {
            return Ok(false);
        };
        if meta["architecture"] != *architecture {
            return Err(invalid());
        }
        if meta["config"].get(INCOMPLETE).is_some() {
            self.remove()?;
            return Ok(false);
        }
        meta["config"][INCOMPLETE] = json!("true");
        self.update(&self.name, &meta, &tag)?;
        if self.owned()?.ok_or_else(invalid)?.0["config"][INCOMPLETE] != "true" {
            return Err(invalid());
        }
        Ok(true)
    }

    pub(super) fn receive(
        &self,
        mut generation: Value,
        receive: impl FnOnce(&Value) -> Result<(), ActionError>,
        clone_snapshot: impl FnOnce(&Value) -> Result<(), ActionError>,
    ) -> Result<(), ActionError> {
        let arch = &generation["architecture"];
        if arch.as_str().is_none_or(str::is_empty) {
            return Err(invalid());
        }
        let mut base = generation.clone();
        base["name"] = json!(self.name);
        base["config"]
            .as_object_mut()
            .ok_or_else(invalid)?
            .remove(MARK);
        base["config"][OWNER] = json!(self.owner);
        base["config"][INCOMPLETE] = json!("true");
        base["source"]["refresh"] = json!(self.prepare(arch)?);
        receive(&base)?;

        // Incus may keep the destination config on refresh. Never adopt an
        // unmarked receiver or snapshot an unverified container.
        let (mut meta, tag) = self.owned()?.ok_or_else(invalid)?;
        if meta["architecture"] != *arch {
            return Err(invalid());
        }
        if meta["config"][INCOMPLETE] != "true" || meta["config"][BRIDGE] != base["config"][BRIDGE]
        {
            meta["config"][INCOMPLETE] = json!("true");
            meta["config"][BRIDGE] = base["config"][BRIDGE].clone();
            self.update(&self.name, &meta, &tag)?;
        }
        let snapshot = format!("replica-{}", self.plan.generation.simple());
        let path = self.path(&format!("{}/snapshots", self.name));
        self.store
            .local
            .change(
                "POST",
                &path,
                Some(&json!({"name":snapshot,"stateful":false})),
                None,
                deadline(600),
            )
            .map_err(incus_error)?;
        generation["source"] = json!({
            "type": "copy",
            "source": format!("{}/{}", self.name, snapshot),
            "instance_only": true
        });
        clone_snapshot(&generation)?;
        self.finish_generation(&generation)?;

        // Drop the Incus name immediately. ZFS retains the dependent clone's origin.
        let (meta, _) = self.owned()?.ok_or_else(invalid)?;
        if meta["config"][INCOMPLETE] != "true" {
            return Err(invalid());
        }
        self.store
            .local
            .change::<Value>(
                "DELETE",
                &self.store.path(Part::Container, &self.name, &snapshot),
                None,
                None,
                deadline(600),
            )
            .map_err(incus_error)?;
        let (mut meta, tag) = self.owned()?.ok_or_else(invalid)?;
        meta["config"]
            .as_object_mut()
            .ok_or_else(invalid)?
            .remove(INCOMPLETE);
        self.update(&self.name, &meta, &tag)?;
        let (ready, _) = self.owned()?.ok_or_else(invalid)?;
        if ready["config"].get(INCOMPLETE).is_some()
            || ready["config"][BRIDGE] != base["config"][BRIDGE]
        {
            return Err(invalid());
        }
        Ok(())
    }

    fn finish_generation(&self, expected: &Value) -> Result<(), ActionError> {
        let name = replica::container(self.plan.generation);
        let (mut meta, tag) = self.read(&name)?.ok_or_else(invalid)?;
        if meta["config"][MARK] != self.plan.generation.to_string()
            || meta["config"][BRIDGE] != expected["config"][BRIDGE]
            || meta["architecture"] != expected["architecture"]
            || !self
                .store
                .local
                .query::<Vec<String>>(&self.path(&format!("{name}/snapshots")), deadline(30))
                .map_err(incus_error)?
                .is_empty()
        {
            return Err(invalid());
        }
        // Some Incus copy paths merge the source's user keys.
        let config = meta["config"].as_object_mut().ok_or_else(invalid)?;
        if config.remove(OWNER).is_some() | config.remove(INCOMPLETE).is_some() {
            self.update(&name, &meta, &tag)?;
            let (saved, _) = self.read(&name)?.ok_or_else(invalid)?;
            if saved["config"].get(OWNER).is_some()
                || saved["config"].get(INCOMPLETE).is_some()
                || saved["config"][MARK] != expected["config"][MARK]
                || saved["config"][BRIDGE] != expected["config"][BRIDGE]
            {
                return Err(invalid());
            }
        }
        Ok(())
    }
}
