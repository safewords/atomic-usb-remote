//! USB/IP wire format, protocol version 1.1.1 (Linux `Documentation/usb/usbip_protocol.rst`).
//! Everything is big-endian.
//!
//! A connection starts with operations (`OP_REQ_DEVLIST`, `OP_REQ_IMPORT`); after a successful
//! import the same connection carries URBs: `USBIP_CMD_SUBMIT` / `USBIP_RET_SUBMIT` and
//! `USBIP_CMD_UNLINK` / `USBIP_RET_UNLINK`, each with a 48-byte header.

use std::io;

use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

pub const VERSION: u16 = 0x0111;

pub const OP_REQ_DEVLIST: u16 = 0x8005;
pub const OP_REP_DEVLIST: u16 = 0x0005;
pub const OP_REQ_IMPORT: u16 = 0x8003;
pub const OP_REP_IMPORT: u16 = 0x0003;

pub const CMD_SUBMIT: u32 = 1;
pub const CMD_UNLINK: u32 = 2;
pub const RET_SUBMIT: u32 = 3;
pub const RET_UNLINK: u32 = 4;

pub const DIR_OUT: u32 = 0;
pub const DIR_IN: u32 = 1;

/// Linux errno values, negated in URB statuses.
pub mod errno {
    pub const ENOENT: i32 = 2;
    pub const EIO: i32 = 5;
    pub const EINVAL: i32 = 22;
    pub const EPIPE: i32 = 32;
    pub const ENODEV: i32 = 19;
    pub const EPROTO: i32 = 71;
    pub const EOVERFLOW: i32 = 75;
    pub const ECONNRESET: i32 = 104;
    pub const ESHUTDOWN: i32 = 108;
    pub const ETIMEDOUT: i32 = 110;
}

/// Linux `enum usb_device_speed`.
pub mod speed {
    pub const LOW: u32 = 1;
    pub const FULL: u32 = 2;
    pub const HIGH: u32 = 3;
    pub const SUPER: u32 = 5;
}

/// `struct usbip_usb_device` (312 bytes).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UsbDevice {
    pub path: String,
    pub busid: String,
    pub busnum: u32,
    pub devnum: u32,
    pub speed: u32,
    pub id_vendor: u16,
    pub id_product: u16,
    pub bcd_device: u16,
    pub device_class: u8,
    pub device_subclass: u8,
    pub device_protocol: u8,
    pub configuration_value: u8,
    pub num_configurations: u8,
    pub num_interfaces: u8,
}

fn fixed(s: &str, len: usize) -> Vec<u8> {
    let mut v = vec![0u8; len];
    let b = s.as_bytes();
    let n = b.len().min(len - 1);
    v[..n].copy_from_slice(&b[..n]);
    v
}

impl UsbDevice {
    pub fn encode(&self) -> Vec<u8> {
        let mut v = fixed(&self.path, 256);
        v.extend(fixed(&self.busid, 32));
        v.extend(self.busnum.to_be_bytes());
        v.extend(self.devnum.to_be_bytes());
        v.extend(self.speed.to_be_bytes());
        v.extend(self.id_vendor.to_be_bytes());
        v.extend(self.id_product.to_be_bytes());
        v.extend(self.bcd_device.to_be_bytes());
        v.extend([
            self.device_class,
            self.device_subclass,
            self.device_protocol,
            self.configuration_value,
            self.num_configurations,
            self.num_interfaces,
        ]);
        debug_assert_eq!(v.len(), 312);
        v
    }
}

/// An operation header: version, code, status.
pub async fn read_op_header<R: AsyncRead + Unpin>(r: &mut R) -> io::Result<(u16, u16, u32)> {
    let version = r.read_u16().await?;
    let code = r.read_u16().await?;
    let status = r.read_u32().await?;
    Ok((version, code, status))
}

pub fn op_header(code: u16, status: u32) -> Vec<u8> {
    let mut v = VERSION.to_be_bytes().to_vec();
    v.extend(code.to_be_bytes());
    v.extend(status.to_be_bytes());
    v
}

/// `usbip_header_basic` plus the command-specific part, 48 bytes on the wire.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Header {
    pub command: u32,
    pub seqnum: u32,
    pub devid: u32,
    pub direction: u32,
    pub ep: u32,
    pub body: Body,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Body {
    CmdSubmit {
        transfer_flags: u32,
        transfer_buffer_length: i32,
        start_frame: i32,
        number_of_packets: i32,
        interval: i32,
        setup: [u8; 8],
    },
    RetSubmit {
        status: i32,
        actual_length: i32,
        start_frame: i32,
        number_of_packets: i32,
        error_count: i32,
    },
    CmdUnlink {
        unlink_seqnum: u32,
    },
    RetUnlink {
        status: i32,
    },
}

