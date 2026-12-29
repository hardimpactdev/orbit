//! Sealed Incus snapshot relay. Neither peer receives authority over the other's Incus
//! project. The only reachable object is the one offered by the source for this generation.
use super::{
    Context, FLAVOR,
    copy::{self, Stopped},
    incus::{self, incus_error},
    instances,
    nested::{FeatureMemory, pool_driver, zfs_volume_lock},
};
mod inner;
mod lease;
mod relay;
mod root;
use crate::executor::instance_lock::{self, Guard};
use inner::{Side, Stage, source_identity};
use lease::Lease;
use orbit_incus::{Local, State, VolumeRequest};
use orbit_proto::{
    ActionError,
    create_failure::{MEMORY_INSUFFICIENT, SNAPSHOT_MISSING},
    nested_fleet,
    replica::{
        self, Identity, InnerTransfer, Offer, Order, Part, Plan, Probe, StagedInner, Step, Verified,
    },
    seal,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest as _, Sha256};
use std::{
    collections::BTreeMap,
    net::Ipv4Addr,
    process::Command,
    time::{Duration, Instant},
};
use zeroize::Zeroizing;

pub(super) const MARK: &str = "user.orbit.replica";
const BRIDGE: &str = "user.orbit.replica_bridge";
const INVALID: &str = "instance.replica_invalid";
fn invalid() -> ActionError {
    ActionError::coded(
        INVALID,
        "Incomplete, changed or foreign replica generation.",
    )
}
fn stale() -> ActionError {
    ActionError::coded(
        "instance.replica_stale",
        "The source stage holds another seed than the selected one.",
    )
}
fn lan_error() -> ActionError {
    ActionError::coded(
        "instance.replica_lan",
        "Replication requires a direct private Ethernet route on both Nodes.",
    )
}
/// The size a volume or its snapshot names, in bytes. None when it names none.
fn size_bytes(meta: &Value) -> Option<u64> {
    meta["config"]["size"]
        .as_str()
        .and_then(orbit_incus::parse_size_bytes)
}
fn deadline(s: u64) -> Instant {
    Instant::now() + Duration::from_secs(s)
}

fn ip(args: &[&str]) -> Result<Value, ActionError> {
    let out = Command::new("ip")
        .args(args)
        .output()
        .map_err(|_| lan_error())?;
    if !out.status.success() {
        return Err(lan_error());
    }
    let mut list: Vec<Value> = serde_json::from_slice(&out.stdout).map_err(|_| lan_error())?;
    if list.len() != 1 {
        return Err(lan_error());
    }
    list.pop().ok_or_else(lan_error)
}

fn direct(
    route: &Value,
    link: &Value,
    peer: Ipv4Addr,
    expected: Option<Ipv4Addr>,
) -> Result<Ipv4Addr, ActionError> {
    let local: Ipv4Addr = route["prefsrc"]
        .as_str()
        .and_then(|s| s.parse().ok())
        .ok_or_else(lan_error)?;
    let dev = route["dev"].as_str().ok_or_else(lan_error)?;
    if !peer.is_private()
        || !local.is_private()
        || local == peer
        || expected.is_some_and(|v| v != local)
        || route["dst"] != peer.to_string()
        || route.get("gateway").is_some()
        || route.get("via").is_some()
        || link["ifname"] != dev
        || link["link_type"] != "ether"
        || !matches!(
            link.pointer("/linkinfo/info_kind").and_then(Value::as_str),
            None | Some("bridge" | "bond" | "vlan" | "veth" | "team")
        )
        || dev.starts_with("wg")
        || dev.starts_with("orbit")
    {
        return Err(lan_error());
    }
    Ok(local)
}

fn route(peer: Ipv4Addr, expected: Option<Ipv4Addr>) -> Result<Ipv4Addr, ActionError> {
    let route = ip(&["-j", "-4", "route", "get", &peer.to_string()])?;
    let dev = route["dev"].as_str().ok_or_else(lan_error)?;
    let link = ip(&["-j", "-d", "link", "show", "dev", dev])?;
    direct(&route, &link, peer, expected)
}

struct Store {
    local: Local,
    socket: Option<String>,
    project: String,
    pool: String,
}

impl Store {
    fn new(ctx: &Context, nested: bool) -> Result<Self, ActionError> {
        if !crate::executor::role::installed_roles(&ctx.roles.role_marks())
            .iter()
            .any(|r| r == "app-dev")
            || nested && !instances::hosts_nested(&ctx.roles)
        {
            return Err(invalid());
        }
        Ok(Self::storage(ctx, nested))
    }

    // Revocation and removal of an owned generation must still work after role withdrawal.
    fn storage(ctx: &Context, nested: bool) -> Self {
        Self {
            local: Local::default(),
            socket: None,
            project: if nested {
                super::nested_project(&ctx.roles)
            } else {
                super::project(&ctx.roles)
            },
            pool: instances::pool(&ctx.roles, FLAVOR),
        }
    }

    fn path(&self, part: Part, name: &str, snapshot: &str) -> String {
        let prefix = match part {
            Part::Container => format!("/1.0/instances/{name}"),
            Part::Inner => format!("/1.0/storage-pools/{}/volumes/custom/{name}", self.pool),
        };
        format!("{prefix}/snapshots/{snapshot}?project={}", self.project)
    }

    fn read(&self, part: Part, name: &str, snapshot: &str) -> Result<Value, ActionError> {
        self.local
            .query_optional(&self.path(part, name, snapshot), deadline(30))
            .map_err(incus_error)?
            .ok_or_else(|| {
                ActionError::coded(
                    "instance.default_seed_unpaired",
                    "The selected seed snapshot is missing.",
                )
                .with_step(SNAPSHOT_MISSING)
            })
    }

    fn identity(
        &self,
        container: &str,
        volume: Option<&str>,
        snapshot: &str,
        source: bool,
    ) -> Result<Identity, ActionError> {
        let root = self.read(Part::Container, container, snapshot)?;
        if root["stateful"] != false {
            return Err(invalid());
        }
        if source {
            let device = &root["devices"][nested_fleet::DEVICE];
            match volume {
                Some(name)
                    if device["source"] == name
                        && device["pool"] == self.pool
                        && device["path"] == nested_fleet::MOUNT => {}
                None if device.is_null() => {}
                _ => return Err(invalid()),
            }
        } else {
            self.isolated(&root)?;
        }
        let inner = volume
            .map(|name| -> Result<String, ActionError> {
                let digest = digest(&self.read(Part::Inner, name, snapshot)?, snapshot)?;
                // Incus can report the same metadata for a retaken snapshot. A published copy keeps its recorded digest.
                if source && self.driver()? == "zfs" {
                    let guid = self.guids(name)?.remove(snapshot).ok_or_else(stale)?;
                    return Ok(source_identity(&digest, &guid));
                }
                Ok(digest)
            })
            .transpose()?;
        Ok(Identity {
            container: digest(&root, snapshot)?,
            inner,
        })
    }

