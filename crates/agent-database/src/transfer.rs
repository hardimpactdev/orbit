//! `database_server.transfer_export`, `database_server.transfer_import`, `database_server.transfer_retire` and
//! `database_server.transfer_restore`: move one database server, cold, with its data volume `<prefix>-<slug>-data`,
//! from one database node to another.
//!
//! PostgreSQL, MySQL and Valkey servers share one layout: one container and one data volume. A stopped container is
//! the consistent write boundary for all three, so one path moves them all and no engine dumps SQL. The source takes
//! the server off its active servers file, stops the container and archives the stopped volume; the agent stages the
//! archive for the bulk lane, or writes it into its own out-bucket, from where the Hub copies it into the destination's
//! in-bucket. The destination receives it the same way, checks the same SHA-256 and size, restores the volume and runs
//! the server as `database_server.create` does on a kept volume. The transfer itself is the agent's: these actions take
//! it as closures.
//!
//! An import that the agent's restart cut off runs again under the same order: what it finds under its own claim it
//! discards and restores again. A finished import writes its receipt before the claim goes, so an order that comes
//! back after it finished answers the same server again instead of refusing it as another's.

use std::fs;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest as _, Sha256};

use super::server::{self as database, Driver, Server};
use super::{Settings, str_param, valid_slug};

/// What a transfer needs of Docker on this node.
pub(crate) trait Host {
    /// Stops the server's own container.
    fn stop(&self, server: &Server) -> Result<(), String>;
    /// Writes the archive of the stopped server's data volume into the new file `file`.
    fn archive(&self, server: &Server, file: &Path) -> Result<(), String>;
    /// Whether any container of the server or its data volume exists.
    fn present(&self, server: &Server) -> Result<bool, String>;
    /// Makes the data volume from the archive `file`.
    fn restore(&self, server: &Server, file: &Path) -> Result<(), String>;
    /// Removes the server's containers and its data volume.
    fn discard(&self, server: &Server) -> Result<bool, String>;
}

/// The node's Docker.
pub(crate) struct Docker;

impl Host for Docker {
    fn stop(&self, server: &Server) -> Result<(), String> {
        database::stop(server)
    }
    fn archive(&self, server: &Server, file: &Path) -> Result<(), String> {
        database::archive_volume(server, file)
    }
    fn present(&self, server: &Server) -> Result<bool, String> {
        database::present(server)
    }
    fn restore(&self, server: &Server, file: &Path) -> Result<(), String> {
        database::restore_volume(server, file)
    }
    fn discard(&self, server: &Server) -> Result<bool, String> {
        database::discard(server)
    }
}

