use super::*;
use sqlx::Connection;

async fn fixture() -> sqlx::SqliteConnection {
    let mut db = sqlx::SqliteConnection::connect("sqlite::memory:")
        .await
        .unwrap();
    sqlx::raw_sql(
        "CREATE TABLE operations (
            id INTEGER PRIMARY KEY, kind TEXT, idempotency_key TEXT,
            idempotency_fingerprint TEXT, parent_operation_id INTEGER,
            target_type TEXT, target_id INTEGER, status TEXT, state TEXT, input TEXT, result TEXT
        );
        CREATE TABLE operation_idempotency_aliases (
            kind TEXT, key TEXT, operation_id INTEGER, fingerprint TEXT
        );",
    )
    .execute(&mut db)
    .await
    .unwrap();
    db
}

const RETIREMENT: Scope<'static> = Scope::Remove {
    force: true,
    offline: true,
    host_pinned: false,
    role_count: 0,
    guards_pass: true,
    sole_active_hub_owns_dns: true,
    other_publisher_delta: false,
};

const ACCESS: Scope<'static> = Scope::SshAccessConverge {
    node: 5,
    digest: Some("digest"),
    pinned_active_linux: true,
    managed_account: "orbit",
    recorded_key_count: 1,
};

#[tokio::test]
async fn removal_replay_survives_deleted_target_and_respects_parent_and_fingerprint() {
    let mut db = fixture().await;
    sqlx::raw_sql(
        r#"INSERT INTO operations (id, kind, idempotency_key, idempotency_fingerprint, input)
            VALUES (17, 'node.remove', 'key', 'fp', '{"launch_operation_id":31}');
           INSERT INTO operation_idempotency_aliases VALUES ('node.remove', 'alias', 17, 'other');"#,
    )
    .execute(&mut db)
    .await
    .unwrap();
    for (key, fingerprint, parent, expected) in [
        ("key", "fp", None, Admission::Replay(17)),
        ("alias", "other", Some(31), Admission::Replay(17)),
        ("alias", "other", Some(32), Admission::Conflict),
        ("key", "other", None, Admission::Conflict),
        ("missing", "fp", None, Admission::Blocked),
    ] {
        let request = RequestKey {
            key,
            fingerprint,
            parent,
        };
        assert_eq!(
            admit(&mut db, RETIREMENT, Some(request)).await.unwrap(),
            expected
        );
    }
    assert_eq!(
        sqlx::query_scalar::<_, i64>("SELECT count(*) FROM operations")
            .fetch_one(&mut db)
            .await
            .unwrap(),
        1,
    );
}

#[tokio::test]
async fn ssh_access_reuses_only_latest_matching_queued_running_or_ready_success() {
    let mut db = fixture().await;
    for (id, status, result, expected) in [
        (1, "queued", "null", Admission::Replay(1)),
        (2, "running", "null", Admission::Replay(2)),
        (
            3,
            "succeeded",
            r#"{"ssh_access_ready":true}"#,
            Admission::Replay(3),
        ),
        (4, "failed", "null", Admission::Replay(3)),
        (
            5,
            "succeeded",
            r#"{"ssh_access_ready":1}"#,
            Admission::Blocked,
        ),
    ] {
        sqlx::query(
            r#"INSERT INTO operations (id, kind, target_type, target_id, status, input, result)
                VALUES (?, 'node.ssh_access_converge', 'node', 5, ?, '{"intent":{"digest":"digest"}}', ?)"#,
        )
        .bind(id).bind(status).bind(result).execute(&mut db).await.unwrap();
        assert_eq!(admit(&mut db, ACCESS, None).await.unwrap(), expected);
    }
}

#[tokio::test]
async fn rekey_replays_exactly_one_attempt() {
    let mut db = fixture().await;
    let (key, fingerprint) = rekey_identity(5, 1);
    assert_eq!(key, "node-agent-rekey-5-1");
    assert_eq!(
        fingerprint,
        "391834dc58548d74b2bdf0417c4e089f3d8be77f772dfbbb807ddb543cedc48b"
    );
    sqlx::query("INSERT INTO operations (id, kind, idempotency_key, idempotency_fingerprint) VALUES (7, 'node.agent_rekey', ?, ?)")
        .bind(key).bind(fingerprint).execute(&mut db).await.unwrap();
    for (attempt, expected) in [
        (0, Admission::OutsideScope),
        (1, Admission::Replay(7)),
        (2, Admission::Blocked),
    ] {
        let scope = Scope::AgentRekey {
            node: 5,
            attempt,
            active_managed_linux: true,
            pinned: true,
            independent_executor: attempt != 1,
        };
        assert_eq!(admit(&mut db, scope, None).await.unwrap(), expected);
    }
}

