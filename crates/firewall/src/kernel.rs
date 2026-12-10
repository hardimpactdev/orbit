//! The node's kernel: [`crate::store::Netfilter`] over a raw `NETLINK_NETFILTER` socket. [`crate::nft`] encodes the
//! requests.

use std::sync::atomic::{AtomicU32, Ordering};

use crate::Failure;
use crate::nft::{self, Dumped, Ruleset};
use crate::nl::{self, Socket};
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
    fn batch(table: &str, ruleset: Option<&Ruleset>) -> Result<(), Failure> {
        let first = seq(4096);
        let (buf, last) = nft::replace_batch(table, ruleset, first);
        let socket =
            Socket::open(NETLINK_NETFILTER).map_err(|e| failed("firewall.apply_failed", e))?;
        socket
            .reserve_batch(buf.len(), last - first - 1)
            .and_then(|()| socket.send(&buf))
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

    /// Dumps one kind of object and decodes each message.
    fn dump(kind: u16, family: u8, table: Option<&str>) -> Result<Vec<Dumped>, Failure> {
        let read_failed = |e: &dyn std::fmt::Display| failed("firewall.read_failed", e);
        let socket = Socket::open(NETLINK_NETFILTER).map_err(|e| read_failed(&e))?;
        let s = seq(1);
        socket
            .send(&nft::dump_request(kind, family, s, table))
            .map_err(|e| read_failed(&e))?;
        let mut out = Vec::new();
        let mut recv = vec![0u8; 1 << 17];
        loop {
            let n = socket.recv(&mut recv).map_err(|e| read_failed(&e))?;
            for message in nl::messages(&recv[..n]).map_err(|e| read_failed(&e))? {
                match message.kind {
                    nl::NLMSG_DONE => return Ok(out),
                    nl::NLMSG_ERROR => {
                        let (code, _) = nl::error(message.payload).unwrap_or((-libc::EIO, 0));
                        if code == 0 {
                            continue;
                        }
                        // A missing table is an empty answer.
                        if code == -libc::ENOENT {
                            return Ok(out);
                        }
                        return Err(read_failed(&std::io::Error::from_raw_os_error(-code)));
                    }
                    kind => {
                        if let Some(dumped) =
                            nft::parse(kind, message.payload).map_err(|e| read_failed(&e))?
                        {
                            out.push(dumped);
                        }
                    }
                }
            }
        }
    }
}

impl Netfilter for NodeNetfilter {
    fn replace(&self, ruleset: &Ruleset) -> Result<(), Failure> {
        Self::batch(&ruleset.table, Some(ruleset))
    }

    fn remove(&self, table: &str) -> Result<(), Failure> {
        Self::batch(table, None)
    }

    fn read(&self, table: &str) -> Result<Live, Failure> {
        let mut live = Live::default();
        for dumped in Self::dump(nft::MSG_GETTABLE, nft::FAMILY_INET, None)? {
            if let Dumped::Table { name, comment } = dumped
                && name == table
            {
                live.present = true;
                live.comment = comment;
            }
        }
        if live.present {
            for dumped in Self::dump(nft::MSG_GETCHAIN, nft::FAMILY_INET, Some(table))? {
                if let Dumped::Chain {
                    table: owner,
                    chain,
                } = dumped
                    && owner == table
                {
                    live.chains.push(chain);
                }
            }
            for dumped in Self::dump(nft::MSG_GETRULE, nft::FAMILY_INET, Some(table))? {
                if let Dumped::Rule {
                    table: owner,
                    chain,
                    comment,
                    exprs,
                    ..
                } = dumped
                    && owner == table
                {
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
}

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
        let dir = tempfile::tempdir().unwrap();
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
            dir: dir.path().into(),
            policy,
        };
        let rules = [rules::FirewallRule {
            id: 1,
            action: rules::Verdict::Allow,
            port: "2000:2010".into(),
            protocol: rules::Transport::Any,
            source: "2001:db8::/64".into(),
        }];
        let (input, forward) = rules::table_rules(&rules);
        let mut changed =
            policy::render_with_policy(&firewall.table, &input, &forward, &firewall.policy)
                .unwrap();
        // Another inet table can have chains with the same names.
        let other = policy::render("other_table", &[], &[]).unwrap();
        firewall.netfilter.replace(&other).unwrap();
        assert!(firewall.converge(&rules).unwrap());
        assert!(!firewall.converge(&rules).unwrap());
        changed.chains[1].base.as_mut().unwrap().2 = false;
        firewall.netfilter.replace(&changed).unwrap();
        assert!(firewall.converge(&rules).unwrap());
        assert!(!firewall.converge(&rules).unwrap());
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
