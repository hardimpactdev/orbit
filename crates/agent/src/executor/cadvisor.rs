//! The native cAdvisor of a node that hosts Instances and has no Docker. With Docker, cAdvisor is a Process instead.
//!
//! It runs the release that the Docker image of the Hub's cAdvisor Process is built from, with the same arguments
//! ([`cadvisor_arguments`]), so a node keeps its series when Docker comes later.

use std::{net::SocketAddrV4, os::unix::fs::PermissionsExt as _, path::Path, sync::Mutex};

use orbit_proto::{
    ActionError,
    metrics::{CadvisorConverge, CadvisorReads, cadvisor_arguments},
    role_settings::LinuxArchitecture,
};
use serde::Deserialize as _;
use serde_json::{Value, json};

use super::{
    Context,
    roles::{self, pins},
};

const VERSION: &str = "0.60.5";
const X86_64: pins::Artifact = pins::Artifact {
    url: "https://github.com/google/cadvisor/releases/download/v0.60.5/cadvisor-v0.60.5-linux-amd64",
    sha256: "6f258bed28113218c88729634c47ead8d928b81b1504b75fd911b98d29003a87",
};
const AARCH64: pins::Artifact = pins::Artifact {
    url: "https://github.com/google/cadvisor/releases/download/v0.60.5/cadvisor-v0.60.5-linux-arm64",
    sha256: "6f93087c114bc64a7b8d5c4148190b4d9b95511b9bf023246ce4c76dc448a48a",
};
static CADVISOR: Mutex<()> = Mutex::new(());

/// The node's cAdvisor unit. Tests answer for it.
trait Service {
    /// The content of the unit file, when there is one.
    fn read(&mut self) -> Result<Option<String>, String>;
    /// Whether the unit runs, and starts with the node.
    fn runs(&mut self) -> Result<bool, String>;
    /// Writes the unit file and starts the unit anew.
    fn start(&mut self, unit: &str) -> Result<(), String>;
    /// Waits a bounded time until cAdvisor answers on the address that `unit` names.
    fn answers(&mut self, unit: &str) -> Result<(), String>;
    /// Stops the unit and removes its file.
    fn remove(&mut self) -> Result<(), String>;
}

struct Systemd {
    unit: String,
}

impl Service for Systemd {
    fn read(&mut self) -> Result<Option<String>, String> {
        match std::fs::read_to_string(self.path()) {
            Ok(content) => Ok(Some(content)),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(format!("read the cAdvisor unit: {error}")),
        }
    }

    fn runs(&mut self) -> Result<bool, String> {
        let state = roles::runner::command(&[
            "systemctl",
            "show",
            "--property=ActiveState,UnitFileState",
            "--",
            &self.unit,
        ])?;
        let has = |line| state.lines().any(|found| found == line);
        Ok(has("ActiveState=active") && has("UnitFileState=enabled"))
    }

    fn start(&mut self, unit: &str) -> Result<(), String> {
        roles::run(&[roles::Step::File {
            owned: roles::Owned::root(self.path(), 0o644),
            content: unit.into(),
            check: None,
        }])?;
        roles::runner::command(&["systemctl", "daemon-reload"])?;
        roles::runner::command(&["systemctl", "enable", "--", &self.unit])?;
        roles::runner::command(&["systemctl", "restart", "--", &self.unit])?;
        Ok(())
    }

    fn answers(&mut self, unit: &str) -> Result<(), String> {
        let endpoint = endpoint(unit).ok_or("the cAdvisor unit names no address")?;
        // It listens once it has read the machine and its cgroups.
        roles::runner::command(&[
            "curl",
            "--noproxy",
            "*",
            "--fail",
            "--silent",
            "--show-error",
            "--output",
            "/dev/null",
            "--max-time",
            "2",
            "--retry",
            "30",
            "--retry-delay",
            "1",
            "--retry-max-time",
            "30",
            "--retry-connrefused",
            &format!("http://{endpoint}/healthz"),
        ])?;
        // An answer of something else on the port is none of this unit.
        if self.runs()? {
            Ok(())
        } else {
            Err("the cAdvisor unit does not keep running".into())
        }
    }

    fn remove(&mut self) -> Result<(), String> {
        roles::run(&[roles::Step::RemoveUnit {
            unit: self.unit.clone(),
        }])
        .map(drop)
    }
}

