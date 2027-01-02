//! A Mac's own handlers over a real message bus, beside the same ones over NATS.
//!
//! The NATS side is what the agent runs there, without the broker: the order pipeline behind the pull ([`OrderConsumer`]) and
//! [`rpc::answer_request`] behind the subscription. The test named `live_nats_` puts a real `nats-server` in front of them.
//!
//! The VMs belong to a stand-in for VMPal's CLI, the devices and what is installed to a fixture Mac. Signing, installs and scale
//! sets end at their own checks, as this host is trusted with none of them.

use std::collections::BTreeMap;
use std::net::Ipv4Addr;
use std::os::unix::fs::PermissionsExt as _;
use std::path::Path;
use std::sync::atomic::AtomicUsize;

use async_nats::jetstream::{self, AckKind};
use orbit_agent::bus_orders::{self, BusOrders};
use orbit_agent::hub_calls::{Log, Logs, serve_calls, serve_logs};
use orbit_ai_forwarder::{bus_connection, bus_reach};
use orbit_bus_client::Error;
use orbit_bus_client::client::Serving;
use orbit_bus_client::proto::{Refusal, code, fleet, order};
use orbit_proto::bulk::Carrier;
use orbit_proto::host_link::DevicesOrder;
use orbit_proto::jetstream::Acknowledge;
use orbit_proto::jetstream::testing::{Recorder, Sent};
use orbit_proto::rpc::{Answer, Call as _, kind};
use orbit_proto::seal::SealKey;
use orbit_proto::{ActionResult, Order, Receipt, action, ask, instance_inventory, rpc, stream};
use serde_json::{Value, json};
use tokio_util::bytes::Bytes;

use super::calls::{MacRpcHandler, conn_relay};
use super::context::{HostScans, MacContext};
use super::orders::{InFlight, MacOrderHandler};
use super::remote_control_terminal::tests as terminal;
use super::*;
use crate::journal::Journal;
use crate::orders::{
    ACK_WAIT, JetStreamReceipts, ORDER_SLOTS, OrderConsumer, OrderDelivery, OrderHandler,
    ReceiptSink,
};
use crate::test_bus::{Line, NODE, OTHER, SOON, eventually, logs, now, public};
use crate::test_nats::Nats;

const SECRET: &str = "synthetic-hunter2";
/// How long an answer may take.
const PATIENCE: Duration = Duration::from_secs(60);
/// How long short work may take beside something that stands still.
const BESIDE: Duration = Duration::from_secs(10);
/// What the fixture Mac is called.
const NAME: &str = "mini";

/// An order as JetStream delivers it.
struct Delivery {
    payload: Vec<u8>,
    acks: Recorder,
}

impl Acknowledge for Delivery {
    async fn acknowledge(&self, kind: AckKind) -> Result<(), async_nats::Error> {
        self.acks.acknowledge(kind).await
    }

    async fn acknowledge_confirmed(&self) -> Result<(), async_nats::Error> {
        self.acks.acknowledge_confirmed().await
    }
}

impl OrderDelivery for Delivery {
    fn payload(&self) -> &[u8] {
        &self.payload
    }
}

/// What the Hub stored.
#[derive(Clone, Default)]
struct Receipts(Arc<Mutex<Vec<Receipt>>>);

impl ReceiptSink for Receipts {
    async fn publish_receipt(&self, receipt: &Receipt) -> bool {
        self.0.lock().unwrap().push(receipt.clone());
        true
    }
}

/// VMPal's CLI in `dir`. It notes each run, cannot stop the VM of Instance 8, and stops the one of Instance 9 only once `go-on` is
/// there.
fn stand_in(dir: &Path) -> String {
    let script = format!(
        r#"#!/bin/sh
cd "{}" || exit 1
echo "$*" >> runs
case "$2 $3" in
"stop orbit-task-8") echo "the VM is busy" >&2; exit 1 ;;
"stop orbit-task-9")
    n=0
    while [ ! -e go-on ] && [ "$n" -lt 1500 ]; do sleep 0.02; n=$((n + 1)); done ;;
"list "*) cat vms ;;
"delete "*) echo '{{"vms":[]}}' > vms ;;
esac
"#,
        dir.display()
    );
    std::fs::write(dir.join("vms"), r#"{"vms":[]}"#).unwrap();
    std::fs::write(dir.join("runs"), "").unwrap();
    let file = dir.join("vmpal");
    std::fs::write(&file, script).unwrap();
    std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o700)).unwrap();
    file.display().to_string()
}

/// What the fixture Mac has installed: packages of Tool Managers, Orbit apps and the provider CLIs of its Conn Server. This
/// host's own may change between two calls.
#[derive(Clone)]
struct Installed {
    tools: host::FullToolScan,
    orbit_apps: BTreeMap<String, String>,
    provider_clis: orbit_proto::provider_cli::Report,
}

impl Installed {
    /// With `jq` at the version `jq`, the Remote Control app of the commit `app` and the Codex CLI at `codex`.
    fn new(jq: &str, app: &str, codex: &str) -> Self {
        let item = |name: &str, kind: &str, package: Option<&str>, current: &str| host::ToolItem {
            name: name.into(),
            kind: kind.into(),
            package: package.map(str::to_owned),
            current: current.into(),
            latest: current.into(),
            outdated: false,
            needs_quit: false,
            status: None,
            failed_operation: None,
        };
        let packages = json!({
            "brew": {"jq": [jq, "1.7.1"], "oniguruma": ["6.9.10"]},
            "brew-cask": {"firefox": ["146.0"]},
            "mas": {"497799835": ["27.0"]},
            "uv": {},
        });
        Self {
            tools: host::FullToolScan {
                items: vec![
                    item("firefox", "cask", None, "146.0"),
                    item("jq", "formula", None, jq),
                    item("Xcode", "mas", Some("497799835"), "27.0"),
                ],
                observed_managers: ["brew", "brew-cask", "mas", "uv"].map(Into::into).into(),
                packages: serde_json::from_value(packages).unwrap(),
                tool_updates: BTreeMap::new(),
            },
            orbit_apps: BTreeMap::from([("remote-control".into(), app.into())]),
            provider_clis: orbit_proto::provider_cli::Report {
                active: BTreeMap::from([("codex".into(), codex.into())]),
                host: Some(orbit_proto::provider_cli::HostUse::Managed),
                ..Default::default()
            },
        }
    }

    /// Reads what `installed` holds at each scan. Homebrew and its receipts are in `brew`.
    fn scans(installed: &Arc<Mutex<Self>>, brew: PathBuf) -> HostScans {
        let keg = brew.join("Cellar/oniguruma/6.9.10");
        std::fs::create_dir_all(&keg).unwrap();
        let receipt = json!({"poured_from_bottle": true, "arch": "arm64", "source": {"tap": "homebrew/core"}});
        std::fs::write(keg.join("INSTALL_RECEIPT.json"), receipt.to_string()).unwrap();
        std::fs::create_dir(brew.join("bin")).unwrap();
        std::fs::write(brew.join("bin/brew"), "").unwrap();
        let [tools, apps, clis] = [(); 3].map(|()| Arc::clone(installed));
        HostScans {
            tools: Box::new(move |_| Ok(tools.lock().unwrap().tools.clone())),
            orbit_apps: Box::new(move |_, _| apps.lock().unwrap().orbit_apps.clone()),
            provider_clis: Box::new(move |_, _| Some(clis.lock().unwrap().provider_clis.clone())),
            brew_prefixes: vec![brew],
        }
    }
}

/// A Mac that has both ways to its Hub, and shares the claims and the journal between them as an agent does.
struct World {
    line: Line,
    ctx: Arc<MacContext>,
    /// The LAN addresses the Mac sees. The host's own may change between two calls.
    lan: Arc<Mutex<Vec<Ipv4Addr>>>,
    installed: Arc<Mutex<Installed>>,
    devices: DevicesOrder,
    handler: MacOrderHandler,
    calls: Arc<MacRpcHandler>,
    journal: Journal,
    seal: Arc<SealKey>,
    nats: OrderConsumer<MacOrderHandler, Receipts>,
    /// The order service, which a test may replace.
    orders: Option<bus_orders::Serving>,
    _calls: Serving,
    /// Everything that any thread of the agent logged.
    log: Arc<Mutex<Vec<u8>>>,
    dir: tempfile::TempDir,
}

/// Runs `test` with a [`World`], as [`on_a_host`].
fn on_a_mac(test: impl AsyncFnOnce(&mut World)) {
    on_a_host(async |dir, log| {
        let mut world = World::new(dir, log).await;
        test(&mut world).await;
    });
}

/// Runs `test` on a runtime of its own, whose every thread logs to the same place and has the stand-in for VMPal. The VMs of the
/// tests beside it are another Mac's. Gives the folder of the stand-in and the log, and returns the runtime.
pub(super) fn on_a_host(
    test: impl AsyncFnOnce(tempfile::TempDir, Arc<Mutex<Vec<u8>>>),
) -> tokio::runtime::Runtime {
    let dir = tempfile::tempdir().unwrap();
    let vmpal = vmpal::StandIn::new(stand_in(dir.path()));
    let (log, _logging) = logs();
    let logging = tracing::dispatcher::get_default(Clone::clone);
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .on_thread_start(move || {
            vmpal::STAND_IN.set(Some(vmpal));
            std::mem::forget(tracing::dispatcher::set_default(&logging));
        })
        .build()
        .unwrap();
    runtime.block_on(test(dir, log));
    runtime
}

/// A connection to a broker that is not there.
async fn no_broker() -> async_nats::Client {
    let options = async_nats::ConnectOptions::new()
        .retry_on_initial_connect()
        .request_timeout(Some(Duration::from_millis(100)));
    options.connect("nats://127.0.0.1:9").await.unwrap()
}

