use std::net::{Ipv4Addr, SocketAddr, TcpListener};
use std::time::Duration;

use super::*;
use orbit_docker::reconcile as docker;

pub(crate) struct Throwaway(pub(crate) database::Server);

impl Drop for Throwaway {
    fn drop(&mut self) {
        let _ = database::remove(&self.0);
        let _ = docker::run(Duration::from_secs(30), async |client| {
            client.remove_volume(&self.0.volume).await
        });
    }
}

pub(crate) fn server(ctx: &Settings<'_>, driver: Driver, address: Ipv4Addr) -> Throwaway {
    let port = TcpListener::bind((address, 0))
        .expect("proof bind")
        .local_addr()
        .expect("proof address")
        .port();
    Throwaway(database::server(ctx.prefix, driver, driver.as_str(), port))
}

pub(crate) fn init_server(
    server: &database::Server,
    address: Ipv4Addr,
    password: &str,
) -> (bool, String) {
    match server.driver {
        Driver::Pgsql => init::postgres(server, &[address], password),
        Driver::Mysql => init::mysql(server, &[address], password),
        Driver::Redis => unreachable!(),
    }
    .expect("initialize managed SQL server")
}

pub(crate) fn inspect(server: &database::Server) -> orbit_docker::ContainerMeta {
    docker::run(Duration::from_secs(30), async |client| {
        client.inspect(&server.container).await
    })
    .expect("Docker inspect")
    .expect("server container")
}

pub(crate) fn restart(server: &database::Server, address: Ipv4Addr) {
    let meta = inspect(server);
    let at = SocketAddr::from((address, server.port));
    docker::run(Duration::from_secs(60), async |client| {
        client.restart(&meta.id).await
    })
    .expect("Docker restart");
    database::ready(server.driver, at).expect("protocol after restart");
}

fn verify_no_password_environment(server: &database::Server) {
    assert!(
        inspect(server)
            .env_names
            .iter()
            .all(|name| !name.contains("PASSWORD") && !name.ends_with("_FILE"))
    );
    let helper = format!("{}.init", server.container);
    assert!(
        docker::run(Duration::from_secs(30), async |client| client
            .inspect(&helper)
            .await)
        .expect("inspect one-shot")
        .is_none()
    );
}

fn destroy_server(ctx: &Settings<'_>, server: &database::Server) {
    let params = json!({"driver": server.driver.as_str(), "slug": server.slug});
    for removed in [true, false] {
        let result = server_destroy(ctx, &params, |_| Ok(())).expect("destroy managed server");
        assert_eq!(result["removed"], removed);
        assert_eq!(result["backend"], "absent");
        assert_eq!(result["volume"], server.volume);
    }
}

