//! A usbredir guest: drives one USB device that a usbredir host (`usbredirect`, here behind
//! atomic-usb's exporter) has opened.
//!
//! [`Device::connect`] exchanges hellos and waits for the host to describe the device. Requests
//! then run concurrently: each carries an id, and a reader task hands every reply to whoever is
//! waiting for that id.

use std::collections::HashMap;
use std::io;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use tokio::io::{AsyncRead, AsyncWrite, ReadHalf};
use tokio::sync::{mpsc, oneshot, watch};
use tracing::{debug, warn};

use crate::proto::{
    self, BulkHeader, Caps, ControlHeader, DeviceConnect, EndpointInfo, InterfaceInfo, RawPacket, Status, ty,
};

const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(15);

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("usbredir stream: {0}")]
    Io(#[from] io::Error),
    #[error("the device was disconnected")]
    Disconnected,
    #[error("the host did not describe the device within {0:?}")]
    HandshakeTimeout(Duration),
    #[error("transfer failed: {0}")]
    Transfer(Status),
    #[error("request timed out after {0:?}")]
    Timeout(Duration),
}

impl Error {
    pub fn is_stall(&self) -> bool {
        matches!(self, Error::Transfer(Status::Stall))
    }
}

pub type Result<T> = std::result::Result<T, Error>;

/// What the host told us about the device.
#[derive(Clone, Debug, Default)]
pub struct DeviceInfo {
    pub host_version: String,
    pub connect: Option<DeviceConnect>,
    pub interfaces: Vec<InterfaceInfo>,
    pub endpoints: Vec<EndpointInfo>,
}

pub trait Stream: AsyncRead + AsyncWrite + Send + 'static {}
impl<T: AsyncRead + AsyncWrite + Send + 'static> Stream for T {}

type Writer = Box<dyn AsyncWrite + Send + Unpin>;

struct Shared {
    caps: Caps,
    writer: tokio::sync::Mutex<Writer>,
    pending: Mutex<HashMap<u64, oneshot::Sender<RawPacket>>>,
    next_id: AtomicU64,
    info: watch::Sender<DeviceInfo>,
    /// Becomes `true` once the stream ended or the device went away.
    gone: watch::Sender<bool>,
    /// Interrupt IN data, per endpoint, once receiving was started on it.
    interrupt_in: Mutex<HashMap<u8, mpsc::UnboundedSender<RawPacket>>>,
}

/// One redirected device. Cheap to clone; the connection closes when the last clone is dropped.
#[derive(Clone)]
pub struct Device {
    shared: Arc<Shared>,
    _reader: Arc<ReaderGuard>,
}

struct ReaderGuard(tokio::task::JoinHandle<()>);

impl Drop for ReaderGuard {
    fn drop(&mut self) {
        self.0.abort();
    }
}

