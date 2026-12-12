//! The guest side of usbredir, and USB printer class operations on top of it.
//!
//! atomic-usb's exporter runs `usbredirect` next to the device and splices it onto a TCP
//! connection after its own handshake ([`atomic`]). Inside a VM, QEMU is the other end. This crate
//! lets an ordinary program be that other end, so a device can be used from a pod without a VM.

pub mod atomic;
pub mod client;
#[cfg(feature = "fake")]
pub mod fake;
pub mod printer;
pub mod proto;

pub use client::{Device, DeviceInfo, Error};
pub use printer::Printer;
