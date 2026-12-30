//! cAdvisor as a systemd service, for a Linux node that runs Instances and has no Docker. A node with Docker runs the same
//! release as a Docker Process of the Metrics extension.

use std::{
    fs,
    net::SocketAddrV4,
    os::unix::fs::PermissionsExt as _,
    path::Path,
    sync::Mutex,
    time::{Duration, Instant},
};

use orbit_proto::{ActionError, metrics::CadvisorConverge, role_settings::LinuxArchitecture};
use serde::Deserialize as _;
use serde_json::{Value, json};

use super::{Context, metrics, roles};
use crate::executor::roles::pins::Artifact;

static CADVISOR: Mutex<()> = Mutex::new(());
const UNIT: &str = include_str!(concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/assets/systemd/cadvisor.service"
));
/// The release of the image that the Metrics extension pins.
const VERSION: &str = "0.60.5";
const X86_64: Artifact = Artifact {
    url: "https://github.com/google/cadvisor/releases/download/v0.60.5/cadvisor-v0.60.5-linux-amd64",
    sha256: "6f258bed28113218c88729634c47ead8d928b81b1504b75fd911b98d29003a87",
};
const AARCH64: Artifact = Artifact {
    url: "https://github.com/google/cadvisor/releases/download/v0.60.5/cadvisor-v0.60.5-linux-arm64",
    sha256: "6f93087c114bc64a7b8d5c4148190b4d9b95511b9bf023246ce4c76dc448a48a",
};
/// It looks for each container runtime before it listens, which takes about six seconds without any.
const READY: Duration = Duration::from_secs(45);

fn unit(settings: &roles::Settings) -> String {
    format!("{}-cadvisor.service", settings.prefix)
}

fn folder(settings: &roles::Settings) -> String {
    format!("{}/cadvisor", settings.opt())
}

/// The download of the binary, and the unit that runs it.
fn steps(settings: &roles::Settings, input: &CadvisorConverge) -> [Vec<roles::Step>; 2] {
    let folder = folder(settings);
    let binary = format!("{folder}/{VERSION}");
    let artifact = match settings.linux_arch() {
        LinuxArchitecture::X86_64 => X86_64,
        LinuxArchitecture::Aarch64 => AARCH64,
    };
    let unit = unit(settings);
    let content = roles::render(
        UNIT,
        &[
            ("prefix", &settings.prefix),
            ("interface", settings.wireguard_interface()),
            ("binary", &binary),
            ("address", &input.wireguard_ip.to_string()),
            ("port", &input.port.to_string()),
        ],
    );
    [
        vec![
            roles::Step::Dir(roles::Owned::root(folder, 0o755)),
            roles::Step::Fetch {
                url: artifact.url.into(),
                sha256: artifact.sha256.into(),
                dest: binary.clone(),
            },
        ],
        vec![
            roles::Step::File {
                owned: roles::Owned::root(format!("/etc/systemd/system/{unit}"), 0o644),
                content,
                check: None,
            },
            roles::Step::Service {
                unit,
                restart_when: vec![binary],
                reload_when: vec![],
            },
        ],
    ]
}

pub(super) fn converge(ctx: &Context, params: &Value) -> Result<Value, ActionError> {
    let invalid = |error: String| ActionError::coded("metrics.input_invalid", error);
    let input = CadvisorConverge::deserialize(params).map_err(|e| invalid(e.to_string()))?;
    if input.port == 0 || input.wireguard_ip.is_unspecified() {
        return Err(invalid(
            "provide a WireGuard IPv4 address and a nonzero port".into(),
        ));
    }
    let _guard = CADVISOR.lock().expect("cAdvisor lock");
    if metrics::docker_available() {
        return Err(ActionError::coded(
            "metrics.docker_answers",
            "Docker did not answer before and does now; nothing changed, try again",
        ));
    }
    let settings = ctx.roles.effective();
    let [download, service] = steps(&settings, &input);
    let new = !Path::new(&format!("/etc/systemd/system/{}", unit(&settings)))
        .try_exists()
        .unwrap_or(true);
    let ready = install(&download, &service, &folder(&settings))
        .and_then(|()| wait(SocketAddrV4::new(input.wireguard_ip, input.port)));
    if let Err(error) = ready {
        // One that never served leaves nothing. An earlier one keeps trying.
        if new && let Err(why) = roles::run(&removal(&settings)) {
            tracing::warn!(why, "a cAdvisor that did not start stays");
        }
        return Err(ActionError::coded("metrics.cadvisor_not_running", error));
    }
    Ok(json!({}))
}

