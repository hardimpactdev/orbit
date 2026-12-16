//! Reads what `vmpal` prints: the VM list, one VM's status, and Apple's VM-limit refusal.
//!
//! The shapes are those of the installed VMPal: `list --json` is `{"vms":[{"name","state",...}]}` and a running VM's
//! `status --json` is `{"state":"running","vm":{"internetAddress",...},...}`. A VM that is not running has no status
//! JSON: `status` exits 1 with a plain message.

use std::collections::HashSet;

use serde::Deserialize;

use super::names::orbit_clone_instance;

/// One VM of `vmpal list --json`. Fields this agent does not read are ignored.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub(crate) struct VmEntry {
    pub(crate) name: String,
    #[serde(default)]
    pub(crate) state: Option<String>,
}

impl VmEntry {
    /// Whether `vmpal list --json` reported this VM as stopped.
    pub(crate) fn is_stopped(&self) -> bool {
        self.state
            .as_deref()
            .is_some_and(|s| s.eq_ignore_ascii_case("stopped"))
    }

    /// Whether `vmpal list --json` reported this VM as actively running or transitioning into/out of running.
    pub(crate) fn is_running(&self) -> bool {
        self.state.as_deref().is_some_and(|s| {
            s.eq_ignore_ascii_case("running")
                || s.eq_ignore_ascii_case("starting")
                || s.eq_ignore_ascii_case("pausing")
                || s.eq_ignore_ascii_case("resuming")
        })
    }
}

#[derive(Deserialize)]
struct VmList {
    vms: Vec<VmEntry>,
}

/// What `vmpal status <name> --json` says of one VM.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct VmStatus {
    /// Whether the VM's `state` is `running`.
    pub(crate) running: bool,
    /// The guest's NAT address (`vm.internetAddress`), when it has one.
    pub(crate) address: Option<String>,
}

#[derive(Deserialize)]
struct StatusJson {
    state: String,
    #[serde(default)]
    vm: StatusVm,
}

#[derive(Default, Deserialize)]
struct StatusVm {
    #[serde(default, rename = "internetAddress")]
    internet_address: Option<String>,
}

/// The VMs of `vmpal list --json`.
pub(crate) fn parse_list(stdout: &str) -> Result<Vec<VmEntry>, String> {
    serde_json::from_str::<VmList>(stdout)
        .map(|list| list.vms)
        .map_err(|e| format!("vmpal list is not the expected JSON: {e}"))
}

/// The status of one VM. An address that is not an IPv4 address reads as none.
pub(crate) fn parse_status(stdout: &str) -> Result<VmStatus, String> {
    let status: StatusJson = serde_json::from_str(stdout)
        .map_err(|e| format!("vmpal status is not the expected JSON: {e}"))?;
    Ok(VmStatus {
        running: status.state.eq_ignore_ascii_case("running"),
        address: status
            .vm
            .internet_address
            .filter(|a| a.parse::<std::net::Ipv4Addr>().is_ok()),
    })
}

/// Whether a failed `vmpal` run hit Apple's limit of 2 running VMs per host.
pub(crate) fn is_vm_limit_error(stdout: &str, stderr: &str) -> bool {
    [stdout, stderr].iter().any(|text| {
        let text = text.to_ascii_lowercase();
        text.contains("vzerrorvirtualmachinelimitexceeded")
            || text.contains("maximum number of virtual machines")
            || text.contains("macos vms are running already")
            || text.contains("as many as macos allows")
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

    /// A list as the installed VMPal prints it, trimmed to a few of its fields.
    const REAL_LIST: &str = r#"{"vms":[
        {"activity":null,"agentControl":true,"cpuCount":8,"guest":"macOS","id":"997F46D9-15F2-427D-8BA7-712C45E366B9",
         "internetAddress":"192.168.64.5","name":"nick-vm","state":"running","system":"macOS 27.2.1 (26B131)"},
        {"activity":null,"cpuCount":6,"id":"09A14BE1-90C9-4FD7-ACB3-09D8CBB099AA","internetAddress":null,
         "name":"mac-base","state":"stopped"}]}"#;

    #[test]
    fn lists_read_the_vms_array_of_the_real_cli() {
        let list = parse_list(REAL_LIST).unwrap();
        let names: Vec<_> = list.iter().map(|vm| vm.name.as_str()).collect();
        assert_eq!(names, ["nick-vm", "mac-base"]);
        assert_eq!(parse_list(r#"{"vms":[]}"#).unwrap(), []);
        assert!(parse_list("not json").is_err());
        assert!(parse_list("[]").is_err());
        assert!(parse_list(r#"{"other":1}"#).is_err());
        assert!(parse_list(r#"{"vms":[{"id":1}]}"#).is_err());
    }

    #[test]
    fn status_reads_the_state_and_the_nat_address_of_the_real_cli() {
        let status = parse_status(
            r#"{"available":true,"state":"running","vm":{"hostName":"mac-vm","internetAddress":"192.168.64.5",
                "localAddress":"192.168.128.3","name":"nick-vm"},"tools":null}"#,
        )
        .unwrap();
        assert!(status.running);
        assert_eq!(status.address.as_deref(), Some("192.168.64.5"));
        let no_address =
            parse_status(r#"{"state":"running","vm":{"internetAddress":"x"}}"#).unwrap();
        assert_eq!(
            no_address,
            VmStatus {
                running: true,
                address: None
            }
        );
        assert!(!parse_status(r#"{"state":"stopped"}"#).unwrap().running);
        assert!(parse_status("[]").is_err());
        assert!(parse_status(r#"{"vm":{}}"#).is_err());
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
    fn detects_vmpals_own_vm_limit_wording() {
        assert!(is_vm_limit_error(
            "",
            "vmpal: Two macOS VMs are running already, as many as macOS allows. Stop or suspend one first."
        ));
    }

    #[test]
    fn orphans_are_only_orbit_clones_missing_from_the_inventory() {
        let vm = |name: &str| VmEntry {
            name: name.into(),
            state: None,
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
