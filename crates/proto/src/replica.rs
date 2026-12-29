//! A development replica generation belongs to exactly one Operation. No paths or device names
//! come from clients. Incus websocket capabilities travel sealed to the receiving node.
use std::net::Ipv4Addr;

use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::nested_fleet::NestedFleet;

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
pub struct Plan {
    pub generation: Uuid,
    pub source: String,
    pub destination: String,
    pub instance_id: u64,
    pub snapshot: String,
    pub source_ip: Ipv4Addr,
    pub destination_ip: Option<Ipv4Addr>,
    pub port: u16,
    pub nested: Option<NestedFleet>,
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq, Ord, PartialOrd)]
#[serde(rename_all = "snake_case")]
pub enum Part {
    Container,
    Inner,
}

impl Plan {
    pub fn parts(&self) -> impl Iterator<Item = Part> {
        std::iter::once(Part::Container).chain(self.nested.as_ref().map(|_| Part::Inner))
    }
}

/// A digest of each snapshot's Incus identity and metadata, not just its mutable name.
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
pub struct Identity {
    pub container: String,
    pub inner: Option<String>,
}

impl Identity {
    #[must_use]
    pub fn complete(&self, nested: bool) -> bool {
        let digest = |v: &str| v.len() == 64 && v.bytes().all(|b| b.is_ascii_hexdigit());
        digest(&self.container)
            && self.inner.is_some() == nested
            && self.inner.as_deref().is_none_or(digest)
    }
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
pub struct Verified {
    pub generation: Uuid,
    pub identity: Identity,
}

#[must_use]
pub fn container(generation: Uuid) -> String {
    format!("replica-{}-build", generation.simple())
}

#[must_use]
pub fn volume(generation: Uuid) -> String {
    format!("inner-{}", generation.simple())
}

impl Verified {
    #[must_use]
    pub fn container(&self) -> String {
        container(self.generation)
    }

    #[must_use]
    pub fn volume(&self) -> String {
        volume(self.generation)
    }
}

/// Absence on the wire always selects the single-snapshot protocol.
#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum InnerTransfer {
    ZfsRefresh,
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum RootTransfer {
    StageRefresh,
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(untagged)]
pub enum Probe {
    Address(Ipv4Addr),
    Extended {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        address: Option<Ipv4Addr>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        root_transfer: Option<RootTransfer>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        inner_transfer: Option<InnerTransfer>,
        /// The destination accepts an inner stage that also holds other destinations' seeds.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        inner_ancestors: bool,
    },
}

/// How long an order waited for its node's host-wide ZFS volume lock, and how long it held it, over all its volume
/// operations.
#[derive(Clone, Copy, Debug, Default, Deserialize, Serialize, PartialEq, Eq)]
pub struct ZfsLock {
    #[serde(default)]
    pub wait_ms: u64,
    #[serde(default)]
    pub hold_ms: u64,
}

impl ZfsLock {
    #[must_use]
    pub fn is_zero(&self) -> bool {
        *self == Self::default()
    }