impl World {
    async fn new(dir: tempfile::TempDir, log: Arc<Mutex<Vec<u8>>>) -> Self {
        let line = Line::start().await;
        let state = dir.path().join("state");
        std::fs::create_dir(&state).unwrap();
        let hub_key = HubKey::new(Some(public(&line.fleet.hub_key)));
        let (supervisor, devices) = super::devices::tests::fixture();
        let mut ctx = context::tests::ctx();
        ctx.node = NAME.into();
        ctx.wire = NODE.into();
        ctx.state_dir = state.display().to_string();
        ctx.sync = Arc::new(sync::MacSync::new(&ctx.state_dir));
        ctx.hub_key = hub_key.clone();
        ctx.devices = supervisor;
        ctx.scaleset = Arc::new(scaleset::NativeRunner::new(
            &state,
            scaleset::NativeRunnerConfig::default(),
        ));
        let lan = Arc::new(Mutex::new(vec![Ipv4Addr::new(192, 0, 2, 10)]));
        let seen = Arc::clone(&lan);
        ctx.lan_addresses = Box::new(move || seen.lock().unwrap().clone());
        let installed = Installed::new("1.8.1", &"a".repeat(40), "0.150.0");
        let installed = Arc::new(Mutex::new(installed));
        ctx.scans = Installed::scans(&installed, dir.path().join("homebrew"));
        let ctx = Arc::new(ctx);
        let journal = Journal::open(&context::journal_dir(&state)).unwrap();
        let handler = MacOrderHandler {
            uplink: line.uplink(),
            prefix: "orbit".into(),
            lane: Lane::new(NODE, over(line.uplink()), hub_key.clone(), &state),
            ctx: Arc::clone(&ctx),
            changed: Arc::default(),
            shutdown: Arc::default(),
            in_flight: InFlight::default(),
        };
        let relay = Arc::new(conn_relay(&ctx).unwrap());
        let calls = Arc::new(MacRpcHandler::new(
            Arc::clone(&ctx),
            relay,
            journal.clone(),
            handler.in_flight.clone(),
        ));
        let (own, receipts) = (journal.clone(), Receipts::default());
        let orders = BusOrders::new(NODE, hub_key, own, handler.clone(), receipts);
        let orders = Some(orders.serve(&line.node).await.unwrap());
        let serving = serve_calls(&line.node, NODE, Arc::clone(&calls)).await;
        let seal = Arc::new(SealKey::generate());
        let nats = OrderConsumer {
            node: NODE.into(),
            journal: journal.clone(),
            seal: Arc::clone(&seal),
            receipts: Receipts::default(),
            handler: MacOrderHandler {
                uplink: Uplink::over_nats(no_broker().await, "orbit", NODE),
                ..handler.clone()
            },
        };
        Self {
            line,
            ctx,
            lan,
            installed,
            devices,
            handler,
            calls,
            journal,
            seal,
            nats,
            orders,
            _calls: serving.unwrap(),
            log,
            dir,
        }
    }

    fn order(&self, id: &str, kind: &str, params: &Value) -> order::Order {
        order::Order {
            order_id: id.into(),
            kind: kind.into(),
            node: NODE.into(),
            expires_at: now() + 600,
            params: serde_json::to_vec(params).unwrap(),
        }
    }

    async fn send(&self, signed: Vec<u8>) -> Result<ActionResult, Error> {
        let subject = fleet::to_node(NODE, fleet::ORDER);
        let answer = self.line.hub.call(&subject, signed.into(), SOON).await?;
        Ok(serde_json::from_slice(&answer).unwrap())
    }

    async fn over_bus(&self, id: &str, kind: &str, params: &Value) -> ActionResult {
        let order = self.order(id, kind, params);
        let signed = order.sign(&self.line.fleet.hub_key).unwrap();
        self.send(signed).await.unwrap()
    }

    fn sealed(&self, id: &str, kind: &str, params: &Value) -> Vec<u8> {
        let expires = Utc::now() + chrono::TimeDelta::minutes(5);
        let recipient = self.seal.public();
        let order =
            Order::sealed(id.into(), kind.into(), NODE, params, expires, &recipient).unwrap();
        serde_json::to_vec(&order).unwrap()
    }

    /// Delivers the order over NATS, and gives what the agent told JetStream of it.
    async fn deliver(&self, id: &str, kind: &str, params: &Value) -> Vec<Sent> {
        let acks = Recorder::default();
        let delivery = Delivery {
            payload: self.sealed(id, kind, params),
            acks: acks.clone(),
        };
        self.nats.handle(delivery, ACK_WAIT).await;
        acks.sent()
    }

    async fn over_nats(&self, id: &str, kind: &str, params: &Value) -> ActionResult {
        let sent = self.deliver(id, kind, params).await;
        assert_eq!(sent.last(), Some(&Sent::DoubleAck), "{kind}");
        let receipts = self.nats.receipts.0.lock().unwrap();
        let receipt = receipts.iter().rfind(|receipt| receipt.order == id);
        receipt.unwrap().result.clone()
    }

    /// The answer to a call over the bus.
    async fn call(&self, payload: Vec<u8>) -> Vec<u8> {
        let subject = fleet::to_node(NODE, fleet::RPC);
        let answer = self.line.hub.call(&subject, payload.into(), PATIENCE).await;
        answer.unwrap().to_vec()
    }

    async fn outcome(&self, id: &str, wait_seconds: u64) -> rpc::OrderOutcomeReply {
        let id = id.to_owned();
        let request = rpc::Request::new(&rpc::OrderOutcome { id, wait_seconds }).unwrap();
        let answer = self.call(request.encode().unwrap().to_vec()).await;
        let answer: Answer<rpc::OrderOutcomeReply> = serde_json::from_slice(&answer).unwrap();
        answer.into_result().unwrap()
    }

    async fn cancel(&self, id: &str, kind: &str) -> rpc::CancelOrderReply {
        let call = rpc::CancelOrder {
            id: id.into(),
            kind: kind.into(),
        };
        let request = rpc::Request::new(&call).unwrap().encode().unwrap();
        let answer: Answer<rpc::CancelOrderReply> =
            serde_json::from_slice(&self.call(request.to_vec()).await).unwrap();
        answer.into_result().unwrap()
    }

    /// The runs of VMPal so far.
    fn vm_runs(&self) -> Vec<String> {
        let runs = std::fs::read_to_string(self.dir.path().join("runs")).unwrap();
        runs.lines().map(str::to_owned).collect()
    }

    /// Lets Instance 9's VM stop.
    fn go_on(&self) {
        std::fs::write(self.dir.path().join("go-on"), "").unwrap();
    }

    fn is_running(&self, id: &str) -> bool {
        self.handler.claim(id).is_err()
    }

    /// Neither what an order or a call holds nor what came of it is in any log, whichever thread wrote it.
    async fn assert_nothing_secret_is_logged(&self) {
        let blocking = tokio::task::spawn_blocking(|| tracing::trace!("a blocking thread"));
        let worker = tokio::spawn(async { tracing::trace!("a worker") });
        blocking.await.unwrap();
        worker.await.unwrap();
        let logged = String::from_utf8_lossy(&self.log.lock().unwrap()).into_owned();
        assert!(logged.contains("a blocking thread") && logged.contains("a worker"));
        assert!(!logged.contains(SECRET));
    }
}

/// `value` without what differs from one run to the next: its id, times and durations.
fn steady(value: &impl serde::Serialize) -> Value {
    fn scrub(value: &mut Value) {
        match value {
            Value::Object(members) => {
                members.retain(|name, _| {
                    !matches!(&**name, "id" | "phases" | "seq" | "boot_id")
                        && !name.ends_with("_at")
                });
                members.values_mut().for_each(scrub);
            }
            Value::Array(items) => items.iter_mut().for_each(scrub),
            _ => {}
        }
    }
    let mut value = serde_json::to_value(value).unwrap();
    scrub(&mut value);
    value
}

struct Case {
    kind: &'static str,
    params: Value,
    /// The code of its failure.
    ends: Result<(), &'static str>,
}

/// Orders of each family. Those that fail do so in the Mac's own handler.
fn cases(devices: &DevicesOrder) -> Vec<Case> {
    use orbit_proto::{macos_app_install, macos_signing};

    let case = |kind, params, ends| Case { kind, params, ends };
    let of = |id: u64| json!({"instance_id": id});
    let secret = || json!({"password": SECRET, "source_token": SECRET});
    let mut stranger = devices.clone();
    stranger.identity.as_mut().unwrap().target.node = "studio".into();
    let job = json!({
        "target": "macos_native", "run_id": "run-1", "runner_name": "runner-1", "jit_config": SECRET,
        "timeout_seconds": 60, "cleanup_timeout_seconds": 10,
    });
    vec![
        case(action::INSTANCE_SLEEP, of(7), Ok(())),
        case(action::INSTANCE_SLEEP, of(8), Err("operation.failed")),
        case(action::INSTANCE_DESTROY, of(7), Ok(())),
        case(action::INSTANCE_WAKE, json!({}), Err("validation.failed")),
        case(action::INSTANCE_CREATE, secret(), Err("validation.failed")),
        case(action::INSTANCE_CHECK, secret(), Err("validation.failed")),
        case(
            action::INSTANCE_TASK_EXPORT,
            secret(),
            Err("validation.failed"),
        ),
        case(
            action::MACOS_APP_SIGN,
            secret(),
            Err(macos_signing::error_code::HOST_REFUSED),
        ),
        case(
            action::MACOS_IOS_DELIVERY,
            secret(),
            Err("ios_delivery.host_refused"),
        ),
        case(
            action::MACOS_APP_INSTALL,
            secret(),
            Err(macos_app_install::error_code::VALIDATION_FAILED),
        ),
        case(action::DEVICES_CONVERGE, json!(devices), Ok(())),
        case(
            action::DEVICES_CONVERGE,
            json!(stranger),
            Err("validation.failed"),
        ),
        case(
            action::CI_SCALESET_RUN,
            job,
            Err("ci.macos_native_disabled"),
        ),
        case(
            action::METRICS_EXPORTER_CONVERGE,
            json!({}),
            Err("validation.failed"),
        ),
        case(action::TOOL_MANAGER_LIST, json!({}), Ok(())),
        case(
            action::LOG_STREAMS_APPLY,
            json!({"streams": []}),
            Err("node.unsupported_platform"),
        ),
    ]
}

/// VM, signing, install, Devices and scale set orders end the same over both, word for word. Sent again, over the way they came or
/// the other one, each is answered from the journal and nothing runs. What they were told in confidence is in no log.
#[test]
fn orders_end_the_same_over_both_and_run_once() {
    on_a_mac(async |mac| {
        for (at, case) in cases(&mac.devices).into_iter().enumerate() {
            let Case { kind, params, ends } = case;
            let ids = [format!("op.nats.{at}"), format!("op.bus.{at}")];
            let nats = mac.over_nats(&ids[0], kind, &params).await;
            let bus = mac.over_bus(&ids[1], kind, &params).await;
            assert_eq!(steady(&bus), steady(&nats), "{kind}");
            let said = if bus.ok {
                Ok(())
            } else {
                Err(bus.error_code.as_deref().unwrap_or_default())
            };
            assert_eq!(said, ends, "{kind}: {:?}", bus.error);

            let runs = mac.vm_runs();
            for (id, first) in ids.iter().zip([&nats, &bus]) {
                // The id of a run is its own.
                assert_eq!(mac.over_bus(id, kind, &params).await, *first, "{kind}");
                assert_eq!(mac.over_nats(id, kind, &params).await, *first, "{kind}");
            }
            assert_eq!(mac.vm_runs(), runs, "{kind} ran again");
        }
        assert_eq!(mac.ctx.devices.digest(), Some(mac.devices.digest()));
        let stops = mac.vm_runs();
        let stops = stops.iter().filter(|run| run.contains("stop orbit-task-7"));
        assert_eq!(stops.count(), 2, "once for each way");
        mac.assert_nothing_secret_is_logged().await;
    });
}

