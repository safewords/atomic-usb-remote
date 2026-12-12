//! usbredir wire format, as defined by `usbredirproto.h` (usbredir 0.7 protocol, shipped by
//! usbredir 0.15). Everything is little-endian and packed.
//!
//! A packet is a header (`type: u32`, `length: u32`, `id`) followed by `length` bytes: a
//! type-specific header and then data. `id` is a `u32` until both sides have said in their hello
//! that they support 64-bit ids; hellos themselves are therefore always sent with 32-bit ids.
//! Several type-specific headers grow when both sides advertise a capability, so parsing depends on
//! the negotiated [`Caps`].

use std::io;

use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

pub const VERSION_STRING: &str = concat!("atomic-usb-remote ", env!("CARGO_PKG_VERSION"));

/// Largest packet body accepted from the peer. usbredirparser itself caps bulk packets at 128 MiB;
/// a printer never sends anything close to that, so anything larger is a broken stream.
pub const MAX_PACKET_LEN: u32 = 16 * 1024 * 1024;

pub mod ty {
    pub const HELLO: u32 = 0;
    pub const DEVICE_CONNECT: u32 = 1;
    pub const DEVICE_DISCONNECT: u32 = 2;
    pub const RESET: u32 = 3;
    pub const INTERFACE_INFO: u32 = 4;
    pub const EP_INFO: u32 = 5;
    pub const SET_CONFIGURATION: u32 = 6;
    pub const GET_CONFIGURATION: u32 = 7;
    pub const CONFIGURATION_STATUS: u32 = 8;
    pub const SET_ALT_SETTING: u32 = 9;
    pub const GET_ALT_SETTING: u32 = 10;
    pub const ALT_SETTING_STATUS: u32 = 11;
    pub const ISO_STREAM_STATUS: u32 = 14;
    pub const START_INTERRUPT_RECEIVING: u32 = 15;
    pub const STOP_INTERRUPT_RECEIVING: u32 = 16;
    pub const INTERRUPT_RECEIVING_STATUS: u32 = 17;
    pub const BULK_STREAMS_STATUS: u32 = 20;
    pub const CANCEL_DATA_PACKET: u32 = 21;
    pub const FILTER_REJECT: u32 = 22;
    pub const FILTER_FILTER: u32 = 23;
    pub const DEVICE_DISCONNECT_ACK: u32 = 24;
    pub const BULK_RECEIVING_STATUS: u32 = 27;
    pub const CONTROL_PACKET: u32 = 100;
    pub const BULK_PACKET: u32 = 101;
    pub const ISO_PACKET: u32 = 102;
    pub const INTERRUPT_PACKET: u32 = 103;
    pub const BUFFERED_BULK_PACKET: u32 = 104;
}

/// Capability bit numbers (`usb_redir_cap_*`).
pub mod cap {
    pub const BULK_STREAMS: u32 = 0;
    pub const CONNECT_DEVICE_VERSION: u32 = 1;
    pub const FILTER: u32 = 2;
    pub const DEVICE_DISCONNECT_ACK: u32 = 3;
    pub const EP_INFO_MAX_PACKET_SIZE: u32 = 4;
    pub const IDS_64BITS: u32 = 5;
    pub const BULK_LENGTH_32BITS: u32 = 6;
    pub const BULK_RECEIVING: u32 = 7;
}

/// The capabilities this guest implementation advertises. Not filter (we never filter), bulk
/// streams (USB 3 streams; printers do not use them) or bulk receiving.
pub const OUR_CAPS: u32 = (1 << cap::CONNECT_DEVICE_VERSION)
    | (1 << cap::DEVICE_DISCONNECT_ACK)
    | (1 << cap::EP_INFO_MAX_PACKET_SIZE)
    | (1 << cap::IDS_64BITS)
    | (1 << cap::BULK_LENGTH_32BITS);

