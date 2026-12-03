//! Listener inputs read from the same writer transaction as the proposed publication.
use std::net::Ipv4Addr;

use laravel::db::AnyTransaction;

use super::CaddyNode;

#[derive(laravel::db::FromRow)]
struct StoredNode {
    wireguard_ip: Option<String>,
    lan_ip: Option<String>,
    instance_bridge: Option<String>,
    ingress: i64,
    expects_caddy: i64,
}

pub(crate) struct StoredCaddyNode {
    wireguard: Option<Ipv4Addr>,
    lan: Option<Ipv4Addr>,
    bridge: Option<Ipv4Addr>,
    vpn_subnet: String,
    ingress: bool,
    expects_caddy: bool,
}

impl StoredCaddyNode {
    pub(crate) async fn capture(tx: &mut AnyTransaction<'_>, id: i64) -> laravel::Result<Self> {
        let node = tx.query(
            "select n.wireguard_ip,n.lan_ip,n.instance_bridge,
               exists(select 1 from node_roles r where r.node_id = n.id and r.role = 'ingress'
                 and (r.status in ('active','provisioning') or
                     (r.status = 'failed' and substr(r.failed_step,1,9) = 'converge:'))) as ingress,
               exists(select 1 from node_roles r where r.node_id = n.id
                 and r.status in ('active','provisioning')
                 and r.role in ('gateway','router','ingress','app-dev','app-prod','websocket','analytics','swamp')) as expects_caddy
             from nodes n where n.id = ?",
        ).bind(id).select_one_as::<StoredNode>().await?
            .ok_or_else(|| laravel::abort_with(404, "Resource not found."))?;
        let vpn_subnet = tx
            .query(
                "select value from settings where scope_type = 'gateway' and scope_id = 0
               and key = 'vpn.subnet' and is_secret = 0",
            )
            .scalar::<String>()
            .await?
            .unwrap_or_else(|| "10.44.0.0/24".into());
        let bridge = node
            .instance_bridge
            .as_deref()
            .map(crate::firewall_desired::bridge_gateway)
            .transpose()
            .map_err(crate::engine::fail)?;
        Ok(Self {
            wireguard: node.wireguard_ip.and_then(|address| address.parse().ok()),
            lan: node.lan_ip.and_then(|address| address.parse().ok()),
            bridge,
            vpn_subnet,
            ingress: node.ingress == 1,
            expects_caddy: node.expects_caddy == 1,
        })
    }

    pub(crate) fn listeners(&self) -> CaddyNode<'_> {
        CaddyNode {
            wireguard: self.wireguard,
            lan: self.lan,
            bridge: self.bridge,
            vpn_subnet: &self.vpn_subnet,
            ingress: self.ingress,
            expects_caddy: self.expects_caddy,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use laravel::{
        config::database::{ConnectionConfig, Database},
        db::DatabaseManager,
    };

    #[tokio::test]
    async fn stored_listeners_follow_roles_and_the_managed_bridge() -> laravel::Result<()> {
        let db = DatabaseManager::new(&Database::default(), ".")
            .connect(ConnectionConfig::new("sqlite::memory:"))?;
        let mut tx = db.begin().await?;
        tx.query("create table nodes (id integer primary key, wireguard_ip text, lan_ip text, instance_bridge text)").statement().await?;
        tx.query(
            "create table node_roles (node_id integer, role text, status text, failed_step text)",
        )
        .statement()
        .await?;
        tx.query("create table settings (scope_type text, scope_id integer, key text, value text, is_secret integer)").statement().await?;
        tx.query("insert into nodes values (1,'10.44.0.8','192.0.2.6','10.253.8.0/24')")
            .statement()
            .await?;
        tx.query("insert into node_roles values (1,'ingress','failed','converge:reload')")
            .statement()
            .await?;

        let before = StoredCaddyNode::capture(&mut tx, 1).await?;
        let listeners = before.listeners();
        assert_eq!(listeners.wireguard, Some(Ipv4Addr::new(10, 44, 0, 8)));
        assert_eq!(listeners.lan, Some(Ipv4Addr::new(192, 0, 2, 6)));
        assert_eq!(listeners.bridge, Some(Ipv4Addr::new(10, 253, 8, 1)));
        assert_eq!(listeners.vpn_subnet, "10.44.0.0/24");
        assert!(listeners.ingress);
        assert!(!listeners.expects_caddy);

        tx.query("update node_roles set status = 'removing'")
            .statement()
            .await?;
        tx.query("insert into node_roles values (1,'router','provisioning',null)")
            .statement()
            .await?;
        tx.query("insert into settings values ('gateway',0,'vpn.subnet','10.44.0.0/20',0)")
            .statement()
            .await?;
        let after = StoredCaddyNode::capture(&mut tx, 1).await?;
        let listeners = after.listeners();
        assert!(!listeners.ingress);
        assert!(listeners.expects_caddy);
        assert_eq!(listeners.vpn_subnet, "10.44.0.0/20");
        Ok(())
    }
}
