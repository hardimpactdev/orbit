//! What each role installs on a node, as a list of idempotent [`Step`]s.
//!
//! Each role module plans its steps from [`Settings`]; [`run`] carries them out and reports
//! what changed. Planning is pure, so tests check every role's steps without touching the
//! host. Templates the steps write live in `crates/agent/assets/` and are embedded in the
//! binary. Every name a step creates on the node starts with the configured prefix.

pub mod access;
pub(crate) mod ai_forwarder;
mod app_dev;
mod app_prod;
pub mod caddy;
pub mod check;
pub mod database;
pub mod dns;
pub mod egress;
mod instance_image;
pub mod instances;
pub mod mailpit;
pub mod nats;
#[cfg(test)]
pub use orbit_agent::broker_handoff::transfer as nats_transfer;
pub use orbit_agent::pins;
mod prerequisites;
pub(crate) mod runner;
pub mod runtime;
pub mod varnish;
pub mod websocket;
pub mod zram_swap;
pub mod zram_unit;

pub use runner::{Run, run};

/// An ephemeral presigned download URL held in memory during a converge or role-add run.
///
/// Never serialized to disk, redacted to a constant placeholder in [`std::fmt::Debug`] so
/// `plan_digest` and `NodeState.settings` stay invariant across URL rotation and offline
/// observer reads, and ignored in [`PartialEq`].
#[derive(Clone, Default)]
pub struct EphemeralUrl(Option<String>);

impl EphemeralUrl {
    pub fn none() -> Self {
        Self(None)
    }

    pub fn new(url: String) -> Self {
        Self(Some(url))
    }

    pub fn as_deref(&self) -> Option<&str> {
        self.0.as_deref()
    }
}

impl std::fmt::Debug for EphemeralUrl {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("<ephemeral>")
    }
}

impl PartialEq for EphemeralUrl {
    fn eq(&self, _other: &Self) -> bool {
        true
    }
}

impl Eq for EphemeralUrl {}

/// Node settings the role steps need (from the agent's environment, overlaid with any Hub
/// [`orbit_proto::RoleSettings`] persisted under `<state>/role-settings.json`).
#[derive(Debug, Clone)]
pub struct Settings {
    /// Transport ports for the first firewall boot, before a Hub mutation stores them.
    pub firewall_ports: Option<orbit_proto::firewall::TransportPorts>,
    /// Port in the agent's NATS URL, which supplies the bootstrap floor before Hub configuration.
    pub agent_nats_port: std::num::NonZeroU16,
    /// Starts every name a role creates: users, units, folders, containers (`ORBIT_NAME_PREFIX`).
    pub prefix: String,
    /// Optional WireGuard interface name override (`ORBIT_WIREGUARD_INTERFACE`), defaulting to `prefix`.
    /// Used on coexistence hosts (`ORBIT_NAME_PREFIX=orbit-alt`) that share the live `orbit` WireGuard mesh.
    pub wireguard_interface: Option<String>,
    /// Caddy's HTTP and HTTPS ports (owned by Hub `RoleSettings`, default 80 / 443).
    pub http_port: u16,
    pub https_port: u16,
    /// The local port Reverb listens on (`ORBIT_WEBSOCKET_PORT`).
    pub websocket_port: u16,
    /// The loopback port the PostgreSQL server publishes (`ORBIT_POSTGRES_PORT`).
    pub postgres_port: u16,
    /// Varnish's loopback HTTP, admin, and Caddy origin ports plus memory cap and ignored cookies
    /// on an ingress node (owned by Hub `RoleSettings`).
    pub varnish_port: u16,
    pub varnish_admin_port: u16,
    pub varnish_origin_port: u16,
    pub varnish_memory_mb: u32,
    pub varnish_ignore_cookies: Vec<String>,
    /// The agent's own state folder, `/var/lib/<prefix>/agent`.
    pub state: String,
    /// The HTTP proxy every process in an Instance container reaches the internet through
    /// (`ORBIT_INSTANCE_PROXY`), as Orbit's containers use the node's egress proxy. On a nested
    /// fleet node this serves as the upstream parent proxy of the node's own `orbit-proxy`.
    pub instance_proxy: Option<String>,
    /// Per-node Incus project for development Instances (owned by Hub `RoleSettings`),
    /// overriding `<prefix>-instances`.
    pub instance_project: Option<String>,
    /// Per-node Incus storage pool for development Instances (owned by Hub `RoleSettings`),
    /// overriding `instance_project` / `<prefix>-instances`.
    pub instance_pool: Option<String>,
    /// Parent ZFS dataset on which a real node creates `<parent>/<pool>` (owned by Hub
    /// `RoleSettings`).
    pub zfs_parent_dataset: Option<String>,
    /// Explicit ZFS ARC maximum in bytes (owned by Hub `RoleSettings`). When `None`, Orbit's
    /// default applies on ZFS pools.
    pub zfs_arc_max: Option<u64>,
    /// Size in bytes for an `app-prod` node's file-backed Btrfs release pool (owned by Hub
    /// `RoleSettings`). When `None`, Orbit defaults to 5 GiB on pool creation.
    pub release_pool_size: Option<u64>,
    /// The Hub [`orbit_proto::RoleSettings`] last persisted on this node, if any.
    pub role_settings: Option<orbit_proto::RoleSettings>,
    /// The PHP and Bun minors the Hub last sent for the node's app roles (persisted under `<state>/runtimes.json`).
    /// `None` until a Hub sends a set: the node then serves the default PHP minor alone.
    pub runtimes: Option<orbit_proto::runtimes::NodeRuntimes>,
    /// The dynamic Conn Server ("Conn Server") identity persisted under `<state>/conn-server.json` after a
    /// successful install, or staged in memory during `app-dev` converge. `None` installs no Conn Server:
    /// there is no embedded fallback, so a new Instance fails with `conn.conn_server_release_missing`.
    pub conn_server: Option<orbit_proto::conn_server::ConnServerIdentity>,
    /// Ephemeral presigned HTTPS download URL for [`Self::conn_server`]. Held in memory only, never
    /// persisted to disk, and redacted in `Debug`.
    pub conn_server_url: EphemeralUrl,
    /// The provider CLI releases the Hub approved, persisted under `<state>/provider-clis.json`
    /// ([`orbit_agent::provider_cli::load_approved`]). `None` until a Hub sends a set: the app roles then plan no CLI
    /// and the node keeps the CLIs it has.
    pub provider_clis: Option<orbit_proto::provider_cli::ApprovedSet>,
    /// The Fleet Root CA and this node's intermediate CA the Hub last delivered, for a node that serves sites
    /// (persisted under `<state>/pki.json`). Caddy issues the private sites' certificates with them, and the Instance
    /// images carry the root.
    pub pki: Option<orbit_proto::pki::NodePki>,
    /// The broker config the Hub last sent a `nats` node (persisted under `<state>/nats.json`, mode 0600: it holds the
    /// WebSocket leaf's key). `None` on every other node.
    pub broker: Option<orbit_proto::nats::BrokerConfig>,
    /// The running agent binary, normally `<agent folder>/<version>/bin/orbit-agent`.
    pub agent: AgentBinary,
}

/// The agent binary this process runs from.
#[derive(Debug, Clone)]
pub struct AgentBinary {
    pub path: String,
}

impl AgentBinary {
    /// The binary this process runs from.
    pub fn current() -> std::io::Result<Self> {
        let path = std::fs::canonicalize(std::env::current_exe()?)?;
        Ok(Self {
            path: path.to_string_lossy().into_owned(),
        })
    }
}

/// Default NATS URL when `ORBIT_NATS_URL` is unset.
pub const DEFAULT_NATS_URL: &str = "nats://127.0.0.1:4222";

/// Keep deferred work beside the NIC records. Derive the sibling path from
/// the existing host step so neither role's plan digest changes.
pub(crate) fn deferred_maintenance(address_problems: &str) -> std::path::PathBuf {
    std::path::Path::new(address_problems).with_file_name("maintenance-deferred")
}

