//! Reads what `vmpal` prints: the VM list, one VM's status and settings, and Apple's VM-limit refusal.
//!
//! The shapes are those of the installed VMPal: `list --json` is `{"vms":[{"name","state",...}]}`, a running VM's
//! `status --json` is `{"state":"running","vm":{"internetAddress",...},...}` and `info --json` holds
//! `{"settings":{"clipboard","dragAndDrop","sharedFolders",...},...}`. A VM that is not running has no status JSON:
//! `status` exits 1 with a plain message.

use std::collections::{BTreeSet, HashSet};

use serde::Deserialize;

use super::names::{is_ephemeral_clone, orbit_clone_instance};

/// One VM of `vmpal list --json`. Fields this agent does not read are ignored.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub(crate) struct VmEntry {
    pub(crate) name: String,
    pub(crate) id: Option<String>,
    #[serde(default)]
    pub(crate) state: Option<String>,
    #[serde(default)]
    guest: Option<String>,
}

impl VmEntry {
    /// Only an explicit Linux guest can share the host during a Mac template refresh.
    pub(crate) fn is_linux(&self) -> bool {
        self.guest
            .as_deref()
            .is_some_and(|guest| guest.eq_ignore_ascii_case("linux"))
    }

    /// Whether `vmpal list --json` reported this VM as stopped.
    pub(crate) fn is_stopped(&self) -> bool {
        self.state
            .as_deref()
            .is_some_and(|s| s.eq_ignore_ascii_case("stopped"))
    }

