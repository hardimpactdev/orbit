use super::*;

const ATTEMPT: &str = "0123456789abcdef0123456789abcdef";
const OTHER: &str = "fedcba9876543210fedcba9876543210";

fn plain(tag: Option<&str>) -> Account {
    Account {
        oid: Some(16_400),
        tag: tag.map(str::to_owned),
        ..Account::default()
    }
}

fn tagged() -> Vec<String> {
    vec![ATTEMPT.to_owned()]
}

#[test]
fn a_tagged_owner_is_orbits_only_with_this_connections_attempt() {
    let attempts = tagged();
    let rule = Rule::Owner { attempts: &attempts, claim: Claim::Tagged };
    assert!(accepted(Driver::Pgsql, "shop", &plain(Some(ATTEMPT)), rule));
    assert!(!accepted(Driver::Pgsql, "shop", &plain(Some(OTHER)), rule));
    assert!(!accepted(Driver::Pgsql, "shop", &plain(None), rule));
    let none: Vec<String> = Vec::new();
    let empty = Rule::Owner { attempts: &none, claim: Claim::Tagged };
    assert!(!accepted(Driver::Pgsql, "shop", &plain(None), empty));
}

#[test]
fn an_adopted_or_legacy_owner_is_any_plain_role_of_the_name() {
    let none: Vec<String> = Vec::new();
    let rule = Rule::Owner { attempts: &none, claim: Claim::Adopted };
    assert!(accepted(Driver::Pgsql, "legacy_owner", &plain(None), rule));
    assert!(accepted(Driver::Pgsql, "legacy_owner", &plain(Some(OTHER)), rule));
}

#[test]
fn an_owner_with_any_extra_right_is_foreign() {
    let none: Vec<String> = Vec::new();
    let rule = Rule::Owner { attempts: &none, claim: Claim::Adopted };
    for change in [
        |a: &mut Account| a.elevated = true,
        |a: &mut Account| a.replication = true,
        |a: &mut Account| a.elsewhere = true,
    ] {
        let mut account = plain(None);
        change(&mut account);
        assert!(!accepted(Driver::Pgsql, "shop", &account, rule), "{account:?}");
    }
}

#[test]
fn reserved_names_are_never_orbits() {
    let none: Vec<String> = Vec::new();
    let rule = Rule::Owner { attempts: &none, claim: Claim::Adopted };
    assert!(!accepted(Driver::Pgsql, "postgres", &plain(None), rule));
    assert!(!accepted(Driver::Pgsql, "pg_monitor", &plain(None), rule));
    assert!(!accepted(Driver::Mysql, "root", &plain(None), rule));
    assert!(!accepted(Driver::Mysql, "mysql.sys", &plain(None), Rule::Extra { replication: false }));
}

#[test]
fn an_extra_user_may_replicate_only_when_its_record_says_so() {
    let mut account = plain(None);
    account.replication = true;
    assert!(accepted(Driver::Pgsql, "reader", &account, Rule::Extra { replication: true }));
    assert!(!accepted(Driver::Pgsql, "reader", &account, Rule::Extra { replication: false }));
    assert!(accepted(Driver::Pgsql, "reader", &plain(None), Rule::Extra { replication: false }));
    account.elevated = true;
    assert!(!accepted(Driver::Pgsql, "reader", &account, Rule::Extra { replication: true }));
}

#[test]
fn classification_reads_absent_own_and_foreign() {
    let attempts = tagged();
    let rule = Rule::Owner { attempts: &attempts, claim: Claim::Tagged };
    assert_eq!(classify_account(Driver::Pgsql, "shop", None, rule), State::Absent);
    assert_eq!(classify_account(Driver::Pgsql, "shop", Some(&plain(Some(ATTEMPT))), rule), State::Own);
    assert_eq!(classify_account(Driver::Pgsql, "shop", Some(&plain(Some(OTHER))), rule), State::Foreign);
}