impl Settings {
    /// Builds node [`Settings`] from `ORBIT_*` environment values using the default `/var/lib` state root.
    pub fn from_env(get: impl Fn(&str) -> Option<String>) -> anyhow::Result<Self> {
        Self::from_env_in(std::path::Path::new("/var/lib"), get)
    }

    /// Builds node [`Settings`] from `ORBIT_*` environment values under `state_root`.
    pub fn from_env_in(
        state_root: &std::path::Path,
        get: impl Fn(&str) -> Option<String>,
    ) -> anyhow::Result<Self> {
        use anyhow::Context as _;
        use orbit_proto::role_settings::{
            DEFAULT_CADDY_HTTP_PORT, DEFAULT_CADDY_HTTPS_PORT, DEFAULT_VARNISH_ADMIN_PORT,
            DEFAULT_VARNISH_MEMORY_MB, DEFAULT_VARNISH_ORIGIN_PORT, DEFAULT_VARNISH_PORT,
            default_varnish_ignore_cookies,
        };

        let port = |name: &str, default: u16| -> anyhow::Result<u16> {
            match get(name) {
                Some(v) => v
                    .parse()
                    .ok()
                    .filter(|p| *p > 0)
                    .with_context(|| format!("{name} must be a port number")),
                None => Ok(default),
            }
        };
        let opt_str = |name: &str| get(name).filter(|v| !v.is_empty());
        let prefix =
            get("ORBIT_NAME_PREFIX").unwrap_or_else(|| orbit_proto::DEFAULT_NAME_PREFIX.into());
        anyhow::ensure!(
            orbit_proto::is_name_prefix(&prefix),
            "ORBIT_NAME_PREFIX must be 1-26 lowercase letters, digits or hyphens, starting with a letter"
        );
        let wireguard_interface = opt_str("ORBIT_WIREGUARD_INTERFACE");
        if let Some(iface) = &wireguard_interface {
            anyhow::ensure!(
                orbit_firewall::policy::valid_interface(iface),
                "ORBIT_WIREGUARD_INTERFACE must be a valid Linux interface name (1-15 chars)"
            );
        }
        let nats_url = get("ORBIT_NATS_URL").unwrap_or_else(|| DEFAULT_NATS_URL.into());
        let agent_nats_port = crate::nats_port(&nats_url)
            .context("ORBIT_NATS_URL must name a valid NATS server address")?;
        let firewall_ports = match get("ORBIT_FIREWALL_PORTS") {
            Some(raw) => Some(
                serde_json::from_str(&raw)
                    .context("ORBIT_FIREWALL_PORTS must contain the Hub's transport ports")?,
            ),
            None => None,
        };
        Ok(Self {
            firewall_ports,
            agent_nats_port,
            http_port: DEFAULT_CADDY_HTTP_PORT,
            https_port: DEFAULT_CADDY_HTTPS_PORT,
            websocket_port: port("ORBIT_WEBSOCKET_PORT", 8790)?,
            postgres_port: port("ORBIT_POSTGRES_PORT", 5432)?,
            varnish_port: DEFAULT_VARNISH_PORT,
            varnish_admin_port: DEFAULT_VARNISH_ADMIN_PORT,
            varnish_origin_port: DEFAULT_VARNISH_ORIGIN_PORT,
            varnish_memory_mb: DEFAULT_VARNISH_MEMORY_MB,
            varnish_ignore_cookies: default_varnish_ignore_cookies(),
            state: state_root
                .join(&prefix)
                .join("agent")
                .to_string_lossy()
                .into_owned(),
            instance_proxy: opt_str("ORBIT_INSTANCE_PROXY"),
            instance_project: None,
            instance_pool: None,
            zfs_parent_dataset: None,
            zfs_arc_max: None,
            release_pool_size: None,
            role_settings: None,
            runtimes: None,
            conn_server: None,
            conn_server_url: EphemeralUrl::none(),
            provider_clis: None,
            broker: None,
            pki: None,
            agent: AgentBinary::current().context("read the running agent binary")?,
            wireguard_interface,
            prefix,
        })
    }

    /// The default user for node Processes. With default settings, the Hub's SSH `node:add` bootstrap creates it.
    pub fn user(&self) -> &str {
        &self.prefix
    }

    /// The WireGuard interface this agent observes and manages (`ORBIT_WIREGUARD_INTERFACE`, defaulting to `prefix`).
    pub fn wireguard_interface(&self) -> &str {
        self.wireguard_interface.as_deref().unwrap_or(&self.prefix)
    }

    /// `/etc/<prefix>`, `/opt/<prefix>`, `/var/lib/<prefix>`, `/var/cache/<prefix>`.
    pub fn etc(&self) -> String {
        format!("/etc/{}", self.prefix)
    }
    pub fn opt(&self) -> String {
        format!("/opt/{}", self.prefix)
    }
    pub fn lib(&self) -> String {
        format!("/var/lib/{}", self.prefix)
    }
    pub fn cache(&self) -> String {
        format!("/var/cache/{}", self.prefix)
    }

    /// `/opt/<prefix>-agent`: the agent's own folder, next to the runtime folders and apart from them, as Orbit keeps
    /// `/opt/orbit-agent` next to `/opt/orbit-runtime`. It holds `<version>/bin/orbit-agent` and `current`; no role
    /// writes or removes it.
    pub fn agent_folder(&self) -> String {
        format!("/opt/{}-agent", self.prefix)
    }

    /// Where the agent records the roles it installed, one empty file per role.
    pub fn role_marks(&self) -> String {
        format!("{}/roles", self.state)
    }

    /// Where the agent records development containers whose address app-dev could not pin, one file per container
    /// (`<project>/<container>`) holding the problem, until a converge pins it or the container is gone.
    pub fn address_problems(&self) -> String {
        format!("{}/address-unpinned", self.state)
    }

    /// Where the agent persists Hub-delivered [`orbit_proto::RoleSettings`] across restarts.
    pub fn role_settings_path(&self) -> String {
        format!("{}/role-settings.json", self.state)
    }

    /// Replaces every field owned by [`orbit_proto::RoleSettings`] from `rs` (using Orbit's
    /// defaults for omitted fields) and records `rs` as the active role settings. Never falls
    /// back to startup environment values for `RoleSettings`-owned fields.
    pub fn with_role_settings(&self, rs: &orbit_proto::RoleSettings) -> Self {
        use orbit_proto::role_settings::{
            DEFAULT_CADDY_HTTP_PORT, DEFAULT_CADDY_HTTPS_PORT, DEFAULT_VARNISH_ADMIN_PORT,
            DEFAULT_VARNISH_MEMORY_MB, DEFAULT_VARNISH_ORIGIN_PORT, DEFAULT_VARNISH_PORT,
            default_varnish_ignore_cookies,
        };
        let mut out = self.clone();
        out.http_port = rs.caddy_http_port.unwrap_or(DEFAULT_CADDY_HTTP_PORT);
        out.https_port = rs.caddy_https_port.unwrap_or(DEFAULT_CADDY_HTTPS_PORT);
        out.instance_project = rs.instance_project.clone();
        out.instance_pool = rs.instance_pool.clone();
        out.zfs_parent_dataset = rs.zfs_parent_dataset.clone();
        out.zfs_arc_max = rs.zfs_arc_max;
        out.release_pool_size = rs.release_pool_size;
        out.varnish_port = rs.varnish_port.unwrap_or(DEFAULT_VARNISH_PORT);
        out.varnish_admin_port = rs.varnish_admin_port.unwrap_or(DEFAULT_VARNISH_ADMIN_PORT);
        out.varnish_origin_port = rs
            .varnish_origin_port
            .unwrap_or(DEFAULT_VARNISH_ORIGIN_PORT);
        out.varnish_memory_mb = rs.varnish_memory_mb.unwrap_or(DEFAULT_VARNISH_MEMORY_MB);
        out.varnish_ignore_cookies = rs
            .varnish_ignore_cookies
            .clone()
            .unwrap_or_else(default_varnish_ignore_cookies);
        out.role_settings = Some(rs.clone());
        out
    }

