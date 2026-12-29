use orbit_bulk::ticket::Ticket;

use super::*;

const NODE: &str = "mini";

fn store() -> (tempfile::TempDir, Store) {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::new(dir.path().join(DIR));
    (dir, store)
}

fn stored(bytes: &[u8]) -> Stored {
    Stored {
        sha256: HEXLOWER.encode(&Sha256::digest(bytes)),
        bytes: bytes.len() as u64,
    }
}

/// A ticket for the upload `name`, as the Hub signs it for `NODE`.
fn ticket(id: &str, name: &str, write_once: bool) -> Verified {
    let key = ed25519_dalek::SigningKey::from_bytes(&[5; 32]);
    let now = orbit_bulk::now();
    let ticket = Ticket {
        v: Ticket::version(),
        ticket_id: id.into(),
        artifact_id: name.into(),
        kind: Kind::MacosSigning,
        mode: Mode::HubUpload,
        write_once,
        source: Principal::Node(NODE.into()),
        dest: Principal::Hub,
        sha256: None,
        max_bytes: 100,
        issued_at: now,
        expires_at: now + 60,
        peer_endpoints: Vec::new(),
    };
    let public = key.verifying_key().to_bytes();
    Verified::check(&ticket.sign(&key), Some(&public), now).unwrap()
}

fn expect(store: &Store, name: &str, write_once: bool) {
    store
        .expect(NODE, name, Kind::MacosSigning, 100, write_once)
        .unwrap();
}

fn refusal<T>(result: Result<T, Error>) -> String {
    match result {
        Err(Error::Refused { code, .. }) => code,
        Err(other) => panic!("{other}"),
        Ok(_) => panic!("the upload was admitted"),
    }
}

fn write(store: &Store, ticket: &Verified, bytes: &[u8]) {
    let mut upload = store.receive(NODE, ticket, &stored(bytes)).unwrap();
    upload.accept(Block::new(bytes.to_vec())).unwrap();
    upload.finish().unwrap();
}

fn read(store: &Store, name: &str) -> Vec<u8> {
    let mut bytes = Vec::new();
    let (mut file, _) = store.shelf(Place::Out(NODE)).open(name).unwrap();
    file.read_to_end(&mut bytes).unwrap();
    bytes
}

#[test]
fn a_write_once_name_takes_one_upload_and_never_another() {
    let (_dir, store) = store();
    let name = "sign-out-0000001";
    let first = ticket("t1", name, true);
    assert_eq!(
        refusal(store.receive(NODE, &first, &stored(b"a"))),
        code::MISSING
    );
    expect(&store, name, true);
    write(&store, &first, b"signed");
    // The same upload again, after its answer was lost, writes nothing. Nothing else gets in.
    let again = store.receive(NODE, &first, &stored(b"signed")).unwrap();
    assert_eq!(again.offset(), 6);
    drop(again);
    for (ticket, bytes) in [
        (ticket("t2", name, true), &b"signed"[..]),
        (ticket("t1", name, true), b"other!"),
        (ticket("t2", name, true), b"other!"),
    ] {
        assert_eq!(
            refusal(store.receive(NODE, &ticket, &stored(bytes))),
            code::WRITE_ONCE
        );
    }
    assert_eq!(read(&store, name), b"signed");
    // The job that takes the artifact deletes it, and so does its cleanup. The name stays used either way.
    for _ in 0..3 {
        store.remove(Place::Out(NODE), name).unwrap();
        assert_used(&store, name);
    }
}

/// Neither a ticket, a new one, nor a new expectation opens `name`, and nothing of its upload is left.
fn assert_used(store: &Store, name: &str) {
    for id in ["t1", "t2"] {
        let upload = store.receive(NODE, &ticket(id, name, true), &stored(b"signed"));
        assert_eq!(refusal(upload), code::WRITE_ONCE);
    }
    assert_eq!(refusal(store.expected(NODE, name)), code::WRITE_ONCE);
    assert_eq!(
        refusal(store.expect(NODE, name, Kind::MacosSigning, 100, true)),
        code::WRITE_ONCE
    );
    let dir = store.shelf(Place::Out(NODE)).dir(name).unwrap();
    let left: Vec<_> = std::fs::read_dir(dir)
        .unwrap()
        .map(|entry| entry.unwrap().file_name())
        .collect();
    assert_eq!(left, [DELETED]);
}

