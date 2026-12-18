//! Connects database actions to the node's bridge, firewall policy and object store.

use std::io::Write as _;
use std::net::Ipv4Addr;
use std::path::Path;

use orbit_agent_database::{LanListener, Settings, import::ImportNode};
use orbit_firewall::policy::LanDatabase;
use orbit_proto::ActionError;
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

/// `database_server.transfer_export`: the archive goes into this node's out-bucket `bucket` (publish only), which the
/// Gateway made, as object `transfer`.
pub fn server_transfer_export(ctx: &Context, params: &Value) -> Result<Value, String> {
    let bucket = params["bucket"].as_str().unwrap_or_default();
    if bucket != orbit_proto::object::out_bucket(&ctx.subject_prefix, &ctx.node) {
        return Err("params.bucket is not this node's out-bucket".into());
    }
    let transfer = params["transfer"].as_str().unwrap_or_default();
    let nats = ctx
        .nats
        .as_ref()
        .ok_or("NATS is not available on this agent")?;
    orbit_agent_database::server_transfer_export(&settings(ctx), params, |file| {
        nats.runtime.block_on(async {
            let mut reader = tokio::fs::File::open(file)
                .await
                .map_err(|e| format!("open the volume archive: {e}"))?;
            let js = async_nats::jetstream::new(nats.client.clone());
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

/// `database_server.transfer_import`: the archive comes from this node's in-bucket through the Gateway's object relay.
pub fn server_transfer_import(ctx: &Context, params: &Value) -> Result<Value, String> {
    let nats = ctx
        .nats
        .as_ref()
        .ok_or("NATS is not available on this agent")?;
    let transfer = params["transfer"].as_str().unwrap_or_default();
    orbit_agent_database::server_transfer_import(
        &settings(ctx),
        params,
        |file| {
            nats.runtime.block_on(async {
                tokio::time::timeout(
                    orbit_proto::database_limits::SERVER_TRANSFER,
                    receive(ctx, &nats.client, transfer, file),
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

/// The node refusals of `database_server.transfer_import` the Gateway and its clients branch on: a slug the node already
/// holds, which the Gateway's rollback must leave alone, and an archive that is not the one sent.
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

/// Reads object `transfer` through the Gateway's object relay into the new private file `file`, at most
/// [`orbit_proto::database_limits::SERVER_TRANSFER_BYTES`], and answers its SHA-256 and size.
async fn receive(
    ctx: &Context,
    client: &async_nats::Client,
    transfer: &str,
    file: &Path,
) -> Result<(String, u64), String> {
    let mut object =
        orbit_proto::object::Reader::new(client.clone(), &ctx.subject_prefix, &ctx.node, transfer);
    let mut out = orbit_agent_database::server::private_file(file)
        .map_err(|e| format!("create {}: {e}", file.display()))?;
    let mut hash = Sha256::new();
    let mut bytes = 0u64;
    while let Some(chunk) = object
        .next()
        .await
        .map_err(|e| format!("database.server_transfer_receive_failed: {e}"))?
    {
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
    orbit_agent_database::import::import(
        &ImportNode {
            nats: ctx.nats.as_ref().map(|nats| (&nats.client, &nats.runtime)),
            subject_prefix: &ctx.subject_prefix,
            node: &ctx.node,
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
