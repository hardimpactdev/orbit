//! Who a client of the bus is.

use serde::{Deserialize, Serialize};

use crate::directory::Generation;

/// The domain of every name that proves a principal. `.invalid` never resolves (RFC 2606).
const DOMAIN: &str = "bus.orbit.invalid";
/// The longest id of a node, bus or user. Its hexadecimal still fits a DNS name.
const MAX_ID: usize = 100;

/// One identity on the bus.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub enum Principal {
    /// The Hub. It proves itself with a certificate and may do everything.
    Hub,
    /// A node, by its id. It proves itself with a certificate.
    Node(String),
    /// A bus server, by its id. It proves itself with a certificate.
    Bus(String),
    /// A person's app, by the user's id. It proves itself with a ticket the Hub signed.
    ConnUser(String),
}

/// The DNS name that carries `generation` in a certificate, next to its principal's.
#[must_use]
pub fn generation_name(generation: &Generation) -> String {
    format!(
        "{:032x}.generation.{DOMAIN}",
        u128::from_be_bytes(*generation)
    )
}

/// The generation the DNS name `name` carries.
#[must_use]
pub fn generation_of_name(name: &str) -> Option<Generation> {
    let digits = name.strip_suffix(DOMAIN)?.strip_suffix(".generation.")?;
    let generation = u128::from_str_radix(digits, 16).ok()?.to_be_bytes();
    (generation_name(&generation) == name).then_some(generation)
}

impl std::fmt::Display for Principal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Hub => f.write_str("hub"),
            Self::Node(id) => write!(f, "node:{id}"),
            Self::Bus(id) => write!(f, "bus:{id}"),
            Self::ConnUser(id) => write!(f, "user:{id}"),
        }
    }
}

impl Principal {
    /// Whether the id can name somebody: 1 to 100 bytes.
    #[must_use]
    pub fn is_valid(&self) -> bool {
        match self {
            Self::Hub => true,
            Self::Node(id) | Self::Bus(id) | Self::ConnUser(id) => (1..=MAX_ID).contains(&id.len()),
        }
    }

    /// The DNS name in the principal's certificate; none for a user, who has a ticket. An id may hold characters a DNS
    /// label may not, and DNS names compare without case, so the name holds the id's hexadecimal in labels of 62.
    #[must_use]
    pub fn certificate_name(&self) -> Option<String> {
        if !self.is_valid() {
            return None;
        }
        let (id, kind) = match self {
            Self::Hub => return Some(format!("hub.{DOMAIN}")),
            Self::Node(id) => (id, "node"),
            Self::Bus(id) => (id, "server"),
            Self::ConnUser(_) => return None,
        };
        let mut name = String::new();
        for (index, byte) in id.bytes().enumerate() {
            if index > 0 && index % 31 == 0 {
                name.push('.');
            }
            name.push_str(&format!("{byte:02x}"));
        }
        Some(format!("{name}.{kind}.{DOMAIN}"))
    }

    /// The principal a certificate's DNS name proves; none for every other name.
    #[must_use]
    pub fn from_certificate_name(name: &str) -> Option<Self> {
        let rest = name.strip_suffix(DOMAIN)?.strip_suffix('.')?;
        if rest == "hub" {
            return Some(Self::Hub);
        }
        let (id, kind) = rest.rsplit_once('.')?;
        let digits: Vec<u8> = id.bytes().filter(|byte| *byte != b'.').collect();
        let id = digits
            .chunks(2)
            .map(|pair| u8::from_str_radix(std::str::from_utf8(pair).ok()?, 16).ok())
            .collect::<Option<Vec<u8>>>()?;
        let id = String::from_utf8(id).ok()?;
        let found = match kind {
            "node" => Self::Node(id),
            "server" => Self::Bus(id),
            _ => return None,
        };
        // One principal has one name: no other spelling of it proves anything.
        (found.certificate_name().as_deref() == Some(name)).then_some(found)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_certificate_name_names_one_principal() {
        for principal in [
            Principal::Hub,
            Principal::Node("hub".into()),
            Principal::Node("Web_1 ü".into()),
            Principal::Bus("hub".into()),
            Principal::Node("n".repeat(MAX_ID)),
        ] {
            let name = principal.certificate_name().unwrap();
            assert!(name.len() <= 253 && name.split('.').all(|label| label.len() <= 63));
            assert_eq!(Principal::from_certificate_name(&name), Some(principal));
        }
        for unnamed in [
            Principal::ConnUser("1".into()),
            Principal::Node(String::new()),
            Principal::Node("n".repeat(MAX_ID + 1)),
        ] {
            assert_eq!(unnamed.certificate_name(), None);
        }
        let name = generation_name(&[0xab; 16]);
        assert_eq!(generation_of_name(&name), Some([0xab; 16]));
        assert_eq!(Principal::from_certificate_name(&name), None);
        assert_eq!(generation_of_name(&name.to_uppercase()), None);
        for name in [
            "hub.bulk.orbit.invalid",
            "6D.node.bus.orbit.invalid",
            "6.d.node.bus.orbit.invalid",
            "node.bus.orbit.invalid",
            "zz.node.bus.orbit.invalid",
            "6d.user.bus.orbit.invalid",
        ] {
            assert_eq!(Principal::from_certificate_name(name), None, "{name}");
        }
    }
}
