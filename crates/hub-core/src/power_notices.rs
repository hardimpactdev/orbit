//! Records local idle sleeps and wakes a node reports on `<prefix>.agent.<node>.power`, or over the message bus. The Hub
//! follows with its record and also reconciles from the node-state watch if a notice was lost.
//!
//! Only the Instance's own node may report it. A notice is safe to repeat and records a wake after Conn revocation.

use orbit_proto::{
    DefaultIdleSleepRequest, DefaultSleepPolicy, IdleSleepReply, IdleSleepRequest, PowerNotice,
    PowerNoticeReply, ask, subject,
};

use crate::{
    AppState,
    asks::Failure,
    node_requests::{NodeRequest, NodeRequests},
    operations::{conn, power},
};

pub async fn run(state: AppState) -> anyhow::Result<()> {
    let requests = subscribe(&state).await?;
    serve(state, requests).await
}

/// Subscribes to every node's power notices. The Hub subscribes during boot and serves after Operation recovery.
pub async fn subscribe(state: &AppState) -> anyhow::Result<NodeRequests> {
    NodeRequests::subscribe(&state.nats, subject::power_all(&state.subject_prefix)).await
}

/// Answers power notices on `requests` until the subscription ends.
pub async fn serve(state: AppState, requests: NodeRequests) -> anyhow::Result<()> {
    // The listener is served after Operation recovery marks interrupted holds revoking.
    let startup = state.clone();
    laravel::task::spawn(async move {
        if let Err(err) = conn::retry_revocations_after_restart(&startup).await {
            tracing::error!(%err, "load pending Conn revocations after restart");
        }
    });
    receive(&state, requests).await;
    anyhow::bail!("power notice subscription ended")
}

async fn receive(
    state: &AppState,
    mut requests: NodeRequests<impl futures::Stream<Item = async_nats::Message> + Unpin>,
) {
    requests.serve(32, |request| handle(state, request)).await;
}

/// The answer to a question or a notice.
#[derive(serde::Serialize)]
#[serde(untagged)]
enum Answer {
    Idle(IdleSleepReply),
    Notice(PowerNoticeReply),
}

async fn handle(state: &AppState, request: NodeRequest) -> anyhow::Result<()> {
    let answer = decide(state, &request.node, &request.payload).await;
    request.reply.json(&answer).await
}

async fn decide(state: &AppState, node: &str, payload: &[u8]) -> Answer {
    if let Ok(query) = serde_json::from_slice::<IdleSleepRequest>(payload) {
        Answer::Idle(idle_eligibility(node, query).await)
    } else if let Ok(query) = serde_json::from_slice::<DefaultIdleSleepRequest>(payload) {
        Answer::Idle(default_idle_eligibility(node, query).await)
    } else {
        Answer::Notice(answer(state, node, payload).await)
    }
}

/// Answers the nodes over the message bus from now on. As over NATS, only after Operation recovery.
pub fn answer_nodes(state: &AppState) {
    let app = state.clone();
    state.asks.on(ask::POWER, move |node: String, payload| {
        let state = app.clone();
        async move { Ok::<_, Failure>(decide(&state, &node, &payload).await) }
    });
}

pub async fn idle_eligibility(node: &str, request: IdleSleepRequest) -> IdleSleepReply {
    check_idle_eligibility(node, request.idle_instance_id, false).await
}

pub async fn default_idle_eligibility(
    node: &str,
    request: DefaultIdleSleepRequest,
) -> IdleSleepReply {
    check_idle_eligibility(node, request.idle_default_instance_id, true).await
}

async fn check_idle_eligibility(
    node: &str,
    instance_id: u64,
    default_only: bool,
) -> IdleSleepReply {
    use crate::{db, operations::instances};
    let Ok(id) = i64::try_from(instance_id) else {
        return IdleSleepReply {
            eligible: false,
            default_policy: default_only.then_some(DefaultSleepPolicy::Ineligible),
        };
    };
    if default_only {
        if instances::busy(id, &instances::busy_kinds()).await {
            return IdleSleepReply {
                eligible: false,
                default_policy: Some(DefaultSleepPolicy::Busy),
            };
        }
        return match db::instances::default_auto_sleep_policy(id, node).await {
            Ok(policy) => IdleSleepReply {
                eligible: policy == DefaultSleepPolicy::Eligible,
                default_policy: Some(policy),
            },
            Err(err) => {
                tracing::warn!(instance_id, default_only, %err, "read default idle sleep policy");
                IdleSleepReply {
                    eligible: false,
                    default_policy: None,
                }
            }
        };
    }
    let eligible = async {
        if instances::busy(id, &instances::busy_kinds()).await {
            return Ok(false);
        }
        db::instances::allows_idle_sleep(id, node).await
    }
    .await;
    IdleSleepReply {
        eligible: eligible.unwrap_or_else(|err| {
            tracing::warn!(instance_id, default_only, %err, "read idle sleep policy");
            false
        }),
        default_policy: None,
    }
}