    /// Whether `vmpal list --json` reported this VM in a live or transitioning state
    /// (`running`, `starting`, `stopping`, `paused`, `suspended`).
    pub(crate) fn is_active(&self) -> bool {
        self.state.as_deref().is_some_and(|s| {
            s.eq_ignore_ascii_case("running")
                || s.eq_ignore_ascii_case("starting")
                || s.eq_ignore_ascii_case("stopping")
                || s.eq_ignore_ascii_case("paused")
                || s.eq_ignore_ascii_case("suspended")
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

/// What `vmpal info <name> --json` says of the VM's sharing with the host.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct VmPosture {
    pub(crate) clipboard: bool,
    pub(crate) drag_and_drop: bool,
    /// Each shared folder as `set --unshare` takes it: its path, else its name.
    pub(crate) shared_folders: Vec<String>,
}

impl VmPosture {
    /// No clipboard, no drag-and-drop and no shared folder.
    pub(crate) fn is_isolated(&self) -> bool {
        !self.clipboard && !self.drag_and_drop && self.shared_folders.is_empty()
    }
}

#[derive(Deserialize)]
struct InfoJson {
    settings: InfoSettings,
}

/// The three settings are required: an `info` that does not state them cannot show the VM is isolated.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct InfoSettings {
    clipboard: bool,
    drag_and_drop: bool,
    shared_folders: Vec<SharedFolder>,
}

/// One entry of `settings.sharedFolders`: a plain path or name, or an object with `path` and `name`.
#[derive(Deserialize)]
#[serde(untagged)]
enum SharedFolder {
    Plain(String),
    Entry {
        #[serde(default)]
        path: Option<String>,
        #[serde(default)]
        name: Option<String>,
    },
}

impl SharedFolder {
    fn target(self) -> Option<String> {
        match self {
            Self::Plain(target) => Some(target),
            Self::Entry { path, name } => path.or(name),
        }
        .filter(|target| !target.is_empty())
    }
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

/// The sharing settings of `vmpal info <name> --json`. A shared folder with neither a path nor a name is an error, since
/// it cannot be removed.
pub(crate) fn parse_info(stdout: &str) -> Result<VmPosture, String> {
    let info: InfoJson = serde_json::from_str(stdout)
        .map_err(|e| format!("vmpal info is not the expected JSON: {e}"))?;
    let shared_folders = info
        .settings
        .shared_folders
        .into_iter()
        .map(|folder| {
            folder
                .target()
                .ok_or_else(|| "vmpal info lists a shared folder without a path or name".to_owned())
        })
        .collect::<Result<_, _>>()?;
    Ok(VmPosture {
        clipboard: info.settings.clipboard,
        drag_and_drop: info.settings.drag_and_drop,
        shared_folders,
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

/// A name is a usable VMPal address only when both the name and VM identity are unique.
pub(super) fn stopped_identity(listed: &[VmEntry], name: &str) -> Option<uuid::Uuid> {
    let (vm, id) = unique_identity(listed, name)?;
    (vm.is_stopped() && !vm.is_linux()).then_some(id)
}

pub(super) fn unique_identity<'a>(
    listed: &'a [VmEntry],
    name: &str,
) -> Option<(&'a VmEntry, uuid::Uuid)> {
    let mut matching = listed
        .iter()
        .filter(|vm| vm.name.eq_ignore_ascii_case(name));
    let vm = matching.next()?;
    if vm.name != name || matching.next().is_some() {
        return None;
    }
    let identity = |vm: &VmEntry| vm.id.as_deref()?.parse::<uuid::Uuid>().ok();
    let id = identity(vm)?;
    (!id.is_nil()
        && listed
            .iter()
            .filter_map(identity)
            .filter(|other| *other == id)
            .count()
            == 1)
        .then_some((vm, id))
}

/// Only canonical, uniquely identified, stopped task clones from the original snapshot.
pub(super) fn orphans(listed: &[VmEntry], inventory: &HashSet<u64>) -> Vec<(u64, uuid::Uuid)> {
    listed
        .iter()
        .filter_map(|vm| {
            let instance = orbit_clone_instance(&vm.name)?;
            if instance == 0 || i64::try_from(instance).is_err() || inventory.contains(&instance) {
                return None;
            }
            let Some(id) = stopped_identity(listed, &vm.name) else {
                tracing::warn!(
                    instance,
                    "keeping task VM without a unique identity and confirmed stopped state"
                );
                return None;
            };
            Some((instance, id))
        })
        .collect()
}

/// The templates of `listed`: the names of stopped VMs that are not Orbit's ephemeral clones, sorted and deduplicated.
pub(crate) fn templates(listed: &[VmEntry]) -> Vec<String> {
    listed
        .iter()
        .filter(|vm| !vm.is_linux() && vm.is_stopped() && !is_ephemeral_clone(&vm.name))
        .map(|vm| vm.name.clone())
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect()
}

/// Non-ephemeral VMs in `listed` that are currently running (or otherwise active and not stopped), sorted and
/// deduplicated. Names that also appear as stopped in `listed` are excluded so stopped and running template sets stay
/// disjoint.
pub(crate) fn running_templates(listed: &[VmEntry]) -> Vec<String> {
    let stopped: HashSet<&str> = listed
        .iter()
        .filter(|vm| !vm.is_linux() && vm.is_stopped() && !is_ephemeral_clone(&vm.name))
        .map(|vm| vm.name.as_str())
        .collect();
    listed
        .iter()
        .filter(|vm| {
            !vm.is_linux()
                && vm.is_active()
                && !is_ephemeral_clone(&vm.name)
                && !stopped.contains(vm.name.as_str())
        })
        .map(|vm| vm.name.clone())
        .collect::<BTreeSet<_>>()
        .into_iter()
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
    fn linux_guests_are_never_mac_templates_and_keep_their_identity() {
        let vms = parse_list(r#"{"vms":[
            {"name":"builder","guest":"Linux","state":"running"},
            {"name":"offline","guest":"linux","state":"stopped","id":"7d9f1c1e-5b1a-4c57-9c1c-3b1f0e6a2d11"},
            {"name":"gold","guest":"macOS","state":"stopped"}
        ]}"#).unwrap();
        assert_eq!(vms.len(), 3);
        assert!(running_templates(&vms).is_empty());
        assert_eq!(templates(&vms), ["gold"]);
        assert!(stopped_identity(&vms, "offline").is_none());
        assert!(unique_identity(&vms, "offline").is_some());
    }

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
    fn info_reads_sharing_settings_with_string_or_object_shared_folders() {
        let info = parse_info(
            r#"{"id":"A","name":"orbit-task-7","settings":{"clipboard":true,"dragAndDrop":false,"cpuCount":4,
                "sharedFolders":["/Users/nick/Code",{"path":"/Volumes/Data","name":"data"},{"name":"tmp"}]}}"#,
        )
        .unwrap();
        assert_eq!(
            info,
            VmPosture {
                clipboard: true,
                drag_and_drop: false,
                shared_folders: vec![
                    "/Users/nick/Code".into(),
                    "/Volumes/Data".into(),
                    "tmp".into()
                ],
            }
        );
        assert!(!info.is_isolated());
        let isolated = parse_info(
            r#"{"settings":{"clipboard":false,"dragAndDrop":false,"sharedFolders":[]}}"#,
        )
        .unwrap();
        assert!(isolated.is_isolated());
        // Settings that cannot show isolation fail closed.
        for bad in [
            r#"{"settings":{"dragAndDrop":false,"sharedFolders":[]}}"#,
            r#"{"settings":{"clipboard":false,"sharedFolders":[]}}"#,
            r#"{"settings":{"clipboard":false,"dragAndDrop":false}}"#,
            r#"{"settings":{"clipboard":false,"dragAndDrop":false,"sharedFolders":[{}]}}"#,
            r#"{"settings":{"clipboard":false,"dragAndDrop":false,"sharedFolders":[""]}}"#,
            r#"{"name":"x"}"#,
            "not json",
        ] {
            assert!(parse_info(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn templates_are_stopped_vms_that_are_not_ephemeral_clones() {
        let vm = |name: &str, state: &str| VmEntry {
            name: name.into(),
            guest: None,
            id: None,
            state: Some(state.into()),
        };
        let listed = [
            vm("orbit-macos-b", "stopped"),
            vm("nick-vm", "running"),
            vm("mac-base", "Stopped"),
            vm("orbit-task-3", "stopped"),
            vm("orbit-converge-work-1", "stopped"),
            vm("orbit-converge-verify-1", "stopped"),
            vm("orbit-macos-a", "stopping"),
            vm("mac-base", "stopped"),
            VmEntry {
                name: "unknown".into(),
                guest: None,
                id: None,
                state: None,
            },
        ];
        assert_eq!(templates(&listed), ["mac-base", "orbit-macos-b"]);
        assert!(templates(&[]).is_empty());
    }

    #[test]
    fn running_templates_are_active_non_ephemeral_vms_excluded_from_stopped_templates() {
        let vm = |name: &str, state: &str| VmEntry {
            name: name.into(),
            guest: None,
            id: None,
            state: Some(state.into()),
        };
        let listed = [
            vm("studio-vm", "running"),
            vm("studio-vm", "Running"),
            vm("starting-vm", "starting"),
            vm("stopping-vm", "stopping"),
            vm("paused-vm", "paused"),
            vm("suspended-vm", "suspended"),
            vm("mac-base", "stopped"),
            vm("orbit-task-3", "running"),
            vm("orbit-converge-work-1", "running"),
            vm("orbit-converge-verify-1", "starting"),
            VmEntry {
                name: "unknown".into(),
                guest: None,
                id: None,
                state: None,
            },
            vm("empty-state", ""),
            // Duplicate name where one entry is stopped: stopped takes precedence so sets stay disjoint.
            vm("dup-vm", "stopped"),
            vm("dup-vm", "running"),
        ];
        assert_eq!(templates(&listed), ["dup-vm", "mac-base"]);
        assert_eq!(
            running_templates(&listed),
            [
                "paused-vm",
                "starting-vm",
                "stopping-vm",
                "studio-vm",
                "suspended-vm"
            ]
        );
        assert!(running_templates(&[]).is_empty());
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
        let listed = parse_list(
            r#"{"vms":[
            {"name":"orbit-task-1","state":"stopped","id":"00000000-0000-0000-0000-000000000001"},
            {"name":"orbit-task-2","state":"Stopped","id":"00000000-0000-0000-0000-000000000002"},
            {"name":"orbit-task-3","state":"running","id":"00000000-0000-0000-0000-000000000003"},
            {"name":"orbit-task-4","id":"00000000-0000-0000-0000-000000000004"},
            {"name":"orbit-task-5","state":"stopped"},
            {"name":"orbit-task-006","state":"stopped","id":"00000000-0000-0000-0000-000000000006"},
            {"name":"mac-base","state":"stopped","id":"00000000-0000-0000-0000-000000000007"}
        ]}"#,
        )
        .unwrap();
        let second = (2, uuid::Uuid::from_u128(2));
        assert_eq!(orphans(&listed, &HashSet::from([1])), [second]);
        assert_eq!(
            orphans(&listed, &HashSet::new()),
            [(1, uuid::Uuid::from_u128(1)), second]
        );
    }
}
