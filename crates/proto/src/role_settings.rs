//! Per-node role settings shared by the Hub and the agent.
//!
//! These settings let a node customize the resources its roles create without colliding with
//! another installation on the same host (such as Beast running alongside an existing Orbit) and
//! let the Hub name the ZFS parent dataset and ARC cap of an Instance host.

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

/// Minimum ZFS ARC cap a node setting may request (64 MiB).
pub const MIN_ZFS_ARC_MAX_BYTES: u64 = 64 * 1024 * 1024;

/// Minimum production release pool size a node setting may request (1 GiB).
pub const MIN_RELEASE_POOL_SIZE_BYTES: u64 = 1024 * 1024 * 1024;

/// Default size for a new file-backed Btrfs production release pool (5 GiB).
pub const DEFAULT_RELEASE_POOL_SIZE_BYTES: u64 = 5 * 1024 * 1024 * 1024;

/// Default Caddy HTTP and HTTPS ports.
pub const DEFAULT_CADDY_HTTP_PORT: u16 = 80;
pub const DEFAULT_CADDY_HTTPS_PORT: u16 = 443;

/// Default Varnish HTTP, admin, and Caddy origin loopback ports on an ingress node.
pub const DEFAULT_VARNISH_PORT: u16 = 16081;
pub const DEFAULT_VARNISH_ADMIN_PORT: u16 = 16082;
pub const DEFAULT_VARNISH_ORIGIN_PORT: u16 = 16083;

/// Bounds and default for Varnish's in-memory (`malloc`) cache size in MiB.
pub const MIN_VARNISH_MEMORY_MB: u32 = 16;
pub const MAX_VARNISH_MEMORY_MB: u32 = 4096;
pub const DEFAULT_VARNISH_MEMORY_MB: u32 = 128;

/// Upper bound for a nested development copy's optional memory cap (1 TiB).
pub const MAX_NESTED_MEMORY_CAP_GIB: u32 = 1024;

/// Most VMs Apple's Virtualization.framework runs on one macOS host at once, and the default cap.
pub const MAX_CONCURRENT_VMS_LIMIT: u8 = 2;

/// Maximum per-node slot ceiling for Linux Orbit task instance admission.
pub const MAX_TASK_SLOTS: u16 = 64;

/// Conservative default list of non-auth tracking/CDN cookies Varnish ignores before deciding
/// whether an incoming request is cookieless (cacheable) or carries app cookies (`pass`).
/// Entries match exact cookie names or prefix wildcards ending in `*`.
pub const DEFAULT_VARNISH_IGNORE_COOKIES: &[&str] = &[
    "_ga", "_ga_*", "_gid", "_gat", "_gat_*", "__utm*", "__cf_bm",
];

/// Maximum number of entries in [`RoleSettings::varnish_ignore_cookies`].
pub const MAX_VARNISH_IGNORE_COOKIES: usize = 64;

/// Default ignored-cookie patterns as owned strings.
#[must_use]
pub fn default_varnish_ignore_cookies() -> Vec<String> {
    DEFAULT_VARNISH_IGNORE_COOKIES
        .iter()
        .map(|s| (*s).to_owned())
        .collect()
}

/// Whether `pattern` is a valid Varnish ignored-cookie pattern: 1..=64 ASCII characters of
/// letters, digits, `_`, `-`, or `.` with at most one trailing `*` (never bare `*`).
#[must_use]
pub fn is_varnish_cookie_pattern(pattern: &str) -> bool {
    if pattern.is_empty() || pattern.len() > 64 {
        return false;
    }
    let literal = pattern.strip_suffix('*').unwrap_or(pattern);
    !literal.is_empty()
        && literal
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.'))
}

/// CPU type of a managed Linux node. Enrollment checks it before installing the agent.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LinuxArchitecture {
    #[default]
    #[serde(rename = "x86_64")]
    X86_64,
    Aarch64,
}

impl LinuxArchitecture {
    #[must_use]
    pub const fn machine(self) -> &'static str {
        match self {
            Self::X86_64 => "x86_64",
            Self::Aarch64 => "aarch64",
        }
    }
}