#[test]
fn a_cleanup_during_an_upload_ends_it_and_keeps_the_name_used() {
    let (_dir, store) = store();
    let name = "sign-out-0000001";
    expect(&store, name, true);
    let first = ticket("t1", name, true);
    let mut upload = store.receive(NODE, &first, &stored(b"signed")).unwrap();
    upload.accept(Block::new(b"signed".to_vec())).unwrap();
    // The job and its cleanup both delete while the connection still writes.
    store.remove(Place::Out(NODE), name).unwrap();
    store.remove(Place::Out(NODE), name).unwrap();
    assert_eq!(
        refusal(store.receive(NODE, &ticket("t2", name, true), &stored(b"signed"))),
        code::BUSY
    );
    assert_eq!(refusal(upload.finish()), code::WRITE_ONCE);
    drop(upload);
    assert_used(&store, name);
}

/// Deletions race uploads of the same name: whichever comes first, at most one upload is ever stored, and none after.
#[test]
fn racing_deletions_never_reopen_a_write_once_name() {
    let (_dir, store) = store();
    for round in 0..50 {
        let name = &format!("sign-out-{round}");
        expect(&store, name, true);
        std::thread::scope(|scope| {
            for id in ["t1", "t2"] {
                let store = &store;
                scope.spawn(move || {
                    if let Ok(mut upload) =
                        store.receive(NODE, &ticket(id, name, true), &stored(b"signed"))
                    {
                        let _ = upload.accept(Block::new(b"signed".to_vec()));
                        let _ = upload.finish();
                    }
                });
                scope.spawn(move || store.remove(Place::Out(NODE), name).unwrap());
            }
        });
        assert_used(&store, name);
    }
}

/// An upload that is about to become whole waits for a deletion that runs, and then stores nothing.
#[test]
fn a_deletion_that_runs_while_an_upload_completes_comes_first() {
    let (_dir, store) = store();
    let name = "sign-out-0000001";
    expect(&store, name, true);
    let first = ticket("t1", name, true);
    let mut upload = store.receive(NODE, &first, &stored(b"signed")).unwrap();
    upload.accept(Block::new(b"signed".to_vec())).unwrap();
    let dir = store.shelf(Place::Out(NODE)).dir(name).unwrap();
    std::thread::scope(|scope| {
        let deleting = lock(&store.writing);
        let (done, finished) = std::sync::mpsc::channel();
        scope.spawn(move || done.send(upload.finish()));
        let early = finished.recv_timeout(std::time::Duration::from_millis(200));
        assert!(early.is_err(), "it completed during the deletion");
        assert!(!dir.join("manifest.json").exists());
        write_json(&dir.join(DELETED), &()).unwrap();
        drop(deleting);
        assert_eq!(refusal(finished.recv().unwrap()), code::WRITE_ONCE);
    });
    assert_used(&store, name);
}

/// Nothing else happens on this Hub: no start, no new artifact and no sweep.
#[tokio::test]
async fn an_expired_artifact_gets_no_ticket_on_an_idle_hub() {
    let (_dir, store) = store();
    let (seed, dump) = ("seed-0001", "dump-0001");
    let put = async |place, name, kind| {
        store
            .put(place, name, kind, &mut &b"data"[..], 9)
            .await
            .unwrap();
    };
    put(Place::SeedArchives, seed, Kind::SeedArchive).await;
    put(Place::In("a"), dump, Kind::DatabaseDump).await;
    store.link_seed("a", seed).unwrap();
    expect(&store, "bundle-0001", false);
    let age = |place, name: &str, file: &str| {
        let path = store.shelf(place).dir(name).unwrap().join(file);
        let past = std::time::SystemTime::now() - orbit_bulk::staging::MAX_AGE * 2;
        File::open(path).unwrap().set_modified(past).unwrap();
    };
    age(Place::SeedArchives, seed, "manifest.json");
    age(Place::In("a"), dump, "manifest.json");
    age(Place::Out(NODE), "bundle-0001", "");

    // The node's link expires with the seed it links.
    assert_eq!(refusal(store.kept("a", seed)), code::MISSING);
    assert_eq!(refusal(store.kept("a", dump)), code::MISSING);
    assert_eq!(refusal(store.link_seed("b", seed)), code::MISSING);
    assert_eq!(refusal(store.expected(NODE, "bundle-0001")), code::MISSING);
    store.sweep();
    for place in [Place::SeedArchives, Place::In("a"), Place::Out(NODE)] {
        assert!(store.shelf(place).names().unwrap().is_empty(), "{place:?}");
    }
}

#[test]
fn an_interrupted_write_once_upload_belongs_to_its_ticket() {
    let (_dir, store) = store();
    let name = "sign-out-0000001";
    expect(&store, name, true);
    let first = ticket("t1", name, true);
    drop(store.receive(NODE, &first, &stored(b"signed")).unwrap());
    let other = ticket("t2", name, true);
    assert_eq!(
        refusal(store.receive(NODE, &other, &stored(b"signed"))),
        code::WRITE_ONCE
    );
    write(&store, &first, b"signed");
    assert_eq!(read(&store, name), b"signed");
}

