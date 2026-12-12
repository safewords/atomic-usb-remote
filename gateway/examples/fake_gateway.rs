//! The real gateway HTTP surface in front of one simulated device (`usb-sim-printer`), for
//! end-to-end runs of the agent without a cluster:
//!
//! `fake_gateway 127.0.0.1:8080 computers.yaml`
//!
//! Prints what the device received whenever a session ends.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use api::DeviceSummary;
use atomic_usb_remote_gateway::auth::Computers;
use atomic_usb_remote_gateway::backend::{Backend, OpenError, Session};
use atomic_usb_remote_gateway::http::{App, router};
use tokio::sync::mpsc;
use usbredir_guest::fake::{self, FakePrinter, Received};

const NAME: &str = "usb-sim-printer";

fn summary() -> DeviceSummary {
    DeviceSummary {
        name: NAME.into(),
        vendor_id: "03f0".into(),
        product_id: "7a17".into(),
        manufacturer: Some("atomic-usb-remote".into()),
        product: Some("Simulated Printer".into()),
        serial: Some("SIM0001".into()),
        device_class: Some("00".into()),
        interface_classes: vec!["07".into(), "07".into()],
        node: Some("simulated-node".into()),
        available: true,
        leased_to: None,
    }
}

struct Fake;

impl Backend for Fake {
    async fn devices(&self) -> anyhow::Result<Vec<DeviceSummary>> {
        Ok(vec![summary()])
    }

    async fn open(
        &self,
        name: &str,
        _computer: &str,
        _wait: Option<Duration>,
        _progress: &mpsc::UnboundedSender<String>,
    ) -> Result<Session, OpenError> {
        if name != NAME {
            return Err(OpenError::NotFound(name.into()));
        }
        let (gateway_side, host_side) = tokio::io::duplex(1 << 20);
        let received = Arc::new(Mutex::new(Received::default()));
        tokio::spawn(async move {
            let result = fake::serve(host_side, FakePrinter::default(), received.clone()).await;
            let r = received.lock().unwrap();
            eprintln!(
                "fake_gateway: session ended ({result:?}); device received {} bytes: {:?}",
                r.job.len(),
                String::from_utf8_lossy(&r.job[..r.job.len().min(80)])
            );
        });
        Ok(Session {
            stream: Box::new(gateway_side),
            device: summary(),
            _release: None,
        })
    }
}

#[tokio::main]
async fn main() {
    let mut args = std::env::args().skip(1);
    let addr = args.next().unwrap_or_else(|| "127.0.0.1:8080".into());
    let computers = args.next().expect("usage: fake_gateway ADDR COMPUTERS_FILE");
    let app = Arc::new(App {
        backend: Fake,
        computers: Computers::new(computers.into()).unwrap(),
        ping_every: Duration::from_secs(25),
    });
    // FAKE_GATEWAY_TLS=cert.pem:key.pem serves HTTPS, as the real gateway does on the LAN.
    match std::env::var("FAKE_GATEWAY_TLS")
        .ok()
        .and_then(|v| v.split_once(':').map(|(c, k)| (c.to_string(), k.to_string())))
    {
        Some((cert, key)) => {
            #[allow(deprecated, reason = "as the gateway")]
            let provider = rustls::crypto::ring::default_provider();
            let _ = provider.install_default();
            let tls = axum_server::tls_rustls::RustlsConfig::from_pem_file(cert, key)
                .await
                .unwrap();
            eprintln!("fake_gateway: listening on https://{addr}");
            axum_server::bind_rustls(addr.parse::<std::net::SocketAddr>().unwrap(), tls)
                .serve(router(app).into_make_service())
                .await
                .unwrap();
        }
        None => {
            let listener = tokio::net::TcpListener::bind(&addr).await.unwrap();
            eprintln!("fake_gateway: listening on {addr}");
            axum::serve(listener, router(app)).await.unwrap();
        }
    }
}
