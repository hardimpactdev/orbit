use std::io::{self, BufRead, BufReader, Read, Write};
use std::os::unix::net::{UnixListener, UnixStream};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use serde_json::{json, Value};

use crate::fake::Fake;
use crate::{BackupTarget, Local, SnapshotSource};

fn deadline() -> Instant {
    Instant::now() + Duration::from_secs(3)
}

const SOURCE: &str = "/1.0/instances/instance-27/snapshots/seed%252541?project=source";
const LIST: &str = "/1.0/instances/instance-27/snapshots?project=source";

fn source() -> SnapshotSource {
    SnapshotSource {
        project: "source".into(),
        instance: "instance-27".into(),
        snapshot: "seed%41".into(),
    }
}

fn target(pool: &str) -> BackupTarget<'_> {
    BackupTarget {
        project: "staging",
        name: "copy",
        pool,
    }
}

fn snapshot() -> Value {
    // The root disk is inherited from the source profile and uses a custom key.
    json!({"devices":{},"profiles":["default"],"expanded_devices":{
        "container-root":{"type":"disk","path":"/","pool":"old-pool","size":"50GiB"},
        "eth0":{"type":"nic"}
    }})
}

#[test]
fn copies_to_a_different_pool_and_project_with_no_profiles() {
    let fake = Fake::new();
    fake.insert(SOURCE, snapshot());
    Local::at(&fake.socket())
        .copy_snapshot_without_profiles(&source(), &target("new-pool"), deadline())
        .expect("cross-pool copy request");
    let calls = fake.calls();
    assert_eq!(calls.len(), 2);
    assert_eq!(calls[0].method, "GET");
    assert_eq!(calls[0].target, SOURCE);
    assert_eq!(calls[1].method, "POST");
    assert_eq!(calls[1].target, "/1.0/instances?project=staging");
    assert_eq!(
        calls[1].body,
        json!({
            "name":"copy",
            "profiles":[],
            "devices":{"container-root":{"type":"disk","path":"/","pool":"new-pool","size":"50GiB"}},
            "source":{"type":"copy","source":"instance-27/seed%41","project":"source","instance_only":true}
        })
    );
}

#[test]
fn refuses_a_same_pool_copy_or_dependent_volume_before_creating_staging() {
    let fake = Fake::new();
    let client = Local::at(&fake.socket());
    fake.insert(SOURCE, snapshot());
    let failure = client
        .copy_snapshot_without_profiles(&source(), &target("old-pool"), deadline())
        .expect_err("same-pool copy could produce a ZFS clone");
    assert_eq!(failure.code, "incus.input_invalid");

    let mut dependent = snapshot();
    dependent["expanded_devices"]["data"] =
        json!({"type":"disk","dependent":"true","path":"/data","pool":"old-pool","source":"data"});
    fake.insert(SOURCE, dependent);
    let failure = client
        .copy_snapshot_without_profiles(&source(), &target("new-pool"), deadline())
        .expect_err("dependent volume copy would include storage outside the root");
    assert_eq!(failure.code, "incus.device_dependent");
    let calls = fake.calls();
    assert_eq!(calls.len(), 2);
    assert!(calls
        .iter()
        .all(|call| call.method == "GET" && call.target == SOURCE));
}

#[test]
fn clears_the_quota_when_the_staging_root_is_the_only_device() {
    let fake = Fake::new();
    let staging = "/1.0/instances/copy?project=staging";
    fake.insert(
        staging,
        json!({"profiles":[],"config":{},"devices":{
            "container-root":{"type":"disk","path":"/","pool":"new-pool","size":"40GiB"}
        }}),
    );
    Local::at(&fake.socket())
        .retain_root_disk("staging", "copy", deadline())
        .expect("clear the source quota on staging");
    let calls = fake.calls();
    assert_eq!(calls.len(), 2);
    assert_eq!(calls[1].method, "PUT");
    assert_eq!(calls[1].target, staging);
    assert_eq!(
        calls[1].body["devices"],
        json!({"container-root":{"type":"disk","path":"/","pool":"new-pool"}})
    );
}