fn sql_lifecycle(ctx: &Settings<'_>, address: Ipv4Addr, driver: Driver) {
    let server = server(ctx, driver, address);
    let server = &server.0;
    let password = uuid::Uuid::new_v4().simple().to_string();
    let owner = uuid::Uuid::new_v4().simple().to_string();
    let reader = uuid::Uuid::new_v4().simple().to_string();
    let version = init_server(server, address, &password).1;
    let permanent = inspect(server).id;
    verify_no_password_environment(server);
    for _ in 0..2 {
        restart(server, address);
        assert_eq!(init_server(server, address, &password).1, version);
        assert_eq!(inspect(server).id, permanent);
        verify_no_password_environment(server);
    }
    println!(
        "{} {version}: admin login after two container restarts; bootstrap environment absent",
        driver.display_name()
    );

    let new_password = uuid::Uuid::new_v4().simple().to_string();
    let mut params = json!({
        "driver": driver.as_str(), "address": address, "port": server.port, "root_password": password,
        "database": "wave_app", "username": "waveowner", "password": owner,
    });
    let _ = create(ctx, &params).expect("database create");
    let registered = register(ctx, &params).expect("register existing database and prove owner");
    assert_eq!(registered["registered"], true);
    let mut wrong_owner = params.clone();
    wrong_owner["username"] = json!("wavereader");
    assert!(
        register(ctx, &wrong_owner)
            .unwrap_err()
            .starts_with("database.ownership_unproven")
    );

    let admin = session::Admin::new(address, server.port, &password);
    session::block_on(async {
        match driver {
            Driver::Pgsql => {
                let mut conn = admin.pg_connect("postgres", Some(ADMIN_TIMEOUT)).await?;
                pg_exec(&mut conn, "ALTER ROLE waveowner CREATEROLE".into()).await?;
            }
            Driver::Mysql => {
                let mut conn = admin.my_connect("mysql").await?;
                mysql::exec(
                    &mut conn,
                    "GRANT SELECT ON mysql.user TO 'waveowner'@'%'".into(),
                )
                .await?;
            }
            Driver::Redis => unreachable!(),
        }
        Ok::<(), String>(())
    })
    .unwrap()
    .unwrap();
    assert!(
        register(ctx, &params)
            .unwrap_err()
            .starts_with("database.role_elevated")
    );
    session::block_on(async {
        match driver {
            Driver::Pgsql => {
                let mut conn = admin.pg_connect("postgres", Some(ADMIN_TIMEOUT)).await?;
                pg_exec(&mut conn, "ALTER ROLE waveowner NOCREATEROLE".into()).await?;
            }
            Driver::Mysql => {
                let mut conn = admin.my_connect("mysql").await?;
                mysql::exec(
                    &mut conn,
                    "REVOKE SELECT ON mysql.user FROM 'waveowner'@'%'".into(),
                )
                .await?;
            }
            Driver::Redis => unreachable!(),
        }
        Ok::<(), String>(())
    })
    .unwrap()
    .unwrap();
    println!(
        "{}: register refused an elevated owner",
        driver.display_name()
    );

    let mut read_write = params.clone();
    read_write["sql"] = json!("CREATE TABLE proof (id INT PRIMARY KEY)");
    read::write(&read_write).expect("write creates table");
    read_write["sql"] = json!("INSERT INTO proof VALUES (1)");
    assert_eq!(
        read::write(&read_write).expect("write inserts row")["row_count"],
        1
    );

    let mut extra = params.clone();
    extra["owner"] = params["username"].clone();
    extra["username"] = json!("wavereader");
    extra["password"] = json!(reader);
    extra["replication"] = json!(false);
    extra["read_only"] = json!(true);
    assert_eq!(
        user_create(ctx, &extra).expect("database user create")["login_checked"],
        true
    );
    extra["mode"] = json!("query");
    extra["sql"] = json!("SELECT id FROM proof");
    assert_eq!(
        read::read_json(&extra).expect("read as scoped user")["row_count"],
        1
    );

    destroy_server(ctx, server);
    assert!(init_server(server, address, &new_password).0);
    assert_ne!(inspect(server).id, permanent);
    verify_no_password_environment(server);
    let old_login_refused = session::block_on(async {
        match driver {
            Driver::Pgsql => admin
                .pg_connect("postgres", Some(ADMIN_TIMEOUT))
                .await
                .is_err(),
            Driver::Mysql => admin.my_connect("mysql").await.is_err(),
            Driver::Redis => unreachable!(),
        }
    })
    .expect("check original admin credentials");
    assert!(old_login_refused);
    assert_eq!(
        read::read_json(&extra).expect("read previously written data on kept volume")["row_count"],
        1
    );

    params["root_password"] = json!(new_password);
    params["owner"] = params["username"].clone();
    params["users"] = json!([{"name": "wavereader", "replication": false}]);
    if driver == Driver::Mysql {
        let admin = session::Admin::new(address, server.port, &new_password);
        session::block_on(async {
            let mut conn = admin.my_connect("mysql").await?;
            mysql::exec(&mut conn, "CREATE DATABASE sidecar".into()).await?;
            mysql::exec(
                &mut conn,
                "GRANT SELECT ON sidecar.* TO 'waveowner'@'%'".into(),
            )
            .await
        })
        .unwrap()
        .unwrap();
        assert!(
            destroy(ctx, &params)
                .unwrap_err()
                .starts_with("database.in_use")
        );
        assert_eq!(
            read::read_json(&extra).expect("read after refused destroy")["row_count"],
            1
        );
        session::block_on(async {
            let mut conn = admin.my_connect("mysql").await?;
            mysql::exec(
                &mut conn,
                "REVOKE SELECT ON sidecar.* FROM 'waveowner'@'%'".into(),
            )
            .await?;
            mysql::exec(&mut conn, "DROP DATABASE sidecar".into()).await
        })
        .unwrap()
        .unwrap();
        println!("MySQL: protected a registered owner's grant on another database");
    }
    assert_eq!(
        destroy(ctx, &params).expect("database destroy")["dropped"],
        true
    );
    assert_eq!(
        destroy(ctx, &params).expect("repeat destroy")["dropped"],
        false
    );
    println!(
        "{}: same-slug create with new admin password retained data; create, register, user create, write, read and destroy passed",
        driver.display_name()
    );
}

