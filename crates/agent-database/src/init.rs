//! Temp containers initialize SQL data with the official entrypoints and reset kept volumes.

use std::net::Ipv4Addr;

use zeroize::Zeroizing;

use super::{ADMIN_TIMEOUT, database, mysql, salt, scram, session};

const POSTGRES: &str = r#"
umask 077
dir=/run/orbit-init
IFS= read -r password
printf '%s' "$password" > "$dir/password"
unset password
cat > "$dir/reset.sql"
chown postgres:postgres "$dir" "$dir/password"
export POSTGRES_PASSWORD_FILE="$dir/password"
export POSTGRES_INITDB_ARGS='--auth-local=peer --auth-host=scram-sha-256'
# The entrypoint creates the major-version parent before switching users.
# The secret files already have private permissions.
(umask 022; exec docker-entrypoint.sh postgres -c listen_addresses=127.0.0.1) >/dev/null 2>&1 &
server=$!
deadline=$((SECONDS + 120))
while ! pg_isready -q -h 127.0.0.1; do (( SECONDS < deadline )); kill -0 "$server"; sleep 0.25; done
gosu postgres psql --no-psqlrc --dbname=postgres --set=ON_ERROR_STOP=1 \
    < "$dir/reset.sql" >/dev/null 2>&1
kill -TERM "$server"
wait "$server"
printf 'orbit-init-complete\n'
"#;

const MYSQL: &str = r#"
umask 077
dir=/run/orbit-init
IFS= read -r password
printf '%s' "$password" > "$dir/password"
unset password
cat > "$dir/reset.sql"
chown mysql:mysql "$dir" "$dir/reset.sql"
export MYSQL_ROOT_PASSWORD_FILE="$dir/password"
set -- mysqld --bind-address=127.0.0.1 --mysqlx=OFF
if test -d /var/lib/mysql/mysql; then
    set -- "$@" --init-file="$dir/reset.sql"
fi
(umask 022; exec docker-entrypoint.sh "$@") >/dev/null 2>&1 &
server=$!
deadline=$((SECONDS + 120))
until mysqladmin --protocol=tcp -h 127.0.0.1 ping --silent >/dev/null 2>&1; do
    (( SECONDS < deadline ))
    kill -0 "$server"
    sleep 0.25
done
kill -TERM "$server"
wait "$server"
printf 'orbit-init-complete\n'
"#;

pub fn postgres(
    server: &database::Server,
    binds: &[Ipv4Addr],
    password: &str,
) -> Result<(bool, String), String> {
    let verifier = Zeroizing::new(scram(password, &salt()?));
    let input = Zeroizing::new(format!(
        "{password}\nBEGIN;\n{};\nALTER ROLE postgres PASSWORD '{}';\nCOMMIT;\n",
        super::PG_QUIET,
        verifier.as_str(),
    ));
    let mut version = String::new();
    let changed = database::run_server(
        server,
        binds,
        database::Init {
            script: POSTGRES,
            secret: input.as_bytes(),
        },
        |at| {
            let admin = session::Admin::new(binds[0], at.port(), password);
            version = session::block_on(async {
                let mut conn = admin
                    .pg_connect("postgres", Some(ADMIN_TIMEOUT))
                    .await
                    .map_err(|_| "database.server_login_failed: PostgreSQL admin login failed")?;
                let version = sqlx::query_scalar("SHOW server_version")
                    .fetch_one(&mut conn)
                    .await
                    .map_err(|_| "database.query_failed: reading PostgreSQL version failed")?;
                count_statements(&mut conn).await;
                Ok::<_, &str>(version)
            })??;
            check_version(server, &version)
        },
    )?;
    Ok((changed, version))
}

/// Has a server that loaded `pg_stat_statements` tell what that counts. One that did not is left as it is. A server works as well
/// without it, so a failure stops nothing.
async fn count_statements(conn: &mut sqlx::PgConnection) {
    let create = "DO $$ BEGIN IF current_setting('shared_preload_libraries') ~ 'pg_stat_statements' \
        THEN CREATE EXTENSION IF NOT EXISTS pg_stat_statements; END IF; END $$";
    if sqlx::raw_sql(create).execute(conn).await.is_err() {
        tracing::warn!("a PostgreSQL server cannot tell its slow queries");
    }
}

pub fn mysql(
    server: &database::Server,
    binds: &[Ipv4Addr],
    password: &str,
) -> Result<(bool, String), String> {
    let sql = mysql::root_password_reset_sql(password);
    let input = Zeroizing::new(format!("{password}\n{}", sql.as_str()));
    let mut version = String::new();
    let changed = database::run_server(
        server,
        binds,
        database::Init {
            script: MYSQL,
            secret: input.as_bytes(),
        },
        |at| {
            let admin = session::Admin::new(binds[0], at.port(), password);
            version = session::block_on(mysql::server_version(&admin))??;
            check_version(server, &version)
        },
    )?;
    Ok((changed, version))
}

pub fn check_version(server: &database::Server, version: &str) -> Result<(), String> {
    let tag = server.driver.pinned_tag();
    if version == tag || version.starts_with(&format!("{tag}.")) {
        Ok(())
    } else {
        Err(format!(
            "database.version_mismatch: expected {tag} on {}",
            server.container
        ))
    }
}
