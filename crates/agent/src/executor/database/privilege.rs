//! Limits the existing database owners accepted for registration and imports.

use sqlx::MySqlConnection;

macro_rules! pg_elevated {
    () => {
        "(r.rolsuper OR r.rolcreatedb OR r.rolcreaterole OR r.rolbypassrls \
         OR EXISTS (SELECT FROM pg_catalog.pg_auth_members m WHERE m.member = r.oid))"
    };
}
pub(super) use pg_elevated;

/// SHOW GRANTS exposes dynamic grants, role memberships and grant options in one query.
pub(super) async fn my_session_elevated(conn: &mut MySqlConnection) -> Option<bool> {
    let grants: Vec<String> = sqlx::query_scalar("SHOW GRANTS")
        .fetch_all(conn)
        .await
        .ok()?;
    Some(grants.is_empty() || grants.iter().any(|grant| !scoped_grant(grant)))
}

fn scoped_grant(grant: &str) -> bool {
    if grant.ends_with(" WITH GRANT OPTION") {
        return false;
    }
    if grant.starts_with("GRANT USAGE ON *.* TO ") {
        return true;
    }
    let Some((privileges, scope)) = grant
        .strip_prefix("GRANT ")
        .and_then(|grant| grant.split_once(" ON "))
    else {
        return false;
    };
    if !privileges
        .bytes()
        .all(|ch| ch.is_ascii_uppercase() || matches!(ch, b' ' | b',' | b'_'))
    {
        return false;
    }
    let Some((schema, _)) = scope
        .strip_prefix('`')
        .and_then(|scope| scope.split_once("`."))
    else {
        return false;
    };
    !matches_mysql(schema)
}

// MySQL permits backslash escapes, '_' and '%' in a schema-level grant.
fn matches_mysql(pattern: &str) -> bool {
    let schema = b"mysql";
    let mut matched = [true, false, false, false, false, false];
    let mut pattern = pattern.bytes();
    while let Some(ch) = pattern.next() {
        if ch == b'%' {
            for index in 1..matched.len() {
                matched[index] |= matched[index - 1];
            }
            continue;
        }
        let literal = match ch {
            b'\\' => Some(pattern.next().unwrap_or(b'\\')),
            b'_' => None,
            ch => Some(ch),
        };
        for index in (0..schema.len()).rev() {
            matched[index + 1] =
                matched[index] && literal.is_none_or(|ch| ch.eq_ignore_ascii_case(&schema[index]));
        }
        matched[0] = false;
    }
    matched[schema.len()]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn accepts_scoped_privileges_and_refuses_elevated_grants() {
        assert!(scoped_grant("GRANT USAGE ON *.* TO \x60app\x60@\x60%\x60"));
        assert!(scoped_grant(
            r"GRANT ALL PRIVILEGES ON `my\_app`.* TO `app`@`%`"
        ));
        assert!(scoped_grant(
            r"GRANT ALL PRIVILEGES ON `my\_app%`.* TO `app`@`%`"
        ));
        for grant in [
            "GRANT SELECT ON *.* TO \x60app\x60@\x60%\x60",
            "GRANT SYSTEM_USER ON *.* TO \x60app\x60@\x60%\x60",
            "GRANT \x60role\x60@\x60%\x60 TO \x60app\x60@\x60%\x60",
            "GRANT SELECT ON \x60mysql\x60.\x60user\x60 TO \x60app\x60@\x60%\x60",
            "GRANT SELECT ON \x60my%ql\x60.* TO \x60app\x60@\x60%\x60",
            "GRANT USAGE ON *.* TO \x60app\x60@\x60%\x60 WITH GRANT OPTION",
        ] {
            assert!(!scoped_grant(grant), "{grant}");
        }
    }
}
