//! The Hub's orders for the Remote Control Terminal, through [`dispatch_order`] as the bus runs them: on a thread that
//! knows the agent's runtime, which goes on between the orders.

use std::net::Ipv4Addr;

use orbit_proto::{
    DEVICES_CONVERGE_CAPABILITY, REMOTE_CONTROL_TERMINAL_CONVERGE_CAPABILITY as CAPABILITY,
    remote_control::RemoteControlTerminalOrder as TerminalOrder,
    state::{NodeRemoteControlTerminalStatus as Status, NodeState},
};
use tokio::runtime::Runtime;

use super::super::context::tests::ctx;
use super::*;
use crate::macos::remote_control_terminal::tests::{Agent, Mac, NODE, Session};
use crate::macos::shared_relay::tests::alone;

/// The peer whose access goes. Loopback, so that it can hold VM connections too.
const ANN: Ipv4Addr = Ipv4Addr::LOCALHOST;
const BOB: Ipv4Addr = Ipv4Addr::new(10, 44, 0, 9);

/// An agent whose Terminal runs on a fake Mac.
struct Node {
    ctx: MacContext,
    agent: Agent,
    mac: Mac,
    dir: tempfile::TempDir,
    runtime: Runtime,
}

impl Node {
    fn new() -> Self {
        let (mac, dir) = (Mac::new(), tempfile::tempdir().unwrap());
        let agent = Agent::on(&mac);
        let mut ctx = ctx();
        ctx.terminal = Arc::clone(&agent.terminal);
        ctx.remote_control = Arc::new(super::super::host_remote_control::Supervisor::new(
            dir.path(),
            "mac",
            Arc::default(),
        ));
        Self {
            ctx,
            agent,
            mac,
            dir,
            runtime: Runtime::new().unwrap(),
        }
    }

    /// Serves [`ANN`] and [`BOB`].
    fn serving() -> Self {
        let node = Self::new();
        node.converge(&order(), "ready");
        node
    }

    fn run(&self, kind: &str, params: Value) -> ActionResult {
        let _runtime = self.runtime.enter();
        dispatch_order(&self.ctx, kind, &params)
    }

    fn converge(&self, order: &TerminalOrder, status: &str) -> Value {
        let done = self.run(action::REMOTE_CONTROL_TERMINAL_CONVERGE, json!(order));
        assert!(done.ok, "{done:?}");
        assert_eq!(done.output["status"], status, "{done:?}");
        assert_eq!(done.output["digest"], order.digest());
        done.output
    }

    fn drop_peer(&self, params: Value) -> ActionResult {
        self.run(action::REMOTE_CONTROL_DROP_PEER, params)
    }

    fn sessions(&self) -> (Session, Session) {
        (self.agent.session(ANN), self.agent.session(BOB))
    }

    /// Whether the host refuses [`ANN`]'s Screen and Devices connections.
    fn host_refuses_ann(&self) -> bool {
        let refusals = self.ctx.remote_control.refusals().unwrap();
        let refusals = refusals.borrow();
        assert!(!refusals.contains_key(&BOB));
        refusals.contains_key(&ANN)
    }
}

fn order() -> TerminalOrder {
    TerminalOrder::enabled("orbit", NODE, [ANN, BOB])
}

fn assert_params_invalid(done: &ActionResult) {
    let code = done.error_code.as_deref();
    assert_eq!(code, Some("remote_control.params_invalid"), "{done:?}");
}

#[test]
fn terminal_capability_waits_for_the_fixed_path() {
    let mut ctx = ctx();
    for awaiting_fixed_path in [false, true] {
        ctx.awaiting_fixed_path = awaiting_fixed_path;
        for state in [ctx.fast_baseline_node_state(), ctx.build_node_state()] {
            for capability in [CAPABILITY, DEVICES_CONVERGE_CAPABILITY] {
                let has = state.extra_capabilities.iter().any(|cap| cap == capability);
                assert_eq!(has, !awaiting_fixed_path, "{capability}");
            }
        }
    }
}

