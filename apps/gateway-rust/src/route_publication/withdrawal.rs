//! Guarded DNS and shared PHP-pool inputs for a whole-Node Route withdrawal.

use laravel::db::AnyTransaction;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

pub struct DnsFiles<'a> {
    pub records: &'a str,
    pub catalog: &'a str,
}

pub struct RuntimeFiles<'a> {
    /// PHP versions and their rendered shared pools, in publication order.
    pub pools: &'a [(&'a str, &'a str)],
    pub dns: Option<DnsFiles<'a>>,
}

/// Capture the complete guarded Node row consumed by Instance destroy.
pub async fn capture_node(
    tx: &mut AnyTransaction<'_>,
    node_id: i64,
    node: &super::CaddyNode<'_>,
    before: (&super::caddy::Catalog<'_>, &RuntimeFiles<'_>),
    after: (&super::caddy::Catalog<'_>, &RuntimeFiles<'_>),
) -> laravel::Result<(Value, Value)> {
    let (caddy, guards) =
        super::caddy::capture_withdrawal(tx, node_id, node, before.0, after.0).await?;
    let mut withdrawal = serde_json::Map::from_iter([("caddy".into(), caddy)]);
    let mut guards = guards
        .as_object()
        .cloned()
        .expect("Caddy guards are an object");
    capture(before.1, after.1, &mut withdrawal, &mut guards)?;
    Ok((Value::Object(withdrawal), Value::Object(guards)))
}

/// Merge the runtime file changes into an existing Node withdrawal and its
/// before-state guards. The caller keeps the same rendered catalogs for Caddy.
pub fn capture(
    before: &RuntimeFiles<'_>,
    after: &RuntimeFiles<'_>,
    withdrawal: &mut serde_json::Map<String, Value>,
    guards: &mut serde_json::Map<String, Value>,
) -> laravel::Result<()> {
    let dns = match (&before.dns, &after.dns) {
        (Some(before), Some(after)) => Some(capture_dns(before, after)?),
        (None, None) => None,
        _ => return Err(crate::route_engine::invalid("route.withdrawal_failed")),
    };
    let mut changed = Vec::new();
    let mut removed = false;
    for &(version, contents) in before.pools {
        guards.insert(format!("php:{version}"), json!(contents));
        match after
            .pools
            .iter()
            .find(|(candidate, _)| *candidate == version)
        {
            Some(&(_, desired)) if desired != contents => {
                changed.push(json!({"version":version,"content":desired,"from":contents}));
            }
            None => removed = true,
            _ => {}
        }
    }
    let versions = |pools: &[(&str, &str)]| {
        pools
            .iter()
            .map(|(version, _)| *version)
            .collect::<Vec<_>>()
            .join(",")
    };
    guards.insert("php_versions".into(), json!(versions(before.pools)));
    guards.insert("php_versions_after".into(), json!(versions(after.pools)));
    if removed {
        withdrawal.insert("pool_removed".into(), json!(true));
    }
    if !changed.is_empty() {
        withdrawal.insert("pools".into(), json!(changed));
    }
    if let Some((files, dns_guards)) = dns {
        guards.extend(dns_guards);
        if let Some(files) = files {
            withdrawal.insert("dns".into(), files);
        }
    }
    Ok(())
}

fn capture_dns(
    before: &DnsFiles<'_>,
    after: &DnsFiles<'_>,
) -> laravel::Result<(Option<Value>, serde_json::Map<String, Value>)> {
    let before_catalog: Value = serde_json::from_str(before.catalog)?;
    let _: Value = serde_json::from_str(after.catalog)?;
    let mut canonical = before_catalog.clone();
    crate::route_destroy::canonical_catalog(&mut canonical);
    canonical.sort_all_objects();
    let mut swamp = before_catalog;
    swamp_maps(&mut swamp);

    let records = digest(before.records);
    let catalog = digest(&format!("{canonical}\n"));
    let files = (before.records != after.records || before.catalog != after.catalog).then(|| {
        json!({
            "records":{"from_sha256":records,"content":after.records},
            "catalog":{"from_sha256":catalog,"content":after.catalog},
        })
    });
    let guards = serde_json::Map::from_iter([
        ("records".into(), json!(records)),
        ("catalog".into(), json!(catalog)),
        ("catalog_file".into(), json!(digest(before.catalog))),
        ("catalog_swamp".into(), json!(digest(&format!("{swamp}\n")))),
    ]);
    Ok((files, guards))
}

fn swamp_maps(value: &mut Value) {
    match value {
        Value::Array(values) if values.is_empty() => *value = json!({}),
        Value::Object(object) => object.values_mut().for_each(swamp_maps),
        _ => {}
    }
}

fn digest(content: &str) -> String {
    hex::encode(Sha256::digest(content))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn matches_stock_pool_changes_and_both_dns_catalog_serializations() -> laravel::Result<()> {
        let before = RuntimeFiles {
            pools: &[("8.4", "before"), ("8.3", "removed"), ("8.5", "same")],
            dns: Some(DnsFiles {
                records: "old\n",
                catalog: "{\n  \"z\": [], \"a\": {\"nested\": []}\n}\n",
            }),
        };
        let after = RuntimeFiles {
            pools: &[("8.4", "after"), ("8.5", "same")],
            dns: Some(DnsFiles {
                records: "new\n",
                catalog: "{\"a\":{}}\n",
            }),
        };
        let mut withdrawal = serde_json::Map::new();
        let mut guards = serde_json::Map::new();
        capture(&before, &after, &mut withdrawal, &mut guards)?;
        assert_eq!(withdrawal["pool_removed"], true);
        assert_eq!(
            withdrawal["pools"],
            json!([{"version":"8.4","from":"before","content":"after"}])
        );
        assert_eq!(guards["php_versions"], "8.4,8.3,8.5");
        assert_eq!(guards["php_versions_after"], "8.4,8.5");
        assert_eq!(guards["php:8.3"], "removed");
        assert_eq!(
            guards["catalog"],
            digest("{\"a\":{\"nested\":{}},\"z\":{}}\n")
        );
        assert_eq!(
            guards["catalog_swamp"],
            digest("{\"z\":{},\"a\":{\"nested\":{}}}\n")
        );
        assert_eq!(
            guards["catalog_file"],
            digest(before.dns.as_ref().unwrap().catalog)
        );
        assert_eq!(
            withdrawal["dns"]["catalog"]["from_sha256"],
            guards["catalog"]
        );
        assert_eq!(
            withdrawal["dns"]["records"],
            json!({"from_sha256":digest("old\n"),"content":"new\n"})
        );

        withdrawal.clear();
        guards.clear();
        capture(&after, &after, &mut withdrawal, &mut guards)?;
        assert!(withdrawal.is_empty());
        assert_eq!(guards["records"], digest("new\n"));
        Ok(())
    }
}
