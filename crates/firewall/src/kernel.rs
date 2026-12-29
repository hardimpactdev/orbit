//! The node's kernel: [`crate::store::Netfilter`] over a raw `NETLINK_NETFILTER` socket. [`crate::nft`] encodes the
//! requests.

use std::sync::atomic::{AtomicU32, Ordering};

use crate::Failure;
use crate::conntrack::{self, Connections, Flow, Paths};
use crate::nft::{self, Dumped, Element, Ruleset, SetKind};
use crate::nl::{self, Socket};
use crate::policy::observe::Observer;
use crate::store::{Live, LiveRule, Netfilter};

const NETLINK_NETFILTER: i32 = 12;

static SEQ: AtomicU32 = AtomicU32::new(1);

fn seq(count: u32) -> u32 {
    SEQ.fetch_add(count, Ordering::Relaxed)
}

fn failed(code: &'static str, detail: impl std::fmt::Display) -> Failure {
    Failure::new(code, detail.to_string())
}

/// The node's netfilter.
#[derive(Debug, Default, Clone, Copy)]
pub struct NodeNetfilter;

impl NodeNetfilter {
    /// Sends one batch and waits for every acknowledgement; the first error fails it, and the kernel then applied none
    /// of it.
    fn batch(family: u8, table: &str, ruleset: Option<&Ruleset>) -> Result<(), Failure> {
        let first = seq(4096);
        let (buf, last) = nft::replace_family(family, table, ruleset, first);
        Self::commit(&buf, first, last)
    }

    fn commit(buf: &[u8], first: u32, last: u32) -> Result<(), Failure> {
        let socket =
            Socket::open(NETLINK_NETFILTER).map_err(|e| failed("firewall.apply_failed", e))?;
        socket
            .reserve_batch(buf.len(), last - first - 1)
            .and_then(|()| socket.send(buf))
            .map_err(|e| failed("firewall.apply_failed", e))?;
        // Begin and end carry no ACK flag: every message between them is acknowledged.
        let mut waiting: std::collections::BTreeSet<u32> = (first + 1..last).collect();
        let mut recv = vec![0u8; 1 << 16];
        while !waiting.is_empty() {
            let n = socket
                .recv(&mut recv)
                .map_err(|e| failed("firewall.apply_failed", format!("waiting for acks: {e}")))?;
            for message in
                nl::messages(&recv[..n]).map_err(|e| failed("firewall.apply_failed", e))?
            {
                if message.kind == nl::NLMSG_ERROR {
                    let (code, answered) = nl::error(message.payload)
                        .ok_or_else(|| failed("firewall.apply_failed", "short error"))?;
                    if code != 0 {
                        return Err(failed(
                            "firewall.apply_failed",
                            format!(
                                "kernel refused message {}: {}",
                                answered - first,
                                std::io::Error::from_raw_os_error(-code)
                            ),
                        ));
                    }
                    waiting.remove(&answered);
                }
            }
        }
        Ok(())
    }

    /// Classify packets from confined Docker veths before bridge netfilter enters the IP hooks.
    ///
    /// # Errors
    /// The kernel refuses the bridge classifier.
    pub fn classify_process_ports() -> Result<(), Failure> {
        let rules = crate::policy::process_egress::bridge_classifier();
        if !Self::process_ports_ready()? {
            Self::batch(7, &rules.table, Some(&rules))?;
            if !Self::process_ports_ready()? {
                return Err("firewall.readback_mismatch".into());
            }
        }
        Ok(())
    }

    /// Whether the live bridge table matches the complete endpoint classifier.
    ///
    /// # Errors
    /// The kernel refuses the dump.
    pub fn process_ports_ready() -> Result<bool, Failure> {
        let rules = crate::policy::process_egress::bridge_classifier();
        Ok(crate::store::matches(
            &Self::read_family(7, &rules.table)?,
            &rules,
        ))
    }

