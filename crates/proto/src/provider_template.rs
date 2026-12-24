//! Sealed orders for an operator's single Mac template converge.
//! No order accepts a path, command or package list. The provider CLIs come
//! only from the Hub's approved set ([`crate::provider_cli::ApprovedSet`]).

use serde::{Deserialize, Serialize};
use uuid::Uuid;

/// The target recorded in the Operation before inspection.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Target {
    pub node: String,
    pub name: String,
    pub recipe_revision: String,
    /// The provider CLI releases the template installs and verifies.
    pub provider_clis: crate::provider_cli::ApprovedSet,
    pub max_concurrent_vms: u8,
}

/// Read-only inspection must verify the local recipe and resolve one stopped VM.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Inspect {
    pub operation_id: Uuid,
    pub target: Target,
}

/// The native refresh and its recovery both address the inspected VMPal UUID.
/// Recheck identity, stopped state and actual host occupancy under the Mac's
/// VM lock before boot. Count work and verification clones against the cap.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Refresh {
    pub request: Inspect,
    pub template_id: Uuid,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct Inspection {
    pub refresh: Refresh,
    pub stopped: bool,
    pub running_vms: u32,
}

/// A cleanup acknowledgement fences this operation against late delivery,
/// finishes promotion or rollback, and verifies both ephemeral clones gone
/// from VMPal. Reconciliation may only fence and clean up, never boot a VM.
#[derive(Debug, Serialize, Deserialize)]
pub struct Receipt {
    pub refresh: Refresh,
    pub verified_and_promoted: bool,
    pub cleanup_confirmed: bool,
    pub running_clones: u32,
}
