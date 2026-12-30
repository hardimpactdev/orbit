use std::{
    net::{IpAddr, SocketAddr},
    os::unix::fs::{PermissionsExt as _, symlink},
};

use http_body_util::Full;
use hyper::{Request, body::Incoming};
use hyper_util::{
    client::legacy::{Client, connect::HttpConnector},
    rt::TokioExecutor,
};
use tokio::net::{TcpListener, TcpStream};

use super::*;
use crate::{Forwarder, Pending, SccacheLookup};

const MIB: u64 = 1024 * 1024;

/// The credential checks and the state of a door that must answer without them.
#[derive(Clone)]
struct NoAgent;

impl crate::CredentialVerifier for NoAgent {
    fn verify<'a>(
        &'a self,
        _: &'a crate::InstanceCredential,
    ) -> Pending<'a, crate::CredentialDecision> {
        panic!("the compiler cache takes no credential")
    }
}

fn door() -> Forwarder {
    Forwarder::new(NoAgent, Arc::<crate::Access>::default(), || {
        panic!("the compiler cache asks the agent for nothing")
    })
    .unwrap()
}

fn answer(peer: SccachePeer) -> impl Fn(IpAddr) -> SccacheLookup + Send + Sync {
    move |_| Box::pin(std::future::ready(peer))
}

async fn listen(door: Forwarder, bridge: Option<IpAddr>) -> SocketAddr {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    tokio::spawn(door.serve_until(listener, |_| true, bridge, std::future::pending()));
    address
}

/// The bucket of every test that is not about buckets.
const BUCKET: SccacheBucket = SccacheBucket::Unrestricted;

fn on_disk(root: &Path, key: &str) -> PathBuf {
    root.join("unrestricted").join(key)
}

/// A door that serves `cache` to everyone, and a client for it.
struct Served {
    address: SocketAddr,
    client: Client<HttpConnector, Full<Bytes>>,
}

impl Served {
    async fn new(cache: &SccacheCache) -> Self {
        Self::bucket(cache, BUCKET).await
    }

    async fn bucket(cache: &SccacheCache, bucket: SccacheBucket) -> Self {
        let peer = answer(SccachePeer::Allowed(bucket));
        Self::behind(door().with_sccache(cache.clone(), peer)).await
    }

    async fn behind(door: Forwarder) -> Self {
        Self {
            address: listen(door, None).await,
            client: Client::builder(TokioExecutor::new()).build_http(),
        }
    }

    async fn send(&self, method: &str, path: &str, body: impl Into<Bytes>) -> Response<Incoming> {
        let request = Request::builder()
            .method(method)
            .uri(format!("http://{}{path}", self.address))
            .body(Full::new(body.into()))
            .unwrap();
        self.client.request(request).await.unwrap()
    }

    async fn status(&self, method: &str, key: &str, body: impl Into<Bytes>) -> u16 {
        let path = format!("/sccache/{key}");
        self.send(method, &path, body).await.status().as_u16()
    }

    async fn read(&self, key: &str) -> Option<Bytes> {
        let response = self.send("GET", &format!("/sccache/{key}"), "").await;
        (response.status() == 200).then_some(())?;
        Some(response.into_body().collect().await.unwrap().to_bytes())
    }

    /// The whole answer to `request`, whose body stays open.
    async fn raw(&self, request: &str) -> String {
        let mut stream = TcpStream::connect(self.address).await.unwrap();
        stream.write_all(request.as_bytes()).await.unwrap();
        let mut response = String::new();
        tokio::time::timeout(
            Duration::from_secs(10),
            stream.read_to_string(&mut response),
        )
        .await
        .expect("an answer")
        .unwrap();
        response
    }
}

fn small(root: &Path, capacity: u64) -> SccacheCache {
    SccacheCache::with_limits(root.to_owned(), capacity, MIB, Duration::from_secs(5))
}

/// What the lock file counts, and what a walk finds.
fn counted(cache: &SccacheCache) -> (u64, u64) {
    let quota = cache.0.lock().unwrap();
    (quota.used().unwrap(), quota.walk().unwrap().used)
}