/// Per-node role settings stored by the Hub and delivered to the agent on `role.add` and
/// `node.converge`. Every field is optional; omitted fields keep the node's defaults.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RoleSettings {
    /// Caddy's HTTP port (default 80). When non-80, private Routes also answer on loopback HTTP so
    /// a front Caddy on the same host can terminate TLS and forward over localhost.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub caddy_http_port: Option<u16>,
    /// Caddy's HTTPS port (default 443).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub caddy_https_port: Option<u16>,
    /// Incus project for development Instances (default `<prefix>-instances`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub instance_project: Option<String>,
    /// Incus storage pool for development Instances (default `instance_project`, else
    /// `<prefix>-instances`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub instance_pool: Option<String>,
    /// Parent ZFS dataset on which a real node creates `<parent>/<pool>` for the Incus ZFS pool
    /// (for example `fast` -> `fast/orbit-instances`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub zfs_parent_dataset: Option<String>,
    /// Explicit ZFS ARC maximum in bytes. When absent, the agent applies Orbit's default:
    /// `min(max(1 GiB, MemTotal / 8), running_arc_max_if_nonzero)`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub zfs_arc_max: Option<u64>,
    /// Size in bytes for an `app-prod` node's file-backed Btrfs `orbit-releases` Incus storage
    /// pool (default 5 GiB, minimum 1 GiB).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub release_pool_size: Option<u64>,
    /// Retired: the ports of an `app-dev` node's own Mailpit from before the fleet one (`mail-dev`). Nothing sets,
    /// checks or reads them any more. The Hub only passes a stored value on, so an agent from before `mail-dev`
    /// keeps that Mailpit where the node's containers reach it, and drops it once the node has switched over. Not part
    /// of [`RoleSettings::digest`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mailpit_smtp_port: Option<u16>,
    /// Retired with [`RoleSettings::mailpit_smtp_port`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mailpit_ui_port: Option<u16>,
    /// Varnish's loopback HTTP port on an ingress node (default 16081).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub varnish_port: Option<u16>,
    /// Varnish's loopback management/admin port on an ingress node (default 16082).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub varnish_admin_port: Option<u16>,
    /// Caddy's loopback origin bridge port behind Varnish on an ingress node (default 16083).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub varnish_origin_port: Option<u16>,
    /// Varnish's in-memory (`malloc`) cache size in MiB (default 128, range 16..=4096).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub varnish_memory_mb: Option<u32>,
    /// Non-auth cookie names or trailing-`*` prefixes Varnish ignores before deciding whether a
    /// request is cookieless (`hash`) or carries app cookies (`pass`). `None` uses
    /// [`DEFAULT_VARNISH_IGNORE_COOKIES`]; `Some([])` passes on every `Cookie` header.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub varnish_ignore_cookies: Option<Vec<String>>,
    /// Whether the node's development Instance project admits nested-fleet Instances: containers that run their own
    /// Incus (`restricted.containers.nesting` and `restricted.containers.interception` set to `allow`). Off by default.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub nested_fleet: Option<bool>,
    /// Per-copy memory ceiling for nested development features, in whole GiB. Unset uses Project sizing.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub nested_memory_cap_gib: Option<u32>,
    /// The matched pair a nested default is staged from on this node, `<project>/<instance>` in its Incus (such as
    /// `orbit-instances-nested/orbit-base`, the source the fan-out tooling keeps for Orbit's default instance). A staged
    /// default needs this pair: without it the create is refused (`instance.nested_fleet_source_missing`), with no
    /// fallback to the Instance image.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub nested_fleet_source: Option<String>,
    /// Opt a macOS host into Remote Control. Only an explicit true enables it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub remote_control: Option<bool>,
    /// Offer a macOS host's simulators and emulators to granted devices, independently of
    /// [`RoleSettings::remote_control`]. Only an explicit true enables it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub devices: Option<bool>,
    /// Let agents in vouched Instances use the devices this Mac offers. Only an explicit true allows it, and it opens
    /// nothing while [`RoleSettings::devices`] is off. The Mac ends agent sessions alone when it goes off.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub devices_allow_agents: Option<bool>,
    /// Serve Remote Control Terminal on a Linux or macOS node. Only an explicit true enables it. The node applies it from
    /// its own order ([`crate::remote_control::RemoteControlTerminalOrder`]), so it is not part of
    /// [`RoleSettings::digest`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub remote_control_terminal: Option<bool>,
    /// The most task VMs the Hub runs at once on a macOS node (`1` or `2`, default `2`). The Hub reads it when it
    /// admits a task's VM, so it takes effect without `node:converge` and is not part of [`RoleSettings::digest`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_concurrent_vms: Option<u8>,
    /// Hub-only Mac placement priority. Higher values fill first.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub task_priority: Option<i32>,
    /// Whether this macOS or Linux `app-dev` node is opted into running Orbit task Instances (`true` = eligible, `false` =
    /// disabled, `None` = unset). The Hub reads it when admitting task Instances, so it takes effect without
    /// `node:converge` and is not part of [`RoleSettings::digest`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub task_instances: Option<bool>,
    /// Maximum number of awake or creating task Instances on this node before new Linux task Instances stop admitting
    /// onto it (`1..=64`). Feature Instances, defaults and sleeping task Instances never count. The Hub reads it on
    /// admission, so it takes effect without `node:converge` and is not part of [`RoleSettings::digest`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub task_slots: Option<u16>,
    /// Set only at enrollment. Older Linux nodes all run x86_64.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub linux_architecture: Option<LinuxArchitecture>,
}

