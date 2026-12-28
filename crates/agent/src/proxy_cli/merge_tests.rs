use super::*;
use crate::proxy_checks::Checks;
use orbit_ai_forwarder::{
    CredentialDecision, CredentialVerifier, InstanceCredential, Pending, Router, RouterKey,
    Upstream, Upstreams,
};
use std::fs;
use tokio::{
    io::{AsyncReadExt as _, AsyncWriteExt as _},
    net::{TcpStream, UnixListener},
    task::JoinHandle,
};

const ANNOTATIONS: &str = "GET /api/v1/annotations HTTP/1.1\r\nHost: bridge\r\nAuthorization: Bearer instance-7.original\r\nConnection: close\r\n\r\n";
const MODEL: &str = "POST /v1/messages HTTP/1.1\r\nHost: bridge\r\nAuthorization: Bearer instance-7.original\r\nContent-Length: 13\r\nConnection: close\r\n\r\n{\"model\":\"m\"}";

/// What the agent knows: Instance 7's credential, and the router at this address.
struct Node(SocketAddr);

impl CredentialVerifier for Node {
    fn verify<'a>(&'a self, key: &'a InstanceCredential) -> Pending<'a, CredentialDecision> {
        assert_eq!(key.expose(), "instance-7.original");
        Box::pin(std::future::ready(CredentialDecision::Verified {
            instance_id: 7,
            guarded: false,
        }))
    }
}

impl Upstreams for Node {
    fn upstream<'a>(&'a self, key: &'a InstanceCredential) -> Pending<'a, Upstream> {
        assert_eq!(key.expose(), "instance-7.original");
        Box::pin(std::future::ready(Upstream::Direct(Router {
            url: format!("http://{}/router", self.0),
            key: RouterKey::new("node-key".into()),
        })))
    }
}

struct Pair {
    _dir: tempfile::TempDir,
    _marker: fs::File,
    config: Config,
    services: SocketAddr,
    sockets: [std::net::TcpListener; 2],
    hub: TcpListener,
    retire: watch::Sender<()>,
    task: JoinHandle<anyhow::Result<()>>,
}

impl Pair {
    /// With `models`, the node holds a router key and admits the credential itself.
    async fn start(models: bool) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let owners = dir.path().join("proxy");
        fs::create_dir(&owners).unwrap();
        fs::write(owners.join("owners.revision"), "1").unwrap();
        fs::write(
            owners.join("owners.json"),
            r#"{"revision":1,"owners":{"127.0.0.1":7}}"#,
        )
        .unwrap();
        fs::write(owners.join("node.proof"), "signed").unwrap();
        let marker = fs::File::open(owners.join("owners.revision")).unwrap();
        marker.try_lock().unwrap();
        let hub = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let origin = hub.local_addr().unwrap();
        let policy =
            serde_json::json!({"origin":origin, "revision":1, "instances":{"7":{"allow":[]}}});
        fs::write(dir.path().join("egress.json"), policy.to_string()).unwrap();
        // The agent's own end of the socket, so what the door reads is what an agent writes.
        let checks = Checks {
            credentials: Node(origin),
            upstreams: Node(origin),
            origin: move || std::future::ready(Some(origin)),
            active: move || std::future::ready(models),
        };
        let socket = UnixListener::bind(owners.with_extension("checks.sock")).unwrap();
        tokio::spawn(checks.serve(socket));
        let internet = bind("127.0.0.2:0".parse().unwrap()).unwrap();
        let listener = bind("127.0.0.2:0".parse().unwrap()).unwrap();
        let services = listener.local_addr().unwrap();
        let sockets = [&internet, &listener].map(|socket| {
            std::net::TcpListener::from(socket.as_fd().try_clone_to_owned().unwrap())
        });
        let mut config = Config::new(
            internet.local_addr().unwrap(),
            "127.0.0.0/8".parse().unwrap(),
        );
        config.owner_dir = owners;
        config.policy_dir = dir.path().to_owned();
        config.upstream_proxy = Some(UpstreamProxy::parse(&format!("http://{origin}")).unwrap());
        let (retire, shutdown) = watch::channel(());
        let task = tokio::spawn(serve_pair(config.clone(), internet, listener, shutdown));
        Self {
            _dir: dir,
            _marker: marker,
            config,
            services,
            sockets,
            hub,
            retire,
            task,
        }
    }

    async fn replace(&mut self) -> JoinHandle<anyhow::Result<()>> {
        let [internet, services] = self
            .sockets
            .each_ref()
            .map(|socket| TcpListener::from_std(socket.try_clone().unwrap()).unwrap());
        let (retire, shutdown) = watch::channel(());
        let next = tokio::spawn(serve_pair(
            self.config.clone(),
            internet,
            services,
            shutdown,
        ));
        self.retire.send_replace(());
        self.retire = retire;
        tokio::task::yield_now().await;
        assert!(!self.task.is_finished());
        for addr in [self.config.listen, self.services] {
            TcpStream::connect(addr).await.unwrap();
        }
        std::mem::replace(&mut self.task, next)
    }

    async fn upstream(&self) -> (TcpStream, String) {
        let (mut stream, _) = self.hub.accept().await.unwrap();
        let mut request = Vec::new();
        while !request.ends_with(b"\r\n\r\n") {
            request.push(stream.read_u8().await.unwrap());
        }
        (stream, String::from_utf8(request).unwrap())
    }
}