/// Waits until a dropped upload gave its space back.
async fn settles_at(cache: &SccacheCache, used: u64) {
    let waited = tokio::time::timeout(Duration::from_secs(10), async {
        while counted(cache) != (used, used) {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    });
    assert!(waited.await.is_ok(), "{:?}, not {used}", counted(cache));
}

fn staged(root: &Path) -> usize {
    fs::read_dir(root.join(STAGING)).unwrap().count()
}

fn age(path: &Path, seconds: u64) {
    File::options()
        .write(true)
        .open(path)
        .unwrap()
        .set_modified(SystemTime::now() - Duration::from_secs(seconds))
        .unwrap();
}

#[tokio::test]
async fn an_entry_is_written_read_replaced_and_deleted() {
    let dir = tempfile::tempdir().unwrap();
    let cache = small(dir.path(), 64 * MIB);
    let served = Served::new(&cache).await;
    let key = "a/b/c/abc0123456789";
    assert_eq!(served.status("GET", key, "").await, 404);
    assert_eq!(served.status("HEAD", key, "").await, 404);
    assert_eq!(served.status("DELETE", key, "").await, 404);
    let entry: Bytes = (0..300_000_u32)
        .flat_map(u32::to_le_bytes)
        .take(1_000_000)
        .collect::<Vec<_>>()
        .into();
    assert_eq!(served.status("PUT", key, entry.clone()).await, 201);
    let path = on_disk(dir.path(), key);
    assert_eq!(
        fs::metadata(&path).unwrap().permissions().mode() & 0o777,
        0o600
    );
    assert_eq!(served.read(key).await.unwrap(), entry);
    let head = served.send("HEAD", &format!("/sccache/{key}"), "").await;
    assert_eq!(head.status(), 200);
    assert_eq!(head.headers()[header::CONTENT_LENGTH], "1000000");
    assert!(
        head.into_body()
            .collect()
            .await
            .unwrap()
            .to_bytes()
            .is_empty()
    );
    let used = charge(1_000_000);
    assert_eq!(counted(&cache), (used, used));

    assert_eq!(served.status("PUT", key, "shorter").await, 204);
    assert_eq!(served.read(key).await.unwrap(), "shorter");
    assert_eq!(counted(&cache), (BLOCK, BLOCK));
    assert_eq!(staged(dir.path()), 0);

    assert_eq!(served.status("DELETE", key, "").await, 204);
    assert_eq!(served.read(key).await, None);
    assert_eq!(counted(&cache), (0, 0));
    assert!(
        !dir.path().join("unrestricted").exists(),
        "empty folders go too"
    );

    assert_eq!(served.status("PUT", PROBE, "Hello, World!").await, 201);
    assert_eq!(served.read(PROBE).await.unwrap(), "Hello, World!");
}

#[tokio::test]
async fn other_methods_are_refused_with_the_allowed_ones() {
    let dir = tempfile::tempdir().unwrap();
    let served = Served::new(&small(dir.path(), MIB)).await;
    for method in ["POST", "PROPFIND", "MKCOL", "OPTIONS", "MOVE"] {
        let response = served.send(method, "/sccache/a/b/c/abc", "").await;
        assert_eq!(response.status(), 405, "{method}");
        assert_eq!(
            response.headers()[header::ALLOW],
            "GET, HEAD, PUT, DELETE",
            "{method}"
        );
    }
}

#[test]
fn only_plain_relative_names_are_keys() {
    let deep = ["a"; MAX_SEGMENTS].join("/");
    let long = "a".repeat(MAX_KEY);
    for key in [
        PROBE,
        "0/a/f/0af0123456789abcdef",
        "v1.2_x-y",
        "...",
        &deep,
        &long,
    ] {
        for (bucket, folder) in [
            (SccacheBucket::Unrestricted, "unrestricted"),
            (SccacheBucket::Restricted, "restricted"),
        ] {
            let path = format!("{folder}/{key}");
            assert_eq!(Key::parse(bucket, key), Some(Key(path)), "{key}");
        }
    }
    let too_deep = format!("{deep}/a");
    let too_long = format!("{long}a");
    for key in [
        "",
        "/",
        "/etc/passwd",
        "a/",
        "a//b",
        ".",
        "..",
        "../x",
        "a/../../x",
        "a/./b",
        "%2e%2e/x",
        "a%2f..%2fb",
        "a%00b",
        "a\\..\\b",
        "a\nb",
        "a b",
        "\u{e9}",
        ".tmp",
        ".tmp/1-0.tmp",
        "a/.tmp/b",
        ".quota.lock",
        "a/.quota.lock",
        &too_deep,
        &too_long,
    ] {
        assert_eq!(Key::parse(BUCKET, key), None, "{key:?}");
    }
}

#[tokio::test]
async fn a_bad_key_reaches_no_file_over_http() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("cache");
    fs::create_dir(&root).unwrap();
    fs::write(dir.path().join("secret"), "outside").unwrap();
    let served = Served::new(&small(&root, MIB)).await;
    for path in [
        "../secret",
        "../restricted/entry",
        "a/../../secret",
        "%2e%2e/secret",
        "..%2fsecret",
        "",
        ".quota.lock",
        ".tmp/x",
        "a/b?x=1",
    ] {
        for method in ["GET", "PUT", "DELETE"] {
            let request = format!(
                "{method} /sccache/{path} HTTP/1.1\r\nHost: bridge\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
            );
            let response = served.raw(&request).await;
            assert!(
                response.starts_with("HTTP/1.1 400"),
                "{method} {path}: {response}"
            );
        }
    }
    assert_eq!(
        fs::read_to_string(dir.path().join("secret")).unwrap(),
        "outside"
    );
}