/// `usb_redir_success` and friends.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Status {
    Success,
    Cancelled,
    Inval,
    IoError,
    Stall,
    Timeout,
    Babble,
    Unknown(u8),
}

impl From<u8> for Status {
    fn from(v: u8) -> Self {
        match v {
            0 => Status::Success,
            1 => Status::Cancelled,
            2 => Status::Inval,
            3 => Status::IoError,
            4 => Status::Stall,
            5 => Status::Timeout,
            6 => Status::Babble,
            other => Status::Unknown(other),
        }
    }
}

impl std::fmt::Display for Status {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Status::Success => f.write_str("success"),
            Status::Cancelled => f.write_str("cancelled"),
            Status::Inval => f.write_str("invalid request"),
            Status::IoError => f.write_str("I/O error"),
            Status::Stall => f.write_str("stall"),
            Status::Timeout => f.write_str("timeout"),
            Status::Babble => f.write_str("babble"),
            Status::Unknown(v) => write!(f, "status {v}"),
        }
    }
}

/// Endpoint types (`usb_redir_type_*`), which match the USB specification's `bmAttributes`.
pub mod ep_type {
    pub const CONTROL: u8 = 0;
    pub const ISO: u8 = 1;
    pub const BULK: u8 = 2;
    pub const INTERRUPT: u8 = 3;
    pub const INVALID: u8 = 255;
}

/// What both sides agreed on in their hellos.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Caps {
    pub ours: u32,
    /// `None` until the peer's hello arrived.
    pub peer: Option<u32>,
}

impl Caps {
    pub fn both(&self, cap: u32) -> bool {
        self.ours & (1 << cap) != 0 && self.peer.is_some_and(|p| p & (1 << cap) != 0)
    }

    pub fn ids_64(&self) -> bool {
        self.both(cap::IDS_64BITS)
    }

    pub fn header_len(&self) -> usize {
        if self.ids_64() { 16 } else { 12 }
    }

    /// Length of the type-specific header of `kind`, where the packet has a fixed one. Hello and
    /// filter_filter carry variable data instead; unknown types return `None`.
    pub fn type_header_len(&self, kind: u32) -> Option<usize> {
        Some(match kind {
            ty::DEVICE_CONNECT => {
                if self.both(cap::CONNECT_DEVICE_VERSION) {
                    10
                } else {
                    8
                }
            }
            ty::DEVICE_DISCONNECT | ty::RESET | ty::GET_CONFIGURATION | ty::CANCEL_DATA_PACKET => 0,
            ty::FILTER_REJECT | ty::DEVICE_DISCONNECT_ACK => 0,
            ty::INTERFACE_INFO => 4 + 4 * 32,
            ty::EP_INFO => {
                let mut len = 3 * 32;
                if self.both(cap::EP_INFO_MAX_PACKET_SIZE) {
                    len += 2 * 32;
                }
                if self.both(cap::BULK_STREAMS) {
                    len += 4 * 32;
                }
                len
            }
            ty::SET_CONFIGURATION | ty::GET_ALT_SETTING => 1,
            ty::START_INTERRUPT_RECEIVING | ty::STOP_INTERRUPT_RECEIVING => 1,
            ty::CONFIGURATION_STATUS | ty::SET_ALT_SETTING => 2,
            ty::ALT_SETTING_STATUS => 3,
            ty::ISO_STREAM_STATUS | ty::INTERRUPT_RECEIVING_STATUS => 2,
            ty::BULK_STREAMS_STATUS => 9,
            ty::BULK_RECEIVING_STATUS => 6,
            ty::CONTROL_PACKET => 10,
            ty::BULK_PACKET => {
                if self.both(cap::BULK_LENGTH_32BITS) {
                    10
                } else {
                    8
                }
            }
            ty::ISO_PACKET | ty::INTERRUPT_PACKET => 4,
            ty::BUFFERED_BULK_PACKET => 10,
            _ => return None,
        })
    }

