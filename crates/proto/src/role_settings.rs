//! Per-node role settings shared by the Gateway and the agent.
//!
//! These settings let a node customize the resources its roles create without colliding with
//! another installation on the same host (such as Beast running alongside an existing Orbit) and
//! let the Gateway name the ZFS parent dataset and ARC cap of an Instance host.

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

/// Default Mailpit SMTP and UI ports.
pub const DEFAULT_MAILPIT_SMTP_PORT: u16 = 1025;
pub const DEFAULT_MAILPIT_UI_PORT: u16 = 8025;

/// Per-node role settings stored by the Gateway and delivered to the agent on `role.add` and
/// `node.converge`. Every field is optional; omitted fields keep the node's defaults.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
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
    /// Mailpit's SMTP port on the Instance bridge (default 1025).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mailpit_smtp_port: Option<u16>,
    /// Mailpit's web UI port on loopback (default 8025).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mailpit_ui_port: Option<u16>,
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
    /// Whether no setting overrides its default.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        *self == Self::default()
    }

    /// Validates every field and cross-field constraints (distinct HTTP/HTTPS and Mailpit ports).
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
        if let Some(size) = self.release_pool_size
            && size < MIN_RELEASE_POOL_SIZE_BYTES
        {
            return Err(err(
                "release_pool_size",
                format!("must be at least {MIN_RELEASE_POOL_SIZE_BYTES} bytes (1 GiB)"),
            ));
        }
        if self.mailpit_smtp_port == Some(0) {
            return Err(err(
                "mailpit_smtp_port",
                "must be a port from 1 to 65535".to_owned(),
            ));
        }
        if self.mailpit_ui_port == Some(0) {
            return Err(err(
                "mailpit_ui_port",
                "must be a port from 1 to 65535".to_owned(),
            ));
        }
        let smtp = self.mailpit_smtp_port.unwrap_or(DEFAULT_MAILPIT_SMTP_PORT);
        let ui = self.mailpit_ui_port.unwrap_or(DEFAULT_MAILPIT_UI_PORT);
        if smtp == ui {
            return Err(err(
                "mailpit_smtp_port",
                "mailpit_smtp_port and mailpit_ui_port must be two different ports".to_owned(),
            ));
        }
        Ok(())
    }

    /// Canonical SHA-256 hex digest of these non-secret settings, for converge drift comparison.
    #[must_use]
    pub fn digest(&self) -> String {
        let bytes = serde_json::to_vec(self).expect("RoleSettings serializes");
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
            instance_project: Some("omega-instances".into()),
            instance_pool: Some("omega-instances".into()),
            zfs_parent_dataset: Some("fast".into()),
            zfs_arc_max: Some(16 * 1024 * 1024 * 1024),
            release_pool_size: Some(DEFAULT_RELEASE_POOL_SIZE_BYTES),
            mailpit_smtp_port: Some(1125),
            mailpit_ui_port: Some(8125),
        };
        assert_eq!(s.validate(), Ok(()));
        assert!(!s.is_empty());
        assert_eq!(s.digest().len(), 64);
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
        assert_eq!(
            RoleSettings {
                mailpit_smtp_port: Some(8025),
                ..Default::default()
            }
            .validate()
            .unwrap_err()
            .field,
            "mailpit_smtp_port"
        );
    }

    #[test]
    fn zfs_dataset_names_check_segments() {
        assert!(is_zfs_dataset("fast"));
        assert!(is_zfs_dataset("fast/omega-instances"));
        assert!(is_zfs_dataset("tank/sub.1/pool_2:a"));
        assert!(!is_zfs_dataset(""));
        assert!(!is_zfs_dataset("/fast"));
        assert!(!is_zfs_dataset("fast/"));
        assert!(!is_zfs_dataset("fast//a"));
        assert!(!is_zfs_dataset("fast/.."));
        assert!(!is_zfs_dataset("fast/a b"));
        assert!(!is_zfs_dataset("fast/a;rm"));
    }
}
