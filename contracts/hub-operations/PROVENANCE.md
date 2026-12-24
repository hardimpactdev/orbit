# Provenance

`orbit-hub-operations` is written here. It copies no other crate's code. Its definitions, wire types and tests were
moved from `orbit-hub-shared-operations` unchanged, so Conn, which reads only that crate, builds none of them. It uses that
crate's primitives (`Operation`, `Reply`, `ErrorCode`, the shared `Forbidden`, `NotFound` and `ValidationFailed`
answers, `wire::{data, data_of, decode, nullable}`).

- Contract source: `docs/openapi.json`, whose `instance-resolve`, `project-destination-resolve` and `remote-control-token`
  path items and whose `InstanceResolution`, `ProjectDestination`, `RemoteControlToken`, `KernelObservation`,
  `TimeObservation`, `DnsObservation`, `WireGuardHealth`, `BrokerHealth`, `DnsResolutionHealth` and `PrivateRouteHealth`
  components the exporter writes from this crate, after `orbit-hub-shared-operations`' own, byte for byte as before the
  split.
- Producers checked against these definitions:
  - `crates/gateway-instances/src/api/instances/resolve.rs`: `instance:resolve`.
  - `crates/gateway-projects/src/api/projects/destination.rs`: `project:destination:resolve`.
  - `crates/gateway/src/api/remote_control.rs`: `remote-control:token`, with `Cache-Control: no-store`.
  - `crates/ext-tasks`: `HubTaskState`, `TaskObjective` and `TaskDeliveryRevision` on the task read (`task::`).
- `KernelObservation` is the Linux kernel observation in `orbit_proto::state::NodeState`. The Gateway uses it in `Node`, `node.updated` and `NodeMaintenanceReceipt`. The exporter derives only this shared component for those records.
- `TimeObservation` and `DnsObservation` are the read-only Linux time synchronization and public DNS upstream observations in `orbit_proto::state::NodeState`. The Gateway uses them in `Node` (including `doctor`) and `node.updated`, and `ext-upcloud` reads them to validate explicit `udp_returns` coverage.
- `WireGuardHealth` and `BrokerHealth` (with `WireGuardPeerHealth`, `HealthStatus`, `HealthReason`, `WireGuardInterfaceState` and `BrokerConnectionState`) are the Hub's reading of the agent's `wireguard` and `broker` observations in `orbit_proto::state::NodeState`. The Gateway writes them in `Node` (including `doctor`) and `node.updated`. `HealthStatus` and `HealthReason` are the shared freshness and `unknown` vocabulary for every observed Node health signal.
- `DnsResolutionHealth` (with `DnsProbeHealth`, `DnsResolverSource` and `DnsProbeOutcome`) and `PrivateRouteHealth` are the Hub's reading of the agent's `dns_resolution` probes in `orbit_proto::state::NodeState`, and of the private probe's `gateway.orbit` answer against the private zone's answer (`crates/gateway-core/src/vpn_zone.rs` `gateway_answer`). The Gateway writes them in `Node` (including `doctor`) and `node.updated`, with the same `HealthStatus` and `HealthReason` vocabulary.

## Dependencies

- `orbit-hub-shared-operations` (this workspace, MIT).
- `serde`, `serde_json`: MIT OR Apache-2.0.
- `schemars` `=1.0.4` (MIT, <https://github.com/GREsau/schemars>), optional, behind the `schema` feature that only
  `orbit-hub-openapi` turns on. Pinned exactly, like `orbit-hub-shared-operations`: its output is published byte for
  byte in `docs/openapi.json`.