    /// Largest bulk transfer one packet can describe.
    pub fn max_bulk_len(&self) -> usize {
        if self.both(cap::BULK_LENGTH_32BITS) {
            u32::MAX as usize
        } else {
            u16::MAX as usize
        }
    }
}

/// One packet as read from or written to the wire: the type-specific header is kept separate from
/// the data that follows it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RawPacket {
    pub kind: u32,
    pub id: u64,
    pub header: Vec<u8>,
    pub data: Vec<u8>,
}

impl RawPacket {
    pub fn new(kind: u32, id: u64, header: Vec<u8>, data: Vec<u8>) -> Self {
        Self { kind, id, header, data }
    }

    pub fn encode(&self, caps: &Caps) -> Vec<u8> {
        let length = (self.header.len() + self.data.len()) as u32;
        let mut out = Vec::with_capacity(caps.header_len() + length as usize);
        out.extend_from_slice(&self.kind.to_le_bytes());
        out.extend_from_slice(&length.to_le_bytes());
        if caps.ids_64() {
            out.extend_from_slice(&self.id.to_le_bytes());
        } else {
            out.extend_from_slice(&(self.id as u32).to_le_bytes());
        }
        out.extend_from_slice(&self.header);
        out.extend_from_slice(&self.data);
        out
    }
}

pub async fn write_packet<W: AsyncWrite + Unpin>(w: &mut W, caps: &Caps, packet: &RawPacket) -> io::Result<()> {
    w.write_all(&packet.encode(caps)).await?;
    w.flush().await
}

pub async fn read_packet<R: AsyncRead + Unpin>(r: &mut R, caps: &Caps) -> io::Result<RawPacket> {
    let mut head = [0u8; 16];
    let head = &mut head[..caps.header_len()];
    r.read_exact(head).await?;
    let kind = u32::from_le_bytes(head[0..4].try_into().unwrap());
    let length = u32::from_le_bytes(head[4..8].try_into().unwrap());
    let id = if caps.ids_64() {
        u64::from_le_bytes(head[8..16].try_into().unwrap())
    } else {
        u32::from_le_bytes(head[8..12].try_into().unwrap()) as u64
    };
    if length > MAX_PACKET_LEN {
        return Err(invalid(format!("packet type {kind} claims {length} bytes")));
    }
    let mut body = vec![0u8; length as usize];
    r.read_exact(&mut body).await?;
    let split = match kind {
        ty::HELLO => body.len(),
        ty::FILTER_FILTER => 0,
        other => caps.type_header_len(other).unwrap_or(0).min(body.len()),
    };
    if let Some(expected) = caps.type_header_len(kind)
        && body.len() < expected
    {
        return Err(invalid(format!(
            "packet type {kind} has {} bytes, its header alone is {expected}",
            body.len()
        )));
    }
    let data = body.split_off(split);
    Ok(RawPacket {
        kind,
        id,
        header: body,
        data,
    })
}

pub fn invalid(msg: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, msg.into())
}

pub fn hello(caps: u32) -> RawPacket {
    let mut header = vec![0u8; 64];
    let version = VERSION_STRING.as_bytes();
    header[..version.len().min(63)].copy_from_slice(&version[..version.len().min(63)]);
    header.extend_from_slice(&caps.to_le_bytes());
    RawPacket::new(ty::HELLO, 0, header, Vec::new())
}

/// Parses a hello body into (version, first capability word).
pub fn parse_hello(packet: &RawPacket) -> io::Result<(String, u32)> {
    let body = &packet.header;
    if body.len() < 64 {
        return Err(invalid("hello shorter than its version string"));
    }
    let end = body[..64].iter().position(|b| *b == 0).unwrap_or(64);
    let version = String::from_utf8_lossy(&body[..end]).into_owned();
    let caps = body
        .get(64..68)
        .map(|b| u32::from_le_bytes(b.try_into().unwrap()))
        .unwrap_or(0);
    Ok((version, caps))
}

