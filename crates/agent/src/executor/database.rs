//! Connects database actions to the node's bridge and firewall policy.

use std::net::Ipv4Addr;

use orbit_agent_database::{LanListener, Settings, import::ImportNode};
use orbit_firewall::policy::LanDatabase;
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
