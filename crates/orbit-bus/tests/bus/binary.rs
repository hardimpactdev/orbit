#![cfg(target_os = "linux")]

use std::process::{Command, Stdio};

use orbit_bus_client::link::dial;
use orbit_bus_client::tls;
use orbit_bus_proto::control::{Auth, FromBus, Hello};
use orbit_bus_proto::{Frame, Id, Principal, Refusal, VERSION, inspect::Report};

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

/// The program's log names who came and went in its own words. What a client writes into its close is the client's: it could
/// hold a secret, or look like a line of the log.
#[tokio::test(flavor = "multi_thread")]
async fn the_log_repeats_nothing_a_client_wrote() {
    let (fleet, dir) = (Fleet::new(), tempfile::tempdir().unwrap());
    let free = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
    let address = free.local_addr().unwrap();
    drop(free);
    let (file, log) = (dir.path().join("config.json"), dir.path().join("log"));
    std::fs::write(&file, serde_json::to_vec(&fleet.config(address)).unwrap()).unwrap();
    let output = std::fs::File::create(&log).unwrap();
    let server = Command::new(env!("CARGO_BIN_EXE_orbit-bus"))
        .env("ORBIT_BUS_CONFIG", &file)
        .env("RUST_LOG", "trace,quinn=info,quinn_proto=info,rustls=info")
        .stdout(output.try_clone().unwrap())
        .stderr(output)
        .spawn();
    let _server = Killed(server.unwrap());
    let endpoint = format!("quic://{address}").parse().unwrap();
    // The first one has the server listen before the raw connections below.
    let hub = fleet.connect(&Principal::Hub, vec![endpoint]).await;
    sync(&hub, &fleet.directory(1, &[node("a")])).await;
    let endpoint = format!("quic://{address}").parse().unwrap();
    let own = fleet.leaf(&node("a"));
    let own = tls::Identity::from_pem(&own.certificate, &own.key).unwrap();
    let own = tls::client(&fleet.root, Some(&own)).unwrap();
    let said = Refusal::new("bus.shutdown", "hunter2");
    for enters in [true, false] {
        let link = dial(&endpoint, &own, tuning()).await.unwrap();
        let (mut control, mut welcome) = link.open().await.unwrap();
        if enters {
            let hello = Hello {
                version: VERSION,
                session_id: Id([9; 16]),
                auth: Auth::Certificate,
            };
            control.send(Frame::from(hello)).await.unwrap();
            assert!(welcome.recv::<FromBus>().await.unwrap().is_some());
        }
        link.close(&said);
        link.flush().await;
    }
    let read = || std::fs::read_to_string(&log).unwrap();
    eventually("both ends are logged", async || {
        read().contains("a connection was not let in") && read().contains("a connection ended")
    })
    .await;
    assert!(!read().contains("hunter2"), "{}", read());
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
