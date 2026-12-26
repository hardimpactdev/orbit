use std::process::{Command, Stdio};

use orbit_bus::Config;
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

/// The program serves with its config file, shows its state to its own tool, and stops when it is told to.
#[tokio::test(flavor = "multi_thread")]
async fn the_program_serves_and_inspects_itself() {
    let (fleet, dir) = (Fleet::new(), tempfile::tempdir().unwrap());
    let leaf = fleet.leaf(&Principal::Bus("one".into()));
    let free = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
    let address = free.local_addr().unwrap();
    drop(free);
    let config = Config {
        certificate: leaf.certificate,
        key: leaf.key,
        root: fleet.root.clone(),
        quic: address,
        wss: address,
        state_dir: dir.path().to_owned(),
        relay: None,
    };
    let file = dir.path().join("config.json");
    std::fs::write(&file, serde_json::to_vec(&config).unwrap()).unwrap();
    let program = |arguments: &[&str]| {
        let mut command = Command::new(env!("CARGO_BIN_EXE_orbit-bus"));
        command.args(arguments).env("ORBIT_BUS_CONFIG", &file);
        command
    };
    let quiet = || Stdio::null();
    let server = program(&[]).stdout(quiet()).stderr(quiet()).spawn();
    let mut server = Killed(server.unwrap());
    let endpoint = |scheme: &str| format!("{scheme}://{address}").parse().unwrap();
    let hub = fleet.connect(&Principal::Hub, vec![endpoint("quic")]).await;
    sync(&hub, &fleet.directory(3, &[node("a")])).await;
    for scheme in ["quic", "wss"] {
        let shown = program(&["inspect", &format!("{scheme}://{address}")])
            .output()
            .unwrap();
        assert!(shown.status.success(), "{shown:?}");
        let report: Report = serde_json::from_slice(&shown.stdout).unwrap();
        assert_eq!(report.bus_id, "one");
        assert_eq!(report.directory.unwrap().version, 3);
        let principals: Vec<_> = report.connections.iter().map(|c| &*c.principal).collect();
        assert_eq!(principals, ["bus:one", "hub"]);
    }
    let told = Command::new("kill")
        .arg(server.0.id().to_string())
        .status()
        .unwrap();
    assert!(told.success());
    assert!(server.0.wait().unwrap().success());
}
