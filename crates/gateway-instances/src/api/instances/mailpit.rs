//! Admits a development Instance's Mailpit setup and sends it to the node agent.

use axum::{extract::Path, response::Response};
use laravel::container::Inject;
use orbit_proto::action::INSTANCE_MAILPIT_SETUP;
use serde_json::json;

use super::{find, project_of};
use crate::{
    AppState,
    api::{ApiError, ApiResult, accepted},
    db::{
        self,
        instances::{power, status},
    },
    operations::{self, instances as ops},
};

pub(super) async fn start(state: Inject<AppState>, Path(id): Path<String>) -> ApiResult<Response> {
    let (op, params) = crate::api::transaction(async || {
        let i = find(&id).await?;
        let host_unavailable = || {
            ApiError::conflict(
                "instance.host_unavailable",
                format!(
                    "instance {} needs a development container on an app-dev node",
                    i.id
                ),
            )
        };
        if i.is_production() {
            return Err(host_unavailable());
        }
        if i.status != status::ACTIVE || ops::busy(i.id, &ops::busy_kinds()).await {
            return Err(ApiError::conflict(
                "instance.lifecycle_busy",
                format!("instance {} is {} or busy", i.id, i.status),
            ));
        }
        if i.container.is_none()
            || !db::get_role(&i.node, "app-dev")
                .await?
                .is_some_and(|role| role.status == "active")
        {
            return Err(host_unavailable());
        }
        if i.power != power::AWAKE {
            return Err(ApiError::conflict(
                "process.target_inactive",
                format!("instance {} is asleep; wake it first", i.id),
            ));
        }
        let p = project_of(&i).await?;
        let params = json!({
            "instance_id": i.id,
            "application": ops::application(&i, &p),
            "mail": p.mail,
            "mail_target": orbit_gateway_core::development_mail::target().await?,
        });
        let op = operations::record(&i.node, INSTANCE_MAILPIT_SETUP, params.clone()).await?;
        Ok((op, params))
    })
    .await?;
    let node = op.node.clone();
    operations::run(&state, op.clone(), move |s| async move {
        operations::require_online(&s, &node).await?;
        operations::send_action(&s, &node, INSTANCE_MAILPIT_SETUP, params).await
    });
    Ok(accepted(op))
}

#[cfg(test)]
mod tests {
    use axum::http::{Method, StatusCode};
    use chrono::Utc;
    use laravel::Application;

    use super::*;
    use crate::{
        api::tests::{call, finished, state},
        bus::{Bus, fake::Agent},
        db::instances as idb,
    };

    fn repair_agent() -> Application {
        crate::app::testing_with(|s| {
            let agent = Agent::new(|kind, params| {
                assert_eq!(kind, INSTANCE_MAILPIT_SETUP);
                let status = if params["mail"] == "project" {
                    "left_to_project"
                } else {
                    "already_smtp"
                };
                Ok(json!({
                    "mailpit": {"address": "10.44.0.17", "port": 1025},
                    "proxy": {"status": "unchanged", "units": []},
                    "mailer": {"status": status},
                    "restarted": [],
                }))
            });
            agent.hold_kind(INSTANCE_MAILPIT_SETUP);
            s.bus =
                std::sync::Arc::new(Bus::new(s.nats.clone(), &s.subject_prefix).with_agent(agent));
        })
    }