/// An order that somebody changed, that is for another node, that is too old or that another Hub signed is refused by the shared
/// checks. The Mac does nothing for it and notes nothing.
#[test]
fn a_tampered_or_misdirected_order_does_nothing_on_a_mac() {
    on_a_mac(async |mac| {
        let params = json!(mac.devices);
        let good = mac.order("op.devices.0", action::DEVICES_CONVERGE, &params);
        let hub = &mac.line.fleet.hub_key;
        let signed = good.sign(hub).unwrap();
        let mut altered = signed.clone();
        *altered.last_mut().unwrap() ^= 1;
        let changed = |change: fn(&mut order::Order)| {
            let mut order = mac.order("op.devices.0", action::DEVICES_CONVERGE, &params);
            change(&mut order);
            order.sign(hub).unwrap()
        };
        let stranger = ed25519_dalek::SigningKey::from_bytes(&[8; 32]);
        for (order, refusal) in [
            (altered, code::ORDER_INVALID),
            (good.sign(&stranger).unwrap(), code::ORDER_INVALID),
            (changed(|o| o.node = OTHER.into()), code::ORDER_WRONG_NODE),
            (changed(|o| o.node = NAME.into()), code::ORDER_WRONG_NODE),
            (changed(|o| o.expires_at = now()), code::ORDER_EXPIRED),
        ] {
            let refused = mac.send(order).await.unwrap_err();
            assert_eq!(refused.code(), Some(refusal));
        }
        assert_eq!(mac.ctx.devices.digest(), None);
        assert!(mac.journal.get("op.devices.0").unwrap().is_none());

        assert!(mac.send(signed).await.unwrap().ok);
        assert_eq!(mac.ctx.devices.digest(), Some(mac.devices.digest()));
    });
}