impl RoleSettings {
    #[must_use]
    pub fn linux_arch(&self) -> LinuxArchitecture {
        self.linux_architecture.unwrap_or_default()
    }

    /// The cap on concurrent task VMs in force: the stored value, else [`MAX_CONCURRENT_VMS_LIMIT`].
    #[must_use]
    pub fn concurrent_vms(&self) -> u8 {
        self.max_concurrent_vms.unwrap_or(MAX_CONCURRENT_VMS_LIMIT)
    }

    /// Whether the Mac offers its devices.
    #[must_use]
    pub fn offers_devices(&self) -> bool {
        self.devices == Some(true)
    }

    /// Whether the Mac offers its devices to agents in vouched Instances. Each switch is off until set.
    #[must_use]
    pub fn offers_devices_to_agents(&self) -> bool {
        self.offers_devices() && self.devices_allow_agents == Some(true)
    }

    /// Whether the node serves Remote Control Terminal.
    #[must_use]
    pub fn serves_terminal(&self) -> bool {
        self.remote_control_terminal == Some(true)
    }

    /// What a Mac's device relay should do, once either device switch was ever set.
    #[must_use]
    pub fn device_settings(&self) -> Option<crate::host_link::DeviceSettings> {
        (self.devices.is_some() || self.devices_allow_agents.is_some()).then(|| {
            crate::host_link::DeviceSettings {
                enabled: self.offers_devices(),
                allow_agents: self.devices_allow_agents == Some(true),
            }
        })
    }

    /// Whether any setting a macOS host applies on `node.converge` was ever made, on or off.
    #[must_use]
    pub fn configures_mac_host(&self) -> bool {
        self.remote_control.is_some()
            || self.devices.is_some()
            || self.devices_allow_agents.is_some()
    }

    /// Whether the node hosts nested-fleet Instances.
    #[must_use]
    pub fn hosts_nested_fleet(&self) -> bool {
        self.nested_fleet == Some(true)
    }
}

/// A validation error naming the offending field and why it was refused.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RoleSettingError {
    pub field: &'static str,
    pub message: String,
}

impl std::fmt::Display for RoleSettingError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}: {}", self.field, self.message)
    }
}

impl std::error::Error for RoleSettingError {}

/// Whether `name` is a valid Incus project or storage pool name: 1..=63 lowercase letters,
/// digits, or inner hyphens, starting and ending with a letter or digit.
#[must_use]
pub fn is_incus_name(name: &str) -> bool {
    (1..=63).contains(&name.len())
        && !name.starts_with('-')
        && !name.ends_with('-')
        && name
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
}