impl Device {
    /// Exchanges hellos with the host and waits until it has sent the device's description.
    pub async fn connect<S: Stream>(stream: S) -> Result<Self> {
        let (mut reader, mut writer) = tokio::io::split(stream);
        let mut caps = Caps {
            ours: proto::OUR_CAPS,
            peer: None,
        };
        proto::write_packet(&mut writer, &caps, &proto::hello(proto::OUR_CAPS)).await?;

        let handshake = async {
            let mut info = DeviceInfo::default();
            loop {
                let packet = proto::read_packet(&mut reader, &caps).await?;
                match packet.kind {
                    ty::HELLO => {
                        let (version, peer) = proto::parse_hello(&packet)?;
                        debug!(%version, caps = format!("{peer:#x}"), "usbredir host hello");
                        info.host_version = version;
                        caps.peer = Some(peer);
                    }
                    _ if caps.peer.is_none() => {
                        return Err(Error::Io(proto::invalid(format!(
                            "packet type {} before the host's hello",
                            packet.kind
                        ))));
                    }
                    ty::INTERFACE_INFO => info.interfaces = proto::parse_interface_info(&packet.header)?,
                    ty::EP_INFO => info.endpoints = proto::parse_ep_info(&packet.header)?,
                    ty::DEVICE_CONNECT => info.connect = Some(DeviceConnect::parse(&packet.header)?),
                    ty::DEVICE_DISCONNECT => return Err(Error::Disconnected),
                    other => debug!(kind = other, "ignoring packet during handshake"),
                }
                // usbredirhost sends interface and endpoint info before device_connect, but nothing
                // in the protocol requires that order.
                if info.connect.is_some() && !info.interfaces.is_empty() {
                    return Ok::<_, Error>(info);
                }
            }
        };
        let info = tokio::time::timeout(HANDSHAKE_TIMEOUT, handshake)
            .await
            .map_err(|_| Error::HandshakeTimeout(HANDSHAKE_TIMEOUT))??;

        let shared = Arc::new(Shared {
            caps,
            writer: tokio::sync::Mutex::new(Box::new(writer)),
            pending: Mutex::new(HashMap::new()),
            next_id: AtomicU64::new(1),
            info: watch::Sender::new(info),
            gone: watch::Sender::new(false),
            interrupt_in: Mutex::new(HashMap::new()),
        });
        let reader_task = tokio::spawn(read_loop(reader, shared.clone()));
        Ok(Self {
            shared,
            _reader: Arc::new(ReaderGuard(reader_task)),
        })
    }

    pub fn info(&self) -> DeviceInfo {
        self.shared.info.borrow().clone()
    }

    pub fn caps(&self) -> Caps {
        self.shared.caps
    }

    pub fn is_gone(&self) -> bool {
        *self.shared.gone.borrow()
    }

    /// Resolves once the stream ends or the device is unplugged.
    pub async fn gone(&self) {
        let mut rx = self.shared.gone.subscribe();
        let _ = rx.wait_for(|gone| *gone).await;
    }

    async fn send(&self, packet: RawPacket) -> Result<()> {
        if self.is_gone() {
            return Err(Error::Disconnected);
        }
        let mut writer = self.shared.writer.lock().await;
        proto::write_packet(&mut *writer, &self.shared.caps, &packet)
            .await
            .map_err(Error::Io)
    }

    /// Sends a request without waiting: the receiver gets the packet the host answers it with,
    /// and the id can be passed to [`Device::cancel`]. For callers that translate another
    /// protocol packet by packet (the USB/IP bridge).
    pub async fn submit(
        &self,
        kind: u32,
        header: Vec<u8>,
        data: Vec<u8>,
    ) -> Result<(u64, oneshot::Receiver<RawPacket>)> {
        let id = self.shared.next_id.fetch_add(1, Ordering::Relaxed);
        let (tx, rx) = oneshot::channel();
        self.shared.pending.lock().unwrap().insert(id, tx);
        if let Err(err) = self.send(RawPacket::new(kind, id, header, data)).await {
            self.shared.pending.lock().unwrap().remove(&id);
            return Err(err);
        }
        Ok((id, rx))
    }

    /// Starts interrupt receiving on an IN endpoint: from then on the host sends whatever the
    /// device produces, unasked, and it arrives on the returned channel (usbredir has no
    /// request-response interrupt IN).
    pub async fn start_interrupt_receiving(&self, endpoint: u8) -> Result<mpsc::UnboundedReceiver<RawPacket>> {
        let endpoint = endpoint | 0x80;
        let (tx, rx) = mpsc::unbounded_channel();
        self.shared.interrupt_in.lock().unwrap().insert(endpoint, tx);
        let reply = self
            .request(
                ty::START_INTERRUPT_RECEIVING,
                vec![endpoint],
                vec![],
                Some(Duration::from_secs(10)),
            )
            .await?;
        check(*reply.header.first().unwrap_or(&255))?;
        Ok(rx)
    }

