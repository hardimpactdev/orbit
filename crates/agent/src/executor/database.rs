//! Connects database actions to the node's bridge, firewall policy, bulk lane and object store.

use std::io::Write as _;
use std::net::Ipv4Addr;
use std::path::Path;
use std::pin::pin;
use std::sync::Arc;

use futures::StreamExt as _;
use orbit_agent::Uplink;
use orbit_agent_database::import::{Download, ImportNode, ReadObject};
use orbit_agent_database::{LanListener, Settings};
use orbit_bulk::code;
use orbit_bulk::staging::Stored;
use orbit_firewall::policy::LanDatabase;
use orbit_proto::ActionError;
use orbit_proto::bulk::{Carrier, SignedTicket};
use serde::Deserialize as _;
use serde_json::Value;
use sha2::{Digest as _, Sha256};

use super::{Context, firewall, roles::access};

pub use orbit_agent_database::read;

pub fn settings(ctx: &Context) -> Settings<'_> {
    Settings {
        prefix: &ctx.roles.prefix,
        state: &ctx.roles.state,
        postgres_port: ctx.roles.postgres_port,
    }
}

pub fn server_create(ctx: &Context, params: &Value) -> Result<Value, String> {
    orbit_agent_database::server_create(
        &settings(ctx),
        params,
        || access::bridge_gateway(&ctx.roles),
        |slug, listener| set_lan(ctx, slug, listener),
    )
}

pub fn server_restart(ctx: &Context, params: &Value) -> Result<Value, String> {
    orbit_agent_database::server_restart(
        &settings(ctx),
        params,
        || access::bridge_gateway(&ctx.roles),
        |slug, listener| set_lan(ctx, slug, listener),
    )
}

pub fn server_destroy(ctx: &Context, params: &Value) -> Result<Value, String> {
    orbit_agent_database::server_destroy(&settings(ctx), params, |slug| {
        set_lan(ctx, slug, None).map(drop)
    })
}

fn set_lan(
    ctx: &Context,
    slug: &str,
    listener: Option<LanListener>,
) -> Result<Option<Ipv4Addr>, String> {
    let listener = listener.map(|LanListener { address, port }| LanDatabase { address, port });
    firewall::set_lan_database(&ctx.roles, slug, listener).map(|bound| bound.map(|at| at.address))
}

/// What the order says carries its archive: `params.carrier`, NATS when it names none.
fn carrier(params: &Value) -> Result<Carrier, String> {
    params
        .get(Carrier::PARAM)
        .map_or(Ok(Carrier::Nats), Carrier::deserialize)
        .map_err(|_| "params.carrier is nats or bulk".into())
}

/// `database_server.transfer_export`: the archive is staged for the destination as artifact `transfer`, or goes into this
/// node's out-bucket `bucket` (publish only), which the Hub made.
pub fn server_transfer_export(ctx: &Context, params: &Value) -> Result<Value, String> {
    if carrier(params)? == Carrier::Bulk {
        let lane = super::bulk::lane(ctx)?;
        let transfer = params["transfer"].as_str().unwrap_or_default();
        let mut receipt = orbit_agent_database::server_transfer_export(
            &settings(ctx),
            params,
            |file, sha256, bytes| {
                let stored = Stored {
                    sha256: sha256.to_owned(),
                    bytes,
                };
                lane.stage(transfer, file, &stored)
                    .map_err(|e| format!("database.server_transfer_send_failed: {e}"))
            },
        )?;
        // The order's id says nothing of how an earlier run of it went: the receipt does.
        receipt[Carrier::PARAM] = serde_json::json!(Carrier::Bulk);
        return Ok(receipt);
    }
    let bucket = params["bucket"].as_str().unwrap_or_default();
    if bucket != orbit_proto::object::out_bucket(&ctx.subject_prefix, &ctx.node) {
        return Err("params.bucket is not this node's out-bucket".into());
    }
    let transfer = params["transfer"].as_str().unwrap_or_default();
    let link = ctx.link()?;
    orbit_agent_database::server_transfer_export(&settings(ctx), params, |file, _, _| {
        let nats = link.nats()?;
        link.runtime.block_on(async {
            let mut reader = tokio::fs::File::open(file)
                .await
                .map_err(|e| format!("open the volume archive: {e}"))?;
            let js = async_nats::jetstream::new(nats.clone());
            tokio::time::timeout(
                orbit_proto::database_limits::SERVER_TRANSFER,
                orbit_proto::object::write(
                    &js,
                    bucket,
                    transfer,
                    &mut reader,
                    orbit_proto::database_limits::SERVER_TRANSFER_BYTES,
                ),
            )
            .await
            .map_err(|_| "database.server_transfer_send_failed: the upload exceeded its deadline")?
            .map(drop)
            .map_err(|e| format!("database.server_transfer_send_failed: {e}"))
        })
    })
}