    /// Loads `<state>/role-settings.json`, `<state>/pki.json` and `<state>/runtimes.json` when present: replaces every
    /// `RoleSettings`-owned field from the first, the PKI from the second and the runtime set from the third. Fields
    /// already populated (for example from [`Self::with_role_settings`]) stay.
    pub fn effective(&self) -> Self {
        let mut out = self.clone();
        if out.pki.is_none() {
            out.pki = std::fs::read(self.pki_path())
                .ok()
                .and_then(|bytes| serde_json::from_slice(&bytes).ok());
        }
        if out.runtimes.is_none() {
            out.runtimes = std::fs::read(self.runtimes_path())
                .ok()
                .and_then(|bytes| serde_json::from_slice(&bytes).ok());
        }
        if out.conn_server.is_none() {
            out.conn_server = self.read_persisted_conn_server();
        }
        if out.provider_clis.is_none() {
            out.provider_clis =
                orbit_agent::provider_cli::load_approved(std::path::Path::new(&self.state));
        }
        if out.broker.is_none() {
            out.broker = std::fs::read(self.broker_path())
                .ok()
                .and_then(|bytes| serde_json::from_slice(&zeroize::Zeroizing::new(bytes)).ok());
        }
        if out.role_settings.is_some() {
            return out;
        }
        let Ok(bytes) = std::fs::read(self.role_settings_path()) else {
            return out;
        };
        let Ok(rs) = serde_json::from_slice::<orbit_proto::RoleSettings>(&bytes) else {
            return out;
        };
        out.with_role_settings(&rs)
    }

    /// Where the agent persists the Hub-delivered [`orbit_proto::pki::NodePki`] (mode 0600: it holds the
    /// intermediate's key).
    pub fn pki_path(&self) -> String {
        format!("{}/pki.json", self.state)
    }

    /// Records `pki` as the node's PKI, or removes the record when the Hub sent none (the node serves no sites).
    pub fn with_pki(&self, pki: Option<orbit_proto::pki::NodePki>) -> Result<Self, String> {
        let path = self.pki_path();
        match &pki {
            Some(p) => {
                let bytes = zeroize::Zeroizing::new(
                    serde_json::to_vec(p).map_err(|e| format!("encode the PKI: {e}"))?,
                );
                write_private(&self.state, &path, &bytes)?;
            }
            None => match std::fs::remove_file(&path) {
                Ok(()) => {}
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => return Err(format!("remove {path}: {e}")),
            },
        }
        let mut out = self.clone();
        out.pki = pki;
        Ok(out)
    }

    /// Where the agent persists the Hub's [`orbit_proto::nats::BrokerConfig`] (mode 0600: it holds the WebSocket leaf's
    /// key).
    pub fn broker_path(&self) -> String {
        format!("{}/nats.json", self.state)
    }

    /// Records `broker` as the node's broker config, or keeps the recorded one when the Hub sent none: only orders
    /// that include the `nats` role carry it.
    pub fn with_broker(
        &self,
        broker: Option<orbit_proto::nats::BrokerConfig>,
    ) -> Result<Self, String> {
        let Some(broker) = broker else {
            return Ok(self.effective());
        };
        let bytes = zeroize::Zeroizing::new(
            serde_json::to_vec(&broker).map_err(|e| format!("encode the broker config: {e}"))?,
        );
        write_private(&self.state, &self.broker_path(), &bytes)?;
        let mut out = self.clone();
        out.broker = Some(broker);
        Ok(out)
    }

    /// Where the agent persists the Hub-sent [`orbit_proto::runtimes::NodeRuntimes`] across restarts.
    pub fn runtimes_path(&self) -> String {
        format!("{}/runtimes.json", self.state)
    }

    /// Where the agent persists the verified [`orbit_proto::conn_server::ConnServerIdentity`] across restarts
    /// (never contains the ephemeral download URL).
    pub fn conn_server_path(&self) -> String {
        format!("{}/conn-server.json", self.state)
    }

    /// Where an agent from before `conn-server.json` persisted the same identity.
    fn legacy_conn_server_path(&self) -> String {
        format!("{}/station.json", self.state)
    }

    /// Reads and validates `<state>/conn-server.json` directly from disk, ignoring any in-memory
    /// `self.conn_server` value. Only when that file is absent, a valid `<state>/station.json` is read and moved there.
    pub fn read_persisted_conn_server(
        &self,
    ) -> Option<orbit_proto::conn_server::ConnServerIdentity> {
        let parse = |bytes: Vec<u8>| {
            serde_json::from_slice::<orbit_proto::conn_server::ConnServerIdentity>(&bytes)
                .ok()
                .filter(|identity| identity.validate().is_ok())
        };
        match std::fs::read(self.conn_server_path()) {
            Ok(bytes) => parse(bytes),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                let identity = parse(std::fs::read(self.legacy_conn_server_path()).ok()?)?;
                if let Err(error) = self.migrate_conn_server(&identity) {
                    // The legacy file still holds the identity: the next read tries again.
                    tracing::warn!(%error, "could not move the Conn Server identity to conn-server.json");
                }
                Some(identity)
            }
            Err(_) => None,
        }
    }

    /// Publishes the legacy `identity` as `<state>/conn-server.json` (mode 0600), then removes `station.json`. Never
    /// replaces a `conn-server.json` that a concurrent converge saved meanwhile.
    fn migrate_conn_server(
        &self,
        identity: &orbit_proto::conn_server::ConnServerIdentity,
    ) -> Result<(), String> {
        let path = self.conn_server_path();
        let bytes = serde_json::to_vec(identity)
            .map_err(|e| format!("encode the Conn Server identity: {e}"))?;
        match orbit_atomic_file::Publish::new(0o600)
            .no_replace()
            .write(std::path::Path::new(&path), &bytes)
        {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(e) => return Err(format!("write {path}: {e}")),
        }
        self.remove_legacy_conn_server()
    }

    fn remove_legacy_conn_server(&self) -> Result<(), String> {
        let path = self.legacy_conn_server_path();
        match std::fs::remove_file(&path) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => {
                Err(format!("remove {path}: {e}"))
            }
            _ => Ok(()),
        }
    }

    /// Returns a copy of `self` whose `conn_server` is reloaded fresh from `<state>/conn-server.json` and
    /// whose ephemeral `conn_server_url` is cleared.
    pub fn reload_conn_server(&self) -> Self {
        let mut out = self.clone();
        out.conn_server = self.read_persisted_conn_server();
        out.conn_server_url = EphemeralUrl::none();
        out
    }

    /// Returns a copy of `self` with `pin` staged in memory for planning and execution without
    /// writing `<state>/conn-server.json` yet.
    pub fn with_conn_server_pin(&self, pin: &orbit_proto::conn_server::ConnServerPin) -> Self {
        let mut out = self.clone();
        out.conn_server = Some(pin.identity.clone());
        out.conn_server_url = EphemeralUrl::new(pin.url.clone());
        out
    }

    /// Persists `conn_server` atomically (mode 0600) to `<state>/conn-server.json` after the Conn Server
    /// release is verified and published on disk, and removes a superseded `station.json`.
    pub fn save_conn_server(
        &self,
        conn_server: &orbit_proto::conn_server::ConnServerIdentity,
    ) -> Result<(), String> {
        conn_server
            .validate()
            .map_err(|e| format!("invalid Conn Server identity: {e}"))?;
        let bytes = serde_json::to_vec(conn_server)
            .map_err(|e| format!("encode the Conn Server identity: {e}"))?;
        write_private(&self.state, &self.conn_server_path(), &bytes)?;
        self.remove_legacy_conn_server()
    }

    /// Records the Hub's approved provider CLI `set`, or keeps the recorded one when the order carries none. Every later
    /// plan, state tick and restart installs exactly these releases.
    pub fn with_provider_clis(
        &self,
        set: Option<orbit_proto::provider_cli::ApprovedSet>,
    ) -> Result<Self, String> {
        let Some(set) = set else {
            return Ok(self.effective());
        };
        orbit_agent::provider_cli::save_approved(std::path::Path::new(&self.state), &set)?;
        let mut out = self.clone();
        out.provider_clis = Some(set);
        Ok(out)
    }

    /// The PHP and Bun minors the node serves: the Hub's last set, else the default PHP minor alone.
    pub fn runtimes(&self) -> orbit_proto::runtimes::NodeRuntimes {
        self.runtimes.clone().unwrap_or_default()
    }

    /// Records `runtimes` as the node's runtime set, or keeps the recorded set when the Hub sent none. A minor this
    /// build does not pin (a newer Hub's) is dropped with a warning rather than refusing the converge: the node then
    /// reports a set the Hub sees as drift, and an Instance naming that minor fails on its own.
    pub fn with_runtimes(
        &self,
        runtimes: Option<orbit_proto::runtimes::NodeRuntimes>,
    ) -> Result<Self, String> {
        let Some(mut runtimes) = runtimes else {
            return Ok(self.effective());
        };
        let dropped = runtimes.retain_pinned();
        if !dropped.is_empty() {
            tracing::warn!(
                ?dropped,
                "the Hub sent runtime minors this agent does not pin"
            );
        }
        let bytes =
            serde_json::to_vec(&runtimes).map_err(|e| format!("encode the runtimes: {e}"))?;
        write_private(&self.state, &self.runtimes_path(), &bytes)?;
        let mut out = self.clone();
        out.runtimes = Some(runtimes);
        Ok(out)
    }

    /// Persists `rs` atomically (mode 0600) to `<state>/role-settings.json`, without the retired Mailpit ports: a
    /// Mailpit the node still runs itself keeps its ports in its own settings file.
    pub fn save_role_settings(&self, rs: &orbit_proto::RoleSettings) -> Result<(), String> {
        let bytes = serde_json::to_vec(&rs.without_retired())
            .map_err(|e| format!("encode role settings: {e}"))?;
        write_private(&self.state, &self.role_settings_path(), &bytes)
    }

    /// Canonical SHA-256 digest of the effective [`orbit_proto::RoleSettings`] active on this node
    /// (including the empty default set when no `role-settings.json` has been persisted yet).
    pub fn role_settings_digest(&self) -> String {
        self.role_settings.as_ref().map_or_else(
            || orbit_proto::RoleSettings::default().digest(),
            orbit_proto::RoleSettings::digest,
        )
    }
}