    /// Both together; absent sides count as nothing.
    #[must_use]
    pub fn sum(a: Option<Self>, b: Option<Self>) -> Self {
        let (a, b) = (a.unwrap_or_default(), b.unwrap_or_default());
        Self {
            wait_ms: a.wait_ms.saturating_add(b.wait_ms),
            hold_ms: a.hold_ms.saturating_add(b.hold_ms),
        }
    }
}

#[derive(Debug, Deserialize, Serialize)]
pub struct Offer {
    pub operation: String,
    pub sealed: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub inner_transfer: Option<InnerTransfer>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub stage_inner: bool,
    /// The source keeps one inner stage for all destinations. An older source makes one per destination.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub shared_stage: bool,
    /// Telemetry for the Hub only; the receiving node gets the offer without it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub zfs_lock: Option<ZfsLock>,
}

/// A local preparation receipt. It grants no access to the source.
#[derive(Debug, Deserialize, Serialize, PartialEq, Eq)]
pub struct StagedInner {
    pub generation: Uuid,
    pub inner_transfer: Option<InnerTransfer>,
    pub snapshot_digest: String,
    /// Telemetry for the Hub only, no part of what the receipt binds.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub zfs_lock: Option<ZfsLock>,
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(tag = "step", rename_all = "snake_case")]
pub enum Step {
    Probe {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        root_transfer: Option<RootTransfer>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        inner_transfer: Option<InnerTransfer>,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        inner_ancestors: bool,
    },
    Inspect,
    Offer {
        part: Part,
        recipient: String,
        expected: Identity,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        inner_transfer: Option<InnerTransfer>,
        /// For an older source only: the earlier seed its per-destination stage prefers.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        inner_base_snapshot: Option<String>,
        /// The last verified seed of every enabled destination, for the source's shared stage to keep.
        /// Absence selects the single-snapshot protocol on a source with a shared stage.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        inner_ancestors: Option<Vec<String>>,
    },
    // Only sent when the container offer explicitly supports separate staging.
    StageInner {
        expected: Identity,
        /// As in [`Step::Offer`].
        inner_base_snapshot: Option<String>,
        /// As in [`Step::Offer`].
        #[serde(default, skip_serializing_if = "Option::is_none")]
        inner_ancestors: Option<Vec<String>>,
    },
    OfferStagedInner {
        recipient: String,
        staged: StagedInner,
    },
    Pull {
        part: Part,
        offer: Offer,
    },
    // A downgraded receiver must reject the entire order.
    PullRootRefresh {
        offer: Offer,
    },
    RemoveRootStage,
    PullInnerRefresh {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        offer: Option<Offer>,
        /// The destination's last verified seed, which its stage keeps beside the received one.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        inner_base_snapshot: Option<String>,
    },
    Finish {
        part: Part,
        operation: String,
    },

    Verify,
    /// Removes the per-destination source stage of an older agent. The wire name is what older Hubs send for
    /// that stage, so no order of theirs can name the shared one.
    #[serde(rename = "cleanup_source_stage")]
    CleanupLegacySourceStage,
    CleanupSharedSourceStage,
    CleanupDestinationStage,
    Cleanup {
        staging: bool,
        expected: Option<Identity>,
    },
}

impl Step {
    /// The end of `plan` that carries the step out.
    #[must_use]
    pub fn end<'a>(&self, plan: &'a Plan) -> &'a str {
        match self {
            Self::Probe { .. }
            | Self::PullRootRefresh { .. }
            | Self::RemoveRootStage
            | Self::PullInnerRefresh { .. }
            | Self::CleanupDestinationStage
            | Self::Pull { .. }
            | Self::Verify
            | Self::Cleanup { staging: false, .. } => &plan.destination,
            _ => &plan.source,
        }
    }
}

#[derive(Debug, Deserialize, Serialize)]
pub struct Order {
    /// Who carries the step out, as its agent knows itself on the wire. Neither a node's name nor its label in the plan says that:
    /// a node can get another name while its agent runs.
    pub node: String,
    /// Its ends have the labels that the agents keep on their stages. A label never changes and is never another node's.
    pub plan: Plan,
    pub action: Step,
}

