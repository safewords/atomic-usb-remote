//! Plugging a redirected device into this computer's USB stack.
//!
//! - Windows: a USB/IP server on loopback, attached with usbip-win2 (signed drivers).
//! - Linux: the same, attached with the kernel's `vhci_hcd` and `usbip`.
//! - macOS: Apple's user-mode host controller (`IOUSBHostControllerInterface`), which needs an
//!   entitlement Apple grants per developer team; see [`macos`].

#[cfg(target_os = "macos")]
pub mod macos;
#[cfg(any(windows, target_os = "linux"))]
pub mod usbip;

use tokio::sync::watch;
use usbredir_guest::Device;

/// Plugs `device` in and keeps it plugged in until it goes away on the far side, the computer
/// unplugs it, or `stop` turns true. Returns why it ended.
pub async fn run(device: Device, name: &str, stop: watch::Receiver<bool>) -> anyhow::Result<String> {
    #[cfg(any(windows, target_os = "linux"))]
    return usbip::run(device, name, stop).await;
    #[cfg(target_os = "macos")]
    return macos::run(device, name, stop).await;
    #[cfg(not(any(windows, target_os = "linux", target_os = "macos")))]
    {
        let _ = (device, name, stop);
        anyhow::bail!("this operating system has no virtual USB host support in atomic-usb-remote")
    }
}

/// Checks that this computer can plug devices in, and says what is missing if not.
pub fn doctor() -> Vec<(bool, String)> {
    #[cfg(any(windows, target_os = "linux"))]
    return usbip::doctor();
    #[cfg(target_os = "macos")]
    return macos::doctor();
    #[cfg(not(any(windows, target_os = "linux", target_os = "macos")))]
    vec![(false, "unsupported operating system".into())]
}
