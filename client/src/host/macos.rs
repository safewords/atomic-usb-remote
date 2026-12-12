//! macOS: a user-mode USB host controller (`IOUSBHostControllerInterface`, IOUSBHost.framework)
//! with the redirected device on its one root port. macOS enumerates the device and loads its
//! normal driver, as for a device plugged into a real port.
//!
//! The controller's state machines (controller, port, device, endpoints, transfer rings) are
//! driven by a small Objective-C shim, `macos/hci.m`. It hands each USB transfer here; this side
//! performs it over usbredir and reports the result back.
//!
//! The class requires the `com.apple.developer.usb.host-controller-interface` entitlement. Apple
//! grants it per developer team; until then a development Mac can run an ad-hoc signed build with
//! the entitlement check relaxed (docs/macos.md).

use std::collections::HashMap;
use std::ffi::{CStr, c_char, c_int, c_void};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use tokio::sync::{mpsc, watch};
use tokio::task::AbortHandle;
use tracing::{debug, info, warn};
use usbredir_guest::proto::{RawPacket, Status, ep_type};
use usbredir_guest::{Device, Error as RedirError};

pub const ENTITLEMENT: &str = "com.apple.developer.usb.host-controller-interface";
const CONTROL_TIMEOUT: Duration = Duration::from_secs(30);

// IOUSBHostCIMessageStatus, as in hci.h.
const STATUS_SUCCESS: c_int = 1;
const STATUS_OFFLINE: c_int = 2;
const STATUS_BAD_ARGUMENT: c_int = 4;
const STATUS_TIMEOUT: c_int = 5;
const STATUS_TRANSACTION_ERROR: c_int = 9;
const STATUS_OVERRUN: c_int = 10;
const STATUS_STALL: c_int = 11;
const STATUS_ERROR: c_int = 13;

#[repr(C)]
struct RawHci {
    _private: [u8; 0],
}

type TransferFn = extern "C" fn(*mut c_void, u64, u8, *const u8, *const u8, u32, u32);

#[repr(C)]
struct Callbacks {
    ctx: *mut c_void,
    transfer: TransferFn,
    abort: extern "C" fn(*mut c_void, u8),
    log: extern "C" fn(*mut c_void, c_int, bool, *const c_char),
}

unsafe extern "C" {
    fn aur_hci_create(callbacks: Callbacks, speed: u8, error: *mut c_char, error_length: usize) -> *mut RawHci;
    fn aur_hci_set_connected(hci: *mut RawHci, connected: bool);
    fn aur_hci_complete(hci: *mut RawHci, token: u64, status: c_int, data: *const u8, length: u32);
    fn aur_hci_destroy(hci: *mut RawHci);
}

enum Event {
    Transfer {
        token: u64,
        endpoint: u8,
        setup: Option<[u8; 8]>,
        out: Vec<u8>,
        in_length: u32,
    },
    Abort(u8),
    Log {
        level: c_int,
        fatal: bool,
        message: String,
    },
}

type Events = mpsc::UnboundedSender<Event>;

fn events<'a>(ctx: *mut c_void) -> &'a Events {
    // SAFETY: ctx is the Box<Events> owned by `Controller`, which outlives every callback
    // (aur_hci_destroy returns only once no callback can run).
    unsafe { &*(ctx as *const Events) }
}

extern "C" fn on_transfer(
    ctx: *mut c_void,
    token: u64,
    endpoint: u8,
    setup: *const u8,
    out: *const u8,
    out_length: u32,
    in_length: u32,
) {
    // SAFETY: the shim passes an 8-byte SETUP packet or NULL, and an OUT buffer of out_length
    // bytes or NULL, both valid for the duration of this call.
    let setup = (!setup.is_null()).then(|| unsafe { *(setup as *const [u8; 8]) });
    let out = if out.is_null() || out_length == 0 {
        Vec::new()
    } else {
        unsafe { std::slice::from_raw_parts(out, out_length as usize) }.to_vec()
    };
    let _ = events(ctx).send(Event::Transfer {
        token,
        endpoint,
        setup,
        out,
        in_length,
    });
}

extern "C" fn on_abort(ctx: *mut c_void, endpoint: u8) {
    let _ = events(ctx).send(Event::Abort(endpoint));
}

extern "C" fn on_log(ctx: *mut c_void, level: c_int, fatal: bool, message: *const c_char) {
    // SAFETY: a NUL-terminated string valid for this call.
    let message = unsafe { CStr::from_ptr(message) }.to_string_lossy().into_owned();
    let _ = events(ctx).send(Event::Log { level, fatal, message });
}

/// The controller; destroyed on drop.
struct Controller {
    raw: *mut RawHci,
    _events: Box<Events>,
}

// SAFETY: every aur_hci_* function may be called from any thread (hci.h).
unsafe impl Send for Controller {}
unsafe impl Sync for Controller {}

