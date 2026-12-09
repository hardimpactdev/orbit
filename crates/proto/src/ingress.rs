//! Orders for switching proxy targets and checking staged ingress Routes.

use serde::{Deserialize, Serialize};
use uuid::Uuid;

/// Check every hostname through public DNS for the marker installed by this relocation.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Watch {
    pub names: Vec<String>,
    pub check: Uuid,
}

/// Replace the upstream of one published proxy Route.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Switch {
    pub id: i64,
    pub upstream: String,
}