#[tokio::test]
async fn links_and_folders_are_no_entries() {
    let outside = tempfile::tempdir().unwrap();
    fs::write(outside.path().join("file"), "outside").unwrap();
    let dir = tempfile::tempdir().unwrap();
    let cache = small(dir.path(), MIB);
    let served = Served::new(&cache).await;
    fs::create_dir_all(on_disk(dir.path(), "a")).unwrap();
    symlink(outside.path().join("file"), on_disk(dir.path(), "link")).unwrap();
    symlink(outside.path(), on_disk(dir.path(), "folder")).unwrap();
    for key in ["link", "folder", "folder/file", "a"] {
        assert_eq!(served.status("GET", key, "").await, 404, "{key}");
        assert_eq!(served.status("DELETE", key, "").await, 404, "{key}");
        assert_eq!(served.status("PUT", key, "x").await, 409, "{key}");
    }
    assert_eq!(served.status("PUT", "entry", "x").await, 201);
    assert_eq!(served.status("GET", "entry/below", "").await, 404);
    assert_eq!(served.status("PUT", "entry/below", "x").await, 409);
    settles_at(&cache, BLOCK).await;
    assert_eq!(staged(dir.path()), 0);
    assert_eq!(
        fs::read_to_string(outside.path().join("file")).unwrap(),
        "outside"
    );
    assert_eq!(fs::read_dir(outside.path()).unwrap().count(), 1);
}