    // Check what Incus actually saved. A copy can inherit devices omitted from the request.
    fn isolated(&self, snapshot: &Value) -> Result<(), ActionError> {
        let devices = snapshot["devices"].as_object().ok_or_else(invalid)?;
        let root = devices.get("root").ok_or_else(invalid)?;
        if snapshot["profiles"] != json!([])
            || root["type"] != "disk"
            || root["pool"] != self.pool
            || root["path"] != "/"
            || root.get("source").is_some()
            || devices
                .iter()
                .any(|(key, device)| key != "root" && device["type"] != "none")
        {
            return Err(invalid());
        }
        Ok(())
    }

    fn source(&self, p: &Plan) -> Result<Identity, ActionError> {
        let identity = self.identity(
            &super::container_name(p.instance_id),
            p.nested
                .as_ref()
                .map(|_| nested_fleet::volume(p.instance_id))
                .as_deref(),
            &p.snapshot,
            true,
        )?;
        if let Some(fleet) = &p.nested {
            self.seed_fits(p, fleet)?;
        }
        Ok(identity)
    }

    /// Every copy of the seed is made at the plan's size, and Incus would shrink the file system of a larger seed to it.
    /// Only a ZFS pool sizes the inner volume, and a seed that names no size cannot be shown to be larger.
    fn seed_fits(&self, p: &Plan, fleet: &nested_fleet::NestedFleet) -> Result<(), ActionError> {
        if self.driver()? != "zfs" {
            return Ok(());
        }
        let volume = nested_fleet::volume(p.instance_id);
        let seed = self.read(Part::Inner, &volume, &p.snapshot)?;
        let wanted = fleet.inner_size();
        let limit = orbit_incus::parse_size_bytes(wanted).ok_or_else(invalid)?;
        if size_bytes(&seed).is_some_and(|size| size > limit) {
            let size = seed["config"]["size"].as_str().unwrap_or_default();
            return Err(ActionError::coded(
                "instance.replica_size",
                format_args!(
                    "The inner seed {volume}/{} is {size}, larger than the Project's nested_fleet.inner_size of {wanted}. An inner volume never shrinks: raise inner_size to at least the size of {volume}.",
                    p.snapshot
                ),
            ));
        }
        Ok(())
    }

    /// The ZFS GUID of every snapshot of an inner volume, by snapshot name.
    fn guids(&self, volume: &str) -> Result<BTreeMap<String, String>, ActionError> {
        let history = self.history(volume)?.into_iter();
        Ok(history
            .filter_map(|s| s.seed.map(|seed| (seed, s.guid)))
            .collect())
    }

    /// What ZFS knows about the snapshots of an inner volume, oldest first. Incus does not report it.
    fn history(&self, volume: &str) -> Result<Vec<ZfsSnapshot>, ActionError> {
        #[cfg(test)]
        if self.socket.is_some() {
            return tests::fake_history(self, volume);
        }
        let pool: Value = self
            .local
            .query(&format!("/1.0/storage-pools/{}", self.pool), deadline(30))
            .map_err(incus_error)?;
        let root = pool["config"]["zfs.pool_name"]
            .as_str()
            .filter(|root| !root.is_empty() && !root.starts_with('-'))
            .ok_or_else(invalid)?;
        let dataset = format!("{root}/custom/{}_{volume}", self.project);
        let mut command = orbit_command::BoundedCommand::new("zfs", Duration::from_secs(60));
        command.args(["get", "-H", "-p", "-d", "1", "-t", "snapshot"]);
        command.args([
            "-o",
            "name,property,value",
            "guid,createtxg,clones",
            &dataset,
        ]);
        let failed = || {
            ActionError::coded(
                "instance.replica_zfs",
                "Cannot read the ZFS GUIDs of the inner volume.",
            )
        };
        let out = command.run().map_err(|_| failed())?;
        if !out.success() || out.stdout_truncated {
            return Err(failed());
        }
        let text = std::str::from_utf8(&out.stdout).map_err(|_| failed())?;
        parse_history(&dataset, text).ok_or_else(failed)
    }

    fn driver(&self) -> Result<String, ActionError> {
        Ok(pool_driver(&self.pool, self.socket.as_deref()).map_err(incus_error)?)
    }

    fn capacity(&self, ctx: &Context, p: &Plan) -> Result<(), ActionError> {
        let space = self
            .local
            .pool_space(&self.pool, deadline(30))
            .map_err(incus_error)?;
        check_capacity(
            &ctx.roles,
            p.nested.as_ref(),
            super::host_mem_bytes(),
            space.total.saturating_sub(space.used),
        )
    }

    fn instance(&self, name: &str) -> Result<Option<incus::Present>, ActionError> {
        #[cfg(test)]
        if self.socket.is_some() {
            return tests::staged_instance(self, name);
        }
        Ok(incus::instance(&self.project, name)?)
    }

    fn owned(&self, name: &str, p: &Plan) -> Result<(), ActionError> {
        let c = self.instance(name)?.ok_or_else(invalid)?;
        if c.status != "Stopped" || c.config.get(MARK) != Some(&p.generation.to_string()) {
            return Err(invalid());
        }
        Ok(())
    }

    fn hold_source(&self, p: &Plan, expected: &Identity) -> Result<Guard, ActionError> {
        let hold = instance_lock::hold_preserving_activity(p.instance_id);
        if self.source(p)? != *expected {
            return Err(stale());
        }
        Ok(hold)
    }

    fn stage_root(
        &self,
        p: &Plan,
        expected: &Identity,
        mode: Option<InnerTransfer>,
    ) -> Result<String, ActionError> {
        let hold = self.hold_source(p, expected)?;
        let name = replica::container(p.generation);
        let source = super::container_name(p.instance_id);
        let root = self.read(Part::Container, &source, &p.snapshot)?;
        let mut devices = serde_json::Map::new();
        for (key, device) in root["devices"].as_object().ok_or_else(invalid)? {
            if device["path"] != "/" {
                devices.insert(key.clone(), json!({"type":"none"}));
            }
        }
        devices.insert(
            "root".into(),
            json!({"type":"disk","path":"/","pool":self.pool}),
        );
        let body = json!({"name":name,"type":"container","profiles":[],"devices":devices,
            "config":{(MARK):p.generation,"boot.autostart":"false","security.idmap.isolated":"true"},
            "source":{"type":"copy","source":format!("{source}/{}",p.snapshot),"instance_only":true}});
        self.local
            .change(
                "POST",
                &format!("/1.0/instances?project={}", self.project),
                Some(&body),
                None,
                deadline(600),
            )
            .map_err(incus_error)?;
        self.owned(&name, p)?;
        if p.nested.is_some() && mode != Some(InnerTransfer::ZfsRefresh) {
            self.stage_inner(p, hold, Part::Container)?;
        }
        Ok(name)
    }

    // Eager staging can release the source after the clone. Fallback holds it through the snapshot.
    fn stage_inner(&self, p: &Plan, hold: Guard, part: Part) -> Result<(), ActionError> {
        let fleet = p.nested.as_ref().ok_or_else(invalid)?;
        let name = replica::volume(p.generation);
        let driver = self.driver()?;
        let mut config = super::nested::volume_config(&driver, fleet)?;
        config.insert(MARK.into(), p.generation.to_string());
        let snapshot = format!("{}/{}", nested_fleet::volume(p.instance_id), p.snapshot);
        let body = json!({"name":name, "type":"custom","content_type":"filesystem","config":config,
            "source":{"type":"copy","pool":self.pool,"name":snapshot,"volume_only":true}});
        let path = format!(
            "/1.0/storage-pools/{}/volumes/custom?project={}",
            self.pool, self.project
        );
        zfs_volume_lock(&driver, &self.pool, "stage_inner", || {
            self.local
                .change("POST", &path, Some(&body), None, deadline(1800))
        })
        .map_err(incus_error)?;
        self.volume_owned(p, &name)?;
        if part == Part::Container {
            drop(hold);
        }
        self.local
            .volume_snapshot_create(&self.project, &self.pool, &name, &p.snapshot, deadline(600))
            .map_err(incus_error)?;
        Ok(())
    }

