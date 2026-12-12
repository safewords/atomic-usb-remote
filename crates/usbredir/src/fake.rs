//! A simulated usbredir host with a USB printer behind it, standing in for `usbredirect` in tests.
//!
//! It shares the packet codec with the guest, so it cannot catch a codec bug that is symmetric;
//! the byte-level tests in `proto.rs` pin the layout to `usbredirproto.h` for that.

use std::sync::{Arc, Mutex};

use tokio::io::{AsyncRead, AsyncWrite};

use crate::proto::{
    self, BulkHeader, Caps, ControlHeader, DeviceConnect, EndpointInfo, InterfaceInfo, RawPacket, cap, ep_type, ty,
};

#[derive(Clone, Debug)]
pub struct FakePrinter {
    /// Capabilities the fake host advertises. `usbredirect` 0.15 advertises all eight.
    pub caps: u32,
    pub device_id: String,
    pub port_status: u8,
    /// Stall every bulk OUT after this many bytes (a jammed printer).
    pub stall_after: Option<usize>,
    /// Start with interface 0 in its 1284.4 alternate, so the guest has to switch.
    pub start_in_alt_1: bool,
    /// Unplug the device after this many bytes of job data.
    pub unplug_after: Option<usize>,
}

impl Default for FakePrinter {
    fn default() -> Self {
        Self {
            caps: 0xff,
            device_id: "MFG:Hewlett-Packard;CMD:PJL,PCL,POSTSCRIPT;MDL:HP LaserJet 400 M401dne;CLS:PRINTER;DES:HP LaserJet 400;"
                .into(),
            port_status: 0x18,
            stall_after: None,
            start_in_alt_1: false,
            unplug_after: None,
        }
    }
}

/// What the fake printer received.
#[derive(Clone, Debug, Default)]
pub struct Received {
    pub job: Vec<u8>,
    pub guest_version: String,
    pub alt_settings: Vec<(u8, u8)>,
    pub disconnect_acked: bool,
}

pub fn device_descriptor() -> Vec<u8> {
    vec![
        18, 1, 0x00, 0x02, // bcdUSB 2.00
        0, 0, 0, 64, // class in the interfaces; max packet 64
        0xf0, 0x03, 0x17, 0x7a, // 03f0:7a17
        0x00, 0x01, // bcdDevice 1.00
        1, 2, 3, 1, // strings, one configuration
    ]
}

/// Index 0 is the language list, then manufacturer, product, serial.
pub fn string_descriptor(index: u8) -> Option<Vec<u8>> {
    let text = match index {
        0 => return Some(vec![4, 3, 0x09, 0x04]),
        1 => "atomic-usb-remote",
        2 => "Simulated Printer",
        3 => "SIM0001",
        _ => return None,
    };
    let mut d = vec![0, 3];
    for unit in text.encode_utf16() {
        d.extend(unit.to_le_bytes());
    }
    d[0] = d.len() as u8;
    Some(d)
}

pub fn config_descriptor() -> Vec<u8> {
    let mut d = vec![9, 2, 0, 0, 2, 1, 0, 0xc0, 1];
    d.extend([9, 4, 0, 0, 2, 7, 1, 2, 0]);
    d.extend([7, 5, 0x01, 2, 0x00, 0x02, 0]);
    d.extend([7, 5, 0x82, 2, 0x00, 0x02, 0]);
    d.extend([9, 4, 0, 1, 2, 7, 1, 3, 0]);
    d.extend([7, 5, 0x01, 2, 0x00, 0x02, 0]);
    d.extend([7, 5, 0x82, 2, 0x00, 0x02, 0]);
    d.extend([9, 4, 1, 0, 2, 7, 1, 4, 0]);
    d.extend([7, 5, 0x03, 2, 0x00, 0x02, 0]);
    d.extend([7, 5, 0x84, 2, 0x00, 0x02, 0]);
    let total = d.len() as u16;
    d[2..4].copy_from_slice(&total.to_le_bytes());
    d
}