/// The answer to one notice: `ok` once the record follows, or when it never can (an unknown Instance, another node's
/// Instance). A parse, revoke or database failure answers `ok: false`, so the node sends it again.
pub async fn answer(state: &AppState, node: &str, payload: &[u8]) -> PowerNoticeReply {
    let notice = match serde_json::from_slice::<PowerNotice>(payload) {
        Ok(notice) => notice,
        Err(err) => {
            tracing::warn!(%node, %err, "bad power notice");
            return PowerNoticeReply { ok: false };
        }
    };
    let Ok(id) = i64::try_from(notice.instance_id) else {
        return PowerNoticeReply { ok: true };
    };
    match power::follow_node(state, id, node, notice.power, notice.observed_at).await {
        Ok(()) => PowerNoticeReply { ok: true },
        Err(err) => {
            tracing::error!(%node, instance = notice.instance_id, %err, "record power notice");
            PowerNoticeReply { ok: false }
        }
    }
}

/// Corrects a missed notice from the latest node-state report, and applies what a macOS node observed over each VM's
/// state link: an open link makes the Instance `awake`, a closed one `asleep`, and its address and Remote Control status
/// follow. An Instance the report does not name keeps what it has, also when `instance_power` is empty. In-flight
/// Operations keep their locks.
pub async fn reconcile(state: &AppState, observed: &orbit_proto::state::NodeState) {
    use orbit_proto::PowerState;
    if observed.instance_power.is_empty() && observed.vm_observations.is_empty() {
        return;
    }
    let stored = match crate::db::instances::vm_states(&observed.node).await {
        Ok(stored) => stored,
        Err(error) => {
            tracing::warn!(node = %observed.node, %error, "read Instance power");
            return;
        }
    };
    for instance in stored {
        let id = instance.id;
        let vm = observed.vm_observations.get(&id.unsigned_abs());
        let power = observed
            .instance_power
            .get(&id.unsigned_abs())
            .copied()
            .or_else(|| {
                vm.map(|vm| {
                    if vm.running {
                        PowerState::Awake
                    } else {
                        PowerState::Asleep
                    }
                })
            });
        let Some(power) = power else {
            continue;
        };
        // A report older than the record's last change says nothing about it.
        if instance.updated_at > observed.observed_at {
            continue;
        }
        let desired = match power {
            PowerState::Asleep => crate::db::instances::power::ASLEEP,
            PowerState::Awake => crate::db::instances::power::AWAKE,
        };
        if instance.power != desired
            && let Err(error) =
                power::follow_node(state, id, &observed.node, power, observed.observed_at).await
        {
            tracing::debug!(node = %observed.node, instance_id = id, %error, "reconcile Instance power");
        }
        if let Some(vm) = vm {
            let ip = vm.ip.map(|ip| ip.to_string());
            let remote_control = vm.remote_control.as_str();
            if (instance.ip.as_deref(), instance.remote_control.as_deref())
                != (ip.as_deref(), Some(remote_control))
                && let Err(error) = crate::db::instances::set_vm_observation(
                    id,
                    ip.as_deref(),
                    remote_control,
                    chrono::Utc::now(),
                )
                .await
            {
                tracing::warn!(node = %observed.node, instance_id = id, %error, "record the VM observation");
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use chrono::Utc;
    use laravel::Application;
    use orbit_proto::PowerState;

    use super::*;
    use crate::{api::tests::state, db::instances as idb};

    fn notice(id: i64) -> Vec<u8> {
        serde_json::to_vec(&PowerNotice {
            instance_id: id.unsigned_abs(),
            power: PowerState::Awake,
            observed_at: Utc::now(),
        })
        .unwrap()
    }

    /// A node gets the same bytes over the bus as over NATS, whatever it sends.
    #[laravel::test(app = crate::testing::testing)]
    async fn the_bus_answers_what_nats_answers(app: Application) {
        let state = state(&app).await;
        answer_nodes(&state);
        let id = crate::testing::instance("shop").await;
        crate::db::set_nats_key("n1", "key").await.unwrap();
        for (payload, expected) in [
            (notice(id), r#"{"ok":true}"#),
            (b"synthetic-secret".to_vec(), r#"{"ok":false}"#),
            (
                serde_json::to_vec(&IdleSleepRequest {
                    idle_instance_id: id.unsigned_abs(),
                })
                .unwrap(),
                "",
            ),
            (
                serde_json::to_vec(&DefaultIdleSleepRequest {
                    idle_default_instance_id: id.unsigned_abs(),
                })
                .unwrap(),
                "",
            ),
        ] {
            let over_nats = serde_json::to_vec(&decide(&state, "n1", &payload).await).unwrap();
            let over_bus = state
                .asks
                .test_ask(ask::POWER, "n1", payload)
                .await
                .unwrap();
            assert_eq!(over_bus, over_nats);
            assert!(expected.is_empty() || over_bus == expected, "{over_bus:?}");
        }
        let stranger = state.asks.test_ask(ask::POWER, "n2", notice(id)).await;
        assert_eq!(stranger.unwrap_err().code, crate::asks::UNKNOWN_NODE);
    }

    #[laravel::test(app = crate::testing::testing)]
    async fn a_power_notice_with_a_foreign_inbox_cannot_wake_the_instance(app: Application) {
        let state = state(&app).await;
        let id = crate::db::schedules::tests::instance(idb::tests::project("shop").await).await;
        idb::set_status(id, idb::status::ACTIVE, Utc::now())
            .await
            .unwrap();
        idb::set_power(id, idb::power::ASLEEP, Utc::now())
            .await
            .unwrap();
        let host = idb::get(id).await.unwrap().unwrap().node;
        let host = crate::testing::wire(&host).await;
        let message = crate::node_requests::test_message(
            subject::power(&state.subject_prefix, &host),
            Some("_INBOX.other.abc"),
            notice(id),
        );
        let requests = NodeRequests::fixture(
            &state.nats,
            subject::power_all(&state.subject_prefix),
            [message],
        );
        receive(&state, requests).await;
        assert_eq!(
            idb::get(id).await.unwrap().unwrap().power,
            idb::power::ASLEEP
        );
    }

    #[laravel::test(app = crate::testing::testing)]
    async fn only_the_instances_node_records_its_wake(app: Application) {
        let state = state(&app).await;
        let i = crate::db::schedules::tests::instance(
            crate::db::instances::tests::project("shop").await,
        )
        .await;
        idb::set_status(i, idb::status::ACTIVE, Utc::now())
            .await
            .unwrap();
        let host = idb::get(i).await.unwrap().unwrap().node;
        idb::set_power(i, idb::power::ASLEEP, Utc::now())
            .await
            .unwrap();

        // Another node's word changes nothing, and is never sent again.
        assert!(answer(&state, "elsewhere", &notice(i)).await.ok);
        assert_eq!(
            idb::get(i).await.unwrap().unwrap().power,
            idb::power::ASLEEP
        );

        let asleep = serde_json::to_vec(&PowerNotice {
            instance_id: i.unsigned_abs(),
            power: PowerState::Asleep,
            observed_at: Utc::now(),
        })
        .unwrap();
        assert!(answer(&state, &host, &notice(i)).await.ok);
        assert_eq!(idb::get(i).await.unwrap().unwrap().power, idb::power::AWAKE);
        // A sleep notice that was delayed until after the wake cannot send the record backwards.
        assert!(answer(&state, &host, &asleep).await.ok);
        assert_eq!(idb::get(i).await.unwrap().unwrap().power, idb::power::AWAKE);
        // The next wake may arrive before its sleep, while Hub already records the Instance as awake.
        let delayed = serde_json::to_vec(&PowerNotice {
            instance_id: i.unsigned_abs(),
            power: PowerState::Asleep,
            observed_at: Utc::now(),
        })
        .unwrap();
        assert!(answer(&state, &host, &notice(i)).await.ok);
        assert!(answer(&state, &host, &delayed).await.ok);
        assert_eq!(idb::get(i).await.unwrap().unwrap().power, idb::power::AWAKE);

        assert!(
            answer(&state, &host, &notice(9999)).await.ok,
            "an unknown Instance"
        );
        assert!(
            !answer(&state, &host, b"{").await.ok,
            "unreadable: sent again"
        );
        // A node-state report repairs a missed idle-sleep notice.
        let report = serde_json::from_value(serde_json::json!({
            "node": host,
            "observed_at": Utc::now(),
            "roles": {},
            "tools": {},
            "settings": "",
            "instance_power": {i.to_string(): "asleep"},
        }))
        .unwrap();
        reconcile(&state, &report).await;
        assert_eq!(
            idb::get(i).await.unwrap().unwrap().power,
            idb::power::ASLEEP
        );
    }

    /// A macOS node's report that names only what each VM's state link said.
    fn vm_report(node: &str, observations: serde_json::Value) -> orbit_proto::state::NodeState {
        serde_json::from_value(serde_json::json!({
            "node": node,
            "observed_at": Utc::now(),
            "roles": {},
            "tools": {},
            "settings": "",
            "vm_observations": observations,
        }))
        .unwrap()
    }

    /// An active Instance on node `n1`, and that node.
    async fn active(slug: &str) -> (i64, String) {
        let id = crate::db::schedules::tests::instance(idb::tests::project(slug).await).await;
        idb::set_status(id, idb::status::ACTIVE, Utc::now())
            .await
            .unwrap();
        let node = idb::get(id).await.unwrap().unwrap().node;
        (id, node)
    }

    /// The `instance.updated` snapshots of Instance `id` queued since the last call.
    async fn instance_updates(state: &AppState, id: i64) -> Vec<serde_json::Value> {
        let mut updates = Vec::new();
        crate::realtime::drain(state, |subject, payload| {
            let event: serde_json::Value = serde_json::from_slice(&payload).unwrap();
            if subject.ends_with(".instance.updated") && event["data"]["id"] == id {
                updates.push(event["data"].clone());
            }
            std::future::ready(true)
        })
        .await;
        updates
    }

    #[laravel::test(app = crate::testing::testing)]
    async fn vm_observations_alone_set_power_ip_and_remote_control(app: Application) {
        let state = state(&app).await;
        let (id, node) = active("shop").await;
        let record = || async { idb::get(id).await.unwrap().unwrap() };
        assert_eq!(record().await.ip, None);
        assert_eq!(record().await.remote_control, None);

        // A report with an empty `instance_power` still applies the link's observation.
        let key = id.to_string();
        reconcile(
            &state,
            &vm_report(
                &node,
                serde_json::json!({key.clone(): {"running": true, "ip": "192.168.64.5", "remote_control": "ready"}}),
            ),
        )
        .await;
        let i = record().await;
        assert_eq!(i.power, idb::power::AWAKE);
        assert_eq!(i.ip.as_deref(), Some("192.168.64.5"));
        assert_eq!(
            i.remote_control.as_deref(),
            Some(idb::remote_control::READY)
        );

        // A closed link stops the VM.
        reconcile(
            &state,
            &vm_report(
                &node,
                serde_json::json!({key.clone(): {"running": false, "remote_control": "not_ready"}}),
            ),
        )
        .await;
        let i = record().await;
        assert_eq!(i.power, idb::power::ASLEEP);
        assert_eq!(i.ip, None);
        assert_eq!(
            i.remote_control.as_deref(),
            Some(idb::remote_control::NOT_READY)
        );

        // A new link wakes it again.
        reconcile(
            &state,
            &vm_report(
                &node,
                serde_json::json!({key: {"running": true, "remote_control": "not_ready"}}),
            ),
        )
        .await;
        assert_eq!(record().await.power, idb::power::AWAKE);

        // Another node's observation changes nothing.
        reconcile(
            &state,
            &vm_report("elsewhere", serde_json::json!({id.to_string(): {"running": false, "remote_control": "not_ready"}})),
        )
        .await;
        assert_eq!(record().await.power, idb::power::AWAKE);
    }

    #[laravel::test(app = crate::testing::testing)]
    async fn vm_observations_changing_only_ip_or_readiness_emit_instance_updated(app: Application) {
        let state = state(&app).await;
        let (id, node) = active("shop").await;
        let key = id.to_string();
        let observe = |ip: &str, ready: &str| {
            vm_report(
                &node,
                serde_json::json!({key.clone(): {"running": true, "ip": ip, "remote_control": ready}}),
            )
        };
        // The fixture's own changes are not the observation's.
        instance_updates(&state, id).await;
        reconcile(&state, &observe("192.168.64.5", "not_ready")).await;
        let updates = instance_updates(&state, id).await;
        assert_eq!(updates.len(), 1, "{updates:?}");
        assert_eq!(updates[0]["ip"], "192.168.64.5");
        assert_eq!(updates[0]["remote_control"], "not_ready");
        assert_eq!(updates[0]["power"], "awake");

        // The same observation again is no change.
        reconcile(&state, &observe("192.168.64.5", "not_ready")).await;
        assert!(instance_updates(&state, id).await.is_empty());

        // Only the address changes: the power stays awake and the record still announces it.
        reconcile(&state, &observe("192.168.64.6", "not_ready")).await;
        let updates = instance_updates(&state, id).await;
        assert_eq!(updates.len(), 1, "{updates:?}");
        assert_eq!(updates[0]["ip"], "192.168.64.6");

        // Only the readiness changes.
        reconcile(&state, &observe("192.168.64.6", "ready")).await;
        let updates = instance_updates(&state, id).await;
        assert_eq!(updates.len(), 1, "{updates:?}");
        assert_eq!(updates[0]["remote_control"], "ready");
        assert_eq!(updates[0]["ip"], "192.168.64.6");
    }

    #[laravel::test(app = crate::testing::testing)]
    async fn vm_observations_leave_an_instance_whose_link_never_opened_alone(app: Application) {
        let state = state(&app).await;
        let (linked, node) = active("shop").await;
        let never = idb::insert(
            &idb::NewInstance {
                project_id: idb::tests::project("blog").await,
                node: node.clone(),
                worker_node: None,
                name: "default".into(),
                branch: None,
                root: None,
                domain: None,
                source_instance_id: None,
                environment: Default::default(),
            },
            Utc::now(),
        )
        .await
        .unwrap()
        .id;
        idb::set_status(never, idb::status::ACTIVE, Utc::now())
            .await
            .unwrap();
        idb::set_power(never, idb::power::ASLEEP, Utc::now())
            .await
            .unwrap();
        instance_updates(&state, never).await;

        reconcile(
            &state,
            &vm_report(&node, serde_json::json!({linked.to_string(): {"running": false, "remote_control": "not_ready"}})),
        )
        .await;
        assert_eq!(
            idb::get(linked).await.unwrap().unwrap().power,
            idb::power::ASLEEP
        );
        let i = idb::get(never).await.unwrap().unwrap();
        assert_eq!(i.power, idb::power::ASLEEP, "it keeps its power");
        assert_eq!((i.ip, i.remote_control), (None, None));
        assert!(instance_updates(&state, never).await.is_empty());

        // An awake Instance without a link stays awake too.
        idb::set_power(never, idb::power::AWAKE, Utc::now())
            .await
            .unwrap();
        reconcile(
            &state,
            &vm_report(&node, serde_json::json!({linked.to_string(): {"running": false, "remote_control": "not_ready"}})),
        )
        .await;
        assert_eq!(
            idb::get(never).await.unwrap().unwrap().power,
            idb::power::AWAKE
        );
    }

    #[laravel::test(app = crate::testing::testing)]
    async fn default_idle_eligibility_only_approves_unexempt_active_linux_dev_defaults(
        app: Application,
    ) {
        let _state = state(&app).await;
        let now = Utc::now();
        let project = idb::tests::project("shop").await;
        let default_id = crate::db::schedules::tests::instance(project).await;
        let host = idb::get(default_id).await.unwrap().unwrap().node;
        idb::set_status(default_id, idb::status::ACTIVE, now)
            .await
            .unwrap();

        // Active authoritative development default is eligible on its own node only.
        let reply = default_idle_eligibility(
            &host,
            DefaultIdleSleepRequest {
                idle_default_instance_id: default_id.unsigned_abs(),
            },
        )
        .await;
        assert!(reply.eligible);
        assert_eq!(reply.default_policy, Some(DefaultSleepPolicy::Eligible));

        let wrong_node = default_idle_eligibility(
            "other-node",
            DefaultIdleSleepRequest {
                idle_default_instance_id: default_id.unsigned_abs(),
            },
        )
        .await;
        assert!(!wrong_node.eligible);
        assert_eq!(
            wrong_node.default_policy,
            Some(DefaultSleepPolicy::Ineligible)
        );

        // Explicit never_sleep reports Exempt (not Eligible, Busy, or Ineligible).
        idb::set_never_sleep(default_id, Some(true), now)
            .await
            .unwrap();
        let exempt = default_idle_eligibility(
            &host,
            DefaultIdleSleepRequest {
                idle_default_instance_id: default_id.unsigned_abs(),
            },
        )
        .await;
        assert!(!exempt.eligible);
        assert_eq!(exempt.default_policy, Some(DefaultSleepPolicy::Exempt));

        // Busy default reports Busy (never Exempt) while an Operation holds it.
        let busy_op = crate::operations::record(
            &host,
            crate::operations::instances::DEPLOY,
            serde_json::json!({"instance_id": default_id}),
        )
        .await
        .unwrap();
        let busy = default_idle_eligibility(
            &host,
            DefaultIdleSleepRequest {
                idle_default_instance_id: default_id.unsigned_abs(),
            },
        )
        .await;
        assert!(!busy.eligible);
        assert_eq!(busy.default_policy, Some(DefaultSleepPolicy::Busy));
        let mut finished = busy_op;
        finished.status = crate::db::Status::Succeeded;
        finished.finished_at = Some(now);
        crate::db::finish_operation(&finished).await.unwrap();

        idb::set_never_sleep(default_id, None, now).await.unwrap();
        let cleared = default_idle_eligibility(
            &host,
            DefaultIdleSleepRequest {
                idle_default_instance_id: default_id.unsigned_abs(),
            },
        )
        .await;
        assert!(cleared.eligible);
        assert_eq!(cleared.default_policy, Some(DefaultSleepPolicy::Eligible));

        // Feature copy (name != default) is Ineligible (never Exempt) under DefaultIdleSleepRequest,
        // even though global IdleSleepRequest would allow it.
        let feature = idb::insert(
            &idb::NewInstance {
                project_id: project,
                node: host.clone(),
                worker_node: None,
                name: "feat-work".into(),
                branch: Some("feat".into()),
                root: None,
                domain: None,
                source_instance_id: Some(default_id),
                environment: Default::default(),
            },
            now,
        )
        .await
        .unwrap();
        idb::set_status(feature.id, idb::status::ACTIVE, now)
            .await
            .unwrap();
        assert!(
            idle_eligibility(
                &host,
                IdleSleepRequest {
                    idle_instance_id: feature.id.unsigned_abs(),
                },
            )
            .await
            .eligible
        );
        let feat_reply = default_idle_eligibility(
            &host,
            DefaultIdleSleepRequest {
                idle_default_instance_id: feature.id.unsigned_abs(),
            },
        )
        .await;
        assert!(!feat_reply.eligible);
        assert_eq!(
            feat_reply.default_policy,
            Some(DefaultSleepPolicy::Ineligible)
        );

        // Production Instance is Ineligible (never Exempt) under DefaultIdleSleepRequest.
        let prod = idb::insert(
            &idb::NewInstance {
                project_id: project,
                node: host.clone(),
                worker_node: None,
                name: "production".into(),
                branch: Some("main".into()),
                root: None,
                domain: Some("shop.example".into()),
                source_instance_id: None,
                environment: Default::default(),
            },
            now,
        )
        .await
        .unwrap();
        idb::set_production(
            prod.id,
            default_id,
            "main",
            "1111111111111111111111111111111111111111",
            now,
        )
        .await
        .unwrap();
        idb::set_status(prod.id, idb::status::ACTIVE, now)
            .await
            .unwrap();
        let prod_reply = default_idle_eligibility(
            &host,
            DefaultIdleSleepRequest {
                idle_default_instance_id: prod.id.unsigned_abs(),
            },
        )
        .await;
        assert!(!prod_reply.eligible);
        assert_eq!(
            prod_reply.default_policy,
            Some(DefaultSleepPolicy::Ineligible)
        );

        // macOS VM Instance (in instance_vm_templates) is Ineligible (never Exempt).
        idb::set_vm_template(default_id, "macos-base")
            .await
            .unwrap();
        let vm_reply = default_idle_eligibility(
            &host,
            DefaultIdleSleepRequest {
                idle_default_instance_id: default_id.unsigned_abs(),
            },
        )
        .await;
        assert!(!vm_reply.eligible);
        assert_eq!(
            vm_reply.default_policy,
            Some(DefaultSleepPolicy::Ineligible)
        );
    }
}
