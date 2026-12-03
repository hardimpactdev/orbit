//! Immutable input for the existing native Analytics workflows.
use std::collections::{BTreeMap, BTreeSet};

use laravel::db::AnyTransaction;
use serde_json::{Value, json};

use crate::{
    activity_http::Answer, firewall_swamp, route_engine::invalid,
    route_publication::certificates::RouteLeaf,
};

const CERTIFICATES: &str = "/etc/caddy/orbit-certificates";

pub struct DnsChange {
    pub node: i64,
    pub before: Value,
    pub after: Value,
}

pub enum Action {
    Enable {
        base_url: String,
        probes: Vec<Value>,
    },
    #[cfg(test)]
    Disable,
}

pub struct Publication {
    pub caddy: Vec<Value>,
    pub cleanup: Vec<Value>,
    pub leaves: Vec<RouteLeaf>,
    pub dns: Vec<DnsChange>,
    pub root_certificate: String,
}

impl Publication {
    pub async fn native_input(
        self,
        tx: &mut AnyTransaction<'_>,
        action: Action,
        site: Value,
    ) -> laravel::Result<Result<Value, Answer>> {
        let caddy_nodes = node_ids(&self.caddy)?;
        let cleanup_nodes = node_ids(&self.cleanup)?;
        let trust: BTreeSet<_> = self
            .leaves
            .iter()
            .map(|leaf| leaf.placement.node_id)
            .collect();
        let site_nodes: BTreeSet<_> = caddy_nodes.union(&trust).copied().collect();
        let retire_nodes: BTreeSet<_> = site_nodes.union(&cleanup_nodes).copied().collect();
        let mut nodes = BTreeMap::new();
        let dns = changed_dns(self.dns)?;
        let dns_nodes = node_ids(&dns)?;
        for node in retire_nodes.union(&dns_nodes).copied() {
            let ssh = match firewall_swamp::ssh_input(tx, node).await? {
                Ok(ssh) => ssh,
                Err(answer) => return Ok(Err(answer)),
            };
            nodes.insert(node, native_connection(&ssh));
        }
        let leaves: Vec<_> = self.leaves.iter().map(native_leaf).collect();
        let indexes: Vec<_> = (0..leaves.len()).collect();
        let root = if leaves.is_empty() {
            String::new()
        } else {
            self.root_certificate
        };
        let common =
            json!({"nodes":nodes,"root_certificate":root,"leaves":leaves,"leaf_indexes":indexes});
        let mut retire = common.clone();
        let phase = retire.as_object_mut().expect("native phase is an object");
        for name in [
            "acl",
            "links",
            "php_files",
            "php_tests",
            "php_reloads",
            "url_lines",
            "env_files",
            "lan",
        ] {
            phase.insert(name.to_owned(), json!([]));
        }
        phase.insert("caddy".to_owned(), json!(self.caddy));
        phase.insert("trust".to_owned(), json!(trust));
        phase.insert("site_nodes".to_owned(), json!(site_nodes));

        let mut result = common;
        result["site"] = site;
        result["retire"] = retire;
        result["retire_nodes"] = json!(retire_nodes);
        result["cleanup"] = json!(self.cleanup);
        result["dns"] = json!(dns);
        result["lan_absent"] = json!([]);
        match action {
            Action::Enable { base_url, probes } => {
                result["base_url"] = json!(base_url);
                result["probes"] = json!(probes);
            }
            #[cfg(test)]
            Action::Disable => {
                result["check_nodes"] = json!(retire_nodes);
                result["lan_remove"] = json!([]);
                result["ingress_close"] = json!([]);
            }
        }
        Ok(Ok(result))
    }
}

fn node_ids(rows: &[Value]) -> laravel::Result<BTreeSet<i64>> {
    rows.iter()
        .map(|row| {
            row["node_id"]
                .as_i64()
                .filter(|node| *node > 0)
                .ok_or_else(|| invalid("analytics.tracking_changed"))
        })
        .collect()
}

fn changed_dns(changes: Vec<DnsChange>) -> laravel::Result<Vec<Value>> {
    changes
        .into_iter()
        .filter(|row| row.after.is_object() && row.before != row.after)
        .map(|row| {
            let records = row.after["records"]
                .as_str()
                .ok_or_else(|| invalid("analytics.tracking_changed"))?;
            let catalog = row.after["catalog"]
                .as_str()
                .ok_or_else(|| invalid("analytics.tracking_changed"))?;
            Ok(json!({"node_id":row.node,"records":records,"catalog":catalog}))
        })
        .collect()
}