/// Whether `dataset` is a valid ZFS dataset name: slash-separated segments, 1..=200 bytes, each
/// starting with an ASCII alphanumeric and containing only ASCII alphanumeric, `_`, `.`, `:`, `-`
/// (never `.` or `..`).
#[must_use]
pub fn is_zfs_dataset(dataset: &str) -> bool {
    (1..=200).contains(&dataset.len())
        && dataset.split('/').all(|seg| {
            !seg.is_empty()
                && seg != "."
                && seg != ".."
                && seg.as_bytes()[0].is_ascii_alphanumeric()
                && seg
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b':' | b'-'))
        })
}

impl RoleSettings {
    /// These settings without the retired Mailpit ports: what the Hub shows, and what it stores once the node's own
    /// Mailpit is gone.
    #[must_use]
    pub fn without_retired(&self) -> Self {
        Self {
            mailpit_smtp_port: None,
            mailpit_ui_port: None,
            ..self.clone()
        }
    }

    /// Whether no setting overrides its default.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        *self == Self::default()
    }

    /// Validates every field and cross-field constraints (distinct HTTP/HTTPS and Varnish ports).
    ///
    /// # Errors
    ///
    /// Returns [`RoleSettingError`] for the first invalid field.
    pub fn validate(&self) -> Result<(), RoleSettingError> {
        let err = |field: &'static str, message: String| RoleSettingError { field, message };
        if self.caddy_http_port == Some(0) {
            return Err(err(
                "caddy_http_port",
                "must be a port from 1 to 65535".to_owned(),
            ));
        }
        if self.caddy_https_port == Some(0) {
            return Err(err(
                "caddy_https_port",
                "must be a port from 1 to 65535".to_owned(),
            ));
        }
        let http = self.caddy_http_port.unwrap_or(DEFAULT_CADDY_HTTP_PORT);
        let https = self.caddy_https_port.unwrap_or(DEFAULT_CADDY_HTTPS_PORT);
        if http == https {
            return Err(err(
                "caddy_http_port",
                "caddy_http_port and caddy_https_port must be two different ports".to_owned(),
            ));
        }
        if let Some(project) = &self.instance_project
            && (!is_incus_name(project) || project == "default")
        {
            return Err(err(
                "instance_project",
                "must be 1 to 63 lowercase letters, digits, or inner hyphens, and not default"
                    .to_owned(),
            ));
        }
        if let Some(pool) = &self.instance_pool
            && !is_incus_name(pool)
        {
            return Err(err(
                "instance_pool",
                "must be 1 to 63 lowercase letters, digits, or inner hyphens".to_owned(),
            ));
        }
        if let Some(parent) = &self.zfs_parent_dataset
            && !is_zfs_dataset(parent)
        {
            return Err(err(
                "zfs_parent_dataset",
                "must be a valid ZFS dataset name (for example fast or fast/orbit)".to_owned(),
            ));
        }
        if let Some(cap) = self.zfs_arc_max
            && cap < MIN_ZFS_ARC_MAX_BYTES
        {
            return Err(err(
                "zfs_arc_max",
                format!("must be at least {MIN_ZFS_ARC_MAX_BYTES} bytes (64 MiB)"),
            ));
        }
        if let Some(cap) = self.max_concurrent_vms
            && !(1..=MAX_CONCURRENT_VMS_LIMIT).contains(&cap)
        {
            return Err(err(
                "max_concurrent_vms",
                format!("must be an integer from 1 to {MAX_CONCURRENT_VMS_LIMIT}"),
            ));
        }
        if self
            .task_priority
            .is_some_and(|p| !(-1000..=1000).contains(&p))
        {
            return Err(err(
                "task_priority",
                "must be an integer from -1000 to 1000".into(),
            ));
        }
        if let Some(slots) = self.task_slots
            && !(1..=MAX_TASK_SLOTS).contains(&slots)
        {
            return Err(err(
                "task_slots",
                format!("must be an integer from 1 to {MAX_TASK_SLOTS}"),
            ));
        }
        if let Some(cap) = self.nested_memory_cap_gib
            && !(1..=MAX_NESTED_MEMORY_CAP_GIB).contains(&cap)
        {
            return Err(err(
                "nested_memory_cap_gib",
                format!("must be an integer from 1 to {MAX_NESTED_MEMORY_CAP_GIB} GiB"),
            ));
        }
        if let Some(source) = &self.nested_fleet_source
            && !crate::nested_fleet::valid_source(source)
        {
            return Err(err(
                "nested_fleet_source",
                "must be <project>/<instance> in the node's Incus, not in the default project"
                    .to_owned(),
            ));
        }
        if let Some(size) = self.release_pool_size
            && size < MIN_RELEASE_POOL_SIZE_BYTES
        {
            return Err(err(
                "release_pool_size",
                format!("must be at least {MIN_RELEASE_POOL_SIZE_BYTES} bytes (1 GiB)"),
            ));
        }
        for (field, value) in [
            ("varnish_port", self.varnish_port),
            ("varnish_admin_port", self.varnish_admin_port),
            ("varnish_origin_port", self.varnish_origin_port),
        ] {
            if value == Some(0) {
                return Err(err(field, "must be a port from 1 to 65535".to_owned()));
            }
        }
        let v_http = self.varnish_port.unwrap_or(DEFAULT_VARNISH_PORT);
        let v_admin = self
            .varnish_admin_port
            .unwrap_or(DEFAULT_VARNISH_ADMIN_PORT);
        let v_origin = self
            .varnish_origin_port
            .unwrap_or(DEFAULT_VARNISH_ORIGIN_PORT);
        if v_http == v_admin || v_http == v_origin || v_admin == v_origin {
            return Err(err(
                "varnish_port",
                "varnish_port, varnish_admin_port and varnish_origin_port must be three different ports"
                    .to_owned(),
            ));
        }
        if let Some(mb) = self.varnish_memory_mb
            && !(MIN_VARNISH_MEMORY_MB..=MAX_VARNISH_MEMORY_MB).contains(&mb)
        {
            return Err(err(
                "varnish_memory_mb",
                format!("must be between {MIN_VARNISH_MEMORY_MB} and {MAX_VARNISH_MEMORY_MB} MiB"),
            ));
        }
        if let Some(cookies) = &self.varnish_ignore_cookies {
            if cookies.len() > MAX_VARNISH_IGNORE_COOKIES {
                return Err(err(
                    "varnish_ignore_cookies",
                    format!("must contain at most {MAX_VARNISH_IGNORE_COOKIES} cookie patterns"),
                ));
            }
            for pattern in cookies {
                if !is_varnish_cookie_pattern(pattern) {
                    return Err(err(
                        "varnish_ignore_cookies",
                        format!(
                            "invalid cookie pattern {pattern:?}: use 1 to 64 ASCII letters, digits, '_', '-', or '.' with an optional trailing '*'"
                        ),
                    ));
                }
            }
        }
        Ok(())
    }

    /// Canonical SHA-256 hex digest of these non-secret settings, for converge drift comparison.
    #[must_use]
    pub fn digest(&self) -> String {
        // The Hub alone reads `task_priority`, `max_concurrent_vms`, `task_instances`, and `task_slots`, and
        // nothing reads the retired Mailpit ports: changing them is never converge drift. A Mac applies the device
        // switches from their own order ([`RoleSettings::device_settings`]), and every node the Terminal switch from
        // its own: in here they would set a Mac's screen up again and end its viewer.
        let held = Self {
            mailpit_smtp_port: None,
            mailpit_ui_port: None,
            task_priority: None,
            max_concurrent_vms: None,
            task_instances: None,
            task_slots: None,
            devices: None,
            devices_allow_agents: None,
            remote_control_terminal: None,
            ..self.clone()
        };
        let bytes = serde_json::to_vec(&held).expect("RoleSettings serializes");
        let sum = Sha256::digest(bytes);
        sum.iter().map(|b| format!("{b:02x}")).collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validates_beast_settings() {
        let s = RoleSettings {
            caddy_http_port: Some(8480),
            caddy_https_port: Some(8444),
            instance_project: Some("alt-instances".into()),
            instance_pool: Some("alt-instances".into()),
            zfs_parent_dataset: Some("fast".into()),
            zfs_arc_max: Some(16 * 1024 * 1024 * 1024),
            release_pool_size: Some(DEFAULT_RELEASE_POOL_SIZE_BYTES),
            ..Default::default()
        };
        assert_eq!(s.validate(), Ok(()));
        assert!(!s.is_empty());
        assert_eq!(s.digest().len(), 64);
    }

    #[test]
    fn priority_is_bounded_and_hub_only() {
        for priority in [-1001, -1000, 0, 1000, 1001] {
            let settings = RoleSettings {
                task_priority: Some(priority),
                ..Default::default()
            };
            assert_eq!(settings.validate().is_ok(), priority.abs() <= 1000);
            assert_eq!(settings.digest(), RoleSettings::default().digest());
        }
    }

    #[test]
    fn devices_switches_never_change_the_digest_screen_is_applied_by() {
        for remote_control in [None, Some(false), Some(true)] {
            let screen = RoleSettings {
                remote_control,
                ..Default::default()
            };
            assert_eq!(screen.device_settings(), None);
            for (devices, agents) in [
                (Some(true), None),
                (Some(true), Some(true)),
                (Some(true), Some(false)),
                (Some(false), Some(true)),
            ] {
                let settings = RoleSettings {
                    devices,
                    devices_allow_agents: agents,
                    ..screen.clone()
                };
                assert_eq!(settings.digest(), screen.digest());
                assert_eq!(
                    settings.device_settings(),
                    Some(crate::host_link::DeviceSettings {
                        enabled: devices == Some(true),
                        allow_agents: agents == Some(true),
                    })
                );
            }
        }
    }

    /// A node applies the Terminal switch from its own order, so a converge never sets a Mac's screen up again for it.
    #[test]
    fn terminal_switch_is_off_by_default_and_never_changes_the_digest() {
        assert!(!RoleSettings::default().serves_terminal());
        for remote_control in [None, Some(false), Some(true)] {
            let screen = RoleSettings {
                remote_control,
                ..Default::default()
            };
            for terminal in [Some(false), Some(true)] {
                let settings = RoleSettings {
                    remote_control_terminal: terminal,
                    ..screen.clone()
                };
                assert_eq!(settings.validate(), Ok(()));
                assert_eq!(settings.serves_terminal(), terminal == Some(true));
                assert_eq!(settings.digest(), screen.digest());
                assert_eq!(settings.device_settings(), None);
                let json = serde_json::to_value(&settings).unwrap();
                assert_eq!(json["remote_control_terminal"], terminal.unwrap());
                assert_eq!(
                    serde_json::from_value::<RoleSettings>(json).unwrap(),
                    settings
                );
            }
        }
    }

    #[test]
    fn max_concurrent_vms_is_one_or_two_and_never_converge_drift() {
        assert_eq!(RoleSettings::default().concurrent_vms(), 2);
        for cap in [1, 2] {
            let s = RoleSettings {
                max_concurrent_vms: Some(cap),
                ..Default::default()
            };
            assert_eq!(s.validate(), Ok(()));
            assert_eq!(s.concurrent_vms(), cap);
            assert_eq!(s.digest(), RoleSettings::default().digest());
        }
        for cap in [0, 3, 255] {
            let err = RoleSettings {
                max_concurrent_vms: Some(cap),
                ..Default::default()
            }
            .validate()
            .unwrap_err();
            assert_eq!(err.field, "max_concurrent_vms");
        }
    }

    #[test]
    fn architecture_is_explicit_for_arm_and_omitted_on_existing_nodes() {
        let existing = RoleSettings::default();
        assert_eq!(existing.linux_arch(), LinuxArchitecture::X86_64);
        assert_eq!(serde_json::to_string(&existing).unwrap(), "{}");
        for cpu in [LinuxArchitecture::X86_64, LinuxArchitecture::Aarch64] {
            let input = serde_json::json!({"linux_architecture":cpu.machine()});
            let settings: RoleSettings = serde_json::from_value(input.clone()).unwrap();
            assert_eq!(settings.linux_arch(), cpu);
            assert_eq!(serde_json::to_value(settings).unwrap(), input);
        }
        assert!(
            serde_json::from_str::<RoleSettings>(r#"{"linux_architecture":"unknown"}"#).is_err()
        );
    }

    #[test]
    fn task_instances_and_task_slots_validate_roundtrip_and_never_converge_drift() {
        let base_digest = RoleSettings::default().digest();
        let with_port = RoleSettings {
            caddy_http_port: Some(8480),
            ..Default::default()
        };
        let with_port_digest = with_port.digest();

        for (task_instances, task_slots) in [
            (Some(true), None),
            (Some(false), None),
            (None, Some(1)),
            (None, Some(MAX_TASK_SLOTS)),
            (Some(true), Some(8)),
            (Some(false), Some(MAX_TASK_SLOTS)),
        ] {
            let s = RoleSettings {
                task_instances,
                task_slots,
                ..Default::default()
            };
            assert_eq!(s.validate(), Ok(()), "{s:?}");
            assert_eq!(s.digest(), base_digest, "no drift from default for {s:?}");

            let json = serde_json::to_value(&s).unwrap();
            let decoded: RoleSettings = serde_json::from_value(json).unwrap();
            assert_eq!(decoded, s);

            let combined = RoleSettings {
                task_instances,
                task_slots,
                ..with_port.clone()
            };
            assert_eq!(combined.validate(), Ok(()));
            assert_eq!(
                combined.digest(),
                with_port_digest,
                "no drift from non-default settings for {combined:?}"
            );
        }

        for bad in [0, MAX_TASK_SLOTS + 1, u16::MAX] {
            let err = RoleSettings {
                task_slots: Some(bad),
                ..Default::default()
            }
            .validate()
            .unwrap_err();
            assert_eq!(err.field, "task_slots", "slots {bad}");
            assert_eq!(
                err.message,
                format!("must be an integer from 1 to {MAX_TASK_SLOTS}")
            );
        }
    }

    /// Stored settings and orders may come from a newer release. Requests are checked where the Hub takes them.
    #[test]
    fn a_setting_of_another_release_is_skipped() {
        let newer = serde_json::json!({"caddy_http_port": 8480, "a_later_setting": true});
        let read: RoleSettings = serde_json::from_value(newer).unwrap();
        let known = RoleSettings {
            caddy_http_port: Some(8480),
            ..RoleSettings::default()
        };
        assert_eq!(read, known);
    }

    #[test]
    fn validates_and_roundtrips_release_pool_size() {
        let default = RoleSettings::default();
        assert_eq!(default.release_pool_size, None);
        assert_eq!(default.validate(), Ok(()));
        assert_eq!(serde_json::to_string(&default).unwrap(), "{}");

        for size in [
            MIN_RELEASE_POOL_SIZE_BYTES,
            DEFAULT_RELEASE_POOL_SIZE_BYTES,
            12 * 1024 * 1024 * 1024,
        ] {
            let s = RoleSettings {
                release_pool_size: Some(size),
                ..Default::default()
            };
            assert_eq!(s.validate(), Ok(()), "size {size}");
            let json = serde_json::to_value(&s).unwrap();
            assert_eq!(json, serde_json::json!({"release_pool_size": size}));
            let decoded: RoleSettings = serde_json::from_value(json).unwrap();
            assert_eq!(decoded, s);
        }

        for bad in [0, 512 * 1024 * 1024, MIN_RELEASE_POOL_SIZE_BYTES - 1] {
            let err = RoleSettings {
                release_pool_size: Some(bad),
                ..Default::default()
            }
            .validate()
            .unwrap_err();
            assert_eq!(err.field, "release_pool_size", "size {bad}");
        }
    }

    #[test]
    fn rejects_invalid_fields() {
        assert_eq!(
            RoleSettings {
                caddy_http_port: Some(443),
                ..Default::default()
            }
            .validate()
            .unwrap_err()
            .field,
            "caddy_http_port"
        );
        assert_eq!(
            RoleSettings {
                caddy_http_port: Some(8480),
                caddy_https_port: Some(8480),
                ..Default::default()
            }
            .validate()
            .unwrap_err()
            .field,
            "caddy_http_port"
        );
        assert_eq!(
            RoleSettings {
                instance_project: Some("default".into()),
                ..Default::default()
            }
            .validate()
            .unwrap_err()
            .field,
            "instance_project"
        );
        assert_eq!(
            RoleSettings {
                instance_project: Some("Bad_Name".into()),
                ..Default::default()
            }
            .validate()
            .unwrap_err()
            .field,
            "instance_project"
        );
        assert_eq!(
            RoleSettings {
                zfs_parent_dataset: Some("/fast".into()),
                ..Default::default()
            }
            .validate()
            .unwrap_err()
            .field,
            "zfs_parent_dataset"
        );
        assert_eq!(
            RoleSettings {
                zfs_parent_dataset: Some("fast/../other".into()),
                ..Default::default()
            }
            .validate()
            .unwrap_err()
            .field,
            "zfs_parent_dataset"
        );
        assert_eq!(
            RoleSettings {
                zfs_arc_max: Some(1024),
                ..Default::default()
            }
            .validate()
            .unwrap_err()
            .field,
            "zfs_arc_max"
        );
    }

    /// Settings stored before the fleet Mailpit still load, whatever they hold, never count as drift, and drop out.
    #[test]
    fn role_settings_tolerate_and_drop_the_retired_mailpit_ports() {
        let stored: RoleSettings = serde_json::from_str(
            r#"{"caddy_http_port":8480,"mailpit_smtp_port":8025,"mailpit_ui_port":0}"#,
        )
        .unwrap();
        assert_eq!(stored.validate(), Ok(()));
        let kept = RoleSettings {
            caddy_http_port: Some(8480),
            ..Default::default()
        };
        assert_eq!(stored.digest(), kept.digest());
        assert_eq!(stored.without_retired(), kept);
        assert_eq!(
            serde_json::to_string(&stored.without_retired()).unwrap(),
            r#"{"caddy_http_port":8480}"#
        );
    }

    #[test]
    fn zfs_dataset_names_check_segments() {
        assert!(is_zfs_dataset("fast"));
        assert!(is_zfs_dataset("fast/alt-instances"));
        assert!(is_zfs_dataset("tank/sub.1/pool_2:a"));
        assert!(!is_zfs_dataset(""));
        assert!(!is_zfs_dataset("/fast"));
        assert!(!is_zfs_dataset("fast/"));
        assert!(!is_zfs_dataset("fast//a"));
        assert!(!is_zfs_dataset("fast/.."));
        assert!(!is_zfs_dataset("fast/a b"));
        assert!(!is_zfs_dataset("fast/a;rm"));
    }

    #[test]
    fn validates_varnish_ignore_cookies() {
        let defaults = default_varnish_ignore_cookies();
        assert!(!defaults.is_empty());
        assert_eq!(
            RoleSettings {
                varnish_ignore_cookies: Some(defaults),
                ..Default::default()
            }
            .validate(),
            Ok(())
        );
        assert_eq!(
            RoleSettings {
                varnish_ignore_cookies: Some(vec![]),
                ..Default::default()
            }
            .validate(),
            Ok(())
        );
        assert_eq!(
            RoleSettings {
                varnish_ignore_cookies: Some(vec!["cookie.consent".into(), "_pk_*".into()]),
                ..Default::default()
            }
            .validate(),
            Ok(())
        );

        for bad in [
            "",
            "*",
            "a*b",
            "_ga**",
            "bad cookie",
            "foo;bar",
            "foo=bar",
            "(evil)",
        ] {
            assert!(!is_varnish_cookie_pattern(bad), "pattern {bad:?}");
            let err = RoleSettings {
                varnish_ignore_cookies: Some(vec![bad.into()]),
                ..Default::default()
            }
            .validate()
            .unwrap_err();
            assert_eq!(err.field, "varnish_ignore_cookies");
        }

        let too_many: Vec<String> = (0..=MAX_VARNISH_IGNORE_COOKIES)
            .map(|i| format!("c_{i}"))
            .collect();
        assert_eq!(
            RoleSettings {
                varnish_ignore_cookies: Some(too_many),
                ..Default::default()
            }
            .validate()
            .unwrap_err()
            .field,
            "varnish_ignore_cookies"
        );
    }
}
