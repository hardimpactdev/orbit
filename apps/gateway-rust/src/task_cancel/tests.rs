use super::*;

use std::{
    fs::{self, OpenOptions, Permissions},
    io::Write as _,
    mem::{size_of, zeroed},
    os::{
        fd::{AsRawFd, RawFd},
        unix::{
            fs::{OpenOptionsExt, PermissionsExt},
            net::UnixStream as BlockingStream,
        },
    },
};

use laravel::{
    config::{Env, database::ConnectionConfig},
    db::sqlx::sqlite::SqliteConnectOptions,
};
use tokio::sync::oneshot;

fn configuration(path: PathBuf, read_only: bool) -> Application {
    Application::configure()
        .replace_env(Env::default())
        .with_config(move |config, _| {
            config.database.add_connection(
                "gateway",
                ConnectionConfig::sqlite(
                    SqliteConnectOptions::new()
                        .filename(path)
                        .read_only(read_only),
                ),
            );
            config.database.default = "gateway".into();
        })
        .create()
}

fn connect_options(path: &Path) -> SqliteConnectOptions {
    SqliteConnectOptions::new()
        .filename(path)
        .create_if_missing(true)
}

fn pin(identity: Identity) -> StorePin {
    StorePin {
        device: identity.device.to_string(),
        inode: identity.inode.to_string(),
    }
}

fn request(identity: Identity) -> Request {
    Request {
        group_id: 7,
        project_id: 1,
        node_id: 2,
        version: 1,
        caller: "gateway".into(),
        request_id: "8fa20a0f-5623-4fdb-ba25-945cdda8a3b2".into(),
        peer: "10.44.0.2".parse().unwrap(),
        key: "test-cancel".into(),
        fingerprint: "00".repeat(32),
        store: pin(identity),
    }
}

#[tokio::test]
async fn verifies_the_opened_writable_main_before_entering_sql() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("gateway.sqlite");
    let mut observer = SqliteConnection::connect_with(&connect_options(&path))
        .await
        .unwrap();
    sqlx::query("CREATE TABLE observations (value TEXT)")
        .execute(&mut observer)
        .await
        .unwrap();
    let read_only = configuration(path.clone(), true);
    assert!(
        read_only
            .scope(async || Writer::open(&path).await)
            .await
            .is_err()
    );

    let app = configuration(path.clone(), false);
    let writer = app.scope(async || Writer::open(&path).await).await.unwrap();
    assert_eq!(
        writer.identity,
        Identity::from(&fs::metadata(&path).unwrap())
    );
    {
        let mut connection = writer.connection.lock().await;
        let mut wrong = request(writer.identity);
        wrong.store.inode = (writer.identity.inode ^ 1).to_string();
        assert_eq!(
            tokio::time::timeout(Duration::from_secs(1), writer.record(&wrong))
                .await
                .unwrap(),
            Answer::StoreMismatch
        );

        let mut transaction = connection
            .as_mut()
            .unwrap()
            .begin_with("BEGIN IMMEDIATE")
            .await
            .unwrap();
        sqlx::query("INSERT INTO observations VALUES ('confirmed writer')")
            .execute(&mut *transaction)
            .await
            .unwrap();
        transaction.commit().await.unwrap();
    }
    let observed: String = sqlx::query_scalar("SELECT value FROM observations")
        .fetch_one(&mut observer)
        .await
        .unwrap();
    assert_eq!(observed, "confirmed writer");
}