    /// GET_CONFIGURATION, which usbredir carries as its own packet rather than a control transfer.
    pub async fn get_configuration(&self) -> Result<u8> {
        let reply = self
            .request(ty::GET_CONFIGURATION, vec![], vec![], Some(Duration::from_secs(10)))
            .await?;
        check(*reply.header.first().unwrap_or(&255))?;
        Ok(*reply.header.get(1).unwrap_or(&0))
    }

    /// GET_INTERFACE, likewise.
    pub async fn get_alt_setting(&self, interface: u8) -> Result<u8> {
        let reply = self
            .request(
                ty::GET_ALT_SETTING,
                vec![interface],
                vec![],
                Some(Duration::from_secs(10)),
            )
            .await?;
        check(*reply.header.first().unwrap_or(&255))?;
        Ok(*reply.header.get(2).unwrap_or(&0))
    }

    /// Sends a request and waits for the packet the host answers it with.
    async fn request(&self, kind: u32, header: Vec<u8>, data: Vec<u8>, limit: Option<Duration>) -> Result<RawPacket> {
        let id = self.shared.next_id.fetch_add(1, Ordering::Relaxed);
        let (tx, rx) = oneshot::channel();
        self.shared.pending.lock().unwrap().insert(id, tx);
        if let Err(err) = self.send(RawPacket::new(kind, id, header, data)).await {
            self.shared.pending.lock().unwrap().remove(&id);
            return Err(err);
        }
        // Dropping this future before the reply (a caller that gave up) cancels on the host.
        let mut guard = CancelOnDrop {
            shared: Some(self.shared.clone()),
            id,
        };
        let reply = match limit {
            None => rx.await,
            Some(limit) => match tokio::time::timeout(limit, rx).await {
                Ok(reply) => reply,
                Err(_) => {
                    guard.shared = None;
                    self.cancel(id).await;
                    return Err(Error::Timeout(limit));
                }
            },
        };
        guard.shared = None;
        reply.map_err(|_| Error::Disconnected)
    }

    /// A control transfer on endpoint 0 given as its SETUP packet, the way a host controller
    /// sees it. The standard requests that change device state go through usbredir's own packets
    /// (as QEMU does), because the host must know about them; SET_ADDRESS is answered here, since
    /// the device already has an address on the far side. Returns the IN data (empty for OUT).
    pub async fn standard_control(&self, setup: [u8; 8], data: Vec<u8>, limit: Duration) -> Result<Vec<u8>> {
        let request_type = setup[0];
        let request = setup[1];
        let value = u16::from_le_bytes([setup[2], setup[3]]);
        let index = u16::from_le_bytes([setup[4], setup[5]]);
        let length = u16::from_le_bytes([setup[6], setup[7]]);
        match (request_type, request) {
            (0x00, 0x05) => Ok(Vec::new()),
            (0x00, 0x09) => self.set_configuration(value as u8).await.map(|_| Vec::new()),
            (0x80, 0x08) => self.get_configuration().await.map(|c| vec![c]),
            (0x01, 0x0b) => self.set_alt_setting(index as u8, value as u8).await.map(|_| Vec::new()),
            (0x81, 0x0a) => self.get_alt_setting(index as u8).await.map(|a| vec![a]),
            _ => {
                let mut reply = self
                    .control(request_type, request, value, index, length, data, limit)
                    .await?;
                reply.truncate(length as usize);
                Ok(reply)
            }
        }
    }

    /// Writes one interrupt OUT transfer; returns how many bytes the device took.
    pub async fn interrupt_out(&self, endpoint: u8, data: Vec<u8>, limit: Option<Duration>) -> Result<u32> {
        let mut header = vec![endpoint & 0x7f, 0];
        header.extend((data.len() as u16).to_le_bytes());
        let reply = self.request(ty::INTERRUPT_PACKET, header, data, limit).await?;
        check(*reply.header.get(1).unwrap_or(&255))?;
        Ok(reply
            .header
            .get(2..4)
            .map_or(0, |b| u16::from_le_bytes([b[0], b[1]]) as u32))
    }

