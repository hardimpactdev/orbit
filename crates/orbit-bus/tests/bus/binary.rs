#![cfg(target_os = "linux")]

use std::process::{Command, Stdio};

use orbit_bus_proto::{Principal, inspect::Report};

use crate::fleet::*;

/// A program that never outlives its test.
struct Killed(std::process::Child);

impl Drop for Killed {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// The program serves with its config file, writes no other, shows its state to its own tool, and stops when it is told
/// to.
#[tokio::test(flavor = "multi_thread")]
async fn the_program_serves_and_inspects_itself() {
    let (fleet, dir) = (Fleet::new(), tempfile::tempdir().unwrap());
    let free = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
    let address = free.local_addr().unwrap();
    drop(free);
    let config = fleet.config(address);
    let file = dir.path().join("config.json");
    std::fs::write(&file, serde_json::to_vec(&config).unwrap()).unwrap();
    let program = |arguments: &[&str]| {
        let mut command = Command::new(env!("CARGO_BIN_EXE_orbit-bus"));
        command
            .args(arguments)
            .env("ORBIT_BUS_CONFIG", &file)
            .current_dir(dir.path());
        command
    };
    let quiet = || Stdio::null();
    let server = program(&[]).stdout(quiet()).stderr(quiet()).spawn();
    let mut server = Killed(server.unwrap());
    let endpoint = format!("quic://{address}");
    let hub = fleet
        .connect(&Principal::Hub, vec![endpoint.parse().unwrap()])
        .await;
    sync(&hub, &fleet.directory(3, &[node("a")])).await;
    // It has a directory and serves, and wrote no file anywhere it was told about.
    let mut written = open_files(server.0.id());
    // What it inherited from this test's own process.
    let inherited = open_files(std::process::id());
    written.retain(|file| !inherited.contains(file));
    assert_eq!(written, [""; 0]);
    let shown = program(&["inspect", &endpoint]).output().unwrap();
    assert!(shown.status.success(), "{shown:?}");
    let report: Report = serde_json::from_slice(&shown.stdout).unwrap();
    assert_eq!(report.bus_id, "one");
    assert_eq!(report.directory.unwrap().version, 3);
    let principals: Vec<_> = report.connections.iter().map(|c| &*c.principal).collect();
    assert_eq!(principals, ["bus:one", "hub"]);
    let told = Command::new("kill")
        .arg(server.0.id().to_string())
        .status()
        .unwrap();
    assert!(told.success());
    assert!(server.0.wait().unwrap().success());
    let left: Vec<_> = std::fs::read_dir(dir.path()).unwrap().collect();
    assert_eq!(left.len(), 1, "only its config file: {left:?}");
}

/// The regular files that the process `id` has open for writing.
fn open_files(id: u32) -> Vec<String> {
    let mut written = Vec::new();
    for entry in std::fs::read_dir(format!("/proc/{id}/fd")).unwrap() {
        let entry = entry.unwrap();
        let regular = std::fs::metadata(entry.path()).is_ok_and(|meta| meta.is_file());
        let info = format!("/proc/{id}/fdinfo/{}", entry.file_name().to_string_lossy());
        let info = std::fs::read_to_string(info).unwrap_or_default();
        let flags = info.lines().find_map(|line| line.strip_prefix("flags:"));
        let flags = flags.and_then(|flags| u32::from_str_radix(flags.trim(), 8).ok());
        if regular && flags.is_some_and(|flags| flags & 3 != 0) {
            written.push(format!("{:?}", std::fs::read_link(entry.path())));
        }
    }
    written
}

/// A node asks a downloaded build for its version before it has a config for it.
#[test]
fn the_program_tells_its_version_without_a_config() {
    let mut program = Command::new(env!("CARGO_BIN_EXE_orbit-bus"));
    let told = program
        .arg("--version")
        .env_remove("ORBIT_BUS_CONFIG")
        .output()
        .unwrap();
    assert!(told.status.success(), "{told:?}");
    let commit = option_env!("ORBIT_BUS_BUILD_COMMIT").unwrap_or(env!("CARGO_PKG_VERSION"));
    assert_eq!(told.stdout, format!("orbit-bus {commit}\n").as_bytes());
}