    fn prepare_inner(
        &self,
        p: &Plan,
        expected: &Identity,
        refresh: Option<InnerTransfer>,
        ancestors: Option<&[String]>,
    ) -> Result<Prepared, ActionError> {
        let name = replica::volume(p.generation);
        if refresh.is_some() {
            // Without ancestors the order comes from an older Hub, which neither tracks nor serializes the shared stage.
            if let Some(ancestors) = ancestors {
                let lease = Lease::take(self, p, lease::WAIT)?;
                let stage = Stage::new(self, p, Side::Source)?;
                let seed = expected.inner.as_deref().ok_or_else(invalid)?;
                if stage.source(&lease, seed, ancestors)? {
                    stage.ready()?;
                    return Ok((stage.name, Some(InnerTransfer::ZfsRefresh), Some(lease)));
                }
            }
            // An earlier source or Hub may already have staged the snapshot.
            if !self.has_volume(&name)? {
                self.stage_inner(p, self.hold_source(p, expected)?, Part::Inner)?;
                return Ok((name, None, None));
            }
        }
        self.volume_owned(p, &name)?;
        Ok((name, None, None))
    }

    // Bind the receipt to the selected seed. A retake can replace it without changing its name while the root is in
    // flight. The stage's other seeds serve other destinations and are no part of this generation.
    fn staged_inner(
        &self,
        p: &Plan,
        mode: Option<InnerTransfer>,
    ) -> Result<(String, StagedInner), ActionError> {
        let name = match mode {
            Some(InnerTransfer::ZfsRefresh) => {
                let stage = Stage::new(self, p, Side::Source)?;
                stage.ready()?;
                stage.name
            }
            None => {
                let name = replica::volume(p.generation);
                self.volume_owned(p, &name)?;
                name
            }
        };
        let mut snapshot_digest =
            digest(&self.read(Part::Inner, &name, &p.snapshot)?, &p.snapshot)?;
        if mode.is_some() {
            let guid = self.guids(&name)?.remove(&p.snapshot).ok_or_else(stale)?;
            snapshot_digest = source_identity(&snapshot_digest, &guid);
        }
        Ok((
            name,
            StagedInner {
                generation: p.generation,
                inner_transfer: mode,
                snapshot_digest,
                zfs_lock: None,
            },
        ))
    }

    /// Prepares the inner volume apart from its offer. The generation keeps the source stage until that offer.
    fn stage(
        &self,
        p: &Plan,
        expected: &Identity,
        ancestors: Option<&[String]>,
    ) -> Result<StagedInner, ActionError> {
        let refresh = Some(InnerTransfer::ZfsRefresh);
        let (_, mode, lease) = self.prepare_inner(p, expected, refresh, ancestors)?;
        let (_, staged) = self.staged_inner(p, mode)?;
        if let Some(lease) = lease {
            lease.keep();
        }
        Ok(staged)
    }

    fn reopen_inner(&self, p: &Plan, staged: &StagedInner) -> Result<Prepared, ActionError> {
        if staged.generation != p.generation {
            return Err(invalid());
        }
        // The generation holds the stage since its staging. After an agent restart, take it again and check it anew.
        let lease = staged
            .inner_transfer
            .map(|_| Lease::take(self, p, lease::WAIT))
            .transpose()?;
        let (name, actual) = self.staged_inner(p, staged.inner_transfer)?;
        if &actual != staged {
            return Err(stale());
        }
        Ok((name, staged.inner_transfer, lease))
    }

    /// Waits on the offered migration on a thread of its own, which frees the source stage once Incus is done with it.
    fn watch(&self, p: &Plan, part: Part, operation: &str, lease: Option<Lease>) {
        let (local, watched, until) = (
            self.local.clone(),
            operation.to_owned(),
            Instant::now() + relay::TRANSFER,
        );
        let sending = lease.map(|lease| lease.send(operation));
        relay::watch((p.generation, part), operation, move || {
            let result = local.finish_migration(&watched, until);
            if let Some(sending) = sending {
                if ended(&local, &watched, &result) {
                    sending.end();
                } else {
                    // The result is unknown and Finish reports it now. The stage waits for Incus.
                    let _ = std::thread::Builder::new()
                        .name("replica-stop".into())
                        .spawn(move || {
                            stop(&local, &watched, None);
                            sending.end();
                        });
                }
            }
            result
        });
    }

    /// The unfinished Incus operations on the source stage: a send or a refresh an earlier agent process started, or
    /// one whose end this one never saw.
    fn stage_operations(&self, p: &Plan) -> Result<Vec<String>, ActionError> {
        let listed: BTreeMap<String, Vec<Value>> = self
            .local
            .query(
                &format!("/1.0/operations?project={}&recursion=1", self.project),
                deadline(30),
            )
            .map_err(incus_error)?;
        let stage = format!(
            "/1.0/storage-pools/{}/volumes/custom/{}",
            self.pool,
            inner::source_stage(p.instance_id)
        );
        let uses_stage = |url: &Value| {
            let path = url.as_str().unwrap_or_default();
            let path = path.split_once('?').map_or(path, |(path, _)| path);
            path.strip_prefix(&stage)
                .is_some_and(|rest| rest.is_empty() || rest.starts_with('/'))
        };
        let mut found = Vec::new();
        for operation in listed.values().flatten().filter(|o| !finished(o)) {
            let resources = operation["resources"].as_object();
            if resources
                .into_iter()
                .flat_map(|r| r.values())
                .filter_map(Value::as_array)
                .flatten()
                .any(uses_stage)
            {
                let id = operation["id"].as_str().ok_or_else(invalid)?;
                found.push(format!("/1.0/operations/{id}"));
            }
        }
        Ok(found)
    }