    fn read_family(family: u8, table: &str) -> Result<Live, Failure> {
        let mut live = Live::default();
        for dumped in Self::dump(nft::MSG_GETTABLE, family, None)? {
            if let Dumped::Table { name, comment } = dumped
                && name == table
            {
                live.present = true;
                live.comment = comment;
            }
        }
        if live.present {
            for dumped in Self::dump(nft::MSG_GETSET, family, Some(table))? {
                if let Dumped::Set { table: owner, set } = dumped
                    && owner == table
                {
                    // A set that rules fill can be large, and says nothing about the table.
                    if set.kind != SetKind::Dynamic {
                        let elements = Self::set_elements(family, table, &set.name)?;
                        live.elements
                            .extend(elements.into_iter().map(|e| (set.name.clone(), e)));
                    }
                    live.sets.push(set);
                }
            }
            for dumped in Self::dump(nft::MSG_GETCHAIN, family, Some(table))? {
                if let Dumped::Chain {
                    table: owner,
                    chain,
                } = dumped
                    && owner == table
                {
                    live.chains.push(chain);
                }
            }
            for dumped in Self::dump(nft::MSG_GETRULE, family, Some(table))? {
                if let Dumped::Rule {
                    table: owner,
                    chain,
                    comment,
                    packets,
                    exprs,
                    ..
                } = dumped
                    && owner == table
                {
                    live.packets.push(packets);
                    live.rules.push(LiveRule {
                        chain,
                        comment: comment.unwrap_or_default(),
                        exprs,
                    });
                }
            }
        }
        Ok(live)
    }

    /// Dumps one kind of object and decodes each message, retrying if interrupted by a concurrent change.
    fn dump(kind: u16, family: u8, table: Option<&str>) -> Result<Vec<Dumped>, Failure> {
        Self::ask(|seq| nft::dump_request(kind, family, seq, table))
    }

    fn set_elements(family: u8, table: &str, set: &str) -> Result<Vec<Element>, Failure> {
        let dumped = Self::ask(|seq| nft::elements_request(family, seq, table, set))?;
        Ok(dumped
            .into_iter()
            .filter_map(|dumped| match dumped {
                Dumped::Elements(elements) => Some(elements),
                _ => None,
            })
            .flatten()
            .collect())
    }

    fn ask(request: impl Fn(u32) -> Vec<u8>) -> Result<Vec<Dumped>, Failure> {
        nft::collect_dump(
            || seq(1),
            |s| {
                let socket = Socket::open(NETLINK_NETFILTER)?;
                socket.send(&request(s))?;
                Ok(move |buf: &mut [u8]| socket.recv(buf))
            },
            nft::parse,
        )
    }
}

impl Netfilter for NodeNetfilter {
    fn replace(&self, ruleset: &Ruleset) -> Result<(), Failure> {
        Self::batch(nft::FAMILY_INET, &ruleset.table, Some(ruleset))
    }

    fn remove(&self, table: &str) -> Result<(), Failure> {
        Self::batch(nft::FAMILY_INET, table, None)
    }

    fn read(&self, table: &str) -> Result<Live, Failure> {
        Self::read_family(nft::FAMILY_INET, table)
    }

    fn change_elements(
        &self,
        table: &str,
        set: &str,
        add: &[Element],
        remove: &[Element],
    ) -> Result<(), Failure> {
        let first = seq(4096);
        let (buf, last) = nft::elements_batch(table, set, add, remove, first);
        Self::commit(&buf, first, last)
    }
}

/// `nf_conntrack_tcp_loose`: whether the kernel takes a TCP connection up that it has no entry for, at whatever packet it
/// sees next.
const TCP_LOOSE: &str = "/proc/sys/net/netfilter/nf_conntrack_tcp_loose";

impl Connections for NodeNetfilter {
    fn flows(&self) -> Result<Vec<Flow>, Failure> {
        nft::collect_dump(
            || seq(1),
            |s| {
                let socket = Socket::open(NETLINK_NETFILTER)?;
                socket.send(&conntrack::dump_request(s))?;
                Ok(move |buf: &mut [u8]| socket.recv(buf))
            },
            conntrack::parse,
        )
    }

    fn paths(&self) -> Result<Box<dyn Paths>, Failure> {
        Ok(Box::new(crate::netread::Routes::read()?))
    }

    fn end(&self, flows: &[Flow]) -> Result<(), Failure> {
        let failed = |detail: &dyn std::fmt::Display| failed("firewall.revoke_failed", detail);
        // A deleted entry alone ends nothing: the server's next packet would open a new one for the same connection, and
        // the client's answers would count as established again. Without this both sides' packets are invalid instead.
        if !flows.is_empty() {
            std::fs::write(TCP_LOOSE, "0").map_err(|e| failed(&format!("{TCP_LOOSE}: {e}")))?;
        }
        let socket = Socket::open(NETLINK_NETFILTER).map_err(|e| failed(&e))?;
        let mut recv = vec![0u8; 1 << 16];
        for flow in flows {
            let seq = seq(1);
            socket
                .send(&conntrack::delete_request(flow, seq))
                .map_err(|e| failed(&e))?;
            let code = 'answer: loop {
                let n = socket.recv(&mut recv).map_err(|e| failed(&e))?;
                for message in nl::messages(&recv[..n]).map_err(|e| failed(&e))? {
                    if message.kind == nl::NLMSG_ERROR
                        && let Some((code, answered)) = nl::error(message.payload)
                        && answered == seq
                    {
                        break 'answer code;
                    }
                }
            };
            // One that ended by itself meanwhile is what was asked for.
            if code != 0 && code != -libc::ENOENT {
                return Err(failed(&std::io::Error::from_raw_os_error(-code)));
            }
        }
        Ok(())
    }
}