#[tokio::test]
async fn keeps_the_php_flock_through_receiver_settlement_after_disconnect() {
    let directory = tempfile::tempdir().unwrap();
    fs::set_permissions(directory.path(), Permissions::from_mode(0o700)).unwrap();
    let db = directory.path().join("gateway.sqlite");
    let mut observer = SqliteConnection::connect_with(&connect_options(&db))
        .await
        .unwrap();
    sqlx::query("CREATE TABLE operations (id INTEGER, kind TEXT, idempotency_key TEXT, idempotency_fingerprint TEXT)")
        .execute(&mut observer).await.unwrap();
    sqlx::query("INSERT INTO operations VALUES (9, 'tasks.cancel', 'test-cancel', ?)")
        .bind("00".repeat(32))
        .execute(&mut observer)
        .await
        .unwrap();
    let app = configuration(db.clone(), false);
    let writer = app.scope(async || Writer::open(&db).await).await.unwrap();

    let lock_path = directory.path().join("task-7.lock");
    let held = OpenOptions::new()
        .read(true)
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&lock_path)
        .unwrap();
    held.lock().unwrap();
    let contender = OpenOptions::new()
        .read(true)
        .write(true)
        .open(&lock_path)
        .unwrap();
    assert!(verify_lock(&contender, directory.path(), "task-7.lock").is_err());
    let socket = directory.path().join("cancel.sock");
    let (listener, _socket_lock) = firewall_ingress::bind_private(&socket).unwrap();
    let mut sender = BlockingStream::connect(&socket).unwrap();
    send_descriptor(sender.as_raw_fd(), held.as_raw_fd());
    let request = request(writer.identity);
    writeln!(sender, "{}", json!({
        "group_id": request.group_id, "project_id": request.project_id, "node_id": request.node_id,
        "version": request.version, "caller": request.caller, "request_id": request.request_id,
        "peer": request.peer, "key": request.key, "fingerprint": request.fingerprint,
        "store": {"device": request.store.device, "inode": request.store.inode},
    })).unwrap();
    drop(sender);
    drop(held);
    assert_blocked(&contender); // The only remaining copy is in the socket receive queue.

    let (mut stream, _) = listener.accept().await.unwrap();
    let (received, begin) = oneshot::channel();
    let (settle, may_settle) = oneshot::channel();
    let root = directory.path().to_path_buf();
    let receiver = tokio::spawn(async move {
        let (lock, request) = receive(&mut stream, &root).await.unwrap();
        received.send(()).unwrap();
        may_settle.await.unwrap();
        let outcome = writer.record(&request).await;
        drop(lock);
        outcome
    });
    begin.await.unwrap();
    assert_blocked(&contender);
    settle.send(()).unwrap();
    assert_eq!(receiver.await.unwrap(), Answer::Replay { id: 9 });
    assert_eq!(
        unsafe { libc::flock(contender.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) },
        0
    );
}

fn assert_blocked(file: &File) {
    assert_eq!(
        unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) },
        -1
    );
    assert_eq!(io::Error::last_os_error().kind(), io::ErrorKind::WouldBlock);
}

fn send_descriptor(socket: RawFd, fd: RawFd) {
    let mut tag = b'L';
    let mut payload = libc::iovec {
        iov_base: (&raw mut tag).cast(),
        iov_len: 1,
    };
    let mut control = [0_usize; 8];
    let mut message: libc::msghdr = unsafe { zeroed() };
    message.msg_iov = &raw mut payload;
    message.msg_iovlen = 1;
    message.msg_control = control.as_mut_ptr().cast();
    // The aligned buffer holds one integer right. sendmsg retains the open description in the queue.
    unsafe {
        message.msg_controllen = libc::CMSG_SPACE(size_of::<RawFd>() as u32) as _;
        let header = libc::CMSG_FIRSTHDR(&raw const message);
        (*header).cmsg_len = libc::CMSG_LEN(size_of::<RawFd>() as u32) as _;
        (*header).cmsg_level = libc::SOL_SOCKET;
        (*header).cmsg_type = libc::SCM_RIGHTS;
        libc::CMSG_DATA(header).cast::<RawFd>().write(fd);
        assert_eq!(libc::sendmsg(socket, &raw const message, 0), 1);
    }
}

#[tokio::test]
async fn reopens_its_connection_after_a_failed_write_instead_of_failing_every_later_cancel() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("gateway.sqlite");
    let mut observer = SqliteConnection::connect_with(&connect_options(&path))
        .await
        .unwrap();
    for statement in [
        "CREATE TABLE operations (id INTEGER PRIMARY KEY, kind TEXT, idempotency_key TEXT, idempotency_fingerprint TEXT)",
        "CREATE TABLE operation_idempotency_aliases (operation_id INTEGER, kind TEXT, key TEXT, fingerprint TEXT)",
        "INSERT INTO operations VALUES (9, 'tasks.cancel', 'test-cancel', '0000000000000000000000000000000000000000000000000000000000000000')",
    ] {
        sqlx::query(statement).execute(&mut observer).await.unwrap();
    }
    let app = configuration(path.clone(), false);
    let writer = app.scope(async || Writer::open(&path).await).await.unwrap();
    // A failed transaction closes the writer's only connection (`record` takes it out of the slot).
    if let Some(connection) = writer.connection.lock().await.take() {
        connection.close().await.unwrap();
    }

    let answer = tokio::time::timeout(
        Duration::from_secs(5),
        writer.record(&request(writer.identity)),
    )
    .await
    .unwrap();

    assert_eq!(answer, Answer::Replay { id: 9 });
    assert!(writer.connection.lock().await.is_some());
}