/// `usb_redir_device_connect_header`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DeviceConnect {
    pub speed: u8,
    pub device_class: u8,
    pub device_subclass: u8,
    pub device_protocol: u8,
    pub vendor_id: u16,
    pub product_id: u16,
    pub device_version_bcd: Option<u16>,
}

impl DeviceConnect {
    pub fn parse(h: &[u8]) -> io::Result<Self> {
        if h.len() < 8 {
            return Err(invalid("short device_connect"));
        }
        Ok(Self {
            speed: h[0],
            device_class: h[1],
            device_subclass: h[2],
            device_protocol: h[3],
            vendor_id: u16::from_le_bytes([h[4], h[5]]),
            product_id: u16::from_le_bytes([h[6], h[7]]),
            device_version_bcd: (h.len() >= 10).then(|| u16::from_le_bytes([h[8], h[9]])),
        })
    }

    pub fn encode(&self, caps: &Caps) -> Vec<u8> {
        let mut h = vec![
            self.speed,
            self.device_class,
            self.device_subclass,
            self.device_protocol,
        ];
        h.extend_from_slice(&self.vendor_id.to_le_bytes());
        h.extend_from_slice(&self.product_id.to_le_bytes());
        if caps.both(cap::CONNECT_DEVICE_VERSION) {
            h.extend_from_slice(&self.device_version_bcd.unwrap_or(0).to_le_bytes());
        }
        h
    }
}

/// One interface of the device's current configuration and alternate settings
/// (`usb_redir_interface_info_header`, unpacked).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct InterfaceInfo {
    pub interface: u8,
    pub class: u8,
    pub subclass: u8,
    pub protocol: u8,
}

pub fn parse_interface_info(h: &[u8]) -> io::Result<Vec<InterfaceInfo>> {
    if h.len() < 132 {
        return Err(invalid("short interface_info"));
    }
    let count = u32::from_le_bytes(h[0..4].try_into().unwrap()).min(32) as usize;
    Ok((0..count)
        .map(|i| InterfaceInfo {
            interface: h[4 + i],
            class: h[36 + i],
            subclass: h[68 + i],
            protocol: h[100 + i],
        })
        .collect())
}

pub fn encode_interface_info(interfaces: &[InterfaceInfo]) -> Vec<u8> {
    let mut h = vec![0u8; 132];
    h[0..4].copy_from_slice(&(interfaces.len() as u32).to_le_bytes());
    for (i, iface) in interfaces.iter().take(32).enumerate() {
        h[4 + i] = iface.interface;
        h[36 + i] = iface.class;
        h[68 + i] = iface.subclass;
        h[100 + i] = iface.protocol;
    }
    h
}

/// One endpoint, indexed in `usb_redir_ep_info_header` by `((address & 0x80) >> 3) | (address & 0x0f)`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct EndpointInfo {
    pub address: u8,
    pub kind: u8,
    pub interval: u8,
    pub interface: u8,
    pub max_packet_size: Option<u16>,
}

pub fn ep_index(address: u8) -> usize {
    (((address & 0x80) >> 3) | (address & 0x0f)) as usize
}

pub fn ep_address(index: usize) -> u8 {
    (((index & 0x10) << 3) | (index & 0x0f)) as u8
}

/// Endpoints whose type is not `invalid`.
pub fn parse_ep_info(h: &[u8]) -> io::Result<Vec<EndpointInfo>> {
    if h.len() < 96 {
        return Err(invalid("short ep_info"));
    }
    Ok((0..32)
        .filter(|i| h[*i] != ep_type::INVALID)
        .map(|i| EndpointInfo {
            address: ep_address(i),
            kind: h[i],
            interval: h[32 + i],
            interface: h[64 + i],
            max_packet_size: (h.len() >= 160).then(|| u16::from_le_bytes([h[96 + 2 * i], h[97 + 2 * i]])),
        })
        .collect())
}

