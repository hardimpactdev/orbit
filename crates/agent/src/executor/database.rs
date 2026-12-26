//! Connects database actions to the node's bridge, firewall policy and bulk lane.

use std::net::Ipv4Addr;

use orbit_agent_database::import::{Download, ImportNode};
use orbit_agent_database::{LanListener, Settings};
use orbit_bulk::staging::Stored;
use orbit_bulk::{Error, code};
use orbit_firewall::policy::LanDatabase;
use orbit_proto::ActionError;
use serde_json::Value;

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

/// `database_server.transfer_export`: the archive is staged as artifact `transfer` for the destination.
pub fn server_transfer_export(ctx: &Context, params: &Value) -> Result<Value, String> {
    let lane = super::bulk::lane(ctx)?;
    let transfer = params["transfer"].as_str().unwrap_or_default();
    orbit_agent_database::server_transfer_export(&settings(ctx), params, |archive| {
        lane.stage(
            transfer,
            orbit_proto::database_limits::SERVER_TRANSFER_BYTES,
            |file| archive(file).map_err(Error::Local),
        )
        .map_err(|e| match e {
            Error::Local(message) => message,
            e if e.code() == Some(code::TOO_LARGE) => {
                format!("database.server_transfer_too_large: {e}")
            }
            e => e.to_string(),
        })
    })
}

/// `database_server.transfer_import`: the archive comes from the source with the Gateway's `ticket`.
pub fn server_transfer_import(ctx: &Context, params: &Value) -> Result<Value, String> {
    let lane = super::bulk::lane(ctx)?;
    let text = |name: &str| params[name].as_str().unwrap_or_default().to_owned();
    let expected = Stored {
        sha256: text("sha256"),
        bytes: params["bytes"].as_u64().unwrap_or_default(),
    };
    let imported = orbit_agent_database::server_transfer_import(
        &settings(ctx),
        params,
        || {
            lane.receive(
                &text("ticket"),
                &expected,
                orbit_proto::database_limits::SERVER_TRANSFER,
            )
            .map(|file| (file, expected.clone()))
            .map_err(|e| match e.code() {
                Some(code::DIGEST_MISMATCH | code::WRONG_ARTIFACT) => {
                    format!("database.server_transfer_archive_mismatch: {e}")
                }
                _ => format!("database.server_transfer_receive_failed: {e}"),
            })
        },
        || access::bridge_gateway(&ctx.roles),
        |slug, listener| set_lan(ctx, slug, listener),
    );
    lane.discard(&text("transfer"));
    imported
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

pub fn import(ctx: &Context, params: &Value) -> Result<Value, String> {
    let download = ctx.lane.as_ref().map(|lane| {
        let lane = std::sync::Arc::clone(lane);
        let download: Download = std::sync::Arc::new(move |name, dump, sink| {
            lane.stream(name, dump, orbit_proto::database_limits::IMPORT_LOAD, sink)
                .map_err(|e| e.to_string())
        });
        download
    });
    let node = ImportNode {
        download,
        postgres_port: ctx.roles.postgres_port,
    };
    orbit_agent_database::import::import(&node, params)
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
