//! Bounded, read-only host capacity capture for task copy admission.

use std::{collections::BTreeMap, path::PathBuf, time::Duration};

use laravel::db::AnyTransaction;
use serde::Deserialize;

use crate::{activity_http::gateway_db, families::node_tool::control_ssh};

const HOST_SHARE: u64 = 65_536;
const ID_MAP_SCRIPT: &str = concat!(
    "BUDGET = 2.0\n",
    include_str!("../../../../gateway/resources/instances/id-map-read.py")
);

#[derive(Deserialize)]
struct Report {
    uid: [u64; 2],
    gid: [u64; 2],
    containers: Vec<Container>,
}

#[derive(Deserialize)]
struct Container {
    project: String,
    name: String,
    config: BTreeMap<String, serde_json::Value>,
}

#[derive(Debug)]
pub struct HostCapacity {
    root: (u64, u64),
    held: Vec<(u64, u64)>,
    containers: Vec<String>,
}

#[derive(laravel::db::FromRow)]
struct Node {
    wireguard_ip: String,
    user: String,
    ssh_host_key_type: String,
    ssh_host_key: String,
    ssh_host_fingerprint: String,
}

/// Run PHP's fixed host reader with the Gateway's pinned SSH identity.
/// The caller performs this read before acquiring the Node admission lock.
pub async fn capture(node: i64) -> laravel::Result<Option<HostCapacity>> {
    let Some(node) = gateway_db()?
        .query(
            "select wireguard_ip,user,ssh_host_key_type,ssh_host_key,ssh_host_fingerprint
             from nodes where id=? and status='active' and wireguard_ip is not null
                and ssh_host_key_type is not null and ssh_host_key is not null and ssh_host_fingerprint is not null",
        )
        .bind(node)
        .select_one_as::<Node>()
        .await?
    else {
        return Ok(None);
    };
    let Some(home) = std::env::var_os("ORBIT_HOME") else {
        return Ok(None);
    };
    if node.wireguard_ip.parse::<std::net::IpAddr>().is_err() {
        return Ok(None);
    }
    let identity = PathBuf::from(home).join("ssh/id_ed25519");
    let (Ok(endpoint), Ok(host), Ok(ssh)) = (
        control_ssh::Endpoint::new(&node.wireguard_ip, 22, &node.user),
        control_ssh::HostKey::approved(
            &format!("{} {}", node.ssh_host_key_type, node.ssh_host_key),
            &node.ssh_host_fingerprint,
        ),
        control_ssh::SshIdentity::configured(&identity),
    ) else {
        return Ok(None);
    };
    let budget = Duration::from_secs(4);
    let response = ssh
        .read(
            &endpoint,
            &host,
            "timeout 3 python3 -",
            ID_MAP_SCRIPT.as_bytes(),
            1_048_576,
            tokio::time::Instant::now() + budget,
            budget,
        )
        .await;
    Ok(response.ok().as_deref().and_then(decode))
}

fn decode(bytes: &[u8]) -> Option<HostCapacity> {
    let report: Report = serde_json::from_slice(bytes).ok()?;
    let [uid, uid_len] = report.uid;
    let [gid, gid_len] = report.gid;
    if uid_len == 0 || gid_len == 0 {
        return None;
    }
    let mut capacity = HostCapacity {
        root: (
            uid.max(gid),
            uid.checked_add(uid_len)?.min(gid.checked_add(gid_len)?),
        ),
        held: Vec::new(),
        containers: Vec::new(),
    };
    for container in report.containers {
        capacity
            .containers
            .push(format!("{}/{}", container.project, container.name));
        let get = |key| {
            container
                .config
                .get(key)
                .and_then(serde_json::Value::as_str)
                .unwrap_or_default()
        };
        let enabled = |field| {
            matches!(
                get(field).to_ascii_lowercase().as_str(),
                "true" | "1" | "yes" | "on"
            )
        };
        if enabled("security.privileged") {
            continue;
        }
        let fixed = get("security.idmap.base");
        let base = if !fixed.is_empty() {
            fixed
        } else if enabled("security.idmap.isolated") {
            get("volatile.idmap.base")
        } else {
            continue;
        };
        let decimal = |text: &str| {
            text.bytes()
                .all(|b| b.is_ascii_digit())
                .then(|| text.parse::<u64>().ok())
                .flatten()
        };
        if let Some(base) = decimal(base) {
            let size = get("security.idmap.size");
            let size = decimal(size)
                .filter(|_| !size.starts_with('0'))
                .unwrap_or(HOST_SHARE);
            capacity.held.push((base, base.checked_add(size)?));
        }
    }
    Some(capacity)
}

