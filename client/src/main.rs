//! atomic-usb-remote: plug USB devices from the cluster into this computer.
//!
//! ```text
//! atomic-usb-remote login --gateway https://usb.example.com     # asks for this computer's token
//! atomic-usb-remote list                                          # what this computer may attach
//! atomic-usb-remote attach usb-04f9-0042-e78123                   # keep it plugged in here
//! atomic-usb-remote status
//! atomic-usb-remote detach usb-04f9-0042-e78123                   # give it back
//! ```
//!
//! `attach` and `detach` edit the configuration; the service (`service install`, or `run` in a
//! terminal) does the attaching.

mod config;
mod gateway;
mod host;
mod service;
mod supervisor;

use std::io::{BufRead, Write};
use std::path::PathBuf;

use anyhow::Context;
use clap::{Parser, Subcommand};

use crate::config::{Attachment, Config};

#[derive(Parser)]
#[command(version, about = "Plug USB devices from the cluster into this computer")]
struct Cli {
    /// Configuration file (default: the system-wide one the service uses).
    #[arg(long, global = true)]
    config: Option<PathBuf>,
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Save the gateway address and this computer's token (read from standard input).
    Login {
        #[arg(long)]
        gateway: String,
    },
    /// List the devices this computer may attach.
    List,
    /// Keep a device plugged into this computer (the service attaches it, and again whenever it
    /// comes back).
    Attach { device: String },
    /// Unplug a device and give it back.
    Detach { device: String },
    /// What the service is doing with each attached device.
    Status,
    /// Check that this computer can plug devices in.
    Doctor,
    /// Run the agent in the foreground (what the service runs).
    Run,
    /// Install or remove the system service.
    Service {
        #[command(subcommand)]
        action: ServiceAction,
    },
}

#[derive(Subcommand)]
enum ServiceAction {
    Install,
    Uninstall,
    /// Entry point for the Windows service control manager.
    #[command(hide = true)]
    Run,
}

fn main() -> anyhow::Result<()> {
    let cli = Cli::parse();
    let filter = tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| "info".into());
    tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_writer(std::io::stderr)
        .init();
    let path = cli
        .config
        .clone()
        .unwrap_or_else(|| config::default_dir().join("config.toml"));

    if let Command::Service {
        action: ServiceAction::Run,
    } = cli.command
    {
        #[cfg(windows)]
        return service::platform::dispatch();
        #[cfg(not(windows))]
        anyhow::bail!("`service run` is only for the Windows service manager; use `run`");
    }
    let runtime = tokio::runtime::Runtime::new()?;
    runtime.block_on(command(cli.command, path))
}

async fn command(command: Command, path: PathBuf) -> anyhow::Result<()> {
    match command {
        Command::Login { gateway } => {
            eprint!("Token for this computer: ");
            std::io::stderr().flush()?;
            let mut token = String::new();
            std::io::stdin().lock().read_line(&mut token)?;
            let mut config = Config::load(&path)?;
            config.gateway = gateway.trim_end_matches('/').to_string();
            config.token = token.trim().to_string();
            let devices = gateway::list(&config)
                .await
                .context("checking the token with the gateway")?;
            config.save(&path)?;
            println!(
                "Logged in; {} device(s) available. Saved to {}.",
                devices.len(),
                path.display()
            );
        }
        Command::List => {
            let config = Config::load(&path)?;
            let devices = gateway::list(&config).await?;
            if devices.is_empty() {
                println!("No devices this computer may attach.");
            }
            println!(
                "{:<40} {:<16} {:<14} {:<12} DESCRIPTION",
                "NAME", "KIND", "NODE", "STATE"
            );
            for d in devices {
                let attached = config.attachments.iter().any(|a| a.device == d.name);
                let state = match (&d.leased_to, d.available) {
                    (Some(holder), _) if holder.contains("atomic-usb-remote") && attached => "attached".to_string(),
                    (Some(holder), _) => format!("in use: {holder}"),
                    (None, true) => "free".into(),
                    (None, false) => "unplugged".into(),
                };
                println!(
                    "{:<40} {:<16} {:<14} {:<12} {}",
                    d.name,
                    d.kind(),
                    d.node.as_deref().unwrap_or("-"),
                    state,
                    d.describe()
                );
            }
        }
        Command::Attach { device } => {
            let mut config = Config::load(&path)?;
            config.require_login()?;
            if config.attachments.iter().any(|a| a.device == device) {
                println!("{device} is already attached here.");
                return Ok(());
            }
            config.attachments.push(Attachment { device: device.clone() });
            config.save(&path)?;
            println!("Attaching {device}; `atomic-usb-remote status` shows progress.");
        }
        Command::Detach { device } => {
            let mut config = Config::load(&path)?;
            let before = config.attachments.len();
            config.attachments.retain(|a| a.device != device);
            anyhow::ensure!(config.attachments.len() < before, "{device} is not attached here");
            config.save(&path)?;
            println!("Detaching {device}.");
        }
        Command::Status => {
            let status = supervisor::status_path(&path);
            match std::fs::read_to_string(&status) {
                Ok(text) => {
                    let statuses: std::collections::BTreeMap<String, supervisor::DeviceStatus> =
                        serde_json::from_str(&text)?;
                    if statuses.is_empty() {
                        println!("Nothing attached.");
                    }
                    for (device, s) in statuses {
                        println!(
                            "{device}: {:?} - {}{}",
                            s.state,
                            s.message,
                            s.description.map(|d| format!(" [{d}]")).unwrap_or_default()
                        );
                    }
                }
                Err(_) => println!("The service is not running (no {}).", status.display()),
            }
        }
        Command::Doctor => {
            let mut ok = true;
            for (pass, line) in host::doctor() {
                ok &= pass;
                println!("{} {line}", if pass { "ok  " } else { "FAIL" });
            }
            let config = Config::load(&path)?;
            match gateway::list(&config).await {
                Ok(d) => println!("ok   gateway {} ({} device(s))", config.gateway, d.len()),
                Err(e) => {
                    ok = false;
                    println!("FAIL gateway: {e:#}");
                }
            }
            anyhow::ensure!(ok, "some checks failed");
        }
        Command::Run => {
            let (stop_tx, stop_rx) = tokio::sync::watch::channel(false);
            tokio::spawn(async move {
                let _ = tokio::signal::ctrl_c().await;
                let _ = stop_tx.send(true);
            });
            supervisor::run(path, stop_rx).await?;
        }
        Command::Service { action } => match action {
            ServiceAction::Install => {
                service::install()?;
                println!("Service installed and started.");
            }
            ServiceAction::Uninstall => {
                service::uninstall()?;
                println!("Service removed.");
            }
            ServiceAction::Run => unreachable!("handled before the runtime starts"),
        },
    }
    Ok(())
}
