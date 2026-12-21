//! The JSON Schemas of the wire types the operations name, for `orbit-gateway-openapi` only.
//!
//! The exporter publishes each schema [`register`] adds as the `components/schemas` entry of the
//! same name, so those components have one author: the Rust type. Native consumers build without
//! the `schema` feature and never compile this module.

use schemars::SchemaGenerator;

use crate::{ConnMe, ErrorBody, HeldSession, OperationRecord, wire::Data};

/// Register the operations' answer schemas. `orbit-hub-operations` registers the Hub's after these.
pub fn register(generator: &mut SchemaGenerator) {
    generator.subschema_for::<HeldSession>();
    generator.subschema_for::<Data<OperationRecord>>();
    generator.subschema_for::<ErrorBody>();
    generator.subschema_for::<ConnMe>();
}
