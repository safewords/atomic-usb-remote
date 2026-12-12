//! A guest against the simulated printer host, over an in-memory stream.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use usbredir_guest::fake::{self, FakePrinter, Received};
use usbredir_guest::{Device, Printer};

async fn open(
    printer: FakePrinter,
) -> (
    Printer,
    Arc<Mutex<Received>>,
    tokio::task::JoinHandle<std::io::Result<()>>,
) {
    let (guest, host) = tokio::io::duplex(256 * 1024);
    let received = Arc::new(Mutex::new(Received::default()));
    let host = tokio::spawn(fake::serve(host, printer, received.clone()));
    let device = Device::connect(guest).await.expect("handshake");
    let connect = device.info().connect.unwrap();
    assert_eq!((connect.vendor_id, connect.product_id), (0x03f0, 0x7a17));
    (Printer::open(device).await.expect("open printer"), received, host)
}

fn job(len: usize) -> Vec<u8> {
    (0..len).map(|i| (i % 251) as u8).collect()
}

#[tokio::test]
async fn prints_a_job_and_reads_the_device_id() {
    let (printer, received, _host) = open(FakePrinter::default()).await;
    assert!(printer.ipp_usb);
    assert_eq!(printer.interface.bulk_out, 0x01);
    let id = printer.device_id().await.unwrap();
    assert!(id.starts_with("MFG:Hewlett-Packard;"), "{id}");
    assert!(printer.port_status().await.unwrap().selected());

    let data = job(300_001);
    let taken = printer
        .write_job(&mut data.as_slice(), Duration::from_secs(5))
        .await
        .unwrap();
    assert_eq!(taken, data.len() as u64);
    let received = received.lock().unwrap();
    assert_eq!(received.job, data);
    assert!(received.guest_version.starts_with("atomic-usb-remote"));
}

#[tokio::test]
async fn works_with_a_host_without_64_bit_ids_or_32_bit_bulk_lengths() {
    let old = FakePrinter {
        caps: 1 << usbredir_guest::proto::cap::CONNECT_DEVICE_VERSION,
        ..Default::default()
    };
    let (printer, received, _host) = open(old).await;
    assert_eq!(printer.device().caps().header_len(), 12);
    let data = job(70_000);
    printer
        .write_job(&mut data.as_slice(), Duration::from_secs(5))
        .await
        .unwrap();
    assert_eq!(received.lock().unwrap().job, data);
}

#[tokio::test]
async fn switches_to_the_bidirectional_alternate() {
    let (printer, received, _host) = open(FakePrinter {
        start_in_alt_1: true,
        ..Default::default()
    })
    .await;
    assert_eq!(received.lock().unwrap().alt_settings, vec![(0, 0)]);
    let data = job(1000);
    printer
        .write_job(&mut data.as_slice(), Duration::from_secs(5))
        .await
        .unwrap();
    assert_eq!(received.lock().unwrap().job, data);
}

#[tokio::test]
async fn a_stalled_printer_reports_how_far_it_got() {
    let (printer, _received, _host) = open(FakePrinter {
        stall_after: Some(32 * 1024),
        ..Default::default()
    })
    .await;
    let data = job(200_000);
    let (taken, err) = printer
        .write_job(&mut data.as_slice(), Duration::from_secs(5))
        .await
        .unwrap_err();
    assert_eq!(taken, 32 * 1024);
    assert!(err.to_string().contains("stall"), "{err}");
}

#[tokio::test]
async fn unplugging_mid_job_fails_the_job_and_acks_the_disconnect() {
    let (printer, received, host) = open(FakePrinter {
        unplug_after: Some(16 * 1024),
        ..Default::default()
    })
    .await;
    let data = job(200_000);
    let (taken, _err) = printer
        .write_job(&mut data.as_slice(), Duration::from_secs(5))
        .await
        .unwrap_err();
    assert!(taken >= 16 * 1024);
    host.await.unwrap().unwrap();
    assert!(received.lock().unwrap().disconnect_acked);
    assert!(printer.device().is_gone());
}
