//! The bundle's offline proof: starts a built `remote-control` against a fake helper in a
//! temporary home, connects as a viewer holding a Hub token, and checks that one frame arrives.
//!
//! ```sh
//! cargo run --example frame_check -- "Orbit Remote Control.app/Contents/MacOS/orbit-remote-control"
//! ```
//!
//! `tools/build-app.sh --test-frame` runs it against the bundle it built. It needs no network:
//! everything listens on 127.0.0.1, and the service is told that 127.0.0.1 is its gateway.
//!
//! The live check in a Mac VM passes `--helper-socket <path>` after the binary: the service then
//! dials that real helper instead of the fake one, and any keyframe counts.

use std::{
    io::{BufRead as _, BufReader},
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use base64::Engine as _;
use ed25519_dalek::{Signer as _, SigningKey};
use futures_util::StreamExt as _;
use orbit_proto::remote_control::{Claims, LIFETIME_SECS, Scope, VERSION, encode};
use screen_transport::{
    SCREEN_PROTOCOL_VERSION, ScreenServerMessage, ScreenTag, ScreenTccStatus, encode_uds_frame,
    encode_uds_json,
};
use tokio::{
    io::{AsyncReadExt as _, AsyncWriteExt as _},
    net::UnixListener,
};
use tokio_tungstenite::tungstenite::{Message, client::IntoClientRequest as _};

const INSTANCE: u64 = 263;
const KEYFRAME: &[u8] = b"\x00\x00\x00\x02\x65\x88frame-check";

/// Stops the service when the check ends, however it ends.
struct Service(Child);

impl Drop for Service {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn now_ms() -> i64 {
    let since = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("the clock is after 1970");
    i64::try_from(since.as_millis()).expect("milliseconds fit i64")
}

fn fail(message: &str) -> ! {
    eprintln!("frame-check: {message}");
    std::process::exit(1);
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let (binary, live) = match args.as_slice() {
        [binary] => (PathBuf::from(binary), None),
        [binary, flag, socket] if flag == "--helper-socket" => {
            (PathBuf::from(binary), Some(PathBuf::from(socket)))
        }
        _ => fail("usage: frame_check <path to remote-control> [--helper-socket <path>]"),
    };
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("a runtime");
    let checked = runtime.block_on(async {
        tokio::time::timeout(Duration::from_secs(30), check(&binary, live.as_deref())).await
    });
    match checked {
        Ok(Ok(message)) => println!("frame-check: {message}"),
        Ok(Err(message)) => fail(&message),
        Err(_) => fail("timed out after 30 s"),
    }
}

async fn check(binary: &Path, live: Option<&Path>) -> Result<String, String> {
    let home = tempfile::Builder::new()
        .prefix("rc-")
        .tempdir_in("/tmp")
        .map_err(|e| format!("temp home: {e}"))?;
    let home = home.path();
    let key = SigningKey::from_bytes(&std::array::from_fn(|i| {
        u8::try_from(i).unwrap_or(0) ^ 0x5a
    }));
    let orbit = home.join(".orbit/remote-control");
    std::fs::create_dir_all(&orbit).map_err(|e| format!("{}: {e}", orbit.display()))?;
    let write = |path: PathBuf, text: String| {
        std::fs::write(&path, text).map_err(|e| format!("{}: {e}", path.display()))
    };
    write(
        orbit.join("hub.pub"),
        base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(key.verifying_key().to_bytes()),
    )?;
    write(
        orbit.join("instance.json"),
        format!(r#"{{"instance_id": {INSTANCE}}}"#),
    )?;
    let socket = live.map_or_else(|| orbit.join("screen.sock"), Path::to_path_buf);
    write(
        orbit.join("config.json"),
        serde_json::json!({"enabled": true, "socket_path": socket}).to_string(),
    )?;
    if live.is_none() {
        let helper = UnixListener::bind(&socket).map_err(|e| format!("helper socket: {e}"))?;
        tokio::spawn(fake_helper(helper));
    }

    let mut child = Command::new(binary)
        .env_remove("ORBIT_REMOTE_CONTROL_CONFIG_PATH")
        .args([
            "serve",
            "--listen",
            "127.0.0.1:0",
            "--gateway",
            "127.0.0.1",
            "--home",
        ])
        .arg(home)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("cannot start {}: {e}", binary.display()))?;
    let stderr = child.stderr.take().ok_or("no stderr")?;
    let _service = Service(child);
    let (addr_tx, addr_rx) = tokio::sync::oneshot::channel();
    std::thread::spawn(move || {
        let mut addr_tx = Some(addr_tx);
        for line in BufReader::new(stderr).lines().map_while(Result::ok) {
            eprintln!("  | {line}");
            // Every log line starts with the time and the pid.
            if let Some((_, addr)) = line.split_once(" orbit-remote-control: listening on ")
                && let Some(tx) = addr_tx.take()
            {
                let _ = tx.send(addr.to_owned());
            }
        }
    });
    let addr = addr_rx
        .await
        .map_err(|_| "the service exited before it listened".to_owned())?;

    // A token issued after the service started: its whole-second `iat` must be past the start.
    let wait = 1000 - now_ms().rem_euclid(1000) + 50;
    tokio::time::sleep(Duration::from_millis(u64::try_from(wait).unwrap_or(1050))).await;
    let iat = now_ms() / 1000;
    let claims = Claims {
        v: VERSION,
        instance_id: i64::try_from(INSTANCE).unwrap_or_default(),
        node: "frame-check".into(),
        wireguard_ip: "10.0.0.1".into(),
        scope: Scope::Control,
        iat,
        exp: iat + LIFETIME_SECS,
        jti: "ZnJhbWUtY2hlY2stbm9uY2U".into(),
    };
    let token = encode(&claims, |body| key.sign(body).to_bytes());

    let mut request = format!("ws://{addr}/screen/ws")
        .into_client_request()
        .map_err(|e| e.to_string())?;
    request.headers_mut().insert(
        "authorization",
        format!("Bearer {token}")
            .parse()
            .map_err(|_| "header".to_owned())?,
    );
    let stream = tokio::net::TcpStream::connect(addr.as_str())
        .await
        .map_err(|e| format!("cannot reach the service: {e}"))?;
    let (mut socket, _) = tokio_tungstenite::client_async(request, stream)
        .await
        .map_err(|e| format!("the viewer could not connect: {e}"))?;
    let mut seen = Vec::new();
    while let Some(message) = socket.next().await {
        match message.map_err(|e| format!("the stream failed: {e}"))? {
            Message::Binary(bytes) if bytes.first() == Some(&ScreenTag::KeyFrame.byte()) => {
                if live.is_none() && bytes.get(1..) != Some(KEYFRAME) {
                    return Err("the keyframe arrived changed".into());
                }
                seen.push("keyframe");
                return Ok(format!(
                    "ok: one keyframe of {} bytes arrived from the {} helper through {} on {addr} ({})",
                    bytes.len() - 1,
                    if live.is_some() { "real" } else { "fake" },
                    binary.display(),
                    seen.join(", ")
                ));
            }
            Message::Binary(_) => seen.push("decoder record"),
            Message::Text(text) if text.contains("\"error\"") => {
                return Err(format!("the helper reported an error: {text}"));
            }
            Message::Text(text) if text.contains("\"hello\"") => seen.push("hello"),
            Message::Text(text) if text.contains("\"config\"") => seen.push("config"),
            Message::Close(frame) => return Err(format!("closed before a frame: {frame:?}")),
            _ => {}
        }
    }
    Err("the stream ended before a frame".into())
}

/// Hello, config, a decoder record and one keyframe to whoever connects.
async fn fake_helper(helper: UnixListener) {
    // A readiness check connects and hangs up. A viewer always sends release_all.
    let mut stream = loop {
        let Ok((mut stream, _)) = helper.accept().await else {
            return;
        };
        if stream.read_u8().await.is_ok() {
            break stream;
        }
    };
    let hello = ScreenServerMessage::Hello {
        protocol_version: SCREEN_PROTOCOL_VERSION,
        tcc: ScreenTccStatus::default(),
        screen_locked: false,
        secure_input: false,
        control_granted: false,
        display: None,
        raw_input: false,
        pause: false,
    };
    let config = ScreenServerMessage::Config {
        epoch: 1,
        display_id: 1,
        logical_width: 1440,
        logical_height: 900,
        encoded_width: 2880,
        encoded_height: 1800,
        scale: 2.0,
        mode: None,
        codec: None,
    };
    let frames = [
        encode_uds_json(&hello),
        encode_uds_json(&config),
        encode_uds_frame(ScreenTag::AvcConfig, b"avcc"),
        encode_uds_frame(ScreenTag::KeyFrame, KEYFRAME),
    ];
    for frame in frames.into_iter().flatten() {
        if stream.write_all(&frame).await.is_err() {
            return;
        }
    }
    // Hold the link open while the viewer reads.
    tokio::time::sleep(Duration::from_secs(60)).await;
}