/// Secret text a step writes. Its Debug form is the SHA-256 of the text.
#[derive(Clone, PartialEq, Eq)]
pub struct Secret(pub zeroize::Zeroizing<String>);

impl std::fmt::Debug for Secret {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "Secret({})",
            orbit_proto::pki::sha256_hex(self.0.as_bytes())
        )
    }
}

/// Writes `bytes` to `path` in `dir` atomically and durably, mode 0600, making `dir` (mode 0755) when missing.
fn write_private(dir: &str, path: &str, bytes: &[u8]) -> Result<(), String> {
    std::fs::create_dir_all(dir).map_err(|e| format!("create {dir}: {e}"))?;
    orbit_atomic_file::Publish::new(0o600)
        .write(std::path::Path::new(path), bytes)
        .map_err(|e| format!("record {path}: {e}"))
}

/// One idempotent change on the node. Each step reports whether it changed anything.
#[derive(Debug, Clone, PartialEq)]
pub enum Step {
    /// Verifies `/etc/os-release` names Ubuntu on one of `releases` before any host mutation
    /// (ported from Orbit's `role.install-prerequisites`, failing with `role.os_unsupported`).
    OsRelease {
        releases: Vec<String>,
    },
    /// Installs the apt packages dpkg does not list as installed. An entry `a|b` is met by
    /// either package and installs `a`.
    Packages(Vec<String>),
    /// A system user (no login shell) with its own group.
    User {
        name: String,
        home: String,
    },
    Dir(Owned),
    /// A file with exact content. `check` runs on the new content first (`{}` is its path).
    File {
        owned: Owned,
        content: String,
        check: Option<Vec<String>>,
    },
    /// A file with exact secret content, such as the node intermediate CA's key. Its Debug form shows only a digest, so
    /// plan digests and logs never hold the secret.
    KeyFile {
        owned: Owned,
        content: Secret,
    },
    /// A symlink at `path` pointing to `target`.
    Link {
        path: String,
        target: String,
    },
    /// A systemd drop-in with exact content. A change reloads systemd at once and restarts nothing: the drop-in
    /// orders the unit at its next start (for example at boot), so a running unit keeps running.
    DropIn {
        owned: Owned,
        content: String,
    },
    /// A kernel setting kept in a file under `/etc/sysctl.d` (`<key> = <value>`), so it holds after a reboot, and set
    /// live when the running kernel has another value.
    Sysctl {
        owned: Owned,
        key: String,
        value: String,
    },
    /// One pinned artifact downloaded to `dest` through the node's egress proxy and checked against its SHA-256. A file
    /// already at `dest` with that digest is kept ([`runner`]).
    Fetch {
        url: String,
        sha256: String,
        dest: String,
    },
    /// One dynamic Conn Server archive downloaded to `dest` from an ephemeral presigned HTTPS `url`
    /// with exact byte-cap and SHA-256 verification. Skips download when `<root>/conn-server/<id>`
    /// is already installed or `dest` already matches `sha256` and `bytes`. `url` is excluded from
    /// `Debug` and [`check::plan_digest`].
    FetchConnServer {
        root: String,
        id: String,
        sha256: String,
        bytes: u64,
        url: EphemeralUrl,
        dest: String,
    },
    /// One Conn Server ("Conn Server") release unpacked from `archive` into `<root>/conn-server/<id>`,
    /// validated and smoke-tested before atomic publish ([`runtime::install_conn_server`]).
    RuntimeConnServer {
        root: String,
        id: String,
        archive: String,
    },
    /// One PHP or Bun patch release of `minor` unpacked from its pinned archive at `<root>/<language>/<version>`, checked
    /// before it is published and (PHP) again whenever it exists, so its minor link only ever flips to a checked
    /// release ([`runtime::install_release`]).
    RuntimeRelease {
        language: runtime::Language,
        root: String,
        minor: String,
        version: String,
        archive: runtime::Download,
    },
    /// Composer, Node.js, `vp` or the Vite+ home built from its pinned download in the runtime folder and checked
    /// before it is published ([`runtime::install_tool`]).
    RuntimeTool(runtime::Tool),
    /// Claude Code or the Codex CLI unpacked from its pinned archive at `<root>/<cli>/<version>`, checked by its version
    /// before it is published ([`runtime::install_agent_cli`]).
    RuntimeAgentCli {
        cli: runtime::AgentCli,
        root: String,
        version: String,
        archive: runtime::Download,
    },
    /// Best-effort cleanup of what the runtime folder no longer serves once every live link has flipped: unserved
    /// minors, superseded patches and tool versions, the earlier layout's versions and unreferenced Vite+ homes ([`runtime::prune`]).
    RuntimePrune {
        root: String,
        keep: Box<runtime::Layout>,
    },
    /// Caddy's binary taken out of its pinned Debian package `deb`, without installing the package, at `binary`
    /// (`<versions>/<version>/caddy`), checked by its version before it is published ([`caddy::binary::install`]).
    CaddyBinary {
        deb: String,
        binary: String,
        version: String,
    },
    /// Best-effort cleanup of superseded Caddy binaries and stale `.deb` cache files.
    CaddyPrune {
        versions_dir: String,
        keep_version: String,
        cache_dir: String,
        keep_deb: String,
    },
    /// Install or upgrade Incus from verified pins, including the VM metapackage only on hosts
    /// that already have it. Nested hosts also need the AppArmor drop-in ([`instances::incus_install`]).
    IncusInstall {
        vm: String,
        base: String,
        client: String,
        nested_conf: String,
    },
    /// Refuses a container host's removal while anything still uses it ([`instances::host_free`]).
    InstanceHostFree(Box<instances::Removal>),
    /// Removes a container host's project, pool, guard ACL and bridge ([`instances::host_remove`]).
    InstanceHostRemove(Box<instances::Removal>),
    /// Stops and disables a distribution unit no role manages, such as the `varnish.service` the package starts, at
    /// best effort: a failure is logged and does not fail the run, and a failed disable or read still lets the stop run.
    /// Its unit files stay in place.
    DisableStockUnit {
        unit: String,
    },
    /// Enables and starts a unit. When a unit file changed earlier in the run, systemd
    /// reloads first. A running unit restarts when its unit file (`/etc/systemd/system/<unit>`)
    /// or a path in `restart_when` (its binary, runtime, settings it reads only at start)
    /// changed earlier in the run, or changed after its main process started
    /// ([`check::stale`]). It reloads, without a restart, when only a path in `reload_when`
    /// changed in the run: configuration the service takes on a reload.
    Service {
        unit: String,
        restart_when: Vec<String>,
        reload_when: Vec<String>,
    },
    /// The Incus side of a container host: pool, ZFS ARC cap, bridge, egress proxy, guard ACL,
    /// project and default profile ([`instances::converge`]).
    InstanceHost(Box<instances::Host>),
    /// Builds the Instance image using the bridge's egress proxy ([`instances::build_image`]).
    InstanceImage(Box<instances::ImageBuild>),
    /// Removes every database server container under `prefix`, and with `purge` every data volume the role made
    /// ([`orbit_agent_database::server::remove_all`]).
    DatabaseRemove {
        prefix: String,
        purge: bool,
    },
    /// Starts the container of each active server that is down ([`orbit_agent_database::server::start_stopped`]): the servers the file
    /// `active` names ([`orbit_agent_database::server::active_servers_file`]). A container still in its first start belongs to
    /// `database_server.create` and is left alone.
    DatabaseServersRunning {
        prefix: String,
        active: String,
    },
    /// A release Tool from its pinned tarball (`tools::release`), owned by the role: `/opt/<prefix>/tools/<package>`,
    /// linked at `/opt/<prefix>/tools/bin/<binary>`.
    Release {
        /// The name prefix the Tool's folders start with.
        prefix: String,
        package: String,
        version: String,
        artifact: pins::Artifact,
        /// The binary's path in the tarball.
        source: String,
    },
    /// Ensure the websocket role's pinned Reverb container is running.
    ReverbContainer(websocket::Container),
    /// Remove the websocket role's container.
    RemoveReverb(String),
    /// Mailpit's settings file from the node's WireGuard address ([`mailpit::Bind`]).
    MailpitBind(mailpit::Bind),
    /// Waits until Mailpit's SMTP greets on that address.
    MailpitAnswers(mailpit::Bind),
    /// A change to the node's Caddy through its admin socket ([`caddy::Change`]).
    Caddy(caddy::Change),
    /// Waits until `url` answers with any HTTP status.
    WaitHttp {
        url: String,
        secs: u32,
    },
    /// Stops and disables a unit, then removes its file.
    RemoveUnit {
        unit: String,
    },
    /// Removes a file, link or folder tree.
    Remove {
        path: String,
    },
    RemoveUser {
        name: String,
    },
    /// The fleet's NATS broker, installed or adopted in place and reloaded with SIGHUP only ([`nats::apply`]).
    NatsBroker(Box<nats::Broker>),
}

