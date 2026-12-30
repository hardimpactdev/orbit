//! Temporary grants: TCP from one peer to one of the node's addresses and ports, on the interface that holds the address.
//!
//! Every default-drop table holds one set of them and one rule that reads it, in legacy and strict access alike. The rule
//! comes after the operator rules, so an operator's deny still counts. A grant is one element. It comes and goes without a
//! new table ([`crate::store::Firewall::sync_grants`]), and the kernel takes it out when its time ends, with no agent
//! running.

use std::net::Ipv4Addr;
use std::num::NonZeroU16;
use std::time::Duration;

use super::{Action, Base, Family, MetaKey, Protocol, R, l4, meta, nfproto, valid_interface};
use crate::Failure;
use crate::nft::{Element, Expr, Set, SetKind, TYPE_GRANT};

/// The set's name.
pub const SET: &str = "grants";

const INTERFACE_LEN: usize = 16;
/// An interface name, two IPv4 addresses, and a port in a field of its own.
const KEY_LEN: usize = INTERFACE_LEN + 4 + 4 + 4;

/// What one grant opens, and for how long.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct Grant {
    /// The interface that holds [`Self::destination`]. None when that could not be found out this time: then the grant
    /// stays on the one the kernel has it on, and one that the kernel does not have waits.
    pub interface: Option<String>,
    /// The peer.
    pub source: Ipv4Addr,
    /// The node's own address.
    pub destination: Ipv4Addr,
    /// The TCP port.
    pub port: NonZeroU16,
    /// When it ends. None for one that stays.
    pub end: Option<End>,
}

/// A grant that the kernel holds open.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Open {
    /// The interface it is on.
    pub interface: String,
    /// The peer.
    pub source: Ipv4Addr,
    /// The node's own address.
    pub destination: Ipv4Addr,
    /// The TCP port.
    pub port: u16,
    /// The milliseconds it has left. None for one that stays.
    pub left_ms: Option<u64>,
}

/// The grants among the `elements` of a live table. One whose time is over is none. None when an element does not read as a
/// grant: then nobody can say what the kernel holds open.
#[must_use]
pub fn open(elements: &[(String, Element)]) -> Option<Vec<Open>> {
    elements
        .iter()
        .filter(|(set, element)| set == SET && element.expires_ms != Some(0))
        .map(|(_, element)| {
            let (interface, rest) = element.key.split_at_checked(INTERFACE_LEN)?;
            let (source, rest) = rest.split_first_chunk::<4>()?;
            let (destination, rest) = rest.split_first_chunk::<4>()?;
            let (port, _) = rest.split_first_chunk::<2>()?;
            Some(Open {
                interface: super::interface_text(interface),
                source: (*source).into(),
                destination: (*destination).into(),
                port: u16::from_be_bytes(*port),
                left_ms: element.expires_ms,
            })
        })
        .collect()
}

/// The end of a grant.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct End {
    /// In milliseconds since the epoch. The element carries it, since the time it has left counts down.
    pub at_ms: i64,
    /// The time until then, after which the kernel ends the grant.
    pub left: Duration,
}

impl Grant {
    /// Everything of the key but the interface.
    fn tuple(&self) -> Vec<u8> {
        let mut key = Vec::from(self.source.octets());
        key.extend(self.destination.octets());
        key.extend(self.port.get().to_be_bytes());
        key.resize(KEY_LEN - INTERFACE_LEN, 0);
        key
    }

    /// The interface that one of these `elements` of a table has this grant on.
    #[must_use]
    pub fn interface_in(&self, elements: &[(String, Element)]) -> Option<String> {
        let tuple = self.tuple();
        elements.iter().find_map(|(set, element)| {
            let (interface, rest) = element.key.split_at_checked(INTERFACE_LEN)?;
            let live = set == SET && rest == tuple && element.expires_ms != Some(0);
            live.then(|| super::interface_text(interface))
        })
    }

