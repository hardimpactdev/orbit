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

/// The repository format shared by the standalone add and inline Tool requests.
pub(super) fn valid_definition(value: &Value) -> bool {
    const FIELDS: [&str; 5] = [
        "uris",
        "suites",
        "components",
        "architectures",
        "signing_key",
    ];
    let Some(fields) = value.as_object() else {
        return false;
    };
    if fields.keys().any(|key| !FIELDS.contains(&key.as_str())) {
        return false;
    }
    let segment = |text: &str| {
        text.len() <= 128
            && text
                .as_bytes()
                .first()
                .is_some_and(u8::is_ascii_alphanumeric)
            && text
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || b"._-".contains(&byte))
    };
    let architecture = |text: &str| {
        text.len() <= 32
            && text
                .as_bytes()
                .first()
                .is_some_and(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit())
            && text
                .bytes()
                .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'-')
    };
    let signing = &value["signing_key"];
    valid_list(&value["uris"], valid_url)
        && valid_list(&value["suites"], segment)
        && valid_list(&value["components"], segment)
        && (!fields.contains_key("architectures")
            || valid_list(&value["architectures"], architecture))
        && signing.as_object().is_some_and(|fields| fields.len() == 2)
        && signing["url"].as_str().is_some_and(valid_url)
        && signing["fingerprint"].as_str().is_some_and(|fingerprint| {
            matches!(fingerprint.len(), 40 | 64)
                && fingerprint
                    .bytes()
                    .all(|byte| matches!(byte, b'A'..=b'F' | b'0'..=b'9'))
        })
}

fn valid_list(value: &Value, accepts: impl Fn(&str) -> bool) -> bool {
    let Some(items) = value
        .as_array()
        .filter(|items| (1..=16).contains(&items.len()))
    else {
        return false;
    };
    let mut seen = BTreeSet::new();
    items.iter().all(|value| {
        value
            .as_str()
            .is_some_and(|text| accepts(text) && seen.insert(text))
    })
}

fn valid_url(value: &str) -> bool {
    let Some(rest) = value.strip_prefix("https://") else {
        return false;
    };
    let host = rest.split('/').next().unwrap_or_default();
    value.len() <= 2048
        && !value.contains(['?', '#'])
        && !value.chars().any(char::is_whitespace)
        && !host.contains('@')
        && reqwest::Url::parse(value).is_ok_and(|url| url.has_host())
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
    fn checks_https_repository_urls_ordered_lists_and_explicit_key_identity() {
        let good = json!({
            "uris": ["https://apt.example.test/debian"], "suites": ["stable"],
            "components": ["main"], "architectures": ["amd64"],
            "signing_key": {"url":"https://apt.example.test/key", "fingerprint":"A".repeat(40)},
        });
        assert!(valid_definition(&good));
        for uri in [
            "http://apt.example.test",
            "https://identity@apt.example.test/debian",
            "https://apt.example.test/debian?variant=1",
        ] {
            let mut candidate = good.clone();
            candidate["uris"] = json!([uri]);
            assert!(!valid_definition(&candidate));
        }
        let mut candidate = good.clone();
        candidate["components"] = json!(["main", "main"]);
        assert!(!valid_definition(&candidate));
    }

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
