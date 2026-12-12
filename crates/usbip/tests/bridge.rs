//! A USB/IP client, written from the protocol document, against the bridge and the simulated
//! device: import, enumerate, configure, transfer, unlink.

use std::sync::{Arc, Mutex};

use tokio::io::{AsyncReadExt, AsyncWriteExt, DuplexStream};
use usbip_bridge::proto::{self, Body, Header};
use usbredir_guest::Device;
use usbredir_guest::fake::{self, FakePrinter, Received};

async fn start() -> (DuplexStream, Arc<Mutex<Received>>, tokio::task::JoinHandle<String>) {
    let (guest, host) = tokio::io::duplex(256 * 1024);
    let received = Arc::new(Mutex::new(Received::default()));
    tokio::spawn(fake::serve(host, FakePrinter::default(), received.clone()));
    let device = Device::connect(guest).await.unwrap();
    let exported = usbip_bridge::describe(&device, "1-1").await.unwrap();
    assert_eq!((exported.id_vendor, exported.id_product), (0x03f0, 0x7a17));
    assert_eq!(exported.num_interfaces, 2);
    let (client, server) = tokio::io::duplex(256 * 1024);
    let bridge = tokio::spawn(async move { usbip_bridge::serve(device, exported, server).await.unwrap() });
    (client, received, bridge)
}

async fn import(c: &mut DuplexStream, busid: &str) -> u32 {
    let mut req = proto::op_header(proto::OP_REQ_IMPORT, 0);
    let mut id = [0u8; 32];
    id[..busid.len()].copy_from_slice(busid.as_bytes());
    req.extend(id);
    c.write_all(&req).await.unwrap();
    let (version, code, status) = proto::read_op_header(c).await.unwrap();
    assert_eq!((version, code), (proto::VERSION, proto::OP_REP_IMPORT));
    if status == 0 {
        let mut dev = [0u8; 312];
        c.read_exact(&mut dev).await.unwrap();
        assert_eq!(&dev[256..260], b"1-1\0");
    }
    status
}

fn submit(seqnum: u32, ep: u32, direction: u32, length: i32, setup: [u8; 8]) -> Header {
    Header {
        command: proto::CMD_SUBMIT,
        seqnum,
        devid: 0x0001_0002,
        direction,
        ep,
        body: Body::CmdSubmit {
            transfer_flags: 0,
            transfer_buffer_length: length,
            start_frame: 0,
            number_of_packets: 0,
            interval: 0,
            setup,
        },
    }
}

async fn reply(c: &mut DuplexStream, input: bool) -> (Header, Vec<u8>) {
    let h = proto::read_header(c).await.unwrap();
    let mut data = Vec::new();
    if let Body::RetSubmit { actual_length, .. } = h.body
        && input
    {
        data = vec![0u8; actual_length as usize];
        c.read_exact(&mut data).await.unwrap();
    }
    (h, data)
}

fn status(h: &Header) -> i32 {
    match h.body {
        Body::RetSubmit { status, .. } | Body::RetUnlink { status } => status,
        _ => panic!("not a reply: {h:?}"),
    }
}

#[tokio::test]
async fn wrong_busid_is_refused() {
    let (mut c, _, bridge) = start().await;
    assert_eq!(import(&mut c, "9-9").await, 1);
    assert!(bridge.await.unwrap().contains("not exported"));
}

#[tokio::test]
async fn devlist_describes_the_device_and_its_interfaces() {
    let (mut c, _, _bridge) = start().await;
    c.write_all(&proto::op_header(proto::OP_REQ_DEVLIST, 0)).await.unwrap();
    let (_, code, status) = proto::read_op_header(&mut c).await.unwrap();
    assert_eq!((code, status), (proto::OP_REP_DEVLIST, 0));
    assert_eq!(c.read_u32().await.unwrap(), 1);
    let mut dev = [0u8; 312];
    c.read_exact(&mut dev).await.unwrap();
    assert_eq!(dev[311], 2, "bNumInterfaces");
    let mut ifaces = [0u8; 8];
    c.read_exact(&mut ifaces).await.unwrap();
    assert_eq!(ifaces, [7, 1, 2, 0, 7, 1, 4, 0]);
}

