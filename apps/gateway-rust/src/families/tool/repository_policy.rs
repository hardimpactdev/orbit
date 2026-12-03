//! Shared repository identity rules for Tool and repository admission.
use std::collections::BTreeSet;

use serde_json::Value;

pub(super) fn same_definition(first: Option<&Value>, second: Option<&Value>) -> bool {
    // JSON object equality ignores insertion order. Arrays retain policy order.
    first.unwrap_or(&Value::Null) == second.unwrap_or(&Value::Null)
}

pub(super) fn shares_source(definition: &Value, other: &Value) -> bool {
    if definition["name"] == other["name"] {
        return false;
    }

    let urls = sources(definition);
    let other_urls = sources(other);
    let suites = strings(&definition["suites"]).collect::<BTreeSet<_>>();
    !urls.is_disjoint(&other_urls) && strings(&other["suites"]).any(|suite| suites.contains(suite))
}

fn sources(value: &Value) -> BTreeSet<&str> {
    strings(&value["uris"])
        .map(|uri| uri.trim_end_matches('/'))
        .collect()
}

fn strings(value: &Value) -> impl Iterator<Item = &str> {
    value
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn compares_catalog_values_with_ordered_lists() {
        let first = json!({"suites":["stable","testing"],"uris":["https://apt.example.test"]});
        let reordered_keys =
            json!({"uris":["https://apt.example.test"],"suites":["stable","testing"]});
        assert!(same_definition(Some(&first), Some(&reordered_keys)));
        let reordered_suites =
            json!({"suites":["testing","stable"],"uris":["https://apt.example.test"]});
        assert!(!same_definition(Some(&first), Some(&reordered_suites)));
        assert!(!same_definition(Some(&first), None));
    }

    #[test]
    fn source_conflicts_ignore_trailing_slashes_but_require_a_shared_suite() {
        let alpha =
            json!({"name":"alpha","uris":["https://apt.example.test/"],"suites":["stable"]});
        let beta = json!({"name":"beta","uris":["https://mirror.example.test","https://apt.example.test"],"suites":["testing","stable"]});
        assert!(shares_source(&alpha, &beta));
        assert!(!shares_source(&alpha, &alpha));
        let staging =
            json!({"name":"staging","uris":["https://apt.example.test"],"suites":["testing"]});
        assert!(!shares_source(&alpha, &staging));
    }
}
