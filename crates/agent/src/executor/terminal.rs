//! `remote_control_terminal.converge`: the Remote Control Terminal of this node, Rex behind the shared relay.

use std::sync::Arc;

use orbit_agent::remote_control_terminal::{self, Relay, linux::LinuxRex};
use orbit_proto::ActionError;
use serde_json::{Value, json};

use super::{Context, accounts, calls};

pub type Terminal = Relay<LinuxRex>;

/// The Terminal of this machine, closed until its first order. `report_wanted` wakes the observer.
pub fn system(report_wanted: Arc<tokio::sync::Notify>) -> Arc<Terminal> {
    let rex = LinuxRex::system(|name| Ok(accounts::user(name)?.map(|user| user.uid)));
    Arc::new(Relay::new(rex, report_wanted))
}

/// Brings the Terminal to the order in `params`. Answers `{"status", "digest", "state"}`: a Terminal that cannot serve is
/// a status, not a failed order.
pub(super) fn converge(ctx: &Context, params: &Value) -> Result<Value, ActionError> {
    let order = remote_control_terminal::read_order(params)?;
    // Orders run on the agent's blocking threads. The relay goes on accepting on its runtime.
    let runtime = tokio::runtime::Handle::current();
    let report = runtime.block_on(remote_control_terminal::converge(&ctx.terminal, order));
    let state = calls::doctor_report(ctx, super::instance::running_since);
    Ok(json!({"status": report.status, "digest": report.digest, "state": state}))
}

#[cfg(test)]
#[path = "../remote_control_terminal/machine_tests.rs"]
mod machine;

#[cfg(test)]
pub(crate) mod tests {
    use std::{
        io::{Read as _, Write as _},
        net::Ipv4Addr,
        sync::atomic::{AtomicU16, Ordering},
        time::Duration,
    };

    use orbit_agent::remote_control_terminal::linux::Host;
    use orbit_proto::{
        ActionRequest, ActionResult, REMOTE_CONTROL_TERMINAL_CONVERGE_CAPABILITY, action,
        remote_control::RemoteControlTerminalOrder,
        state::{KnownRoles, NodeState},
    };
    use tokio::{
        net::{TcpListener, TcpSocket},
        runtime::Runtime,
    };
    use uuid::Uuid;

    use super::*;
    use crate::executor::{dispatch, tests::ctx};

    pub(crate) use super::machine::Machine;

    impl Machine {
        /// The Terminal of this machine.
        pub(crate) fn terminal(&self) -> Arc<Terminal> {
            self.terminal_reporting(Arc::default())
        }

        pub(crate) fn terminal_reporting(
            &self,
            report_wanted: Arc<tokio::sync::Notify>,
        ) -> Arc<Terminal> {
            Arc::new(Relay::new(self.rex(), report_wanted))
        }

        fn rex(&self) -> LinuxRex {
            let (systemctl, uid) = (self.clone(), self.clone());
            LinuxRex::new(Host {
                root: self.root(),
                systemctl: Box::new(move |args| systemctl.systemctl(args)),
                uid: Box::new(move |name| Ok(uid.uid(name))),
            })
        }
    }

    const PEER: Ipv4Addr = Ipv4Addr::new(127, 0, 0, 2);

    /// A Terminal on loopback that serves [`PEER`], in an agent whose runtime goes on between its orders.
    struct Serving {
        ctx: Context,
        machine: Machine,
        port: Arc<AtomicU16>,
        order: RemoteControlTerminalOrder,
        runtime: Runtime,
    }

    impl Serving {
        fn start() -> Self {
            let (mut ctx, machine) = (ctx(), Machine::new());
            let port = Arc::new(AtomicU16::new(0));
            let bound = Arc::clone(&port);
            ctx.terminal = Arc::new(Relay::listening_on(
                machine.rex(),
                Arc::default(),
                move |_| {
                    let listener = std::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?;
                    listener.set_nonblocking(true)?;
                    bound.store(listener.local_addr()?.port(), Ordering::SeqCst);
                    TcpListener::from_std(listener)
                },
            ));
            let node = "10.44.0.12".parse().unwrap();
            let serving = Self {
                ctx,
                machine,
                port,
                order: RemoteControlTerminalOrder::enabled("orbit", node, [PEER]),
                runtime: Runtime::new().unwrap(),
            };
            serving.converge("ready");
            serving
        }

        fn run(&self, kind: &str, params: Value) -> ActionResult {
            run_on(&self.runtime, &self.ctx, kind, params)
        }

        fn converge(&self, status: &str) {
            let done = self.run(action::REMOTE_CONTROL_TERMINAL_CONVERGE, json!(self.order));
            assert_eq!(done.output["status"], status, "{done:?}");
            assert_eq!(done.output["digest"], self.order.digest());
        }