#[tokio::test]
async fn only_the_bound_ingress_source_matches_the_chart() {
    let mut db = fixture().await;
    for (prior_source, expected) in [
        (Some(3), Admission::Blocked),
        (Some(4), Admission::OutsideScope),
    ] {
        let scope = Scope::RoleRelocate {
            confirmed: true,
            role: "ingress",
            source: 3,
            target: 4,
            prior_source,
            same_cluster_dedicated: true,
            pinned_active_nodes: true,
            transition_clear: true,
        };
        assert_eq!(admit(&mut db, scope, None).await.unwrap(), expected);
    }
}

#[tokio::test]
async fn base_converge_requires_all_captured_mutation_phase_digests() {
    let mut db = fixture().await;
    let digest = "a".repeat(64);
    let same = [(digest.as_str(), digest.as_str()); 5];
    let mut different = same;
    different[4].1 = "stale";
    for (digests, full, expected) in [
        (&same, false, Admission::Blocked),
        (&same, true, Admission::OutsideScope),
        (&different, false, Admission::OutsideScope),
    ] {
        let scope = Scope::Converge {
            managed_linux: true,
            manual: true,
            scope: "base",
            agent_pin_valid: true,
            cli_pin_valid: true,
            has_role_tool_or_network_effects: false,
            captured_digests: digests,
            full,
        };
        assert_eq!(admit(&mut db, scope, None).await.unwrap(), expected);
    }
}

#[tokio::test]
async fn router_set_excludes_router_replacement_and_existing_routes() {
    let mut db = fixture().await;
    for (route_count, no_old_assignment, expected) in [
        (0, true, Admission::Blocked),
        (0, false, Admission::OutsideScope),
        (1, true, Admission::OutsideScope),
    ] {
        let scope = Scope::RouterSet {
            active_linux_member: true,
            admission_clear: true,
            no_old_assignment,
            route_count,
            has_tld: false,
            has_dns_delta: false,
            lan_tuple_count: 0,
            packages_qualified: true,
        };
        assert_eq!(admit(&mut db, scope, None).await.unwrap(), expected);
    }
}

fn order() -> OrderPayload {
    serde_json::from_value(serde_json::json!({
        "action": "systemd.unit.restart",
        "node": "5",
        "target": "5",
        "operation": "11:restart",
        "nonce": "000102030405060708090a0b0c0d0e0f",
        "expires_ms": 1000
    }))
    .unwrap()
}

#[test]
fn chart_exchanges_use_the_shared_node_subjects() {
    let order = order();
    assert_eq!(
        exchange_subjects(&order, Exchange::Read),
        (subjects::node_reads(&order.node), None)
    );
    assert_eq!(
        exchange_subjects(&order, Exchange::Mutation),
        (
            subjects::node_orders(&order.node),
            Some(subjects::node_receipts(&order.node))
        )
    );
}

#[test]
fn terminal_receipt_matches_published_identity() {
    let order = order();
    let subject = subjects::node_receipts(&order.node);
    let nonce = order.nonce.to_string();
    let payload = br#"{"node":"5","line":{"status":"output","stdout":"public restart evidence","operation":"11:restart","action":"systemd.unit.restart","target":"5"}}"#;
    assert_eq!(
        mutation_outcome(&order, &subject, &nonce, payload),
        Some(Outcome::Output {
            stdout: "public restart evidence".into()
        })
    );
    assert_eq!(mutation_outcome(&order, &subject, "wrong", payload), None);
    assert_eq!(mutation_outcome(&order, "wrong", &nonce, payload), None);
    let json: serde_json::Value = serde_json::from_slice(payload).unwrap();
    for field in ["operation", "action", "target", "status"] {
        let mut wrong = json.clone();
        wrong["line"][field] = "wrong".into();
        assert_eq!(
            mutation_outcome(
                &order,
                &subject,
                &nonce,
                &serde_json::to_vec(&wrong).unwrap()
            ),
            None
        );
    }
    let mut wrong = json;
    wrong["node"] = "6".into();
    assert_eq!(
        mutation_outcome(
            &order,
            &subject,
            &nonce,
            &serde_json::to_vec(&wrong).unwrap()
        ),
        None
    );
}
