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
    #[serde(flatten)]
    pub install: Install,
    pub max_concurrent_vms: u8,
}

/// What the refresh installs, as one member of the target.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Install {
    /// The provider CLI releases the template installs and verifies.
    ProviderClis(Box<crate::provider_cli::ApprovedSet>),
    /// The recipe digest a Hub from before the approved set recorded. Such a refresh is never started. It stays
    /// readable, unchanged, so that one still open across the upgrade can be fenced and cleaned up.
    RecipeSha256(String),
}

impl Target {
    /// The approved releases to install, for a refresh that may start.
    #[must_use]
    pub fn provider_clis(&self) -> Option<&crate::provider_cli::ApprovedSet> {
        match &self.install {
            Install::ProviderClis(set) => Some(set.as_ref()).filter(|set| set.validate().is_ok()),
            Install::RecipeSha256(_) => None,
        }
    }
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

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn a_refresh_recorded_before_the_approved_set_stays_readable_and_unchanged() {
        let recorded = json!({
            "request": {
                "operation_id": Uuid::from_u128(1),
                "target": {
                    "node": "mac", "name": "base", "recipe_revision": "v1",
                    "recipe_sha256": "ab".repeat(32), "max_concurrent_vms": 2,
                },
            },
            "template_id": Uuid::from_u128(2),
        });
        let refresh: Refresh = serde_json::from_value(recorded.clone()).unwrap();
        assert_eq!(json!(refresh), recorded);
        // It names no releases, so nothing can start it.
        assert_eq!(refresh.request.target.provider_clis(), None);

        let mut target = refresh.request.target;
        let set = crate::provider_cli::ApprovedSet::core();
        target.install = Install::ProviderClis(Box::new(set.clone()));
        let sent = json!(target);
        assert_eq!(sent["provider_clis"], json!(set));
        assert!(sent.get("recipe_sha256").is_none());
        assert_eq!(serde_json::from_value::<Target>(sent).unwrap(), target);
    }
}