fn install(download: &[roles::Step], service: &[roles::Step], folder: &str) -> Result<(), String> {
    roles::run(download)?;
    let binary = format!("{folder}/{VERSION}");
    fs::set_permissions(&binary, fs::Permissions::from_mode(0o755))
        .map_err(|error| format!("make {binary} executable: {error}"))?;
    roles::run(service)?;
    // The release before this one is not needed once this one runs.
    for entry in fs::read_dir(folder).into_iter().flatten().flatten() {
        if entry.file_name() != VERSION {
            let _ = fs::remove_file(entry.path());
        }
    }
    Ok(())
}

fn wait(address: SocketAddrV4) -> Result<(), String> {
    let second = Duration::from_secs(1);
    let deadline = Instant::now() + READY;
    orbit_caddy::block_on(async {
        let client = orbit_http::hardened_client(second, second)
            .timeout(second * 2)
            .build()
            .map_err(|_| "the HTTP client could not be made")?;
        loop {
            let answer = client.get(format!("http://{address}/healthz")).send().await;
            if answer.is_ok_and(|answer| answer.status().is_success()) {
                return Ok(());
            }
            if Instant::now() >= deadline {
                return Err(format!("cAdvisor does not answer at {address}"));
            }
            tokio::time::sleep(Duration::from_millis(250)).await;
        }
    })?
}

fn removal(settings: &roles::Settings) -> [roles::Step; 2] {
    [
        roles::Step::RemoveUnit {
            unit: unit(settings),
        },
        roles::Step::Remove {
            path: folder(settings),
        },
    ]
}

pub(super) fn remove(ctx: &Context) -> Result<Value, ActionError> {
    let _guard = CADVISOR.lock().expect("cAdvisor lock");
    roles::run(&removal(&ctx.roles.effective()))?;
    Ok(json!({}))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_unit_reports_instances_on_the_private_address_without_rights() {
        let mut settings = super::super::tests::ctx().roles;
        settings.prefix = "alt".into();
        settings.wireguard_interface = Some("wg-test".into());
        let input = CadvisorConverge {
            wireguard_ip: [10, 6, 0, 8].into(),
            port: 19102,
        };
        let [download, service] = steps(&settings, &input);
        let roles::Step::Fetch { url, dest, .. } = &download[1] else {
            panic!("the download")
        };
        assert!(url.contains(&format!("/v{VERSION}/")));
        assert_eq!(dest, "/opt/alt/cadvisor/0.60.5");
        let roles::Step::File { owned, content, .. } = &service[0] else {
            panic!("the unit file")
        };
        assert_eq!(owned.path, "/etc/systemd/system/alt-cadvisor.service");
        for line in [
            "After=orbit-vpn@wg-test.service",
            "ExecStart=/opt/alt/cadvisor/0.60.5 -logtostderr --listen_ip=10.6.0.8 --port=19102 --enable_metrics=cpu,memory \
             --store_container_labels=false --docker_only=true --raw_cgroup_prefix_whitelist=/lxc.payload.",
            "DynamicUser=yes",
            "CapabilityBoundingSet=",
        ] {
            assert!(content.lines().any(|found| found == line), "{line}");
        }
        // The one release: the binary here and the image of the extension.
        let extension = include_str!("../../../ext-metrics/src/exporters.rs");
        assert!(extension.contains(
            "cadvisor@sha256:763aecf1c32c2be8a1a75f9abfc2fc461005c9dbbaa39cb356b354aac1296dbe"
        ));
    }

    #[test]
    fn a_cadvisor_order_checks_its_input_first() {
        let context = super::super::tests::ctx();
        for params in [
            json!({"port": 19102}),
            json!({"wireguard_ip": "10.6.0.8", "port": 0}),
            json!({"wireguard_ip": "0.0.0.0", "port": 19102}),
        ] {
            let error = converge(&context, &params).unwrap_err();
            assert_eq!(error.code(), "metrics.input_invalid");
        }
    }
}
