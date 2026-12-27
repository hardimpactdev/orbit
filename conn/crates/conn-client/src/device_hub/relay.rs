//! The relay's typed requests (`/v1/devices`): what the Mac has, opening a device and launching an app on it.

use std::time::Duration;

use conn_hub_api::contract::device_relay::{Action, Reply, Request};
use futures::{SinkExt as _, StreamExt as _};
use tokio_tungstenite::tungstenite::Message;

use super::{DeviceHubAccess, DeviceHubError, WebSocket};

pub use conn_hub_api::contract::device_relay::Device as RelayDevice;

/// Lets the Mac's own limits end first: 40 seconds for a list, 290 for opening a device.
const LIST_TIMEOUT: Duration = Duration::from_secs(45);
const OPEN_TIMEOUT: Duration = Duration::from_secs(300);
const ACTION_TIMEOUT: Duration = Duration::from_secs(60);
/// The Mac waits up to 30 seconds for the device to stop, after the inputs before it.
const SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(120);

/// The Mac's simulators and emulators, on every platform that is ready. `read` is enough.
///
/// # Errors
///
/// Returns why the Mac did not answer with its devices.
pub async fn list_devices(access: DeviceHubAccess) -> Result<Vec<RelayDevice>, DeviceHubError> {
    let request = Request::Inventory {};
    match call(&mut connect(access).await?, &request, LIST_TIMEOUT).await? {
        Reply::Inventory { devices } => Ok(devices),
        _ => Err(unexpected()),
    }
}

/// Makes `device_id` ready to stream. `start` boots a stopped one, which can take minutes and needs `operate`. The device
/// keeps running after this connection. An Android emulator runs under another ID than it had while stopped: list again.
///
/// # Errors
///
/// Returns why the device is not open.
pub async fn open_device(
    access: DeviceHubAccess,
    device_id: &str,
    start: bool,
) -> Result<(), DeviceHubError> {
    session(&mut connect(access).await?, device_id, start)
        .await
        .map(drop)
}

/// Brings `app_id` to the front of the running `device_id`, starting it when needed. Needs `operate`.
///
/// # Errors
///
/// Returns why the app is not in front.
pub async fn launch_app(
    access: DeviceHubAccess,
    device_id: &str,
    app_id: &str,
) -> Result<(), DeviceHubError> {
    let mut socket = connect(access).await?;
    let launch = Request::Action {
        session_id: session(&mut socket, device_id, false).await?,
        action: Action::Launch {
            app_id: app_id.to_owned(),
        },
    };
    match call(&mut socket, &launch, ACTION_TIMEOUT).await? {
        Reply::Done {} => Ok(()),
        _ => Err(unexpected()),
    }
}

/// Powers the running `device_id` off, for everyone who uses it, and returns once it stopped. `name` is the device meant:
/// the Mac refuses when the ID stands for another one by now. Needs `operate`.
///
/// # Errors
///
/// Returns why the device still runs, or that the Mac did not say.
pub async fn shutdown_device(
    access: DeviceHubAccess,
    device_id: &str,
    name: &str,
) -> Result<(), DeviceHubError> {
    let request = Request::Shutdown {
        device_id: device_id.to_owned(),
        name: name.to_owned(),
    };
    match call(&mut connect(access).await?, &request, SHUTDOWN_TIMEOUT).await? {
        Reply::Done {} => Ok(()),
        _ => Err(unexpected()),
    }
}

async fn connect(access: DeviceHubAccess) -> Result<WebSocket, DeviceHubError> {
    let url = access.typed_url()?;
    access.websocket(url).await
}

async fn session(
    socket: &mut WebSocket,
    device_id: &str,
    start: bool,
) -> Result<String, DeviceHubError> {
    let request = Request::Session {
        device_id: device_id.to_owned(),
        start,
    };
    match call(socket, &request, OPEN_TIMEOUT).await? {
        Reply::Session { session_id, .. } => Ok(session_id),
        _ => Err(unexpected()),
    }
}