fn native_connection(ssh: &Value) -> Value {
    let target = &ssh["target"];
    json!({
        "host": target["host"], "user": target["user"], "port": target["port"],
        "identity_file": ssh["identity_file"], "host_keys": target["host_keys"], "account": target["user"]
    })
}

fn native_leaf(leaf: &RouteLeaf) -> Value {
    let scope = &leaf.placement.scope;
    let version = &leaf.version;
    json!({
        "node_id":leaf.placement.node_id,"user":leaf.placement.user,
        "scope":scope,"domain":leaf.domain,"root_hash":leaf.root_hash,
        "directory":format!("{CERTIFICATES}/{scope}/versions/{version}"),
        "current":format!("{CERTIFICATES}/{scope}/current"),
        "target":format!("versions/{version}"),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::route_publication::certificates::RouteCertificateScope;

    #[test]
    fn native_leaf_and_dns_inputs_keep_workflow_fields_and_exclude_unchanged_dns()
    -> laravel::Result<()> {
        let leaf = RouteLeaf {
            placement: RouteCertificateScope {
                node_id: 7,
                user: "orbit".to_owned(),
                scope: "route-42-router".to_owned(),
                agent_sha256: "a".repeat(64),
            },
            domain: "stats.example.test".to_owned(),
            version: "abc".to_owned(),
            root_hash: "b".repeat(64),
        };
        let value = native_leaf(&leaf);
        assert_eq!(
            value["directory"],
            "/etc/caddy/orbit-certificates/route-42-router/versions/abc"
        );
        assert_eq!(
            value["current"],
            "/etc/caddy/orbit-certificates/route-42-router/current"
        );
        assert_eq!(value["target"], "versions/abc");
        assert!(value["agent_sha256"].is_null());
        let before = json!({"records":"old","catalog":"{}\n"});
        let after = json!({"records":"new","catalog":"{}\n","digest":"unused"});
        let dns = changed_dns(vec![
            DnsChange {
                node: 1,
                before: before.clone(),
                after: before.clone(),
            },
            DnsChange {
                node: 2,
                before,
                after,
            },
        ])?;
        assert_eq!(dns, [json!({"node_id":2,"records":"new","catalog":"{}\n"})]);
        Ok(())
    }
    #[tokio::test]
    async fn native_enable_and_disable_use_their_workflow_shapes() -> laravel::Result<()> {
        let file = tempfile::NamedTempFile::new()?;
        let url = format!("sqlite://{}", file.path().display());
        let application = laravel::Application::configure()
            .with_config(move |config, _| {
                config.database.add_connection(
                    "gateway",
                    laravel::config::database::ConnectionConfig::new(url),
                );
            })
            .create();
        application.scope(async || {
            let db = crate::activity_http::gateway_db()?;
            let mut tx = db.begin().await?;
            let publication = || Publication {
                caddy: Vec::new(), cleanup: Vec::new(), leaves: Vec::new(), dns: Vec::new(),
                root_certificate: "unused when no leaves".to_owned(),
            };
            let enable = publication().native_input(
                &mut tx,
                Action::Enable { base_url: "https://analytics.orbit".to_owned(), probes: Vec::new() },
                json!({"domain":"app.example.test","goals":[],"timezone":"Europe/Amsterdam"}),
            ).await?.expect("native enable input");
            assert_eq!(enable["base_url"], "https://analytics.orbit");
            assert_eq!(enable["probes"], json!([]));
            assert_eq!(enable["retire"]["nodes"], json!({}));
            assert_eq!(enable["retire"]["site_nodes"], json!([]));
            assert_eq!(enable["root_certificate"], "");
            let disable = publication().native_input(&mut tx, Action::Disable, Value::Null)
                .await?.expect("native disable input");
            assert_eq!(disable["check_nodes"], json!([]));
            assert_eq!(disable["lan_remove"], json!([]));
            assert_eq!(disable["ingress_close"], json!([]));
            assert!(disable["base_url"].is_null());
            Ok(())
        }).await
    }
}