/// A path with its owner, group and mode.
#[derive(Debug, Clone, PartialEq)]
pub struct Owned {
    pub path: String,
    pub owner: String,
    pub group: String,
    pub mode: u32,
}

impl Owned {
    pub fn root(path: impl Into<String>, mode: u32) -> Self {
        Self::new(path, "root", "root", mode)
    }

    pub fn new(path: impl Into<String>, owner: &str, group: &str, mode: u32) -> Self {
        Self {
            path: path.into(),
            owner: owner.into(),
            group: group.into(),
            mode,
        }
    }
}

/// Parts of a node that several roles share. A part goes only when no remaining role uses it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Part {
    Caddy,
    /// `/opt/<prefix>-runtime`, the runtime folder every Instance container mounts read-only.
    Runtime,
    /// `/var/cache/<prefix>/runtime-parts`, the downloads the runtime folder builds from.
    RuntimeCache,
    /// The development container host: Incus, the bridge, the Instance project and its image.
    InstanceHost,
    /// The production container host: Incus, the bridge, the release project and its image.
    ReleaseHost,
    /// The Instance egress proxy (`orbit-agent proxy` on the Instance bridge).
    EgressProxy,
    /// Model access on the development Instance bridge.
    ModelForwarder,
    /// Varnish, the ingress HTTP edge cache.
    Varnish,
}

/// The shared parts each role uses.
pub fn parts(role: &str) -> &'static [Part] {
    match role {
        // The container host goes first on removal: its containers mount the runtime folder.
        // The egress proxy listens on the container bridge, so it goes before the
        // container host; the host's busy check runs before all of them ([`uninstall`]).
        "app-dev" => &[
            Part::ModelForwarder,
            Part::EgressProxy,
            Part::InstanceHost,
            Part::Caddy,
            Part::Runtime,
            Part::RuntimeCache,
        ],
        "app-prod" => &[
            Part::EgressProxy,
            Part::ReleaseHost,
            Part::Caddy,
            Part::Runtime,
            Part::RuntimeCache,
        ],
        "websocket" => &[Part::Caddy],
        mailpit::ROLE => &[Part::Caddy],
        // The public edge: Caddy (TLS/HTTP3) + Varnish (opt-in HTTP edge cache).
        "ingress" => &[Part::Varnish, Part::Caddy],
        _ => &[],
    }
}

/// The steps that install `role`. Every host-mutating role starts with an `/etc/os-release` check
/// so an unsupported distribution or Ubuntu release refuses before touching the host.
pub fn install(role: &str, s: &Settings) -> Vec<Step> {
    let body = match role {
        "app-dev" => app_dev::install(s),
        "app-prod" => app_prod::install(s),
        "database" => database::install(s),
        "websocket" => websocket::install(s),
        mailpit::ROLE => mailpit::install(s),
        "ingress" => {
            let mut steps = caddy::install(s);
            steps.extend(varnish::install(s));
            steps
        }
        // The hub itself comes with `vpn.converge`, which holds the peer list and zone. It drives the kernel's
        // WireGuard over netlink, so the role installs no package.
        "vpn" => Vec::new(),
        // `<prefix>-dns.service`, which owns port 53; `dns::activate` starts it, never the step runner.
        "dns" => dns::install(s),
        // The fleet's broker from the Hub's sealed config, adopted in place when one already runs.
        "nats" => nats::install(s),
        // The Hub's node runs the Hub from its own bootstrap; its role (`hub`, or `gateway` from an older Hub) installs
        // nothing.
        _ => return Vec::new(),
    };
    let mut steps = vec![Step::OsRelease {
        releases: crate::executor::node_setup::DEFAULT_RELEASES
            .iter()
            .map(|r| (*r).to_owned())
            .collect(),
    }];
    steps.extend(body);
    steps
}