    /// Asks the host to cancel an outstanding data packet. The host still answers the packet
    /// (with status `cancelled`), which the reader drops because nobody waits for it any more.
    pub async fn cancel(&self, id: u64) {
        self.shared.pending.lock().unwrap().remove(&id);
        let _ = self
            .send(RawPacket::new(ty::CANCEL_DATA_PACKET, id, vec![], vec![]))
            .await;
    }

    /// A control transfer. For IN transfers (`request_type & 0x80`) `data` must be empty and
    /// `length` says how much to read; the returned bytes are what the device sent. For OUT
    /// transfers `data` is sent and nothing is returned.
    #[allow(clippy::too_many_arguments, reason = "mirrors a USB SETUP packet field for field")]
    pub async fn control(
        &self,
        request_type: u8,
        request: u8,
        value: u16,
        index: u16,
        length: u16,
        data: Vec<u8>,
        limit: Duration,
    ) -> Result<Vec<u8>> {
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
        let reply = self
            .request(
                ty::CONTROL_PACKET,
                header.encode(),
                if input { vec![] } else { data },
                Some(limit),
            )
            .await?;
        let reply_header = ControlHeader::parse(&reply.header)?;
        check(reply_header.status)?;
        Ok(reply.data)
    }

    /// Writes one bulk OUT transfer; returns how many bytes the device took.
    pub async fn bulk_out(&self, endpoint: u8, data: Vec<u8>, limit: Option<Duration>) -> Result<u32> {
        let header = BulkHeader {
            endpoint: endpoint & 0x7f,
            status: 0,
            length: data.len() as u32,
            stream_id: 0,
        };
        let reply = self
            .request(ty::BULK_PACKET, header.encode(&self.shared.caps), data, limit)
            .await?;
        let reply_header = BulkHeader::parse(&reply.header)?;
        check(reply_header.status)?;
        Ok(reply_header.length)
    }

    /// Reads up to `length` bytes from a bulk IN endpoint.
    pub async fn bulk_in(&self, endpoint: u8, length: u32, limit: Option<Duration>) -> Result<Vec<u8>> {
        let header = BulkHeader {
            endpoint: endpoint | 0x80,
            status: 0,
            length,
            stream_id: 0,
        };
        let reply = self
            .request(ty::BULK_PACKET, header.encode(&self.shared.caps), vec![], limit)
            .await?;
        check(BulkHeader::parse(&reply.header)?.status)?;
        Ok(reply.data)
    }

    pub async fn set_configuration(&self, configuration: u8) -> Result<()> {
        let reply = self
            .request(
                ty::SET_CONFIGURATION,
                vec![configuration],
                vec![],
                Some(Duration::from_secs(10)),
            )
            .await?;
        check(*reply.header.first().unwrap_or(&255))
    }

    /// Selects an alternate setting. The host answers with alt_setting_status and then sends
    /// fresh interface and endpoint info, which [`Device::info`] reflects.
    pub async fn set_alt_setting(&self, interface: u8, alt: u8) -> Result<()> {
        let reply = self
            .request(
                ty::SET_ALT_SETTING,
                vec![interface, alt],
                vec![],
                Some(Duration::from_secs(10)),
            )
            .await?;
        check(*reply.header.first().unwrap_or(&255))
    }

    /// Waits until the host's endpoint info satisfies `pred` (it is re-sent after an alt-setting
    /// change), or `limit` passes.
    pub async fn wait_for_info(&self, limit: Duration, pred: impl Fn(&DeviceInfo) -> bool) -> bool {
        let mut rx = self.shared.info.subscribe();
        tokio::time::timeout(limit, rx.wait_for(|info| pred(info)))
            .await
            .is_ok_and(|r| r.is_ok())
    }
}

struct CancelOnDrop {
    shared: Option<Arc<Shared>>,
    id: u64,
}