impl Controller {
    fn create(speed: u8, events: Events) -> anyhow::Result<Self> {
        let events = Box::new(events);
        let callbacks = Callbacks {
            ctx: &*events as *const Events as *mut c_void,
            transfer: on_transfer,
            abort: on_abort,
            log: on_log,
        };
        let mut error = [0 as c_char; 512];
        // SAFETY: callbacks' ctx stays valid as long as the returned controller (see `events`).
        let raw = unsafe { aur_hci_create(callbacks, speed, error.as_mut_ptr(), error.len()) };
        if raw.is_null() {
            // SAFETY: the shim wrote a NUL-terminated message into the buffer.
            let message = unsafe { CStr::from_ptr(error.as_ptr()) }
                .to_string_lossy()
                .trim_end_matches('.')
                .to_string();
            anyhow::bail!(
                "could not create the virtual USB host controller: {message}. This build needs the {ENTITLEMENT} entitlement; see docs/macos.md"
            );
        }
        Ok(Self { raw, _events: events })
    }

    fn set_connected(&self, connected: bool) {
        unsafe { aur_hci_set_connected(self.raw, connected) }
    }

    fn complete(&self, token: u64, status: c_int, input: bool, data: &[u8], out_length: u32) {
        unsafe {
            if input {
                aur_hci_complete(self.raw, token, status, data.as_ptr(), data.len() as u32);
            } else {
                aur_hci_complete(self.raw, token, status, std::ptr::null(), out_length);
            }
        }
    }
}

impl Drop for Controller {
    fn drop(&mut self) {
        unsafe { aur_hci_destroy(self.raw) }
    }
}

/// IOUSBHostCIDeviceSpeed for usbredir's speed.
fn speed_of(redir_speed: Option<u8>) -> u8 {
    match redir_speed {
        Some(0) => 2, // low
        Some(1) => 1, // full
        Some(3) => 4, // super
        _ => 3,       // high
    }
}

fn status_of(err: &RedirError) -> c_int {
    match err {
        RedirError::Transfer(Status::Stall) => STATUS_STALL,
        RedirError::Transfer(Status::Timeout) | RedirError::Timeout(_) => STATUS_TIMEOUT,
        RedirError::Transfer(Status::Babble) => STATUS_OVERRUN,
        RedirError::Transfer(Status::Inval) => STATUS_BAD_ARGUMENT,
        RedirError::Transfer(Status::IoError) => STATUS_TRANSACTION_ERROR,
        RedirError::Disconnected => STATUS_OFFLINE,
        _ => STATUS_ERROR,
    }
}

type InterruptQueues = Arc<Mutex<HashMap<u8, Arc<tokio::sync::Mutex<mpsc::UnboundedReceiver<RawPacket>>>>>>;

pub async fn run(device: Device, name: &str, mut stop: watch::Receiver<bool>) -> anyhow::Result<String> {
    let speed = speed_of(device.info().connect.map(|c| c.speed));
    let (tx, mut rx) = mpsc::unbounded_channel();
    let controller = Arc::new(Controller::create(speed, tx)?);
    controller.set_connected(true);
    info!(device = %name, "plugged into the virtual USB host controller");

    let interrupts: InterruptQueues = Arc::default();
    let mut in_flight: HashMap<u8, AbortHandle> = HashMap::new();
    let outcome: anyhow::Result<String> = loop {
        tokio::select! {
            _ = stop.changed() => break Ok("detached on request".into()),
            _ = device.gone() => break Ok("the device went away".into()),
            event = rx.recv() => match event {
                None => break Ok("the controller stopped".into()),
                Some(Event::Transfer { token, endpoint, setup, out, in_length }) => {
                    let (device, controller, interrupts) = (device.clone(), controller.clone(), interrupts.clone());
                    let task = tokio::spawn(async move {
                        let (status, input, data, out_length) =
                            perform(&device, &interrupts, endpoint, setup, out, in_length).await;
                        controller.complete(token, status, input, &data, out_length);
                    });
                    in_flight.insert(endpoint, task.abort_handle());
                }
                Some(Event::Abort(endpoint)) => {
                    if let Some(task) = in_flight.remove(&endpoint) {
                        task.abort();
                    }
                }
                Some(Event::Log { level, fatal, message }) => {
                    match level {
                        0 => debug!(device = %name, "{message}"),
                        1 => info!(device = %name, "{message}"),
                        _ => warn!(device = %name, "{message}"),
                    }
                    if fatal {
                        break Err(anyhow::anyhow!("virtual USB host controller: {message}"));
                    }
                }
            },
        }
    };
    controller.set_connected(false);
    // Let macOS see the unplug and tear its drivers down before the controller goes.
    tokio::time::sleep(Duration::from_millis(500)).await;
    for task in in_flight.values() {
        task.abort();
    }
    drop(controller);
    outcome
}