    /// The element that opens the table for this grant. None once its time is over, or without an interface.
    pub(crate) fn element(&self) -> Result<Option<Element>, Failure> {
        let Some(interface) = &self.interface else {
            return Ok(None);
        };
        if !valid_interface(interface) {
            return Err("firewall.input_invalid".into());
        }
        let expires_ms = self
            .end
            .map(|end| u64::try_from(end.left.as_millis()).unwrap_or(u64::MAX));
        if expires_ms == Some(0) {
            return Ok(None);
        }
        let mut key = interface.clone().into_bytes();
        key.resize(INTERFACE_LEN, 0);
        key.extend(self.tuple());
        Ok(Some(Element {
            key,
            packets: None,
            expires_ms,
            comment: self.end.map(|end| format!("until {}", end.at_ms)),
        }))
    }
}

/// The elements of `grants` that still have time.
pub(crate) fn elements(grants: &[Grant]) -> Result<Vec<(String, Element)>, Failure> {
    grants
        .iter()
        .filter_map(|grant| grant.element().transpose())
        .map(|element| Ok((SET.to_owned(), element?)))
        .collect()
}

/// The set of a default-drop table.
pub(crate) fn set() -> Set {
    Set {
        name: SET.to_owned(),
        key_type: TYPE_GRANT,
        key_len: u32::try_from(KEY_LEN).expect("small"),
        size: 0,
        timeout_ms: 0,
        kind: SetKind::Timed,
    }
}

/// `iifname . ip saddr . ip daddr . tcp dport @grants`.
pub(super) fn rule() -> (String, Vec<Expr>, Action) {
    let mut e = Vec::from(nfproto(Family::Four));
    e.extend(l4(Protocol::Tcp.number()));
    e.extend([
        meta(MetaKey::IIFNAME),
        // The source and the destination address, side by side.
        Expr::Payload {
            dreg: R + 4,
            base: Base::NETWORK,
            offset: 12,
            len: 8,
        },
        // The kernel fills the rest of the register with zeros.
        Expr::Payload {
            dreg: R + 6,
            base: Base::TRANSPORT,
            offset: 2,
            len: 2,
        },
        Expr::Lookup {
            set: SET.to_owned(),
            key: R,
        },
    ]);
    ("floor:grant".to_owned(), e, Action::Accept)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn grant_binds_interface_source_destination_and_port() {
        let end = |left| Some(End { at_ms: 7, left });
        let grant = Grant {
            interface: Some("wg0".into()),
            source: [10, 44, 0, 2].into(),
            destination: [10, 44, 0, 1].into(),
            port: NonZeroU16::new(4460).unwrap(),
            end: end(Duration::from_secs(9)),
        };
        let element = grant.element().unwrap().unwrap();
        let mut key = b"wg0".to_vec();
        key.resize(16, 0);
        key.extend([10, 44, 0, 2, 10, 44, 0, 1, 0x11, 0x6c, 0, 0]);
        assert_eq!((&element.key, element.expires_ms), (&key, Some(9000)));
        assert_eq!(element.comment.as_deref(), Some("until 7"));
        let table = |element: Element| vec![(SET.to_owned(), element)];
        let live = open(&table(element.clone())).unwrap();
        let tuple = (live[0].source, live[0].destination, live[0].port);
        assert_eq!(tuple, (grant.source, grant.destination, 4460));
        assert_eq!((&*live[0].interface, live[0].left_ms), ("wg0", Some(9000)));
        let over = Element {
            expires_ms: Some(0),
            ..element.clone()
        };
        assert_eq!(open(&table(over)), Some(Vec::new()));
        let cut = Element {
            key: element.key[..20].to_vec(),
            ..element.clone()
        };
        assert_eq!(open(&table(cut)), None, "never an empty list");
        let other = |change: fn(&mut Grant)| {
            let mut other = grant.clone();
            change(&mut other);
            other.element().unwrap()
        };
        for changed in [
            other(|g| g.interface = Some("eth0".into())),
            other(|g| g.source = [10, 44, 0, 3].into()),
            other(|g| g.destination = [192, 168, 6, 10].into()),
            other(|g| g.port = NonZeroU16::new(4461).unwrap()),
        ] {
            assert_ne!(changed.unwrap().key, element.key);
        }
        assert_eq!(other(|g| g.end = None).unwrap().expires_ms, None);
        assert_eq!(
            other(|g| g.end.as_mut().unwrap().left = Duration::ZERO),
            None
        );
        let bad = Grant {
            interface: Some("wg0*".into()),
            ..grant
        };
        assert!(bad.element().is_err());
    }
}
