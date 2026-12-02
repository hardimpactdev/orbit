use super::*;
use crate::route_engine::StepOutput;

fn stock() -> Value {
    let mut input: Value = serde_json::from_str(include_str!("stock-input.json")).unwrap();
    // The operation ID is allocated in the bind transaction. It is not the Route ID.
    input["operation_id"] = json!(37);
    input
}
fn complete(outputs: &mut Outputs, key: &str, v: Value) {
    outputs.insert(
        key.to_owned(),
        StepOutput {
            output: Some(v.to_string()),
            done_ms: Some(1000),
        },
    );
}
fn order(plan: &Value, steps: &[Step], key: &str, o: &Outputs) -> Result<Option<Value>> {
    input(plan, steps.iter().find(|s| s.name == key).unwrap(), o)
}
#[test]
fn captured_stock_plan_builds_the_independent_reads_and_only_one_site() {
    let p = stock();
    let steps = build(&p).unwrap();
    assert_eq!(steps.len(), 15);
    let at = |key: &str| steps.iter().find(|s| s.name == key).unwrap();
    for key in ["account-2", "dnsread-0-records", "dnsread-0-catalog"] {
        assert!(at(key).after.is_empty())
    }
    assert_eq!(
        at("dnsunlink-0-records").after,
        ["dnsread-0-records", "identity-2"]
    );
    assert_eq!(
        at("dns-0").after,
        ["dnsunlink-0-records", "dnsunlink-0-catalog"]
    );
    assert_eq!(at("grace").after, ["dns-0"]);
    assert_eq!(at("caddyread-2").after, ["grace"]);
    assert_eq!(at("guard-2").after, ["caddyread-2", "identity-2"]);
    assert_eq!(at("sibling-2").after, ["leaf-2-0", "leafhome-2-0"]);
    assert_eq!(at("poll-2").action, "http.probe");
    assert_eq!(at("poll-2").after, ["withdraw-2"]);
    assert_eq!(at("leaf-2-0").after, ["poll-2"]);
    assert_eq!(at("leafhome-2-0").after, ["poll-2"]);
    assert_eq!(at("withdraw-2").after, ["guard-2"]);
    assert!(publication_step(at("withdraw-2")));
    assert!(!publication_step(at("dns-0")));
    assert!(
        !steps
            .iter()
            .any(|step| step.name.starts_with("caddyunlink-"))
    );
    let actions: Vec<_> = steps
        .iter()
        .filter(|s| s.node_id == 2)
        .map(|s| &s.action)
        .collect();
    let mut report = json!({"actions":actions,"features":["file.read_content"]});
    assert!(!supports(&report, 2, 2, &steps));
    report["features"] = json!(["file.read_content", route_caddy::FEATURE]);
    assert!(supports(&report, 2, 2, &steps));
}
#[test]
fn unhandled_placement_and_mutation_shapes_are_refused_before_binding() {
    for (field, v) in [
        ("/offline", json!(true)),
        ("/route_private_development", json!(false)),
        ("/route_lifecycle/plan/retire/url_lines", json!([{}])),
        ("/route_lifecycle/plan/retire_nodes", json!([2, 3])),
        ("/route_lifecycle/plan/pools/site_nodes", json!([2])),
        (
            "/route_lifecycle/plan/cleanup/0/leaf/scope",
            json!("../route-2"),
        ),
        (
            "/route_lifecycle/plan/cleanup/0/leaf/user",
            json!("somebody"),
        ),
        ("/route_removal/nodes/0/production_instance_ids", json!([3])),
        ("/route_removal/routes/0/replacement_of", json!(11)),
        ("/node_ids", json!([3])),
    ] {
        let mut p = stock();
        *p.pointer_mut(field).unwrap() = v;
        assert!(build(&p).is_err(), "{field}");
    }
}
#[test]
fn dns_application_uses_observed_revisions_and_rejects_foreign_edits() {
    let p = stock();
    let steps = build(&p).unwrap();
    let mut o = Outputs::new();
    for (key, guard) in [("records", "records"), ("catalog", "catalog_file")] {
        complete(
            &mut o,
            &format!("dnsread-0-{key}"),
            json!({"state":"present","type":"file","sha256":p["route_guards"]["2"][guard]}),
        );
        assert_eq!(
            order(&p, &steps, &format!("dnsunlink-0-{key}"), &o).unwrap(),
            None
        );
    }
    let apply = order(&p, &steps, "dns-0", &o).unwrap().unwrap();
    assert_eq!(
        apply["recovery_dir"],
        "/var/lib/orbit/executor/recovery/operation-37/dns-0"
    );
    assert_eq!(
        apply["files"][0]["content"]["blob"]["content"],
        p["route_lifecycle"]["plan"]["dns"][0]["records"]
    );
    assert_eq!(
        apply["files"][1]["from_sha256"],
        p["route_guards"]["2"]["catalog_file"]
    );
    complete(
        &mut o,
        "dnsread-0-records",
        json!({"state":"present","type":"file","sha256":digest("unrelated")}),
    );
    assert!(order(&p, &steps, "dns-0", &o).is_err());
    complete(
        &mut o,
        "dnsread-0-records",
        json!({"state":"present","type":"symlink"}),
    );
    assert_eq!(
        order(&p, &steps, "dnsunlink-0-records", &o)
            .unwrap()
            .unwrap(),
        json!({"state":"absent","path":RECORDS})
    );
    assert!(order(&p, &steps, "dns-0", &o).unwrap().unwrap()["files"][0]["from_sha256"].is_null());
}
#[test]
fn grace_uses_latest_recorded_dns_completion() {
    let grace = step(
        "grace".into(),
        0,
        "route.dns_grace",
        vec!["dns-0".into(), "dns-1".into()],
        60_000,
        5_000,
    );
    let mut o = Outputs::new();
    complete(&mut o, "dns-1", json!(1));
    assert!(wait_until(&grace, &o).is_err());
    o.insert(
        "dns-0".into(),
        StepOutput {
            output: None,
            done_ms: Some(1030),
        },
    );
    assert_eq!(wait_until(&grace, &o).unwrap(), Some(32030));
}
#[test]
fn site_guard_preserves_concurrent_sibling_edits_but_refuses_edits_to_the_withdrawn_block() {
    let p = stock();
    let w = Withdrawal::from(&p).unwrap();
    let before = string(w.guard, "caddy_content").unwrap();
    let mut o = Outputs::new();
    complete(
        &mut o,
        "caddyread-2",
        json!({"state":"present","type":"file","sha256":digest(before)}),
    );
    let live = before.replace("/srv/rd-proof/public", "/srv/changed-public");
    assert!(guard(&p, &o, None).is_err());
    assert!(
        guard(&p, &o, Some(&live)).is_err(),
        "entry and range digests differ"
    );
    for drift in [
        before.replace("/srv/rd-proof/secondary", "/srv/new"),
        format!("{live}\nsecondary.withdraw.test:444 {{\n}}\n"),
    ] {
        complete(
            &mut o,
            "caddyread-2",
            json!({"state":"present","type":"file","sha256":digest(&drift)}),
        );
        assert!(guard(&p, &o, Some(&drift)).is_err());
    }
    for entry in [
        json!({"state":"absent"}),
        json!({"state":"present","type":"symlink","link_sha256":digest("old")}),
    ] {
        complete(&mut o, "caddyread-2", entry);
        assert!(guard_needs_content(&p, &o).is_err());
        assert!(guard(&p, &o, Some(&live)).is_err());
    }
    complete(
        &mut o,
        "caddyread-2",
        json!({"state":"present","type":"file","sha256":digest(&live)}),
    );
    assert!(guard_needs_content(&p, &o).unwrap());
    let g: Value = serde_json::from_str(&guard(&p, &o, Some(&live)).unwrap()).unwrap();
    assert_eq!(g["sha256"], digest(&live));
    assert_eq!(
        g["content"],
        w.caddy
            .replace("/srv/rd-proof/public", "/srv/changed-public")
    );
    assert_eq!(compose(&w, w.caddy).unwrap(), w.caddy);
    complete(&mut o, "guard-2", g);
    let steps = build(&p).unwrap();
    assert_eq!(
        order(&p, &steps, "caddyread-2", &o).unwrap().unwrap()["link_revision"],
        true
    );
    let apply = order(&p, &steps, "withdraw-2", &o).unwrap().unwrap();
    let publication = &apply["caddy_publication"];
    assert_eq!(
        publication["guard"],
        json!({"state":"present","type":"file","sha256":digest(&live)})
    );
    assert_eq!(publication["validator_user"], "caddy");
    assert_eq!(
        publication["owner"],
        json!({"user":"root","group":"caddy","mode":"0640"})
    );
    assert_eq!(publication["replace"], "if_different");
    let poll = order(&p, &steps, "poll-2", &o).unwrap().unwrap();
    assert_eq!(poll["lacks"], json!(["\"secondary.withdraw.test\""]));
}
#[test]
fn only_the_reserved_scope_is_removed_after_account_identity_is_proven() {
    let p = stock();
    let s = build(&p).unwrap();
    let mut o = Outputs::new();
    complete(&mut o, "account-2", json!({"state":"absent"}));
    assert!(identity(&p, &o).is_err());
    complete(
        &mut o,
        "account-2",
        json!({"state":"present","group":"orbit","gid":2750,"home":"/srv/home/proof"}),
    );
    assert_eq!(
        order(&p, &s, "leaf-2-0", &o).unwrap().unwrap()["path"],
        "/etc/caddy/orbit-certificates/route-2"
    );
    assert_eq!(
        order(&p, &s, "leafhome-2-0", &o).unwrap().unwrap()["path"],
        "/srv/home/proof/.orbit/certificates/route-2"
    );
}
#[tokio::test]
async fn signed_range_read_restarts_when_the_whole_file_digest_changes() {
    use base64::Engine as _;
    let mut calls = 0;
    let bytes=read_caddy(|req|{
        let (whole,piece,off)=match calls {
            0=>("abcd","ab",0),1=>("axcd","cd",2),2=>("axcd","ax",0),3=>("axcd","cd",2),_=>panic!("extra read")
        };
        calls+=1;
        assert_eq!(req["content"]["offset"],off);
        let body=json!({"state":"present","type":"file","sha256":digest(whole),"size":4,"content":{"length":2,"offset":off,"base64":base64::engine::general_purpose::STANDARD.encode(piece)}});
        std::future::ready(Ok(Some(json!({"status":"output","stdout":body.to_string()}))))
    }).await.unwrap();
    assert_eq!(bytes, "axcd");
}