pub fn encode_ep_info(endpoints: &[EndpointInfo], caps: &Caps) -> Vec<u8> {
    let len = caps.type_header_len(ty::EP_INFO).expect("fixed");
    let mut h = vec![0u8; len];
    h[..32].fill(ep_type::INVALID);
    for ep in endpoints {
        let i = ep_index(ep.address);
        h[i] = ep.kind;
        h[32 + i] = ep.interval;
        h[64 + i] = ep.interface;
        if len >= 160 {
            h[96 + 2 * i..98 + 2 * i].copy_from_slice(&ep.max_packet_size.unwrap_or(0).to_le_bytes());
        }
    }
    h
}

/// `usb_redir_control_packet_header`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ControlHeader {
    pub endpoint: u8,
    pub request: u8,
    pub request_type: u8,
    pub status: u8,
    pub value: u16,
    pub index: u16,
    pub length: u16,
}

impl ControlHeader {
    pub fn encode(&self) -> Vec<u8> {
        let mut h = vec![self.endpoint, self.request, self.request_type, self.status];
        h.extend_from_slice(&self.value.to_le_bytes());
        h.extend_from_slice(&self.index.to_le_bytes());
        h.extend_from_slice(&self.length.to_le_bytes());
        h
    }

    pub fn parse(h: &[u8]) -> io::Result<Self> {
        if h.len() < 10 {
            return Err(invalid("short control packet"));
        }
        Ok(Self {
            endpoint: h[0],
            request: h[1],
            request_type: h[2],
            status: h[3],
            value: u16::from_le_bytes([h[4], h[5]]),
            index: u16::from_le_bytes([h[6], h[7]]),
            length: u16::from_le_bytes([h[8], h[9]]),
        })
    }
}

/// `usb_redir_bulk_packet_header`; `length` combines `length` and `length_high`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BulkHeader {
    pub endpoint: u8,
    pub status: u8,
    pub length: u32,
    pub stream_id: u32,
}

impl BulkHeader {
    pub fn encode(&self, caps: &Caps) -> Vec<u8> {
        let mut h = vec![self.endpoint, self.status];
        h.extend_from_slice(&(self.length as u16).to_le_bytes());
        h.extend_from_slice(&self.stream_id.to_le_bytes());
        if caps.both(cap::BULK_LENGTH_32BITS) {
            h.extend_from_slice(&((self.length >> 16) as u16).to_le_bytes());
        }
        h
    }

