use laravel::axum::{http::StatusCode, response::Response};
use laravel::routing::Routing;
use orbit_executor_core::action::Action;
use orbit_nats::machine::NodeCapabilities;
use serde::Deserializer as _;
use serde::de::{MapAccess, Visitor};
use serde_json::{Map, Value};

use crate::activity_http::{Answer, respond};

pub(super) mod worker;

#[cfg(test)]
pub(super) fn releases_reservation_for_test(
    intent: &serde_json::Value,
    failed: &str,
    code: &str,
) -> bool {
    worker::releases_reservation(intent, failed, code)
}

pub(super) fn register(routing: &mut Routing) {
    routing.api(|route| {
        route.post("/v1/database-connections", super::public_create::dispatch);
    });
}

pub(crate) fn object(body: &[u8], allowed: &[&str]) -> Result<Map<String, Value>, &'static str> {
    const MALFORMED: &str = "The request body must be a valid JSON object.";
    const DUPLICATE: &str = "The request body contains duplicate top-level keys.";
    const UNKNOWN: &str = "The request body contains unsupported top-level keys.";

    struct ObjectVisitor;

    impl<'de> Visitor<'de> for ObjectVisitor {
        type Value = (Map<String, Value>, bool);

        fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            formatter.write_str("a JSON object")
        }

        fn visit_map<A: MapAccess<'de>>(self, mut source: A) -> Result<Self::Value, A::Error> {
            let mut fields = Map::new();
            let mut duplicate = false;
            while let Some((key, value)) = source.next_entry()? {
                duplicate |= fields.insert(key, value).is_some();
            }
            Ok((fields, duplicate))
        }
    }

    if body.iter().all(u8::is_ascii_whitespace) {
        return Ok(Map::new());
    }
    let mut decoder = serde_json::Deserializer::from_slice(body);
    let (fields, duplicate) = decoder
        .deserialize_map(ObjectVisitor)
        .map_err(|_| MALFORMED)?;
    decoder.end().map_err(|_| MALFORMED)?;
    if duplicate {
        return Err(DUPLICATE);
    }
    if fields.keys().any(|key| !allowed.contains(&key.as_str())) {
        return Err(UNKNOWN);
    }
    Ok(fields)
}

// Match PHP MysqlNames for the database and owner collision checks.
pub(super) fn managed_name(name: &str, max: usize, escape_grant: bool) -> String {
    let extra = if escape_grant {
        name.bytes().filter(|&b| b == b'_').count()
    } else {
        0
    };
    if name.len() + extra <= max {
        return name.to_owned();
    }
    let digest = hex::encode(sha1(name.as_bytes()));
    let mut prefix = max - 9;
    if escape_grant {
        while prefix
            + 10
            + name.as_bytes()[..prefix]
                .iter()
                .filter(|&&b| b == b'_')
                .count()
            > max
        {
            prefix -= 1;
        }
    }
    format!("{}_{}", &name[..prefix], &digest[..8])
}

fn sha1(message: &[u8]) -> [u8; 20] {
    let mut h: [u32; 5] = [
        0x6745_2301,
        0xEFCD_AB89,
        0x98BA_DCFE,
        0x1032_5476,
        0xC3D2_E1F0,
    ];
    let mut data = message.to_vec();
    let bits = (message.len() as u64).wrapping_mul(8);
    data.push(0x80);
    while data.len() % 64 != 56 {
        data.push(0);
    }
    data.extend_from_slice(&bits.to_be_bytes());
    for block in data.chunks(64) {
        let mut w = [0u32; 80];
        for (i, word) in block.chunks(4).enumerate() {
            w[i] = u32::from_be_bytes([word[0], word[1], word[2], word[3]]);
        }
        for i in 16..80 {
            w[i] = (w[i - 3] ^ w[i - 8] ^ w[i - 14] ^ w[i - 16]).rotate_left(1);
        }
        let [mut a, mut b, mut c, mut d, mut e] = h;
        for (i, word) in w.iter().enumerate() {
            let (f, k) = match i {
                0..=19 => ((b & c) | (!b & d), 0x5A82_7999),
                20..=39 => (b ^ c ^ d, 0x6ED9_EBA1),
                40..=59 => ((b & c) | (b & d) | (c & d), 0x8F1B_BCDC),
                _ => (b ^ c ^ d, 0xCA62_C1D6),
            };
            let t = a
                .rotate_left(5)
                .wrapping_add(f)
                .wrapping_add(e)
                .wrapping_add(k)
                .wrapping_add(*word);
            (e, d, c, b, a) = (d, c, b.rotate_left(30), a, t);
        }
        for (slot, v) in h.iter_mut().zip([a, b, c, d, e]) {
            *slot = slot.wrapping_add(v);
        }
    }
    let mut out = [0u8; 20];
    for (chunk, v) in out.chunks_mut(4).zip(h) {
        chunk.copy_from_slice(&v.to_be_bytes());
    }
    out
}

