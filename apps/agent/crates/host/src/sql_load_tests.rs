use super::*;

#[test]
fn the_node_repeats_the_gateways_path_rule() {
    for path in [
        "/home/orbit/dump-04.sql",
        "/dir/backup.sql.gz",
        "/a/.backup.sql",
    ] {
        assert!(valid_path(path), "{path}");
    }
    for path in [
        "dump.sql",
        "/dir/../dump.sql",
        "/dir/./dump.sql",
        "/dir//dump.sql",
        "/.sql",
        "/bad path.sql",
        "/dump.SQL",
        "/a.sql.gz.tmp",
    ] {
        assert!(!valid_path(path), "{path}");
    }
}

#[test]
fn keys_and_accounts_are_strict() {
    assert!(valid_key("0123456789abcdef0123456789abcdef"));
    assert!(!valid_key("0123456789ABCDEF0123456789abcdef"));
    assert!(!valid_key("../0123456789abcdef0123456789abc"));
    assert!(valid_account("orbit") && valid_account("deploy-2") && valid_account("_svc"));
    assert!(
        !valid_account("Root")
            && !valid_account("")
            && !valid_account("a/b")
            && !valid_account("9x")
    );
}

#[test]
fn the_sql_mode_decides_the_escapes() {
    assert_eq!(
        mysql_escapes("STRICT_TRANS_TABLES,NO_BACKSLASH_ESCAPES"),
        Escapes::Plain
    );
    assert_eq!(
        mysql_escapes("ONLY_FULL_GROUP_BY,STRICT_TRANS_TABLES"),
        Escapes::Backslash
    );
    assert_eq!(mysql_escapes(""), Escapes::Backslash);
}

#[test]
fn a_failed_load_reports_the_recounted_state() {
    let empty = failed(Some(0), 10, "ERROR 42601 at line 3".to_owned());
    assert_eq!(
        empty.json(),
        json!({"outcome":"failed","database_state":"empty","exit_code":1,"bytes_read":10,"tables":0,"error":"ERROR 42601 at line 3"})
    );
    assert_eq!(
        failed(Some(2), 10, "x".to_owned()).database_state,
        "partial"
    );
    let unknown = failed(None, 0, "timed out".to_owned());
    assert_eq!(unknown.database_state, "unknown");
    assert!(unknown.json().get("tables").is_none());
    assert_eq!(
        Answer::not_empty(3).json(),
        json!({"outcome":"not_empty","database_state":"unchanged","tables":3})
    );
    assert_eq!(
        file_refused().json(),
        json!({"outcome":"file_refused","database_state":"unchanged"})
    );
}

#[test]
fn an_unknown_load_reads_as_lost() {
    let read = database_dump_load_read(
        Path::new("/nonexistent/loads"),
        &json!({"load":"ffffffffffffffffffffffffffffffff"}),
    )
    .expect("a read");
    assert_eq!(read, json!({"state":"lost"}));
    assert!(
        database_dump_load_read(Path::new("/nonexistent/loads"), &json!({"load":"../etc"}))
            .is_err()
    );
}
