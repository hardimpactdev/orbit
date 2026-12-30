//! The Hub's own Orbit Hub HTTP operations and Node observation wire types, each defined once.
//!
//! Each [`Operation`] here is built from `orbit-hub-shared-operations`' primitives, as the operations
//! Conn shares are: the Hub registers and answers the route from it, and
//! `orbit-hub-openapi` derives the route's OpenAPI 3.1 operation and the wire types' component
//! schemas ([`schema`], with the `schema` feature) after the shared ones. No Conn crate depends on
//! this crate, so a Hub-only contract change builds and tests no Conn client.
//!
//! The routes: [`instance_resolve`], [`project_destination_resolve`], [`remote_control_token`],
//! [`node_remote_control_token`], [`node_devices_token`] and [`node_devices_list`].
//! The task read's Hub facts are in [`task`]; the Node observations the agent reports and the
//! Hub publishes are re-exported at the root.

pub mod instance_resolve;
mod kernel;
mod network;
pub mod node_devices_list;
pub mod node_devices_token;
pub mod node_remote_control_token;
pub mod project_destination_resolve;
pub mod remote_control_token;
#[cfg(feature = "schema")]
pub mod schema;
pub mod task;
mod time;
mod wire;

pub use kernel::KernelObservation;
pub use network::{
    BrokerConnectionState, BrokerHealth, BrokerObservation, DnsProbeHealth, DnsProbeObservation,
    DnsProbeOutcome, DnsResolutionHealth, DnsResolutionObservation, DnsResolverSource,
    HealthReason, HealthStatus, PrivateRouteHealth, WireGuardHealth, WireGuardInterfaceState,
    WireGuardObservation, WireGuardPeerHealth, WireGuardPeerObservation, WireGuardPeerPath,
};
use orbit_hub_shared_operations::Operation;
pub use orbit_hub_shared_operations::{device_relay, turn_failure};
pub use time::{
    DnsObservation, MAX_HEALTHY_OFFSET_MICROS, ObservedUdpEndpoint, TimeObservation, TimeSourceKind,
};
pub use wire::{
    AgentDeviceNode, AgentDeviceNodes, DevicePlatformStatus, DeviceToken, InstanceResolution,
    NodeDevices, NodeRemoteControlStatus, NodeRemoteControlTerminalStatus, ProjectDestination,
    RemoteControlToken,
};

/// Every operation defined here, in the order the exporter places them, after
/// `orbit_hub_shared_operations::OPERATIONS`.
pub const OPERATIONS: &[&Operation] = &[
    &instance_resolve::OPERATION,
    &project_destination_resolve::OPERATION,
    &remote_control_token::OPERATION,
    &node_remote_control_token::OPERATION,
    &node_devices_token::OPERATION,
    &node_devices_list::OPERATION,
];

#[cfg(test)]
mod tests {
    use orbit_hub_shared_operations::{API_PREFIX, Location};

    use super::*;

    #[test]
    fn every_operation_is_well_formed() {
        for op in OPERATIONS {
            assert!(op.path.starts_with(API_PREFIX), "{}", op.name);
            assert_eq!(op.route(), &op.path[API_PREFIX.len()..], "{}", op.name);
            let statuses: Vec<u16> = op.responses.iter().map(|r| r.status).collect();
            let mut sorted = statuses.clone();
            sorted.sort_unstable();
            sorted.dedup();
            assert_eq!(statuses, sorted, "{}: ascending, unique statuses", op.name);
            for r in op.responses {
                assert_eq!(
                    r.is_success(),
                    r.codes.is_empty(),
                    "{} {}",
                    op.name,
                    r.status
                );
                for c in r.codes {
                    assert_eq!(c.status, r.status, "{} {}", op.name, c.code);
                }
            }
            for p in op
                .parameters
                .iter()
                .filter(|p| p.location() == Location::Path)
            {
                assert!(
                    op.path.contains(&format!("{{{}}}", p.name())),
                    "{}: {} is in the path",
                    op.name,
                    p.name()
                );
            }
        }
    }

    #[test]
    fn admission_refusals_are_documented() {
        for op in OPERATIONS {
            for code in op.auth.access.refusals() {
                assert_eq!(
                    op.refusal(code.status, code.code),
                    Some(code),
                    "{}: the admission middleware answers {} {}",
                    op.name,
                    code.status,
                    code.code
                );
            }
        }
    }

    #[test]
    fn the_hub_operations_in_export_order() {
        let ids: Vec<&str> = OPERATIONS.iter().map(|op| op.operation_id).collect();
        assert_eq!(
            ids,
            [
                "instance-resolve",
                "project-destination-resolve",
                "remote-control-token",
                "remote-control-node-token",
                "devices-node-token",
                "devices-node-list"
            ]
        );
    }

    #[test]
    fn no_operation_shares_a_name_with_the_shared_crate() {
        for op in OPERATIONS {
            assert!(
                !orbit_hub_shared_operations::OPERATIONS
                    .iter()
                    .any(|shared| shared.name == op.name || shared.operation_id == op.operation_id),
                "{} is defined once",
                op.name
            );
        }
    }

    #[test]
    fn remote_control_shares_the_wake_lifecycle_conflict() {
        assert_eq!(
            remote_control_token::LIFECYCLE_CONFLICT,
            orbit_hub_shared_operations::instance_wake::LIFECYCLE_CONFLICT
        );
    }
}