        /// A stream of the peer: its end, and Rex's.
        fn session(&self) -> (std::net::TcpStream, std::os::unix::net::UnixStream) {
            let to = (Ipv4Addr::LOCALHOST, self.port.load(Ordering::SeqCst));
            let peer = self.runtime.block_on(async {
                let socket = TcpSocket::new_v4().unwrap();
                socket.bind((PEER, 0).into()).unwrap();
                socket.connect(to.into()).await.unwrap()
            });
            let mut peer = peer.into_std().unwrap();
            peer.set_nonblocking(false).unwrap();
            peer.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
            peer.write_all(b"in").unwrap();
            loop {
                // The probes connected too, and said nothing.
                let mut rex = self.machine.accept();
                let mut said = [0; 2];
                if rex.read_exact(&mut said).is_ok() {
                    assert_eq!(&said, b"in");
                    let mut session = (peer, rex);
                    assert_open(&mut session);
                    return session;
                }
            }
        }
    }

    fn assert_open((peer, rex): &mut (std::net::TcpStream, std::os::unix::net::UnixStream)) {
        rex.write_all(b"out").unwrap();
        let mut heard = [0; 3];
        peer.read_exact(&mut heard).unwrap();
        assert_eq!(&heard, b"out");
    }

    #[test]
    fn terminal_orders_without_a_params_object_change_nothing_that_is_live() {
        let serving = Serving::start();
        let mut session = serving.session();
        serving.machine.calls();
        let before = (serving.ctx.terminal.report(), serving.machine.shows());
        let peer = PEER.to_string();
        for (kind, params) in [
            (action::REMOTE_CONTROL_DROP_PEER, json!([peer, "terminal"])),
            (action::REMOTE_CONTROL_DROP_PEER, json!([peer])),
            (
                action::REMOTE_CONTROL_DROP_PEER,
                json!({"peer_ip": peer, "scope": {"terminal": null}}),
            ),
            (
                action::REMOTE_CONTROL_TERMINAL_CONVERGE,
                json!([false, null, null, []]),
            ),
            (action::REMOTE_CONTROL_TERMINAL_CONVERGE, json!([false])),
            (action::REMOTE_CONTROL_TERMINAL_CONVERGE, json!(null)),
        ] {
            let done = serving.run(kind, params);
            assert_eq!(
                done.error_code.as_deref(),
                Some("remote_control.params_invalid"),
                "{done:?}"
            );
            assert!(!done.error.unwrap().contains(&peer));
            assert_open(&mut session);
        }
        let after = (serving.ctx.terminal.report(), serving.machine.shows());
        assert_eq!(after, before);
        assert!(serving.machine.calls().is_empty());

        // The same as objects.
        let drop = json!({"peer_ip": peer, "scope": "terminal"});
        assert!(serving.run(action::REMOTE_CONTROL_DROP_PEER, drop).ok);
        assert_eq!(session.0.read(&mut [0]).unwrap(), 0);
        let off =
            json!({"enabled": false, "login_user": null, "listen_ip": null, "allowed_peers": []});
        let done = serving.run(action::REMOTE_CONTROL_TERMINAL_CONVERGE, off);
        assert_eq!(done.output["status"], "off");
        assert_eq!(serving.machine.running(), None);
    }

    #[test]
    fn terminal_converge_again_starts_a_crashed_rex_and_keeps_a_healthy_one() {
        let serving = Serving::start();
        let mut session = serving.session();
        serving.converge("ready");
        assert_open(&mut session);
        assert_eq!(serving.machine.starts(), 1);

        serving.machine.crash();
        serving.converge("ready");
        assert_eq!(serving.machine.starts(), 2);
        serving.session();

        serving.machine.crash();
        serving.machine.fail("start", "synthetic failure");
        serving.converge("failed");
        assert_eq!(serving.machine.running(), None);
    }

    /// Dispatches as the bus does: on a thread that knows the agent's runtime.
    fn run(ctx: &Context, kind: &str, params: Value) -> ActionResult {
        run_on(&Runtime::new().unwrap(), ctx, kind, params)
    }

    fn run_on(runtime: &Runtime, ctx: &Context, kind: &str, params: Value) -> ActionResult {
        let _runtime = runtime.enter();
        let req = ActionRequest {
            id: Uuid::new_v4(),
            kind: kind.into(),
            params,
        };
        dispatch(ctx, &req)
    }

    fn order(login_user: &str) -> RemoteControlTerminalOrder {
        let peer = "10.44.0.9".parse().unwrap();
        RemoteControlTerminalOrder::enabled(login_user, "10.44.0.12".parse().unwrap(), [peer])
    }

