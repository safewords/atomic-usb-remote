//! USB printer class (class 7, subclass 1) over usbredir: find the printer interface, read its
//! IEEE 1284 Device ID and port status, and stream a print job to its bulk OUT endpoint.
//!
//! The requests follow the USB Device Class Definition for Printing Devices 1.1, section 4.2.

use std::time::Duration;

use tokio::io::{AsyncRead, AsyncReadExt};
use tokio::task::JoinSet;
use tracing::{debug, info};

use crate::client::{Device, Error, Result};
use crate::proto::ep_type;

pub const CLASS_PRINTER: u8 = 0x07;
pub const SUBCLASS_PRINTER: u8 = 0x01;
pub const PROTOCOL_UNIDIRECTIONAL: u8 = 0x01;
pub const PROTOCOL_BIDIRECTIONAL: u8 = 0x02;
pub const PROTOCOL_1284_4: u8 = 0x03;
pub const PROTOCOL_IPP_USB: u8 = 0x04;

const GET_DEVICE_ID: u8 = 0;
const GET_PORT_STATUS: u8 = 1;
const SOFT_RESET: u8 = 2;
const CONTROL_TIMEOUT: Duration = Duration::from_secs(5);

/// Bytes per bulk OUT packet, and how many may be in flight. usbredirhost turns each packet into
/// one libusb transfer; a few in flight keep the printer's FIFO fed without the round trip
/// between them.
const CHUNK: usize = 16 * 1024;
const IN_FLIGHT: usize = 4;

/// The interface and alternate setting a print job goes to.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PrinterInterface {
    pub configuration_value: u8,
    /// Zero-based index of the configuration, which GET_DEVICE_ID takes in `wValue`.
    pub configuration_index: u8,
    pub interface: u8,
    pub alt: u8,
    pub protocol: u8,
    pub bulk_out: u8,
    pub bulk_in: Option<u8>,
}

/// The parts of a configuration descriptor that matter here.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Configuration {
    pub value: u8,
    pub alternates: Vec<Alternate>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Alternate {
    pub interface: u8,
    pub alt: u8,
    pub class: u8,
    pub subclass: u8,
    pub protocol: u8,
    /// (address, transfer type)
    pub endpoints: Vec<(u8, u8)>,
}

/// Parses a full configuration descriptor (with its interfaces and endpoints).
pub fn parse_configuration(bytes: &[u8]) -> Option<Configuration> {
    if bytes.len() < 9 || bytes[1] != 0x02 {
        return None;
    }
    let mut config = Configuration {
        value: bytes[5],
        alternates: Vec::new(),
    };
    let mut at = 0;
    while at + 2 <= bytes.len() {
        let len = bytes[at] as usize;
        if len < 2 || at + len > bytes.len() {
            break;
        }
        let d = &bytes[at..at + len];
        match d[1] {
            0x04 if len >= 9 => config.alternates.push(Alternate {
                interface: d[2],
                alt: d[3],
                class: d[5],
                subclass: d[6],
                protocol: d[7],
                endpoints: Vec::new(),
            }),
            0x05 if len >= 7 => {
                if let Some(alt) = config.alternates.last_mut() {
                    alt.endpoints.push((d[2], d[3] & 0x03));
                }
            }
            _ => {}
        }
        at += len;
    }
    Some(config)
}

/// Picks the interface to print through: a printer-class alternate with a bulk OUT endpoint,
/// bidirectional first, then unidirectional, then IEEE 1284.4. IPP over USB alternates speak HTTP,
/// not a page description language, so raw jobs never go there.
pub fn choose_interface(config: &Configuration, configuration_index: u8) -> Option<PrinterInterface> {
    let rank = |protocol: u8| match protocol {
        PROTOCOL_BIDIRECTIONAL => Some(0),
        PROTOCOL_UNIDIRECTIONAL => Some(1),
        PROTOCOL_1284_4 => Some(2),
        _ => None,
    };
    config
        .alternates
        .iter()
        .filter(|a| a.class == CLASS_PRINTER && a.subclass == SUBCLASS_PRINTER)
        .filter_map(|a| {
            let bulk_out = a
                .endpoints
                .iter()
                .find(|(addr, kind)| addr & 0x80 == 0 && *kind == ep_type::BULK)?
                .0;
            let bulk_in = a
                .endpoints
                .iter()
                .find(|(addr, kind)| addr & 0x80 != 0 && *kind == ep_type::BULK)
                .map(|e| e.0);
            Some((
                rank(a.protocol)?,
                PrinterInterface {
                    configuration_value: config.value,
                    configuration_index,
                    interface: a.interface,
                    alt: a.alt,
                    protocol: a.protocol,
                    bulk_out,
                    bulk_in,
                },
            ))
        })
        .min_by_key(|(rank, p)| (*rank, p.interface, p.alt))
        .map(|(_, p)| p)
}

/// Whether any alternate of the configuration is an IPP over USB interface (IPP USB 1.0).
pub fn has_ipp_usb(config: &Configuration) -> bool {
    config
        .alternates
        .iter()
        .any(|a| a.class == CLASS_PRINTER && a.subclass == SUBCLASS_PRINTER && a.protocol == PROTOCOL_IPP_USB)
}

