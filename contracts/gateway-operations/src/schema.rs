//! The JSON Schemas of the wire types the operations name, for `orbit-gateway-openapi` only.
//!
//! The exporter publishes each schema [`register`] adds as the `components/schemas` entry of the
//! same name, so those components have one author: the Rust type. Native consumers build without
//! the `schema` feature and never compile this module.

use schemars::SchemaGenerator;

use crate::{
    BrokerHealth, ConnMe, DnsObservation, DnsResolutionHealth, ErrorBody, HeldSession,
    InstanceResolution, KernelObservation, OperationRecord, PrivateRouteHealth, ProjectDestination,
    RemoteControlToken, TimeObservation, WireGuardHealth, wire::Data,
};

/// Register the operations' answer schemas and the shared Node observation components.
pub fn register(generator: &mut SchemaGenerator) {
    generator.subschema_for::<HeldSession>();
    generator.subschema_for::<Data<OperationRecord>>();
    generator.subschema_for::<ErrorBody>();
    generator.subschema_for::<ConnMe>();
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
}