/// While one VM takes its time, other orders and calls are answered over both. The slow order itself is joined over the bus and left
/// alone over NATS, and the connection may go meanwhile.
#[test]
fn a_long_order_holds_up_no_short_one_and_no_call() {
    on_a_mac(async |mac| {
        let nine = json!({"instance_id": 9});
        let sleep = action::INSTANCE_SLEEP;
        let order = mac.order("op.long", sleep, &nine);
        let signed = order.sign(&mac.line.fleet.hub_key).unwrap();
        {
            let left = mac.send(signed.clone());
            let stopping = eventually("the VM is asked to stop", || mac.vm_runs().len() == 1);
            tokio::select! {
                ended = left => panic!("the VM stops slowly: {ended:?}"),
                () = stopping => {}
            }
        }

        let short = async {
            for at in 0..3 {
                let id = |way: &str| format!("op.short.{way}.{at}");
                assert!(mac.over_bus(&id("bus"), action::PING, &json!({})).await.ok);
                assert!(
                    mac.over_nats(&id("nats"), action::PING, &json!({}))
                        .await
                        .ok
                );
            }
            let logs = json!({"kind": kind::DOCKER_AVAILABLE, "params": {}});
            mac.call(logs.to_string().into()).await;
        };
        tokio::time::timeout(BESIDE, short)
            .await
            .expect("the long order held it up");
        assert!(mac.is_running("op.long"));
        assert_eq!(mac.deliver("op.long", sleep, &nine).await, []);

        mac.line.cut().await;
        mac.line.mend().await;
        assert!(mac.is_running("op.long"));
        let joined = async {
            // The node serves the new connection a moment after it stands.
            loop {
                match mac.send(signed.clone()).await {
                    Ok(result) => return result,
                    Err(Error::Refused(refusal)) if refusal.code == code::NO_SERVICE => {}
                    Err(error) => panic!("{error}"),
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        };
        let release = async {
            tokio::time::sleep(Duration::from_millis(500)).await;
            mac.go_on();
        };
        let (joined, ()) = tokio::join!(joined, release);
        assert!(joined.ok, "{joined:?}");
        assert_eq!(mac.over_nats("op.long", sleep, &nine).await, joined);
        assert_eq!(mac.vm_runs().len(), 1, "it ran once");
    });
}

/// An order that is cancelled before its turn never begins, whether it waits at the Hub, in JetStream, or here for one of the bus's
/// slots.
#[test]
fn an_order_cancelled_before_its_turn_never_begins() {
    on_a_mac(async |mac| {
        let devices = json!(mac.devices);
        let kind = action::DEVICES_CONVERGE;
        for id in ["op.early.bus", "op.early.nats"] {
            assert_eq!(mac.cancel(id, kind).await, rpc::CancelOrderReply::Fenced);
        }
        let bus = mac.over_bus("op.early.bus", kind, &devices).await;
        let nats = mac.over_nats("op.early.nats", kind, &devices).await;
        assert_eq!(steady(&bus), steady(&nats));
        assert_eq!(bus.error_code.as_deref(), Some(rpc::CANCELLED));

        let nine = json!({"instance_id": 9});
        let ids: Vec<_> = (0..ORDER_SLOTS).map(|at| format!("op.busy.{at}")).collect();
        let busy = ids
            .iter()
            .map(|id| mac.over_bus(id, action::INSTANCE_SLEEP, &nine));
        let busy = futures::future::join_all(busy);
        let waiting = async {
            let all_run = || ids.iter().all(|id| mac.journal.get(id).unwrap().is_some());
            eventually("every slot is taken", all_run).await;
            let queued = mac.over_bus("op.queued", kind, &devices);
            let cancel = async {
                eventually("the order waits for a slot", || mac.is_running("op.queued")).await;
                let answer = mac.cancel("op.queued", kind).await;
                assert_eq!(answer, rpc::CancelOrderReply::Signaled);
                mac.go_on();
            };
            tokio::join!(queued, cancel).0
        };
        let (busy, queued) = tokio::join!(busy, waiting);
        assert!(busy.iter().all(|result| result.ok));
        assert_eq!(steady(&queued), steady(&nats), "as over NATS");
        assert_eq!(mac.ctx.devices.digest(), None, "it never began");
    });
}

/// The Mac's own claims and journal around a scale set runner on a simulated host: this one is trusted with none.
struct ScaleSetMac(MacOrderHandler, Arc<scaleset::tests::Fixture>);

impl OrderHandler for ScaleSetMac {
    type Claim = <MacOrderHandler as OrderHandler>::Claim;
    type After = ();

    fn claim(&self, id: &str) -> Result<Self::Claim, crate::orders::ClaimBusy> {
        self.0.claim(id)
    }

    async fn execute<D: OrderDelivery>(
        &self,
        _: &D,
        _: &Self::Claim,
        _: bool,
        _: DateTime<Utc>,
        mut request: orbit_proto::ActionRequest,
        _: Duration,
    ) -> (ActionResult, Option<()>) {
        let runner = Arc::clone(&self.1);
        let run = move || runner.run("op.ci", &mut request);
        (tokio::task::spawn_blocking(run).await.unwrap(), None)
    }

    async fn on_settled(&self, _: &Order, _: &ActionResult, _: bool, _: bool, _: Option<()>) {}
}

/// A Hub that restarts during a scale set job lost its call. It asks the Mac what became of the order: nothing is ended while the job
/// runs, and once it did the whole result is there, with the proof that the Mac cleaned up. No question starts the job again.
#[test]
fn a_scale_set_result_is_found_after_its_caller_was_lost() {
    use orbit_proto::rpc::OrderOutcomeReply::{Ended, Interrupted, Running, Unknown};
    use orbit_proto::scaleset::RunOutcome;

    on_a_mac(async |mac| {
        let root = mac.dir.path().canonicalize().unwrap().join("ci");
        std::fs::create_dir(&root).unwrap();
        let ci = Arc::new(scaleset::tests::Fixture::new(&root));
        drop(mac.orders.take());
        let orders = BusOrders::new(
            NODE,
            mac.ctx.hub_key.clone(),
            mac.journal.clone(),
            ScaleSetMac(mac.handler.clone(), Arc::clone(&ci)),
            Receipts::default(),
        );
        mac.orders = Some(orders.serve(&mac.line.node).await.unwrap());
        let job = scaleset::tests::Fixture::job("run-1", "runner-1", SECRET);
        assert_eq!(mac.outcome("op.ci", 0).await, Unknown);

        let order = mac.order("op.ci", action::CI_SCALESET_RUN, &job);
        let signed = order.sign(&mac.line.fleet.hub_key).unwrap();
        {
            let call = mac.send(signed);
            let running = eventually("the job runs", || ci.started() == ["run-1"]);
            tokio::select! {
                ended = call => panic!("{ended:?}"),
                () = running => {}
            }
        }
        mac.line.replace_hub().await;
        assert_eq!(mac.outcome("op.ci", 0).await, Running);
        assert_eq!(mac.outcome("op.ci", 1).await, Running);

        let release = async {
            tokio::time::sleep(Duration::from_millis(500)).await;
            ci.release();
        };
        let (ended, ()) = tokio::join!(mac.outcome("op.ci", 20), release);
        let Ended(result) = ended else {
            panic!("{ended:?}");
        };
        assert!(result.ok, "{result:?}");
        let outcome = serde_json::from_value(result.output.clone()).unwrap();
        let RunOutcome::MacosNative(run) = outcome else {
            panic!("{outcome:?}");
        };
        assert_eq!((&*run.run_id, &*run.runner_name), ("run-1", "runner-1"));
        assert!(run.cleanup_verified && run.slot.starts_with("slot-"));
        let kept = mac.journal.get("op.ci").unwrap().unwrap().result;
        assert_eq!(kept.as_ref(), Some(&result));
        assert_eq!(mac.outcome("op.ci", 0).await, Ended(result));
        assert_eq!(ci.started(), ["run-1"]);

        // A former run of the agent began this one.
        let cut = action::CI_SCALESET_RUN;
        mac.journal.start("op.cut", cut).unwrap();
        assert_eq!(mac.outcome("op.cut", 20).await, Interrupted);
        assert!(mac.journal.get("op.cut").unwrap().unwrap().result.is_none());
        mac.assert_nothing_secret_is_logged().await;
    });
}

/// Calls of each family. A guest that is not there fails its own in the Mac's handler, where that looks for it.
fn mac_calls() -> Vec<(&'static str, Value)> {
    let login = json!({
        "driver": "pgsql", "address": "10.44.0.9", "port": 5432, "database": "shop", "username": "shop",
        "password": SECRET,
    });
    let of_thread = json!({"instance_id": 7, "thread_id": "thread"});
    vec![
        (kind::NODE_DOCTOR, json!({})),
        (kind::TOOL_SCAN, json!({})),
        (kind::TASK_WORK, json!({"instance_id": 7})),
        (kind::TASK_METRICS, of_thread.clone()),
        (
            kind::TASK_RECEIPT,
            json!({"instance_id": 7, "handoff": uuid::Uuid::from_u128(9)}),
        ),
        (
            kind::TASK_HISTORY,
            json!({"instance_id": 7, "thread_id": "thread", "include_export": true, "include_children": false}),
        ),
        (
            kind::TASK_TURN,
            json!({
                "instance_id": 7, "request_id": uuid::Uuid::from_u128(9), "prompt": SECRET,
                "target": {"type": "existing", "thread_id": "thread"},
            }),
        ),
        (
            kind::ANNOTATION_DELIVER,
            json!({
                "instance_id": 7, "environment_id": "env", "thread_id": "thread", "annotation_id": 5, "revision": 1,
            }),
        ),
        (
            kind::TASK_OWNER_THREAD,
            json!({"instance_id":7,"environment_id":"env","request_id":uuid::Uuid::from_u128(9),
                "title":"ACME-3: Fix the menu","model":{"instance_id":"codex","model":"gpt-5.4"}}),
        ),
        (
            kind::TASK_DELIVER,
            json!({"instance_id": 7, "event": {
                "environmentId": "env", "threadId": "thread", "eventKey": "task:5:seq:9:merged", "sequence": 9,
                "eventKind": "merged", "wake": true,
                "task": {"taskId": 5, "taskKey": "ACME-3", "projectSlug": "acme", "title": "Fix the menu",
                    "mode": "manual", "status": "completed", "stage": "completed", "chainComplete": true,
                    "needsAttention": false, "updatedAt": "2026-01-01T00:00:00Z"},
            }}),
        ),
        (kind::TASK_REVIEW_READY, json!({})),
        (
            kind::PROCESS_LOGS,
            json!({
                "process_id": 1, "name": "worker", "instance_id": null, "production": false, "runtime": "systemd",
                "lines": 5,
            }),
        ),
        (kind::DATABASE_TABLES, json!({"login": login})),
        (
            kind::DATABASE_QUERY,
            json!({"login": login, "sql": "select 1"}),
        ),
        (kind::DOCKER_AVAILABLE, json!(null)),
        (kind::FIREWALL_LIST, json!({})),
        (
            rpc::CancelOrder::KIND,
            json!({"id": "op.done", "kind": "node.converge"}),
        ),
        // Neither is a call that the node can read.
        ("instance.destroy", json!({"id": 7})),
        (kind::TASK_WORK, json!({"instance": SECRET.len()})),
    ]
}

fn request(kind: &str, params: Value) -> Vec<u8> {
    let kind = kind.to_owned();
    let request = rpc::Request { kind, params };
    request.encode().unwrap().to_vec()
}

fn said(answer: &[u8]) -> Value {
    steady(&serde_json::from_slice::<Value>(answer).unwrap())
}

/// Each call gets the same answer over both, also one that the Mac does not know or cannot read, and none of them is logged.
#[test]
fn calls_get_the_same_answer_over_both() {
    on_a_mac(async |mac| {
        // Whoever cancels it next finds it finished.
        mac.cancel("op.done", "node.converge").await;
        for (kind, params) in mac_calls() {
            let request = request(kind, params);
            let nats = rpc::answer_request(Arc::clone(&mac.calls), &request).await;
            let bus = mac.call(request).await;
            assert_eq!(said(&bus), said(&nats), "{kind}");
            assert!(
                !String::from_utf8_lossy(&bus).contains("panicked"),
                "{kind}"
            );
        }
        let nothing = mac.call(SECRET.into()).await;
        let nats = rpc::answer_request(Arc::clone(&mac.calls), SECRET.as_bytes()).await;
        assert_eq!(nothing, nats);
        let doctor = mac.call(request(kind::NODE_DOCTOR, json!({}))).await;
        let doctor: Answer<NodeState> = serde_json::from_slice(&doctor).unwrap();
        let doctor = doctor.into_result().unwrap();
        assert_eq!(doctor.node, NODE);
        assert_eq!(doctor.lan_addresses, *mac.lan.lock().unwrap());
        mac.assert_nothing_secret_is_logged().await;
    });
}

/// `node.doctor` tells the LAN addresses the Mac sees at each call, the same over both. Two answers from either side of a change
/// differ in them alone, so the comparison of the transports covers them.
#[test]
fn the_doctor_tells_the_same_lan_addresses_over_both() {
    on_a_mac(async |mac| {
        let request = request(kind::NODE_DOCTOR, json!({}));
        let mut answers = Vec::new();
        for lan in [
            ["192.0.2.10", "198.51.100.7"],
            ["192.0.2.10", "203.0.113.4"],
        ] {
            *mac.lan.lock().unwrap() = lan.map(|ip| ip.parse().unwrap()).to_vec();
            let nats = said(&rpc::answer_request(Arc::clone(&mac.calls), &request).await);
            let bus = said(&mac.call(request.clone()).await);
            assert_eq!(nats["ok"]["lan_addresses"], json!(lan));
            assert_eq!(bus, nats);
            answers.push((nats, bus));
        }
        let (before, _) = &answers[0];
        let (_, after) = &answers[1];
        // An answer with the former addresses is not the same as one with the new, and nothing else tells them apart.
        let mut stale = after.clone();
        stale["ok"]["lan_addresses"] = before["ok"]["lan_addresses"].clone();
        assert_ne!(&stale, after);
        assert_eq!(&stale, before);
    });
}

/// `node.doctor` and `tool.scan` tell what the fixture Mac has installed at each call, the same over both, and nothing of what
/// this host has: an app, a package or a CLI that changes here while the tests run changes no answer.
#[test]
fn the_doctor_and_the_tool_scan_tell_only_what_the_fixture_has_installed() {
    on_a_mac(async |mac| {
        let [doctor, scan] =
            [kind::NODE_DOCTOR, kind::TOOL_SCAN].map(|kind| request(kind, json!({})));
        let commits = ["a", "b"].map(|digit| digit.repeat(40));
        for (jq, app, codex) in [
            ("1.8.1", &commits[0], "0.150.0"),
            ("1.8.2", &commits[1], "0.151.0"),
        ] {
            *mac.installed.lock().unwrap() = Installed::new(jq, app, codex);
            let nats = said(&rpc::answer_request(Arc::clone(&mac.calls), &doctor).await);
            assert_eq!(said(&mac.call(doctor.clone()).await), nats);
            let told = &nats["ok"];
            assert_eq!(
                told["tools"],
                json!({
                    "brew": {"jq": jq}, "brew-cask": {"firefox": "146.0"}, "mas": {"497799835": "27.0"}, "uv": {},
                    "orbit": {"remote-control": app},
                })
            );
            assert_eq!(told["tool_names"], json!({"mas": {"497799835": "Xcode"}}));
            assert_eq!(
                told["packages"],
                json!({
                    "brew": {"jq": [jq, "1.7.1"], "oniguruma": ["6.9.10"]}, "brew-cask": {"firefox": ["146.0"]},
                    "mas": {"497799835": ["27.0"]}, "uv": {},
                })
            );
            assert_eq!(
                told["provider_clis"],
                json!({"active": {"codex": codex}, "host": "managed"})
            );

            let nats = said(&rpc::answer_request(Arc::clone(&mac.calls), &scan).await);
            assert_eq!(said(&mac.call(scan.clone()).await), nats);
            let of = |manager: &str, state: &str, scope: Value, packages: Value| json!({"manager": manager, "scan_state": state, "scope": scope, "packages": packages});
            let complete =
                |manager, scope, packages| of(manager, "complete", json!(scope), packages);
            let absent = |manager| of(manager, "not_observed", json!(null), json!([]));
            let one = |version: &str| json!([{"version": version}]);
            let managers = json!([
                complete(
                    "brew",
                    "homebrew",
                    json!([
                        {"name": "jq", "version": jq, "installed": [{"version": jq}, {"version": "1.7.1", "inactive": true}]},
                        {"name": "oniguruma", "version": "6.9.10", "installed": [{
                            "version": "6.9.10", "architecture": "arm64",
                            "provenance": [{"origin": "homebrew/core", "channel": "bottle"}],
                        }]},
                    ])
                ),
                complete(
                    "brew-cask",
                    "homebrew",
                    json!([
                        {"name": "firefox", "version": "146.0", "installed": one("146.0")},
                    ])
                ),
                complete(
                    "mas",
                    "appstore",
                    json!([
                        {"name": "497799835", "display_name": "Xcode", "version": "27.0", "installed": one("27.0")},
                    ])
                ),
                absent("composer"),
                absent("bun"),
                absent("vp"),
                complete("uv", "uv", json!([])),
                absent("cargo"),
                absent("pnpm"),
                absent("npm"),
            ]);
            let mut told = nats["ok"]["managers"].clone();
            for manager in told.as_array_mut().unwrap() {
                orbit_proto::packages::unpack(manager.as_object_mut().unwrap()).unwrap();
            }
            assert_eq!(told, managers);
        }
    });
}

/// A log that never ends.
struct Endless;

impl Log for Endless {
    async fn next(&mut self) -> Option<Vec<u8>> {
        Some(vec![b'x'; 64 * 1024])
    }
}

impl Logs for Endless {
    type Log = Self;

    async fn open(&self, _: Bytes) -> Result<Self, String> {
        Ok(Self)
    }
}

/// A Mac has no live log. It says so in the words of the order that lists them over NATS.
#[test]
fn a_live_log_is_refused_as_over_nats() {
    on_a_mac(async |mac| {
        let _logs = serve_logs(&mac.line.node, NODE, Arc::clone(&mac.calls))
            .await
            .unwrap();
        let source = json!({"type": "process", "process_id": 1, "name": SECRET});
        let list = json!({"streams": [{"id": "a".repeat(32), "lines": 5, "source": source}]});
        let nats = mac
            .over_nats("op.logs.0", action::LOG_STREAMS_APPLY, &list)
            .await;
        let words = [nats.error_code.unwrap(), nats.error.unwrap()].join(": ");
        let subject = fleet::to_node(NODE, fleet::LOG);
        let asked = json!({"lines": 5, "source": source}).to_string();
        let mut log = mac.line.hub.open_log(&subject, asked.into()).await.unwrap();
        let refused = log.next().await.unwrap_err();
        let refusal = Refusal::new("log.source_failed", words);
        assert_eq!(refused, Error::Refused(refusal));
        mac.assert_nothing_secret_is_logged().await;
    });
}

/// Readers that take nothing of their logs hold up neither the Mac's orders nor its calls.
#[test]
fn a_stalled_log_reader_holds_up_no_order_and_no_call() {
    on_a_mac(async |mac| {
        let _logs = serve_logs(&mac.line.node, NODE, Arc::new(Endless))
            .await
            .unwrap();
        let subject = fleet::to_node(NODE, fleet::LOG);
        let mut stalled = Vec::new();
        for _ in 0..4 {
            let mut log = mac.line.hub.open_log(&subject, Bytes::new()).await.unwrap();
            assert_eq!(log.next().await.unwrap(), Some(Bytes::new()));
            stalled.push(log);
        }
        // Their windows fill up meanwhile.
        tokio::time::sleep(Duration::from_millis(300)).await;
        let others = async {
            let slept = mac
                .over_bus("op.0", action::INSTANCE_SLEEP, &json!({"instance_id": 7}))
                .await;
            assert!(slept.ok);
            let work = request(kind::TASK_WORK, json!({"instance_id": 7}));
            let nats = rpc::answer_request(Arc::clone(&mac.calls), &work).await;
            assert_eq!(said(&mac.call(work).await), said(&nats));
        };
        tokio::time::timeout(BESIDE, others)
            .await
            .expect("a stalled reader held it up");
    });
}

fn inventory(version: &str) -> managed::Inventory {
    managed::Inventory {
        tools: vec![managed::Tool {
            manager: "orbit".into(),
            package: "sample-app".into(),
            installed_version: Some(version.into()),
            ..Default::default()
        }],
        processes: vec![],
    }
}

/// The managed settings are read whole again after a notice, after a Hub that was away and after a lost connection, whose notices
/// nobody kept. The Mac's connection tells the rest of the agent, as the one to NATS does.
#[test]
fn managed_settings_are_read_again_after_a_notice_and_after_a_missed_one() {
    on_a_mac(async |mac| {
        let hub = Arc::new(Mutex::new(inventory("1")));
        let answer = |hub: &Arc<Mutex<managed::Inventory>>| {
            let hub = Arc::clone(hub);
            move |request: &[u8]| {
                assert!(request.is_empty());
                Ok(serde_json::to_vec(&*hub.lock().unwrap()).unwrap())
            }
        };
        mac.line.answer(ask::MANAGED, answer(&hub)).await;
        let sync = Arc::clone(&mac.ctx.sync);
        let version = || {
            let held = sync.managed_inventory();
            held.tools
                .first()
                .and_then(|tool| tool.installed_version.clone())
        };
        let (refresh, requests) = mpsc::unbounded_channel();
        let scans = Arc::new(AtomicUsize::new(0));
        let (asking, uplink, counted) = (Arc::clone(&sync), mac.line.uplink(), Arc::clone(&scans));
        let _refresh = AbortOnDrop(tokio::spawn(run_refresh(
            requests,
            move || {
                let (sync, uplink) = (Arc::clone(&asking), uplink.clone());
                async move { sync.sync_policy_from_hub(&uplink).await.map(drop) }
            },
            move |_| {
                counted.fetch_add(1, Ordering::SeqCst);
                std::future::ready(())
            },
        )));
        let policy = AbortOnDrop(tokio::spawn(follow_policy(
            mac.line.uplink(),
            refresh.clone(),
        )));
        eventually("the first settings", || version().as_deref() == Some("1")).await;
        assert_eq!(scans.load(Ordering::SeqCst), 0, "asking scans nothing");

        *hub.lock().unwrap() = inventory("2");
        mac.line.notify(Notice::Managed).await;
        eventually("the noticed settings", || version().as_deref() == Some("2")).await;

        *hub.lock().unwrap() = inventory("3");
        mac.line.replace_hub().await;
        mac.line.answer(ask::MANAGED, answer(&hub)).await;
        eventually("the next Hub's", || version().as_deref() == Some("3")).await;

        // Only the connection can bring the last ones now.
        drop(policy);
        let fixture = terminal::Mac::new();
        let agent = terminal::Agent::on(&fixture);
        let (connection, heard) = watch::channel((0, true));
        let events = BusEvents {
            terminal: Arc::clone(&agent.terminal),
            connected: Arc::new(AtomicBool::new(true)),
            connection,
            sync: Arc::clone(&sync),
            refresh,
            on_bus: Mutex::new(true),
        };
        let connected = Arc::clone(&events.connected);
        let _connection = bus_connection(&mac.line.node, move |online| events.heard(online));
        mac.line.cut().await;
        eventually("the lost connection is heard of", || {
            !connected.load(Ordering::SeqCst) && !heard.borrow().1
        })
        .await;
        assert_eq!(version().as_deref(), Some("3"), "the last ones stay");
        *hub.lock().unwrap() = inventory("4");
        mac.line.mend().await;
        eventually("the missed settings", || version().as_deref() == Some("4")).await;
        assert!(connected.load(Ordering::SeqCst) && heard.borrow().1);
        let kept = sync::MacSync::new(&mac.ctx.state_dir).managed_inventory();
        assert_eq!(kept, inventory("4"));
    });
}

/// The agent moves to the bus with a peer's Terminal open. The stream goes on, and the Mac stays online, whatever NATS says when it
/// closes. Nobody new is admitted until the Hub's next order, and from then on the bus's connection alone is heard of.
#[test]
fn the_move_to_the_bus_keeps_open_terminals_and_admits_nobody_new_without_an_order() {
    use async_nats::Event;
    use orbit_agent::remote_control_terminal::converge;
    use orbit_proto::remote_control::RemoteControlTerminalOrder as Order;

    on_a_mac(async |mac| {
        let fixture = terminal::Mac::new();
        let agent = terminal::Agent::on(&fixture);
        let (refresh, mut refreshes) = mpsc::unbounded_channel();
        let (connection, connected) = watch::channel((1, true));
        let events = Arc::new(BusEvents {
            terminal: Arc::clone(&agent.terminal),
            connected: Arc::new(AtomicBool::new(true)),
            connection,
            sync: Arc::clone(&mac.ctx.sync),
            refresh,
            on_bus: Mutex::new(false),
        });
        let over = Uplink::over_nats(no_broker().await, "orbit", NODE);
        let line = orbit_agent::transport::Line::new(Way::nats(over, connected));
        let [ann, bob] = [8, 9].map(|last| Ipv4Addr::new(10, 44, 0, last));
        let order = Order::enabled("orbit", terminal::NODE, [ann, bob]);
        converge(&agent.terminal, order.clone()).await;
        let mut kept = agent.session(ann);
        while agent.report_was_wanted() {}

        line.go(events.bus(&mac.line.node, NODE));
        let online = || events.connected.load(Ordering::SeqCst);
        assert!(online() && events.on_bus());
        assert_eq!(agent.terminal.report().digest, None);
        agent.assert_refused(bob);
        kept.assert_open();
        let heard = tokio::time::timeout(SOON, refreshes.recv()).await;
        heard.expect("the bus's connection is heard of").unwrap();
        assert!(agent.report_was_wanted(), "the Hub must hear of it");
        for late in [Event::Disconnected, Event::Closed, Event::Connected] {
            events.on(&late);
            assert!(online());
            assert!(!agent.report_was_wanted(), "{late}");
        }
        assert!(refreshes.try_recv().is_err());
        agent.assert_refused(bob);
        kept.assert_open();

        converge(&agent.terminal, order.clone()).await;
        assert_eq!(agent.terminal.report().digest, Some(order.digest()));
        agent.session(bob);
        mac.line.cut().await;
        eventually("the bus is lost", || !online()).await;
        agent.assert_refused(bob);
        kept.assert_open();
        mac.line.mend().await;
        eventually("the bus is back", online).await;
        agent.assert_refused(bob);
        kept.assert_open();
        assert_eq!(fixture.starts(), 1, "Rex kept running");
    });
}

/// What the Hub says of the node's model access, whoever asks over whatever.
#[derive(Clone)]
struct ModelAccess {
    says: Arc<Mutex<orbit_ai_forwarder::AccessState>>,
    asked: Arc<AtomicUsize>,
}

impl ModelAccess {
    /// Instance 7 may use the models with `key`.
    fn of(key: &orbit_ai_forwarder::InstanceCredential) -> Self {
        let digest = key.digest();
        let says = orbit_ai_forwarder::AccessState {
            version: orbit_ai_forwarder::AccessVersion {
                hub: uuid::Uuid::from_u128(1),
                revision: 1,
            },
            origin: None,
            router: Some(orbit_ai_forwarder::SealedRouter {
                url: "http://router.test".into(),
                sealed_key: "synthetic-router-key".into(),
            }),
            router_pending: false,
            credentials: [(7, orbit_ai_forwarder::HeldCredential { digest })].into(),
            unissued: Default::default(),
            instances: [7].into(),
        };
        Self {
            says: Arc::new(Mutex::new(says)),
            asked: Arc::default(),
        }
    }

    fn answer(&self) -> Vec<u8> {
        self.asked.fetch_add(1, Ordering::SeqCst);
        serde_json::to_vec(&*self.says.lock().unwrap()).unwrap()
    }
}

/// An agent works over `over`, as its way from before the bus. The Hub ends an Instance's model access, and the word of it is dropped
/// here because the connection brought too much at once. The client says only that it dropped something. From then on the agent trusts
/// nothing it holds and asks again. Nobody else takes that for a lost connection, and after the move NATS says nothing that counts.
async fn honors_a_revocation_that_was_dropped(mac: &mut World, over: Uplink, hub: ModelAccess) {
    use async_nats::Event;
    use orbit_agent::remote_control_terminal::converge;
    use orbit_ai_forwarder::{Access, CredentialDecision, InstanceCredential, Upstream};
    use orbit_proto::remote_control::RemoteControlTerminalOrder as Order;

    let fixture = terminal::Mac::new();
    let agent = terminal::Agent::on(&fixture);
    let (refresh, mut refreshes) = mpsc::unbounded_channel();
    let (connection, connected) = watch::channel((1, true));
    let events = Arc::new(BusEvents {
        terminal: Arc::clone(&agent.terminal),
        connected: Arc::new(AtomicBool::new(true)),
        connection,
        sync: Arc::clone(&mac.ctx.sync),
        refresh,
        on_bus: Mutex::new(false),
    });
    let line = orbit_agent::transport::Line::new(Way::nats(over, connected));
    let access = Arc::new(Access::default());
    let (held, uplink, connection) = (Arc::clone(&access), line.uplink(), line.connection());
    let _follows = AbortOnDrop(tokio::spawn(async move {
        let open = |sealed: &str| Some(sealed.to_owned());
        let ended = orbit_ai_forwarder::follow_access_over(&uplink, connection, &held, &open).await;
        panic!("nobody follows the access: {ended:?}");
    }));
    let key = model_key();
    let goes = |key: &InstanceCredential| Access::upstream(&access, key, |_| false);
    let admitted = || matches!(goes(&key), Upstream::Direct(_));
    eventually("the Instance may use the models", admitted).await;
    let [ann, bob] = [8, 9].map(|last| Ipv4Addr::new(10, 44, 0, last));
    let order = Order::enabled("orbit", terminal::NODE, [ann, bob]);
    converge(&agent.terminal, order.clone()).await;
    let mut kept = agent.session(ann);
    while agent.report_was_wanted() {}

    {
        let mut says = hub.says.lock().unwrap();
        says.credentials.clear();
        says.version.revision += 1;
    }
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(admitted(), "nobody told the agent");
    events.on(&Event::SlowConsumer(1));
    let refused = || goes(&key) == Upstream::Refused(CredentialDecision::Revoked);
    eventually("the revocation is honored", refused).await;
    let online = || events.connected.load(Ordering::SeqCst);
    assert!(online() && line.connection().borrow().1);
    assert!(refreshes.try_recv().is_err() && !agent.report_was_wanted());
    assert_eq!(agent.terminal.report().digest, Some(order.digest()));
    kept.assert_open();
    agent.session(bob);

    // The move, and what NATS says while it closes.
    line.go(events.bus(&mac.line.node, NODE));
    let heard = tokio::time::timeout(SOON, refreshes.recv()).await;
    heard.expect("the bus's connection is heard of").unwrap();
    eventually("the bus's word counts", refused).await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    let before = (
        *line.connection().borrow(),
        hub.asked.load(Ordering::SeqCst),
    );
    for late in [Event::SlowConsumer(2), Event::Disconnected, Event::Closed] {
        events.on(&late);
    }
    tokio::time::sleep(Duration::from_millis(300)).await;
    let after = (
        *line.connection().borrow(),
        hub.asked.load(Ordering::SeqCst),
    );
    assert_eq!(after, before, "NATS counts no more");
    assert!(online() && refused());
    kept.assert_open();
}

fn model_key() -> orbit_ai_forwarder::InstanceCredential {
    orbit_ai_forwarder::InstanceCredential::new(format!("instance-7.{}", "A".repeat(43)))
}

#[test]
fn a_dropped_revocation_is_honored_once_the_client_says_that_it_dropped_something() {
    on_a_mac(async |mac| {
        let hub = ModelAccess::of(&model_key());
        let says = hub.clone();
        mac.line
            .answer(ask::MODEL_ACCESS, move |_| Ok(says.answer()))
            .await;
        // Another connection of the node's stands for NATS, and nobody sends a notice.
        let over = mac.line.dial()().await.unwrap();
        honors_a_revocation_that_was_dropped(mac, over, hub).await;
    });
}

/// As above over a real NATS connection, whose session takes each change by itself and asks for the whole only when told to.
#[test]
#[ignore = "requires ORBIT_TEST_NATS_SERVER"]
fn live_nats_a_dropped_revocation_is_honored_once_the_client_says_that_it_dropped_something() {
    on_a_mac(async |mac| {
        let nats = Nats::start().await;
        let broker = Broker::new(&nats).await;
        let hub = ModelAccess::of(&model_key());
        let (says, same) = (hub.clone(), hub.clone());
        let endpoint = ask::endpoint(ask::MODEL_ACCESS).unwrap();
        let subject = format!("orbit.agent.{NODE}.{endpoint}");
        broker.answer(subject, move |_| says.answer()).await;
        mac.line
            .answer(ask::MODEL_ACCESS, move |_| Ok(same.answer()))
            .await;
        let client = async_nats::connect(&nats.url).await.unwrap();
        let over = Uplink::over_nats(client, "orbit", NODE);
        honors_a_revocation_that_was_dropped(mac, over, hub).await;
    });
}

/// The Mac's own claims, journal and `node.remove`, without the end of the agent: that would take down what the host of the tests has.
struct Removal(MacOrderHandler, Arc<AtomicUsize>);

impl OrderHandler for Removal {
    type Claim = <MacOrderHandler as OrderHandler>::Claim;
    type After = <MacOrderHandler as OrderHandler>::After;

    fn claim(&self, id: &str) -> Result<Self::Claim, crate::orders::ClaimBusy> {
        self.0.claim(id)
    }

    async fn execute<D: OrderDelivery>(
        &self,
        delivery: &D,
        claim: &Self::Claim,
        resuming: bool,
        expires_at: DateTime<Utc>,
        request: orbit_proto::ActionRequest,
        ack_wait: Duration,
    ) -> (ActionResult, Option<Self::After>) {
        self.0
            .execute(delivery, claim, resuming, expires_at, request, ack_wait)
            .await
    }

    async fn on_settled(
        &self,
        order: &Order,
        result: &ActionResult,
        _: bool,
        _: bool,
        _: Option<Self::After>,
    ) {
        assert!(crate::orders::should_stop_self(&order.kind, result));
        self.1.fetch_add(1, Ordering::SeqCst);
    }
}

/// A `node.remove` ends the agent once the Hub itself said that it has the receipt: not when nobody answers and not when it refuses.
/// Then it ends once, without the order coming again.
#[test]
fn only_the_hubs_own_confirmation_of_a_removal_ends_the_agent() {
    on_a_mac(async |mac| {
        let ended = Arc::new(AtomicUsize::new(0));
        drop(mac.orders.take());
        let orders = BusOrders::new(
            NODE,
            mac.ctx.hub_key.clone(),
            mac.journal.clone(),
            Removal(mac.handler.clone(), Arc::clone(&ended)),
            bus_orders::BusReceipts::new(mac.line.node.clone(), NODE),
        );
        mac.orders = Some(orders.serve(&mac.line.node).await.unwrap());
        let order = mac.order("op.remove.0", action::NODE_REMOVE, &json!({}));
        let signed = order.sign(&mac.line.fleet.hub_key).unwrap();
        let unheard = mac.send(signed.clone()).await.unwrap_err();
        assert_eq!(unheard.code(), Some(orbit_proto::ORDER_UNAVAILABLE));

        let (confirms, offers) = (
            Arc::new(AtomicBool::new(false)),
            Arc::new(AtomicUsize::new(0)),
        );
        let (says, counts) = (Arc::clone(&confirms), Arc::clone(&offers));
        let answer = move |receipt: &[u8]| {
            let receipt: Receipt = serde_json::from_slice(receipt).unwrap();
            assert!(receipt.order == "op.remove.0" && receipt.result.ok);
            counts.fetch_add(1, Ordering::SeqCst);
            if says.load(Ordering::SeqCst) {
                return Ok(b"null".to_vec());
            }
            Err(Refusal::new(ask::DENIED, "synthetic"))
        };
        mac.line.answer(ask::RECEIPT, answer).await;
        let refused = || offers.load(Ordering::SeqCst) > 1;
        eventually("the receipt is refused again and again", refused).await;
        assert_eq!(ended.load(Ordering::SeqCst), 0);
        confirms.store(true, Ordering::SeqCst);
        eventually("the agent ends", || ended.load(Ordering::SeqCst) > 0).await;
        assert!(mac.send(signed).await.unwrap().ok);
        tokio::time::sleep(Duration::from_secs(2)).await;
        assert_eq!(ended.load(Ordering::SeqCst), 1, "once");
    });
}

/// [`follow_policy`] alone hears of what it missed while its connection was away.
#[test]
fn the_policy_is_asked_for_again_on_each_connection() {
    on_a_mac(async |mac| {
        let (refresh, mut requests) = mpsc::unbounded_channel();
        let _policy = AbortOnDrop(tokio::spawn(follow_policy(mac.line.uplink(), refresh)));
        let mut next = async || {
            let next = tokio::time::timeout(SOON, requests.recv()).await;
            next.expect("nobody asked").unwrap()
        };
        assert!(matches!(next().await, RefreshRequest::Policy));
        mac.line.cut().await;
        mac.line.mend().await;
        let again = next().await;
        assert!(matches!(
            again,
            RefreshRequest::PolicyAndObserve(host::ScanMode::LocalOnly)
        ));
    });
}

/// The startup pass deletes a task VM only when the Hub's whole list, for this very question, leaves its Instance out.
#[test]
fn the_startup_pass_asks_the_hub_for_the_instances_over_the_bus() {
    on_a_mac(async |mac| {
        let state = Path::new(&mac.ctx.state_dir);
        let ports = vmpal::Ports::new(state);
        let reservation = vmpal::Reservation {
            port: 41_000,
            remote_control: None,
            listen: std::net::Ipv4Addr::LOCALHOST,
            environment: "env-7".into(),
        };
        ports.reserve(7, &reservation).unwrap();
        let vm =
            json!({"name": "orbit-task-7", "id": uuid::Uuid::from_u128(7), "state": "stopped"});
        let vms = mac.dir.path().join("vms");
        std::fs::write(&vms, json!({"vms": [vm]}).to_string()).unwrap();
        let there = || {
            std::fs::read_to_string(&vms)
                .unwrap()
                .contains("orbit-task-7")
        };
        let shutdown = CancellationToken::new();
        let uplink = mac.line.uplink();
        let pass = || clones::reconcile_task_orphans(&mac.ctx, &uplink, &shutdown);

        pass().await;
        assert!(there(), "a Hub that says nothing lists nothing");
        let asked = Arc::new(AtomicUsize::new(0));
        for (at, (listed, stays)) in [(vec![7, 9], true), (vec![9], false)]
            .into_iter()
            .enumerate()
        {
            let asks = Arc::clone(&asked);
            let answer = move |request: &[u8]| {
                asks.fetch_add(1, Ordering::SeqCst);
                let request: instance_inventory::Request = serde_json::from_slice(request).unwrap();
                Ok(serde_json::to_vec(&request.complete(NODE, listed.clone())).unwrap())
            };
            mac.line.silence();
            mac.line.answer(ask::INSTANCES, answer).await;
            assert!(there());
            pass().await;
            // A pass that did not run would keep the VM as well.
            assert_eq!(asked.load(Ordering::SeqCst), at + 1);
            assert_eq!(there(), stays);
        }
        assert!(ports.reservation(7).is_none());
    });
}

/// The whole state goes to the Hub on each connection and to each run of the Hub, over the connection that the Mac has then, and
/// numbered above all before. The state itself is the one that goes over NATS.
#[test]
fn state_goes_over_the_bus_on_each_connection_above_all_before() {
    on_a_mac(async |mac| {
        type Taken = Arc<Mutex<Vec<(String, NodeState)>>>;
        let taken = Taken::default();
        let take = |taken: &Taken| {
            let taken = Arc::clone(taken);
            move |report: &[u8]| {
                let over = ask::state_connection(report).unwrap();
                let state = serde_json::from_slice(report).unwrap();
                taken.lock().unwrap().push((over, state));
                Ok(b"null".to_vec())
            }
        };
        mac.line.answer(ask::STATE, take(&taken)).await;
        let sequence = Sequence::default();
        // What this run reported over NATS before.
        let mut before = mac.ctx.fast_baseline_node_state();
        for _ in 0..40 {
            sequence.stamp(&mut before);
        }
        let shutdown = CancellationToken::new();
        let _stop = shutdown.clone().drop_guard();
        let (wanted, wants) = mpsc::channel(1);
        tokio::spawn(full_state_triggers(
            Arc::clone(&mac.ctx),
            Arc::default(),
            bus_reach(&mac.line.node),
            shutdown.clone(),
            wanted,
        ));
        let (full, base) = (Arc::clone(&mac.ctx), Arc::clone(&mac.ctx));
        let (uplink, state) = (mac.line.uplink(), PathBuf::from(&mac.ctx.state_dir));
        let health = agent_install::health_path(&state);
        let publisher = lan_peers::StatePublisher {
            sequence: sequence.clone(),
            full_observe: move || std::future::ready(Some(full.fast_baseline_node_state())),
            refresh_network: std::future::ready,
            fast_baseline: move || base.fast_baseline_node_state(),
            publish: move |report: NodeState| {
                let (uplink, state) = (uplink.clone(), state.clone());
                async move { report_state(&uplink, &state, &AgentFacts::default(), &report).await }
            },
        };
        tokio::spawn(publisher.run(wants, Arc::default(), shutdown));

        let own = |line: &Line| {
            let status = line.node.status();
            let connected = status.borrow().connected.clone().unwrap();
            connected.connection_id.to_string()
        };
        let last = || taken.lock().unwrap().last().cloned();
        let first = own(&mac.line);
        eventually("the first report", || last().is_some()).await;
        let (over, state) = last().unwrap();
        assert_eq!((over, state.boot_id), (first.clone(), before.boot_id));
        assert!(state.seq > before.seq);
        // The report also says what the agent can do, which a state that was read leaves out.
        let sent: NodeState = serde_json::from_value(json!(before)).unwrap();
        assert_eq!(steady(&state), steady(&sent));
        eventually("it proves the agent's health", || health.exists()).await;

        mac.line.cut().await;
        mac.line.mend().await;
        let next = own(&mac.line);
        assert_ne!(next, first);
        eventually("the report over the next connection", || {
            last().is_some_and(|(over, _)| over == next)
        })
        .await;
        assert!(last().unwrap().1.seq > state.seq);

        // Another Hub is there before it answers, and misses the report that its arrival brings. It gets the next one.
        let lost = || {
            let log = mac.log.lock().unwrap();
            let log = String::from_utf8_lossy(&log);
            log.matches("the Hub did not confirm the node state")
                .count()
        };
        let before = lost();
        mac.line.replace_hub().await;
        eventually("a report that nobody takes", || lost() > before).await;
        let told = Taken::default();
        mac.line.answer(ask::STATE, take(&told)).await;
        eventually("the report to the next Hub", || {
            !told.lock().unwrap().is_empty()
        })
        .await;
        assert_eq!(own(&mac.line), next, "the Mac's connection stayed");
        let (taken, told) = (taken.lock().unwrap(), told.lock().unwrap());
        assert!(told.iter().all(|(over, _)| *over == next));
        let seqs: Vec<_> = taken.iter().chain(&*told).map(|(_, s)| s.seq).collect();
        assert!(seqs.is_sorted_by(|one, next| one < next), "{seqs:?}");
    });
}

/// What an order moves goes over the bulk lane, whose certificate and tickets the bus brings. An input that still names NATS is read
/// through the Hub's object relay, and nothing is written to a bucket that the bus does not have.
#[test]
fn artifacts_move_over_the_lane_that_the_bus_opens() {
    on_a_mac(async |mac| {
        let hub = test_hub::TestHub::serve(mac.dir.path());
        let stored = hub.keep("sign-in-0000001", b"unsigned");
        let desk = hub.desk(NODE);
        let answer = move |request: &[u8]| {
            Ok(serde_json::to_vec(&desk(serde_json::from_slice(request).unwrap())).unwrap())
        };
        mac.line.answer(ask::BULK, answer).await;
        let halves = vec![b"unsi".to_vec(), b"gned".to_vec()];
        mac.line.keeps("sign-in-0000001", halves).await;
        let state = mac.dir.path().join("lane");
        let handler = MacOrderHandler {
            lane: Lane::new(
                NODE,
                over(mac.line.uplink()),
                HubKey::new(Some(hub.key())),
                &state,
            ),
            ..mac.handler.clone()
        };
        let input = |carrier: Carrier| json!({"input": {"carrier": carrier}, "carrier": carrier});

        for (carrier, asked) in [(Carrier::Nats, false), (Carrier::Bulk, true)] {
            let objects = handler.signing_objects(&input(carrier));
            assert_eq!(objects.out_bucket(), format!("orbit-out-{NODE}"));
            let (to, expected) = (
                mac.dir.path().join(format!("{carrier:?}.zip")),
                stored.clone(),
            );
            let read = move || {
                let read = objects.download("sign-in-0000001", &to, &expected);
                (read, std::fs::read(to).unwrap())
            };
            let (read, bytes) = tokio::task::spawn_blocking(read).await.unwrap();
            assert_eq!(read, Ok((stored.bytes, stored.sha256.clone())));
            assert_eq!(bytes, b"unsigned");
            assert_eq!(hub.asked() > 0, asked, "{carrier:?}");
        }

        let output = mac.dir.path().join("Bulk.zip");
        let (objects, sink) = (
            handler.signing_objects(&input(Carrier::Bulk)),
            handler.bundle_sink(&input(Carrier::Bulk)),
        );
        let (own, bundles) = (
            handler.signing_objects(&input(Carrier::Nats)),
            handler.bundle_sink(&input(Carrier::Nats)),
        );
        let sent = tokio::task::spawn_blocking(move || {
            sink.upload("bundle-1", b"bundle").unwrap();
            let refused = bundles.upload("bundle-2", b"bundle").unwrap_err();
            assert_eq!(refused.code(), "tasks.bundle_failed");
            let refused = own.upload("sign-out-0000002", &output, 8).unwrap_err();
            assert!(refused.contains("NATS"), "{refused}");
            objects.upload("sign-out-0000001", &output, 8)
        });
        assert_eq!(
            sent.await.unwrap(),
            Ok((stored.bytes, stored.sha256.clone()))
        );
        assert_eq!(hub.kept("sign-out-0000001").unwrap(), b"unsigned");
        assert_eq!(hub.kept("bundle-1").unwrap(), b"bundle");
        assert_eq!(
            (hub.kept("sign-out-0000002"), hub.kept("bundle-2")),
            (None, None)
        );
        // What the order calls its artifacts is its own business.
        let logged = String::from_utf8_lossy(&mac.log.lock().unwrap()).into_owned();
        assert!(logged.contains("bulk download done"));
        let named = logged
            .lines()
            .find(|line| line.contains("sign-in-") || line.contains("sign-out-"));
        assert_eq!(named, None);
    });
}

/// The bulk lane of a Mac on the bus, whose certificate and tickets `hub` gives there.
async fn bulk_handler(mac: &mut World, hub: &test_hub::TestHub) -> MacOrderHandler {
    let desk = hub.desk(NODE);
    let answer = move |request: &[u8]| {
        Ok(serde_json::to_vec(&desk(serde_json::from_slice(request).unwrap())).unwrap())
    };
    mac.line.answer(ask::BULK, answer).await;
    let (key, state) = (HubKey::new(Some(hub.key())), mac.dir.path().join("lane"));
    MacOrderHandler {
        lane: Lane::new(NODE, over(mac.line.uplink()), key, &state),
        ..mac.handler.clone()
    }
}

/// Whole signings, from an unsigned archive that the bulk lane brings to a signed one that it takes back, on a simulated host with
/// simulated tools. The Hub gets what the receipt says, and no value of the order is in a log, whoever wrote it.
#[test]
fn a_signing_over_the_bus_lane_logs_no_value_of_its_order() {
    use app_sign::{logged_value, policy_signables};

    on_a_mac(async |mac| {
        let hub = test_hub::TestHub::serve(mac.dir.path());
        let handler = bulk_handler(mac, &hub).await;
        for (at, mut signable) in policy_signables().into_iter().enumerate() {
            let (from, to) = (
                format!("sign-in-9000000{at}"),
                format!("sign-out-900000{at}"),
            );
            hub.keep(&from, &signable.input);
            signable.order["input"]["object"] = json!(from);
            signable.order["input"]["carrier"] = json!(Carrier::Bulk);
            signable.order["output_object"] = json!(to);
            let order = signable.order.clone();
            let objects = handler.signing_objects(&order);
            let receipt = tokio::task::spawn_blocking(move || signable.sign(&*objects));
            let receipt = receipt.await.unwrap().unwrap();
            let kept = hub.kept(&to).unwrap();
            assert_eq!(receipt["output"]["object"], json!(to), "{receipt}");
            assert_eq!(receipt["bytes"], json!(kept.len()), "{receipt}");

            mac.assert_nothing_secret_is_logged().await;
            let logged = String::from_utf8_lossy(&mac.log.lock().unwrap()).into_owned();
            // What is on by default. The rest is the wire's own, whose numbers say nothing.
            let shown = logged.lines().filter(|line| {
                [" INFO ", " WARN ", "ERROR "]
                    .iter()
                    .any(|level| line.contains(level))
            });
            let shown = shown.collect::<Vec<_>>().join("\n");
            for event in [
                "bulk download done",
                "resolved Developer ID signing identity",
            ] {
                assert!(shown.contains(event), "{shown}");
            }
            assert_eq!(logged_value(&shown, &order), None, "{shown}");
            assert!(!logged.contains(&from) && !logged.contains(&to));
        }
    });
}

/// A disk that fails at the end of a download, with an error that names the file, which has the order's name.
struct FullDisk {
    name: &'static str,
    /// All that comes, in one block.
    whole: u64,
    held: u64,
}

impl orbit_bulk::session::Sink for FullDisk {
    fn offset(&self) -> u64 {
        self.held
    }

    fn accept(&mut self, _: orbit_bulk::session::Block) -> Result<(), orbit_bulk::Error> {
        self.held = self.whole;
        Ok(())
    }

    fn finish(&mut self) -> Result<(), orbit_bulk::Error> {
        let why = format!("write /transfers/in/{}/data: no space left", self.name);
        Err(orbit_bulk::Error::Local(why))
    }
}

/// The order's own answer says what failed. The log says only that this Mac's file did, without the name or the size of the archive.
#[test]
fn a_failed_signing_transfer_logs_no_value_of_its_order() {
    on_a_mac(async |mac| {
        let hub = test_hub::TestHub::serve(mac.dir.path());
        let name = "sign-in-90000009";
        let stored = hub.keep(name, &[b'x'; 54_321]);
        let handler = bulk_handler(mac, &hub).await;
        let expected = stored.clone();
        let read = tokio::task::spawn_blocking(move || {
            let (whole, held) = (expected.bytes, 0);
            let sink = FullDisk { name, whole, held };
            handler.lane.stream(name, &expected, SOON, sink)
        });
        let error = read.await.unwrap().unwrap_err().to_string();
        assert!(error.contains(name), "{error}");
        let logged = String::from_utf8_lossy(&mac.log.lock().unwrap()).into_owned();
        let failed: Vec<_> = logged
            .lines()
            .filter(|line| line.contains("bulk download interrupted"))
            .collect();
        assert_eq!(failed.len(), 1);
        assert!(failed[0].contains("bulk.local_file"), "{failed:?}");
        let order = json!({"object": name, "sha256": stored.sha256, "bytes": stored.bytes});
        assert_eq!(
            app_sign::logged_value(failed[0], &order),
            None,
            "{failed:?}"
        );
    });
}

/// The relay of the Mac's clones follows the Instances that the Hub names over the bus, on each connection.
#[test]
fn the_mac_relay_asks_for_its_instances_on_each_connection() {
    on_a_mac(async |mac| {
        let asked = Arc::new(AtomicUsize::new(0));
        let asks = Arc::clone(&asked);
        let answer = move |_: &[u8]| {
            asks.fetch_add(1, Ordering::SeqCst);
            Ok(br#"{"instances":[]}"#.to_vec())
        };
        mac.line.answer(ask::CONN_INVENTORY, answer).await;
        let relay = Arc::new(conn_relay(&mac.ctx).unwrap());
        let node = mac.line.node.clone();
        let _relay = AbortOnDrop(tokio::spawn(async move {
            relay.follow_bus(node, NODE).await.unwrap();
        }));
        let times = |count| {
            let asked = Arc::clone(&asked);
            move || asked.load(Ordering::SeqCst) == count
        };
        eventually("the first question", times(1)).await;
        mac.line.notify(Notice::Instances).await;
        eventually("the noticed change", times(2)).await;
        mac.line.cut().await;
        mac.line.mend().await;
        eventually("the next connection's", times(3)).await;
    });
}

/// The Hub's end of a real broker, with what it keeps there for the Mac.
pub(super) struct Broker {
    hub: async_nats::Client,
    js: jetstream::Context,
    receipts: jetstream::stream::Stream,
    states: jetstream::kv::Store,
}

impl Broker {
    pub(super) async fn new(nats: &Nats) -> Self {
        use orbit_proto::subject;

        let hub = async_nats::connect(&nats.url).await.unwrap();
        let js = jetstream::new(hub.clone());
        let queue = |name, subject| jetstream::stream::Config {
            name,
            subjects: vec![subject],
            retention: jetstream::stream::RetentionPolicy::WorkQueue,
            ..Default::default()
        };
        let orders = queue(stream::orders("orbit"), subject::orders_all("orbit"));
        let orders = js.create_stream(orders).await.unwrap();
        let receipts = queue(stream::receipts("orbit"), subject::receipts_all("orbit"));
        let receipts = js.create_stream(receipts).await.unwrap();
        let consumer = jetstream::consumer::pull::Config {
            durable_name: Some(stream::node_consumer(NODE)),
            filter_subject: subject::orders("orbit", NODE),
            ack_policy: jetstream::consumer::AckPolicy::Explicit,
            ack_wait: ACK_WAIT,
            max_ack_pending: stream::ORDER_ACK_PENDING,
            ..Default::default()
        };
        orders.create_consumer(consumer).await.unwrap();
        let states = jetstream::kv::Config {
            bucket: "orbit_node_state".into(),
            ..Default::default()
        };
        let states = js.create_key_value(states).await.unwrap();
        let presence = jetstream::kv::Config {
            bucket: orbit_proto::kv::presence_bucket("orbit"),
            ..Default::default()
        };
        js.create_key_value(presence).await.unwrap();
        Self {
            hub,
            js,
            receipts,
            states,
        }
    }

    /// The result of the sealed order `id`.
    pub(super) async fn order(&self, id: &str, sealed: Vec<u8>) -> ActionResult {
        self.queue(sealed).await;
        self.receipt(id).await
    }

    /// Leaves a sealed order for the Mac.
    pub(super) async fn queue(&self, sealed: Vec<u8>) {
        let subject = orbit_proto::subject::orders("orbit", NODE);
        let sent = self.js.publish(subject, sealed.into());
        sent.await.unwrap().await.unwrap();
    }

    /// Every receipt that the Mac stored.
    async fn stored(&self) -> Vec<Receipt> {
        let last = self.receipts.get_info().await.unwrap().state.last_sequence;
        let mut stored = Vec::new();
        for at in 1..=last {
            let message = self.receipts.get_raw_message(at).await.unwrap();
            stored.push(serde_json::from_slice(&message.payload).unwrap());
        }
        stored
    }

    /// The orders of every receipt, sorted.
    pub(super) async fn receipts(&self) -> Vec<String> {
        let stored = self.stored().await;
        let mut orders: Vec<_> = stored.into_iter().map(|receipt| receipt.order).collect();
        orders.sort();
        orders
    }

    /// The result in the receipt of the order `id`, once it is stored.
    pub(super) async fn receipt(&self, id: &str) -> ActionResult {
        let answered = async {
            loop {
                let stored = self.stored().await;
                if let Some(receipt) = stored.into_iter().find(|receipt| receipt.order == id) {
                    return receipt.result;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        };
        tokio::time::timeout(SOON, answered).await.unwrap()
    }

    /// The Mac's last state.
    pub(super) async fn state(&self) -> NodeState {
        let held = self.states.get(NODE).await.unwrap().unwrap();
        serde_json::from_slice(&held).unwrap()
    }

    /// Answers every request on `subject` with `answer`.
    async fn answer(&self, subject: String, answer: impl Fn(&[u8]) -> Vec<u8> + Send + 'static) {
        use futures::StreamExt as _;

        let mut requests = self.hub.subscribe(subject).await.unwrap();
        self.hub.flush().await.unwrap();
        let hub = self.hub.clone();
        tokio::spawn(async move {
            while let Some(request) = requests.next().await {
                let answer = answer(&request.payload);
                let to = request.reply.unwrap();
                hub.publish(to, answer.into()).await.unwrap();
            }
        });
    }
}

/// Behind a real `nats-server`, as the shipped agent runs: the same orders, calls, settings, Instances and state as over the bus.
#[test]
#[ignore = "requires ORBIT_TEST_NATS_SERVER"]
fn live_nats_a_mac_does_and_says_the_same_over_both() {
    on_a_mac(async |mac| {
        let nats = Nats::start().await;
        let broker = Broker::new(&nats).await;
        let client = async_nats::connect(&nats.url).await.unwrap();
        let uplink = Uplink::over_nats(client.clone(), "orbit", NODE);
        let handler = MacOrderHandler {
            uplink: uplink.clone(),
            ..mac.handler.clone()
        };
        let (own, seal, journal) = (client.clone(), Arc::clone(&mac.seal), mac.journal.clone());
        let _orders = AbortOnDrop(tokio::spawn(async move {
            let js = jetstream::new(own);
            let orders = Arc::new(OrderConsumer {
                node: NODE.into(),
                journal,
                seal,
                receipts: JetStreamReceipts::new(js.clone(), "orbit".into(), NODE.into()),
                handler,
            });
            let ended = orders.run(&js, "orbit", ACK_WAIT).await;
            panic!("the orders ended: {ended:?}");
        }));
        let (seal, calls) = (Arc::clone(&mac.seal), Arc::clone(&mac.calls));
        tokio::spawn(rpc::serve(client, "orbit", NODE, seal, calls));

        for (at, case) in cases(&mac.devices).into_iter().enumerate() {
            let Case { kind, params, .. } = case;
            let id = format!("op.nats.{at}");
            let over_nats = broker.order(&id, mac.sealed(&id, kind, &params)).await;
            let over_bus = mac.over_bus(&format!("op.bus.{at}"), kind, &params).await;
            assert_eq!(steady(&over_bus), steady(&over_nats), "{kind}");
            assert_eq!(mac.over_bus(&id, kind, &params).await, over_nats, "{kind}");
        }

        mac.cancel("op.done", "node.converge").await;
        let subject = orbit_proto::subject::rpc("orbit", NODE);
        for (kind, params) in mac_calls() {
            let sealed = mac.sealed("rpc-synthetic", kind, &params);
            let asked = async_nats::Request::new()
                .payload(sealed.into())
                .timeout(Some(PATIENCE));
            let over_nats = broker.hub.send_request(subject.clone(), asked).await;
            let over_bus = mac.call(request(kind, params)).await;
            assert_eq!(said(&over_bus), said(&over_nats.unwrap().payload), "{kind}");
        }

        let settings = || serde_json::to_vec(&inventory("1")).unwrap();
        broker
            .answer(managed::subject("orbit", NODE), move |_| settings())
            .await;
        mac.line.answer(ask::MANAGED, move |_| Ok(settings())).await;
        let instances = |request: &[u8]| {
            let request: instance_inventory::Request = serde_json::from_slice(request).unwrap();
            serde_json::to_vec(&request.complete(NODE, vec![7])).unwrap()
        };
        broker
            .answer(instance_inventory::subject("orbit", NODE), instances)
            .await;
        mac.line
            .answer(ask::INSTANCES, move |request| Ok(instances(request)))
            .await;
        let reported = Arc::new(Mutex::new(Vec::new()));
        let told = Arc::clone(&reported);
        let take = move |report: &[u8]| {
            *told.lock().unwrap() = report.to_vec();
            Ok(b"null".to_vec())
        };
        mac.line.answer(ask::STATE, take).await;
        let state = mac.ctx.fast_baseline_node_state();
        let shutdown = CancellationToken::new();
        for hub in [&uplink, &mac.line.uplink()] {
            let settings = mac.ctx.sync.sync_policy_from_hub(hub).await;
            assert_eq!(settings, Ok(inventory("1")), "{hub:?}");
            let request = instance_inventory::Request::fresh();
            let asked = serde_json::to_vec(&request).unwrap();
            let listed = hub.ask(ask::INSTANCES, asked, SOON).await.unwrap();
            assert_eq!(request.validate(NODE, &listed), Ok([7].into()), "{hub:?}");
            clones::reconcile_task_orphans(&mac.ctx, hub, &shutdown).await;
            hub.report_state(&state).await.unwrap();
        }
        let over_nats = broker.states.get(NODE).await.unwrap().unwrap();
        let mut over_bus: Value = serde_json::from_slice(&reported.lock().unwrap()).unwrap();
        assert!(
            over_bus
                .as_object_mut()
                .unwrap()
                .remove("bus_connection")
                .is_some()
        );
        let over_nats: Value = serde_json::from_slice(&over_nats).unwrap();
        assert_eq!(over_bus, over_nats);
        mac.assert_nothing_secret_is_logged().await;
    });
}