/// The apt packages the steps of `role` install: every alternative of a [`Step::Packages`] entry and the package of each
/// pinned `.deb` the role fetches ([`pins::DEB_PACKAGES`]). A Tool never installs, updates, adopts or removes them.
pub fn packages(role: &str, s: &Settings) -> std::collections::BTreeSet<String> {
    install(role, s)
        .iter()
        .flat_map(|step| match step {
            Step::Packages(entries) => entries
                .iter()
                .flat_map(|entry| entry.split('|'))
                .map(str::to_owned)
                .collect(),
            Step::Fetch { url, .. } => pins::DEB_PACKAGES
                .iter()
                .filter(|(artifact, _)| url == artifact.url)
                .map(|(_, package)| (*package).to_owned())
                .collect(),
            _ => Vec::new(),
        })
        .collect()
}

/// The steps that remove `role`. `remaining` are the other roles still on the node: a
/// shared part stays while one of them uses it. `purge` also deletes kept data.
///
/// Every check that can refuse the removal comes first, before any part goes: a refused
/// removal leaves the role whole, so the role that stays active still has all its parts.
pub fn uninstall(role: &str, remaining: &[String], purge: bool, s: &Settings) -> Vec<Step> {
    let going: Vec<Part> = parts(role)
        .iter()
        .copied()
        .filter(|part| !remaining.iter().any(|r| parts(r).contains(part)))
        .collect();
    let mut steps: Vec<Step> = going.iter().filter_map(|p| refusal(*p, s)).collect();
    if role == "websocket" && !going.contains(&Part::Caddy) {
        // Caddy stays for other roles. Withdraw its live listener before stopping Reverb.
        steps.push(Step::Caddy(caddy::Change::RemoveWebsocket(
            caddy::Target::of(s),
        )));
    }
    steps.extend(match role {
        "database" => database::uninstall(s, purge),
        "websocket" => websocket::uninstall(s),
        "dns" => dns::uninstall(s),
        // A node's own Mailpit from before the fleet's, before the bridge it listens on.
        "app-dev" => mailpit::uninstall_own(s, remaining.iter().any(|r| r == mailpit::ROLE)),
        mailpit::ROLE => mailpit::uninstall_fleet(
            s,
            remaining.iter().any(|r| r == "app-dev") && mailpit::Files::of(s).own().is_some(),
        ),
        _ => Vec::new(),
    });
    for part in going {
        steps.extend(match part {
            Part::Caddy => caddy::uninstall(s),
            Part::Runtime => runtime::uninstall(s),
            Part::RuntimeCache => runtime::uninstall_cache(s),
            Part::InstanceHost => instances::uninstall(s, runtime::Flavor::Development),
            Part::ReleaseHost => instances::uninstall(s, runtime::Flavor::Production),
            Part::EgressProxy => egress::uninstall(s),
            Part::ModelForwarder => ai_forwarder::uninstall(s).into(),
            Part::Varnish => varnish::uninstall(s),
        });
    }
    steps
}

/// The step that refuses a part's removal while something still uses it, if the part has one.
fn refusal(part: Part, s: &Settings) -> Option<Step> {
    match part {
        Part::InstanceHost => Some(instances::removal_check(s, runtime::Flavor::Development)),
        Part::ReleaseHost => Some(instances::removal_check(s, runtime::Flavor::Production)),
        Part::Caddy
        | Part::Runtime
        | Part::RuntimeCache
        | Part::EgressProxy
        | Part::Varnish
        | Part::ModelForwarder => None,
    }
}

/// Fills `{{name}}` placeholders in an embedded template. Panics on a placeholder left
/// unfilled, which a test catches for every template.
pub fn render(template: &str, values: &[(&str, &str)]) -> String {
    let mut out = template.to_string();
    for (name, value) in values {
        out = out.replace(&format!("{{{{{name}}}}}"), value);
    }
    assert!(
        !out.contains("{{"),
        "template placeholder left unfilled: {out}"
    );
    out
}

/// A step that downloads a pinned artifact into the cache.
pub(crate) fn fetch(pin: &pins::Artifact, dest: String) -> Step {
    Step::Fetch {
        url: pin.url.into(),
        sha256: pin.sha256.into(),
        dest,
    }
}