impl Header {
    pub fn encode(&self) -> [u8; 48] {
        let mut v = [0u8; 48];
        let put = |v: &mut [u8; 48], at: usize, x: u32| v[at..at + 4].copy_from_slice(&x.to_be_bytes());
        put(&mut v, 0, self.command);
        put(&mut v, 4, self.seqnum);
        put(&mut v, 8, self.devid);
        put(&mut v, 12, self.direction);
        put(&mut v, 16, self.ep);
        match self.body {
            Body::CmdSubmit {
                transfer_flags,
                transfer_buffer_length,
                start_frame,
                number_of_packets,
                interval,
                setup,
            } => {
                put(&mut v, 20, transfer_flags);
                put(&mut v, 24, transfer_buffer_length as u32);
                put(&mut v, 28, start_frame as u32);
                put(&mut v, 32, number_of_packets as u32);
                put(&mut v, 36, interval as u32);
                v[40..48].copy_from_slice(&setup);
            }
            Body::RetSubmit {
                status,
                actual_length,
                start_frame,
                number_of_packets,
                error_count,
            } => {
                put(&mut v, 20, status as u32);
                put(&mut v, 24, actual_length as u32);
                put(&mut v, 28, start_frame as u32);
                put(&mut v, 32, number_of_packets as u32);
                put(&mut v, 36, error_count as u32);
            }
            Body::CmdUnlink { unlink_seqnum } => put(&mut v, 20, unlink_seqnum),
            Body::RetUnlink { status } => put(&mut v, 20, status as u32),
        }
        v
    }

    pub fn decode(v: &[u8; 48]) -> io::Result<Self> {
        let get = |at: usize| u32::from_be_bytes(v[at..at + 4].try_into().unwrap());
        let command = get(0);
        let body = match command {
            CMD_SUBMIT => Body::CmdSubmit {
                transfer_flags: get(20),
                transfer_buffer_length: get(24) as i32,
                start_frame: get(28) as i32,
                number_of_packets: get(32) as i32,
                interval: get(36) as i32,
                setup: v[40..48].try_into().unwrap(),
            },
            RET_SUBMIT => Body::RetSubmit {
                status: get(20) as i32,
                actual_length: get(24) as i32,
                start_frame: get(28) as i32,
                number_of_packets: get(32) as i32,
                error_count: get(36) as i32,
            },
            CMD_UNLINK => Body::CmdUnlink { unlink_seqnum: get(20) },
            RET_UNLINK => Body::RetUnlink { status: get(20) as i32 },
            other => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("unknown USB/IP command {other:#x}"),
                ));
            }
        };
        Ok(Self {
            command,
            seqnum: get(4),
            devid: get(8),
            direction: get(12),
            ep: get(16),
            body,
        })
    }

    /// A reply as the Linux stub driver sends it: devid, direction and ep are zero.
    pub fn ret_submit(seqnum: u32, status: i32, actual_length: i32) -> Self {
        Self {
            command: RET_SUBMIT,
            seqnum,
            devid: 0,
            direction: 0,
            ep: 0,
            body: Body::RetSubmit {
                status,
                actual_length,
                start_frame: 0,
                number_of_packets: 0,
                error_count: 0,
            },
        }
    }

    pub fn ret_unlink(seqnum: u32, status: i32) -> Self {
        Self {
            command: RET_UNLINK,
            seqnum,
            devid: 0,
            direction: 0,
            ep: 0,
            body: Body::RetUnlink { status },
        }
    }
}

pub async fn read_header<R: AsyncRead + Unpin>(r: &mut R) -> io::Result<Header> {
    let mut v = [0u8; 48];
    r.read_exact(&mut v).await?;
    Header::decode(&v)
}

pub async fn write_all<W: AsyncWrite + Unpin>(w: &mut W, parts: &[&[u8]]) -> io::Result<()> {
    for p in parts {
        w.write_all(p).await?;
    }
    w.flush().await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cmd_submit_layout() {
        // A GET_DESCRIPTOR(device) as Linux vhci_hcd sends it.
        let h = Header {
            command: CMD_SUBMIT,
            seqnum: 1,
            devid: 0x0001_0002,
            direction: DIR_IN,
            ep: 0,
            body: Body::CmdSubmit {
                transfer_flags: 0x200,
                transfer_buffer_length: 64,
                start_frame: 0,
                number_of_packets: 0,
                interval: 0,
                setup: [0x80, 0x06, 0x00, 0x01, 0x00, 0x00, 0x40, 0x00],
            },
        };
        let bytes = h.encode();
        assert_eq!(
            &bytes[..20],
            &[0, 0, 0, 1, 0, 0, 0, 1, 0, 1, 0, 2, 0, 0, 0, 1, 0, 0, 0, 0]
        );
        assert_eq!(&bytes[20..28], &[0, 0, 2, 0, 0, 0, 0, 64]);
        assert_eq!(&bytes[40..], &[0x80, 0x06, 0x00, 0x01, 0x00, 0x00, 0x40, 0x00]);
        assert_eq!(Header::decode(&bytes).unwrap(), h);
    }

    #[test]
    fn negative_statuses_survive() {
        let h = Header::ret_submit(9, -errno::EPIPE, 0);
        assert_eq!(&h.encode()[20..24], &(-32i32).to_be_bytes());
        assert_eq!(Header::decode(&h.encode()).unwrap(), h);
    }

    #[test]
    fn device_struct_is_312_bytes() {
        let d = UsbDevice {
            path: "/sys/devices/atomic-usb-remote/1-1".into(),
            busid: "1-1".into(),
            busnum: 1,
            devnum: 2,
            speed: speed::HIGH,
            id_vendor: 0x03f0,
            id_product: 0x7a17,
            bcd_device: 0x0100,
            device_class: 0,
            device_subclass: 0,
            device_protocol: 0,
            configuration_value: 1,
            num_configurations: 1,
            num_interfaces: 2,
        };
        let v = d.encode();
        assert_eq!(v.len(), 312);
        assert_eq!(&v[256..260], b"1-1\0");
        assert_eq!(&v[288..292], &[0, 0, 0, 1]);
        assert_eq!(&v[300..302], &[0x03, 0xf0]);
    }
}