#[test]
fn terminal_converge_answers_status_digest_and_state_and_wakes_the_publisher() {
    if !alone() {
        return;
    }
    let node = Node::new();
    let mut cached = node.ctx.fast_baseline_node_state();
    assert_eq!(cached.remote_control_terminal, None);
    assert_eq!(cached.remote_control_terminal_digest, None);

    let elsewhere = TerminalOrder::enabled("orbit", Ipv4Addr::new(10, 44, 0, 13), [ANN]);
    let unknown = TerminalOrder::enabled("nobody-here", NODE, [ANN]);
    for (order, status, reported) in [
        (order(), "ready", Status::Ready),
        (elsewhere, "failed", Status::Failed),
        (unknown, "failed", Status::Failed),
        (TerminalOrder::disabled(), "off", Status::Off),
    ] {
        let output = node.converge(&order, status);
        assert!(node.agent.report_was_wanted());
        let state: NodeState = serde_json::from_value(output["state"].clone()).unwrap();
        assert_eq!(state.node, node.ctx.wire);
        // A network event starts from the last full report, and must not bring its digest back.
        node.ctx.refresh_network_state(&mut cached);
        for state in [state, cached.clone(), node.ctx.fast_baseline_node_state()] {
            assert_eq!(state.remote_control_terminal, Some(reported));
            assert_eq!(state.remote_control_terminal_digest, Some(order.digest()));
        }
    }

    node.mac.uninstall_rex();
    node.converge(&order(), "not_installed");
    node.mac.install_rex();
    node.converge(&order(), "ready");
    let state = node.ctx.build_node_state();
    assert_eq!(state.remote_control_terminal, Some(Status::Ready));
    assert_eq!(state.remote_control_terminal_digest, Some(order().digest()));
}

#[test]
fn terminal_orders_with_malformed_params_change_nothing_and_repeat_nothing() {
    let node = Node::serving();
    let (mut ann, mut bob) = node.sessions();
    let secret = "synthetic-terminal-secret";
    node.mac.calls();
    for params in [
        json!({"enabled": secret}),
        json!({"enabled": false, secret: secret}),
        json!([false, null, null, []]),
        json!(null),
    ] {
        let done = node.run(action::REMOTE_CONTROL_TERMINAL_CONVERGE, params);
        assert_params_invalid(&done);
        assert!(!serde_json::to_string(&done).unwrap().contains(secret));
    }
    for params in [
        json!({}),
        json!(null),
        json!([ANN, null, "terminal"]),
        json!({"peer_ip": secret}),
        json!({"peer_ip": "fd00::9"}),
        json!({"peer_ip": ANN, "scope": secret}),
        json!({"peer_ip": ANN, "scope": null}),
        json!({"peer_ip": ANN, "scope": {"terminal": null}}),
        json!({"peer_ip": ANN, "instance_id": secret}),
        json!({"peer_ip": ANN, "instance_id": -7}),
        json!({"peer_ip": ANN, "instance_id": 7, "scope": secret}),
        json!({"peer_ip": ANN, "instance_id": 7, "scope": "terminal"}),
    ] {
        let done = node.drop_peer(params);
        assert_params_invalid(&done);
        assert!(!serde_json::to_string(&done).unwrap().contains(secret));
    }
    ann.assert_open();
    bob.assert_open();
    assert!(!node.host_refuses_ann());
    assert_eq!(node.mac.calls(), [""; 0]);
    let report = node.agent.terminal.report();
    assert_eq!(report.digest, Some(order().digest()));
}

