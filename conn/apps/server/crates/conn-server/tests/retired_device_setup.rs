//! The real binary starts on an empty home and on one from the time Conn Server had its own device
//! hosts. Neither start runs ssh, npm or a device tool, which stubs on the login shell's `PATH`
//! would record; the old start removes only what Conn wrote to reach devices without the Hub.
//! Neither serves a retired device or preview route.
#![cfg(unix)]
#![expect(clippy::unwrap_used, reason = "integration test harness")]

use std::{
    collections::BTreeMap,
    io::{BufRead, BufReader, Read, Write},
    net::TcpStream,
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    sync::mpsc,
    time::Duration,
};

use serde_json::{Value, json};

/// What the retired hosts ran.
const TOOLS: [&str; 7] = [
    "ssh",
    "npm",
    "npx",
    "adb",
    "emulator",
    "xcrun",
    "agent-device",
];

/// What turns `Connection: close` into a WebSocket handshake.
const UPGRADE: &str = ", upgrade\r\nUpgrade: websocket\r\nSec-WebSocket-Version: 13\r\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==";

struct TempDir(PathBuf);

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

struct Server {
    child: Child,
    address: String,
}

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

impl Server {
    fn start(root: &Path, home: &Path, folder: [&str; 2]) -> Self {
        let bin = root.join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        for tool in TOOLS {
            let script = format!(
                "#!/bin/sh\necho {tool} >> '{}'\nexit 1\n",
                root.join("ran").display()
            );
            conn_support::test_util::executable(&bin.join(tool), &script).unwrap();
        }
        let shell = root.join("login-shell");
        let profile = format!(
            "#!/bin/sh\nPATH='{}:/usr/bin:/bin'; export PATH\nexec /bin/sh -c \"$2\"\n",
            bin.display()
        );
        conn_support::test_util::executable(&shell, &profile).unwrap();
        let mut child = Command::new(env!("CARGO_BIN_EXE_conn-server"))
            .args(["serve", "--listen", "127.0.0.1:0", "--no-browser"])
            .arg(folder[0])
            .arg(home.join(folder[1]))
            .arg(home)
            .env_clear()
            .env("PATH", format!("{}:/usr/bin:/bin", bin.display()))
            .env("SHELL", shell)
            .env("HOME", home)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let stdout = child.stdout.take().unwrap();
        let mut server = Self {
            child,
            address: String::new(),
        };
        let (tx, rx) = mpsc::channel();
        std::thread::spawn(move || {
            let mut address = String::new();
            for line in BufReader::new(stdout).lines().map_while(Result::ok) {
                if let Some(at) = line.strip_prefix("conn-server listening on http://") {
                    at.clone_into(&mut address);
                } else if line.starts_with("providers: ") {
                    let _ = tx.send(std::mem::take(&mut address));
                }
            }
        });
        server.address = rx
            .recv_timeout(Duration::from_secs(60))
            .expect("the server became ready");
        server
    }

    /// The status of one request. `upgrade` asks for a WebSocket, as the retired clients did.
    fn status(&self, request: &str, upgrade: bool) -> String {
        let mut stream = TcpStream::connect(&self.address).unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(20)))
            .unwrap();
        write!(
            stream,
            "{request} HTTP/1.1\r\nHost: {}\r\nContent-Length: 0\r\nConnection: close{}\r\n\r\n",
            self.address,
            if upgrade { UPGRADE } else { "" }
        )
        .unwrap();
        let mut answer = String::new();
        stream.read_to_string(&mut answer).unwrap();
        answer.split(' ').nth(1).unwrap_or_default().to_owned()
    }
}

/// Writes `files` below `root`.
fn write(root: &Path, files: &[&str]) {
    for file in files {
        let path = root.join(file);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, format!("content of {file}")).unwrap();
    }
}

/// Which of `files` are left below `root`, with what they hold.
fn left(root: &Path, files: &[&str]) -> BTreeMap<String, String> {
    files
        .iter()
        .filter_map(|file| {
            let text = std::fs::read_to_string(root.join(file)).ok()?;
            Some(((*file).to_owned(), text))
        })
        .collect()
}

/// The default layout: the state is in `.conn/userdata`.
const BASE: [&str; 2] = ["--base-dir", ".conn"];

