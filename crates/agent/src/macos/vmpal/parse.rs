//! Reads what `vmpal` prints: the VM list, one VM's status, and Apple's VM-limit refusal.

use std::collections::HashSet;

use serde_json::Value;

use super::names::orbit_clone_instance;

/// One VM of `vmpal list --json`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct VmEntry {
    pub(crate) name: String,
    /// Whether the VM runs, when the list says.
    pub(crate) running: Option<bool>,
}

/// What `vmpal status <name> --json` says of one VM.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct VmStatus {
    pub(crate) running: Option<bool>,
    /// The guest's NAT address, when the status carries one.
    pub(crate) address: Option<String>,
}

/// The VMs of `vmpal list --json`: a top-level array, or an object holding it under `vms`, `machines` or `items`.
/// An element is a name or an object with `name` (and optionally `running` or a `state`/`status` text).
pub(crate) fn parse_list(stdout: &str) -> Result<Vec<VmEntry>, String> {
    let value: Value =
        serde_json::from_str(stdout).map_err(|e| format!("vmpal list is not JSON: {e}"))?;
    let items = match &value {
        Value::Array(items) => items,
        Value::Object(map) => ["vms", "machines", "items"]
            .iter()
            .find_map(|key| map.get(*key).and_then(Value::as_array))
            .ok_or("vmpal list has no VM array")?,
        _ => return Err("vmpal list is neither an array nor an object".into()),
    };
    items
        .iter()
        .map(|item| match item {
            Value::String(name) => Ok(VmEntry {
                name: name.clone(),
                running: None,
            }),
            Value::Object(map) => {
                let name = map
                    .get("name")
                    .and_then(Value::as_str)
                    .ok_or("a VM of vmpal list has no name")?;
                Ok(VmEntry {
                    name: name.to_owned(),
                    running: running_of(item),
                })
            }
            _ => Err("a VM of vmpal list is neither a name nor an object".into()),
        })
        .collect()
}

/// The status of one VM, tolerating fields the CLI leaves out.
pub(crate) fn parse_status(stdout: &str) -> Result<VmStatus, String> {
    let value: Value =
        serde_json::from_str(stdout).map_err(|e| format!("vmpal status is not JSON: {e}"))?;
    if !value.is_object() {
        return Err("vmpal status is not an object".into());
    }
    let address = ["ip_address", "ipAddress", "ip", "address"]
        .iter()
        .find_map(|key| value.get(*key).and_then(Value::as_str))
        .filter(|a| a.parse::<std::net::Ipv4Addr>().is_ok())
        .map(str::to_owned);
    Ok(VmStatus {
        running: running_of(&value),
        address,
    })
}

fn running_of(value: &Value) -> Option<bool> {
    if let Some(running) = value.get("running").and_then(Value::as_bool) {
        return Some(running);
    }
    let state = ["state", "status"]
        .iter()
        .find_map(|key| value.get(*key).and_then(Value::as_str))?;
    Some(state.eq_ignore_ascii_case("running") || state.eq_ignore_ascii_case("starting"))
}

/// Whether a failed `vmpal` run hit Apple's limit of 2 running VMs per host.
pub(crate) fn is_vm_limit_error(stdout: &str, stderr: &str) -> bool {
    [stdout, stderr].iter().any(|text| {
        let text = text.to_ascii_lowercase();
        text.contains("vzerrorvirtualmachinelimitexceeded")
            || text.contains("maximum number of virtual machines")
    })
}

/// The clones of `listed` that belong to Orbit and whose Instance is not in `inventory`.
///
/// Anything else, `mac-base` and `mac-vm` included, is never returned.
pub(crate) fn orphans(listed: &[VmEntry], inventory: &HashSet<u64>) -> Vec<String> {
    listed
        .iter()
        .filter(|vm| orbit_clone_instance(&vm.name).is_some_and(|id| !inventory.contains(&id)))
        .map(|vm| vm.name.clone())
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lists_accept_an_array_or_a_wrapped_array() {
        let array = parse_list(
            r#"[{"name":"mac-base","state":"stopped"},{"name":"orbit-task-1","running":true}]"#,
        )
        .unwrap();
        assert_eq!(array[0].running, Some(false));
        assert_eq!(array[1].running, Some(true));
        let wrapped = parse_list(r#"{"vms":["a","b"]}"#).unwrap();
        assert_eq!(wrapped.len(), 2);
        assert!(parse_list("not json").is_err());
        assert!(parse_list(r#"{"other":1}"#).is_err());
        assert!(parse_list(r#"[{"id":1}]"#).is_err());
    }

    #[test]
    fn status_reads_the_nat_address_when_present() {
        let status = parse_status(r#"{"state":"running","ip_address":"192.168.64.5"}"#).unwrap();
        assert_eq!(status.running, Some(true));
        assert_eq!(status.address.as_deref(), Some("192.168.64.5"));
        let bare = parse_status(r#"{"ip":"not-an-ip"}"#).unwrap();
        assert_eq!(bare, VmStatus::default());
        assert!(parse_status("[]").is_err());
    }

    #[test]
    fn detects_apples_vm_limit_in_either_stream() {
        assert!(is_vm_limit_error(
            "",
            "Error Domain=VZErrorDomain Code=6 VZErrorVirtualMachineLimitExceeded"
        ));
        assert!(is_vm_limit_error(
            "The maximum number of virtual machines has been reached",
            ""
        ));
        assert!(is_vm_limit_error(
            "",
            "Maximum number of virtual machines running"
        ));
        assert!(!is_vm_limit_error("", "disk image is locked"));
        assert!(!is_vm_limit_error("", ""));
    }

    #[test]
    fn orphans_are_only_orbit_clones_missing_from_the_inventory() {
        let vm = |name: &str| VmEntry {
            name: name.into(),
            running: None,
        };
        let listed = [
            vm("mac-base"),
            vm("mac-vm"),
            vm("orbit-task-1"),
            vm("orbit-task-2"),
            vm("orbit-task-abc"),
            vm("nick-vm"),
        ];
        let inventory = HashSet::from([1]);
        assert_eq!(orphans(&listed, &inventory), ["orbit-task-2"]);
        assert_eq!(
            orphans(&listed, &HashSet::new()),
            ["orbit-task-1", "orbit-task-2"]
        );
    }
}