    #[test]
    fn terminal_converge_answers_status_digest_and_the_nodes_state() {
        let mut ctx = ctx();
        let machine = Machine::new();
        ctx.terminal = machine.terminal();
        machine.uninstall_rex();
        for (order, status) in [
            (order("orbit"), "not_installed"),
            (order("nobody-here"), "failed"),
            (order("root"), "failed"),
            (RemoteControlTerminalOrder::disabled(), "off"),
        ] {
            let done = run(&ctx, action::REMOTE_CONTROL_TERMINAL_CONVERGE, json!(order));
            assert!(done.ok, "{done:?}");
            assert_eq!(done.output["status"], status);
            assert_eq!(done.output["digest"], order.digest());
            let state = &done.output["state"];
            assert_eq!(state["node"], ctx.node);
            assert_eq!(state["remote_control_terminal"], status);
            assert_eq!(state["remote_control_terminal_digest"], order.digest());
            serde_json::from_value::<NodeState>(state.clone()).unwrap();
            // The capability comes with every report, the doctor's too.
            let known: KnownRoles = serde_json::from_value(state.clone()).unwrap();
            assert!(known.supports(REMOTE_CONTROL_TERMINAL_CONVERGE_CAPABILITY));
            let doctor = calls::doctor_report(&ctx, crate::executor::instance::running_since);
            assert_eq!(doctor.remote_control_terminal_digest, Some(order.digest()));
        }
        assert_eq!(machine.starts(), 0);
    }

    /// The Hub sends its origin to an agent that announces that it keeps it. That is the Linux agent's own word: what every agent
    /// says, a Mac's too, does not hold it, and the reports differ in nothing else for it.
    #[test]
    fn a_linux_node_alone_announces_that_it_takes_the_hub_url() {
        let ctx = ctx();
        let state = calls::doctor_report(&ctx, crate::executor::instance::running_since);
        let report = serde_json::to_value(&state).unwrap();
        let known: KnownRoles = serde_json::from_value(report.clone()).unwrap();
        assert!(known.supports(orbit_proto::HUB_KEY_PIN_CAPABILITY));
        assert!(known.supports(orbit_proto::HUB_URL_CAPABILITY));

        // The report of an agent that adds nothing of its own, as a Mac's without any extra does.
        let mut shared = state;
        shared.extra_capabilities.clear();
        let mut shared = serde_json::to_value(&shared).unwrap();
        let named = |report: &Value| -> Vec<String> {
            serde_json::from_value(report["capabilities"].clone()).unwrap()
        };
        let all = named(&shared);
        assert!(
            !all.iter()
                .any(|name| name == orbit_proto::HUB_URL_CAPABILITY)
        );
        let mut own = named(&report);
        own.retain(|name| !all.contains(name));
        own.sort();
        let mut expected = [
            orbit_proto::FIREWALL_UFW_RETIRE_CAPABILITY,
            orbit_proto::HUB_URL_CAPABILITY,
            orbit_proto::process_states::CAPABILITY,
            REMOTE_CONTROL_TERMINAL_CONVERGE_CAPABILITY,
        ];
        expected.sort_unstable();
        assert_eq!(own, expected);
        shared["capabilities"] = report["capabilities"].clone();
        assert_eq!(shared, report);
    }

    #[test]
    fn terminal_orders_refuse_malformed_params_without_repeating_them() {
        let ctx = ctx();
        let secret = "synthetic-terminal-secret";
        for (kind, params) in [
            (
                action::REMOTE_CONTROL_TERMINAL_CONVERGE,
                json!({"enabled": secret}),
            ),
            (
                action::REMOTE_CONTROL_TERMINAL_CONVERGE,
                json!({"enabled": false, secret: secret}),
            ),
            (action::REMOTE_CONTROL_DROP_PEER, json!({"peer_ip": secret})),
            (
                action::REMOTE_CONTROL_DROP_PEER,
                json!({"peer_ip": "10.44.0.9", "scope": secret}),
            ),
            (
                action::REMOTE_CONTROL_DROP_PEER,
                json!({"peer_ip": "10.44.0.9", secret: 1}),
            ),
        ] {
            let done = run(&ctx, kind, params);
            assert_eq!(
                done.error_code.as_deref(),
                Some("remote_control.params_invalid"),
                "{done:?}"
            );
            assert!(!serde_json::to_string(&done).unwrap().contains(secret));
        }
        assert_eq!(ctx.terminal.report().status, None);
    }

    #[test]
    fn terminal_drop_peer_covers_each_scope_and_refuses_an_instance() {
        let ctx = ctx();
        let peer = "10.44.0.9";
        for params in [
            json!({"peer_ip": peer}),
            json!({"peer_ip": peer, "scope": "all"}),
            json!({"peer_ip": peer, "scope": "terminal"}),
            json!({"peer_ip": peer, "scope": "host"}),
        ] {
            let done = run(&ctx, action::REMOTE_CONTROL_DROP_PEER, params);
            assert!(done.ok, "{done:?}");
            assert_eq!(done.output, json!({"dropped": 0}));
        }
        for params in [
            json!({}),
            json!(null),
            json!({"peer_ip": "fd00::9"}),
            json!({"peer_ip": 9}),
            json!({"peer_ip": peer, "instance_id": 7}),
            json!({"peer_ip": peer, "scope": "terminal", "instance_id": 7}),
            json!({"peer_ip": peer, "scope": "screen"}),
        ] {
            let done = run(&ctx, action::REMOTE_CONTROL_DROP_PEER, params);
            assert_eq!(
                done.error_code.as_deref(),
                Some("remote_control.params_invalid"),
                "{done:?}"
            );
        }
    }
}