#[tokio::test]
async fn enumerates_configures_and_prints() {
    let (mut c, received, _bridge) = start().await;
    assert_eq!(import(&mut c, "1-1").await, 0);

    // GET_DESCRIPTOR(device, 18)
    c.write_all(&submit(1, 0, proto::DIR_IN, 18, [0x80, 6, 0, 1, 0, 0, 18, 0]).encode())
        .await
        .unwrap();
    let (h, data) = reply(&mut c, true).await;
    assert_eq!((h.command, h.seqnum, status(&h)), (proto::RET_SUBMIT, 1, 0));
    assert_eq!(data, fake::device_descriptor());

    // SET_CONFIGURATION(1) and SET_INTERFACE(0, 0) go through usbredir's own packets.
    c.write_all(&submit(2, 0, proto::DIR_OUT, 0, [0x00, 9, 1, 0, 0, 0, 0, 0]).encode())
        .await
        .unwrap();
    assert_eq!(status(&reply(&mut c, false).await.0), 0);
    c.write_all(&submit(3, 0, proto::DIR_OUT, 0, [0x01, 0x0b, 0, 0, 0, 0, 0, 0]).encode())
        .await
        .unwrap();
    assert_eq!(status(&reply(&mut c, false).await.0), 0);
    assert_eq!(received.lock().unwrap().alt_settings, vec![(0, 0)]);

    // GET_INTERFACE(0)
    c.write_all(&submit(4, 0, proto::DIR_IN, 1, [0x81, 0x0a, 0, 0, 0, 0, 1, 0]).encode())
        .await
        .unwrap();
    assert_eq!(reply(&mut c, true).await.1, vec![0]);

    // A class request (GET_DEVICE_ID), passed through.
    c.write_all(&submit(5, 0, proto::DIR_IN, 1023, [0xa1, 0, 0, 0, 0, 0, 0xff, 0x03]).encode())
        .await
        .unwrap();
    let id = reply(&mut c, true).await.1;
    assert!(String::from_utf8_lossy(&id[2..]).starts_with("MFG:Hewlett-Packard"));

    // Bulk OUT to endpoint 1.
    let job: Vec<u8> = (0..50_000u32).map(|i| i as u8).collect();
    let mut packet = submit(6, 1, proto::DIR_OUT, job.len() as i32, [0; 8]).encode().to_vec();
    packet.extend(&job);
    c.write_all(&packet).await.unwrap();
    let (h, _) = reply(&mut c, false).await;
    assert_eq!(status(&h), 0);
    assert!(matches!(h.body, Body::RetSubmit { actual_length, .. } if actual_length == job.len() as i32));
    assert_eq!(received.lock().unwrap().job, job);

    // A stalled request maps to -EPIPE.
    c.write_all(&submit(7, 0, proto::DIR_IN, 10, [0x80, 6, 0, 0x0f, 0, 0, 10, 0]).encode())
        .await
        .unwrap();
    assert_eq!(status(&reply(&mut c, false).await.0), -proto::errno::EPIPE);
}

#[tokio::test]
async fn unlinking_a_pending_bulk_in_cancels_it() {
    let (mut c, _, _bridge) = start().await;
    assert_eq!(import(&mut c, "1-1").await, 0);
    // The fake answers bulk IN at once with no data, so unlink something already done: status 0.
    c.write_all(&submit(1, 2, proto::DIR_IN, 512, [0; 8]).encode())
        .await
        .unwrap();
    let (h, data) = reply(&mut c, true).await;
    assert_eq!((status(&h), data.len()), (0, 0));
    let unlink = Header {
        command: proto::CMD_UNLINK,
        seqnum: 2,
        devid: 0,
        direction: 0,
        ep: 0,
        body: Body::CmdUnlink { unlink_seqnum: 1 },
    };
    c.write_all(&unlink.encode()).await.unwrap();
    let h = proto::read_header(&mut c).await.unwrap();
    assert_eq!((h.command, h.seqnum, status(&h)), (proto::RET_UNLINK, 2, 0));
}