/// `database_server.transfer_import`: the archive is the one `bulk.fetch` brought with the Hub's `ticket`, or comes from
/// this node's in-bucket through the Hub's object relay.
pub fn server_transfer_import(ctx: &Context, params: &Value) -> Result<Value, String> {
    if carrier(params)? == Carrier::Bulk {
        return bulk_transfer_import(ctx, params);
    }
    let link = ctx.link()?;
    let transfer = params["transfer"].as_str().unwrap_or_default();
    orbit_agent_database::server_transfer_import(
        &settings(ctx),
        params,
        |file| {
            link.runtime.block_on(async {
                tokio::time::timeout(
                    orbit_proto::database_limits::SERVER_TRANSFER,
                    receive(&link.uplink, transfer, file),
                )
                .await
                .map_err(|_| {
                    "database.server_transfer_receive_failed: the download exceeded its deadline"
                })?
            })
        },
        || access::bridge_gateway(&ctx.roles),
        |slug, listener| set_lan(ctx, slug, listener),
    )
}

fn bulk_transfer_import(ctx: &Context, params: &Value) -> Result<Value, String> {
    let lane = super::bulk::lane(ctx)?;
    let ticket = SignedTicket::deserialize(&params["ticket"])
        .map_err(|_| "params.ticket is missing for an archive over the bulk lane")?;
    let expected = Stored {
        sha256: params["sha256"].as_str().unwrap_or_default().to_owned(),
        bytes: params["bytes"].as_u64().unwrap_or_default(),
    };
    let imported = orbit_agent_database::server_transfer_import(
        &settings(ctx),
        params,
        |file| {
            let received = lane
                .receive(
                    &ticket,
                    &expected,
                    orbit_proto::database_limits::SERVER_TRANSFER,
                )
                .map_err(|e| match e.code() {
                    Some(code::DIGEST_MISMATCH | code::WRONG_ARTIFACT) => {
                        format!("database.server_transfer_archive_mismatch: {e}")
                    }
                    _ => format!("database.server_transfer_receive_failed: {e}"),
                })?;
            // The lane keeps its own name of the file for a run of the order after this one.
            std::fs::hard_link(&received, file)
                .map_err(|e| format!("link the volume archive: {e}"))?;
            Ok((expected.sha256.clone(), expected.bytes))
        },
        || access::bridge_gateway(&ctx.roles),
        |slug, listener| set_lan(ctx, slug, listener),
    );
    lane.discard(params["transfer"].as_str().unwrap_or_default());
    imported
}

/// The node refusals of `database_server.transfer_import` the Hub and its clients branch on: a slug the node already
/// holds, which the Hub's rollback must leave alone, and an archive that is not the one sent.
const TRANSFER_IMPORT_CODES: &[&str] = &[
    "database.server_transfer_destination_exists",
    "database.server_transfer_archive_mismatch",
];

/// Classifies a failed `database_server.transfer_import`: a message that starts with `<code>: ` for a code in
/// [`TRANSFER_IMPORT_CODES`] carries that code, and any other failure stays `operation.failed`.
pub fn transfer_import_error(message: String) -> ActionError {
    let code = TRANSFER_IMPORT_CODES.iter().find(|code| {
        message
            .strip_prefix(**code)
            .is_some_and(|rest| rest.starts_with(": "))
    });
    match code {
        Some(code) => ActionError::from_parts(message, Some((*code).to_owned()), None),
        None => ActionError::from(message),
    }
}

pub fn server_transfer_retire(ctx: &Context, params: &Value) -> Result<Value, String> {
    orbit_agent_database::server_transfer_retire(&settings(ctx), params, |slug| {
        set_lan(ctx, slug, None).map(drop)
    })
}

pub fn server_transfer_restore(ctx: &Context, params: &Value) -> Result<Value, String> {
    orbit_agent_database::server_transfer_restore(
        &settings(ctx),
        params,
        || access::bridge_gateway(&ctx.roles),
        |slug, listener| set_lan(ctx, slug, listener),
    )
}