#[test]
fn lists_snapshot_names_without_reading_individual_snapshots() {
    let fake = Fake::new();
    let client = Local::at(&fake.socket());
    assert_eq!(
        client
            .list_snapshots("source", "instance-27", deadline())
            .expect("404 is an empty list"),
        Vec::<String>::new()
    );
    fake.insert(
        LIST,
        json!([
            "/1.0/instances/instance-27/snapshots/seed%41?project=source",
            "/1.0/instances/instance-27/snapshots/another?project=source",
        ]),
    );
    assert_eq!(
        client
            .list_snapshots("source", "instance-27", deadline())
            .expect("list snapshot names"),
        ["seed%41", "another"]
    );
    fake.insert(
        LIST,
        json!(["/1.0/instances/instance-27/snapshots/seed-1?project=wrong"]),
    );
    assert_eq!(
        client
            .list_snapshots("source", "instance-27", deadline())
            .expect_err("wrong project cannot supply names")
            .code,
        "incus.api_failed"
    );
    let calls = fake.calls();
    assert_eq!(calls.len(), 3);
    assert!(calls
        .iter()
        .all(|call| call.method == "GET" && call.target == LIST));
}

const BACKUP_HEAD: &[u8] =
    b"HTTP/1.1 200 OK\r\nContent-Type: application/octet-stream\r\nTransfer-Encoding: chunked\r\n\r\n";

fn accept_backup(listener: &UnixListener) -> UnixStream {
    let (socket, _) = listener.accept().expect("backup request connection");
    socket
        .set_read_timeout(Some(Duration::from_secs(3)))
        .expect("request timeout");
    let mut request = BufReader::new(socket);
    let mut line = String::new();
    request.read_line(&mut line).expect("request line");
    assert_eq!(
        line,
        "POST /1.0/instances/copy/backups?project=staging HTTP/1.1\r\n"
    );
    let mut length = 0;
    let mut direct = false;
    loop {
        line.clear();
        assert_ne!(request.read_line(&mut line).expect("request header"), 0);
        if line == "\r\n" {
            break;
        }
        if let Some(value) = line.strip_prefix("Content-Length: ") {
            length = value.trim().parse().expect("request body length");
        }
        direct |= line == "Accept: application/octet-stream\r\n";
    }
    assert!(direct, "Incus must stream the backup directly");
    let mut body = vec![0; length];
    request.read_exact(&mut body).expect("backup body");
    assert_eq!(
        serde_json::from_slice::<Value>(&body).expect("backup JSON"),
        json!({"instance_only":true,"optimized_storage":false,"compression_algorithm":"zstd"})
    );
    request.into_inner()
}

#[test]
fn streams_chunks_to_the_writer_before_the_response_finishes() {
    struct Writer<'a> {
        bytes: Vec<u8>,
        first_write: &'a mpsc::Sender<()>,
    }

    impl Write for Writer<'_> {
        fn write(&mut self, data: &[u8]) -> io::Result<usize> {
            if self.bytes.is_empty() {
                self.first_write.send(()).map_err(io::Error::other)?;
            }
            self.bytes.write(data)
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    let dir = tempfile::tempdir().expect("backup test directory");
    let socket = dir.path().join("incus.sock");
    let listener = UnixListener::bind(&socket).expect("backup test socket");
    let (sender, receiver) = mpsc::channel();
    let server = std::thread::spawn(move || {
        let mut connection = accept_backup(&listener);
        connection
            .write_all(BACKUP_HEAD)
            .expect("backup response headers");
        connection
            .write_all(b"4;fixture=yes\r\n\x28\xb5\x2f\xfd\r\n")
            .expect("first backup chunk");
        receiver
            .recv_timeout(Duration::from_secs(3))
            .expect("the client must write while the response is open");
        connection
            .write_all(b"3\r\nabc\r\n0\r\nX-Test: done\r\n\r\n")
            .expect("last backup chunk");
    });
    let mut output = Writer {
        bytes: Vec::new(),
        first_write: &sender,
    };
    Local::at(socket.to_str().expect("utf-8 socket path"))
        .export_instance_zstd("staging", "copy", &mut output, deadline())
        .expect("stream backup");
    server.join().expect("backup test server");
    assert_eq!(output.bytes, b"\x28\xb5\x2f\xfdabc");
}