#[tokio::test]
async fn terminal_rechecks_the_current_target_and_only_deletes_the_secondary() -> Result<()> {
    use laravel::config::database::{ConnectionConfig, Database};
    let db = laravel::db::DatabaseManager::new(&Database::default(), ".");
    db.add_connection("destroy", ConnectionConfig::new("sqlite::memory:"));
    let mut tx = db.connection("destroy")?.begin().await?;
    for sql in [
        "create table routes(id integer primary key, status text, web_root text, sites_published int)",
        "create table instances(id integer primary key,status text)",
        "create table route_targets(route_id integer references routes(id) on delete cascade,instance_id integer)",
        "create table websocket_app_targets(route_id integer)",
        "create table node_roles(node_id integer, role text, status text)",
        "insert into node_roles values (2,'app-dev','active'),(2,'vpn','pending')",
        "insert into routes values (1,'active',null,1),(2,'active',null,1)",
        "insert into instances values (1,'active')",
        "insert into route_targets values (1,1),(2,1)",
    ] {
        tx.query(sql).statement().await?;
    }
    let p = stock();
    assert!(!binding_allowed(&mut tx, &p, 2).await?);
    tx.query("update node_roles set status='active' where role='vpn'")
        .statement()
        .await?;
    assert!(binding_allowed(&mut tx, &p, 2).await?);
    assert!(!binding_allowed(&mut tx, &p, 11).await?);
    assert_eq!(
        project_success(&mut tx, &p).await?,
        Err("route.target_conflict")
    );
    assert!(
        tx.query("select id from routes where id=2 and status='active' and sites_published=1")
            .select_one()
            .await?
            .is_some()
    );
    tx.query("update routes set web_root='secondary' where id=2")
        .statement()
        .await?;
    assert_eq!(
        project_success(&mut tx, &p).await?,
        Ok(json!({"ready":true,"route_id":2,"retained_on_nodes":[]}))
    );
    assert!(
        tx.query("select id from routes where id=2")
            .select_one()
            .await?
            .is_none()
    );
    assert!(
        tx.query("select id from routes where id=1 and status='active' and sites_published=1")
            .select_one()
            .await?
            .is_some()
    );
    tx.rollback().await
}