impl Systemd {
    fn of(settings: &roles::Settings) -> Self {
        Self {
            unit: format!("{}-cadvisor.service", settings.prefix),
        }
    }

    fn path(&self) -> String {
        format!("/etc/systemd/system/{}", self.unit)
    }
}

/// The address in the arguments of a unit that [`unit_content`] wrote.
fn endpoint(unit: &str) -> Option<SocketAddrV4> {
    let value = |name| {
        let mut words = unit.split_ascii_whitespace();
        words.find_map(|word| word.strip_prefix(name))
    };
    Some(SocketAddrV4::new(
        value("--listen_ip=")?.parse().ok()?,
        value("--port=")?.parse().ok()?,
    ))
}

fn folder(settings: &roles::Settings) -> String {
    format!("{}/cadvisor", settings.opt())
}

fn unit_content(binary: &str, address: SocketAddrV4, iface: &str) -> String {
    let arguments = cadvisor_arguments(address, CadvisorReads::Instances).join(" ");
    // It only reads, but the cgroups and the machine's identity need root.
    format!(
        "[Unit]\nDescription=cAdvisor for the Instances of this node\nAfter=orbit-vpn@{iface}.service\n\
         Wants=orbit-vpn@{iface}.service\nStartLimitIntervalSec=0\n\n\
         [Service]\nExecStart={binary} {arguments}\nRestart=always\nRestartSec=2\nNoNewPrivileges=yes\n\
         CapabilityBoundingSet=CAP_DAC_READ_SEARCH\nProtectSystem=strict\nProtectHome=yes\nPrivateTmp=yes\n\n\
         [Install]\nWantedBy=multi-user.target\n"
    )
}

/// Gets `service` to run `wanted` and to answer. One that does so already stays untouched. When a changed one does not answer, the
/// one before it comes back, and a first one goes.
fn apply(service: &mut impl Service, wanted: &str) -> Result<bool, ActionError> {
    let previous = service.read()?;
    let same = previous.as_deref() == Some(wanted);
    if same && service.runs()? && service.answers(wanted).is_ok() {
        return Ok(false);
    }
    let Err(why) = service.start(wanted).and_then(|()| service.answers(wanted)) else {
        return Ok(true);
    };
    let undone = match &previous {
        // It is what the node had, so systemd goes on trying.
        Some(_) if same => Ok(()),
        Some(previous) => service
            .start(previous)
            .and_then(|()| service.answers(previous)),
        None => service.remove(),
    };
    let left = match undone {
        Ok(()) => String::new(),
        Err(error) => format!("; the cAdvisor before it did not come back: {error}"),
    };
    Err(ActionError::coded(
        "metrics.cadvisor_not_ready",
        format!("{why}{left}"),
    ))
}

pub(super) fn converge(ctx: &Context, params: &Value) -> Result<Value, ActionError> {
    let input = CadvisorConverge::deserialize(params)
        .map_err(|error| ActionError::coded("metrics.input_invalid", error))?;
    if input.port == 0 || input.wireguard_ip.is_unspecified() {
        return Err(ActionError::coded(
            "metrics.input_invalid",
            "provide a WireGuard IPv4 address and a nonzero port",
        ));
    }
    let settings = ctx.roles.effective();
    let iface = settings.wireguard_interface();
    let _guard = CADVISOR.lock().expect("cAdvisor lock");
    let binary = format!("{}/{VERSION}/cadvisor", folder(&settings));
    let pin = match settings.linux_arch() {
        LinuxArchitecture::X86_64 => X86_64,
        LinuxArchitecture::Aarch64 => AARCH64,
    };
    // Beside an earlier release, which serves until this one is there.
    roles::run(&[roles::fetch(&pin, binary.clone())])?;
    std::fs::set_permissions(Path::new(&binary), std::fs::Permissions::from_mode(0o755))
        .map_err(|error| format!("make cAdvisor executable: {error}"))?;
    let address = SocketAddrV4::new(input.wireguard_ip, input.port);
    let changed = apply(
        &mut Systemd::of(&settings),
        &unit_content(&binary, address, iface),
    )?;
    Ok(json!({"changed": changed}))
}