/// A printer opened over usbredir, with its print interface selected.
pub struct Printer {
    device: Device,
    pub interface: PrinterInterface,
    pub ipp_usb: bool,
}

impl Printer {
    /// Reads the active configuration, picks the print interface and selects its alternate
    /// setting. usbredirhost has already claimed every interface of the active configuration.
    pub async fn open(device: Device) -> Result<Self> {
        let header = device
            .control(0x80, 0x06, 0x0200, 0, 9, vec![], CONTROL_TIMEOUT)
            .await?;
        let total = header
            .get(2..4)
            .map(|b| u16::from_le_bytes([b[0], b[1]]))
            .ok_or_else(|| Error::Io(crate::proto::invalid("short configuration descriptor")))?;
        let full = device
            .control(0x80, 0x06, 0x0200, 0, total, vec![], CONTROL_TIMEOUT)
            .await?;
        let config = parse_configuration(&full)
            .ok_or_else(|| Error::Io(crate::proto::invalid("unparseable configuration descriptor")))?;
        let interface = choose_interface(&config, 0).ok_or_else(|| {
            Error::Io(crate::proto::invalid(
                "the device has no printer interface with a bulk OUT endpoint",
            ))
        })?;
        let ipp_usb = has_ipp_usb(&config);

        let current = device
            .info()
            .interfaces
            .iter()
            .find(|i| i.interface == interface.interface)
            .copied();
        if current.is_some_and(|c| c.protocol != interface.protocol) || (current.is_none() && interface.alt != 0) {
            debug!(
                interface = interface.interface,
                alt = interface.alt,
                "selecting alternate setting"
            );
            device.set_alt_setting(interface.interface, interface.alt).await?;
            let want = interface;
            device
                .wait_for_info(CONTROL_TIMEOUT, move |info| {
                    info.endpoints
                        .iter()
                        .any(|e| e.address == want.bulk_out && e.interface == want.interface)
                })
                .await;
        }
        info!(
            interface = interface.interface,
            alt = interface.alt,
            protocol = interface.protocol,
            bulk_out = format!("{:#04x}", interface.bulk_out),
            ipp_usb,
            "printer interface selected"
        );
        Ok(Self {
            device,
            interface,
            ipp_usb,
        })
    }

    pub fn device(&self) -> &Device {
        &self.device
    }

    /// GET_DEVICE_ID: the IEEE 1284 Device ID string (`MFG:...;MDL:...;CMD:...;`).
    pub async fn device_id(&self) -> Result<String> {
        let i = self.interface;
        let data = self
            .device
            .control(
                0xa1,
                GET_DEVICE_ID,
                i.configuration_index as u16,
                ((i.interface as u16) << 8) | i.alt as u16,
                1023,
                vec![],
                CONTROL_TIMEOUT,
            )
            .await?;
        Ok(parse_device_id_reply(&data))
    }

    /// GET_PORT_STATUS: bit 5 paper empty, bit 4 selected, bit 3 not error.
    pub async fn port_status(&self) -> Result<PortStatus> {
        let data = self
            .device
            .control(
                0xa1,
                GET_PORT_STATUS,
                0,
                self.interface.interface as u16,
                1,
                vec![],
                CONTROL_TIMEOUT,
            )
            .await?;
        Ok(PortStatus(data.first().copied().unwrap_or(0x18)))
    }

    pub async fn soft_reset(&self) -> Result<()> {
        self.device
            .control(
                0x21,
                SOFT_RESET,
                0,
                self.interface.interface as u16,
                0,
                vec![],
                CONTROL_TIMEOUT,
            )
            .await
            .map(|_| ())
    }

    /// Streams `job` to the bulk OUT endpoint. `idle` bounds how long one chunk may wait for the
    /// printer (a printer out of paper stops taking data). Returns the bytes the printer took;
    /// on failure, `Err((taken, error))` says how far it got.
    pub async fn write_job<R: AsyncRead + Unpin>(
        &self,
        job: &mut R,
        idle: Duration,
    ) -> std::result::Result<u64, (u64, JobError)> {
        let max = self.device.caps().max_bulk_len().min(CHUNK);
        let mut taken: u64 = 0;
        let mut in_flight: JoinSet<Result<u32>> = JoinSet::new();
        let mut eof = false;
        loop {
            while !eof && in_flight.len() < IN_FLIGHT {
                let mut chunk = vec![0u8; max];
                let mut filled = 0;
                while filled < max {
                    match job.read(&mut chunk[filled..]).await {
                        Ok(0) => {
                            eof = true;
                            break;
                        }
                        Ok(n) => filled += n,
                        Err(err) => return Err((taken, JobError::Source(err))),
                    }
                }
                if filled == 0 {
                    break;
                }
                chunk.truncate(filled);
                let device = self.device.clone();
                let endpoint = self.interface.bulk_out;
                in_flight.spawn(async move { device.bulk_out(endpoint, chunk, Some(idle)).await });
            }
            // Packets on one endpoint complete in order, so counting completions is enough.
            match in_flight.join_next().await {
                None => return Ok(taken),
                Some(Ok(Ok(n))) => taken += n as u64,
                Some(Ok(Err(err))) => return Err((taken, JobError::Device(err))),
                Some(Err(join)) => return Err((taken, JobError::Source(std::io::Error::other(join)))),
            }
        }
    }
}