fn interfaces(alt0: u8) -> Vec<InterfaceInfo> {
    vec![
        InterfaceInfo {
            interface: 0,
            class: 7,
            subclass: 1,
            protocol: if alt0 == 0 { 2 } else { 3 },
        },
        InterfaceInfo {
            interface: 1,
            class: 7,
            subclass: 1,
            protocol: 4,
        },
    ]
}

fn endpoints() -> Vec<EndpointInfo> {
    let ep = |address, interface| EndpointInfo {
        address,
        kind: ep_type::BULK,
        interval: 0,
        interface,
        max_packet_size: Some(512),
    };
    let mut eps = vec![ep(0x01, 0), ep(0x82, 0), ep(0x03, 1), ep(0x84, 1)];
    eps.push(EndpointInfo {
        address: 0x00,
        kind: ep_type::CONTROL,
        interval: 0,
        interface: 0,
        max_packet_size: Some(64),
    });
    eps.push(EndpointInfo {
        address: 0x80,
        kind: ep_type::CONTROL,
        interval: 0,
        interface: 0,
        max_packet_size: Some(64),
    });
    eps
}

/// Serves one guest connection until it closes or the simulated device is unplugged.
pub async fn serve<S: AsyncRead + AsyncWrite + Unpin>(
    stream: S,
    printer: FakePrinter,
    received: Arc<Mutex<Received>>,
) -> std::io::Result<()> {
    let (mut r, mut w) = tokio::io::split(stream);
    let mut caps = Caps {
        ours: printer.caps,
        peer: None,
    };
    proto::write_packet(&mut w, &caps, &proto::hello(printer.caps)).await?;
    let hello = proto::read_packet(&mut r, &caps).await?;
    if hello.kind != ty::HELLO {
        return Err(proto::invalid("guest did not start with hello"));
    }
    let (version, peer) = proto::parse_hello(&hello)?;
    received.lock().unwrap().guest_version = version;
    caps.peer = Some(peer);

    let mut alt0 = if printer.start_in_alt_1 { 1 } else { 0 };
    let send_info = |alt0: u8, caps: &Caps| {
        vec![
            RawPacket::new(
                ty::INTERFACE_INFO,
                0,
                proto::encode_interface_info(&interfaces(alt0)),
                vec![],
            ),
            RawPacket::new(ty::EP_INFO, 0, proto::encode_ep_info(&endpoints(), caps), vec![]),
        ]
    };
    for p in send_info(alt0, &caps) {
        proto::write_packet(&mut w, &caps, &p).await?;
    }
    let connect = DeviceConnect {
        speed: 2,
        device_class: 0,
        device_subclass: 0,
        device_protocol: 0,
        vendor_id: 0x03f0,
        product_id: 0x7a17,
        device_version_bcd: Some(0x0100),
    };
    proto::write_packet(
        &mut w,
        &caps,
        &RawPacket::new(ty::DEVICE_CONNECT, 0, connect.encode(&caps), vec![]),
    )
    .await?;

    let mut job_bytes = 0usize;
    loop {
        let packet = match proto::read_packet(&mut r, &caps).await {
            Ok(p) => p,
            Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof => return Ok(()),
            Err(e) => return Err(e),
        };
        match packet.kind {
            ty::CONTROL_PACKET => {
                let mut h = ControlHeader::parse(&packet.header)?;
                let mut data = Vec::new();
                match (h.request_type, h.request, h.value >> 8) {
                    (0x80, 0x06, 0x01) => data = device_descriptor(),
                    (0x80, 0x06, 0x02) => data = config_descriptor(),
                    (0x80, 0x06, 0x03) => match string_descriptor(h.value as u8) {
                        Some(d) => data = d,
                        None => h.status = 4,
                    },
                    (0x80, 0x00, _) => data = vec![1, 0],
                    (0xa1, 0x00, _) => {
                        let id = printer.device_id.as_bytes();
                        data = ((id.len() + 2) as u16).to_be_bytes().to_vec();
                        data.extend_from_slice(id);
                    }
                    (0xa1, 0x01, _) => data = vec![printer.port_status],
                    (0x21, 0x02, _) => {}
                    _ => h.status = 4, // stall
                }
                if h.request_type & 0x80 != 0 {
                    data.truncate(h.length as usize);
                    h.length = data.len() as u16;
                } else {
                    data.clear();
                }
                proto::write_packet(
                    &mut w,
                    &caps,
                    &RawPacket::new(ty::CONTROL_PACKET, packet.id, h.encode(), data),
                )
                .await?;
            }
            ty::BULK_PACKET => {
                let mut h = BulkHeader::parse(&packet.header)?;
                if h.endpoint & 0x80 != 0 {
                    // Nothing to say on the back channel: answer with no data.
                    h.length = 0;
                } else if printer.stall_after.is_some_and(|limit| job_bytes >= limit) {
                    h.status = 4;
                    h.length = 0;
                } else {
                    if packet.data.len() != h.length as usize {
                        return Err(proto::invalid("bulk OUT data does not match its header length"));
                    }
                    if h.endpoint != 0x01 || alt0 != 0 {
                        h.status = 2;
                        h.length = 0;
                    } else {
                        job_bytes += packet.data.len();
                        received.lock().unwrap().job.extend_from_slice(&packet.data);
                    }
                }
                proto::write_packet(
                    &mut w,
                    &caps,
                    &RawPacket::new(ty::BULK_PACKET, packet.id, h.encode(&caps), vec![]),
                )
                .await?;
                if printer.unplug_after.is_some_and(|limit| job_bytes >= limit) {
                    proto::write_packet(&mut w, &caps, &RawPacket::new(ty::DEVICE_DISCONNECT, 0, vec![], vec![]))
                        .await?;
                    if caps.both(cap::DEVICE_DISCONNECT_ACK) {
                        loop {
                            let p = proto::read_packet(&mut r, &caps).await?;
                            if p.kind == ty::DEVICE_DISCONNECT_ACK {
                                received.lock().unwrap().disconnect_acked = true;
                                break;
                            }
                        }
                    }
                    return Ok(());
                }
            }
            ty::SET_ALT_SETTING => {
                let (interface, alt) = (packet.header[0], packet.header[1]);
                received.lock().unwrap().alt_settings.push((interface, alt));
                if interface == 0 {
                    alt0 = alt;
                }
                proto::write_packet(
                    &mut w,
                    &caps,
                    &RawPacket::new(ty::ALT_SETTING_STATUS, packet.id, vec![0, interface, alt], vec![]),
                )
                .await?;
                for p in send_info(alt0, &caps) {
                    proto::write_packet(&mut w, &caps, &p).await?;
                }
            }
            ty::SET_CONFIGURATION => {
                proto::write_packet(
                    &mut w,
                    &caps,
                    &RawPacket::new(ty::CONFIGURATION_STATUS, packet.id, vec![0, packet.header[0]], vec![]),
                )
                .await?;
            }
            ty::GET_CONFIGURATION => {
                proto::write_packet(
                    &mut w,
                    &caps,
                    &RawPacket::new(ty::CONFIGURATION_STATUS, packet.id, vec![0, 1], vec![]),
                )
                .await?;
            }
            ty::GET_ALT_SETTING => {
                let interface = packet.header[0];
                let alt = if interface == 0 { alt0 } else { 0 };
                proto::write_packet(
                    &mut w,
                    &caps,
                    &RawPacket::new(ty::ALT_SETTING_STATUS, packet.id, vec![0, interface, alt], vec![]),
                )
                .await?;
            }
            ty::START_INTERRUPT_RECEIVING => {
                proto::write_packet(
                    &mut w,
                    &caps,
                    &RawPacket::new(
                        ty::INTERRUPT_RECEIVING_STATUS,
                        packet.id,
                        vec![0, packet.header[0]],
                        vec![],
                    ),
                )
                .await?;
            }
            ty::CANCEL_DATA_PACKET | ty::DEVICE_DISCONNECT_ACK => {}
            other => return Err(proto::invalid(format!("fake host got unexpected packet type {other}"))),
        }
    }
}