#[test]
fn rejects_a_backup_aborted_after_a_complete_chunk() {
    let dir = tempfile::tempdir().expect("backup test directory");
    let socket = dir.path().join("incus.sock");
    let listener = UnixListener::bind(&socket).expect("backup test socket");
    let server = std::thread::spawn(move || {
        let mut connection = accept_backup(&listener);
        connection
            .write_all(BACKUP_HEAD)
            .expect("backup response headers");
        connection
            .write_all(b"3\r\nabc\r\n")
            .expect("partial backup");
    });
    let mut partial = Vec::new();
    let failure = Local::at(socket.to_str().expect("utf-8 socket path"))
        .export_instance_zstd("staging", "copy", &mut partial, deadline())
        .expect_err("a closed connection cannot replace the final chunk");
    server.join().expect("backup test server");
    assert_eq!(partial, b"abc");
    assert_eq!(failure.code, "incus.api_failed");
}

/// A production transfer moves an Instance's shared custom volume as a direct Incus backup: the export streams from the
/// volume's backups endpoint, and the import uploads to the pool's custom volumes under the given name.
#[test]
fn moves_a_custom_volume_as_a_direct_backup() {
    let dir = tempfile::tempdir().expect("volume test directory");
    let socket = dir.path().join("incus.sock");
    let listener = UnixListener::bind(&socket).expect("volume test socket");
    let server = std::thread::spawn(move || {
        let (socket, _) = listener.accept().expect("export connection");
        let mut request = BufReader::new(socket);
        let mut line = String::new();
        request.read_line(&mut line).expect("request line");
        assert_eq!(
            line,
            "POST /1.0/storage-pools/orbit-releases/volumes/custom/instance-4-shared/backups?project=orbit-releases HTTP/1.1\r\n"
        );
        let mut length = 0;
        loop {
            line.clear();
            request.read_line(&mut line).expect("request header");
            if line == "\r\n" {
                break;
            }
            if let Some(value) = line.strip_prefix("Content-Length: ") {
                length = value.trim().parse().expect("body length");
            }
        }
        let mut body = vec![0; length];
        request.read_exact(&mut body).expect("export body");
        assert_eq!(
            serde_json::from_slice::<Value>(&body).expect("export JSON"),
            json!({"volume_only":true,"optimized_storage":false,"compression_algorithm":"zstd"})
        );
        let mut connection = request.into_inner();
        connection.write_all(BACKUP_HEAD).expect("headers");
        connection
            .write_all(b"6\r\nvolume\r\n0\r\n\r\n")
            .expect("body");

        let (socket, _) = listener.accept().expect("import connection");
        let mut request = BufReader::new(socket);
        let mut head = Vec::new();
        loop {
            line.clear();
            request.read_line(&mut line).expect("import header");
            if line == "\r\n" {
                break;
            }
            head.push(line.clone());
        }
        assert_eq!(
            head[0],
            "POST /1.0/storage-pools/orbit-releases/volumes/custom?project=orbit-releases HTTP/1.0\r\n"
        );
        assert!(
            head.contains(&"X-Incus-name: instance-4-shared\r\n".into()),
            "{head:?}"
        );
        assert!(head.contains(&"Content-Length: 6\r\n".into()), "{head:?}");
        let mut body = [0; 6];
        request.read_exact(&mut body).expect("import body");
        assert_eq!(&body, b"volume");
        request
            .into_inner()
            .write_all(b"HTTP/1.0 400 Bad Request\r\n\r\n{\"type\":\"error\",\"error_code\":400,\"error\":\"refused\"}")
            .expect("import answer");
    });
    let path = socket.to_str().expect("utf-8 socket path");
    let mut exported = Vec::new();
    Local::at(path)
        .export_volume_zstd(
            "orbit-releases",
            "orbit-releases",
            "instance-4-shared",
            &mut exported,
            deadline(),
        )
        .expect("stream the volume backup");
    assert_eq!(exported, b"volume");
    let failure = crate::NodeSystem::new(path, deadline())
        .import_volume_backup(
            &BackupTarget {
                project: "orbit-releases",
                name: "instance-4-shared",
                pool: "orbit-releases",
            },
            exported.as_slice(),
            6,
        )
        .expect_err("Incus refused the import");
    assert_eq!(failure.code, "incus.api_failed");
    server.join().expect("volume test server");
}