    /// Cancels what still uses the source stage and waits until Incus ended it. Call it only with the lease, when no
    /// generation can own such an operation any more.
    fn quiet_stage(&self, p: &Plan, until: Instant) -> Result<(), ActionError> {
        loop {
            let operations = self.stage_operations(p)?;
            if operations.is_empty() {
                return Ok(());
            }
            tracing::warn!(
                instance = p.instance_id,
                count = operations.len(),
                "stopping Incus operations left on the source stage"
            );
            for operation in &operations {
                let _ = self
                    .local
                    .change::<Value>("DELETE", operation, None, None, deadline(10));
            }
            if self.stage_operations(p)?.is_empty() {
                return Ok(());
            }
            let left = until.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return Err(lease::busy());
            }
            std::thread::sleep(left.min(Duration::from_secs(1)));
        }
    }

    /// Removes the shared stage, unless a generation uses it. The Hub asks once no destination is enabled.
    fn remove_source_stage(&self, p: &Plan) -> Result<(), ActionError> {
        let _lease = Lease::take(self, p, Duration::ZERO)?;
        Stage::new(self, p, Side::Source)?.remove()
    }

    /// Frees the source stage of a cancelled generation once Incus stopped reading it. An error keeps the Hub's
    /// cleanup pending.
    fn cancel_send(&self, p: &Plan, wait: Duration) -> Result<(), ActionError> {
        match lease::holder(self, p) {
            lease::Holder::Other => return Ok(()),
            lease::Holder::Sending(operation) => {
                if !stop(&self.local, &operation, Some(Instant::now() + wait)) {
                    return Err(lease::busy());
                }
                lease::end(self, p);
            }
            // Staged and never offered, or an earlier agent process held it. Incus knows whether something still runs.
            lease::Holder::Idle => drop(Lease::take(self, p, Duration::ZERO)?),
        }
        Ok(())
    }

    fn scrub_stage(&self, ctx: &Context, p: &Plan, name: &str) -> Result<(), ActionError> {
        let mut fs = copy::Container {
            project: &self.project,
            name,
        };
        manifest(&mut fs, &ctx.roles.prefix, p)?;
        scrub(&mut fs, &ctx.roles.prefix)?;
        super::github::remove_pushed_credentials(
            &self.local,
            &ctx.roles.prefix,
            &self.project,
            name,
        )?;
        super::snapshot(&self.project, name, &p.snapshot, State::Present)?;
        Ok(())
    }

    fn pull(&self, ctx: &Context, p: &Plan, part: Part, offer: Offer) -> Result<(), ActionError> {
        let ticket = Ticket::open(ctx, &offer)?;
        let (url, body) = self.pull_request(p, part, &ticket, &offer.operation, &self.driver()?)?;
        route(p.source_ip, p.destination_ip)?;
        self.receive(&ticket, &url, &body, deadline(7000))
    }

    // Connect before the Incus offer expires. A slow relay must leave local ZFS starts free.
    fn receive(
        &self,
        ticket: &Ticket,
        url: &str,
        body: &Value,
        until: Instant,
    ) -> Result<(), ActionError> {
        let (operation, secrets) = self.local.migration_sink(url, body, until).map_err(|e| {
            ActionError::coded(
                e.code,
                format_args!("Incus could not open the {:?} receiver.", ticket.part),
            )
        })?;
        let result = relay::bridge(ticket, &operation, &secrets, until).and_then(|()| {
            self.local.finish_migration(&operation, until).map_err(|e| {
                ActionError::coded(
                    e.code,
                    format_args!("Incus could not receive the {:?} snapshot.", ticket.part),
                )
            })
        });
        if result.is_err() {
            // A failed handshake can leave Incus waiting for a socket that will never arrive.
            let _ = self
                .local
                .change::<Value>("DELETE", &operation, None, None, deadline(10));
        }
        result
    }

    fn finish(
        &self,
        ctx: &Context,
        p: &Plan,
        part: Part,
        operation: &str,
    ) -> Result<(), ActionError> {
        self.finish_within(ctx, p, part, operation, Duration::from_secs(60))
    }

    fn finish_within(
        &self,
        ctx: &Context,
        p: &Plan,
        part: Part,
        operation: &str,
        wait: Duration,
    ) -> Result<(), ActionError> {
        let (result, receipt) = match relay::settled((p.generation, part), operation, wait)? {
            // Never read a 404 here as success: the outcome is unknown.
            relay::Source::Unwatched => (
                self.local
                    .finish_migration(operation, Instant::now() + wait),
                None,
            ),
            relay::Source::Running => (
                Err(orbit_incus::Failure {
                    code: "incus.operation_timeout",
                    detail: "snapshot migration failed (timeout)".into(),
                }),
                None,
            ),
            relay::Source::Finished(result, receipt) => (result, Some(receipt)),
        };
        // An operation that may still run keeps the source stage.
        if part == Part::Inner && ended(&self.local, operation, &result) {
            lease::end(self, p);
        }
        let relay_was_active = relay::close(&ctx.roles, p.generation, Some((part, operation)))?;
        if let Some(receipt) = receipt {
            receipt.consume();
        }
        result.map_err(|e| {
            tracing::warn!(
                code = e.code,
                detail = %e.detail,
                relay_was_active,
                "replica source migration did not finish"
            );
            ActionError::coded(e.code, e.detail)
        })
    }

    fn pull_request(
        &self,
        p: &Plan,
        part: Part,
        ticket: &Ticket,
        operation: &str,
        driver: &str,
    ) -> Result<(String, Value), ActionError> {
        let source = ticket.source(p, part, operation)?;
        let (url, body) = match part {
            Part::Container => {
                let mut disk = json!({"type":"disk","path":"/","pool":self.pool});
                if driver == "zfs" {
                    disk["size"] = json!("40GiB");
                }
                (
                    format!("/1.0/instances?project={}", self.project),
                    json!({
                        "name":replica::container(p.generation),"type":"container","profiles":[],
                        "architecture":ticket.architecture,
                        "config":{(MARK):p.generation,(BRIDGE):ticket.bridge,"security.idmap.isolated":"true","boot.autostart":"false"},
                        "devices":{"root":disk},"source":source
                    }),
                )
            }
            Part::Inner => {
                let mut config =
                    super::nested::volume_config(driver, p.nested.as_ref().ok_or_else(invalid)?)?;
                config.insert(MARK.into(), p.generation.to_string());
                (
                    format!(
                        "/1.0/storage-pools/{}/volumes/custom?project={}",
                        self.pool, self.project
                    ),
                    json!({
                        "type":"custom","content_type":"filesystem","name":replica::volume(p.generation),
                        "config":config,"source":source
                    }),
                )
            }
        };
        Ok((url, body))
    }

    fn verify(&self, ctx: &Context, p: &Plan, new: Ipv4Addr) -> Result<Verified, ActionError> {
        let name = replica::container(p.generation);
        self.owned(&name, p)?;
        let mut fs = copy::Container {
            project: &self.project,
            name: &name,
        };
        manifest(&mut fs, &ctx.roles.prefix, p)?;
        let config = incus::instance(&self.project, &name)?
            .ok_or_else(invalid)?
            .config;
        let old = config
            .get(BRIDGE)
            .and_then(|v| v.parse().ok())
            .ok_or_else(invalid)?;
        rebind_bridge(&self.project, &name, old, new)?;
        let volume = p.nested.as_ref().map(|_| replica::volume(p.generation));
        if let Some(v) = &volume {
            self.volume_owned(p, v)?;
            self.local
                .volume_snapshot_create(&self.project, &self.pool, v, &p.snapshot, deadline(600))
                .map_err(incus_error)?;
        }
        super::snapshot(&self.project, &name, &p.snapshot, State::Present)?;
        let identity = self.identity(&name, volume.as_deref(), &p.snapshot, false)?;
        Ok(Verified {
            generation: p.generation,
            identity,
        })
    }

    fn has_volume(&self, name: &str) -> Result<bool, ActionError> {
        Ok(self
            .local
            .volume_names(&self.project, &self.pool, deadline(30))
            .map_err(incus_error)?
            .iter()
            .any(|v| v == name))
    }

    fn volume_owned(&self, p: &Plan, v: &str) -> Result<(), ActionError> {
        let meta: Value = self
            .local
            .query(
                &format!(
                    "/1.0/storage-pools/{}/volumes/custom/{v}?project={}",
                    self.pool, self.project
                ),
                deadline(30),
            )
            .map_err(incus_error)?;
        if meta["config"][MARK] != p.generation.to_string()
            || meta["config"]["security.shifted"] != "true"
        {
            return Err(invalid());
        }
        Ok(())
    }

    fn cleanup(&self, p: &Plan, expected: Option<&Identity>) -> Result<(), ActionError> {
        if expected.is_some_and(|id| !id.complete(p.nested.is_some())) {
            return Err(invalid());
        }
        // Check all surviving resources before deleting either half. Missing halves are already
        // clean, including when a previous order stopped after the first delete.
        let verify = |part, name: &str, snapshots: &[String], digest_wanted: Option<&str>| {
            if snapshots.iter().any(|s| s != &p.snapshot) {
                return Err(invalid());
            }
            if let Some(wanted) = digest_wanted {
                let meta = self.read(part, name, &p.snapshot)?;
                if digest(&meta, &p.snapshot)? != wanted {
                    return Err(invalid());
                }
            }
            Ok(())
        };
        let name = replica::container(p.generation);
        let container = self.instance(&name)?;
        if let Some(c) = &container {
            self.owned(&name, p)?;
            verify(
                Part::Container,
                &name,
                &c.snapshots,
                expected.map(|i| i.container.as_str()),
            )?;
        }
        let v = replica::volume(p.generation);
        let volume = p.nested.is_some() && self.has_volume(&v)?;
        if volume {
            self.volume_owned(p, &v)?;
            let snapshots = self
                .local
                .volume_snapshot_list(&self.project, &self.pool, &v, deadline(30))
                .map_err(incus_error)?;
            verify(
                Part::Inner,
                &v,
                &snapshots,
                expected.and_then(|i| i.inner.as_deref()),
            )?;
        }
        if container.is_some() {
            self.local
                .delete_instance(&self.project, &name, deadline(600))
                .map_err(incus_error)?;
        }
        if volume {
            let request = VolumeRequest {
                project: self.project.clone(),
                pool: self.pool.clone(),
                name: v,
                state: State::Absent,
                timeout_ms: 600_000,
                with_snapshots: true,
                socket: self.socket.clone(),
                ..Default::default()
            };
            zfs_volume_lock(&self.driver()?, &self.pool, "remove_generation", || {
                orbit_incus::volume_ensure(&request)
            })
            .map_err(incus_error)?;
        }
        Ok(())
    }
}