/// A transfer's object name: 8 to 64 characters of letters, digits, `-` and `_`.
fn valid_transfer(transfer: &str) -> bool {
    (8..=64).contains(&transfer.len())
        && transfer
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

fn valid_sha256(digest: &str) -> bool {
    digest.len() == 64
        && digest
            .bytes()
            .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

/// The server the params name: `driver` and `slug`.
fn named_server(settings: &Settings<'_>, params: &Value) -> Result<Server, String> {
    let driver = params["driver"]
        .as_str()
        .and_then(Driver::parse)
        .ok_or("params.driver must be pgsql, mysql or redis")?;
    let slug = str_param(params, "slug")?;
    if !valid_slug(slug) {
        return Err("params.slug is not a valid server slug".into());
    }
    Ok(database::server(
        settings.prefix,
        driver,
        slug,
        driver.container_port(),
    ))
}

fn transfer_param(params: &Value) -> Result<&str, String> {
    let transfer = str_param(params, "transfer")?;
    if !valid_transfer(transfer) {
        return Err("params.transfer is 8 to 64 letters, digits, - or _".into());
    }
    Ok(transfer)
}

/// `<state>/transfers`, where an archive waits while it moves.
fn transfers(state: &str) -> Result<PathBuf, String> {
    let dir = Path::new(state).join("transfers");
    fs::create_dir_all(&dir).map_err(|e| format!("create {}: {e}", dir.display()))?;
    Ok(dir)
}

/// `<state>/transfers/database-server-<transfer>.tar`: the archive's file on this node while it moves.
pub fn archive_file(state: &str, transfer: &str) -> Result<PathBuf, String> {
    Ok(transfers(state)?.join(format!("database-server-{transfer}.tar")))
}

/// `<state>/transfers/database-server-<slug>.import`: the transfer whose import is making this server here. Written
/// before the import makes anything; it goes once nothing the import made is left to discard.
fn import_claim(state: &str, slug: &str) -> Result<PathBuf, String> {
    Ok(transfers(state)?.join(format!("database-server-{slug}.import")))
}

/// `<state>/transfers/database-server-<slug>.imported`: the answer of the import that finished making this server.
fn import_receipt(state: &str, slug: &str) -> Result<PathBuf, String> {
    Ok(transfers(state)?.join(format!("database-server-{slug}.imported")))
}

#[derive(Debug, Serialize, Deserialize)]
struct Receipt {
    transfer: String,
    answer: Value,
}

fn publish(path: &Path, body: &[u8]) -> Result<(), String> {
    orbit_atomic_file::Publish::new(0o600)
        .write(path, body)
        .map_err(|e| format!("write {}: {e}", path.display()))
}

/// A file's SHA-256 and size.
pub fn digest(path: &Path) -> Result<(String, u64), String> {
    use std::io::Read as _;
    let mut file = fs::File::open(path).map_err(|e| format!("open {}: {e}", path.display()))?;
    let mut hash = Sha256::new();
    let mut buffer = vec![0u8; 256 * 1024];
    let mut bytes = 0u64;
    loop {
        let n = file
            .read(&mut buffer)
            .map_err(|e| format!("read {}: {e}", path.display()))?;
        if n == 0 {
            break;
        }
        bytes += n as u64;
        hash.update(&buffer[..n]);
    }
    Ok((hex(&hash.finalize()), bytes))
}

/// Lowercase hexadecimal.
pub fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

// ---- database_server.transfer_export ----

/// Params `{driver, slug, transfer}`; the agent checks `carrier` and `bucket`. Takes the server off the active servers
/// file, so a reboot does not start it again, stops its container and archives the stopped volume. `send` sends the
/// archive, of the SHA-256 and size it is told, on its way, and may move the file. The container and its volume stay for a restore or the retire. Answers `{transfer, sha256, bytes}`.
pub(crate) fn export(
    host: &impl Host,
    settings: &Settings<'_>,
    params: &Value,
    send: impl FnOnce(&Path, &str, u64) -> Result<(), String>,
) -> Result<Value, String> {
    let server = named_server(settings, params)?;
    let transfer = transfer_param(params)?;
    database::update_active(&database::active_servers_file(settings.state), |active| {
        active.remove(&server.slug);
    })?;
    host.stop(&server)?;
    let file = archive_file(settings.state, transfer)?;
    let _ = fs::remove_file(&file);
    let result = host
        .archive(&server, &file)
        .and_then(|()| digest(&file))
        .and_then(|(sha256, bytes)| {
            if bytes > orbit_proto::database_limits::SERVER_TRANSFER_BYTES {
                return Err(format!(
                    "database.server_transfer_too_large: the volume archive holds {bytes} bytes"
                ));
            }
            send(&file, &sha256, bytes)?;
            Ok(json!({"transfer": transfer, "sha256": sha256, "bytes": bytes}))
        });
    let _ = fs::remove_file(&file);
    result
}

// ---- database_server.transfer_import ----

/// What the destination checks of the archive before it restores it.
struct Expected<'a> {
    transfer: &'a str,
    sha256: &'a str,
    bytes: u64,
}

fn expected(params: &Value) -> Result<Expected<'_>, String> {
    let transfer = transfer_param(params)?;
    let sha256 = str_param(params, "sha256")?;
    if !valid_sha256(sha256) {
        return Err("params.sha256 is 64 lowercase hexadecimal characters".into());
    }
    let limit = orbit_proto::database_limits::SERVER_TRANSFER_BYTES;
    let bytes = params["bytes"]
        .as_u64()
        .filter(|b| (1..=limit).contains(b))
        .ok_or_else(|| format!("params.bytes is 1 to {limit}"))?;
    Ok(Expected {
        transfer,
        sha256,
        bytes,
    })
}

