//! The emergency opening: SSH from anywhere and everything that arrives on `WireGuard`, for a limited time.
//!
//! Every default-drop table holds the two sets and the rules that read them, ahead of the operator rules. The rules
//! name no port and no interface: they match only what an [`Opening`] put in the sets, and the kernel takes each element
//! out again when its timeout ends, with no agent running.

use std::time::Duration;

use super::{Action, MetaKey, Protocol, R, l4, meta, valid_interface};
use crate::Failure;
use crate::nft::{Base, Element, Expr, Set, SetKind, TYPE_IFNAME};

/// The TCP ports an opening admits from anywhere.
const SSH: &str = "emergency_ssh";
/// The interfaces from which an opening admits everything.
const WIREGUARD: &str = "emergency_wireguard";

/// `nft`'s number for `inet_service`.
const PORT_TYPE: u32 = 13;
const INTERFACE_LEN: usize = 16;

/// What is left of an opening.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Opening {
    /// The TCP ports SSH listens on.
    pub ssh_ports: Vec<u16>,
    /// The `WireGuard` interface.
    pub interface: Option<String>,
    /// The time until the kernel closes it.
    pub left: Duration,
}

impl Opening {
    /// The set elements that open the table for the time left.
    pub(crate) fn elements(&self) -> Result<Vec<(String, Element)>, Failure> {
        let left = u64::try_from(self.left.as_millis()).unwrap_or(u64::MAX);
        if left == 0 {
            return Ok(Vec::new());
        }
        if !self.interface.as_deref().is_none_or(valid_interface) {
            return Err("firewall.input_invalid".into());
        }
        let element = |set: &str, key: Vec<u8>| {
            let element = Element {
                key,
                packets: None,
                expires_ms: Some(left),
            };
            (set.to_owned(), element)
        };
        let ports = self
            .ssh_ports
            .iter()
            .map(|port| element(SSH, port.to_be_bytes().to_vec()));
        let interface = self.interface.iter().map(|name| {
            let mut key = name.clone().into_bytes();
            key.resize(INTERFACE_LEN, 0);
            element(WIREGUARD, key)
        });
        Ok(ports.chain(interface).collect())
    }
}

/// Whether an element of `set` opens the table for an emergency.
pub(crate) fn opens(set: &str) -> bool {
    [SSH, WIREGUARD].contains(&set)
}

/// The sets of a default-drop table.
pub(super) fn sets() -> Vec<Set> {
    [(SSH, PORT_TYPE, 2), (WIREGUARD, TYPE_IFNAME, 16)]
        .map(|(name, key_type, key_len)| Set {
            name: name.to_owned(),
            key_type,
            key_len,
            size: 0,
            timeout_ms: 0,
            kind: SetKind::Timed,
        })
        .into()
}

/// The rules of one chain. The forward chain carries what `WireGuard` peers send to a container's published port.
pub(super) fn rules(chain: &str) -> Vec<(String, Vec<Expr>, Action)> {
    let lookup = |set: &str| Expr::Lookup {
        set: set.to_owned(),
        key: R,
    };
    let mut out = Vec::new();
    if chain == "input" {
        let mut ssh = Vec::from(l4(Protocol::Tcp.number()));
        ssh.extend([
            Expr::Payload {
                dreg: R,
                base: Base::TRANSPORT,
                offset: 2,
                len: 2,
            },
            lookup(SSH),
        ]);
        out.push(("floor:emergency-ssh".to_owned(), ssh, Action::Accept));
    }
    out.push((
        "floor:emergency-wireguard".to_owned(),
        vec![meta(MetaKey::IIFNAME), lookup(WIREGUARD)],
        Action::Accept,
    ));
    out
}