impl HostCapacity {
    fn place(&self, size: u64) -> Option<u64> {
        if size == 0 {
            return None;
        }
        let mut held = self.held.clone();
        held.sort_unstable();
        let mut first = self.root.0.checked_add(HOST_SHARE)?;
        for (start, end) in held {
            let needed = first.checked_add(size)?;
            if needed <= start {
                break;
            }
            first = first.max(end);
        }
        (first.checked_add(size)? <= self.root.1).then_some(first)
    }

    fn reserve(&mut self, size: u64) -> Option<()> {
        let start = self.place(size)?;
        self.held.push((start, start.checked_add(size)?));
        Some(())
    }

    /// Account for an open create whose container was absent from the host read,
    /// then leave room for every default's next seed size.
    pub async fn check_copy_capacity(
        mut self,
        tx: &mut AnyTransaction<'_>,
        node: i64,
        size: u64,
    ) -> laravel::Result<CopyCapacity> {
        let rows = tx
            .query(
                "select r.incus_project,r.container_name,r.idmap_size,i.name,
                exists(select 1 from operations o where o.kind='instance.create'
                    and o.target_type='instance' and o.target_id=i.id
                    and o.status not in ('succeeded','failed','cancelled','interrupted'))
             from instance_runtimes r join instances i on i.id=r.instance_id
             where r.node_id=? and r.incus_project in ('orbit-instances','orbit-instances-nested')
             order by r.instance_id",
            )
            .bind(node)
            .select_as::<(String, String, Option<i64>, String, bool)>()
            .await?;
        let mut pending = 0;
        let mut pending_fit = true;
        let mut seed_sizes = Vec::new();
        for (project, name, recorded, instance, open) in rows {
            let range = if project == "orbit-instances-nested" {
                recorded
                    .and_then(|size| u64::try_from(size).ok())
                    .filter(|size| *size > 0)
                    .ok_or_else(|| crate::engine::fail("tasks.copy_id_ranges_unreadable"))?
            } else {
                HOST_SHARE
            };
            if instance == "default" && !seed_sizes.contains(&range) {
                seed_sizes.push(range);
            }
            if open && !self.containers.contains(&format!("{project}/{name}")) {
                pending += 1;
                pending_fit &= self.reserve(range).is_some();
            }
        }
        if !seed_sizes.contains(&size) {
            seed_sizes.push(size);
        }
        let mut free = 0;
        if pending_fit && self.reserve(size).is_some() {
            free = 1;
            if self.place(size).is_some() {
                free = 2;
            }
            seed_sizes.retain(|size| self.place(*size).is_none());
        }
        Ok(CopyCapacity {
            free,
            pending,
            seed_sizes_short: seed_sizes,
        })
    }
}

#[derive(Debug, Eq, PartialEq)]
pub struct CopyCapacity {
    pub free: u8,
    pub pending: usize,
    pub seed_sizes_short: Vec<u64>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn host_ranges_use_the_common_subordinate_range_and_hold_stopped_containers() {
        let mut host = decode(br#"{"uid":[100000,500000],"gid":[120000,450000],"containers":[
          {"project":"p","name":"stopped","config":{"security.idmap.isolated":"true","volatile.idmap.base":"185536","security.idmap.size":"65536"}},
          {"project":"p","name":"fixed","config":{"security.idmap.base":"350000","security.idmap.size":"65536"}},
          {"project":"p","name":"shared","config":{}},
          {"project":"p","name":"privileged","config":{"security.privileged":"YES","security.idmap.base":"251072"}}
        ]}"#).unwrap();
        assert_eq!(host.root, (120000, 570000));
        assert_eq!(host.containers.len(), 4);
        assert_eq!(host.place(65_536), Some(251072));
        host.reserve(65_536).unwrap();
        assert_eq!(host.place(65_536), Some(415536));
        assert_eq!(host.place(200_000), None);
        assert!(decode(br#"{"uid":[100000,0],"gid":[120000,450000],"containers":[]}"#).is_none());
    }
}
