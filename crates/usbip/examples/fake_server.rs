//! Serves the simulated printer over USB/IP on 127.0.0.1:3240, for trying the bridge against a
//! real USB/IP client: `usbip attach -r 127.0.0.1 -b 1-1` on Linux, usbip-win2 on Windows.
//! Prints what the device received when a client detaches.

use std::sync::{Arc, Mutex};

use usbredir_guest::Device;
use usbredir_guest::fake::{self, FakePrinter, Received};

#[tokio::main]
async fn main() {
    tracing_subscriber_init();
    let addr = std::env::args().nth(1).unwrap_or_else(|| "127.0.0.1:3240".into());
    let listener = tokio::net::TcpListener::bind(&addr).await.unwrap();
    eprintln!("fake_server: listening on {addr}");
    loop {
        let (stream, peer) = listener.accept().await.unwrap();
        let _ = stream.set_nodelay(true);
        tokio::spawn(async move {
            let (guest, host) = tokio::io::duplex(1 << 20);
            let received = Arc::new(Mutex::new(Received::default()));
            tokio::spawn(fake::serve(host, FakePrinter::default(), received.clone()));
            let device = Device::connect(guest).await.unwrap();
            let exported = usbip_bridge::describe(&device, "1-1").await.unwrap();
            let outcome = usbip_bridge::serve(device, exported, stream).await;
            let r = received.lock().unwrap();
            eprintln!(
                "fake_server: {peer}: {outcome:?}; job {} bytes: {:?}; alt settings {:?}",
                r.job.len(),
                String::from_utf8_lossy(&r.job[..r.job.len().min(80)]),
                r.alt_settings
            );
        });
    }
}

fn tracing_subscriber_init() {}