/// The prepared volume, how the peer receives it and, for the source stage, the lease on it.
type Prepared = (String, Option<InnerTransfer>, Option<Lease>);

/// Whether an Incus operation has ended. Incus keeps a cancelled one in `Cancelling` (104) until its work stopped.
fn finished(operation: &Value) -> bool {
    matches!(operation["status_code"].as_u64(), Some(200 | 400 | 401))
}

/// Whether the wait that answered `result` proves that `operation` ended. A lost connection, a timeout and an answer
/// that makes no sense prove nothing, so ask Incus again. It forgets an operation only after its end or its own.
fn ended(local: &Local, operation: &str, result: &Result<(), orbit_incus::Failure>) -> bool {
    match result {
        Ok(()) => true,
        Err(e) if e.code == orbit_incus::OPERATION_GONE => true,
        Err(_) => local
            .query_optional::<Value>(operation, deadline(30))
            .is_ok_and(|found| found.is_none_or(|o| finished(&o))),
    }
}

/// Cancels `operation` until it ended. Answers false when it still runs at `until`.
fn stop(local: &Local, operation: &str, until: Option<Instant>) -> bool {
    let mut pause = Duration::from_millis(100);
    loop {
        let _ = local.change::<Value>("DELETE", operation, None, None, deadline(10));
        let found = local.query_optional::<Value>(operation, deadline(30));
        if found.is_ok_and(|found| found.is_none_or(|o| finished(&o))) {
            return true;
        }
        if until.is_some_and(|until| Instant::now() >= until) {
            return false;
        }
        std::thread::sleep(pause);
        pause = (pause * 2).min(Duration::from_secs(10));
    }
}

/// A snapshot as ZFS has it.
#[derive(Clone, Debug, PartialEq, Eq)]
struct ZfsSnapshot {
    /// Its Incus name. Incus keeps a deleted snapshot that a clone still needs under a name of its own.
    seed: Option<String>,
    guid: String,
    order: u64,
    /// Another volume is a clone of it, so ZFS cannot remove it.
    pinned: bool,
}

fn parse_history(dataset: &str, out: &str) -> Option<Vec<ZfsSnapshot>> {
    let mut properties = BTreeMap::<&str, BTreeMap<&str, &str>>::new();
    for line in out.lines() {
        let mut fields = line.splitn(3, '\t');
        let (name, property) = (fields.next()?, fields.next()?);
        properties
            .entry(name)
            .or_default()
            .insert(property, fields.next()?);
    }
    let mut history = Vec::new();
    for (name, values) in properties {
        let snapshot = name.strip_prefix(dataset)?.strip_prefix('@')?;
        history.push(ZfsSnapshot {
            seed: snapshot.strip_prefix("snapshot-").map(str::to_owned),
            guid: (*values.get("guid")?).to_owned(),
            order: values.get("createtxg")?.parse().ok()?,
            pinned: !matches!(*values.get("clones")?, "" | "-"),
        });
    }
    history.sort_by_key(|s| s.order);
    Some(history)
}

fn check_capacity(
    settings: &super::Settings,
    nested: Option<&nested_fleet::NestedFleet>,
    host_ram: Option<u64>,
    free: u64,
) -> Result<(), ActionError> {
    let inner = match nested {
        Some(fleet) => {
            check_memory(&FeatureMemory::resolve(settings, fleet)?, host_ram)?;
            orbit_incus::parse_size_bytes(fleet.inner_size()).ok_or_else(invalid)?
        }
        None => 0,
    };
    // A refresh never reclaims its predecessor to make room for an incoming generation.
    if free < inner.saturating_add(40 * super::GIB) {
        return Err(capacity_error());
    }
    Ok(())
}

pub(super) fn check_memory(
    memory: &FeatureMemory,
    host_ram: Option<u64>,
) -> Result<(), ActionError> {
    match host_ram {
        Some(ram) if memory.bytes < ram => Ok(()),
        Some(_) => Err(capacity_error().with_step(MEMORY_INSUFFICIENT)),
        // Unknown memory proves nothing about the node.
        None => Err(capacity_error()),
    }
}

fn capacity_error() -> ActionError {
    ActionError::coded(
        "instance.replica_capacity",
        "Destination lacks memory or pool space for this generation.",
    )
}

// Only change the outer proxy address. Inner guest addresses and workspaces stay private to the copy.
fn replace_address(text: &str, old: Ipv4Addr, new: Ipv4Addr) -> String {
    let old = old.to_string();
    let mut result = String::new();
    let mut cursor = 0;
    for (pos, _) in text.match_indices(&old) {
        let end = pos + old.len();
        let boundary = |c: char| c.is_ascii_digit() || c == '.';
        if !text[..pos].ends_with(boundary) && !text[end..].starts_with(boundary) {
            result.push_str(&text[cursor..pos]);
            result.push_str(&new.to_string());
            cursor = end;
        }
    }
    result.push_str(&text[cursor..]);
    result
}