/// Params: `database_server.create`'s and `{transfer, sha256, bytes}`. `receive` reads the archive into a new file
/// and answers its SHA-256 and size; `start` runs the server on the restored volume as `database_server.create` does
/// and records it active. A failure after the claim removes what this import made: the server's containers, its
/// volume, its LAN listener and its active entry.
pub(crate) fn import(
    host: &impl Host,
    settings: &Settings<'_>,
    params: &Value,
    receive: impl FnOnce(&Path) -> Result<(String, u64), String>,
    start: impl FnOnce() -> Result<Value, String>,
    clear_lan: impl FnOnce(&str) -> Result<(), String>,
) -> Result<Value, String> {
    let server = named_server(settings, params)?;
    let want = expected(params)?;
    let claim = import_claim(settings.state, &server.slug)?;
    let receipt = import_receipt(settings.state, &server.slug)?;
    if let Some(answer) = earlier_import(&receipt, want.transfer, || host.present(&server))? {
        let _ = fs::remove_file(&claim);
        return Ok(answer);
    }
    if host.present(&server)? {
        if fs::read_to_string(&claim).ok().as_deref() != Some(want.transfer) {
            return Err(format!(
                "database.server_transfer_destination_exists: the node already holds {} or {}",
                server.container, server.volume
            ));
        }
        tracing::info!(slug = %server.slug, transfer = want.transfer, "discarding what an interrupted import made");
        host.discard(&server)?;
    }
    publish(&claim, want.transfer.as_bytes())?;
    let file = archive_file(settings.state, want.transfer)?;
    let _ = fs::remove_file(&file);
    let made = receive(&file)
        .and_then(|(sha256, bytes)| {
            if sha256 != want.sha256 || bytes != want.bytes {
                return Err("database.server_transfer_archive_mismatch: the received archive is not the one that was sent".into());
            }
            host.restore(&server, &file)
        })
        .and_then(|()| start())
        .and_then(|answer| {
            let body = serde_json::to_vec(&Receipt {
                transfer: want.transfer.to_owned(),
                answer: answer.clone(),
            })
            .map_err(|e| e.to_string())?;
            publish(&receipt, &body).map(|()| answer)
        });
    let _ = fs::remove_file(&file);
    match made {
        Ok(answer) => {
            let _ = fs::remove_file(&claim);
            Ok(answer)
        }
        Err(error) => {
            let discarded = host.discard(&server);
            let _ = clear_lan(&server.slug);
            let _ =
                database::update_active(&database::active_servers_file(settings.state), |active| {
                    active.remove(&server.slug);
                });
            // The claim stays only while this import may have left something behind.
            if discarded.is_ok() {
                let _ = fs::remove_file(&claim);
            }
            Err(error)
        }
    }
}

/// The answer an earlier run of this same transfer gave, while what it made is still here; none otherwise. A receipt
/// of another transfer is stale and goes.
fn earlier_import(
    path: &Path,
    transfer: &str,
    present: impl FnOnce() -> Result<bool, String>,
) -> Result<Option<Value>, String> {
    let Some(receipt) = fs::read(path)
        .ok()
        .and_then(|body| serde_json::from_slice::<Receipt>(&body).ok())
    else {
        return Ok(None);
    };
    if receipt.transfer != transfer {
        let _ = fs::remove_file(path);
        return Ok(None);
    }
    Ok(present()?.then_some(receipt.answer))
}

// ---- database_server.transfer_retire ----

/// Params `{driver, slug}` and, for the rollback of a destination's import, `{transfer}`. Removes the server's containers
/// and data volume, its LAN listener and its active entry, so a later server with the same slug on this node starts
/// empty. Answers what it removed.
///
/// With `transfer` it removes only what that transfer's import made: the node must hold the import's claim or receipt
/// for it. A container or volume the import refused as another's (`database.server_transfer_destination_exists`), such
/// as the volume `database_server.destroy` keeps, stays, and the answer says `"removed": false`.
pub(crate) fn retire(
    host: &impl Host,
    settings: &Settings<'_>,
    params: &Value,
    clear_lan: impl FnOnce(&str) -> Result<(), String>,
) -> Result<Value, String> {
    let server = named_server(settings, params)?;
    if params.get("transfer").is_some_and(|t| !t.is_null()) {
        let transfer = transfer_param(params)?;
        if !imported_by(settings.state, &server.slug, transfer)? {
            return Ok(
                json!({"container": server.container, "volume": server.volume, "removed": false}),
            );
        }
    }
    database::update_active(&database::active_servers_file(settings.state), |active| {
        active.remove(&server.slug);
    })?;
    let removed = host.discard(&server)?;
    clear_lan(&server.slug)?;
    for path in [
        import_claim(settings.state, &server.slug)?,
        import_receipt(settings.state, &server.slug)?,
    ] {
        let _ = fs::remove_file(path);
    }
    Ok(json!({"container": server.container, "volume": server.volume, "removed": removed}))
}