pub(super) fn remove(ctx: &Context) -> Result<Value, ActionError> {
    let settings = ctx.roles.effective();
    let _guard = CADVISOR.lock().expect("cAdvisor lock");
    Systemd::of(&settings).remove()?;
    roles::run(&[roles::Step::Remove {
        path: folder(&settings),
    }])?;
    Ok(json!({}))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A node with one unit. A content in `broken` never answers.
    #[derive(Default)]
    struct Node {
        unit: Option<String>,
        broken: Vec<&'static str>,
        running: bool,
        log: Vec<String>,
    }

    impl Service for Node {
        fn read(&mut self) -> Result<Option<String>, String> {
            Ok(self.unit.clone())
        }
        fn runs(&mut self) -> Result<bool, String> {
            Ok(self.running)
        }
        fn start(&mut self, unit: &str) -> Result<(), String> {
            self.log.push(format!("start {unit}"));
            self.unit = Some(unit.into());
            self.running = true;
            Ok(())
        }
        fn answers(&mut self, unit: &str) -> Result<(), String> {
            if self.broken.contains(&unit) {
                Err("no answer".into())
            } else {
                Ok(())
            }
        }
        fn remove(&mut self) -> Result<(), String> {
            self.log.push("remove".into());
            self.unit = None;
            self.running = false;
            Ok(())
        }
    }

    #[test]
    fn a_native_cadvisor_starts_once_and_a_repeat_changes_nothing() {
        let mut node = Node::default();
        assert!(apply(&mut node, "one").unwrap());
        for _ in 0..2 {
            assert!(!apply(&mut node, "one").unwrap());
        }
        assert_eq!(node.log, ["start one"]);
        // One that stopped starts again.
        node.running = false;
        assert!(apply(&mut node, "one").unwrap());
        assert_eq!(node.log, ["start one", "start one"]);
    }

    #[test]
    fn a_native_cadvisor_that_does_not_answer_gives_way_to_the_one_before() {
        let mut node = Node {
            broken: vec!["bad"],
            ..Node::default()
        };
        let error = apply(&mut node, "bad").unwrap_err();
        assert_eq!(error.code(), "metrics.cadvisor_not_ready");
        assert_eq!(node.unit, None);

        apply(&mut node, "one").unwrap();
        node.log.clear();
        let error = apply(&mut node, "bad").unwrap_err();
        assert_eq!(error.code(), "metrics.cadvisor_not_ready");
        assert_eq!(node.log, ["start bad", "start one"]);
        assert_eq!((node.unit.as_deref(), node.running), (Some("one"), true));
        // The retry finds a working one and replaces it once the new one can answer.
        node.broken.clear();
        assert!(apply(&mut node, "bad").unwrap());
        assert_eq!(node.unit.as_deref(), Some("bad"));

        // The unit that is wanted stays, also while it does not answer.
        node.broken = vec!["bad"];
        node.log.clear();
        apply(&mut node, "bad").unwrap_err();
        assert_eq!(node.log, ["start bad"]);
        assert_eq!(node.unit.as_deref(), Some("bad"));
    }

    #[test]
    fn the_native_unit_reads_instances_on_the_wireguard_address() {
        let address = "10.6.0.8:19104".parse().unwrap();
        let unit = unit_content("/opt/alt/cadvisor/1/cadvisor", address, "wg-test");
        assert!(unit.contains(
            "ExecStart=/opt/alt/cadvisor/1/cadvisor --listen_ip=10.6.0.8 --port=19104 --enable_metrics=cpu,memory \
             --store_container_labels=false --docker_only=true --raw_cgroup_prefix_whitelist=/lxc.payload.\n"
        ));
        assert!(unit.contains("After=orbit-vpn@wg-test.service\n"));
        assert_eq!(endpoint(&unit), Some(address));
        for pin in [X86_64, AARCH64] {
            assert!(
                pin.url
                    .contains(&format!("/v{VERSION}/cadvisor-v{VERSION}-linux-"))
            );
        }
    }

    #[test]
    fn the_order_checks_its_input_before_touching_the_node() {
        let context = super::super::tests::ctx();
        for params in [
            json!({"port": 19104}),
            json!({"wireguard_ip": "10.6.0.8", "port": 0}),
            json!({"wireguard_ip": "0.0.0.0", "port": 19104}),
        ] {
            let error = converge(&context, &params).unwrap_err();
            assert_eq!(error.code(), "metrics.input_invalid");
        }
    }
}