    pub fn parse(h: &[u8]) -> io::Result<Self> {
        if h.len() < 8 {
            return Err(invalid("short bulk packet"));
        }
        let low = u16::from_le_bytes([h[2], h[3]]) as u32;
        let high = if h.len() >= 10 {
            u16::from_le_bytes([h[8], h[9]]) as u32
        } else {
            0
        };
        Ok(Self {
            endpoint: h[0],
            status: h[1],
            length: low | (high << 16),
            stream_id: u32::from_le_bytes(h[4..8].try_into().unwrap()),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn negotiated(peer: u32) -> Caps {
        Caps {
            ours: OUR_CAPS,
            peer: Some(peer),
        }
    }

    #[test]
    fn hello_is_sent_with_32_bit_ids_and_one_caps_word() {
        let caps = Caps {
            ours: OUR_CAPS,
            peer: None,
        };
        let bytes = hello(OUR_CAPS).encode(&caps);
        // type 0, length 64 + 4, id (u32) 0
        assert_eq!(&bytes[..12], &[0, 0, 0, 0, 68, 0, 0, 0, 0, 0, 0, 0]);
        assert_eq!(bytes.len(), 12 + 68);
        assert!(bytes[12..].starts_with(b"atomic-usb-remote "));
        assert_eq!(
            u32::from_le_bytes(bytes[76..80].try_into().unwrap()),
            0b0111_1010,
            "connect_device_version, disconnect_ack, ep_info_max_packet_size, 64-bit ids, 32-bit bulk length"
        );
    }

    #[test]
    fn ids_widen_only_when_both_sides_agree() {
        assert_eq!(negotiated(1 << cap::IDS_64BITS).header_len(), 16);
        assert_eq!(negotiated(0).header_len(), 12);
        let ours_only = Caps {
            ours: 0,
            peer: Some(u32::MAX),
        };
        assert_eq!(ours_only.header_len(), 12);
    }

    #[test]
    fn control_packet_layout_matches_usbredirproto_h() {
        let caps = negotiated(u32::MAX);
        // GET_DESCRIPTOR(device), 18 bytes, as a guest sends it: header only, no data.
        let header = ControlHeader {
            endpoint: 0x80,
            request: 6,
            request_type: 0x80,
            status: 0,
            value: 0x0100,
            index: 0,
            length: 18,
        };
        let bytes = RawPacket::new(ty::CONTROL_PACKET, 7, header.encode(), vec![]).encode(&caps);
        assert_eq!(
            bytes,
            vec![
                100, 0, 0, 0, // type
                10, 0, 0, 0, // length: header only
                7, 0, 0, 0, 0, 0, 0, 0, // 64-bit id
                0x80, 6, 0x80, 0, // endpoint, request, requesttype, status
                0x00, 0x01, // value
                0, 0, // index
                18, 0, // length
            ]
        );
    }

    #[test]
    fn bulk_header_carries_length_high_only_when_negotiated() {
        let wide = negotiated(u32::MAX);
        let narrow = negotiated(1 << cap::IDS_64BITS);
        let h = BulkHeader {
            endpoint: 0x01,
            status: 0,
            length: 0x0001_0002,
            stream_id: 0,
        };
        assert_eq!(h.encode(&wide), vec![1, 0, 2, 0, 0, 0, 0, 0, 1, 0]);
        assert_eq!(h.encode(&narrow), vec![1, 0, 2, 0, 0, 0, 0, 0]);
        assert_eq!(BulkHeader::parse(&h.encode(&wide)).unwrap().length, 0x0001_0002);
        assert_eq!(wide.type_header_len(ty::BULK_PACKET), Some(10));
        assert_eq!(narrow.type_header_len(ty::BULK_PACKET), Some(8));
    }

    #[test]
    fn ep_info_indexes_in_endpoints_at_16_and_up() {
        assert_eq!(ep_index(0x81), 17);
        assert_eq!(ep_index(0x02), 2);
        assert_eq!(ep_address(17), 0x81);
        let caps = negotiated(!(1 << cap::BULK_STREAMS));
        let eps = vec![
            EndpointInfo {
                address: 0x01,
                kind: ep_type::BULK,
                interval: 0,
                interface: 0,
                max_packet_size: Some(512),
            },
            EndpointInfo {
                address: 0x82,
                kind: ep_type::BULK,
                interval: 0,
                interface: 0,
                max_packet_size: Some(512),
            },
        ];
        let h = encode_ep_info(&eps, &caps);
        assert_eq!(h.len(), 160);
        let mut parsed = parse_ep_info(&h).unwrap();
        parsed.sort_by_key(|e| e.address);
        assert_eq!(parsed, eps);
    }

    #[tokio::test]
    async fn packets_round_trip_through_the_reader() {
        let caps = negotiated(u32::MAX);
        let packet = RawPacket::new(
            ty::BULK_PACKET,
            1 << 40,
            BulkHeader {
                endpoint: 1,
                status: 0,
                length: 3,
                stream_id: 0,
            }
            .encode(&caps),
            b"abc".to_vec(),
        );
        let bytes = packet.encode(&caps);
        let read = read_packet(&mut bytes.as_slice(), &caps).await.unwrap();
        assert_eq!(read, packet);
    }
}