/// Performs one transfer over usbredir: (status, input, IN data, OUT bytes taken).
async fn perform(
    device: &Device,
    interrupts: &InterruptQueues,
    endpoint: u8,
    setup: Option<[u8; 8]>,
    out: Vec<u8>,
    in_length: u32,
) -> (c_int, bool, Vec<u8>, u32) {
    if let Some(setup) = setup {
        let input = setup[0] & 0x80 != 0;
        let out_length = out.len() as u32;
        let result = device.standard_control(setup, out, CONTROL_TIMEOUT).await;
        tracing::debug!(setup = %hex::encode(setup), result = ?result.as_ref().map(hex::encode), "control transfer");
        return match result {
            Ok(data) => (STATUS_SUCCESS, input, data, out_length),
            Err(err) => (status_of(&err), input, Vec::new(), 0),
        };
    }
    let input = endpoint & 0x80 != 0;
    let kind = device
        .info()
        .endpoints
        .iter()
        .find(|e| e.address == endpoint)
        .map_or(ep_type::BULK, |e| e.kind);
    let result = match (kind, input) {
        (ep_type::BULK, true) => device.bulk_in(endpoint, in_length, None).await.map(|d| (d, 0)),
        (ep_type::BULK, false) => device.bulk_out(endpoint, out, None).await.map(|n| (Vec::new(), n)),
        (ep_type::INTERRUPT, false) => device.interrupt_out(endpoint, out, None).await.map(|n| (Vec::new(), n)),
        (ep_type::INTERRUPT, true) => interrupt_in(device, interrupts, endpoint).await.map(|d| (d, 0)),
        _ => return (STATUS_BAD_ARGUMENT, input, Vec::new(), 0),
    };
    tracing::debug!(endpoint, ok = result.is_ok(), err = ?result.as_ref().err(), "transfer");
    match result {
        Ok((data, out_length)) => (STATUS_SUCCESS, input, data, out_length),
        Err(err) => (status_of(&err), input, Vec::new(), 0),
    }
}

/// The next packet the host streamed from an interrupt IN endpoint (receiving starts on first use).
async fn interrupt_in(device: &Device, interrupts: &InterruptQueues, endpoint: u8) -> Result<Vec<u8>, RedirError> {
    let existing = interrupts.lock().unwrap().get(&endpoint).cloned();
    let queue = match existing {
        Some(queue) => queue,
        None => {
            let receiver = device.start_interrupt_receiving(endpoint).await?;
            let queue = Arc::new(tokio::sync::Mutex::new(receiver));
            interrupts.lock().unwrap().insert(endpoint, queue.clone());
            queue
        }
    };
    // Cancel-safe: a transfer aborted while waiting leaves the next packet for the next one.
    let packet = queue.lock().await.recv().await.ok_or(RedirError::Disconnected)?;
    match Status::from(*packet.header.get(1).unwrap_or(&0)) {
        Status::Success => Ok(packet.data),
        other => Err(RedirError::Transfer(other)),
    }
}

pub fn doctor() -> Vec<(bool, String)> {
    let mut checks = Vec::new();
    let exe = std::env::current_exe().ok();
    let entitled = exe.as_ref().is_some_and(|exe| {
        std::process::Command::new("codesign")
            .args(["-d", "--entitlements", "-", "--xml"])
            .arg(exe)
            .output()
            .is_ok_and(|o| String::from_utf8_lossy(&o.stdout).contains(ENTITLEMENT))
    });
    checks.push(if entitled {
        (true, format!("signed with {ENTITLEMENT}"))
    } else {
        (
            false,
            format!("not signed with {ENTITLEMENT}: run scripts/sign-macos-dev.sh, or use a release signed by a team Apple granted it to"),
        )
    });
    let relaxed = std::process::Command::new("nvram")
        .arg("boot-args")
        .output()
        .is_ok_and(|o| String::from_utf8_lossy(&o.stdout).contains("amfi_get_out_of_my_way=1"));
    checks.push((
        true,
        if relaxed {
            "entitlement checks relaxed (development Mac): ad-hoc signed builds run".to_string()
        } else {
            "entitlement checks enforced: only a build signed with an Apple-granted profile runs".to_string()
        },
    ));
    checks
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn speeds_and_statuses() {
        assert_eq!(speed_of(Some(0)), 2);
        assert_eq!(speed_of(Some(1)), 1);
        assert_eq!(speed_of(Some(2)), 3);
        assert_eq!(speed_of(None), 3);
        assert_eq!(status_of(&RedirError::Transfer(Status::Stall)), STATUS_STALL);
        assert_eq!(status_of(&RedirError::Disconnected), STATUS_OFFLINE);
    }

    /// Creating a controller needs the entitlement; without it the error must say so rather than
    /// crash. (With it, and on a development Mac, this plugs nothing in: no device connects.)
    #[test]
    fn create_reports_a_missing_entitlement() {
        let (tx, _rx) = mpsc::unbounded_channel();
        match Controller::create(3, tx) {
            Ok(controller) => drop(controller),
            Err(err) => assert!(err.to_string().contains(ENTITLEMENT), "{err}"),
        }
    }
}