pub(super) fn valid_slug(value: &str) -> bool {
    value.len() <= 63 && slug_format(value)
}

pub(super) fn slug_format(value: &str) -> bool {
    value.split('-').all(|part| {
        !part.is_empty()
            && part
                .bytes()
                .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit())
    })
}

pub(super) fn system_database(name: &str) -> bool {
    let name = name.to_ascii_lowercase();
    matches!(
        name.as_str(),
        "mysql" | "sys" | "performance_schema" | "information_schema" | "postgres"
    ) || name.starts_with("template")
}

pub(super) fn reserved_role(name: &str) -> bool {
    let name = name.to_ascii_lowercase();
    matches!(
        name.as_str(),
        "postgres"
            | "public"
            | "none"
            | "current_user"
            | "session_user"
            | "current_role"
            | "system_user"
    ) || name.starts_with("pg_")
}

pub(super) fn system_database_error() -> Answer {
    problem(
        StatusCode::UNPROCESSABLE_ENTITY,
        "database.system_database",
        "System databases and prefixes cannot be removed.",
    )
}

pub(super) fn outside_scope() -> Answer {
    problem(
        StatusCode::UNPROCESSABLE_ENTITY,
        "database.candidate_scope",
        "This database request is outside the Rust candidate scope.",
    )
}

pub(super) use super::server_create::reject as problem;

pub(super) fn finish(kind: &str, request: &str, result: laravel::Result<Answer>) -> Response {
    let (status, body, _) = result.unwrap_or_else(|_| {
        tracing::warn!(
            kind,
            "Database candidate admission could not read Gateway state"
        );
        problem(
            StatusCode::INTERNAL_SERVER_ERROR,
            "gateway.unhandled",
            "The gateway could not complete the request.",
        )
    });
    respond(status, request, body)
}

/// The Node cannot run this create on its executor: no recipient key, no admin credential, no reported actions, or a
/// driver without create actions (Valkey). Nothing is recorded.
pub(super) fn executor_unavailable() -> Answer {
    problem(
        StatusCode::CONFLICT,
        "database.executor_unavailable",
        "The Node cannot run this database create on its executor.",
    )
}

pub(super) fn reports_actions(report: Option<&NodeCapabilities>, required: &[Action]) -> bool {
    report.is_some_and(|report| {
        required.iter().all(|action| {
            let name = action.name();
            report.actions.iter().any(|action| action == name)
                && report.node_targets.iter().any(|target| target == name)
        })
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn refuses_ambiguous_request_objects() {
        assert!(object(br#"{"slug":"fixture"}"#, &["slug"]).is_ok());
        assert!(object(br#"{"slug":"first","slu\u0067":"second"}"#, &["slug"]).is_err());
        assert!(object(br#"{"extra":true}"#, &["slug"]).is_err());
        assert!(object(br#"[] "#, &["slug"]).is_err());
        assert!(object(br#"{}{}"#, &["slug"]).is_err());
    }

    #[test]
    fn validates_slugs() {
        assert!(valid_slug("db-42"));
        for bad in ["", "A", "two--parts", "dash-", "-dash", "a_b"] {
            assert!(!valid_slug(bad));
        }
    }

    #[test]
    fn managed_names_match_php_for_hashed_owners_and_escaped_grants() {
        assert_eq!(
            managed_name(&"a".repeat(40), 32, false),
            "aaaaaaaaaaaaaaaaaaaaaaa_a5655941"
        );
        let escaped = format!("{}a", "a_".repeat(31));
        assert_eq!(
            managed_name(&escaped, 64, true),
            format!("{}_0687b1f4", "a_".repeat(18))
        );
        assert_eq!(managed_name("short_name", 32, false), "short_name");
    }

    #[test]
    fn rejects_system_names() {
        assert!(system_database("POSTGRES"));
        assert!(system_database("template_other"));
        assert!(reserved_role("PG_other"));
        assert!(!reserved_role("project_pg_user"));
    }

    #[test]
    fn requires_node_target_capability() {
        let required = [Action::DockerContainerRead, Action::PostgresRoleEnsure];
        let actions = required
            .iter()
            .map(|action| action.name().to_owned())
            .collect();
        let mut report = NodeCapabilities {
            actions,
            node_targets: vec![Action::DockerContainerRead.name().to_owned()],
            features: vec![],
            version: "fixture".into(),
            clock_synchronized: None,
        };
        assert!(!reports_actions(None, &required));
        assert!(!reports_actions(Some(&report), &required));
        report.node_targets.clone_from(&report.actions);
        assert!(reports_actions(Some(&report), &required));
    }
}