fn rebind_bridge(
    project: &str,
    name: &str,
    old: Ipv4Addr,
    new: Ipv4Addr,
) -> Result<(), ActionError> {
    if old == new {
        return Ok(());
    }
    for path in [
        "/etc/orbit/fanout-inner-proxy.nft",
        "/etc/nftables.conf",
        "/etc/systemd/system/fanout-inner-proxy.service",
        "/etc/systemd/system.conf.d/99-orbit-node-services.conf",
        "/etc/profile.d/99-orbit-node-services.sh",
        "/etc/systemd/system/orbit-mail-2525.service",
        "/etc/systemd/system/orbit-mail-1025.service",
    ] {
        if let Some((bytes, owner)) = incus::pull_file(project, name, path)? {
            let text = std::str::from_utf8(&bytes).map_err(|_| invalid())?;
            let updated = replace_address(text, old, new);
            if updated != text {
                incus::push_file(
                    project,
                    name,
                    path,
                    owner.uid,
                    owner.gid,
                    &owner.mode,
                    updated.as_bytes(),
                )?;
            }
        }
    }
    Ok(())
}

pub(super) fn prepare_feature(
    project: &str,
    name: &str,
    prefix: &str,
    inner: Option<(&str, u64)>,
) -> Result<(), ActionError> {
    let mut fs = copy::Container { project, name };
    fs.remove(&format!("/etc/{prefix}/seed-manifest.json"))?;
    incus::push_file(
        project,
        name,
        "/etc/hostname",
        0,
        0,
        "0644",
        format!("{name}\n").as_bytes(),
    )?;
    let local = Local::default();
    if let Some((pool, id)) = inner {
        let path = format!(
            "/1.0/storage-pools/{pool}/volumes/custom/{}?project={project}",
            nested_fleet::volume(id)
        );
        let (mut volume, tag) = local
            .query_tagged::<Value>(&path, deadline(30))
            .map_err(incus_error)?
            .ok_or_else(invalid)?;
        if volume["config"]
            .as_object_mut()
            .ok_or_else(invalid)?
            .remove(MARK)
            .is_some()
        {
            local
                .change("PUT", &path, Some(&volume), tag.as_deref(), deadline(60))
                .map_err(incus_error)?;
        }
    }
    // Restore Incus's normal last-power-state behavior. Explicit true would also start
    // features that had been stopped before a reboot.
    let path = format!("/1.0/instances/{name}?project={project}");
    let (mut instance, tag) = local
        .query_tagged::<Value>(&path, deadline(30))
        .map_err(incus_error)?
        .ok_or_else(invalid)?;
    if instance["status"] != "Stopped" {
        return Err(invalid());
    }
    let config = instance["config"].as_object_mut().ok_or_else(invalid)?;
    prepare_feature_config(config, inner.is_some());
    local
        .change("PUT", &path, Some(&instance), tag.as_deref(), deadline(60))
        .map_err(incus_error)?;
    Ok(())
}

/// A feature copy is a development container like any other: it gets the standard limits, whatever the node's size. A
/// release's limits follow its host and have no part here.
fn prepare_feature_config(config: &mut serde_json::Map<String, Value>, nested: bool) {
    let mut limits = super::settings();
    // The stopped nested copy already has its own Project and node limits.
    if nested {
        for key in ["limits.memory", "limits.cpu"] {
            limits.remove(key);
        }
    }
    for key in [MARK, BRIDGE, "boot.autostart"] {
        config.remove(key);
    }
    for (key, value) in limits {
        config.insert(key, Value::String(value));
    }
}

fn digest(meta: &Value, snapshot: &str) -> Result<String, ActionError> {
    if meta["name"] != snapshot
        || meta["created_at"].as_str().is_none_or(str::is_empty)
        || !meta["config"].is_object()
    {
        return Err(invalid());
    }
    let identity = json!([
        meta["name"],
        meta["created_at"],
        meta["config"],
        meta["devices"],
        meta["architecture"]
    ]);
    Ok(format!("{:x}", Sha256::digest(identity.to_string())))
}

fn manifest(fs: &mut impl Stopped, prefix: &str, p: &Plan) -> Result<(), ActionError> {
    let text = fs
        .read(&format!("/etc/{prefix}/seed-manifest.json"))?
        .ok_or_else(invalid)?;
    let m: Value = serde_json::from_str(&text).map_err(|_| invalid())?;
    if m["instance_id"] != p.instance_id
        || m["commit"] != p.snapshot.trim_start_matches("seed-")
        || m["workspace_clean"] != true
        || m["taken_at"].as_str().is_none_or(str::is_empty)
    {
        return Err(invalid());
    }
    Ok(())
}

fn scrub(fs: &mut impl Stopped, prefix: &str) -> Result<(), ActionError> {
    copy::prepare_boot_units(fs, prefix)?;
    fs.remove(&format!("/etc/{prefix}/instance"))?;
    fs.remove(&super::dev_env::path(prefix))?;
    copy::scrub_home_state(fs)?;
    for path in [
        super::conn::STATE_PARENT,
        super::conn::UNIT_PATH,
        super::conn::SOCKET_UNIT_PATH,
        "/home/agent/.config/conn",
        "/home/agent/.local/share/conn",
        "/var/lib/systemd/credential.secret",
        "/var/log/journal",
        "/etc/credstore",
        "/etc/credstore.encrypted",
        "/etc/machine-id",
        "/var/lib/dbus/machine-id",
        "/var/lib/systemd/random-seed",
        "/etc/hostname",
        "/etc/systemd/system/multi-user.target.wants/conn-server.service",
        super::conn::SOCKET_WANTS_PATH,
        "/etc/systemd/system/timers.target.wants/orbit-github-token.timer",
        "/etc/systemd/system/orbit-github-token.timer",
        "/etc/systemd/system/orbit-github-token.service",
        orbit_ai_forwarder::MODEL_ENV,
        orbit_ai_forwarder::LEGACY_MODEL_ENV,
    ] {
        fs.remove(path)?;
    }
    for file in fs.list("/etc/ssh")? {
        if file.starts_with("ssh_host_") && !file.contains('/') {
            fs.remove(&format!("/etc/ssh/{file}"))?;
        }
    }
    Ok(())
}

// No Debug implementation. Only the sealed bytes may reach a receipt.
#[derive(Serialize, Deserialize)]
struct Ticket {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    inner_transfer: Option<InnerTransfer>,
    /// The ZFS GUID of every seed on the offered stage. An older source sends none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    inner_seeds: Option<BTreeMap<String, String>>,
    plan: Plan,
    part: Part,
    operation: String,
    certificate: String,
    port: u16,
    secrets: BTreeMap<String, String>,
    architecture: String,
    bridge: Ipv4Addr,
}

impl Ticket {
    fn open(ctx: &Context, offer: &Offer) -> Result<Self, ActionError> {
        let key =
            crate::credentials::seal_key(&crate::credentials::seal_key_path(&ctx.roles.state))
                .map_err(|_| invalid())?;
        let bytes = Zeroizing::new(key.open_sealed(&offer.sealed).map_err(|_| invalid())?);
        serde_json::from_slice(&bytes).map_err(|_| invalid())
    }

