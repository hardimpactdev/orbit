//! Keeps the node's own copy of its AI router access as the Hub has it, and asks for the credential of an Instance.

use std::time::Duration;

use orbit_agent::bus::Bus;
use orbit_ai_forwarder::{Access, CredentialDecision, CredentialRequest, Snapshot};
use orbit_bus_proto::fleet::Notice;
use orbit_proto::ask;

/// How long a node waits for a router key the Hub still has to create before it asks again.
const PENDING_KEY: Duration = Duration::from_secs(15);
/// How long the Hub may take to issue a credential.
const CREDENTIAL: Duration = Duration::from_secs(10);

/// Keeps `access` equal to the Hub's record. What the node holds stays in use while the Hub or the bus is away.
pub(crate) async fn follow(bus: &Bus, access: &Access) {
    bus.follow(Notice::ModelAccess, ask::MODEL_ACCESS, |state: Snapshot| {
        let complete = access.replace(state);
        std::future::ready(Ok((!complete).then_some(PENDING_KEY)))
    })
    .await;
}

/// The Instance's current credential, from a blocking thread. The Hub issues one on the first request and keeps a revoked
/// Instance revoked.
#[cfg_attr(target_os = "linux", allow(dead_code))]
pub(crate) fn credential(bus: &Bus, instance_id: i64) -> CredentialDecision {
    let request = CredentialRequest { instance_id };
    bus.ask_blocking(ask::MODEL_CREDENTIAL, &request, CREDENTIAL)
        .unwrap_or(CredentialDecision::Unavailable)
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use orbit_ai_forwarder::{Admission, InstanceCredential};
    use serde_json::json;

    use super::*;
    use crate::test_bus::{Fleet, within};

    /// The Hub revoked an Instance while the node could not hear it. The node refuses it as soon as it is back, and a
    /// node that never got an answer lets nobody in.
    #[tokio::test(flavor = "multi_thread")]
    async fn an_instance_revoked_while_the_node_was_away_is_refused_after_the_reconnect() {
        let fleet = Fleet::new("mini").await;
        let key = InstanceCredential::new(format!("instance-7.{}", "A".repeat(43)));
        let listed = Arc::new(Mutex::new(json!({"7": key.digest()})));
        let revision = Arc::new(Mutex::new(0));
        fleet.on(ask::MODEL_ACCESS, {
            let listed = Arc::clone(&listed);
            move |_| {
                let mut revision = revision.lock().unwrap();
                *revision += 1;
                Ok(json!({
                    "version": {"hub": uuid::Uuid::from_u128(1), "revision": *revision},
                    "origin": null, "models": true, "router": null, "router_pending": false,
                    "credentials": *listed.lock().unwrap(), "instances": [7],
                }))
            }
        });
        let access = Arc::new(Access::default());
        assert_eq!(access.admit(&key), Admission::Unavailable);
        let following = {
            let (bus, access) = (fleet.agent(), Arc::clone(&access));
            tokio::spawn(async move { follow(&bus, &access).await })
        };
        within(|| access.admit(&key) == Admission::Admitted(7)).await;
        fleet.stop_hub().await;
        *listed.lock().unwrap() = json!({});
        assert_eq!(
            access.admit(&key),
            Admission::Admitted(7),
            "the Hub is away"
        );
        fleet.restart_hub().await;
        within(|| access.admit(&key) == Admission::Refused).await;
        // While both are there, a notice is enough.
        *listed.lock().unwrap() = json!({"7": key.digest()});
        fleet.notify(Notice::ModelAccess).await;
        within(|| access.admit(&key) == Admission::Admitted(7)).await;
        following.abort();
    }
}
