//! The JSON Schemas of the Hub's wire types, for `orbit-hub-openapi` only.
//!
//! The exporter publishes each schema [`register`] adds as the `components/schemas` entry of the
//! same name, after `orbit_hub_shared_operations::schema::register`'s. Native consumers build without
//! the `schema` feature and never compile this module.

use schemars::SchemaGenerator;

use crate::{
    BrokerHealth, DnsObservation, DnsResolutionHealth, InstanceResolution, KernelObservation,
    PrivateRouteHealth, ProjectDestination, RemoteControlToken, TimeObservation, WireGuardHealth,
};

/// Register the Hub operations' answer schemas and the shared Node observation components.
pub fn register(generator: &mut SchemaGenerator) {
    generator.subschema_for::<InstanceResolution>();
    generator.subschema_for::<ProjectDestination>();
    generator.subschema_for::<RemoteControlToken>();
    generator.subschema_for::<KernelObservation>();
    generator.subschema_for::<TimeObservation>();
    generator.subschema_for::<DnsObservation>();
    generator.subschema_for::<WireGuardHealth>();
    generator.subschema_for::<BrokerHealth>();
    generator.subschema_for::<DnsResolutionHealth>();
    generator.subschema_for::<PrivateRouteHealth>();
    generator.subschema_for::<crate::NodeRemoteControlStatus>();
    generator.subschema_for::<crate::NodeRemoteControlTerminalStatus>();
    generator.subschema_for::<crate::NodeDevices>();
    generator.subschema_for::<crate::DeviceToken>();
    generator.subschema_for::<crate::AgentDeviceNodes>();
}
