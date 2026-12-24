//! The fleet's Mailpit: the one node that holds `mail-dev`, and where development mail goes.

use orbit_proto::{MAILPIT_SMTP_PORT, MAILPIT_UI_PORT, MailTarget, state::NodeState};

use crate::db::{Result, routes::Route, sql};

/// The role of the node that runs the fleet's Mailpit.
pub const ROLE: &str = "mail-dev";

/// The SMTP listener of the active `mail-dev` holder. `None` while no node holds the role `active` with a WireGuard
/// address: the role turns `active` only after its install saw Mailpit answer.
pub async fn target() -> Result<Option<MailTarget>> {
    let address: Option<String> = sql(
        "SELECT nodes.wireguard_ip FROM node_roles JOIN nodes ON nodes.name = node_roles.node
         WHERE node_roles.role = ?1 AND node_roles.status = 'active' AND nodes.wireguard_ip IS NOT NULL
         ORDER BY nodes.name LIMIT 1",
    )?
    .bind(ROLE)
    .scalar()
    .await?;
    Ok(address.and_then(|address| at(&address)))
}

/// Mailpit's SMTP listener on a holder's WireGuard address.
#[must_use]
pub fn at(wireguard_ip: &str) -> Option<MailTarget> {
    Some(MailTarget {
        address: wireguard_ip.parse().ok()?,
        port: MAILPIT_SMTP_PORT,
    })
}

/// Whether the node reports that every running development container uses `mail` and its own Mailpit is gone.
#[must_use]
pub fn switched(observed: Option<&NodeState>, mail: MailTarget) -> bool {
    observed.and_then(|s| s.development_mail.as_deref()) == Some(mail.to_string().as_str())
}

/// What the fleet Mailpit's Route proxies to on the holder.
#[must_use]
pub fn ui_upstream() -> String {
    format!("http://127.0.0.1:{MAILPIT_UI_PORT}")
}

/// Whether a managed Mailpit Route is the fleet's, not a node's own from before it. A holder that is `app-dev` too has
/// both until it switched.
#[must_use]
pub fn is_fleet_route(route: &Route) -> bool {
    route.mailpit && route.upstream == Some(ui_upstream())
}