/// Reads object `transfer` through the Hub's object relay into the new private file `file`, at most
/// [`orbit_proto::database_limits::SERVER_TRANSFER_BYTES`], and answers its SHA-256 and size.
async fn receive(uplink: &Uplink, transfer: &str, file: &Path) -> Result<(String, u64), String> {
    let mut object = pin!(uplink.object(transfer));
    let mut out = orbit_agent_database::server::private_file(file)
        .map_err(|e| format!("create {}: {e}", file.display()))?;
    let mut hash = Sha256::new();
    let mut bytes = 0u64;
    while let Some(chunk) = object.next().await {
        let chunk = chunk.map_err(|e| format!("database.server_transfer_receive_failed: {e}"))?;
        bytes += chunk.len() as u64;
        if bytes > orbit_proto::database_limits::SERVER_TRANSFER_BYTES {
            return Err(
                "database.server_transfer_archive_mismatch: the archive is longer than sent".into(),
            );
        }
        hash.update(&chunk);
        out.write_all(&chunk)
            .map_err(|e| format!("write the volume archive: {e}"))?;
    }
    out.sync_all()
        .map_err(|e| format!("write the volume archive: {e}"))?;
    let digest: String = hash.finalize().iter().map(|b| format!("{b:02x}")).collect();
    Ok((digest, bytes))
}

pub fn import(ctx: &Context, params: &Value) -> Result<Value, String> {
    let download = ctx.lane.as_ref().map(|lane| {
        let lane = Arc::clone(lane);
        let download: Download = Arc::new(move |name, dump, sink| {
            lane.stream(name, dump, orbit_proto::database_limits::IMPORT_LOAD, sink)
        });
        download
    });
    orbit_agent_database::import::import(
        &ImportNode {
            download,
            relay: ctx.link.as_ref().map(|link| {
                let uplink = link.uplink.clone();
                let read: ReadObject = Arc::new(move |name| uplink.object(name).boxed());
                (read, link.runtime.clone())
            }),
            postgres_port: ctx.roles.postgres_port,
        },
        params,
    )
}

#[cfg(test)]
mod transfer_import_error_tests {
    use super::transfer_import_error;

    #[test]
    fn a_known_refusal_keeps_its_code_and_message() {
        for code in [
            "database.server_transfer_destination_exists",
            "database.server_transfer_archive_mismatch",
        ] {
            let message =
                format!("{code}: the node already holds orbit-db-main or orbit-main-data");
            let error = transfer_import_error(message.clone());
            assert_eq!(error.code(), code);
            assert_eq!(error.message(), message);
        }
    }

    #[test]
    fn any_other_failure_stays_operation_failed() {
        for message in [
            "database.server_transfer_receive_failed: the download exceeded its deadline",
            "database.server_transfer_destination_existsx: not the code",
            "docker: volume create failed",
        ] {
            assert_eq!(
                transfer_import_error(message.to_owned()).code(),
                orbit_proto::ACTION_FAILED
            );
        }
    }
}

#[cfg(test)]
mod object_tests {
    use super::*;
    use crate::test_bus::Line;

    /// Over the message bus a volume archive comes chunk by chunk, whole and in order. One that is not there, and a Hub that
    /// stops answering halfway, fail as such.
    #[tokio::test]
    async fn an_object_is_received_over_the_bus_chunk_by_chunk() {
        let mut line = Line::start().await;
        let chunks: Vec<Vec<u8>> = (0..9u8).map(|at| vec![at; 700_000]).collect();
        line.keeps("transfer-0001", chunks.clone()).await;
        let dir = tempfile::tempdir().unwrap();
        let (uplink, file) = (line.uplink(), dir.path().join("archive"));
        let (digest, bytes) = receive(&uplink, "transfer-0001", &file).await.unwrap();
        let whole = chunks.concat();
        assert!(std::fs::read(&file).unwrap() == whole);
        assert_eq!(bytes, whole.len() as u64);
        assert_eq!(digest, format!("{:x}", Sha256::digest(&whole)));

        let missing = receive(&uplink, "transfer-0002", &file.with_extension("2")).await;
        assert_eq!(
            missing.unwrap_err(),
            "database.server_transfer_receive_failed: the object is not in the node's in-bucket"
        );
        line.silence();
        let failed = receive(&uplink, "transfer-0001", &file.with_extension("3")).await;
        let failed = failed.unwrap_err();
        assert!(failed.contains("the object relay failed: bus."), "{failed}");
    }

    /// The import's dump comes the same way.
    #[tokio::test]
    async fn a_dump_is_read_over_the_bus_for_an_import() {
        use futures::TryStreamExt as _;

        let mut line = Line::start().await;
        line.keeps("dump-0001", vec![b"create ".to_vec(), b"table".to_vec()])
            .await;
        let uplink = line.uplink();
        let read: ReadObject = Arc::new(move |name| uplink.object(name).boxed());
        let dump: Vec<_> = read("dump-0001").try_collect().await.unwrap();
        assert_eq!(dump.concat(), b"create table");
        let missing: Result<Vec<_>, _> = read("dump-0002").try_collect().await;
        assert_eq!(missing, Err(orbit_proto::object::ReadError::Missing));
    }
}
