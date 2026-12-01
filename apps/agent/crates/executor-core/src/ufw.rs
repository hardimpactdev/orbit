//! The typed input of `ufw.ensure_rule` (ADR 0271): the one definition that the Gateway encodes into an order and the firewall
//! family reads back from it.

use serde::{Deserialize, Serialize};

/// One rule as the Gateway intends it. Unknown fields refuse. The fields serialize in the order the Gateway has always sent
/// them; an optional field that is left out stays out.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct RuleInput {
    /// `allow` or `deny`.
    pub action: String,
    /// One port or a range `first:last`.
    pub port: String,
    /// `tcp`, `udp` or `any`.
    pub protocol: String,
    /// `any`, an address or a CIDR, IPv4 or IPv6.
    pub source: String,
    /// `orbit` or `orbit <text>`; with the tuple fields, the exact comment that owns the rule's lines.
    pub comment: String,
    /// `present` or `absent`.
    pub ensure: String,
    /// An absent rule keeps its lines: the Node still needs them for another reason.
    #[serde(default)]
    pub retain: bool,
    /// A `ufw route` rule. This and the fields below go with an exact comment only; each may be left out, which keeps the
    /// positional forms of six and seven values, but never `null`.
    #[serde(default, deserialize_with = "given", skip_serializing_if = "Option::is_none")]
    pub route: Option<bool>,
    /// `in on <interface>`.
    #[serde(default, deserialize_with = "given", skip_serializing_if = "Option::is_none")]
    pub interface_in: Option<String>,
    /// `out on <interface>`, on a route rule with `interface_in`.
    #[serde(default, deserialize_with = "given", skip_serializing_if = "Option::is_none")]
    pub interface_out: Option<String>,
    /// `any` or one address; `any` when it is left out.
    #[serde(default, deserialize_with = "given", skip_serializing_if = "Option::is_none")]
    pub destination: Option<String>,
}

/// An optional field's value when it is given: an explicit `null` is refused, not read as left out.
fn given<'de, D: serde::Deserializer<'de>, T: Deserialize<'de>>(deserializer: D) -> Result<Option<T>, D::Error> {
    T::deserialize(deserializer).map(Some)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_rule_encodes_as_the_gateway_sends_it_and_reads_back() {
        let rule = RuleInput {
            action: "allow".to_owned(),
            port: "443".to_owned(),
            protocol: "tcp".to_owned(),
            source: "192.0.2.1".to_owned(),
            comment: "orbit".to_owned(),
            ensure: "present".to_owned(),
            retain: false,
            route: None,
            interface_in: None,
            interface_out: None,
            destination: None,
        };
        let text = serde_json::to_string(&rule).expect("encodes");
        let fixture = include_str!("../../../contract/fixtures/ufw-ensure-rule-input.json");
        let fixture: serde_json::Value = serde_json::from_str(fixture).expect("fixture");
        assert_eq!(serde_json::from_str::<serde_json::Value>(&text).expect("json"), fixture["input"]);
        assert_eq!(
            text,
            r#"{"action":"allow","port":"443","protocol":"tcp","source":"192.0.2.1","comment":"orbit","ensure":"present","retain":false}"#
        );
        assert_eq!(serde_json::from_str::<RuleInput>(&text).expect("reads"), rule);
        assert!(serde_json::from_str::<RuleInput>(&text.replace('}', r#","route":null}"#)).is_err());
    }
}