#[test]
fn a_write_once_upload_with_the_wrong_digest_uses_its_name_up() {
    let (_dir, store) = store();
    let name = "sign-out-0000001";
    expect(&store, name, true);
    let first = ticket("t1", name, true);
    let mut upload = store.receive(NODE, &first, &stored(b"signed")).unwrap();
    upload.accept(Block::new(b"forged".to_vec())).unwrap();
    assert_eq!(refusal(upload.finish()), code::DIGEST_MISMATCH);
    drop(upload);
    assert!(store.receive(NODE, &first, &stored(b"signed")).is_err());
    assert!(store.shelf(Place::Out(NODE)).get(name).unwrap().is_none());
}

#[test]
fn another_upload_replaces_a_partial_one_but_never_a_stored_one() {
    let (_dir, store) = store();
    let name = "bundle-0001";
    expect(&store, name, false);
    drop(
        store
            .receive(NODE, &ticket("t1", name, false), &stored(b"first"))
            .unwrap(),
    );
    write(&store, &ticket("t2", name, false), b"second");
    assert_eq!(
        refusal(store.receive(NODE, &ticket("third", name, false), &stored(b"third"))),
        code::WRITE_ONCE
    );
    assert_eq!(read(&store, name), b"second");
}

#[test]
fn two_connections_never_write_one_upload() {
    let (_dir, store) = store();
    expect(&store, "bundle-0001", false);
    let ticket = ticket("t1", "bundle-0001", false);
    let writing = store.receive(NODE, &ticket, &stored(b"abc")).unwrap();
    assert_eq!(
        refusal(store.receive(NODE, &ticket, &stored(b"abc"))),
        code::BUSY
    );
    drop(writing);
    assert!(store.receive(NODE, &ticket, &stored(b"abc")).is_ok());
}

#[tokio::test]
async fn an_artifact_is_kept_for_its_node_alone() {
    let (_dir, store) = store();
    let put = store
        .put(
            Place::In("a"),
            "dump.sql.gz",
            Kind::DatabaseDump,
            &mut &b"dump"[..],
            4,
        )
        .await
        .unwrap();
    assert_eq!(put, stored(b"dump"));
    assert_eq!(
        store.kept("a", "dump.sql.gz").unwrap(),
        (Kind::DatabaseDump, stored(b"dump"))
    );
    assert_eq!(refusal(store.kept("b", "dump.sql.gz")), code::MISSING);
    for data in [&b""[..], b"dump+"] {
        let place = Place::In("a");
        let error = store
            .put(place, "dump-0002", Kind::DatabaseDump, &mut &data[..], 4)
            .await
            .unwrap_err();
        assert_eq!(error.code(), Some(code::TOO_LARGE));
    }
    assert!(store.kept("a", "dump-0002").is_err());
    store.forget_node("a");
    assert!(store.kept("a", "dump.sql.gz").is_err());
}

#[tokio::test]
async fn a_seed_archive_is_read_only_by_the_node_it_was_handed_to() {
    let (_dir, store) = store();
    store
        .put(
            Place::SeedArchives,
            "seed-0001",
            Kind::SeedArchive,
            &mut &b"seed"[..],
            9,
        )
        .await
        .unwrap();
    assert!(store.kept("a", "seed-0001").is_err());
    store.link_seed("a", "seed-0001").unwrap();
    store.link_seed("a", "seed-0001").unwrap();
    assert_eq!(store.kept("a", "seed-0001").unwrap().1, stored(b"seed"));
    assert!(store.kept("b", "seed-0001").is_err());
    store.remove(Place::In("a"), "seed-0001").unwrap();
    store.link_seed("b", "seed-0001").unwrap();
}

/// Answers some bytes and then fails, or never answers again.
struct Broken {
    sent: bool,
    hangs: bool,
}

impl AsyncRead for Broken {
    fn poll_read(
        mut self: std::pin::Pin<&mut Self>,
        _: &mut std::task::Context<'_>,
        buffer: &mut tokio::io::ReadBuf<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        if !self.sent {
            self.sent = true;
            buffer.put_slice(b"half");
            return std::task::Poll::Ready(Ok(()));
        }
        if self.hangs {
            return std::task::Poll::Pending;
        }
        std::task::Poll::Ready(Err(std::io::ErrorKind::ConnectionReset.into()))
    }
}