impl Observer for NodeNetfilter {
    fn elements(&self, table: &str, set: &str) -> Result<Vec<Element>, Failure> {
        Self::set_elements(nft::FAMILY_INET, table, set)
    }
}

#[cfg(test)]
#[path = "kernel_observe_tests.rs"]
mod observe_tests;

#[cfg(test)]
#[path = "kernel_emergency_tests.rs"]
mod emergency_tests;

#[cfg(test)]
#[path = "kernel_grants_tests.rs"]
mod grants_tests;

#[cfg(test)]
#[path = "kernel_strict_tests.rs"]
mod strict_tests;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{policy, rules};

    #[test]
    #[ignore = "requires permission to create a disposable network namespace"]
    fn kernel_readback_detects_drift_and_preserves_a_healthy_table() {
        // SAFETY: unshare takes only flags and changes the calling test thread's namespace.
        let rc = unsafe { libc::unshare(libc::CLONE_NEWNET) };
        assert_eq!(rc, 0, "{}", std::io::Error::last_os_error());
        let mut policy = policy::HostPolicy::enforce();
        policy.wireguard_interface = Some("wg0".into());
        policy.incus_bridge = Some("incus0".into());
        policy.role_ports.push(policy::ServicePort {
            label: "https".into(),
            protocol: policy::Protocol::Tcp,
            port: 443,
        });
        let firewall = crate::store::Firewall {
            netfilter: NodeNetfilter,
            table: "test_firewall".into(),
            rules: vec![rules::FirewallRule {
                id: 1,
                action: rules::Verdict::Allow,
                port: "2000:2010".into(),
                protocol: rules::Transport::Any,
                source: "2001:db8::/64".into(),
            }],
            policy,
            emergency: None,
            grants: Ok(Vec::new()),
        };
        let (input, forward) = rules::table_rules(&firewall.rules);
        let mut changed =
            policy::render_with_policy(&firewall.table, &input, &forward, &firewall.policy)
                .unwrap();
        // Another inet table can have chains with the same names.
        let other = policy::render("other_table", &[], &[]).unwrap();
        firewall.netfilter.replace(&other).unwrap();
        assert!(firewall.sync().unwrap());
        assert!(!firewall.sync().unwrap());
        changed.chains[1].base.as_mut().unwrap().2 = false;
        firewall.netfilter.replace(&changed).unwrap();
        assert!(firewall.sync().unwrap());
        assert!(!firewall.sync().unwrap());
    }

    #[test]
    #[ignore = "requires CAP_NET_ADMIN in a disposable network namespace"]
    fn max_rules_fit_in_one_atomic_batch() {
        let table = "orbit_firewall_capacity_test";
        let kernel = NodeNetfilter;
        let operator_rules: Vec<_> = (0..rules::MAX_RULES)
            .map(|index| rules::FirewallRule {
                id: u64::try_from(index).expect("rule index") + 1,
                action: rules::Verdict::Allow,
                port: format!("{}:{}", 20000 + index, 21000 + index),
                protocol: rules::Transport::Any,
                source: "2001:db8:abcd::/64".into(),
            })
            .collect();
        let (input, forward) = rules::table_rules(&operator_rules);
        let policy = policy::HostPolicy::enforce();
        // Keep the test table's drops off the namespace's live packet path.
        let mut ruleset = policy::render_with_policy(table, &input, &forward, &policy).unwrap();
        for chain in &mut ruleset.chains {
            chain.base = None;
        }
        let result = kernel.replace(&ruleset).and_then(|()| kernel.read(table));
        let cleanup = kernel.remove(table);
        let live = result.unwrap();
        cleanup.unwrap();
        assert_eq!(live.rules.len(), ruleset.rules.len());
        assert_eq!(live.comment.as_deref(), Some(ruleset.comment.as_str()));
    }
}