    fn open_refresh(ctx: &Context, offer: &Offer) -> Result<Self, ActionError> {
        let ticket = Self::open(ctx, offer)?;
        if ticket.inner_transfer != Some(InnerTransfer::ZfsRefresh)
            || offer.inner_transfer != ticket.inner_transfer
        {
            return Err(invalid());
        }
        Ok(ticket)
    }

    fn source(&self, p: &Plan, part: Part, operation: &str) -> Result<Value, ActionError> {
        self.validate(p, part, operation)?;
        if self.inner_transfer.is_some() {
            return Err(invalid());
        }
        // Restricted projects accept a push receiver. Keep the remote operation,
        // certificate and secrets in the agent, out of the local Incus request.
        Ok(
            json!({"type":"migration","mode":"push","refresh":false,"live":false,
            "instance_only":true,"volume_only":true}),
        )
    }

    fn validate(&self, p: &Plan, part: Part, operation: &str) -> Result<(), ActionError> {
        if self.plan != *p
            || self.part != part
            || self.operation != operation
            || operation
                .strip_prefix("/1.0/operations/")
                .is_none_or(|id| uuid::Uuid::parse_str(id).is_err())
            || !(p.port..=p.port.saturating_add(15)).contains(&self.port)
            || !self.bridge.is_private()
            || orbit_incus::certificate_fingerprint_pem(&self.certificate).is_err()
        {
            return Err(invalid());
        }
        relay::validate_secrets(&self.secrets)
    }
}

fn offer(
    ctx: &Context,
    store: &Store,
    p: &Plan,
    part: Part,
    recipient: &str,
    prepare: impl FnOnce() -> Result<Prepared, ActionError>,
) -> Result<Value, ActionError> {
    let peer = p.destination_ip.ok_or_else(lan_error)?;
    route(peer, Some(p.source_ip))?;
    let (name, inner_transfer, lease) = prepare()?;
    let inner_seeds = inner_transfer.map(|_| store.guids(&name)).transpose()?;
    let root = store.read(
        Part::Container,
        &replica::container(p.generation),
        &p.snapshot,
    )?;
    store.isolated(&root)?;
    let architecture = root["architecture"]
        .as_str()
        .ok_or_else(invalid)?
        .to_owned();
    let bridge = super::bridge_gateway(&ctx.roles)?
        .parse()
        .map_err(|_| lan_error())?;
    let settings = ctx.roles.effective();
    let listener = relay::bind(
        p.source_ip,
        p.port,
        &[8443, settings.http_port, settings.https_port],
    )?;
    let (operation, secrets) = if inner_transfer.is_some() {
        store
            .local
            .volume_offer(&store.project, &store.pool, &name, deadline(60))
    } else {
        store.local.migration_offer(
            &store.path(part, &name, &p.snapshot),
            &json!({"name":p.snapshot,"migration":true,"live":false,"volume_only":true}),
            deadline(60),
        )
    }
    .map_err(incus_error)?;
    let (certificate, port) = relay::open(
        listener,
        peer,
        (p.generation, part),
        &operation,
        &secrets,
        Some(&ctx.roles),
        &ctx.running,
    )?;
    store.watch(p, part, &operation, lease);
    let ticket = Ticket {
        inner_transfer,
        inner_seeds,
        port,
        plan: p.clone(),
        operation: operation.clone(),
        part,
        certificate,
        secrets,
        architecture,
        bridge,
    };
    let bytes = Zeroizing::new(serde_json::to_vec(&ticket).map_err(|_| invalid())?);
    let sealed = seal::seal(recipient, &bytes).map_err(|_| invalid())?;
    Ok(json!(Offer {
        operation,
        sealed,
        inner_transfer,
        stage_inner: part == Part::Container && p.nested.is_some(),
        shared_stage: part == Part::Container && p.nested.is_some(),
        zfs_lock: None,
    }))
}

/// Runs one step of a replica refresh. The answer of a step that used the ZFS volume lock carries `zfs_lock`
/// ([`replica::ZfsLock`]).
pub(in crate::executor) fn run(ctx: &Context, params: &Value) -> Result<Value, ActionError> {
    let (answer, lock) = super::nested::zfs_lock_scope(|| run_step(ctx, params));
    answer.map(|answer| with_zfs_lock(answer, lock))
}

fn with_zfs_lock(mut answer: Value, lock: replica::ZfsLock) -> Value {
    if !lock.is_zero()
        && let Some(answer) = answer.as_object_mut()
    {
        answer.insert("zfs_lock".into(), json!(lock));
    }
    answer
}

fn run_step(ctx: &Context, params: &Value) -> Result<Value, ActionError> {
    run_step_in(ctx, params, |nested, cleanup| {
        if cleanup {
            Ok(Store::storage(ctx, nested))
        } else {
            Store::new(ctx, nested)
        }
    })
}