/// Whether `value` is exactly 12 lowercase ASCII hexadecimal characters (`[0-9a-f]{12}`).
pub(crate) fn is_lower_hex_12(value: &str) -> bool {
    value.len() == 12
        && value
            .bytes()
            .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

/// Whether an error reading a `/proc/<pid>/...` entry means the process exited during the scan.
fn vanished(error: &std::io::Error) -> bool {
    const ESRCH: i32 = 3;
    error.kind() == std::io::ErrorKind::NotFound || error.raw_os_error() == Some(ESRCH)
}

/// The `/proc/<pid>` folders under `proc_root`. Fails when `proc_root` or one of its entries cannot be read.
fn proc_pids(proc_root: &std::path::Path) -> std::io::Result<Vec<std::path::PathBuf>> {
    let mut pids = Vec::new();
    for entry in std::fs::read_dir(proc_root)? {
        let entry = entry?;
        let name = entry.file_name();
        if name
            .to_str()
            .is_some_and(|pid| !pid.is_empty() && pid.bytes().all(|b| b.is_ascii_digit()))
        {
            pids.push(entry.path());
        }
    }
    Ok(pids)
}

/// Reads one `/proc/<pid>/...` entry with `read`: `None` when the process exited during the scan, an error naming the
/// entry for anything else, so a caller fails closed instead of taking an unreadable process as one that uses nothing.
fn proc_entry<T>(
    path: std::path::PathBuf,
    read: impl FnOnce(std::path::PathBuf) -> std::io::Result<T>,
) -> std::io::Result<Option<T>> {
    match read(path.clone()) {
        Ok(value) => Ok(Some(value)),
        Err(error) if vanished(&error) => Ok(None),
        Err(error) => Err(std::io::Error::new(
            error.kind(),
            format!("{}: {error}", path.display()),
        )),
    }
}

/// Reads `/proc/<pid>/exe` links under `proc_root`. Returns `Err` when `proc_root` or a process's link cannot be read,
/// so callers fail closed instead of treating an unreadable `/proc` as "no running processes". A process that exits
/// during the scan, or has no executable (a kernel thread), is skipped.
pub(crate) fn proc_exes(proc_root: &std::path::Path) -> std::io::Result<Vec<std::path::PathBuf>> {
    let mut exes = Vec::new();
    for pid in proc_pids(proc_root)? {
        exes.extend(proc_entry(pid.join("exe"), std::fs::read_link)?);
    }
    Ok(exes)
}

/// Every path under `prefix` that a process under `proc_root` names: its executable and working folder, its
/// command-line arguments, each value of its environment (split at `:`), its memory-mapped files and its open files.
/// A process loading files through a link (a Vite+ home's bundled Node) names them here though its executable lies
/// elsewhere. Filtering by `prefix` while scanning avoids buffering unrelated host paths, and `maps` is decoded lossy
/// so a non-UTF-8 mapped filename never aborts pruning. Fails like [`proc_exes`].
pub(crate) fn proc_paths(
    proc_root: &std::path::Path,
    prefix: &std::path::Path,
) -> std::io::Result<Vec<String>> {
    let prefix_str = prefix.to_string_lossy();
    let keep = |raw: &str| raw.starts_with(prefix_str.as_ref());
    let mut paths = Vec::new();
    for pid in proc_pids(proc_root)? {
        for link in ["exe", "cwd"] {
            if let Some(path) = proc_entry(pid.join(link), std::fs::read_link)? {
                let s = path.to_string_lossy();
                if keep(&s) {
                    paths.push(s.into_owned());
                }
            }
        }
        if let Some(cmdline) = proc_entry(pid.join("cmdline"), std::fs::read)? {
            for arg in cmdline.split(|b| *b == 0) {
                let s = String::from_utf8_lossy(arg);
                if keep(&s) {
                    paths.push(s.into_owned());
                }
            }
        }
        if let Some(environ) = proc_entry(pid.join("environ"), std::fs::read)? {
            for var in environ.split(|b| *b == 0) {
                let var = String::from_utf8_lossy(var);
                if let Some((_, value)) = var.split_once('=') {
                    for part in value.split(':') {
                        if keep(part) {
                            paths.push(part.to_owned());
                        }
                    }
                }
            }
        }
        if let Some(maps) = proc_entry(pid.join("maps"), std::fs::read)? {
            for line in maps.split(|b| *b == b'\n') {
                let line = String::from_utf8_lossy(line);
                if let Some(at) = line.find(" /") {
                    let path = line[at + 1..].trim_end_matches('\r');
                    if keep(path) {
                        paths.push(path.to_owned());
                    }
                }
            }
        }
        if let Some(fds) = proc_entry(pid.join("fd"), |dir| {
            std::fs::read_dir(dir)?.collect::<std::io::Result<Vec<_>>>()
        })? {
            for fd in fds {
                if let Some(path) = proc_entry(fd.path(), std::fs::read_link)? {
                    let s = path.to_string_lossy();
                    if keep(&s) {
                        paths.push(s.into_owned());
                    }
                }
            }
        }
    }
    Ok(paths)
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    pub fn settings(prefix: &str) -> Settings {
        Settings {
            firewall_ports: None,
            agent_nats_port: std::num::NonZeroU16::new(4253).unwrap(),
            prefix: prefix.into(),
            wireguard_interface: None,
            http_port: 80,
            https_port: 443,
            websocket_port: 8790,
            postgres_port: 5432,
            varnish_port: orbit_proto::role_settings::DEFAULT_VARNISH_PORT,
            varnish_admin_port: orbit_proto::role_settings::DEFAULT_VARNISH_ADMIN_PORT,
            varnish_origin_port: orbit_proto::role_settings::DEFAULT_VARNISH_ORIGIN_PORT,
            varnish_memory_mb: orbit_proto::role_settings::DEFAULT_VARNISH_MEMORY_MB,
            varnish_ignore_cookies: orbit_proto::role_settings::default_varnish_ignore_cookies(),
            state: format!("/var/lib/{prefix}/agent"),
            instance_proxy: None,
            instance_project: None,
            instance_pool: None,
            zfs_parent_dataset: None,
            zfs_arc_max: None,
            release_pool_size: None,
            role_settings: None,
            runtimes: None,
            conn_server: None,
            conn_server_url: EphemeralUrl::none(),
            provider_clis: None,
            broker: None,
            pki: None,
            agent: AgentBinary {
                path: format!("/opt/{prefix}-agent/0123456789ab/bin/orbit-agent"),
            },
        }
    }

    /// Every name a step creates or removes on the node.
    fn names(step: &Step, s: &Settings) -> Vec<String> {
        match step {
            Step::OsRelease { .. } | Step::Packages(_) | Step::WaitHttp { .. } => vec![],
            Step::RuntimePrune { root, .. }
            | Step::RuntimeAgentCli { root, .. }
            | Step::RuntimeRelease { root, .. }
            | Step::RuntimeConnServer { root, .. } => {
                vec![root.clone()]
            }
            Step::RuntimeTool(tool) => vec![tool.input().0.to_owned()],
            Step::CaddyBinary { binary, .. } => vec![binary.clone()],
            Step::CaddyPrune {
                versions_dir,
                cache_dir,
                ..
            } => vec![versions_dir.clone(), cache_dir.clone()],
            Step::User { name, home } => vec![name.clone(), home.clone()],
            Step::Dir(o) | Step::File { owned: o, .. } | Step::KeyFile { owned: o, .. } => {
                vec![o.path.clone()]
            }
            Step::Link { path, .. } | Step::Remove { path } => vec![sysctl_name(path)],
            Step::DropIn { owned, .. } => vec![owned.path.clone()],
            Step::Sysctl { owned, .. } => vec![sysctl_name(&owned.path)],
            Step::DatabaseServersRunning { prefix, .. } => vec![format!("{prefix}-db-*")],
            // A service step starts a unit another step wrote (or a system unit such as docker).
            Step::Service { .. } => vec![],
            // The distribution's unit: the step creates and removes nothing.
            Step::DisableStockUnit { .. } => vec![],
            // The cache belongs to every role of the node.
            Step::Fetch { .. } | Step::FetchConnServer { .. } => vec![],
            Step::IncusInstall { nested_conf, .. } => vec![nested_conf.clone()],
            Step::InstanceHostFree(r) | Step::InstanceHostRemove(r) => vec![
                r.project.clone(),
                r.pool.clone(),
                r.pkg_cache_volume.clone(),
                r.folder.clone(),
                r.guard_acl.clone(),
            ],
            Step::InstanceHost(h) => vec![
                h.project.clone(),
                h.pool.clone(),
                h.pkg_cache_volume.clone(),
                h.nested_source.clone(),
                h.zfs_arc_conf.clone(),
                h.egress.unit.clone(),
                h.egress.user.clone(),
                h.egress.binary.clone(),
                h.guard_acl.clone(),
            ],
            Step::InstanceImage(i) => {
                vec![
                    i.project.clone(),
                    i.pool.clone(),
                    i.image.clone(),
                    i.vp_home.clone(),
                ]
            }
            Step::DatabaseRemove { prefix, .. } => {
                vec![format!("{prefix}-db-*"), format!("{prefix}-*-data")]
            }
            Step::RemoveUnit { unit } => vec![unit.clone()],
            Step::RemoveUser { name } => vec![name.clone()],
            Step::ReverbContainer(r) => vec![r.directory.clone()],
            Step::RemoveReverb(name) => vec![name.clone()],
            Step::Release { package, .. } => {
                vec![format!("{}/tools/{package}", s.opt())]
            }
            Step::MailpitBind(b) | Step::MailpitAnswers(b) => {
                vec![b.file.path.clone(), b.database.clone()]
            }
            Step::Caddy(c) => c.names(),
            // The broker keeps nats-server's own names (`nats`, `/etc/nats`, `/var/lib/nats`, `nats-server.service`),
            // which the Hub's broker already uses, so the role adopts it in place. Its binary and download use the prefix.
            Step::NatsBroker(b) => vec![b.binary.clone(), b.archive.clone()],
        }
    }

    /// A file under `/etc/sysctl.d` without its two-digit load order (`60-`), which comes before the prefix.
    fn sysctl_name(path: &str) -> String {
        match path.strip_prefix("/etc/sysctl.d/") {
            Some(file) => format!("/etc/sysctl.d/{}", file.get(3..).unwrap_or(file)),
            None => path.to_owned(),
        }
    }

    fn all_plans(s: &Settings) -> Vec<(String, Vec<Step>)> {
        let mut plans = Vec::new();
        for role in orbit_proto::ROLES {
            plans.push((format!("add {role}"), install(role, s)));
            plans.push((format!("remove {role}"), uninstall(role, &[], true, s)));
        }
        plans
    }

    #[test]
    fn a_legacy_conn_server_identity_moves_to_conn_server_json_once() {
        use std::os::unix::fs::PermissionsExt as _;
        let dir = tempfile::tempdir().unwrap();
        let mut s = settings("orbit");
        s.state = dir.path().to_str().unwrap().to_owned();
        let identity = |c: &str| orbit_proto::conn_server::ConnServerIdentity {
            commit: c.repeat(40),
            sha256: c.repeat(64),
            bytes: 10,
        };
        let (new, old) = (
            dir.path().join("conn-server.json"),
            dir.path().join("station.json"),
        );
        let (a, b) = (identity("a"), identity("b"));

        // An invalid legacy file is neither used nor moved.
        std::fs::write(&old, "{}").unwrap();
        assert_eq!(s.read_persisted_conn_server(), None);
        assert!(old.exists() && !new.exists());

        // A valid one is read, moved with mode 0600, and keeps its digest.
        std::fs::write(&old, serde_json::to_vec(&a).unwrap()).unwrap();
        let read = s.effective().conn_server.expect("legacy identity");
        assert_eq!((read.digest(), read), (a.digest(), a.clone()));
        assert!(!old.exists());
        assert_eq!(
            std::fs::metadata(&new).unwrap().permissions().mode() & 0o777,
            0o600
        );
        assert_eq!(s.read_persisted_conn_server(), Some(a.clone()));

        // `conn-server.json` wins over a later `station.json`, also in a migration that raced a save.
        std::fs::write(&old, serde_json::to_vec(&b).unwrap()).unwrap();
        assert_eq!(s.read_persisted_conn_server(), Some(a.clone()));
        s.migrate_conn_server(&b).unwrap();
        assert_eq!(s.read_persisted_conn_server(), Some(a.clone()));
        assert!(!old.exists());

        // An unreadable current file never falls back, and a save removes the legacy file.
        std::fs::write(&old, serde_json::to_vec(&a).unwrap()).unwrap();
        std::fs::write(&new, "{}").unwrap();
        assert_eq!(s.read_persisted_conn_server(), None);
        s.save_conn_server(&b).unwrap();
        assert_eq!(s.read_persisted_conn_server(), Some(b));
        assert!(!old.exists());
    }

    #[test]
    fn every_name_uses_the_prefix() {
        let s = settings("orbit-alt");
        for (plan, steps) in all_plans(&s) {
            for step in &steps {
                for name in names(step, &s) {
                    let ok = name
                        .split('/')
                        .any(|part| part == "orbit-alt" || part.starts_with("orbit-alt-"));
                    assert!(ok, "{plan}: {name} does not use the prefix");
                }
            }
        }
    }

    #[test]
    fn plain_prefix_by_default_names() {
        let s = settings("orbit");
        let steps = install("app-dev", &s);
        assert!(steps.contains(&Step::Link {
            path: "/opt/orbit-runtime/current".into(),
            target: runtime::Layout::of(&orbit_proto::runtimes::NodeRuntimes::default()).view,
        }));
    }

    #[test]
    fn removal_keeps_parts_another_role_uses() {
        let s = settings("orbit");
        let alone = uninstall("app-dev", &[], false, &s);
        assert!(alone.iter().any(|st| matches!(
            st,
            Step::RemoveUnit { unit } if unit == "orbit-caddy.service"
        )));
        assert!(alone.contains(&Step::Remove {
            path: "/opt/orbit-runtime".into()
        }));
        // No role touches the agent's folder.
        assert!(
            !alone.iter().any(
                |st| matches!(st, Step::Remove { path } if path.starts_with("/opt/orbit-agent"))
            )
        );

        // app-prod keeps Caddy. App-dev owns Mailpit and the model forwarder.
        let with_prod = uninstall("app-dev", &["app-prod".into()], false, &s);
        let units: Vec<&Step> = with_prod
            .iter()
            .filter(|st| matches!(st, Step::RemoveUnit { .. }))
            .collect();
        assert_eq!(
            units,
            [
                &Step::RemoveUnit {
                    unit: "orbit-mailpit.service".into()
                },
                &Step::RemoveUnit {
                    unit: "orbit-ai-forwarder.service".into()
                },
            ]
        );
        // app-prod's release containers mount the same runtime folder, so the folder stays.
        assert!(!with_prod.contains(&Step::Remove {
            path: "/opt/orbit-runtime".into()
        }));
        assert!(!with_prod.contains(&Step::Remove {
            path: "/var/cache/orbit/runtime-parts".into()
        }));
        assert!(alone.contains(&Step::Remove {
            path: "/var/cache/orbit/runtime-parts".into()
        }));

        // The websocket role keeps Caddy. App-dev owns the other parts.
        let with_ws = uninstall("app-dev", &["websocket".into()], false, &s);
        let mut expected = vec![instances::removal_check(&s, runtime::Flavor::Development)];
        expected.extend(mailpit::uninstall_own(&s, false));
        expected.extend(ai_forwarder::uninstall(&s));
        expected.extend(egress::uninstall(&s));
        expected.extend(instances::uninstall(&s, runtime::Flavor::Development));
        expected.extend(runtime::uninstall(&s));
        expected.extend(runtime::uninstall_cache(&s));
        assert_eq!(with_ws, expected);
    }

    #[test]
    fn the_fleet_mailpit_goes_with_mail_dev_and_a_nodes_own_with_app_dev() {
        let s = settings("orbit");
        let removes = |role: &str, remaining: &[&str], unit: &str| {
            let remaining: Vec<String> = remaining.iter().map(|r| (*r).to_owned()).collect();
            uninstall(role, &remaining, false, &s).contains(&Step::RemoveUnit { unit: unit.into() })
        };
        let (fleet, own) = ("orbit-mail-dev.service", "orbit-mailpit.service");
        assert!(removes("mail-dev", &["app-dev"], fleet));
        assert!(!removes("mail-dev", &["app-dev"], own));
        assert!(removes("app-dev", &["mail-dev"], own));
        assert!(!removes("app-dev", &["mail-dev"], fleet));
        // Caddy stays while another role serves Routes with it.
        assert!(!removes("mail-dev", &["websocket"], "orbit-caddy.service"));
        assert!(removes("mail-dev", &[], "orbit-caddy.service"));
    }

    #[test]
    fn a_removal_checks_every_refusal_before_any_part_goes() {
        let s = settings("orbit");
        let is_check = |st: &Step| matches!(st, Step::InstanceHostFree(_));
        for (role, remaining) in [
            ("app-dev", vec![]),
            ("app-dev", vec!["websocket".to_string()]),
            ("app-prod", vec![]),
        ] {
            let steps = uninstall(role, &remaining, false, &s);
            assert!(is_check(&steps[0]), "{role}: {steps:?}");
            // Nothing is removed before the first check: Mailpit's unit and mail stay on a refusal.
            let first_removal = steps
                .iter()
                .position(|st| {
                    matches!(
                        st,
                        Step::RemoveUnit { .. } | Step::Remove { .. } | Step::RemoveUser { .. }
                    )
                })
                .expect("a removal");
            assert!(first_removal > 0, "{role}: {steps:?}");
        }
        // A role without a container host checks nothing.
        let ws = uninstall("websocket", &[], false, &s);
        assert!(!ws.iter().any(is_check), "{ws:?}");
    }

    #[test]
    fn role_packages_come_from_the_role_steps() {
        let s = settings("orbit");
        let dev = packages("app-dev", &s);
        for p in [
            "caddy",
            "incus-base",
            "incus-client",
            "btrfs-progs",
            "git",
            "zstd",
            "curl",
        ] {
            assert!(dev.contains(p), "app-dev owns {p}");
        }
        assert!(!dev.contains("squid"), "app-dev must not install squid");
        assert!(
            !dev.contains("nftables"),
            "app-dev must not install nftables"
        );
        let db = packages("database", &s);
        assert!(db.contains("docker.io") && db.contains("docker-ce"));
        assert!(
            packages("vpn", &s).is_empty(),
            "the hub needs no wireguard-tools"
        );
        assert!(
            packages("nats", &s).is_empty(),
            "the broker comes from its pinned release, not apt"
        );
        assert!(packages("gateway", &s).is_empty());
    }

    #[test]
    fn the_hub_role_installs_nothing_under_either_name() {
        let s = settings("orbit");
        for role in [orbit_proto::HUB_ROLE, orbit_proto::LEGACY_HUB_ROLE] {
            assert!(install(role, &s).is_empty(), "{role}");
            assert!(uninstall(role, &[], true, &s).is_empty(), "{role}");
        }
    }

    #[test]
    fn render_fills_placeholders() {
        assert_eq!(render("a {{x}} b {{x}}", &[("x", "1")]), "a 1 b 1");
    }

    #[test]
    #[should_panic(expected = "placeholder left unfilled")]
    fn render_refuses_unfilled_placeholders() {
        render("{{missing}}", &[]);
    }
}