fn valkey_lifecycle(ctx: &Settings<'_>, address: Ipv4Addr) {
    let server = server(ctx, Driver::Redis, address);
    let server = &server.0;
    let admin = uuid::Uuid::new_v4().simple().to_string();
    let user = uuid::Uuid::new_v4().simple().to_string();
    let (_, version) = valkey::server_create(ctx.state, server, &[address], &admin, &[])
        .expect("initialize managed Valkey");
    let mut params = json!({
        "driver": "redis", "server_slug": server.slug, "address": address, "port": server.port,
        "root_password": admin, "database": "0", "username": "wavecache",
        "users": [{"username": "wavecache", "password": user, "rules": "on ~proof:* +get +set"}],
    });
    assert_eq!(
        create(ctx, &params).expect("Valkey ACL SETUSER and SAVE")["login_checked"],
        true
    );
    let at = SocketAddr::from((address, server.port));
    let mut cache =
        valkey::Client::authenticate(at, "wavecache", &user).expect("Valkey user login");
    assert_eq!(
        cache
            .command(&["SET", "proof:key", "value"])
            .expect("cache write"),
        valkey::Resp::Ok
    );
    drop(cache);
    for _ in 0..2 {
        restart(server, address);
        let mut cache = valkey::Client::authenticate(at, "wavecache", &user)
            .expect("Valkey login after restart");
        assert_eq!(
            cache.command(&["GET", "proof:key"]).expect("cache read"),
            valkey::Resp::Text("value".into())
        );
        assert!(matches!(
            cache.command(&["SET", "different:key", "value"]),
            Ok(valkey::Resp::Err(_))
        ));
    }
    params["owner"] = json!("wavecache");
    assert_eq!(
        destroy(ctx, &params).expect("Valkey ACL DELUSER and SAVE")["dropped"],
        true
    );
    restart(server, address);
    assert!(valkey::Client::authenticate(at, "wavecache", &user).is_err());
    verify_no_password_environment(server);

    destroy_server(ctx, server);
    let new_admin = uuid::Uuid::new_v4().simple().to_string();
    assert!(
        valkey::server_create(ctx.state, server, &[address], &new_admin, &[])
            .expect("reset Valkey admin on kept volume")
            .0
    );
    assert!(valkey::Client::authenticate(at, "default", &admin).is_err());
    let mut client =
        valkey::Client::authenticate(at, "default", &new_admin).expect("Valkey login after reset");
    assert_eq!(
        client.command(&["GET", "proof:key"]).expect("retained key"),
        valkey::Resp::Text("value".into())
    );
    assert!(valkey::Client::authenticate(at, "wavecache", &user).is_err());
    verify_no_password_environment(server);
    println!(
        "Valkey {version}: scoped ACL survived restarts, user removal persisted, and admin reset retained the key"
    );
}

#[test]
#[ignore = "requires Docker and an explicitly selected private host address"]
fn managed_database_containers() {
    let address = std::env::var("ORBIT_PROOF_ADDRESS")
        .expect("set the proof host address")
        .parse::<Ipv4Addr>()
        .expect("private IPv4 address");
    assert!(address.is_private());
    let state = tempfile::tempdir().expect("throwaway proof state");
    let prefix = format!("orbit-wave5a-{}", uuid::Uuid::new_v4().simple());
    let ctx = Settings {
        prefix: &prefix,
        state: state.path().to_str().unwrap(),
        ..crate::test_settings()
    };
    let driver = std::env::var("ORBIT_PROOF_DRIVER").ok();
    for engine in [Driver::Pgsql, Driver::Mysql, Driver::Redis] {
        if driver
            .as_deref()
            .is_none_or(|value| value == engine.as_str())
        {
            match engine {
                Driver::Redis => valkey_lifecycle(&ctx, address),
                _ => sql_lifecycle(&ctx, address, engine),
            }
        }
    }
}