async fn send(addr: SocketAddr, request: &str) -> TcpStream {
    let mut client = TcpStream::connect(addr).await.unwrap();
    client.write_all(request.as_bytes()).await.unwrap();
    client
}

async fn response(mut client: TcpStream) -> String {
    let mut output = String::new();
    client.read_to_string(&mut output).await.unwrap();
    output
}

#[tokio::test]
async fn proxy_merge_model_forwarding_disabled_keeps_annotation_routes() {
    let pair = Pair::start(false).await;
    let reply = response(send(pair.services, MODEL).await).await;
    assert!(
        reply.starts_with("HTTP/1.1 404") && reply.contains("model_route_not_found"),
        "{reply}"
    );
    let guest = send(pair.services, ANNOTATIONS).await;
    let (mut hub, request) = pair.upstream().await;
    assert!(request.starts_with("GET /api/v1/annotations HTTP/1.1"));
    assert!(request.contains("x-orbit-instance: 7\r\n"));
    assert!(request.contains("x-orbit-model-forwarder: signed\r\n"));
    assert!(!request.contains("original"));
    hub.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok")
        .await
        .unwrap();
    assert!(response(guest).await.ends_with("ok"));
}

#[tokio::test]
async fn devices_wiring_services_door_serves_devices_with_model_forwarding_disabled() {
    let pair = Pair::start(false).await;
    let guest = send(
        pair.services,
        "GET /api/v1/devices/nodes HTTP/1.1\r\nHost: bridge\r\nAuthorization: Bearer instance-7.original\r\nX-Orbit-Instance: 8\r\nConnection: close\r\n\r\n",
    )
    .await;
    let (mut hub, request) = pair.upstream().await;
    assert!(request.starts_with("GET /api/v1/devices/nodes HTTP/1.1"));
    assert!(request.contains("x-orbit-instance: 7\r\n"));
    assert!(request.contains("x-orbit-model-forwarder: signed\r\n"));
    assert_eq!(request.matches("x-orbit-instance").count(), 1);
    assert!(!request.contains("original"));
    let body = r#"{"data":{"nodes":[{"name":"mini","platforms":{}}]}}"#;
    let reply = format!(
        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n{body}",
        body.len()
    );
    hub.write_all(reply.as_bytes()).await.unwrap();
    let answer = response(guest).await;
    assert!(answer.starts_with("HTTP/1.1 200"), "{answer}");
    assert!(answer.contains(r#""name":"mini""#), "{answer}");
}

#[tokio::test]
async fn proxy_merge_separate_dialers() {
    let pair = Pair::start(false).await;
    let hub = pair.hub.local_addr().unwrap();
    let request = format!("GET http://{hub}/ HTTP/1.1\r\nHost: {hub}\r\nConnection: close\r\n\r\n");
    assert!(
        response(send(pair.config.listen, &request).await)
            .await
            .starts_with("HTTP/1.1 403")
    );
    let _guest = send(pair.services, ANNOTATIONS).await;
    assert!(
        pair.upstream()
            .await
            .1
            .starts_with("GET /api/v1/annotations ")
    );
}

async fn stream_across_replacement(models: bool) {
    let mut pair = Pair::start(models).await;
    let mut client = if models {
        send(pair.services, MODEL).await
    } else {
        send(pair.config.listen, "GET http://example.org/file HTTP/1.1\r\nHost: example.org\r\nConnection: close\r\n\r\n").await
    };
    let (mut upstream, request) = pair.upstream().await;
    if models {
        assert!(request.starts_with("POST /router/v1/messages "));
        assert!(request.contains("x-api-key: node-key\r\n"));
        assert!(!request.contains("signed"));
    } else {
        assert!(request.starts_with("GET http://example.org/file "));
    }
    assert!(!request.contains("original"));
    if models {
        upstream.read_exact(&mut [0; 13]).await.unwrap();
    }
    upstream
        .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 9\r\n\r\nfirst")
        .await
        .unwrap();
    let mut bytes = vec![];
    while !bytes.ends_with(b"first") {
        bytes.push(client.read_u8().await.unwrap());
    }
    let old = pair.replace().await;
    upstream.write_all(b"last").await.unwrap();
    assert!(response(client).await.contains("last"));
    old.await.unwrap().unwrap();
}

#[tokio::test]
async fn proxy_merge_active_download_survives_replacement() {
    stream_across_replacement(false).await;
}

#[tokio::test]
async fn proxy_merge_model_stream_survives_replacement() {
    stream_across_replacement(true).await;
}

#[test]
fn proxy_merge_existing_containers_keep_urls_and_credentials() {
    let gateway = "10.1.0.1";
    assert_eq!(
        crate::executor::roles::egress::origin(gateway),
        "http://10.1.0.1:3128"
    );
    let gateway = gateway.parse().unwrap();
    let enabled = orbit_ai_forwarder::model_files(Some((gateway, "instance-7.original")));
    let disabled = orbit_ai_forwarder::annotation_files(gateway, "instance-7.original");
    for files in [&enabled, &disabled] {
        let env = files[0].1.as_ref().unwrap();
        assert!(env.contains("ORBIT_SERVICES_URL=http://10.1.0.1:8319\n"));
        assert!(env.contains("ORBIT_MODEL_KEY=instance-7.original\n"));
    }
    assert!(
        enabled[0]
            .1
            .as_ref()
            .unwrap()
            .contains("ANTHROPIC_BASE_URL=http://10.1.0.1:8319\n")
    );
    assert!(!disabled[0].1.as_ref().unwrap().contains("ANTHROPIC"));
    assert!(disabled[2].1.is_none());
}

#[tokio::test]
async fn proxy_merge_connect_tunnel_holds_drain_for_at_most_fifteen_minutes() {
    let mut pair = Pair::start(false).await;
    let mut client = send(
        pair.config.listen,
        "CONNECT example.org:443 HTTP/1.1\r\nHost: example.org:443\r\n\r\n",
    )
    .await;
    let (mut upstream, request) = pair.upstream().await;
    assert!(request.starts_with("CONNECT example.org:443 "));
    upstream
        .write_all(b"HTTP/1.1 200 OK\r\n\r\n")
        .await
        .unwrap();
    let mut bytes = vec![];
    while !bytes.ends_with(b"\r\n\r\n") {
        bytes.push(client.read_u8().await.unwrap());
    }
    let old = pair.replace().await;
    upstream.write_all(b"x").await.unwrap();
    assert_eq!(client.read_u8().await.unwrap(), b'x');
    tokio::time::pause();
    tokio::time::advance(Duration::from_secs(899)).await;
    tokio::task::yield_now().await;
    assert!(!old.is_finished());
    // Allow the runtime to deliver the timer wakeup after the final second.
    tokio::time::timeout(Duration::from_secs(2), old)
        .await
        .expect("fifteen minute limit")
        .unwrap()
        .unwrap();
}
