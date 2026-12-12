//! USB/IP on loopback: this process is the USB/IP server for one device, and the operating
//! system's USB/IP client (usbip-win2 on Windows, `vhci_hcd` on Linux) plugs it in. The server
//! listens on 127.0.0.1 only, on a fresh port per attachment, and serves one client.

use std::path::PathBuf;
use std::time::Duration;

use anyhow::Context;
use tokio::net::TcpListener;
use tokio::process::Command;
use tokio::sync::watch;
use tracing::{debug, info, warn};
use usbredir_guest::Device;

/// Every attachment has its own server, so they can all use the same bus id.
const BUSID: &str = "1-1";
const IMPORT_TIMEOUT: Duration = Duration::from_secs(30);

fn tool() -> anyhow::Result<PathBuf> {
    if cfg!(windows) {
        let installed = PathBuf::from(std::env::var_os("ProgramFiles").unwrap_or_else(|| "C:\\Program Files".into()))
            .join("USBip")
            .join("usbip.exe");
        if installed.exists() {
            return Ok(installed);
        }
        which("usbip.exe").context(
            "usbip-win2 is not installed: get it from https://github.com/vadimgrn/usbip-win2/releases (its drivers are Microsoft-signed)",
        )
    } else {
        which("usbip").context("the `usbip` tool is missing (Debian/Ubuntu: apt install usbip; then modprobe vhci-hcd)")
    }
}

fn which(name: &str) -> Option<PathBuf> {
    std::env::var_os("PATH").and_then(|paths| {
        std::env::split_paths(&paths)
            .map(|p| p.join(name))
            .find(|p| p.is_file())
    })
}

fn attach_args(port: u16) -> Vec<String> {
    let port = port.to_string();
    if cfg!(windows) {
        // --once: we decide when to attach again; --terse prints just the hub port.
        [
            "-t",
            &port,
            "attach",
            "-r",
            "127.0.0.1",
            "-b",
            BUSID,
            "--once",
            "--terse",
        ]
        .map(String::from)
        .to_vec()
    } else {
        ["--tcp-port", &port, "attach", "-r", "127.0.0.1", "-b", BUSID]
            .map(String::from)
            .to_vec()
    }
}

pub async fn run(device: Device, name: &str, mut stop: watch::Receiver<bool>) -> anyhow::Result<String> {
    let tool = tool()?;
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let port = listener.local_addr()?.port();
    let exported = usbip_bridge::describe(&device, BUSID)
        .await
        .context("reading the device's descriptors")?;
    let mut attach = Command::new(&tool);
    attach.args(attach_args(port)).kill_on_drop(true);
    debug!(tool = %tool.display(), port, "running usbip attach");
    let attach = attach.output();
    tokio::pin!(attach);

    // Serve connections until one imports the device (a client may list first).
    let mut hub_port: Option<String> = None;
    let mut attach_done = false;
    let deadline = tokio::time::Instant::now() + IMPORT_TIMEOUT;
    let outcome = loop {
        tokio::select! {
            accepted = tokio::time::timeout_at(deadline, listener.accept()) => {
                let (stream, _) = accepted.map_err(|_| anyhow::anyhow!("usbip did not connect within {IMPORT_TIMEOUT:?}"))??;
                let _ = stream.set_nodelay(true);
                let serving = usbip_bridge::serve(device.clone(), exported.clone(), stream);
                tokio::pin!(serving);
                let ended = loop {
                    tokio::select! {
                        ended = &mut serving => break ended?,
                        output = &mut attach, if !attach_done => {
                            attach_done = true;
                            let output = output.context("running usbip attach")?;
                            let stdout = String::from_utf8_lossy(&output.stdout).trim().to_string();
                            if !output.status.success() {
                                let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
                                anyhow::bail!("usbip attach failed ({}): {stderr} {stdout}", output.status);
                            }
                            hub_port = stdout.lines().last().map(|l| l.trim().to_string()).filter(|p| p.parse::<u8>().is_ok());
                            info!(device = %name, port = hub_port.as_deref().unwrap_or("?"), "plugged in");
                        }
                        _ = stop.changed() => break "detached on request".to_string(),
                    }
                };
                if ended == "client closed before importing" {
                    continue;
                }
                break ended;
            }
            output = &mut attach, if !attach_done => {
                attach_done = true;
                let output = output.context("running usbip attach")?;
                if !output.status.success() {
                    anyhow::bail!(
                        "usbip attach failed ({}): {}",
                        output.status,
                        String::from_utf8_lossy(&output.stderr).trim()
                    );
                }
            }
            _ = stop.changed() => break "detached on request".to_string(),
        }
    };
    // Closing our end of the socket unplugs the device; on Windows, also release the hub port.
    if cfg!(windows)
        && let Some(port) = hub_port
    {
        let status = Command::new(&tool).args(["detach", "-p", &port]).output().await;
        if let Err(err) = status {
            warn!(%err, "usbip detach");
        }
    }
    Ok(outcome)
}

pub fn doctor() -> Vec<(bool, String)> {
    let mut checks = Vec::new();
    match tool() {
        Ok(path) => checks.push((true, format!("USB/IP client: {}", path.display()))),
        Err(err) => checks.push((false, format!("{err:#}"))),
    }
    #[cfg(target_os = "linux")]
    checks.push(if std::path::Path::new("/sys/devices/platform/vhci_hcd.0").exists() {
        (true, "vhci_hcd is loaded".into())
    } else {
        (false, "vhci_hcd is not loaded: modprobe vhci-hcd".into())
    });
    checks
}