#[derive(Debug, thiserror::Error)]
pub enum JobError {
    #[error("reading the job: {0}")]
    Source(std::io::Error),
    #[error("printer: {0}")]
    Device(Error),
}

/// GET_PORT_STATUS bits.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PortStatus(pub u8);

impl PortStatus {
    pub fn paper_empty(&self) -> bool {
        self.0 & 0x20 != 0
    }
    pub fn selected(&self) -> bool {
        self.0 & 0x10 != 0
    }
    pub fn error(&self) -> bool {
        self.0 & 0x08 == 0
    }
}

/// The reply starts with a two-byte length that includes itself. The class specification says
/// big-endian; some printers send it little-endian, so whichever fits wins.
pub fn parse_device_id_reply(data: &[u8]) -> String {
    if data.len() < 2 {
        return String::new();
    }
    let be = u16::from_be_bytes([data[0], data[1]]) as usize;
    let le = u16::from_le_bytes([data[0], data[1]]) as usize;
    let len = if (2..=data.len()).contains(&be) {
        be
    } else if (2..=data.len()).contains(&le) {
        le
    } else {
        data.len()
    };
    String::from_utf8_lossy(&data[2..len])
        .trim_end_matches(['\0', ' ', '\r', '\n'])
        .to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A bidirectional printer with an IPP-USB interface as interface 1, like most current
    /// inkjets and lasers.
    pub fn sample_config() -> Vec<u8> {
        let mut d = vec![9, 2, 0, 0, 2, 1, 0, 0xc0, 1];
        // interface 0 alt 0: printer, bidirectional, bulk out 0x01, bulk in 0x82
        d.extend([9, 4, 0, 0, 2, 7, 1, 2, 0]);
        d.extend([7, 5, 0x01, 2, 0x00, 0x02, 0]);
        d.extend([7, 5, 0x82, 2, 0x00, 0x02, 0]);
        // interface 0 alt 1: 1284.4
        d.extend([9, 4, 0, 1, 2, 7, 1, 3, 0]);
        d.extend([7, 5, 0x01, 2, 0x00, 0x02, 0]);
        d.extend([7, 5, 0x82, 2, 0x00, 0x02, 0]);
        // interface 1: IPP over USB
        d.extend([9, 4, 1, 0, 2, 7, 1, 4, 0]);
        d.extend([7, 5, 0x03, 2, 0x00, 0x02, 0]);
        d.extend([7, 5, 0x84, 2, 0x00, 0x02, 0]);
        let total = d.len() as u16;
        d[2..4].copy_from_slice(&total.to_le_bytes());
        d
    }

    #[test]
    fn picks_the_bidirectional_alternate_and_never_ipp_usb() {
        let config = parse_configuration(&sample_config()).unwrap();
        assert_eq!(config.alternates.len(), 3);
        let chosen = choose_interface(&config, 0).unwrap();
        assert_eq!(
            chosen,
            PrinterInterface {
                configuration_value: 1,
                configuration_index: 0,
                interface: 0,
                alt: 0,
                protocol: PROTOCOL_BIDIRECTIONAL,
                bulk_out: 0x01,
                bulk_in: Some(0x82),
            }
        );
        assert!(has_ipp_usb(&config));
    }

    #[test]
    fn ipp_usb_only_devices_have_no_raw_interface() {
        let mut d = vec![9, 2, 0, 0, 1, 1, 0, 0xc0, 1];
        d.extend([9, 4, 0, 0, 2, 7, 1, 4, 0]);
        d.extend([7, 5, 0x01, 2, 0x00, 0x02, 0]);
        let config = parse_configuration(&d).unwrap();
        assert_eq!(choose_interface(&config, 0), None);
    }

    #[test]
    fn device_id_length_prefix_either_endianness() {
        let id = b"MFG:HP;MDL:LaserJet P1005;";
        let mut be = (id.len() as u16 + 2).to_be_bytes().to_vec();
        be.extend_from_slice(id);
        assert_eq!(parse_device_id_reply(&be), "MFG:HP;MDL:LaserJet P1005;");
        let mut le = (id.len() as u16 + 2).to_le_bytes().to_vec();
        le.extend_from_slice(id);
        assert_eq!(parse_device_id_reply(&le), "MFG:HP;MDL:LaserJet P1005;");
        assert_eq!(parse_device_id_reply(&[0]), "");
    }

    #[test]
    fn port_status_bits() {
        let s = PortStatus(0x18);
        assert!(s.selected() && !s.error() && !s.paper_empty());
        assert!(PortStatus(0x30).error());
        assert!(PortStatus(0x38).paper_empty());
    }
}
