//! The gateway end to end with a simulated device: authentication, waiting, attaching, and a
//! usbredir guest talking to the device through the WebSocket.

use std::io::Write;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use api::{AttachEvent, DeviceList, DeviceSummary};
use atomic_usb_remote_gateway::auth::Computers;
use atomic_usb_remote_gateway::backend::{Backend, OpenError, Session};
use atomic_usb_remote_gateway::http::{App, router};
use futures::{SinkExt, StreamExt};
use sha2::{Digest, Sha256};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::sync::mpsc;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use usbredir_guest::fake::{self, FakePrinter, Received};
use usbredir_guest::{Device, Printer};

const TOKEN: &str = "office-token";

fn summary(name: &str) -> DeviceSummary {
    DeviceSummary {
        name: name.into(),
        vendor_id: "03f0".into(),
        product_id: "7a17".into(),
        manufacturer: Some("HP".into()),
        product: Some("LaserJet".into()),
        serial: None,
        device_class: Some("00".into()),
        interface_classes: vec!["07".into()],
        node: Some("node-a".into()),
        available: true,
        leased_to: None,
    }
}

/// One device, `usb-printer`, busy for the first `busy_for` attempts' worth of time.
struct FakeBackend {
    busy_until: tokio::time::Instant,
    received: Arc<Mutex<Received>>,
}

impl Backend for FakeBackend {
    async fn devices(&self) -> anyhow::Result<Vec<DeviceSummary>> {
        Ok(vec![summary("usb-printer"), summary("usb-secret-key")])
    }

    async fn open(
        &self,
        name: &str,
        _computer: &str,
        wait: Option<Duration>,
        progress: &mpsc::UnboundedSender<String>,
    ) -> Result<Session, OpenError> {
        if name != "usb-printer" {
            return Err(OpenError::NotFound(name.into()));
        }
        if tokio::time::Instant::now() < self.busy_until {
            let _ = progress.send("in use by VM default/office-vm".into());
            let ready = tokio::time::sleep_until(self.busy_until);
            match wait {
                Some(w) if tokio::time::Instant::now() + w < self.busy_until => {
                    tokio::time::sleep(w).await;
                    return Err(OpenError::Busy("in use by VM default/office-vm".into()));
                }
                _ => ready.await,
            }
        }
        let (gateway_side, host_side) = tokio::io::duplex(256 * 1024);
        tokio::spawn(fake::serve(host_side, FakePrinter::default(), self.received.clone()));
        Ok(Session {
            stream: Box::new(gateway_side),
            device: summary(name),
            _release: None,
        })
    }
}

async fn start(busy_for: Duration) -> (String, Arc<Mutex<Received>>, tempfile::NamedTempFile) {
    let mut computers = tempfile::NamedTempFile::new().unwrap();
    let hash = hex::encode(Sha256::digest(TOKEN.as_bytes()));
    write!(
        computers,
        "computers:\n  - name: office-mac\n    tokenSha256: {hash}\n    devices: [\"usb-printer\"]\n"
    )
    .unwrap();
    let received = Arc::new(Mutex::new(Received::default()));
    let app = Arc::new(App {
        backend: FakeBackend {
            busy_until: tokio::time::Instant::now() + busy_for,
            received: received.clone(),
        },
        computers: Computers::new(computers.path().to_path_buf()).unwrap(),
        ping_every: Duration::from_secs(1),
    });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, router(app)).await.unwrap() });
    (format!("127.0.0.1:{}", addr.port()), received, computers)
}

async fn get(addr: &str, path: &str, token: Option<&str>) -> (u16, String) {
    let mut stream = tokio::net::TcpStream::connect(addr).await.unwrap();
    let auth = token
        .map(|t| format!("Authorization: Bearer {t}\r\n"))
        .unwrap_or_default();
    stream
        .write_all(format!("GET {path} HTTP/1.1\r\nHost: x\r\n{auth}Connection: close\r\n\r\n").as_bytes())
        .await
        .unwrap();
    let mut response = String::new();
    stream.read_to_string(&mut response).await.unwrap();
    let status = response[9..12].parse().unwrap();
    let body = response.split("\r\n\r\n").nth(1).unwrap_or_default().to_string();
    (status, body)
}