/// Who is still connected after each drop of Ann, to the Terminal and to a VM, and whom the host's Screen and Devices
/// refuse.
#[test]
fn terminal_drop_peer_ends_only_what_its_scope_names() {
    use vmpal::{RouteKey, fake_route as vm};
    const TOKEN: &str = "token-held";
    for (params, terminal_goes, host_goes, vm_goes) in [
        (json!({"peer_ip": ANN}), true, true, true),
        (json!({"peer_ip": ANN, "scope": "all"}), true, true, true),
        (json!({"peer_ip": ANN, "scope": "host"}), false, true, true),
        (
            json!({"peer_ip": ANN, "scope": "terminal"}),
            true,
            false,
            false,
        ),
        (
            json!({"peer_ip": ANN, "instance_id": 7}),
            false,
            false,
            true,
        ),
        (
            json!({"peer_ip": ANN, "instance_id": 7, "scope": "host"}),
            false,
            false,
            true,
        ),
        (
            json!({"peer_ip": ANN, "instance_id": 8, "scope": "all"}),
            false,
            false,
            false,
        ),
    ] {
        vm::retry_taken_port(|| {
            let mut node = Node::serving();
            let (_, listen) = vm::stand_in().expect("a private address of this Mac");
            node.ctx.routes = Arc::new(vm::routes_for(listen));
            let key = RouteKey::remote_control(7);
            let (_guest, at) =
                vm::open_claimed_guest(&node.ctx.routes, listen, key, "env-7", &[TOKEN]);
            let mut ann_vm = vm::open_stream_from(ANN, at, TOKEN)?;
            let mut other_vm = vm::open_stream_from(listen, at, TOKEN)?;
            let (mut ann, mut bob) = node.sessions();
            node.mac.calls();

            let done = node.drop_peer(params.clone());
            assert!(done.ok, "{done:?}");
            assert_eq!(done.output, json!({"dropped": u8::from(vm_goes)}));
            if terminal_goes {
                ann.assert_ended();
                node.agent.assert_refused(ANN);
                assert_eq!(node.agent.terminal.report().digest, None, "{params}");
            } else {
                ann.assert_open();
                node.agent.session(ANN);
                let digest = node.agent.terminal.report().digest;
                assert_eq!(digest, Some(order().digest()), "{params}");
            }
            if vm_goes {
                assert!(vm::ended(&mut ann_vm), "{params}");
            } else {
                assert_eq!(vm::echo(&mut ann_vm, b"stays"), b"stays");
            }
            assert_eq!(node.host_refuses_ann(), host_goes, "{params}");

            // Nobody else notices.
            bob.assert_open();
            node.agent.session(BOB);
            assert_eq!(vm::echo(&mut other_vm, b"other"), b"other");
            assert_eq!(node.mac.calls(), [""; 0], "Rex was left alone");
            node.ctx.routes.close(7);
            Ok(())
        });
    }
}

#[test]
fn terminal_drops_even_when_the_host_cannot_save_its_refusal() {
    for (scope, terminal_goes) in [("all", true), ("host", false)] {
        let node = Node::serving();
        let (mut ann, mut bob) = node.sessions();
        // Atomic publication fails on a folder.
        std::fs::create_dir(node.dir.path().join("host-remote-control-refusals.json")).unwrap();
        let done = node.drop_peer(json!({"peer_ip": ANN, "scope": scope}));
        assert_eq!(
            done.error_code.as_deref(),
            Some("remote_control.revocation_failed")
        );
        if terminal_goes {
            ann.assert_ended();
            node.agent.assert_refused(ANN);
        } else {
            ann.assert_open();
        }
        bob.assert_open();

        // The Terminal alone needs nothing of the host.
        let done = node.drop_peer(json!({"peer_ip": BOB, "scope": "terminal"}));
        assert!(done.ok, "{done:?}");
        bob.assert_ended();
    }
}

#[test]
fn terminal_goes_before_the_node_and_keeps_what_rex_kept() {
    let node = Node::serving();
    let kept = node.mac.state("orbit").join("sessions");
    std::fs::write(&kept, "kept").unwrap();
    let (ann, _bob) = node.sessions();

    // A Mac whose Rex runs on stays, so that the Hub can ask again.
    node.mac.set_stuck(true);
    let refused = node.run(action::NODE_REMOVE, json!({}));
    assert_eq!(
        refused.error_code.as_deref(),
        Some("remote_control.setup_failed")
    );
    assert!(!should_stop_self(action::NODE_REMOVE, &refused));
    ann.assert_ended();

    node.mac.set_stuck(false);
    let removed = node.run(action::NODE_REMOVE, json!({}));
    assert!(removed.ok, "{removed:?}");
    assert_eq!(node.mac.loaded(), None);
    assert!(!node.mac.plist().exists() && !node.mac.socket().exists());
    assert_eq!(std::fs::read_to_string(&kept).unwrap(), "kept");
    assert!(node.agent.report_was_wanted());
}
