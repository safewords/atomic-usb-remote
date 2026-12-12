//! Serves one usbredir [`Device`] to one USB/IP client, URB by URB.
//!
//! The translation follows what QEMU's `usb-redir` device does for a guest: data transfers map
//! one to one; the standard requests that change device state (SET_CONFIGURATION, SET_INTERFACE
//! and their GET twins) go through usbredir's own packets, because the usbredir host has to know
//! about them; SET_ADDRESS is answered locally (the device already has its address on the far
//! side). Interrupt IN endpoints are streamed by the host once started, so URBs on them are matched
//! to incoming packets in order. Isochronous endpoints are not supported yet.

use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, WriteHalf};
use tokio::sync::mpsc;
use tracing::{debug, info, warn};
use usbredir_guest::proto::{self as redir, ControlHeader, RawPacket, Status, ep_type, ty};
use usbredir_guest::{Device, Error as RedirError};

use crate::proto::{self, Body, Header, UsbDevice, errno};

const SETUP_TIMEOUT: Duration = Duration::from_secs(10);
/// Interrupt IN packets kept while no URB waits for them (a keyboard typing while nobody reads).
const INTERRUPT_BACKLOG: usize = 64;

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("USB/IP connection: {0}")]
    Io(#[from] std::io::Error),
    #[error("usbredir: {0}")]
    Redir(#[from] RedirError),
}

/// How a URB ended: a negative errno (or 0) and, for IN transfers, the data.
struct Outcome {
    status: i32,
    data: Vec<u8>,
    /// For OUT transfers: how many bytes the device took.
    out_len: u32,
}

impl Outcome {
    fn ok_in(data: Vec<u8>) -> Self {
        Self {
            status: 0,
            data,
            out_len: 0,
        }
    }
    fn ok_out(len: u32) -> Self {
        Self {
            status: 0,
            data: Vec::new(),
            out_len: len,
        }
    }
    fn err(errno: i32) -> Self {
        Self {
            status: -errno,
            data: Vec::new(),
            out_len: 0,
        }
    }
}

pub fn status_to_errno(status: Status) -> i32 {
    match status {
        Status::Success => 0,
        Status::Cancelled => errno::ECONNRESET,
        Status::Inval => errno::EINVAL,
        Status::IoError => errno::EPROTO,
        Status::Stall => errno::EPIPE,
        Status::Timeout => errno::ETIMEDOUT,
        Status::Babble => errno::EOVERFLOW,
        Status::Unknown(_) => errno::EIO,
    }
}

fn redir_err(err: RedirError) -> Outcome {
    match err {
        RedirError::Transfer(status) => Outcome::err(status_to_errno(status)),
        RedirError::Disconnected => Outcome::err(errno::ESHUTDOWN),
        _ => Outcome::err(errno::EIO),
    }
}

fn speed_of(redir_speed: u8) -> u32 {
    match redir_speed {
        0 => proto::speed::LOW,
        1 => proto::speed::FULL,
        3 => proto::speed::SUPER,
        _ => proto::speed::HIGH,
    }
}

/// What the client is told about the device, read from it over usbredir.
pub async fn describe(device: &Device, busid: &str) -> Result<UsbDevice, Error> {
    let descriptor = device.control(0x80, 0x06, 0x0100, 0, 18, vec![], SETUP_TIMEOUT).await?;
    let info = device.info();
    let connect = info.connect.clone().unwrap_or(redir::DeviceConnect {
        speed: 2,
        device_class: 0,
        device_subclass: 0,
        device_protocol: 0,
        vendor_id: 0,
        product_id: 0,
        device_version_bcd: None,
    });
    let d = |i: usize| descriptor.get(i).copied().unwrap_or(0);
    let configuration = device.get_configuration().await.unwrap_or(1);
    Ok(UsbDevice {
        path: format!("/sys/devices/atomic-usb-remote/{busid}"),
        busid: busid.to_string(),
        busnum: 1,
        devnum: 2,
        speed: speed_of(connect.speed),
        id_vendor: connect.vendor_id,
        id_product: connect.product_id,
        bcd_device: connect.device_version_bcd.unwrap_or(u16::from_le_bytes([d(12), d(13)])),
        device_class: d(4),
        device_subclass: d(5),
        device_protocol: d(6),
        configuration_value: configuration,
        num_configurations: d(17).max(1),
        num_interfaces: info.interfaces.len() as u8,
    })
}

type Writer<S> = Arc<tokio::sync::Mutex<WriteHalf<S>>>;

/// URBs the client is waiting for, by seqnum, with the usbredir packet carrying each (if any).
#[derive(Default)]
struct InFlight {
    urbs: HashMap<u32, Option<u64>>,
}

struct Ctx<S> {
    device: Device,
    writer: Writer<S>,
    in_flight: Mutex<InFlight>,
    interrupt_in: Mutex<HashMap<u8, mpsc::UnboundedSender<(u32, u32)>>>,
}

/// Serves the device to one client connection: the operation phase (device list, import), then
/// URBs until the client detaches or the device goes away. Returns why it ended.
pub async fn serve<S: AsyncRead + AsyncWrite + Send + 'static>(
    device: Device,
    exported: UsbDevice,
    stream: S,
) -> Result<String, Error> {
    let (mut reader, writer) = tokio::io::split(stream);
    let writer: Writer<S> = Arc::new(tokio::sync::Mutex::new(writer));

    // Operation phase.
    loop {
        let (version, code, _) = match proto::read_op_header(&mut reader).await {
            Ok(h) => h,
            Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof => {
                return Ok("client closed before importing".into());
            }
            Err(e) => return Err(e.into()),
        };
        if version != proto::VERSION {
            warn!(
                version = format!("{version:#06x}"),
                "client speaks another USB/IP version; trying anyway"
            );
        }
        match code {
            proto::OP_REQ_DEVLIST => {
                let mut reply = proto::op_header(proto::OP_REP_DEVLIST, 0);
                reply.extend(1u32.to_be_bytes());
                reply.extend(exported.encode());
                for iface in device.info().interfaces {
                    reply.extend([iface.class, iface.subclass, iface.protocol, 0]);
                }
                proto::write_all(&mut *writer.lock().await, &[&reply]).await?;
            }
            proto::OP_REQ_IMPORT => {
                let mut busid = [0u8; 32];
                reader.read_exact(&mut busid).await?;
                let end = busid.iter().position(|b| *b == 0).unwrap_or(32);
                let requested = String::from_utf8_lossy(&busid[..end]).to_string();
                if requested != exported.busid {
                    let reply = proto::op_header(proto::OP_REP_IMPORT, 1);
                    proto::write_all(&mut *writer.lock().await, &[&reply]).await?;
                    return Ok(format!(
                        "client asked for busid {requested:?}, which is not exported here"
                    ));
                }
                let mut reply = proto::op_header(proto::OP_REP_IMPORT, 0);
                reply.extend(exported.encode());
                proto::write_all(&mut *writer.lock().await, &[&reply]).await?;
                info!(busid = %requested, "client imported the device");
                break;
            }
            other => return Ok(format!("unknown USB/IP operation {other:#06x}")),
        }
    }

    let ctx = Arc::new(Ctx {
        device: device.clone(),
        writer,
        in_flight: Mutex::new(InFlight::default()),
        interrupt_in: Mutex::new(HashMap::new()),
    });

    // URB phase.
    loop {
        let header = tokio::select! {
            h = proto::read_header(&mut reader) => match h {
                Ok(h) => h,
                Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof => return Ok("client detached".into()),
                Err(e) => return Err(e.into()),
            },
            _ = device.gone() => return Ok("the device went away".into()),
        };
        match header.body {
            Body::CmdSubmit {
                transfer_buffer_length,
                number_of_packets,
                setup,
                ..
            } => {
                let length = transfer_buffer_length.max(0) as u32;
                let address = header.ep as u8 | if header.direction == proto::DIR_IN { 0x80 } else { 0 };
                let mut data = Vec::new();
                if header.direction == proto::DIR_OUT && length > 0 {
                    data = vec![0u8; length as usize];
                    reader.read_exact(&mut data).await?;
                }
                let kind = endpoint_type(&device, address);
                if kind == ep_type::ISO && number_of_packets > 0 {
                    // Consume the packet descriptors that follow, then refuse.
                    let mut descriptors = vec![0u8; number_of_packets as usize * 16];
                    reader.read_exact(&mut descriptors).await?;
                }
                ctx.in_flight.lock().unwrap().urbs.insert(header.seqnum, None);
                let ctx = ctx.clone();
                tokio::spawn(async move {
                    ctx.submit(header.seqnum, address, kind, setup, length, data).await;
                });
            }
            Body::CmdUnlink { unlink_seqnum } => {
                let pending = ctx.in_flight.lock().unwrap().urbs.remove(&unlink_seqnum);
                let status = match pending {
                    Some(id) => {
                        if let Some(id) = id {
                            ctx.device.cancel(id).await;
                        }
                        -errno::ECONNRESET
                    }
                    // Already completed: its RET_SUBMIT is on its way or sent.
                    None => 0,
                };
                debug!(seqnum = header.seqnum, unlink_seqnum, status, "unlink");
                let reply = Header::ret_unlink(header.seqnum, status).encode();
                proto::write_all(&mut *ctx.writer.lock().await, &[&reply]).await?;
            }
            _ => {
                return Ok(format!(
                    "unexpected USB/IP command {:#x} from the client",
                    header.command
                ));
            }
        }
    }
}