#[tokio::test]
async fn lists_only_what_the_computer_may_use() {
    let (addr, _, _f) = start(Duration::ZERO).await;
    assert_eq!(get(&addr, "/v1/devices", None).await.0, 401);
    assert_eq!(get(&addr, "/v1/devices", Some("nope")).await.0, 401);
    let (status, body) = get(&addr, "/v1/devices", Some(TOKEN)).await;
    assert_eq!(status, 200);
    let list: DeviceList = serde_json::from_str(&body).unwrap();
    assert_eq!(list.devices.len(), 1);
    assert_eq!(list.devices[0].name, "usb-printer");

    let mut request = format!("ws://{addr}/v1/devices/usb-secret-key/attach")
        .into_client_request()
        .unwrap();
    request
        .headers_mut()
        .insert("Authorization", format!("Bearer {TOKEN}").parse().unwrap());
    match tokio_tungstenite::connect_async(request).await {
        Err(tokio_tungstenite::tungstenite::Error::Http(response)) => assert_eq!(response.status(), 403),
        other => panic!("expected 403, got {:?}", other.map(|_| ())),
    }
}

/// Bridges the WebSocket's binary frames to an in-memory stream, as the agent does.
fn ws_to_stream(
    ws: tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>,
) -> tokio::io::DuplexStream {
    let (local, mut remote) = tokio::io::duplex(256 * 1024);
    tokio::spawn(async move {
        let (mut tx, mut rx) = ws.split();
        let mut buf = vec![0u8; 64 * 1024];
        loop {
            tokio::select! {
                frame = rx.next() => match frame {
                    Some(Ok(Message::Binary(b))) => { if remote.write_all(&b).await.is_err() { return; } }
                    Some(Ok(Message::Close(_))) | None | Some(Err(_)) => return,
                    Some(Ok(_)) => {}
                },
                n = remote.read(&mut buf) => match n {
                    Ok(0) | Err(_) => { let _ = tx.send(Message::Close(None)).await; return; }
                    Ok(n) => { if tx.send(Message::Binary(buf[..n].to_vec().into())).await.is_err() { return; } }
                },
            }
        }
    });
    local
}

#[tokio::test]
async fn waits_for_a_busy_device_then_relays_usbredir() {
    let (addr, received, _f) = start(Duration::from_millis(600)).await;
    let mut request = format!("ws://{addr}/v1/devices/usb-printer/attach")
        .into_client_request()
        .unwrap();
    request
        .headers_mut()
        .insert("Authorization", format!("Bearer {TOKEN}").parse().unwrap());
    let (mut ws, _) = tokio_tungstenite::connect_async(request).await.unwrap();

    let mut events = Vec::new();
    loop {
        match ws.next().await.unwrap().unwrap() {
            Message::Text(t) => {
                let event: AttachEvent = serde_json::from_str(&t).unwrap();
                let done = matches!(event, AttachEvent::Attached { .. });
                events.push(event);
                if done {
                    break;
                }
            }
            other => panic!("unexpected frame before attaching: {other:?}"),
        }
    }
    assert_eq!(
        events[0],
        AttachEvent::Waiting {
            message: "in use by VM default/office-vm".into()
        }
    );
    assert!(matches!(&events[1], AttachEvent::Attached { node: Some(n), .. } if n == "node-a"));

    // A usbredir guest on the far side of the WebSocket drives the device.
    let device = Device::connect(ws_to_stream(ws)).await.unwrap();
    let printer = Printer::open(device).await.unwrap();
    let job: Vec<u8> = (0..100_000u32).map(|i| i as u8).collect();
    printer
        .write_job(&mut job.as_slice(), Duration::from_secs(5))
        .await
        .unwrap();
    assert_eq!(received.lock().unwrap().job, job);
}

#[tokio::test]
async fn a_bounded_wait_fails_with_the_reason() {
    let (addr, _, _f) = start(Duration::from_secs(30)).await;
    let mut request = format!("ws://{addr}/v1/devices/usb-printer/attach?wait=1")
        .into_client_request()
        .unwrap();
    request
        .headers_mut()
        .insert("Authorization", format!("Bearer {TOKEN}").parse().unwrap());
    let (mut ws, _) = tokio_tungstenite::connect_async(request).await.unwrap();
    let mut last = None;
    while let Some(Ok(Message::Text(t))) = ws.next().await {
        last = Some(serde_json::from_str::<AttachEvent>(&t).unwrap());
    }
    match last.unwrap() {
        AttachEvent::Failed { code, error } => {
            assert_eq!(code, api::ErrorCode::Busy);
            assert!(error.contains("gave up waiting"), "{error}");
        }
        other => panic!("{other:?}"),
    }
}