#[tokio::test]
async fn an_interrupted_write_leaves_nothing() {
    let (_dir, store) = store();
    let place = Place::In("a");
    for hangs in [false, true] {
        let mut data = Broken { sent: false, hangs };
        let put = store.put(place, "dump-0001", Kind::DatabaseDump, &mut data, 100);
        let ended = tokio::time::timeout(std::time::Duration::from_millis(500), put).await;
        // The one that hangs is given up by its caller.
        assert_eq!(ended.is_err(), hangs);
        assert!(ended.is_err() || ended.unwrap().is_err());
        assert!(store.shelf(place).names().unwrap().is_empty());
    }
    // The name is free for the next write.
    let kind = Kind::DatabaseDump;
    let mut data = &b"whole"[..];
    let put = store.put(place, "dump-0001", kind, &mut data, 100);
    assert_eq!(put.await.unwrap(), stored(b"whole"));
}

#[tokio::test]
async fn two_writes_of_one_name_never_mix() {
    let (_dir, store) = store();
    let (place, kind) = (Place::In("a"), Kind::DatabaseDump);
    let mut data = Broken {
        sent: false,
        hangs: true,
    };
    let mut first = Box::pin(store.put(place, "dump-0001", kind, &mut data, 100));
    let early = tokio::time::timeout(std::time::Duration::from_millis(500), &mut first).await;
    assert!(early.is_err());
    let mut other = &b"other"[..];
    let second = store.put(place, "dump-0001", kind, &mut other, 100);
    assert_eq!(refusal(second.await), code::BUSY);
    drop(first);
    assert_eq!(refusal(store.kept("a", "dump-0001")), code::MISSING);
}

/// A partial upload is no artifact to anyone. It goes with its name, or a day after its last block.
#[tokio::test]
async fn what_a_broken_upload_left_is_cleaned_up() {
    let (_dir, store) = store();
    for (name, expires) in [("bundle-0001", false), ("bundle-0002", true)] {
        expect(&store, name, false);
        let mut upload = store
            .receive(NODE, &ticket("t1", name, false), &stored(b"signed"))
            .unwrap();
        upload.accept(Block::new(b"sig".to_vec())).unwrap();
        drop(upload);
        let shelf = store.shelf(Place::Out(NODE));
        assert_eq!(shelf.get(name).unwrap(), None);
        let dir = shelf.dir(name).unwrap();
        assert!(dir.join("data").exists());
        if expires {
            let past = std::time::SystemTime::now() - orbit_bulk::staging::MAX_AGE * 2;
            for file in ["", "data", "checkpoints"] {
                let file = File::open(dir.join(file)).unwrap();
                file.set_modified(past).unwrap();
            }
            store.sweep();
            assert!(!dir.exists());
        } else {
            assert_eq!(refusal(store.take(NODE, name, 100).await), code::MISSING);
            let left: Vec<_> = std::fs::read_dir(&dir)
                .unwrap()
                .map(|entry| entry.unwrap().file_name())
                .collect();
            assert_eq!(left, [DELETED]);
        }
    }
}

#[tokio::test]
async fn an_upload_is_taken_once_within_its_limit() {
    let (_dir, store) = store();
    for (name, limit, code) in [
        ("bundle-0001", 6, None),
        ("bundle-0002", 5, Some(code::TOO_LARGE)),
    ] {
        expect(&store, name, false);
        write(&store, &ticket("t1", name, false), b"signed");
        let taken = store.take(NODE, name, limit).await;
        match code {
            None => assert_eq!(taken.unwrap(), (b"signed".to_vec(), stored(b"signed"))),
            Some(code) => assert_eq!(refusal(taken), code),
        }
        assert_eq!(refusal(store.take(NODE, name, 100).await), code::MISSING);
    }
}

/// A deletion reaches an upload under the node's name and under its identity, and the name of the upload stays used in both.
#[tokio::test]
async fn a_deleted_upload_is_used_up_under_the_name_and_the_identity() {
    let (_dir, store) = store();
    let expect = |node| store.expect(node, "bundle-0001", Kind::TaskBundle, 9, false);
    expect("beast").unwrap();
    expect("id").unwrap();
    store.know_name("beast", "id", true);
    store.remove(Place::Out("id"), "bundle-0001").unwrap();
    for node in ["beast", "id"] {
        let dir = store.shelf(Place::Out(node)).dir("bundle-0001").unwrap();
        assert!(dir.join(DELETED).exists(), "{node}");
    }
    store.adopt_node("beast", "id").unwrap();
    assert_eq!(
        refusal(store.expected("id", "bundle-0001")),
        code::WRITE_ONCE
    );
    assert_eq!(refusal(expect("id")), code::WRITE_ONCE);
}