fn check(root: &Path, home: &Path, folder: [&str; 2]) {
    let server = Server::start(root, home, folder);
    for request in [
        "GET /api/device-hub/api/devices",
        "GET /api/device-hub/vendor/serve-sim/helper/SAME/stream.mjpeg",
        "POST /api/device-hub/vendor/serve-emu/api/screenshot?device=emulator-5554",
        "GET /api/preview/tunnel?port=1",
        "GET /api/preview-stream/ws?threadId=t&tabId=t",
    ] {
        for upgrade in [false, true] {
            let status = server.status(request, upgrade);
            assert_eq!(status, "404", "{request}, upgrade: {upgrade}");
        }
    }
    assert_eq!(
        server.status("GET /ws?orchestrationProtocol=2", true),
        "401",
        "the one WebSocket route stays, for a caller that proves its session"
    );
    assert_eq!(
        server.status("POST /api/device-command", false),
        "401",
        "the agents' command stays, for a caller that proves its session"
    );
    // The retired hosts were set up beside the start, not before it.
    std::thread::sleep(Duration::from_secs(1));
    drop(server);
    let ran = std::fs::read_to_string(root.join("ran")).unwrap_or_default();
    assert_eq!(ran, "", "the start ran retired device tools");
}

fn temp() -> TempDir {
    TempDir(std::env::temp_dir().join(format!("conn-retired-{}", conn_support::uuid_v4())))
}

#[test]
fn device_cleanup_starts_on_an_empty_home_without_any_setup() {
    let root = temp();
    let home = root.0.join("home");
    std::fs::create_dir_all(&home).unwrap();
    check(&root.0, &home, BASE);
    for never in [".conn/tools", ".conn/device", ".conn/userdata/device"] {
        assert!(!home.join(never).exists(), "{never}");
    }
}

#[test]
fn device_cleanup_removes_only_conns_own_access_from_an_old_home() {
    // The launchers and daemon tokens of the retired hosts.
    const OWNED: [&str; 3] = [
        ".conn/userdata/device/targets/session/agent-device-launcher.mjs",
        ".conn/userdata/device/targets/session/agent-device",
        ".conn/userdata/device/hosts/0123456789abcdef01234567.json",
    ];
    // Installs, daemon state and everything that is not Conn's.
    const UNRELATED: [&str; 10] = [
        ".conn/tools/expo-device-hub/0.22.1/.install-complete",
        ".conn/tools/chrome/marker",
        ".conn/userdata/device/agent-device/daemon.json",
        ".conn/userdata/device/notes.txt",
        ".conn/userdata/device/targets/notes.txt",
        ".conn/userdata/device/targets/mixed/notes.txt",
        ".conn/userdata/secrets/peer-link-synthetic.bin",
        ".conn/device/hosts/other/hub.json",
        ".ssh/config",
        "Library/LaunchAgents/engine.plist",
    ];
    let root = temp();
    let home = root.0.join("home");
    write(&home, &OWNED);
    write(&home, &UNRELATED);
    let settings = home.join(".conn/userdata/settings.json");
    let old = json!({
        "enableDeviceSupport": true, "enableAgentDeviceAccess": true,
        "deviceHosts": [{"id": "mac", "label": "Mac", "target": "192.0.2.10"}],
        "guestSharingEnabled": true
    });
    std::fs::write(&settings, old.to_string()).unwrap();
    let before = left(&home, &UNRELATED);

    check(&root.0, &home, BASE);

    assert_eq!(left(&home, &OWNED), BTreeMap::new());
    assert_eq!(left(&home, &UNRELATED), before);
    let kept: Value = serde_json::from_slice(&std::fs::read(&settings).unwrap()).unwrap();
    assert_eq!(kept["guestSharingEnabled"], true, "{kept}");
    assert!(!kept.to_string().contains("evice"), "{kept}");
}

/// With `~/.conn` itself as the state folder, `device/hosts` is also where the old SSH setup kept
/// the state of every other server that used this Mac.
#[test]
fn device_cleanup_keeps_other_owners_state_in_an_explicit_state_folder() {
    const OWNED: [&str; 2] = [
        ".conn/device/hosts/0123456789abcdef01234567.json",
        ".conn/device/targets/session/agent-device",
    ];
    // An owner's folder has 24 hex digits too. The last ones only look like a daemon's file.
    const OTHERS: [&str; 8] = [
        ".conn/device/hosts/89abcdef0123456789abcdef/hub.json",
        ".conn/device/hosts/89abcdef0123456789abcdef/daemon.json",
        ".conn/device/hosts/89abcdef0123456789abcdef/agent.json",
        ".conn/device/hosts/89abcdef0123456789abcdef/hub.log",
        ".conn/device/hosts/fedcba9876543210fedcba98.json/hub.json",
        ".conn/device/hosts/notes.json",
        ".conn/device/hosts/0123456789abcdef01234567.json.bak",
        ".conn/device/tools/expo-device-hub@0.22.1/.install-complete",
    ];
    let root = temp();
    let home = root.0.join("home");
    write(&home, &OWNED);
    write(&home, &OTHERS);
    let before = left(&home, &OTHERS);

    check(&root.0, &home, ["--state-dir", ".conn"]);

    assert_eq!(left(&home, &OWNED), BTreeMap::new());
    assert_eq!(left(&home, &OTHERS), before);
    assert!(
        home.join(".conn/engine.sqlite").is_file(),
        "the state folder"
    );
}
