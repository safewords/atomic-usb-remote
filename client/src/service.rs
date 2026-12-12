//! Running the agent as a system service: a Windows service, a launchd daemon, a systemd unit.
//! The service runs `atomic-usb-remote run` with the default configuration.

use anyhow::Context;

#[cfg_attr(
    not(windows),
    allow(dead_code, reason = "the Windows service registers under this name")
)]
pub const NAME: &str = "atomic-usb-remote";

pub fn install() -> anyhow::Result<()> {
    let exe = std::env::current_exe()?;
    platform::install(&exe)
}

pub fn uninstall() -> anyhow::Result<()> {
    platform::uninstall()
}

fn run_cmd(program: &str, args: &[&str]) -> anyhow::Result<()> {
    let status = std::process::Command::new(program)
        .args(args)
        .status()
        .with_context(|| format!("running {program}"))?;
    anyhow::ensure!(status.success(), "{program} {} failed ({status})", args.join(" "));
    Ok(())
}

#[cfg(target_os = "macos")]
mod platform {
    use std::path::Path;

    use super::run_cmd;

    const PLIST: &str = "/Library/LaunchDaemons/com.safewords.atomic-usb-remote.plist";

    pub fn install(exe: &Path) -> anyhow::Result<()> {
        let plist = format!(
            r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>Label</key><string>com.safewords.atomic-usb-remote</string>
  <key>ProgramArguments</key><array><string>{}</string><string>run</string></array>
  <key>RunAtLoad</key><true/>
  <key>KeepAlive</key><true/>
  <key>StandardErrorPath</key><string>/Library/Logs/atomic-usb-remote.log</string>
</dict>
</plist>
"#,
            exe.display()
        );
        std::fs::write(PLIST, plist)?;
        run_cmd("launchctl", &["bootstrap", "system", PLIST])
    }

    pub fn uninstall() -> anyhow::Result<()> {
        let _ = run_cmd("launchctl", &["bootout", "system", PLIST]);
        let _ = std::fs::remove_file(PLIST);
        Ok(())
    }
}

#[cfg(target_os = "linux")]
mod platform {
    use std::path::Path;

    use super::run_cmd;

    const UNIT: &str = "/etc/systemd/system/atomic-usb-remote.service";

    pub fn install(exe: &Path) -> anyhow::Result<()> {
        let unit = format!(
            "[Unit]\nDescription=atomic-usb-remote: USB devices from the cluster\nAfter=network-online.target\nWants=network-online.target\n\n[Service]\nExecStartPre=-/sbin/modprobe vhci-hcd\nExecStart={} run\nRestart=always\n\n[Install]\nWantedBy=multi-user.target\n",
            exe.display()
        );
        std::fs::write(UNIT, unit)?;
        run_cmd("systemctl", &["daemon-reload"])?;
        run_cmd("systemctl", &["enable", "--now", "atomic-usb-remote"])
    }

    pub fn uninstall() -> anyhow::Result<()> {
        let _ = run_cmd("systemctl", &["disable", "--now", "atomic-usb-remote"]);
        let _ = std::fs::remove_file(UNIT);
        run_cmd("systemctl", &["daemon-reload"])
    }
}

#[cfg(windows)]
pub mod platform {
    use std::ffi::OsString;
    use std::path::Path;
    use std::time::Duration;

    use windows_service::service::{
        ServiceControl, ServiceControlAccept, ServiceExitCode, ServiceState, ServiceStatus, ServiceType,
    };
    use windows_service::service_control_handler::{self, ServiceControlHandlerResult};
    use windows_service::{define_windows_service, service_dispatcher};

    use super::{NAME, run_cmd};

    pub fn install(exe: &Path) -> anyhow::Result<()> {
        let bin = format!("\"{}\" service run", exe.display());
        run_cmd(
            "sc.exe",
            &[
                "create",
                NAME,
                "binPath=",
                &bin,
                "start=",
                "auto",
                "DisplayName=",
                "atomic-usb-remote",
            ],
        )?;
        run_cmd(
            "sc.exe",
            &[
                "description",
                NAME,
                "Attaches USB devices from the cluster to this computer",
            ],
        )?;
        run_cmd(
            "sc.exe",
            &["failure", NAME, "reset=", "86400", "actions=", "restart/5000"],
        )?;
        run_cmd("sc.exe", &["start", NAME])
    }

    pub fn uninstall() -> anyhow::Result<()> {
        let _ = run_cmd("sc.exe", &["stop", NAME]);
        run_cmd("sc.exe", &["delete", NAME])
    }

    define_windows_service!(ffi_service_main, service_main);

    /// Entry point when the service control manager starts `atomic-usb-remote service`.
    pub fn dispatch() -> anyhow::Result<()> {
        service_dispatcher::start(NAME, ffi_service_main)?;
        Ok(())
    }

    fn service_main(_arguments: Vec<OsString>) {
        let (stop_tx, stop_rx) = tokio::sync::watch::channel(false);
        let handler = move |control| match control {
            ServiceControl::Stop | ServiceControl::Shutdown => {
                let _ = stop_tx.send(true);
                ServiceControlHandlerResult::NoError
            }
            ServiceControl::Interrogate => ServiceControlHandlerResult::NoError,
            _ => ServiceControlHandlerResult::NotImplemented,
        };
        let Ok(status) = service_control_handler::register(NAME, handler) else {
            return;
        };
        let report = |state, accept| {
            let _ = status.set_service_status(ServiceStatus {
                service_type: ServiceType::OWN_PROCESS,
                current_state: state,
                controls_accepted: accept,
                exit_code: ServiceExitCode::Win32(0),
                checkpoint: 0,
                wait_hint: Duration::from_secs(15),
                process_id: None,
            });
        };
        report(
            ServiceState::Running,
            ServiceControlAccept::STOP | ServiceControlAccept::SHUTDOWN,
        );
        let config = crate::config::default_dir().join("config.toml");
        if let Ok(runtime) = tokio::runtime::Runtime::new() {
            let _ = runtime.block_on(crate::supervisor::run(config, stop_rx));
        }
        report(ServiceState::Stopped, ServiceControlAccept::empty());
    }
}