impl Drop for CancelOnDrop {
    fn drop(&mut self) {
        let Some(shared) = self.shared.take() else { return };
        if shared.pending.lock().unwrap().remove(&self.id).is_none() {
            return;
        }
        let id = self.id;
        if let Ok(runtime) = tokio::runtime::Handle::try_current() {
            runtime.spawn(async move {
                let mut writer = shared.writer.lock().await;
                let cancel = RawPacket::new(ty::CANCEL_DATA_PACKET, id, vec![], vec![]);
                let _ = proto::write_packet(&mut *writer, &shared.caps, &cancel).await;
            });
        }
    }
}

fn check(status: u8) -> Result<()> {
    match Status::from(status) {
        Status::Success => Ok(()),
        other => Err(Error::Transfer(other)),
    }
}

async fn read_loop<S: Stream>(mut reader: ReadHalf<S>, shared: Arc<Shared>) {
    let outcome = loop {
        let packet = match proto::read_packet(&mut reader, &shared.caps).await {
            Ok(packet) => packet,
            Err(err) => break format!("stream ended: {err}"),
        };
        if packet.kind == ty::INTERRUPT_PACKET && packet.header.first().is_some_and(|ep| ep & 0x80 != 0) {
            let endpoint = packet.header[0];
            let queue = shared.interrupt_in.lock().unwrap().get(&endpoint).cloned();
            match queue {
                Some(tx) => {
                    let _ = tx.send(packet);
                }
                None => debug!(endpoint, "interrupt data for an endpoint nobody receives on"),
            }
            continue;
        }
        match packet.kind {
            ty::CONTROL_PACKET
            | ty::BULK_PACKET
            | ty::INTERRUPT_PACKET
            | ty::ISO_PACKET
            | ty::BUFFERED_BULK_PACKET
            | ty::CONFIGURATION_STATUS
            | ty::ALT_SETTING_STATUS
            | ty::INTERRUPT_RECEIVING_STATUS
            | ty::BULK_RECEIVING_STATUS
            | ty::ISO_STREAM_STATUS
            | ty::BULK_STREAMS_STATUS => {
                let waiter = shared.pending.lock().unwrap().remove(&packet.id);
                match waiter {
                    Some(tx) => {
                        let _ = tx.send(packet);
                    }
                    None => debug!(kind = packet.kind, id = packet.id, "reply nobody waits for"),
                }
            }
            ty::INTERFACE_INFO => match proto::parse_interface_info(&packet.header) {
                Ok(interfaces) => shared.info.send_modify(|i| i.interfaces = interfaces),
                Err(err) => warn!(%err, "bad interface_info"),
            },
            ty::EP_INFO => match proto::parse_ep_info(&packet.header) {
                Ok(endpoints) => shared.info.send_modify(|i| i.endpoints = endpoints),
                Err(err) => warn!(%err, "bad ep_info"),
            },
            ty::DEVICE_CONNECT => {
                if let Ok(connect) = DeviceConnect::parse(&packet.header) {
                    shared.info.send_modify(|i| i.connect = Some(connect));
                }
            }
            ty::DEVICE_DISCONNECT => {
                if shared.caps.both(proto::cap::DEVICE_DISCONNECT_ACK) {
                    let mut writer = shared.writer.lock().await;
                    let ack = RawPacket::new(ty::DEVICE_DISCONNECT_ACK, 0, vec![], vec![]);
                    let _ = proto::write_packet(&mut *writer, &shared.caps, &ack).await;
                }
                break "device disconnected".to_string();
            }
            other => debug!(kind = other, "ignoring packet"),
        }
    };
    debug!(%outcome, "usbredir reader finished");
    shared.gone.send_replace(true);
    // Dropping the senders fails every outstanding request with `Disconnected`.
    shared.pending.lock().unwrap().clear();
    shared.interrupt_in.lock().unwrap().clear();
}
