//! `remote_control_terminal.converge`: the Remote Control Terminal of this node, Rex behind the shared relay.

use std::sync::Arc;

use orbit_agent::remote_control_terminal::{Relay, linux::LinuxRex};
use orbit_proto::{ActionError, remote_control::RemoteControlTerminalOrder};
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
    let order: RemoteControlTerminalOrder =
        serde_json::from_value(params.clone()).map_err(|_| {
            // Without serde's reason, which quotes the params.
            ActionError::coded(
                "remote_control.params_invalid",
                "a Terminal order takes enabled, login_user, listen_ip and allowed_peers",
            )
        })?;
    // Orders run on the agent's blocking threads. The relay goes on accepting on its runtime.
    let report = tokio::runtime::Handle::current().block_on(ctx.terminal.apply(order));
    let state = calls::doctor_report(ctx, super::instance::running_since);
    Ok(json!({"status": report.status, "digest": report.digest, "state": state}))
}

#[cfg(test)]
#[path = "../remote_control_terminal/machine_tests.rs"]
mod machine;

#[cfg(test)]
pub(crate) mod tests {
    use orbit_agent::remote_control_terminal::linux::Host;
    use orbit_proto::{
        ActionRequest, ActionResult, REMOTE_CONTROL_TERMINAL_CONVERGE_CAPABILITY, action,
        state::{KnownRoles, NodeState},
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
            let (systemctl, uid) = (self.clone(), self.clone());
            let rex = LinuxRex::new(Host {
                root: self.root(),
                systemctl: Box::new(move |args| systemctl.systemctl(args)),
                uid: Box::new(move |name| Ok(uid.uid(name))),
            });
            Arc::new(Relay::new(rex, report_wanted))
        }
    }

    /// Dispatches as the bus does: on a thread that knows the agent's runtime.
    fn run(ctx: &Context, kind: &str, params: Value) -> ActionResult {
        let runtime = tokio::runtime::Runtime::new().unwrap();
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