/// [`run_step`] in the storage that `open` gives for a nested default or not, and for a cleanup or not.
fn run_step_in(
    ctx: &Context,
    params: &Value,
    open: impl FnOnce(bool, bool) -> Result<Store, ActionError>,
) -> Result<Value, ActionError> {
    let order: Order = super::parse(params)?;
    if !order.is_for(&ctx.node) {
        return Err(invalid());
    }
    let Order {
        plan: p, action, ..
    } = order;
    if p.source == p.destination
        || !super::valid_seed(&p.snapshot)
        || p.instance_id == 0
        || p.generation.is_nil()
        || !p.source_ip.is_private()
        || p.nested.as_ref().is_some_and(|f| f.validate().is_err())
    {
        return Err(invalid());
    }
    let cleanup = matches!(
        action,
        Step::Cleanup { .. }
            | Step::CleanupLegacySourceStage
            | Step::CleanupSharedSourceStage
            | Step::CleanupDestinationStage
            | Step::RemoveRootStage
    );
    let _guard = claim(ctx, &p, cleanup)?;
    let store = open(p.nested.is_some(), cleanup)?;
    match action {
        Step::Probe {
            inner_transfer,
            root_transfer,
            inner_ancestors,
        } => {
            let ip = route(p.source_ip, p.destination_ip)?;
            store.capacity(ctx, &p)?;
            let inner_transfer = inner_transfer.filter(|_| p.nested.is_some());
            if root_transfer.is_none() && inner_transfer.is_none() {
                return Ok(json!(ip));
            }
            let zfs = store.driver()? == "zfs";
            return Ok(json!(Probe::Extended {
                address: Some(ip),
                root_transfer: root_transfer.filter(|_| zfs),
                inner_transfer: inner_transfer.filter(|_| zfs),
                inner_ancestors: inner_ancestors && inner_transfer.is_some() && zfs,
            }));
        }
        Step::PullRootRefresh { offer } => {
            if offer.inner_transfer.is_some() || store.driver()? != "zfs" {
                return Err(invalid());
            }
            let ticket = Ticket::open(ctx, &offer)?;
            let (url, body) =
                store.pull_request(&p, Part::Container, &ticket, &offer.operation, "zfs")?;
            route(p.source_ip, p.destination_ip)?;
            root::Stage::new(&store, &p).receive(
                body,
                |body| store.receive(&ticket, &url, body, deadline(7000)),
                |body| {
                    store
                        .local
                        .change("POST", &url, Some(body), None, deadline(600))
                        .map_err(incus_error)
                        .map_err(Into::into)
                },
            )?;
        }
        Step::RemoveRootStage => {
            root::Stage::new(&store, &p).remove()?;
            return Ok(json!({"generation":p.generation,"root_stage_removed":true}));
        }
        Step::Inspect => return Ok(json!(store.source(&p)?)),
        Step::Offer {
            part,
            recipient,
            expected,
            inner_transfer,
            inner_base_snapshot: _,
            inner_ancestors,
        } => {
            return offer(ctx, &store, &p, part, &recipient, || match part {
                Part::Container => {
                    let name = store.stage_root(&p, &expected, inner_transfer)?;
                    store.scrub_stage(ctx, &p, &name)?;
                    Ok((name, None, None))
                }
                Part::Inner => {
                    store.prepare_inner(&p, &expected, inner_transfer, inner_ancestors.as_deref())
                }
            });
        }
        Step::StageInner {
            expected,
            inner_base_snapshot: _,
            inner_ancestors,
        } => {
            let staged = store.stage(&p, &expected, inner_ancestors.as_deref())?;
            return Ok(json!(staged));
        }
        Step::OfferStagedInner {
            recipient,
            mut staged,
        } => {
            // The receipt binds the volume, not what its staging took.
            staged.zfs_lock = None;
            return offer(ctx, &store, &p, Part::Inner, &recipient, || {
                store.reopen_inner(&p, &staged)
            });
        }
        Step::PullInnerRefresh {
            offer,
            inner_base_snapshot,
        } => {
            let offer = offer.ok_or_else(invalid)?;
            let ticket = Ticket::open_refresh(ctx, &offer)?;
            ticket.validate(&p, Part::Inner, &offer.operation)?;
            route(p.source_ip, p.destination_ip)?;
            Stage::new(&store, &p, Side::Destination)?
                .pull(&ticket, inner_base_snapshot.as_deref())?;
        }
        Step::CleanupLegacySourceStage | Step::CleanupDestinationStage => {
            let source = matches!(action, Step::CleanupLegacySourceStage);
            let side = if source {
                Side::LegacySource
            } else {
                Side::Destination
            };
            Stage::new(&store, &p, side)?.remove()?;
            return Ok(json!({"generation":p.generation,"stage_removed":true,"source":source}));
        }
        Step::CleanupSharedSourceStage => {
            store.remove_source_stage(&p)?;
            return Ok(json!({"generation":p.generation,"shared_stage_removed":true}));
        }
        Step::Pull { ref offer, .. } if offer.inner_transfer.is_some() => return Err(invalid()),
        Step::Pull { part, offer } => store.pull(ctx, &p, part, offer)?,
        Step::Finish { part, operation } => store.finish(ctx, &p, part, &operation)?,
        Step::Verify => {
            let bridge = super::bridge_gateway(&ctx.roles)?
                .parse()
                .map_err(|_| lan_error())?;
            return Ok(json!(store.verify(ctx, &p, bridge)?));
        }
        Step::Cleanup { staging, expected } => {
            if staging {
                relay::close(&ctx.roles, p.generation, None)?;
                if p.nested.is_some() {
                    store.cancel_send(&p, Duration::from_secs(30))?;
                }
            }
            store.cleanup(&p, expected.as_ref())?;
        }
    }
    Ok(json!({"generation":p.generation}))
}

pub(super) fn check_copy(
    ctx: &Context,
    snapshot: &str,
    verified: &Verified,
    nested: bool,
    id: u64,
) -> Result<(), ActionError> {
    if !verified.identity.complete(nested) {
        return Err(invalid());
    }
    let store = Store::new(ctx, nested)?;
    check_copy_in(&store, snapshot, verified, nested, id)
}

fn check_copy_in(
    store: &Store,
    snapshot: &str,
    verified: &Verified,
    nested: bool,
    id: u64,
) -> Result<(), ActionError> {
    let marker = format!("{}/{}/{}", store.project, verified.container(), snapshot);
    if let Some(c) = store.instance(&super::container_name(id))?
        && c.config.get("user.source_snapshot") != Some(&marker)
    {
        return Err(ActionError::coded(
            "instance.replica_conflict",
            "An earlier copy used a different generation.",
        ));
    }
    let c = store.instance(&verified.container())?.ok_or_else(invalid)?;
    if c.status != "Stopped" || c.config.get(MARK) != Some(&verified.generation.to_string()) {
        return Err(invalid());
    }
    let actual = store.identity(
        &verified.container(),
        nested.then(|| verified.volume()).as_deref(),
        snapshot,
        false,
    )?;
    if actual != verified.identity {
        return Err(invalid());
    }
    Ok(())
}

// A terminal cleanup must not race a local pull or be undone by a late delivery.
// The agent journal outlives every possible JetStream redelivery, including across restart.
static BUSY: std::sync::Mutex<std::collections::BTreeSet<uuid::Uuid>> =
    std::sync::Mutex::new(std::collections::BTreeSet::new());
struct Claim(uuid::Uuid);
impl Drop for Claim {
    fn drop(&mut self) {
        BUSY.lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(&self.0);
    }
}
fn claim(ctx: &Context, p: &Plan, cleanup: bool) -> Result<Claim, ActionError> {
    if !BUSY
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .insert(p.generation)
    {
        return Err(ActionError::coded(
            "instance.replica_busy",
            "The generation still has an active order.",
        ));
    }
    let guard = Claim(p.generation);
    let journal = crate::journal::Journal::open(&ctx.journal_dir).map_err(|_| invalid())?;
    let key = format!("{}.replica-closed", p.generation);
    if cleanup {
        journal
            .start(&key, "instance.replica.closed")
            .map_err(|_| invalid())?;
    } else if journal.get(&key).map_err(|_| invalid())?.is_some() {
        return Err(invalid());
    }
    Ok(guard)
}

/// Opens a source relay as an Offer does, admitting streams to the Incus socket at `incus`.
#[cfg(test)]
pub(in crate::executor) fn test_relay(
    running: &crate::executor::bus::Running,
    incus: std::path::PathBuf,
    listener: std::net::TcpListener,
    peer: Ipv4Addr,
    id: uuid::Uuid,
    operation: &str,
    secrets: &BTreeMap<String, String>,
) -> Result<(String, u16), ActionError> {
    relay::TEST_INCUS.with(|p| *p.borrow_mut() = Some(incus));
    let opened = relay::open(
        listener,
        peer,
        (id, Part::Container),
        operation,
        secrets,
        None,
        running,
    );
    relay::TEST_INCUS.with(|p| *p.borrow_mut() = None);
    opened
}

/// Stops a source relay as a Finish (`Some(operation)`) or a Cleanup (`None`) does.
#[cfg(test)]
pub(in crate::executor) fn test_close(
    ctx: &Context,
    id: uuid::Uuid,
    operation: Option<&str>,
) -> Result<(), ActionError> {
    relay::close(&ctx.roles, id, operation.map(|op| (Part::Container, op))).map(drop)
}

#[cfg(test)]
pub(super) mod tests;