impl Order {
    /// Whether the agent that is `node` on the wire carries the step out.
    #[must_use]
    pub fn is_for(&self, node: &str) -> bool {
        self.node == node
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{Value, json};

    #[test]
    fn separate_staging_is_opt_in_in_both_upgrade_directions() {
        #[derive(Deserialize)]
        struct PreviousOffer {
            #[serde(default)]
            concurrent_parts: bool,
        }

        let old = json!({"operation":"op","sealed":"ticket"});
        let mut offer: Offer = serde_json::from_value(old.clone()).unwrap();
        assert!(!offer.stage_inner);
        assert_eq!(json!(offer), old);
        let mut concurrent = old;
        concurrent["concurrent_parts"] = json!(true);
        assert!(
            !serde_json::from_value::<Offer>(concurrent)
                .unwrap()
                .stage_inner
        );

        offer.stage_inner = true;
        let wire = json!(offer);
        assert_eq!(wire["stage_inner"], true);
        assert!(
            !serde_json::from_value::<PreviousOffer>(wire)
                .unwrap()
                .concurrent_parts
        );
    }

    #[test]
    fn zfs_lock_stats_are_optional_in_both_upgrade_directions() {
        #[derive(Deserialize, Serialize)]
        struct PreviousOffer {
            operation: String,
            sealed: String,
        }
        #[derive(Deserialize, Serialize)]
        struct PreviousStaged {
            generation: Uuid,
            inner_transfer: Option<InnerTransfer>,
            snapshot_digest: String,
        }

        let offer = json!({"operation":"op","sealed":"ticket"});
        let staged =
            json!({"generation":Uuid::nil(),"inner_transfer":"zfs_refresh","snapshot_digest":"d"});
        let old: Offer = serde_json::from_value(offer.clone()).unwrap();
        assert_eq!(old.zfs_lock, None);
        assert_eq!(json!(old), offer);
        let old: StagedInner = serde_json::from_value(staged.clone()).unwrap();
        assert_eq!(old.zfs_lock, None);
        assert_eq!(json!(old), staged);

        let lock = json!({"wait_ms":12,"hold_ms":340});
        let stats = Some(ZfsLock {
            wait_ms: 12,
            hold_ms: 340,
        });
        let mut timed = offer.clone();
        timed["zfs_lock"] = lock.clone();
        let new: Offer = serde_json::from_value(timed.clone()).unwrap();
        assert_eq!(new.zfs_lock, stats);
        assert_eq!(json!(new), timed);
        let previous: PreviousOffer = serde_json::from_value(timed).unwrap();
        assert_eq!(json!(previous), offer);
        let mut timed = staged.clone();
        timed["zfs_lock"] = lock;
        let new: StagedInner = serde_json::from_value(timed.clone()).unwrap();
        assert_eq!(new.zfs_lock, stats);
        assert_eq!(json!(new), timed);
        let previous: PreviousStaged = serde_json::from_value(timed).unwrap();
        assert_eq!(json!(previous), staged);
    }

    #[test]
    fn replica_offer_hint_is_optional_in_both_upgrade_directions() {
        #[derive(Deserialize, Serialize)]
        #[serde(tag = "step", rename_all = "snake_case")]
        enum PreviousStep {
            Offer {
                part: Part,
                recipient: String,
                expected: Identity,
                inner_transfer: Option<InnerTransfer>,
            },
        }

        let old = json!({"step":"offer","part":"inner","recipient":"key",
            "expected":{"container":"c","inner":"i"},"inner_transfer":"zfs_refresh"});
        let decoded: Step = serde_json::from_value(old.clone()).unwrap();
        assert_eq!(json!(decoded), old);

        let mut extended = old.clone();
        extended["inner_base_snapshot"] = json!(format!("seed-{}", "a".repeat(40)));
        let decoded: Step = serde_json::from_value(extended.clone()).unwrap();
        assert_eq!(json!(decoded), extended);
        let previous: PreviousStep = serde_json::from_value(extended).unwrap();
        assert_eq!(json!(previous), old);
    }

    #[test]
    fn a_shared_source_stage_is_opt_in_and_never_named_by_an_older_peer() {
        #[derive(Debug, Deserialize, Serialize, PartialEq)]
        #[serde(tag = "step", rename_all = "snake_case")]
        enum PreviousStep {
            Probe {
                inner_transfer: Option<InnerTransfer>,
            },
            StageInner {
                expected: Identity,
                inner_base_snapshot: Option<String>,
            },
            PullInnerRefresh {
                offer: Option<Value>,
            },
            CleanupSourceStage,
        }

        // An older Hub's orders decode without the shared protocol and encode unchanged.
        let expected = json!({"container":"c","inner":"i"});
        for (old, shared, value) in [
            (
                json!({"step":"probe","inner_transfer":"zfs_refresh"}),
                "inner_ancestors",
                json!(true),
            ),
            (
                json!({"step":"stage_inner","expected":expected,"inner_base_snapshot":null}),
                "inner_ancestors",
                json!(["seed-aaaaaaa", "seed-bbbbbbb"]),
            ),
            (
                json!({"step":"pull_inner_refresh","offer":{"operation":"op","sealed":"ticket"}}),
                "inner_base_snapshot",
                json!("seed-aaaaaaa"),
            ),
        ] {
            let decoded: Step = serde_json::from_value(old.clone()).unwrap();
            assert!(!matches!(
                decoded,
                Step::StageInner {
                    inner_ancestors: Some(_),
                    ..
                } | Step::Probe {
                    inner_ancestors: true,
                    ..
                }
            ));
            assert_eq!(json!(decoded), old);
            // An older agent reads the extended order as its own.
            let mut extended = old.clone();
            extended[shared] = value;
            let decoded: Step = serde_json::from_value(extended.clone()).unwrap();
            assert_eq!(json!(decoded), extended);
            let previous: PreviousStep = serde_json::from_value(extended).unwrap();
            assert_eq!(previous, serde_json::from_value(old).unwrap());
        }

        // An older Hub's cleanup means its per-destination stage. An older agent refuses the shared one.
        let old = json!(PreviousStep::CleanupSourceStage);
        assert!(matches!(
            serde_json::from_value(old.clone()).unwrap(),
            Step::CleanupLegacySourceStage
        ));
        assert_eq!(json!(Step::CleanupLegacySourceStage), old);
        assert!(
            serde_json::from_value::<PreviousStep>(json!(Step::CleanupSharedSourceStage)).is_err()
        );

        let mut offer = json!({"operation":"op","sealed":"ticket","stage_inner":true});
        assert!(
            !serde_json::from_value::<Offer>(offer.clone())
                .unwrap()
                .shared_stage
        );
        offer["shared_stage"] = json!(true);
        assert_eq!(
            json!(serde_json::from_value::<Offer>(offer.clone()).unwrap()),
            offer
        );
        let probe = json!({"address":"192.168.42.11","inner_transfer":"zfs_refresh"});
        let Probe::Extended {
            inner_ancestors, ..
        } = serde_json::from_value(probe).unwrap()
        else {
            panic!()
        };
        assert!(!inner_ancestors);
    }

    #[test]
    fn old_peers_ignore_requests_but_cannot_accept_a_refresh_or_stage_removal() {
        #[derive(Deserialize)]
        #[serde(tag = "step", rename_all = "snake_case")]
        enum OldStep {
            Probe,
            Offer,
            Pull,
            Cleanup,
        }

        let old = json!({"step":"probe"});
        let decoded: Step = serde_json::from_value(old.clone()).unwrap();
        assert!(matches!(
            decoded,
            Step::Probe {
                root_transfer: None,
                inner_transfer: None,
                inner_ancestors: false,
            }
        ));
        assert_eq!(json!(decoded), old);
        for step in ["probe", "offer"] {
            let extended =
                json!({"step":step,"root_transfer":"stage_refresh","inner_transfer":"zfs_refresh"});
            assert!(serde_json::from_value::<OldStep>(extended).is_ok());
        }
        let offer: Offer =
            serde_json::from_value(json!({"operation":"op","sealed":"ticket"})).unwrap();
        assert!(offer.inner_transfer.is_none());
        assert_eq!(json!(offer), json!({"operation":"op","sealed":"ticket"}));
        for step in [
            Step::RemoveRootStage,
            Step::PullRootRefresh {
                offer: serde_json::from_value(json!(offer)).unwrap(),
            },
            Step::CleanupLegacySourceStage,
            Step::CleanupSharedSourceStage,
            Step::CleanupDestinationStage,
            Step::PullInnerRefresh {
                offer: Some(offer),
                inner_base_snapshot: None,
            },
        ] {
            assert!(serde_json::from_value::<OldStep>(json!(step)).is_err());
        }
    }
}