#[test]
fn the_fence_journals_the_original_value_once_by_oid() {
    let journal = Journal { schema: "fences".into(), table: "removal".into() };
    assert!(journal.validate().is_ok());
    assert!(Journal { schema: "bad\"name".into(), table: "t".into() }.validate().is_err());
    let sql = pg_fence_sql(&journal, "shop", 16_401);
    assert!(sql.contains("CREATE SCHEMA IF NOT EXISTS \"fences\""));
    assert!(sql.contains("INSERT INTO \"fences\".\"removal\""));
    assert!(sql.starts_with("BEGIN;"));
    assert!(sql.contains("WHERE oid = 16401"));
    assert!(sql.contains("ON CONFLICT (oid) DO NOTHING"));
    assert!(sql.contains("ALTER DATABASE \"shop\" ALLOW_CONNECTIONS false; COMMIT"));
    assert!(sql.find("INSERT").unwrap() < sql.find("ALTER DATABASE").unwrap());
}

#[test]
fn mysql_blockers_cover_sessions_locks_keys_and_definers_outside_the_names() {
    let users = [Bound { name: "shop".into(), oid: None }];
    let sql = mysql_blockers(&["shop".into(), "shop_test".into()], &users);
    assert!(sql.contains("PROCESSLIST WHERE DB IN ('shop','shop_test')"));
    assert!(sql.contains("metadata_locks"));
    assert!(sql.contains("REFERENCED_TABLE_SCHEMA IN ('shop','shop_test') AND TABLE_SCHEMA NOT IN ('shop','shop_test')"));
    for table in ["VIEWS", "ROUTINES", "TRIGGERS", "EVENTS"] {
        assert!(sql.contains(&format!("information_schema.{table} WHERE DEFINER IN ('shop@%')")), "{table}");
    }
    // A kept database list never turns NOT IN into a NULL test that hides the definers.
    let users_only = mysql_blockers(&[], &users);
    assert!(users_only.contains("DEFINER IN ('shop@%')"));
    assert!(!users_only.contains("NOT IN ()"));
    assert!(!users_only.contains("PROCESSLIST"));
    assert_eq!(mysql_blockers(&[], &[]), "");
}

#[test]
fn inputs_refuse_unknown_fields() {
    let read = json!({"run":{"id":"a","started_at":"b","container_port":5432,"host":"10.0.0.2","port":5432,"user":"postgres"},
        "driver":"pgsql","owner":"shop","drop":["shop"],"databases":["shop"],"strict":true,"sealed":"x",
        "journal":{"schema":"fences","table":"removal"}});
    assert!(serde_json::from_value::<ReadInput>(read.clone()).is_ok());
    let mut extra = read;
    extra["force"] = json!(true);
    assert!(serde_json::from_value::<ReadInput>(extra).is_err());
}

#[test]
fn a_user_name_is_one_identifier_within_the_driver_limit() {
    assert!(validate_user(Driver::Mysql, &"a".repeat(32)).is_ok());
    assert!(validate_user(Driver::Mysql, &"a".repeat(33)).is_err());
    assert!(validate_user(Driver::Pgsql, "it's").is_err());
    assert!(validate_attempts(&[ATTEMPT.to_owned()]).is_ok());
    assert!(validate_attempts(&["nothex".to_owned()]).is_err());
}

#[test]
fn a_kept_user_with_nothing_dropped_and_no_prefix_reads_no_grants() {
    // A retry after the databases went: no dropped name and no test prefix, so no `IN ()` query is built.
    assert_eq!(keep_grants(&[], None), Vec::<String>::new());
    assert_eq!(keep_grants_sql(keep_grants(&[], None).len()), None);
    let grants = keep_grants(&["shop_one".into()], Some("shop_one_test"));
    assert_eq!(grants, ["shop\\_one", "shop\\_one\\_test%"]);
    assert_eq!(
        keep_grants_sql(grants.len()).as_deref(),
        Some("SELECT Db FROM mysql.db WHERE User = ? AND Host = '%' AND Db IN (?,?)")
    );
    assert_eq!(keep_grants(&[], Some("shop_test")), ["shop\\_test%"]);
}