/// Sends `request` and waits for its reply. The connection carries one request at a time.
async fn call(
    socket: &mut WebSocket,
    request: &Request,
    limit: Duration,
) -> Result<Reply, DeviceHubError> {
    let text = serde_json::to_string(request).map_err(|_| unexpected())?;
    let exchange = async {
        let network =
            |err: tokio_tungstenite::tungstenite::Error| DeviceHubError::Network(err.to_string());
        socket.send(Message::text(text)).await.map_err(network)?;
        loop {
            match socket.next().await {
                Some(Ok(Message::Text(reply))) => {
                    return match serde_json::from_str(&reply).map_err(|_| unexpected())? {
                        Reply::Error { error } => Err(DeviceHubError::Refused(error)),
                        reply => Ok(reply),
                    };
                }
                // Reading answers the Mac's pings.
                Some(Ok(Message::Ping(_) | Message::Pong(_) | Message::Frame(_))) => {}
                Some(Ok(Message::Binary(_))) => return Err(unexpected()),
                Some(Ok(Message::Close(_))) | None => {
                    return Err(DeviceHubError::Network("the Mac closed it".to_owned()));
                }
                Some(Err(err)) => return Err(network(err)),
            }
        }
    };
    tokio::time::timeout(limit, exchange)
        .await
        .map_err(|_| DeviceHubError::TimedOut)?
}

fn unexpected() -> DeviceHubError {
    DeviceHubError::Network("unexpected reply".to_owned())
}

#[cfg(test)]
mod tests {
    use conn_hub_api::contract::device_relay::{DevicePlatform, RelayError};
    use serde_json::{Value, json};
    use tokio::net::TcpListener;
    use tokio_tungstenite::tungstenite::handshake::server::{
        ErrorResponse, Request as Upgrade, Response,
    };

    use super::super::test_support::access;
    use super::*;

    /// A relay that takes one connection with `token`, expects each request and gives its reply.
    async fn relay(
        token: &'static str,
        exchanges: Vec<(Value, Value)>,
    ) -> (std::net::SocketAddr, tokio::task::JoinHandle<()>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let served = tokio::spawn(async move {
            let (tcp, _) = listener.accept().await.unwrap();
            #[expect(
                clippy::result_large_err,
                reason = "tungstenite fixes the handshake callback error"
            )]
            let check =
                |request: &Upgrade, response: Response| -> Result<Response, ErrorResponse> {
                    assert_eq!(request.uri().to_string(), "/v1/devices");
                    assert!(request.headers()["authorization"] == format!("Bearer {token}"));
                    Ok(response)
                };
            let mut socket = tokio_tungstenite::accept_hdr_async(tcp, check)
                .await
                .unwrap();
            for (request, reply) in exchanges {
                let got = loop {
                    match socket.next().await.unwrap().unwrap() {
                        Message::Text(text) => break text,
                        Message::Pong(_) => {}
                        other => panic!("unexpected frame {other:?}"),
                    }
                };
                assert_eq!(serde_json::from_str::<Value>(&got).unwrap(), request);
                socket.send(Message::Ping(Vec::new().into())).await.unwrap();
                socket.send(Message::text(reply.to_string())).await.unwrap();
            }
        });
        (address, served)
    }

    #[tokio::test]
    async fn devices_inventory_reads_what_the_mac_lists() {
        let (address, served) = relay(
            "synthetic-list",
            vec![(
                json!({"op": "inventory"}),
                json!({"type": "inventory", "devices": [
                    {"id": "UDID-1", "name": "iPhone 16", "platform": "ios", "running": true},
                    {"id": "Pixel_9", "name": "Pixel 9", "platform": "android", "running": false}
                ]}),
            )],
        )
        .await;
        let devices = list_devices(access(address, "synthetic-list"))
            .await
            .unwrap();
        assert_eq!(devices.len(), 2);
        assert_eq!(devices[0].platform, DevicePlatform::Ios);
        assert!(devices[0].running && !devices[1].running);
        served.await.unwrap();
    }

    #[tokio::test]
    async fn devices_launch_opens_the_running_device_first() {
        let (address, served) = relay(
            "synthetic-launch",
            vec![
                (
                    json!({"op": "session", "device_id": "UDID-1", "start": false}),
                    json!({"type": "session", "session_id": "s1", "width": 10, "height": 20}),
                ),
                (
                    json!({"op": "action", "session_id": "s1",
                        "action": {"type": "launch", "app_id": "dev.example"}}),
                    json!({"type": "done"}),
                ),
            ],
        )
        .await;
        launch_app(access(address, "synthetic-launch"), "UDID-1", "dev.example")
            .await
            .unwrap();
        served.await.unwrap();
    }

    #[tokio::test]
    async fn devices_wrong_scope_is_the_relays_own_refusal() {
        let (address, _served) = relay(
            "synthetic-read",
            vec![(
                json!({"op": "session", "device_id": "UDID-1", "start": true}),
                json!({"type": "error", "error": "scope_required"}),
            )],
        )
        .await;
        let error = open_device(access(address, "synthetic-read"), "UDID-1", true)
            .await
            .unwrap_err();
        assert!(
            matches!(error, DeviceHubError::Refused(RelayError::ScopeRequired)),
            "{error:?}"
        );
        assert!(!error.is_retryable());
    }
}
