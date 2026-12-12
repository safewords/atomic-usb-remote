//! macOS: not available yet.
//!
//! macOS has no USB/IP client. The supported way to plug a remote device into its USB stack is
//! `IOUSBHostControllerInterface` (IOUSBHost.framework, macOS 12+): a process creates a user-mode
//! USB host controller and answers its controller, port, device and endpoint commands, and the
//! system enumerates whatever is attached to it, loading the device's normal driver. The class
//! requires the `com.apple.developer.usb.host-controller-interface` entitlement, which Apple
//! grants on request to a developer team, and the binary must be signed with a provisioning
//! profile that carries it.
//!
//! The backend (translating the controller's doorbells and transfer messages to usbredir, the way
//! [`usbip_bridge`] translates URBs) is left until the entitlement is granted, because without it
//! the controller cannot be created and the code could not be run, let alone verified.

use tokio::sync::watch;
use usbredir_guest::Device;

pub const ENTITLEMENT: &str = "com.apple.developer.usb.host-controller-interface";

pub async fn run(_device: Device, _name: &str, _stop: watch::Receiver<bool>) -> anyhow::Result<String> {
    anyhow::bail!(
        "plugging devices into macOS needs Apple's {ENTITLEMENT} entitlement and a backend built on IOUSBHostControllerInterface, which this build does not have yet"
    )
}

pub fn doctor() -> Vec<(bool, String)> {
    vec![(
        false,
        format!("macOS backend not built yet: it needs the {ENTITLEMENT} entitlement from Apple"),
    )]
}