/// Whether this node holds the claim or the receipt of `transfer`'s import of server `slug`: something that import made
/// may be here.
fn imported_by(state: &str, slug: &str, transfer: &str) -> Result<bool, String> {
    if fs::read_to_string(import_claim(state, slug)?)
        .ok()
        .as_deref()
        == Some(transfer)
    {
        return Ok(true);
    }
    Ok(fs::read(import_receipt(state, slug)?)
        .ok()
        .and_then(|body| serde_json::from_slice::<Receipt>(&body).ok())
        .is_some_and(|receipt| receipt.transfer == transfer))
}

// ---- database_server.transfer_restore ----

/// Params: `database_server.create`'s and `{transfer}`. Drops the archive file an export left and has `start` run the
/// source server again on its untouched volume, verified and recorded active as `database_server.create` does.
pub(crate) fn restore(
    settings: &Settings<'_>,
    params: &Value,
    start: impl FnOnce() -> Result<Value, String>,
) -> Result<Value, String> {
    named_server(settings, params)?;
    let transfer = transfer_param(params)?;
    let _ = fs::remove_file(archive_file(settings.state, transfer)?);
    start()
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;
    use std::collections::BTreeSet;

    use super::*;

    /// A Docker stand-in that logs each call and holds whether the server is present.
    #[derive(Default)]
    struct Fake {
        events: RefCell<Vec<String>>,
        present: RefCell<bool>,
        archive: Vec<u8>,
        restore_fails: bool,
    }

    impl Fake {
        fn log(&self, event: &str) {
            self.events.borrow_mut().push(event.to_owned());
        }
        fn events(&self) -> Vec<String> {
            self.events.borrow().clone()
        }
    }

    impl Host for Fake {
        fn stop(&self, server: &Server) -> Result<(), String> {
            self.log(&format!("stop {}", server.container));
            Ok(())
        }
        fn archive(&self, server: &Server, file: &Path) -> Result<(), String> {
            self.log(&format!("archive {}", server.volume));
            fs::write(file, &self.archive).map_err(|e| e.to_string())
        }
        fn present(&self, _: &Server) -> Result<bool, String> {
            Ok(*self.present.borrow())
        }
        fn restore(&self, server: &Server, file: &Path) -> Result<(), String> {
            self.log(&format!("restore {}", server.volume));
            *self.present.borrow_mut() = true;
            assert_eq!(fs::read(file).unwrap(), self.archive);
            if self.restore_fails {
                return Err("docker.extract_failed".into());
            }
            Ok(())
        }
        fn discard(&self, server: &Server) -> Result<bool, String> {
            self.log(&format!("discard {}", server.volume));
            Ok(self.present.replace(false))
        }
    }

    struct Node {
        dir: tempfile::TempDir,
    }

    impl Node {
        fn new() -> Self {
            Self {
                dir: tempfile::tempdir().unwrap(),
            }
        }
        fn settings(&self) -> Settings<'_> {
            Settings {
                prefix: "orbit-alt",
                state: self.dir.path().to_str().unwrap(),
                postgres_port: 5432,
            }
        }
        fn active(&self) -> BTreeSet<String> {
            database::read_active(&database::active_servers_file(self.settings().state))
                .unwrap()
                .unwrap_or_default()
        }
        fn set_active(&self, slug: &str) {
            database::update_active(
                &database::active_servers_file(self.settings().state),
                |active| {
                    active.insert(slug.into());
                },
            )
            .unwrap();
        }
        fn leftovers(&self) -> Vec<String> {
            fs::read_dir(self.dir.path().join("transfers"))
                .map(|entries| {
                    entries
                        .flatten()
                        .map(|e| e.file_name().to_string_lossy().into_owned())
                        .collect()
                })
                .unwrap_or_default()
        }
    }

    const TRANSFER: &str = "op-0123456789";

    fn import_params(archive: &[u8]) -> Value {
        let (sha256, bytes) = (hex(&Sha256::digest(archive)), archive.len());
        json!({"driver": "pgsql", "slug": "main-pg", "transfer": TRANSFER, "sha256": sha256, "bytes": bytes})
    }

    /// Every engine leaves its active entry before its container stops, and its stopped volume
    /// `<prefix>-<slug>-data` is archived and sent with the digest and size the Hub checks; the file goes.
    #[test]
    fn export_stops_the_server_before_it_archives_its_volume() {
        for (driver, slug) in [
            ("pgsql", "main-pg"),
            ("mysql", "main-my"),
            ("redis", "main-vk"),
        ] {
            let node = Node::new();
            node.set_active(slug);
            let host = Fake {
                archive: b"volume bytes".to_vec(),
                ..Fake::default()
            };
            let sent = RefCell::new(None);
            let answer = export(
                &host,
                &node.settings(),
                &json!({"driver": driver, "slug": slug, "transfer": TRANSFER}),
                |file, sha256, bytes| {
                    assert_eq!(
                        (sha256, bytes),
                        (&*hex(&Sha256::digest(b"volume bytes")), 12)
                    );
                    assert!(
                        node.active().is_empty(),
                        "the server left the active file first"
                    );
                    *sent.borrow_mut() = Some(fs::read(file).unwrap());
                    Ok(())
                },
            )
            .unwrap();
            assert_eq!(
                host.events(),
                [
                    format!("stop orbit-alt-db-{slug}"),
                    format!("archive orbit-alt-{slug}-data")
                ]
            );
            assert_eq!(sent.into_inner().unwrap(), b"volume bytes");
            assert_eq!(answer["sha256"], hex(&Sha256::digest(b"volume bytes")));
            assert_eq!(answer["bytes"], 12);
            assert_eq!(answer["transfer"], TRANSFER);
            assert!(node.leftovers().is_empty(), "{:?}", node.leftovers());
        }
    }

    /// A failed send leaves the container and volume for the restore and drops the file.
    #[test]
    fn a_failed_send_keeps_the_volume_and_drops_the_archive_file() {
        let node = Node::new();
        let host = Fake::default();
        let error = export(
            &host,
            &node.settings(),
            &json!({"driver": "pgsql", "slug": "main-pg", "transfer": TRANSFER}),
            |_, _, _| Err("database.server_transfer_send_failed".into()),
        )
        .unwrap_err();
        assert_eq!(error, "database.server_transfer_send_failed");
        assert!(!host.events().iter().any(|e| e.starts_with("discard")));
        assert!(node.leftovers().is_empty());
    }

    /// A verified archive is restored into the volume before the server starts; the answer is kept for a resent order.
    #[test]
    fn import_restores_a_verified_archive_then_starts_the_server() {
        let node = Node::new();
        let host = Fake {
            archive: b"volume bytes".to_vec(),
            ..Fake::default()
        };
        let params = import_params(&host.archive);
        let run = || {
            import(
                &host,
                &node.settings(),
                &params,
                |file| {
                    fs::write(file, &host.archive).unwrap();
                    Ok((
                        hex(&Sha256::digest(&host.archive)),
                        host.archive.len() as u64,
                    ))
                },
                || {
                    host.log("start");
                    Ok(json!({"version": "18.1"}))
                },
                |_| unreachable!("a good import keeps its LAN listener"),
            )
        };
        assert_eq!(run().unwrap(), json!({"version": "18.1"}));
        assert_eq!(host.events(), ["restore orbit-alt-main-pg-data", "start"]);
        // The same order again answers the same server instead of refusing it.
        assert_eq!(run().unwrap(), json!({"version": "18.1"}));
        assert_eq!(host.events().len(), 2);
        assert_eq!(
            node.leftovers(),
            ["database-server-main-pg.imported"],
            "only the receipt stays"
        );
    }

    /// An archive whose digest or size differs is refused before anything is restored or started.
    #[test]
    fn import_refuses_an_archive_that_is_not_the_one_sent() {
        for received in [
            ("0".repeat(64), 12),
            (hex(&Sha256::digest(b"volume bytes")), 11),
        ] {
            let node = Node::new();
            let host = Fake {
                archive: b"volume bytes".to_vec(),
                ..Fake::default()
            };
            let error = import(
                &host,
                &node.settings(),
                &import_params(&host.archive),
                |_| Ok(received.clone()),
                || unreachable!("no start"),
                |_| Ok(()),
            )
            .unwrap_err();
            assert!(
                error.starts_with("database.server_transfer_archive_mismatch:"),
                "{error}"
            );
            assert_eq!(host.events(), ["discard orbit-alt-main-pg-data"]);
            assert!(node.leftovers().is_empty(), "{:?}", node.leftovers());
        }
    }

    /// A container or volume that is not this transfer's own is refused and stays.
    #[test]
    fn import_refuses_a_destination_that_already_holds_the_server() {
        let node = Node::new();
        let host = Fake::default();
        *host.present.borrow_mut() = true;
        let error = import(
            &host,
            &node.settings(),
            &import_params(b"x"),
            |_| unreachable!("nothing is received"),
            || unreachable!("no start"),
            |_| unreachable!("the LAN listener is not the import's"),
        )
        .unwrap_err();
        assert!(
            error.starts_with("database.server_transfer_destination_exists:"),
            "{error}"
        );
        assert!(host.events().is_empty());
        assert!(*host.present.borrow());
    }

    /// What an interrupted run of the same transfer left goes, and the import starts over.
    #[test]
    fn import_discards_what_its_own_interrupted_run_left() {
        let node = Node::new();
        let host = Fake {
            archive: b"volume bytes".to_vec(),
            ..Fake::default()
        };
        *host.present.borrow_mut() = true;
        publish(
            &import_claim(node.settings().state, "main-pg").unwrap(),
            TRANSFER.as_bytes(),
        )
        .unwrap();
        import(
            &host,
            &node.settings(),
            &import_params(&host.archive),
            |file| {
                fs::write(file, &host.archive).unwrap();
                Ok(digest(file).unwrap())
            },
            || Ok(json!({})),
            |_| Ok(()),
        )
        .unwrap();
        assert_eq!(
            host.events(),
            [
                "discard orbit-alt-main-pg-data",
                "restore orbit-alt-main-pg-data"
            ]
        );
    }

    /// A server that does not come up after the restore takes its volume, LAN listener and active entry with it.
    #[test]
    fn a_failed_start_removes_everything_the_import_made() {
        let node = Node::new();
        let host = Fake {
            archive: b"volume bytes".to_vec(),
            ..Fake::default()
        };
        let cleared = RefCell::new(Vec::new());
        let error = import(
            &host,
            &node.settings(),
            &import_params(&host.archive),
            |file| {
                fs::write(file, &host.archive).unwrap();
                Ok(digest(file).unwrap())
            },
            || {
                node.set_active("main-pg");
                Err("database.version_mismatch: expected 18".into())
            },
            |slug| {
                cleared.borrow_mut().push(slug.to_owned());
                Ok(())
            },
        )
        .unwrap_err();
        assert!(error.starts_with("database.version_mismatch"), "{error}");
        assert_eq!(
            host.events(),
            [
                "restore orbit-alt-main-pg-data",
                "discard orbit-alt-main-pg-data"
            ]
        );
        assert_eq!(cleared.into_inner(), ["main-pg"]);
        assert!(node.active().is_empty());
        assert!(!*host.present.borrow());
        assert!(node.leftovers().is_empty(), "{:?}", node.leftovers());
    }

    /// A failed restore leaves nothing either.
    #[test]
    fn a_failed_volume_restore_removes_the_partial_volume() {
        let node = Node::new();
        let host = Fake {
            archive: b"volume bytes".to_vec(),
            restore_fails: true,
            ..Fake::default()
        };
        let error = import(
            &host,
            &node.settings(),
            &import_params(&host.archive),
            |file| {
                fs::write(file, &host.archive).unwrap();
                Ok(digest(file).unwrap())
            },
            || unreachable!("no start"),
            |_| Ok(()),
        )
        .unwrap_err();
        assert_eq!(error, "docker.extract_failed");
        assert!(!*host.present.borrow());
    }

    /// The retire removes the server's containers, its volume, its LAN listener and its active entry.
    #[test]
    fn retire_removes_the_volume_so_a_later_server_starts_empty() {
        let node = Node::new();
        node.set_active("main-vk");
        let host = Fake::default();
        *host.present.borrow_mut() = true;
        let cleared = RefCell::new(None);
        let answer = retire(
            &host,
            &node.settings(),
            &json!({"driver": "redis", "slug": "main-vk"}),
            |slug| {
                *cleared.borrow_mut() = Some(slug.to_owned());
                Ok(())
            },
        )
        .unwrap();
        assert_eq!(
            answer,
            json!({"container": "orbit-alt-db-main-vk", "volume": "orbit-alt-main-vk-data", "removed": true})
        );
        assert_eq!(cleared.into_inner().as_deref(), Some("main-vk"));
        assert!(node.active().is_empty());
    }

    /// A rollback retire of a transfer whose import made nothing here, such as one that refused the destination, leaves
    /// a server's existing volume, LAN listener and active entry in place.
    #[test]
    fn a_rollback_retire_without_its_import_claim_keeps_the_volume() {
        let node = Node::new();
        node.set_active("main-pg");
        let host = Fake::default();
        *host.present.borrow_mut() = true;
        // A claim of another transfer is not this one's.
        publish(
            &import_claim(node.settings().state, "main-pg").unwrap(),
            b"op-other-transfer",
        )
        .unwrap();
        let answer = retire(
            &host,
            &node.settings(),
            &json!({"driver": "pgsql", "slug": "main-pg", "transfer": TRANSFER}),
            |_| unreachable!("the LAN listener is not the import's"),
        )
        .unwrap();
        assert_eq!(answer["removed"], false);
        assert!(host.events().is_empty());
        assert!(*host.present.borrow());
        assert_eq!(node.active(), BTreeSet::from(["main-pg".to_owned()]));
    }

    /// A rollback retire after an import whose answer was lost removes what that import made: its claim or its receipt
    /// names the transfer.
    #[test]
    fn a_rollback_retire_removes_what_its_own_import_made() {
        for receipt in [false, true] {
            let node = Node::new();
            let host = Fake::default();
            *host.present.borrow_mut() = true;
            let state = node.settings().state;
            if receipt {
                let body = serde_json::to_vec(&Receipt {
                    transfer: TRANSFER.into(),
                    answer: json!({}),
                })
                .unwrap();
                publish(&import_receipt(state, "main-pg").unwrap(), &body).unwrap();
            } else {
                publish(
                    &import_claim(state, "main-pg").unwrap(),
                    TRANSFER.as_bytes(),
                )
                .unwrap();
            }
            let answer = retire(
                &host,
                &node.settings(),
                &json!({"driver": "pgsql", "slug": "main-pg", "transfer": TRANSFER}),
                |_| Ok(()),
            )
            .unwrap();
            assert_eq!(answer["removed"], true, "receipt {receipt}");
            assert!(!*host.present.borrow());
            assert!(node.leftovers().is_empty(), "{:?}", node.leftovers());
        }
    }

    /// The restore drops a leftover archive and starts the source server again through the create path.
    #[test]
    fn restore_starts_the_source_again_on_its_untouched_volume() {
        let node = Node::new();
        let file = archive_file(node.settings().state, TRANSFER).unwrap();
        fs::write(&file, b"partial").unwrap();
        let started = RefCell::new(false);
        restore(
            &node.settings(),
            &json!({"driver": "mysql", "slug": "main-my", "transfer": TRANSFER}),
            || {
                *started.borrow_mut() = true;
                Ok(json!({}))
            },
        )
        .unwrap();
        assert!(started.into_inner());
        assert!(!file.exists());
    }

    #[test]
    fn transfers_refuse_malformed_names() {
        let node = Node::new();
        let host = Fake::default();
        for params in [
            json!({"driver": "pgsql", "slug": "main-pg", "transfer": "short"}),
            json!({"driver": "pgsql", "slug": "../x", "transfer": TRANSFER}),
            json!({"driver": "sqlite", "slug": "main-pg", "transfer": TRANSFER}),
        ] {
            assert!(export(&host, &node.settings(), &params, |_, _, _| Ok(())).is_err());
        }
        assert!(host.events().is_empty());
        let mut bad = import_params(b"x");
        bad["sha256"] = json!("ABC");
        assert!(
            import(
                &host,
                &node.settings(),
                &bad,
                |_| unreachable!(),
                || unreachable!(),
                |_| Ok(())
            )
            .is_err()
        );
    }
}