fn endpoint_type(device: &Device, address: u8) -> u8 {
    if address & 0x0f == 0 {
        return ep_type::CONTROL;
    }
    device
        .info()
        .endpoints
        .iter()
        .find(|e| e.address == address)
        .map(|e| e.kind)
        .unwrap_or(ep_type::BULK)
}

impl<S: AsyncRead + AsyncWrite + Send + 'static> Ctx<S> {
    async fn submit(self: Arc<Self>, seqnum: u32, address: u8, kind: u8, setup: [u8; 8], length: u32, data: Vec<u8>) {
        let input = address & 0x80 != 0;
        let outcome = match kind {
            ep_type::CONTROL => self.control(seqnum, setup, data).await,
            ep_type::BULK => self.bulk(seqnum, address, length, data).await,
            ep_type::INTERRUPT if input => {
                // Answered by the endpoint's receiver task, in order.
                self.queue_interrupt_in(seqnum, address, length).await;
                return;
            }
            ep_type::INTERRUPT => self.interrupt_out(seqnum, address, data).await,
            _ => Outcome::err(errno::EINVAL),
        };
        self.complete(seqnum, input, outcome).await;
    }

    /// Sends RET_SUBMIT unless the URB was unlinked meanwhile.
    async fn complete(&self, seqnum: u32, input: bool, outcome: Outcome) {
        if self.in_flight.lock().unwrap().urbs.remove(&seqnum).is_none() {
            return;
        }
        let actual = if input {
            outcome.data.len() as i32
        } else {
            outcome.out_len as i32
        };
        let header = Header::ret_submit(seqnum, outcome.status, actual).encode();
        let data: &[u8] = if input { &outcome.data } else { &[] };
        let mut writer = self.writer.lock().await;
        if let Err(err) = proto::write_all(&mut *writer, &[&header, data]).await {
            debug!(%err, "client gone while completing a URB");
        }
    }

    fn note_packet(&self, seqnum: u32, id: u64) -> bool {
        match self.in_flight.lock().unwrap().urbs.get_mut(&seqnum) {
            Some(slot) => {
                *slot = Some(id);
                true
            }
            None => false,
        }
    }

    async fn wait(&self, seqnum: u32, kind: u32, header: Vec<u8>, data: Vec<u8>) -> Result<RawPacket, Outcome> {
        let (id, rx) = self.device.submit(kind, header, data).await.map_err(redir_err)?;
        if !self.note_packet(seqnum, id) {
            // Unlinked before the packet went out.
            self.device.cancel(id).await;
            return Err(Outcome::err(errno::ECONNRESET));
        }
        rx.await.map_err(|_| Outcome::err(errno::ESHUTDOWN))
    }

    async fn control(&self, seqnum: u32, setup: [u8; 8], data: Vec<u8>) -> Outcome {
        let request_type = setup[0];
        let request = setup[1];
        let value = u16::from_le_bytes([setup[2], setup[3]]);
        let index = u16::from_le_bytes([setup[4], setup[5]]);
        let length = u16::from_le_bytes([setup[6], setup[7]]);
        let result = match (request_type, request) {
            (0x00, 0x05) => return Outcome::ok_out(0), // SET_ADDRESS
            (0x00, 0x09) => self
                .device
                .set_configuration(value as u8)
                .await
                .map(|_| Outcome::ok_out(0)),
            (0x80, 0x08) => self.device.get_configuration().await.map(|c| Outcome::ok_in(vec![c])),
            (0x01, 0x0b) => self
                .device
                .set_alt_setting(index as u8, value as u8)
                .await
                .map(|_| Outcome::ok_out(0)),
            (0x81, 0x0a) => self
                .device
                .get_alt_setting(index as u8)
                .await
                .map(|a| Outcome::ok_in(vec![a])),
            _ => {
                let input = request_type & 0x80 != 0;
                let header = ControlHeader {
                    endpoint: if input { 0x80 } else { 0x00 },
                    request,
                    request_type,
                    status: 0,
                    value,
                    index,
                    length: if input { length } else { data.len() as u16 },
                };
                let reply = match self
                    .wait(
                        seqnum,
                        ty::CONTROL_PACKET,
                        header.encode(),
                        if input { vec![] } else { data },
                    )
                    .await
                {
                    Ok(r) => r,
                    Err(outcome) => return outcome,
                };
                return match ControlHeader::parse(&reply.header) {
                    Ok(h) if h.status == 0 && input => Outcome::ok_in(reply.data),
                    Ok(h) if h.status == 0 => Outcome::ok_out(h.length as u32),
                    Ok(h) => Outcome::err(status_to_errno(Status::from(h.status))),
                    Err(_) => Outcome::err(errno::EPROTO),
                };
            }
        };
        result.unwrap_or_else(redir_err)
    }

    async fn bulk(&self, seqnum: u32, address: u8, length: u32, data: Vec<u8>) -> Outcome {
        let input = address & 0x80 != 0;
        let caps = self.device.caps();
        let len = if input { length } else { data.len() as u32 };
        if len as usize > caps.max_bulk_len() {
            return Outcome::err(errno::EINVAL);
        }
        let header = redir::BulkHeader {
            endpoint: address,
            status: 0,
            length: len,
            stream_id: 0,
        };
        let reply = match self
            .wait(
                seqnum,
                ty::BULK_PACKET,
                header.encode(&caps),
                if input { vec![] } else { data },
            )
            .await
        {
            Ok(r) => r,
            Err(outcome) => return outcome,
        };
        match redir::BulkHeader::parse(&reply.header) {
            Ok(h) if h.status == 0 && input => Outcome::ok_in(reply.data),
            Ok(h) if h.status == 0 => Outcome::ok_out(h.length),
            Ok(h) => Outcome::err(status_to_errno(Status::from(h.status))),
            Err(_) => Outcome::err(errno::EPROTO),
        }
    }

    async fn interrupt_out(&self, seqnum: u32, address: u8, data: Vec<u8>) -> Outcome {
        let mut header = vec![address, 0];
        header.extend((data.len() as u16).to_le_bytes());
        let reply = match self.wait(seqnum, ty::INTERRUPT_PACKET, header, data).await {
            Ok(r) => r,
            Err(outcome) => return outcome,
        };
        match reply.header.get(1).copied() {
            Some(0) => Outcome::ok_out(
                reply
                    .header
                    .get(2..4)
                    .map_or(0, |b| u16::from_le_bytes([b[0], b[1]]) as u32),
            ),
            Some(s) => Outcome::err(status_to_errno(Status::from(s))),
            None => Outcome::err(errno::EPROTO),
        }
    }

    async fn queue_interrupt_in(self: Arc<Self>, seqnum: u32, address: u8, length: u32) {
        let existing = self.interrupt_in.lock().unwrap().get(&address).cloned();
        let sender = match existing {
            Some(tx) => tx,
            None => match self.device.start_interrupt_receiving(address).await {
                Ok(packets) => {
                    let (tx, urbs) = mpsc::unbounded_channel();
                    self.interrupt_in.lock().unwrap().insert(address, tx.clone());
                    tokio::spawn(self.clone().interrupt_in_loop(urbs, packets));
                    tx
                }
                Err(err) => {
                    self.complete(seqnum, true, redir_err(err)).await;
                    return;
                }
            },
        };
        let _ = sender.send((seqnum, length));
    }

    /// Pairs URBs on one interrupt IN endpoint with the packets the host streams, oldest first.
    async fn interrupt_in_loop(
        self: Arc<Self>,
        mut urbs: mpsc::UnboundedReceiver<(u32, u32)>,
        mut packets: mpsc::UnboundedReceiver<RawPacket>,
    ) {
        let mut waiting: VecDeque<(u32, u32)> = VecDeque::new();
        let mut backlog: VecDeque<RawPacket> = VecDeque::new();
        loop {
            // Drop URBs the client unlinked.
            waiting.retain(|(seq, _)| self.in_flight.lock().unwrap().urbs.contains_key(seq));
            while let (Some(_), Some(_)) = (waiting.front(), backlog.front()) {
                let (seqnum, length) = waiting.pop_front().unwrap();
                let packet = backlog.pop_front().unwrap();
                let status = packet.header.get(1).copied().unwrap_or(0);
                let outcome = if status != 0 {
                    Outcome::err(status_to_errno(Status::from(status)))
                } else if packet.data.len() > length as usize {
                    let mut o = Outcome::ok_in(packet.data[..length as usize].to_vec());
                    o.status = -errno::EOVERFLOW;
                    o
                } else {
                    Outcome::ok_in(packet.data)
                };
                self.complete(seqnum, true, outcome).await;
            }
            tokio::select! {
                urb = urbs.recv() => match urb {
                    Some(urb) => waiting.push_back(urb),
                    None => return,
                },
                packet = packets.recv() => match packet {
                    Some(p) => {
                        if backlog.len() == INTERRUPT_BACKLOG {
                            backlog.pop_front();
                        }
                        backlog.push_back(p);
                    }
                    None => {
                        for (seqnum, _) in waiting.drain(..) {
                            self.complete(seqnum, true, Outcome::err(errno::ESHUTDOWN)).await;
                        }
                        return;
                    }
                },
            }
        }
    }
}
