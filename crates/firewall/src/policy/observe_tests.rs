use std::cell::{Cell, RefCell};

use super::*;
use crate::nft::Verdict;

const TABLE: &str = "orbit_firewall_observe";

/// A kernel that holds whole tables and the elements a test puts in a set.
#[derive(Default)]
struct Kernel {
    tables: RefCell<Vec<Ruleset>>,
    elements: RefCell<Vec<(&'static str, Element)>>,
    replaces: Cell<usize>,
}

impl Netfilter for Kernel {
    fn replace(&self, ruleset: &Ruleset) -> Result<(), Failure> {
        self.replaces.set(self.replaces.get() + 1);
        self.remove(&ruleset.table)?;
        self.tables.borrow_mut().push(ruleset.clone());
        Ok(())
    }

    fn remove(&self, table: &str) -> Result<(), Failure> {
        self.tables.borrow_mut().retain(|t| t.table != table);
        if table == TABLE {
            self.elements.borrow_mut().clear();
        }
        Ok(())
    }

    fn read(&self, table: &str) -> Result<Live, Failure> {
        let tables = self.tables.borrow();
        Ok(tables
            .iter()
            .find(|t| t.table == table)
            .map_or_default(|t| Live {
                present: true,
                comment: Some(t.comment.clone()),
                sets: t.sets.clone(),
                chains: t.chains.clone(),
                rules: t.rules.clone(),
                ..Live::default()
            }))
    }

    fn change_elements(
        &self,
        _: &str,
        _: &str,
        _: &[Element],
        _: &[Element],
    ) -> Result<(), Failure> {
        unreachable!("rules fill the observation")
    }
}

impl Observer for Kernel {
    fn elements(&self, _: &str, set: &str) -> Result<Vec<Element>, Failure> {
        let elements = self.elements.borrow();
        Ok(elements
            .iter()
            .filter(|(name, _)| *name == set)
            .map(|(_, element)| element.clone())
            .collect())
    }
}

fn element(last: u8, port: u16) -> Element {
    let [high, low] = port.to_be_bytes();
    Element {
        key: vec![10, 44, 0, last, 10, 44, 0, 1, 6, 0, 0, 0, high, low, 0, 0],
        packets: Some(3),
        expires_ms: Some(TIMEOUT_MS - 5000),
        comment: None,
    }
}

#[test]
fn observe_table_has_no_verdict_or_log_and_accepts_by_default() {
    let table = ruleset(TABLE, "wg0", 1000).unwrap();
    assert_eq!(
        table.chains,
        [
            Chain {
                name: "input".into(),
                base: Some((Hook::INPUT, 10, false))
            },
            Chain {
                name: "forward".into(),
                base: Some((Hook::FORWARD, 10, false))
            },
        ]
    );
    for rule in &table.rules {
        assert!(
            !rule.exprs.iter().any(|expr| matches!(
                expr,
                Expr::Verdict(Verdict::Accept | Verdict::Drop) | Expr::Other(_) | Expr::SetMark
            )),
            "{rule:?}"
        );
        // One set per chain, always the last expression.
        let set = if rule.chain == "input" {
            "host_flows"
        } else {
            "docker_flows"
        };
        assert_eq!(
            rule.exprs.last(),
            Some(&Expr::Record {
                set: set.into(),
                key: REG32
            })
        );
        assert_eq!(
            rule.exprs[..2],
            ifname(MetaKey::IIFNAME, "wg0", CmpOp::EQ),
            "only the WireGuard interface"
        );
        assert_eq!(
            rule.exprs
                .iter()
                .any(|e| ct_status_dnat().contains(e) && matches!(e, Expr::Ct { .. })),
            rule.chain == "forward",
            "only DNATed connections on their way to a container"
        );
    }
    for set in &table.sets {
        assert_eq!((set.size, set.timeout_ms), (1024, 2_592_000_000));
    }
}

#[test]
fn a_changed_layout_or_interface_is_installed_again_and_nothing_else_is() {
    let kernel = Kernel::default();
    assert!(ensure(&kernel, TABLE, "wg0", 1000).unwrap());
    assert!(!ensure(&kernel, TABLE, "wg0", 2000).unwrap());
    assert_eq!(read(&kernel, TABLE, "wg0").unwrap().since, 1000);
    assert!(ensure(&kernel, TABLE, "wg1", 3000).unwrap());
    // Another version of the layout, a rule and a set that are not this one's.
    let changes: [fn(&mut Ruleset); 3] = [
        |table| table.comment = "layout=0 installed=1".into(),
        |table| {
            table.rules.pop();
        },
        |table| table.sets[0].size = 1,
    ];
    for (change, now) in changes.into_iter().zip(4000..) {
        change(&mut kernel.tables.borrow_mut()[0]);
        assert_eq!(
            read(&kernel, TABLE, "wg1").unwrap_err().code,
            "firewall.observation_outdated"
        );
        assert!(ensure(&kernel, TABLE, "wg1", now).unwrap());
        assert_eq!(read(&kernel, TABLE, "wg1").unwrap().since, now);
    }
    assert_eq!(kernel.replaces.get(), 5);
    assert_eq!(
        ensure(&kernel, TABLE, "not an interface", 1)
            .unwrap_err()
            .code,
        "firewall.input_invalid"
    );
}

#[test]
fn a_read_gives_each_flow_once_and_says_when_a_set_is_full() {
    let kernel = Kernel::default();
    assert_eq!(
        read(&kernel, TABLE, "wg0").unwrap_err().code,
        "firewall.observation_missing"
    );
    ensure(&kernel, TABLE, "wg0", 1000).unwrap();
    let flow = |path| Flow {
        source: Ipv4Addr::new(10, 44, 0, 2),
        destination: Ipv4Addr::new(10, 44, 0, 1),
        protocol: audit::Protocol::Tcp,
        port: 5432,
        path,
        new_state_packets: 3,
        idle_ms: 5000,
    };
    *kernel.elements.borrow_mut() = vec![
        ("host_flows", element(2, 5432)),
        ("host_flows", element(2, 5432)),
        ("docker_flows", element(2, 5432)),
    ];
    assert_eq!(
        read(&kernel, TABLE, "wg0").unwrap(),
        Observation {
            since: 1000,
            flows: vec![flow(FlowPath::Host), flow(FlowPath::Docker)],
            full: false,
        }
    );
    kernel
        .elements
        .borrow_mut()
        .extend((1..1024).map(|port| ("docker_flows", element(3, port))));
    assert!(read(&kernel, TABLE, "wg0").unwrap().full);
    let damages: [fn(&mut Element); 2] = [|e| e.packets = None, |e| e.key.truncate(15)];
    for damage in damages {
        damage(&mut kernel.elements.borrow_mut()[0].1);
        assert_eq!(
            read(&kernel, TABLE, "wg0").unwrap_err().code,
            "firewall.read_failed"
        );
    }
}
