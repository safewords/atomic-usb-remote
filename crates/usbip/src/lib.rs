//! A USB/IP server for one device reached over usbredir.
//!
//! USB/IP is what operating systems already know how to attach: Linux has `vhci_hcd`, Windows has
//! usbip-win2's signed drivers. Running this on loopback next to such a client makes a device in
//! the cluster show up as a locally plugged USB device, so the computer's own driver for it loads.

pub mod bridge;
pub mod proto;

pub use bridge::{describe, serve};
