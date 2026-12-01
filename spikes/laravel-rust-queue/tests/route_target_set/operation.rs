use super::*;
use crate::route_engine::StepOutput;

fn plan() -> Value {
    let leaves = json!([{
        "node_id": 2, "scope": "app-instance-2", "domain": "checkout.target-r2.test",
        "directory": "/etc/caddy/orbit-certificates/app-instance-2/versions/0123456789abcdef",
        "current": "/etc/caddy/orbit-certificates/app-instance-2/current",
        "target": "versions/0123456789abcdef", "user": "orbit"
    }]);
    json!({
        "route_id": 19, "instance_id": 2, "previous_target_instance_ids": [1],
        "catalog_caddy_sha256": digest("prior catalog"),
        "route_target": {
            "route_id": 19, "binding_only": true, "effectful": true, "mode": "target",
            "plan": {
                "leaves": leaves, "leaf_indexes": [0], "probes": [], "dns": [], "cleanup": [],
                "retire_nodes": [], "lan_absent": [],
                "stage": {"site_nodes": []}, "router": {"site_nodes": []}, "retire": {"site_nodes": []},
                "publish": {
                    "leaves": leaves, "leaf_indexes": [0], "site_nodes": [2], "trust": [2],
                    "nodes": {"2": {"account":"orbit"}}, "acl": [], "links": [], "lan": [],
                    "url_lines": [], "php_files": [], "php_tests": [], "php_reloads": [],
                    "env_files": [], "caddy": [{"node_id": 2, "content": "desired catalog"}]
                }
            }
        }
    })
}

#[test]
fn target_set_composes_only_the_selected_publication() {
    let plan = plan();
    let graph = build(&plan).unwrap();
    let find = |name| graph.iter().find(|step| step.name == name).unwrap();
    assert_eq!(find("site-2-account-0").after.len(), 0);
    assert_eq!(find("site-2-read-trust").after.len(), 0);
    assert_eq!(
        find("csr-0").after,
        ["site-2-accounts", "site-2-trustcheck"]
    );
    assert_eq!(find("site-2-read-caddy").after, ["site-2-trust"]);
    assert_eq!(find("site-2-caddy").after, ["site-2-read-caddy"]);
    assert_eq!(graph.last().unwrap().name, "site-2-caddy");
    assert!(
        !graph
            .iter()
            .any(|step| step.action == "route.probe" || step.name.contains("unlink-caddy"))
    );
    assert_eq!(
        failure(find("csr-0")).1,
        "app-dev.certificate_request_failed"
    );
    assert_eq!(failure(find("sign-0")).1, "app-dev.certificate_sign_failed");
    assert_eq!(
        failure(find("site-2-caddy")),
        ("Install cert, publish site", "route.publish_failed")
    );
}

#[test]
fn target_set_requires_the_staged_feature_and_all_graph_actions() {
    let graph = build(&plan()).unwrap();
    let actions: Vec<_> = graph
        .iter()
        .filter(|s| s.node_id != 0)
        .map(|s| &s.action)
        .collect();
    let mut report = json!({"features": ["tls.csr_input"], "actions": actions});
    assert!(!supported(&report, &graph));
    report["features"] = json!(["tls.csr_input", route_caddy::FEATURE]);
    assert!(supported(&report, &graph));
    report["actions"] = json!(["config.apply"]);
    assert!(!supported(&report, &graph));
}

#[test]
fn target_set_publisher_uses_original_revision_and_matching_file_mode() {
    let mut plan = plan();
    let graph = build(&plan).unwrap();
    let publish = graph.last().unwrap();
    let read = graph
        .iter()
        .find(|step| step.name == "site-2-read-caddy")
        .unwrap();
    assert_eq!(
        input(&plan, read, &Outputs::new()).unwrap(),
        Some(route_caddy::read_input())
    );
    let mut outputs = Outputs::new();
    let mut observed = |body: Value| {
        outputs.insert(
            "site-2-read-caddy".into(),
            StepOutput {
                done_ms: Some(1),
                output: Some(body.to_string()),
            },
        );
        outputs.clone()
    };
    let prior = digest("prior catalog");
    let matching = json!({"state": "present", "type": "file", "sha256": prior});
    let order = input(&plan, publish, &observed(matching.clone()))
        .unwrap()
        .unwrap();
    assert_eq!(
        order,
        route_caddy::publish_input("desired catalog", &matching, Replace::IfDifferent).unwrap()
    );
    let unexpected =
        json!({"state": "present", "type": "file", "sha256": digest("unadmitted catalog")});
    assert!(input(&plan, publish, &observed(unexpected.clone())).is_err());
    plan["retry_catalog_caddy_sha256"] = unexpected["sha256"].clone();
    assert!(
        input(&plan, publish, &observed(unexpected))
            .unwrap()
            .is_some()
    );
    let symbolic =
        json!({"state":"present","type":"symlink","link_sha256":digest("old link destination")});
    let order = input(&plan, publish, &observed(symbolic)).unwrap().unwrap();
    assert_eq!(order["caddy_publication"]["guard"]["type"], "symlink");
}

#[test]
fn target_set_retains_only_an_unconfirmed_timeout_hold() {
    assert!(retain_publication_hold(
        "failed",
        Some("operation.timed_out"),
        &json!({})
    ));
    assert!(!retain_publication_hold(
        "failed",
        Some("operation.timed_out"),
        &json!({"native_cancel_confirmed_at": "2026-12-01T22:50:00Z"})
    ));
    assert!(!retain_publication_hold(
        "failed",
        Some("route.publish_failed"),
        &json!({})
    ));
    assert!(!retain_publication_hold("succeeded", None, &json!({})));
}