#[tokio::test]
async fn only_an_allowed_peer_gets_past_the_door() {
    let dir = tempfile::tempdir().unwrap();
    let cache = small(dir.path(), MIB);
    Served::new(&cache).await.status("PUT", "entry", "x").await;
    for (peer, status, code) in [
        (SccachePeer::Denied, 403, "sccache_peer_refused"),
        (SccachePeer::Unavailable, 503, "sccache_peer_unavailable"),
    ] {
        let served = Served::behind(door().with_sccache(cache.clone(), answer(peer))).await;
        // Neither the method nor the key is looked at first.
        for (method, key) in [
            ("GET", "entry"),
            ("HEAD", "entry"),
            ("PUT", "entry"),
            ("DELETE", "entry"),
            ("POST", "entry"),
            ("GET", "a//b"),
        ] {
            let response = served.send(method, &format!("/sccache/{key}"), "y").await;
            assert_eq!(response.status(), status, "{method} {key}");
            if method != "HEAD" {
                let body = response.into_body().collect().await.unwrap().to_bytes();
                assert_eq!(body, format!(r#"{{"error":{{"code":"{code}"}}}}"#));
            }
        }
    }
    assert_eq!(
        fs::read_to_string(on_disk(dir.path(), "entry")).unwrap(),
        "x"
    );
}

#[tokio::test]
async fn a_door_without_a_cache_and_the_bridge_address_itself_get_none() {
    let served = Served::behind(door()).await;
    assert_eq!(served.status("GET", "entry", "").await, 404);
    let dir = tempfile::tempdir().unwrap();
    let cache = small(dir.path(), MIB);
    let door = door().with_sccache(cache, answer(SccachePeer::Allowed(BUCKET)));
    let bridge = Served {
        address: listen(door, Some("127.0.0.1".parse().unwrap())).await,
        ..served
    };
    assert_eq!(bridge.status("PUT", "entry", "x").await, 404);
    assert_eq!(bridge.send("GET", "/_orbit/ready", "").await.status(), 200);
    assert!(!dir.path().join("entry").exists());
}

#[tokio::test]
async fn an_entry_over_the_limit_is_refused_and_leaves_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let cache = small(dir.path(), 64 * MIB);
    let served = Served::new(&cache).await;
    let request = |headers: &str, body: &str| {
        format!("PUT /sccache/entry HTTP/1.1\r\nHost: bridge\r\n{headers}\r\n\r\n{body}")
    };
    // Announced: refused before a byte is read.
    let response = served.raw(&request("Content-Length: 1048577", "")).await;
    assert!(response.starts_with("HTTP/1.1 413"), "{response}");
    assert!(
        response.to_ascii_lowercase().contains("connection: close"),
        "{response}"
    );
    // Unannounced: refused when it gets too long.
    let chunk = format!("100001\r\n{}\r\n", "x".repeat(0x10_0001));
    let response = served
        .raw(&request("Transfer-Encoding: chunked", &chunk))
        .await;
    assert!(response.starts_with("HTTP/1.1 413"), "{response}");
    settles_at(&cache, 0).await;
    assert_eq!(staged(dir.path()), 0);
    assert!(!dir.path().join("entry").exists());
}

#[tokio::test]
async fn an_upload_of_unknown_length_reserves_as_it_grows() {
    let dir = tempfile::tempdir().unwrap();
    let cache = small(dir.path(), 64 * MIB);
    let served = Served::new(&cache).await;
    let chunk = format!("{:x}\r\n{}\r\n", 100_000, "x".repeat(100_000));
    let response = served
        .raw(&format!(
            "PUT /sccache/entry HTTP/1.1\r\nHost: bridge\r\nConnection: close\r\nTransfer-Encoding: chunked\r\n\r\n{chunk}{chunk}0\r\n\r\n"
        ))
        .await;
    assert!(response.starts_with("HTTP/1.1 201"), "{response}");
    assert_eq!(served.read("entry").await.unwrap().len(), 200_000);
    let used = charge(200_000);
    assert_eq!(counted(&cache), (used, used));
}

#[tokio::test]
async fn a_stalled_and_an_abandoned_upload_give_their_space_back() {
    let dir = tempfile::tempdir().unwrap();
    let cache = SccacheCache::with_limits(
        dir.path().to_owned(),
        64 * MIB,
        MIB,
        Duration::from_millis(300),
    );
    let served = Served::new(&cache).await;
    let request =
        "PUT /sccache/entry HTTP/1.1\r\nHost: bridge\r\nContent-Length: 100000\r\n\r\npart";
    let response = served.raw(request).await;
    assert!(response.starts_with("HTTP/1.1 408"), "{response}");
    settles_at(&cache, 0).await;

    let patient = small(dir.path(), 64 * MIB);
    let served = Served::new(&patient).await;
    let mut stream = TcpStream::connect(served.address).await.unwrap();
    stream.write_all(request.as_bytes()).await.unwrap();
    // The reservation is there before the body is.
    settles_at(&patient, charge(100_000)).await;
    assert_eq!(staged(dir.path()), 1);
    drop(stream);
    settles_at(&patient, 0).await;
    assert_eq!(staged(dir.path()), 0);
    assert!(!dir.path().join("entry").exists());
}

#[tokio::test]
async fn a_full_cache_evicts_the_least_recently_used_entries() {
    let dir = tempfile::tempdir().unwrap();
    let cache = small(dir.path(), 10 * BLOCK);
    let served = Served::new(&cache).await;
    assert_eq!(served.status("PUT", PROBE, "probe").await, 201);
    age(&on_disk(dir.path(), PROBE), 9_000);
    for entry in 0..9_u32 {
        let key = format!("{entry}/x/entry");
        assert_eq!(served.status("PUT", &key, "entry").await, 201);
        age(&on_disk(dir.path(), &key), 8_000 - u64::from(entry));
    }
    assert_eq!(counted(&cache), (10 * BLOCK, 10 * BLOCK));
    // The oldest entry is read, so it is the newest now.
    assert_eq!(served.read("0/x/entry").await.unwrap(), "entry");
    assert_eq!(served.status("PUT", "new", "entry").await, 201);
    // One entry has to go for the new one, and one more to reach 90%.
    assert_eq!(counted(&cache), (9 * BLOCK, 9 * BLOCK));
    for (key, kept) in [
        ("0/x/entry", true),
        ("1/x/entry", false),
        ("2/x/entry", false),
        ("3/x/entry", true),
        ("new", true),
        (PROBE, true),
    ] {
        assert_eq!(served.read(key).await.is_some(), kept, "{key}");
    }
    assert!(!on_disk(dir.path(), "1").exists(), "empty folders go too");
}

/// The door alone decides the bucket: the same key is another entry for each, whatever a client asks for.
#[tokio::test]
async fn no_bucket_reads_overwrites_or_deletes_the_others_entries() {
    let dir = tempfile::tempdir().unwrap();
    let cache = small(dir.path(), 64 * MIB);
    let doors = [
        Served::bucket(&cache, SccacheBucket::Unrestricted).await,
        Served::bucket(&cache, SccacheBucket::Restricted).await,
    ];
    let folders = ["unrestricted", "restricted"];
    for key in ["a/b/c/abc", PROBE] {
        for own in [0, 1] {
            let (mine, other) = (&doors[own], &doors[1 - own]);
            assert_eq!(mine.status("PUT", key, "mine").await, 201);
            // Not under its own name, nor by naming the other's folder.
            for attempt in [key.to_owned(), format!("{}/{key}", folders[own])] {
                assert_eq!(other.read(&attempt).await, None, "{attempt}");
                assert_eq!(other.status("HEAD", &attempt, "").await, 404);
                assert_eq!(other.status("DELETE", &attempt, "").await, 404);
                assert_eq!(other.status("PUT", &attempt, "theirs").await, 201);
                assert_eq!(mine.read(key).await.unwrap(), "mine", "{attempt}");
                assert_eq!(other.read(&attempt).await.unwrap(), "theirs");
                assert_eq!(other.status("DELETE", &attempt, "").await, 204);
                assert_eq!(mine.read(key).await.unwrap(), "mine", "{attempt}");
            }
            let request = format!(
                "GET /sccache/../{}/{key} HTTP/1.1\r\nHost: bridge\r\nConnection: close\r\n\r\n",
                folders[own]
            );
            let response = other.raw(&request).await;
            assert!(response.starts_with("HTTP/1.1 400"), "{response}");
            assert_eq!(mine.status("DELETE", key, "").await, 204);
        }
    }
    assert_eq!(counted(&cache), (0, 0));
}

/// One limit for the node: the oldest entry goes, whoever wrote it, and each bucket keeps its probe.
#[tokio::test]
async fn both_buckets_share_one_limit_and_one_eviction_order() {
    let dir = tempfile::tempdir().unwrap();
    let cache = small(dir.path(), 10 * BLOCK);
    let unrestricted = Served::bucket(&cache, SccacheBucket::Unrestricted).await;
    let restricted = Served::bucket(&cache, SccacheBucket::Restricted).await;
    for (door, folder) in [(&unrestricted, "unrestricted"), (&restricted, "restricted")] {
        assert_eq!(door.status("PUT", PROBE, "probe").await, 201);
        age(&dir.path().join(folder).join(PROBE), 9_000);
        // Below the top it is an entry like any other.
        assert_eq!(door.status("PUT", "x/.sccache_check", "x").await, 201);
        age(
            &dir.path().join(folder).join("x/.sccache_check"),
            if folder == "restricted" { 8_000 } else { 7_000 },
        );
    }
    for (door, folder, entries) in [
        (&unrestricted, "unrestricted", [6_000, 4_000, 2_000]),
        (&restricted, "restricted", [5_000, 3_000, 1_000]),
    ] {
        for seconds in entries {
            let key = format!("{seconds}/entry");
            assert_eq!(door.status("PUT", &key, "x").await, 201);
            age(&dir.path().join(folder).join(&key), seconds);
        }
    }
    assert_eq!(counted(&cache), (10 * BLOCK, 10 * BLOCK));
    let three = vec![0; 3 * usize::try_from(BLOCK).unwrap()];
    assert_eq!(restricted.status("PUT", "new", three).await, 201);
    assert_eq!(counted(&cache), (9 * BLOCK, 9 * BLOCK));
    for (door, key, kept) in [
        (&restricted, "x/.sccache_check", false),
        (&unrestricted, "x/.sccache_check", false),
        (&unrestricted, "6000/entry", false),
        (&restricted, "5000/entry", false),
        (&unrestricted, "4000/entry", true),
        (&restricted, "3000/entry", true),
        (&unrestricted, PROBE, true),
        (&restricted, PROBE, true),
        (&restricted, "new", true),
    ] {
        assert_eq!(door.read(key).await.is_some(), kept, "{key}");
    }
    assert!(!dir.path().join("restricted/5000").exists());
}

#[tokio::test]
async fn an_entry_read_again_soon_is_not_marked_again() {
    let dir = tempfile::tempdir().unwrap();
    let served = Served::new(&small(dir.path(), MIB)).await;
    served.status("PUT", "entry", "x").await;
    let modified = || {
        fs::metadata(on_disk(dir.path(), "entry"))
            .unwrap()
            .modified()
            .unwrap()
    };
    age(&on_disk(dir.path(), "entry"), 60);
    let before = modified();
    served.read("entry").await.unwrap();
    assert_eq!(modified(), before);
    age(&on_disk(dir.path(), "entry"), 700);
    served.read("entry").await.unwrap();
    assert!(modified() > before);
}

#[tokio::test]
async fn uploads_in_progress_count_and_are_never_evicted() {
    let dir = tempfile::tempdir().unwrap();
    let cache = small(dir.path(), 10 * BLOCK);
    let served = Served::new(&cache).await;
    assert_eq!(served.status("PUT", "old", "x").await, 201);
    let (upload, _file) = Upload::begin(&cache.0, 8 * BLOCK).unwrap().unwrap();
    // Not even an empty cache could take it beside the upload, so nothing is evicted for it.
    let three = vec![0; 3 * usize::try_from(BLOCK).unwrap()];
    assert_eq!(served.status("PUT", "new", three.clone()).await, 507);
    assert_eq!(served.read("old").await.unwrap(), "x");
    assert_eq!(counted(&cache), (9 * BLOCK, 9 * BLOCK));
    drop(upload);
    settles_at(&cache, BLOCK).await;
    assert_eq!(served.status("PUT", "new", three).await, 201);
}

/// The old and the new proxy of a handover are two processes on one folder: neither shares memory with the other.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn two_proxies_keep_one_limit_together() {
    let dir = tempfile::tempdir().unwrap();
    let capacity = 40 * BLOCK;
    let caches = [small(dir.path(), capacity), small(dir.path(), capacity)];
    let doors = [
        Served::bucket(&caches[0], SccacheBucket::Unrestricted).await,
        Served::bucket(&caches[1], SccacheBucket::Restricted).await,
    ];
    let body = vec![7_u8; 2 * usize::try_from(BLOCK).unwrap()];
    let uploads = (0..160_usize).map(|entry| {
        let (door, body) = (&doors[entry % 2], body.clone());
        async move {
            let key = format!("{:x}/{entry}", entry % 16);
            let status = door.status("PUT", &key, body).await;
            // Uploads in progress may hold everything for a moment.
            assert!([201, 507].contains(&status), "{status}");
        }
    });
    let watch = async {
        loop {
            let (counted, found) = counted(&caches[0]);
            assert!(counted <= capacity && found <= capacity);
            assert_eq!(counted, found);
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    };
    tokio::select! {
        _ = futures::future::join_all(uploads) => {}
        () = watch => {}
    }
    let (counted, found) = counted(&caches[1]);
    assert_eq!(counted, found);
    assert!((1..=capacity).contains(&counted), "{counted}");
    assert_eq!(staged(dir.path()), 0);
}

/// Whenever nobody holds the lock, the count is what a walk finds: an eviction writes down what it walked.
#[test]
fn the_count_matches_the_folder_between_any_two_steps() {
    let dir = tempfile::tempdir().unwrap();
    let cache = small(dir.path(), 64 * MIB);
    let steps = cache.clone();
    fs::create_dir_all(on_disk(dir.path(), "folder")).unwrap();
    std::thread::scope(|scope| {
        let uploads = scope.spawn(move || {
            for turn in 0..400_u64 {
                let begin = || Upload::begin(&steps.0, 9 * BLOCK).unwrap().unwrap().0;
                let mut upload = begin();
                assert!(upload.grow(12 * BLOCK).unwrap());
                drop(upload);
                let entry = Key::parse(BUCKET, "a/entry").unwrap();
                begin().commit(&entry, (turn % 9) * BLOCK).unwrap().unwrap();
                let blocked = Key::parse(BUCKET, "folder").unwrap();
                assert_eq!(begin().commit(&blocked, BLOCK).unwrap(), None);
                assert!(steps.0.delete(&entry).unwrap());
            }
        });
        while !uploads.is_finished() {
            let (counted, found) = counted(&cache);
            assert_eq!(counted, found);
        }
        uploads.join().unwrap();
    });
    assert_eq!(counted(&cache), (0, 0));
}

#[test]
fn a_start_counts_again_and_removes_only_abandoned_uploads() {
    let dir = tempfile::tempdir().unwrap();
    let cache = small(dir.path(), 10 * BLOCK);
    fs::create_dir_all(dir.path().join("restricted/b")).unwrap();
    fs::create_dir(dir.path().join(STAGING)).unwrap();
    for (name, seconds) in [
        ("restricted/b/entry", 100),
        (".tmp/1-0.tmp", 11),
        // Its proxy may still be writing it.
        (".tmp/1-1.tmp", 9),
    ] {
        fs::write(dir.path().join(name), "x").unwrap();
        age(&dir.path().join(name), seconds);
    }
    fs::write(dir.path().join(QUOTA), "99999999999999999999").unwrap();
    cache.reconcile();
    assert_eq!(counted(&cache), (2 * BLOCK, 2 * BLOCK));
    assert!(!dir.path().join(".tmp/1-0.tmp").exists());
    assert!(dir.path().join(".tmp/1-1.tmp").exists());

    // A torn or lost count is taken again too, and a folder over a lowered limit shrinks to it.
    fs::write(dir.path().join(QUOTA), "12").unwrap();
    assert_eq!(counted(&cache).0, 2 * BLOCK);
    for entry in 0..8 {
        fs::create_dir_all(on_disk(dir.path(), "e")).unwrap();
        fs::write(on_disk(dir.path(), &format!("e/{entry}")), "x").unwrap();
    }
    small(dir.path(), 5 * BLOCK).reconcile();
    assert!(counted(&cache).0 <= 5 * BLOCK);
    assert!(!dir.path().join("restricted").exists());
}

#[tokio::test]
async fn a_cleared_folder_works_again_without_a_restart() {
    let dir = tempfile::tempdir().unwrap();
    let cache = small(dir.path(), MIB);
    let served = Served::new(&cache).await;
    assert_eq!(served.status("PUT", "a/entry", "x").await, 201);
    for item in fs::read_dir(dir.path()).unwrap() {
        let path = item.unwrap().path();
        if path.is_dir() {
            fs::remove_dir_all(path).unwrap();
        } else {
            fs::remove_file(path).unwrap();
        }
    }
    assert_eq!(served.status("GET", "a/entry", "").await, 404);
    assert_eq!(served.status("PUT", "a/entry", "x").await, 201);
    assert_eq!(counted(&cache), (BLOCK, BLOCK));
}

/// The pinned `sccache` itself, as two containers run it: what one compiled is a hit for the other, each through a server
/// of its own. A task's container in the other bucket starts from nothing, and one the door refuses still compiles.
/// `ORBIT_TEST_SCCACHE` names the binary.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires ORBIT_TEST_SCCACHE"]
async fn sccache_shares_what_it_compiles_between_two_servers() {
    let binary = std::env::var_os("ORBIT_TEST_SCCACHE").unwrap();
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("cache");
    fs::create_dir(&root).unwrap();
    let address = listen(
        door().with_sccache(
            SccacheCache::new(root.clone()),
            answer(SccachePeer::Allowed(BUCKET)),
        ),
        None,
    )
    .await;
    let refusing = listen(
        door().with_sccache(
            SccacheCache::new(root.clone()),
            answer(SccachePeer::Unavailable),
        ),
        None,
    )
    .await;
    let restricted = listen(
        door().with_sccache(
            SccacheCache::new(root.clone()),
            answer(SccachePeer::Allowed(SccacheBucket::Restricted)),
        ),
        None,
    )
    .await;
    let work = dir.path().join("work");
    fs::create_dir(&work).unwrap();
    fs::write(work.join("probe.rs"), "pub fn answer() -> u32 { 42 }\n").unwrap();
    tokio::task::spawn_blocking(move || {
        let run = |container: &str, door: SocketAddr, args: &[&str]| {
            let out = std::process::Command::new(&binary)
                .args(args)
                .current_dir(&work)
                .env_remove("SCCACHE_DIR")
                .env_remove("RUSTC_WRAPPER")
                .env("SCCACHE_SERVER_UDS", work.join(format!("{container}.sock")))
                .env("SCCACHE_WEBDAV_ENDPOINT", format!("http://{door}/sccache"))
                .env("SCCACHE_WEBDAV_DISABLE_CREATE_DIR", "true")
                .env("SCCACHE_SKIP_CACHE_CHECK", "true")
                .output()
                .unwrap();
            assert!(out.status.success(), "{container} {args:?}: {out:?}");
            out.stdout
        };
        let compile = [
            "rustc",
            "--crate-name=probe",
            "--crate-type=lib",
            "--emit=dep-info,metadata,link",
            "--out-dir=out",
            "probe.rs",
        ];
        // The first has no cache at all, and still compiles.
        for (container, door, hits, entries) in [
            ("refused", refusing, 0, false),
            ("first", address, 0, true),
            ("second", address, 1, true),
            ("task", restricted, 0, true),
            ("next task", restricted, 1, true),
        ] {
            let _ = fs::remove_dir_all(work.join("out"));
            fs::create_dir(work.join("out")).unwrap();
            run(container, door, &compile);
            assert!(work.join("out/libprobe.rlib").exists(), "{container}");
            // The server writes an entry after it answered, and before it stops.
            let stats = run(container, door, &["--show-stats", "--stats-format=json"]);
            run(container, door, &["--stop-server"]);
            let stats: serde_json::Value = serde_json::from_slice(&stats).unwrap();
            let found = stats["stats"]["cache_hits"]["counts"]["Rust"]
                .as_u64()
                .unwrap_or_default();
            assert_eq!(found, hits, "{container}: {stats}");
            let kept = fs::read_dir(&root)
                .unwrap()
                .any(|item| !item.unwrap().file_name().to_string_lossy().starts_with('.'));
            assert_eq!(kept, entries, "{container}");
        }
    })
    .await
    .unwrap();
}
