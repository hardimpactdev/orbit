//! Sealed Incus snapshot pull. Neither peer receives authority over the other's Incus
//! project. The only reachable object is the one offered by the source for this generation.
use super::{
    Context, FLAVOR,
    copy::{self, Stopped},
    incus::{self, incus_error},
    instances,
};
use crate::executor::{firewall, instance_lock};
use orbit_firewall::policy::LanPeerPort;
use orbit_incus::{Local, PoolQuery, State, VolumeRequest};
use orbit_proto::{
    ActionError, nested_fleet,
    replica::{self, Identity, Offer, Order, Part, Plan, Step, Verified},
    seal,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest as _, Sha256};
use std::{
    collections::BTreeMap,
    net::Ipv4Addr,
    num::NonZeroU16,
    process::Command,
    time::{Duration, Instant},
};
use zeroize::Zeroizing;

const MARK: &str = "user.orbit.replica";
const BRIDGE: &str = "user.orbit.replica_bridge";
const INVALID: &str = "instance.replica_invalid";
fn invalid() -> ActionError {
    ActionError::coded(
        INVALID,
        "Incomplete, changed or foreign replica generation.",
    )
}
fn lan_error() -> ActionError {
    ActionError::coded(
        "instance.replica_lan",
        "Replication requires a direct private Ethernet route on both Nodes.",
    )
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
        Ok(Self {
            local: Local::default(),
            project: if nested {
                super::nested_project(&ctx.roles)
            } else {
                super::project(&ctx.roles)
            },
            pool: instances::pool(&ctx.roles, FLAVOR),
        })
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
            .map(|name| {
                self.read(Part::Inner, name, snapshot)
                    .and_then(|v| digest(&v, snapshot))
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
        self.identity(
            &super::container_name(p.instance_id),
            p.nested
                .as_ref()
                .map(|_| nested_fleet::volume(p.instance_id))
                .as_deref(),
            &p.snapshot,
            true,
        )
    }

    fn driver(&self) -> Result<String, ActionError> {
        Ok(orbit_incus::pool_read(&PoolQuery {
            pool: self.pool.clone(),
            timeout_ms: 30_000,
            socket: None,
        })
        .map_err(incus_error)?
        .driver)
    }

    fn capacity(&self, p: &Plan) -> Result<(), ActionError> {
        let space = self
            .local
            .pool_space(&self.pool, deadline(30))
            .map_err(incus_error)?;
        let inner = match &p.nested {
            Some(fleet) => {
                let ram = orbit_incus::parse_size_bytes(fleet.memory()).ok_or_else(invalid)?;
                if super::host_mem_bytes().is_none_or(|m| ram >= m) {
                    return Err(capacity_error());
                }
                orbit_incus::parse_size_bytes(fleet.inner_size()).ok_or_else(invalid)?
            }
            None => 0,
        };
        // A refresh never reclaims its predecessor to make room for an incoming generation.
        if space.total.saturating_sub(space.used) < inner.saturating_add(40 * super::GIB) {
            return Err(capacity_error());
        }
        Ok(())
    }

    fn owned(&self, name: &str, p: &Plan) -> Result<(), ActionError> {
        let c = incus::instance(&self.project, name)?.ok_or_else(invalid)?;
        if c.status != "Stopped" || c.config.get(MARK) != Some(&p.generation.to_string()) {
            return Err(invalid());
        }
        Ok(())
    }

    // Work on a stopped local clone. Never touch the live default or carry its host mounts.
    fn stage(&self, ctx: &Context, p: &Plan, name: &str) -> Result<(), ActionError> {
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
        self.owned(name, p)?;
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
        let key =
            crate::credentials::seal_key(&crate::credentials::seal_key_path(&ctx.roles.state))
                .map_err(|_| invalid())?;
        let bytes = Zeroizing::new(key.open_sealed(&offer.sealed).map_err(|_| invalid())?);
        let ticket: Ticket = serde_json::from_slice(&bytes).map_err(|_| invalid())?;
        let (url, body) = self.pull_request(p, part, &ticket, &offer.operation)?;
        route(p.source_ip, p.destination_ip)?;
        self.local
            .change("POST", &url, Some(&body), None, deadline(7000))
            .map_err(|e| {
                ActionError::coded(
                    e.code,
                    format_args!("Incus could not receive the {part:?} snapshot."),
                )
            })?;
        Ok(())
    }

    fn pull_request(
        &self,
        p: &Plan,
        part: Part,
        ticket: &Ticket,
        operation: &str,
    ) -> Result<(String, Value), ActionError> {
        let source = ticket.source(p, part, operation)?;
        let driver = self.driver()?;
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
                    super::nested::volume_config(&driver, p.nested.as_ref().ok_or_else(invalid)?)?;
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

    fn cleanup(&self, p: &Plan, staging: bool) -> Result<(), ActionError> {
        let name = replica::container(p.generation);
        if incus::exists(&self.project, &name)? {
            self.owned(&name, p)?;
            self.local
                .delete_instance(&self.project, &name, deadline(600))
                .map_err(incus_error)?;
        }
        if !staging && p.nested.is_some() {
            let v = replica::volume(p.generation);
            if self
                .local
                .volume_names(&self.project, &self.pool, deadline(30))
                .map_err(incus_error)?
                .contains(&v)
            {
                self.volume_owned(p, &v)?;
                orbit_incus::volume_ensure(&VolumeRequest {
                    project: self.project.clone(),
                    pool: self.pool.clone(),
                    name: v,
                    state: State::Absent,
                    timeout_ms: 600_000,
                    with_snapshots: true,
                    ..Default::default()
                })
                .map_err(incus_error)?;
            }
        }
        Ok(())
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
    nested: bool,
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
    let mut config = super::release_settings();
    // A nested fleet has its own Project memory and swap limits.
    if nested {
        config.remove("limits.memory");
    }
    orbit_incus::config_ensure(&orbit_incus::ConfigRequest {
        project: project.to_owned(),
        instance: name.to_owned(),
        config,
        timeout_ms: 60_000,
        socket: None,
    })
    .map_err(incus_error)?;
    Ok(())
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
    for path in [
        super::conn::STATE_PARENT,
        super::conn::UNIT_PATH,
        "/home/agent/.t3",
        "/home/agent/.ssh",
        "/root/.ssh",
        "/home/agent/.git-credentials",
        "/home/agent/.config/gh",
        "/home/agent/.codex",
        "/home/agent/.claude",
        "/home/agent/.claude.json",
        "/home/agent/.config/conn",
        "/home/agent/.local/share/conn",
        "/home/agent/.config/t3",
        "/root/.config/gh",
        "/root/.git-credentials",
        "/home/agent/.netrc",
        "/root/.netrc",
        "/home/agent/.bash_history",
        "/root/.bash_history",
        "/home/agent/.zsh_history",
        "/var/lib/systemd/credential.secret",
        "/var/log/journal",
        "/etc/credstore",
        "/etc/credstore.encrypted",
        "/etc/machine-id",
        "/var/lib/dbus/machine-id",
        "/var/lib/systemd/random-seed",
        "/etc/hostname",
        "/etc/systemd/system/multi-user.target.wants/conn-server.service",
        "/etc/systemd/system/multi-user.target.wants/t3.service",
        "/etc/systemd/system/timers.target.wants/orbit-github-token.timer",
        "/etc/systemd/system/t3.service",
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
    plan: Plan,
    part: Part,
    operation: String,
    certificate: String,
    secrets: BTreeMap<String, String>,
    architecture: String,
    bridge: Ipv4Addr,
}

impl Ticket {
    fn source(&self, p: &Plan, part: Part, operation: &str) -> Result<Value, ActionError> {
        if self.plan != *p
            || self.part != part
            || self.operation != operation
            || operation
                .strip_prefix("/1.0/operations/")
                .is_none_or(|id| uuid::Uuid::parse_str(id).is_err())
            || !self.bridge.is_private()
            || orbit_incus::certificate_fingerprint_pem(&self.certificate).is_err()
        {
            return Err(invalid());
        }
        Ok(
            json!({"type":"migration","mode":"pull","refresh":false,"live":false,
            "instance_only":true,"volume_only":true,"certificate":self.certificate,
            "operation":format!("https://{}:{}{}",p.source_ip,p.port,operation),
            "secrets":self.secrets}),
        )
    }
}

fn grant(p: &Plan) -> String {
    format!("replica:{}", p.generation)
}

fn serve(ctx: &Context, store: &Store, p: &Plan) -> Result<String, ActionError> {
    let peer = p.destination_ip.ok_or_else(lan_error)?;
    route(peer, Some(p.source_ip))?;
    let settings = ctx.roles.effective();
    if p.port < 1024 || [8443, settings.http_port, settings.https_port].contains(&p.port) {
        return Err(lan_error());
    }
    let _guard = super::peer::PEER_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    // The existing peer policy leaves a shared host's external firewall untouched.
    // In that mode the pinned pull succeeds only if the host already permits the LAN path.
    firewall::set_lan_peer(
        &ctx.roles,
        &grant(p),
        LanPeerPort {
            source: peer,
            port: NonZeroU16::new(p.port).ok_or_else(lan_error)?,
        },
    )?;
    let bind = format!("{}:{}", p.source_ip, p.port);
    match store
        .local
        .server_info(deadline(30))
        .map_err(incus_error)?
        .https_address
    {
        Some(current) if current != bind => {
            return Err(ActionError::coded(
                "instance.replica_lan",
                "Incus already listens on another address.",
            ));
        }
        None => store
            .local
            .server_set_https_address(&bind, deadline(30))
            .map_err(incus_error)?,
        _ => {}
    }
    let info = store.local.server_info(deadline(30)).map_err(incus_error)?;
    if info.https_address.as_ref() != Some(&bind)
        || orbit_incus::certificate_fingerprint_pem(&info.certificate_pem).map_err(incus_error)?
            != info.certificate_fingerprint
    {
        return Err(lan_error());
    }
    Ok(info.certificate_pem)
}

fn offer(
    ctx: &Context,
    store: &Store,
    p: &Plan,
    part: Part,
    expected: &Identity,
    recipient: &str,
) -> Result<Value, ActionError> {
    let _hold = instance_lock::hold(p.instance_id);
    if store.source(p)? != *expected {
        return Err(invalid());
    }
    let name = match part {
        Part::Container => {
            let name = replica::container(p.generation);
            store.stage(ctx, p, &name)?;
            name
        }
        Part::Inner if p.nested.is_some() => nested_fleet::volume(p.instance_id),
        Part::Inner => return Err(invalid()),
    };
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
    let certificate = serve(ctx, store, p)?;
    let (operation, secrets) = store
        .local
        .migration_offer(
            &store.path(part, &name, &p.snapshot),
            &json!({"name":p.snapshot,"migration":true,"live":false,"volume_only":true}),
            deadline(60),
        )
        .map_err(incus_error)?;
    let ticket = Ticket {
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
    Ok(json!(Offer { operation, sealed }))
}

pub(in crate::executor) fn run(ctx: &Context, params: &Value) -> Result<Value, ActionError> {
    let order: Order = super::parse(params)?;
    if ctx.node != order.node() {
        return Err(invalid());
    }
    let Order { plan: p, action } = order;
    if p.source == p.destination
        || !super::valid_seed(&p.snapshot)
        || p.instance_id == 0
        || p.generation.is_nil()
        || !p.source_ip.is_private()
        || p.nested.as_ref().is_some_and(|f| f.validate().is_err())
    {
        return Err(invalid());
    }
    let store = Store::new(ctx, p.nested.is_some())?;
    match action {
        Step::Probe => {
            let ip = route(p.source_ip, p.destination_ip)?;
            store.capacity(&p)?;
            return Ok(json!(ip));
        }
        Step::Inspect => return Ok(json!(store.source(&p)?)),
        Step::Offer {
            part,
            recipient,
            expected,
        } => return offer(ctx, &store, &p, part, &expected, &recipient),
        Step::Pull { part, offer } => store.pull(ctx, &p, part, offer)?,
        Step::Finish { operation, .. } => {
            firewall::remove_lan_peer(&ctx.roles, &grant(&p))?;
            store
                .local
                .finish_migration(&operation, deadline(60))
                .map_err(incus_error)?;
        }
        Step::Verify => {
            let bridge = super::bridge_gateway(&ctx.roles)?
                .parse()
                .map_err(|_| lan_error())?;
            return Ok(json!(store.verify(ctx, &p, bridge)?));
        }
        Step::Retire { verified } => {
            if verified.generation == p.generation
                || !verified.identity.complete(p.nested.is_some())
            {
                return Err(invalid());
            }
            let name = verified.container();
            let c = incus::instance(&store.project, &name)?.ok_or_else(invalid)?;
            let [snapshot] = c.snapshots.as_slice() else {
                return Err(invalid());
            };
            let volume = p.nested.as_ref().map(|_| verified.volume());
            if !super::valid_seed(snapshot)
                || store.identity(&name, volume.as_deref(), snapshot, false)? != verified.identity
            {
                return Err(invalid());
            }
            let mut retired = p.clone();
            retired.generation = verified.generation;
            if let Some(v) = volume {
                store.volume_owned(&retired, &v)?;
            }
            store.cleanup(&retired, false)?;
        }
        Step::Cleanup { staging } => {
            if staging {
                firewall::remove_lan_peer(&ctx.roles, &grant(&p))?;
            }
            store.cleanup(&p, staging)?;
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
    let marker = format!("{}/{}/{}", store.project, verified.container(), snapshot);
    if let Some(c) = incus::instance(&store.project, &super::container_name(id))?
        && c.config.get("user.source_snapshot") != Some(&marker)
    {
        return Err(ActionError::coded(
            "instance.replica_conflict",
            "An earlier copy used a different generation.",
        ));
    }
    let c = incus::instance(&store.project, &verified.container())?.ok_or_else(invalid)?;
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

#[cfg(test)]
mod tests;
