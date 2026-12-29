//! `node.role_add` against the fake agent.

use std::net::IpAddr;
use std::sync::Arc;

use chrono::Utc;
use laravel::Application;
use orbit_hub_core::firewall::{fake, paths};
use orbit_proto::action;
use serde_json::json;

use crate::api::tests::{TestState, state};
use crate::bus::{Bus, fake::Agent};
use crate::db::{self, Operation};
use crate::operations;

fn installing() -> Application {
    crate::app::testing_with(|state| {
        let agent = Agent::new(|_, _| Ok(json!({})));
        state.bus = Arc::new(Bus::new(state.nats.clone(), &state.subject_prefix).with_agent(agent));
    })
}

/// A connected node at `10.44.0.<last>` with strict access.
async fn strict(state: &TestState, name: &str, last: u8) {
    let now = Utc::now();
    let settings = orbit_proto::RoleSettings::default();
    let address = format!("10.44.0.{last}");
    db::insert_node_with_settings(name, "h", &[], &settings, Some(&address), now)
        .await
        .unwrap();
    let agent = state.bus.agent().unwrap();
    db::record_seal_key(name, &agent.seal_key(name))
        .await
        .unwrap();
    crate::presence::test_seen(name, "0.1.0", now)
        .await
        .unwrap();
    agent.keep_firewall(name, fake::Node::default());
    fake::announce_strict(state, name).await;
}

/// Adds `app-dev` to `node` as its route does.
async fn add_app_dev(state: &TestState, node: &'static str) -> Operation {
    db::set_role(node, "app-dev", "pending", Utc::now())
        .await
        .unwrap();
    let input = json!({"role": "app-dev"});
    let op = operations::record(node, operations::kind::ROLE_ADD, input).await;
    operations::run_and_wait(state, op.unwrap(), move |s| {
        super::role_add(s, node.into(), "app-dev".into())
    })
    .await
    .unwrap()
}

async fn status(node: &str) -> String {
    let role = db::get_role(node, "app-dev").await.unwrap();
    role.unwrap().status
}

/// `app-dev` sends its containers' mail to the strict `mail-dev` node, which has to admit the new one first.
#[laravel::test(app = installing)]
async fn an_app_dev_role_waits_for_the_strict_mail_node(app: Application) {
    let state = state(&app).await;
    strict(&state, "mail", 10).await;
    strict(&state, "dev", 11).await;
    db::set_role("mail", "mail-dev", "active", Utc::now())
        .await
        .unwrap();
    let agent = state.bus.agent().unwrap();
    let kinds = || {
        let runs = agent.runs().into_iter();
        runs.map(|run| format!("{} {}", run.node, run.kind))
            .collect::<Vec<_>>()
    };
    agent.firewall("mail", |f| f.fails = Some("firewall.apply_failed"));
    let failed = add_app_dev(&state, "dev").await;
    assert_eq!(
        failed.error_code.as_deref(),
        Some(paths::NOT_OPEN),
        "{failed:?}"
    );
    let added = format!("dev {}", action::ROLE_ADD);
    assert!(!kinds().contains(&added), "{:?}", kinds());
    assert_eq!(status("dev").await, "failed");
    assert_eq!(db::held_paths::list().await.unwrap(), []);

    agent.firewall("mail", |f| f.fails = None);
    let done = add_app_dev(&state, "dev").await;
    assert_eq!(done.error, None);
    assert_eq!(status("dev").await, "active");
    let ran = kinds();
    let opened = format!("mail {}", action::FIREWALL_APPLY);
    let last = |kind: &str| ran.iter().rposition(|ran| ran == kind).unwrap();
    assert!(last(&opened) < last(&added), "{ran:?}");
    let held = agent.firewall("mail", |f| f.held.clone()).unwrap();
    let dev: IpAddr = [10, 44, 0, 11].into();
    assert_eq!(held.source_sets["mailpit-1025-tcp-wireguard"], [dev].into());
}

/// A node reaches its own Mailpit without its firewall, so its strict access is neither changed nor asked about first.
#[laravel::test(app = installing)]
async fn an_app_dev_role_beside_mailpit_waits_for_nothing(app: Application) {
    let state = state(&app).await;
    strict(&state, "both", 10).await;
    db::set_role("both", "mail-dev", "active", Utc::now())
        .await
        .unwrap();
    let agent = state.bus.agent().unwrap();
    let done = add_app_dev(&state, "both").await;
    assert_eq!(done.error, None);
    let runs = agent.runs();
    let kinds: Vec<_> = runs.iter().map(|run| run.kind.as_str()).collect();
    // Its order carries its snapshot. A wait for a path would have sent it one before that.
    assert!(!kinds.contains(&action::FIREWALL_APPLY), "{kinds:?}");
    assert_eq!(kinds.last(), Some(&action::ROLE_ADD));
    let target = &runs.last().unwrap().params["mail_target"];
    assert_eq!(*target, json!({"address": "10.44.0.10", "port": 1025}));
}
