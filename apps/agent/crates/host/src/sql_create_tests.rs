use super::*;

#[test]
fn endpoint_takes_only_a_canonical_ipv4_literal_and_a_port() {
    for (host, port, wanted) in [
        ("10.45.0.2", 5432, Some("10.45.0.2:5432")),
        ("127.0.0.1", 3306, Some("127.0.0.1:3306")),
        ("10.45.0.2", 0, None),
        ("0.0.0.0", 5432, None),
        ("255.255.255.255", 5432, None),
        ("224.0.0.1", 5432, None),
        ("010.45.0.2", 5432, None),
        ("10.45.0.2 ", 5432, None),
        ("::1", 5432, None),
        ("db.internal", 5432, None),
        ("", 5432, None),
    ] {
        assert_eq!(
            endpoint(host, port)
                .map(|address| address.to_string())
                .as_deref(),
            wanted,
            "{host}:{port}"
        );
    }
}

#[test]
fn owners_are_plain_unreserved_identifiers_within_the_driver_limit() {
    for (driver, owner, ok) in [
        (Driver::Pgsql, "shop_app", true),
        (Driver::Pgsql, &"a".repeat(63)[..], true),
        (Driver::Pgsql, &"a".repeat(64)[..], false),
        (Driver::Mysql, &"a".repeat(32)[..], true),
        (Driver::Mysql, &"a".repeat(33)[..], false),
        (Driver::Pgsql, "postgres", false),
        (Driver::Pgsql, "PG_monitor", false),
        (Driver::Pgsql, "public", false),
        (Driver::Pgsql, "current_user", false),
        (Driver::Mysql, "root", false),
        (Driver::Mysql, "mysql.session", false),
        (Driver::Mysql, "mysqlx", false),
        (Driver::Mysql, "postgres", true),
        (Driver::Pgsql, "", false),
        (Driver::Pgsql, "two words", false),
        (Driver::Pgsql, "quote\"d", false),
        (Driver::Mysql, "it's", false),
        (Driver::Mysql, "dash-ed", false),
    ] {
        assert_eq!(
            validate_owner(driver, owner).is_ok(),
            ok,
            "{driver:?} {owner}"
        );
    }
}

#[test]
fn databases_refuse_system_names_repeats_and_long_lists() {
    let names = |list: &[&str]| {
        list.iter()
            .map(|name| (*name).to_owned())
            .collect::<Vec<_>>()
    };
    for (driver, list, ok) in [
        (Driver::Pgsql, names(&["shop"]), true),
        (
            Driver::Mysql,
            names(&["shop", "shop_test", "shop_test_test_1"]),
            true,
        ),
        (Driver::Mysql, names(&[&"a".repeat(64)]), true),
        (Driver::Pgsql, names(&[&"a".repeat(64)]), false),
        (Driver::Pgsql, names(&["postgres"]), false),
        (Driver::Pgsql, names(&["template_x"]), false),
        (Driver::Mysql, names(&["INFORMATION_SCHEMA"]), false),
        (Driver::Mysql, names(&["sys"]), false),
        (Driver::Pgsql, names(&["shop", "shop"]), false),
        (Driver::Pgsql, names(&["a`b"]), false),
        (Driver::Pgsql, names(&[""]), false),
        // The primary database, its test database and a pool of 32 workers is the most a create plans.
        (
            Driver::Pgsql,
            (0..35).map(|n| format!("db_{n}")).collect(),
            false,
        ),
        (
            Driver::Mysql,
            ["shop".to_owned(), "shop_test".to_owned()]
                .into_iter()
                .chain((1..=32).map(|n| format!("shop_test_test_{n}")))
                .collect(),
            true,
        ),
    ] {
        assert_eq!(
            validate_databases(driver, &list).is_ok(),
            ok,
            "{driver:?} {list:?}"
        );
    }
}

#[test]
fn test_prefix_is_mysql_only() {
    for (driver, prefix, ok) in [
        (Driver::Mysql, "shop_test", true),
        (Driver::Pgsql, "shop_test", false),
        (Driver::Mysql, "shop%", false),
        (Driver::Mysql, "template", false),
        (Driver::Mysql, &"a".repeat(56)[..], false),
    ] {
        assert_eq!(
            validate_prefix(driver, prefix).is_ok(),
            ok,
            "{driver:?} {prefix}"
        );
    }
}

