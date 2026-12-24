use crate::api::{ApiError, ApiResult};

const RESERVED_PLATFORM_LABELS: [&str; 4] = ["gateway", "hub", "mailpit", "reverb"];

/// A single lowercase DNS label: 1 to 63 ASCII lowercase letters, digits or inner hyphens.
pub fn valid_dns_label(label: &str) -> bool {
    (1..=63).contains(&label.len())
        && label
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
        && !label.starts_with('-')
        && !label.ends_with('-')
}

/// Egress accepts a lowercase DNS host or a leading wildcard. URL host parsing
/// recognizes numeric IPv4 spellings such as `127.0.0.0x1` without resolving DNS.
pub fn valid_egress_domain(entry: &str) -> bool {
    let host = entry.strip_prefix("*.").unwrap_or(entry);
    entry.len() <= 253
        && super::project_target::canonical_external_domain(host).is_ok_and(|name| name == host)
        && matches!(url::Host::parse(host), Ok(url::Host::Domain(_)))
}

/// Normalizes a Route domain: trimmed, ASCII-lowercased, at most 253 bytes, at least two valid DNS
/// labels, and no wildcards (matching Orbit's `RouteDomain`).
pub fn normalize_domain(domain: &str) -> Option<String> {
    let d = domain.trim().to_ascii_lowercase();
    if d.is_empty() || d.len() > 253 {
        return None;
    }
    let mut labels = 0usize;
    for label in d.split('.') {
        if !valid_dns_label(label) {
            return None;
        }
        labels += 1;
    }
    (labels >= 2).then_some(d)
}

/// Whether a normalized domain is reserved by the platform or an extension under `suffix` or `.orbit`.
pub fn is_reserved_domain(domain: &str, suffix: &str) -> bool {
    let reserved = |s: &str| {
        domain
            .strip_suffix(s)
            .and_then(|prefix| prefix.strip_suffix('.'))
    };
    reserved_domain(domain, suffix)
        || [reserved(suffix), reserved("orbit")]
            .into_iter()
            .flatten()
            .any(|label| {
                RESERVED_PLATFORM_LABELS.contains(&label)
                    || crate::extensions::registry()
                        .iter()
                        .any(|extension| extension.reserved_route_labels().contains(&label))
            })
}

/// Refuses a reserved platform hostname with `409 route.domain_conflict`.
pub fn assert_domain_available(domain: &str, suffix: &str) -> ApiResult<()> {
    if is_reserved_domain(domain, suffix) {
        return Err(ApiError::conflict(
            "route.domain_conflict",
            format!("Route domain {domain} is reserved"),
        ));
    }
    Ok(())
}

pub fn domain_conflict(domain: &str) -> ApiError {
    ApiError::conflict(
        "route.domain_conflict",
        format!("another Route already serves {domain}"),
    )
}

/// Another Route holds the domain with conflicting create intent (Orbit's `route.retry_conflict`).
/// Reserves the node-specific Mailpit hostname under the private suffix.
pub(super) fn reserved_domain(domain: &str, suffix: &str) -> bool {
    let Some(rest) = domain.strip_prefix("mailpit.") else {
        return false;
    };
    rest.split_once('.')
        .is_some_and(|(node, tail)| valid_dns_label(node) && (tail == suffix || tail == "orbit"))
}

/// Roles that install Caddy, so a node with one of them can serve private Routes.
pub const CADDY_ROLES: [&str; 5] = ["app-dev", "app-prod", "websocket", "mail-dev", "ingress"];

/// The Caddy roles whose node admits web visitors from every network, which a public Route needs. `mail-dev` is not
/// one: the node's firewall opens no web port for it.
pub const PUBLIC_ROLES: [&str; 4] = ["app-dev", "app-prod", "websocket", "ingress"];

pub fn serves_routes(node: &crate::db::Node) -> bool {
    holds(node, &CADDY_ROLES)
}

pub fn serves_public_routes(node: &crate::db::Node) -> bool {
    holds(node, &PUBLIC_ROLES)
}

fn holds(node: &crate::db::Node, roles: &[&str]) -> bool {
    node.roles
        .iter()
        .any(|role| role.status == "active" && roles.contains(&role.role.as_str()))
}

#[cfg(test)]
mod tests {
    use super::{is_reserved_domain, normalize_domain};

    #[test]
    fn hub_is_reserved_directly_under_the_configured_suffix_and_orbit() {
        for domain in ["hub.orbit", "HUB.dev.test", "gateway.dev.test"] {
            let normalized = normalize_domain(domain).unwrap();
            assert!(is_reserved_domain(&normalized, "dev.test"), "{domain}");
        }
    }

    #[test]
    fn the_fleet_mailpit_hostname_is_reserved() {
        for domain in [
            "mailpit.orbit",
            "mailpit.dev.test",
            "mailpit.beast.dev.test",
        ] {
            assert!(is_reserved_domain(domain, "dev.test"), "{domain}");
        }
        for domain in ["mailpit.example.com", "my-mailpit.orbit", "a.mailpit.orbit"] {
            assert!(!is_reserved_domain(domain, "dev.test"), "{domain}");
        }
    }

    #[test]
    fn hub_reservation_requires_an_exact_label() {
        for domain in [
            "hubcap.orbit",
            "my-hub.orbit",
            "github.orbit",
            "sub.hub.orbit",
        ] {
            assert!(!is_reserved_domain(domain, "orbit"), "{domain}");
        }
    }
}
