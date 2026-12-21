//! Records local idle sleeps and wakes a node reports on `<prefix>.agent.<node>.power`. The Gateway
//! follows with its record and also reconciles from the node-state watch if a notice was lost.
//!
//! Only the Instance's own node may report it. A notice is safe to repeat and records a wake after Conn revocation.

use orbit_proto::{
    DefaultIdleSleepRequest, DefaultSleepPolicy, IdleSleepReply, IdleSleepRequest, PowerNotice,
    PowerNoticeReply, subject,
};

use crate::{
    AppState,
    node_requests::{NodeRequest, NodeRequests},
    operations::{conn, power},
};

pub async fn run(state: AppState) -> anyhow::Result<()> {
    let requests = subscribe(&state).await?;
    serve(state, requests).await
}

/// Subscribes to every node's power notices. The Gateway subscribes during boot and serves after Operation recovery.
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

async fn handle(state: &AppState, request: NodeRequest) -> anyhow::Result<()> {
    if let Ok(query) = serde_json::from_slice::<IdleSleepRequest>(&request.payload) {
        request
            .reply
            .json(&idle_eligibility(&request.node, query).await)
            .await
    } else if let Ok(query) = serde_json::from_slice::<DefaultIdleSleepRequest>(&request.payload) {
        request
            .reply
            .json(&default_idle_eligibility(&request.node, query).await)
            .await
    } else {
        request
            .reply
            .json(&answer(state, &request.node, &request.payload).await)
            .await
    }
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
            Ok(DefaultSleepPolicy::Eligible) => {
                match db::instances::idle_sleep_target(id, node).await {
                    Ok(Some(target)) => match crate::extensions::idle_sleep_decision(
                        id,
                        target.project_id,
                        &target.name,
                    )
                    .await
                    {
                        Ok(orbit_extension::IdleSleepDecision::Exempt) => IdleSleepReply {
                            eligible: false,
                            default_policy: Some(DefaultSleepPolicy::Exempt),
                        },
                        Ok(_) => IdleSleepReply {
                            eligible: true,
                            default_policy: Some(DefaultSleepPolicy::Eligible),
                        },
                        Err(err) => {
                            tracing::warn!(
                                instance_id,
                                default_only,
                                %err,
                                "read extension idle sleep policy"
                            );
                            IdleSleepReply {
                                eligible: false,
                                default_policy: None,
                            }
                        }
                    },
                    Ok(None) => IdleSleepReply {
                        eligible: false,
                        default_policy: Some(DefaultSleepPolicy::Ineligible),
                    },
                    Err(err) => {
                        tracing::warn!(instance_id, default_only, %err, "read idle sleep target");
                        IdleSleepReply {
                            eligible: false,
                            default_policy: None,
                        }
                    }
                }
            }
            Ok(policy) => IdleSleepReply {
                eligible: false,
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
            return Ok::<_, String>(false);
        }
        let Some(target) = db::instances::idle_sleep_target(id, node)
            .await
            .map_err(|err| err.to_string())?
        else {
            return Ok(false);
        };
        let decision = crate::extensions::idle_sleep_decision(id, target.project_id, &target.name)
            .await
            .map_err(|err| err.to_string())?;
        let exempt_by_task = match decision {
            orbit_extension::IdleSleepDecision::Exempt => true,
            orbit_extension::IdleSleepDecision::Terminal => false,
            orbit_extension::IdleSleepDecision::Unrelated => {
                // When the tasks extension is registered, its `task_instances` table is authoritative
                // for whether a restricted guest belongs to an active task: once a task completes or
                // is cancelled (`store::end` removes its `task_instances` row), the instance is no
                // longer exempt. When no tasks extension is registered (e.g. core-only unit tests),
                // keep restricted guests exempt by default.
                target.restricted && crate::extensions::registry().find("tasks").is_none()
            }
            _ => true,
        };
        Ok(!target.never_sleep && !exempt_by_task)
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

/// Corrects a missed notice from the latest node-state report. In-flight Operations keep their locks.
pub async fn reconcile(state: &AppState, observed: &orbit_proto::state::NodeState) {
    use orbit_proto::PowerState;
    if observed.instance_power.is_empty() {
        return;
    }
    let rows = async {
        crate::db::sql("SELECT id, power FROM instances WHERE node = ?1 AND status = 'active'")?
            .bind(&observed.node)
            .select()
            .await
    }
    .await;
    let rows = match rows {
        Ok(rows) => rows,
        Err(error) => {
            tracing::warn!(node = %observed.node, %error, "read Instance power");
            return;
        }
    };
    for row in rows {
        let (Ok(id), Ok(stored)) = (row.try_get::<i64>(0), row.try_get::<String>(1)) else {
            continue;
        };
        let Some(&power) = observed.instance_power.get(&id.unsigned_abs()) else {
            continue;
        };
        let desired = match power {
            PowerState::Asleep => crate::db::instances::power::ASLEEP,
            PowerState::Awake => crate::db::instances::power::AWAKE,
        };
        if stored != desired
            && let Err(error) =
                power::follow_node(state, id, &observed.node, power, observed.observed_at).await
        {
            tracing::debug!(node = %observed.node, instance_id = id, %error, "reconcile Instance power");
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
        // The next wake may arrive before its sleep, while Gateway already records the Instance as awake.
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