#[test]
fn locales_are_the_builtin_postgres_ones() {
    for (driver, locale, ok) in [
        (Driver::Pgsql, None, true),
        (Driver::Mysql, None, true),
        (Driver::Pgsql, Some("C"), true),
        (Driver::Pgsql, Some("C.UTF-8"), true),
        (Driver::Pgsql, Some("c.utf-8"), false),
        (Driver::Pgsql, Some("en_US.UTF-8"), false),
        (Driver::Pgsql, Some("C'; DROP"), false),
        (Driver::Mysql, Some("C"), false),
    ] {
        assert_eq!(
            validate_locale(driver, locale).is_ok(),
            ok,
            "{driver:?} {locale:?}"
        );
    }
}

#[test]
fn attempts_are_32_lower_case_hex_digits() {
    for (attempt, ok) in [
        ("0123456789abcdef0123456789abcdef", true),
        ("0123456789ABCDEF0123456789ABCDEF", false),
        ("0123456789abcdef0123456789abcde", false),
        ("0123456789abcdef0123456789abcdef0", false),
        ("0123456789abcdef0123456789abcdeg", false),
        ("", false),
    ] {
        assert_eq!(attempt_tag(attempt).is_ok(), ok, "{attempt}");
    }
}

#[test]
fn mysql_literals_escape_backslash_and_quote_only() {
    for (value, literal) in [
        ("plain", "'plain'"),
        ("it's", "'it''s'"),
        (r"back\slash", r"'back\\slash'"),
        (r"\'", r"'\\'''"),
        ("%_\"`", "'%_\"`'"),
    ] {
        assert_eq!(mysql_literal(value), literal, "{value}");
    }
}

#[test]
fn statements_name_only_validated_identifiers() {
    assert_eq!(
        pg_create_database_sql("shop", "shop_app", None),
        "CREATE DATABASE \"shop\" OWNER \"shop_app\""
    );
    assert_eq!(
        pg_create_database_sql("shop", "shop_app", Some("C.UTF-8")),
        "CREATE DATABASE \"shop\" OWNER \"shop_app\" TEMPLATE template0 ENCODING 'UTF8' LOCALE_PROVIDER builtin BUILTIN_LOCALE 'C.UTF-8'"
    );
    assert_eq!(
        mysql_grant_sql(
            "shop",
            &["shop".to_owned(), "shop_test".to_owned()],
            Some("shop_test")
        ),
        [
            "GRANT ALL PRIVILEGES ON `shop`.* TO 'shop'@'%'",
            "GRANT ALL PRIVILEGES ON `shop\\_test`.* TO 'shop'@'%'",
            "GRANT ALL PRIVILEGES ON `shop\\_test%`.* TO 'shop'@'%'",
        ]
    );
    let attempt = "0123456789abcdef0123456789abcdef";
    assert_eq!(
        mysql_create_user_sql("shop", attempt, "p'w"),
        format!("CREATE USER 'shop'@'%' IDENTIFIED BY 'p''w' ACCOUNT LOCK ATTRIBUTE '{{\"attempt\":\"{attempt}\"}}'")
    );
    assert_eq!(
        mysql_alter_sql("shop", "pw"),
        "ALTER USER 'shop'@'%' IDENTIFIED BY 'pw' ACCOUNT LOCK"
    );
    let role = pg_create_role_sql("shop_app", attempt);
    assert!(
        role.starts_with("CREATE ROLE \"shop_app\" NOLOGIN NOSUPERUSER"),
        "{role}"
    );
    assert!(
        role.ends_with(&format!("COMMENT ON ROLE \"shop_app\" IS '{attempt}'")),
        "{role}"
    );
    // The verifier is read from the session setting, never written into the statement.
    assert!(
        !pg_install_sql("shop_app").contains("SCRAM"),
        "the install statement carries no credential"
    );
}

#[test]
fn inputs_refuse_unknown_fields_and_drivers() {
    let run = json!({"id":"a","started_at":"t","container_port":5432,"host":"10.45.0.2","port":5432,"user":"postgres"});
    let read = json!({"run":run,"driver":"pgsql","owner":"o","databases":["d"],"attempt":null,"sealed":"x"});
    assert!(serde_json::from_value::<ReadInput>(read.clone()).is_ok());
    let mut extra = read.clone();
    extra["password"] = json!("leak");
    assert!(serde_json::from_value::<ReadInput>(extra).is_err());
    let mut driver = read.clone();
    driver["driver"] = json!("redis");
    assert!(serde_json::from_value::<ReadInput>(driver).is_err());
    let mut run_extra = read;
    run_extra["run"]["password"] = json!("leak");
    assert!(serde_json::from_value::<ReadInput>(run_extra).is_err());
    let login = json!({"run":run,"driver":"mysql","database":"d","sealed":"x"});
    assert!(serde_json::from_value::<LoginInput>(login).is_ok());
    assert!(serde_json::from_value::<Credential>(
        json!({"password":"a","credential":"b","extra":1})
    )
    .is_err());
}