    #[laravel::test(app = repair_agent)]
    async fn repair_holds_the_instance_and_returns_each_agent_receipt(app: Application) {
        let s = state(&app).await;
        let agent = s.bus.agent().unwrap();
        let now = Utc::now();
        db::insert_node("dev", "10.44.0.5", &[], now).await.unwrap();
        db::set_role("dev", "app-dev", "active", now).await.unwrap();
        db::record_seal_key("dev", &agent.seal_key("dev"))
            .await
            .unwrap();
        crate::presence::test_seen("dev", "0.1.0", now)
            .await
            .unwrap();
        let id =
            super::super::tests::instance_on("dev", "shop", "laravel-app", status::ACTIVE).await;
        db::sql("UPDATE instances SET root = 'apps/web/public' WHERE id = ?1")
            .unwrap()
            .bind(id)
            .update()
            .await
            .unwrap();
        let uri = format!("/api/v1/instances/{id}/mailpit/setup");
        let (accepted, first) = call(&s, Method::POST, &uri, None).await;
        assert_eq!(accepted, StatusCode::ACCEPTED, "{first}");
        assert_eq!(first["data"]["kind"], INSTANCE_MAILPIT_SETUP);
        agent.wait_for_held_receipt().await;
        let (conflict, busy) = call(&s, Method::POST, &uri, None).await;
        assert_eq!(conflict, StatusCode::CONFLICT, "{busy}");
        assert_eq!(busy["error"]["code"], "instance.lifecycle_busy");
        s.bus.release_held();

        let first = finished(&s, first["data"]["id"].as_str().unwrap()).await;
        let (accepted, replay) = call(&s, Method::POST, &uri, None).await;
        assert_eq!(accepted, StatusCode::ACCEPTED, "{replay}");
        let replay = finished(&s, replay["data"]["id"].as_str().unwrap()).await;
        assert_eq!(first["status"], "succeeded", "{first}");
        assert_eq!(replay["status"], "succeeded", "{replay}");
        assert_eq!(first["result"], replay["result"]);
        assert_eq!(replay["result"]["mailer"]["status"], "already_smtp");
        assert_eq!(replay["result"]["proxy"]["status"], "unchanged");
        assert_eq!(replay["result"]["restarted"], json!([]));

        // Only an active holder's address goes along.
        db::insert_node("mail", "10.44.0.17", &["mail-dev".into()], now)
            .await
            .unwrap();
        db::sql("UPDATE nodes SET wireguard_ip = '10.44.0.17' WHERE name = 'mail'")
            .unwrap()
            .statement()
            .await
            .unwrap();
        let target = || orbit_gateway_core::development_mail::target();
        assert_eq!(target().await.unwrap(), None);
        db::set_role("mail", "mail-dev", "active", now)
            .await
            .unwrap();
        assert!(target().await.unwrap().is_some());

        let (status, body) = call(
            &s,
            Method::PATCH,
            "/api/v1/projects/shop",
            Some(json!({"mail": "project"})),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let (status, body) = call(&s, Method::POST, &uri, None).await;
        assert_eq!(status, StatusCode::ACCEPTED, "{body}");
        let done = finished(&s, body["data"]["id"].as_str().unwrap()).await;
        assert_eq!(
            done["result"]["mailer"]["status"], "left_to_project",
            "{done}"
        );
        let calls = agent.runs();
        assert_eq!(calls.len(), 3);
        assert_eq!(
            calls[0].params,
            json!({
                "instance_id": id,
                "mail": "mailpit",
                "mail_target": null,
                "application": "/srv/workspace/apps/web",
            })
        );
        assert_eq!(calls[0].params, calls[1].params);
        assert_eq!(
            calls[2].params,
            json!({
                "instance_id": id,
                "mail": "project",
                "mail_target": {"address": "10.44.0.17", "port": 1025},
                "application": "/srv/workspace/apps/web",
            })
        );

        idb::set_power(id, power::ASLEEP, now).await.unwrap();
        let (status, body) = call(&s, Method::POST, &uri, None).await;
        assert_eq!(status, StatusCode::CONFLICT, "{body}");
        assert_eq!(body["error"]["code"], "process.target_inactive");
        db::delete_role("dev", "app-dev").await.unwrap();
        let (status, body) = call(&s, Method::POST, &uri, None).await;
        assert_eq!(status, StatusCode::CONFLICT, "{body}");
        assert_eq!(body["error"]["code"], "instance.host_unavailable");
        assert_eq!(agent.runs().len(), 3);
    }
}