#[test]
fn only_authentication_codes_count_as_a_refused_login() {
    assert!(!auth_refused(&sqlx::Error::PoolTimedOut));
    assert!(!auth_refused(&sqlx::Error::Protocol("refused".into())));
}

#[test]
fn drivers_name_their_admin_and_port() {
    assert_eq!(Driver::Pgsql.admin(), ("postgres", "postgres"));
    assert_eq!(Driver::Mysql.admin(), ("root", "mysql"));
    assert_eq!(
        (
            Driver::Pgsql.container_port(),
            Driver::Mysql.container_port()
        ),
        (5432, 3306)
    );
}

#[test]
fn the_login_probe_is_random_and_a_valid_password() {
    let (first, second) = (probe_password().unwrap(), probe_password().unwrap());
    assert_ne!(first, second, "each probe is fresh");
    assert_eq!(first.len(), 32, "24 bytes in base64");
    assert!(
        database_run::validate_password(&first).is_ok(),
        "the probe is a valid password"
    );
}

#[test]
fn an_owner_is_this_creates_by_its_tag_or_by_adoption() {
    let attempt = "0123456789abcdef0123456789abcdef";
    let owner = |tag: Option<&str>, plain| Owner {
        tag: tag.map(str::to_owned),
        open: true,
        credential: true,
        plain,
    };
    for (found, adopt, ours) in [
        (owner(Some(attempt), true), Claim::Tagged, true),
        (
            owner(Some("ffffffffffffffffffffffffffffffff"), true),
            Claim::Tagged,
            false,
        ),
        (owner(None, true), Claim::Tagged, false),
        (owner(None, true), Claim::Adopted, true),
        (
            owner(Some("ffffffffffffffffffffffffffffffff"), true),
            Claim::Adopted,
            true,
        ),
        (owner(None, false), Claim::Adopted, false),
        (owner(Some(attempt), false), Claim::Tagged, false),
    ] {
        assert_eq!(
            owns(&found, Some(attempt), adopt),
            ours,
            "{found:?} {adopt:?}"
        );
    }
    assert!(
        !owns(&owner(None, true), None, Claim::Tagged),
        "no attempt and no adoption owns nothing"
    );
}

#[test]
fn the_test_prefix_pattern_escapes_like_wildcards() {
    for (prefix, pattern) in [
        ("shop_test", "shop\\_test%"),
        ("a%b", "a\\%b%"),
        ("plain", "plain%"),
    ] {
        assert_eq!(like_prefix(prefix), pattern, "{prefix}");
    }
}

#[test]
fn an_open_adopted_account_gets_its_credential_without_a_lock() {
    assert_eq!(
        mysql_reset_sql("shop", "p'w"),
        "ALTER USER 'shop'@'%' IDENTIFIED BY 'p''w'"
    );
    assert!(
        mysql_alter_sql("shop", "pw").ends_with("ACCOUNT LOCK"),
        "a closed account stays locked"
    );
}

#[test]
fn adoption_and_the_test_prefix_default_to_off() {
    let run = json!({"id":"a","started_at":"t","container_port":3306,"host":"10.45.0.2","port":3306,"user":"root"});
    let read: ReadInput = serde_json::from_value(
        json!({"run":run,"driver":"mysql","owner":"o","databases":["d"],"attempt":null,"sealed":"x"}),
    )
    .unwrap();
    assert!(
        read.claim == Claim::Tagged && read.test_prefix.is_none(),
        "older orders adopt nothing"
    );
    let adopted: OwnerInput =
        serde_json::from_value(json!({"run":run,"driver":"mysql","server":"s","owner":"o",
        "attempt":"0123456789abcdef0123456789abcdef","adopt_owner":true,"sealed":"x"}))
        .unwrap();
    assert!(
        adopted.claim == Claim::Adopted,
        "the Gateway can adopt a recorded owner"
    );
}
