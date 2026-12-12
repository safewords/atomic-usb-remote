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
mod tls;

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
        /// The gateway certificate's SHA-256 fingerprint, for a gateway with a self-signed
        /// certificate. Without it, `login` shows the fingerprint and asks.
        #[arg(long)]
        fingerprint: Option<String>,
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
    let filter = tracing_subscriber::EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| "info,rustls_platform_verifier=off".into());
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
        Command::Login { gateway, fingerprint } => {
            let gateway = gateway.trim_end_matches('/').to_string();
            gateway::check_url(&gateway).map_err(anyhow::Error::msg)?;
            let fingerprint = match fingerprint {
                Some(f) => tls::normalize(&f).context("--fingerprint is not a SHA-256 fingerprint")?,
                None => pin_if_untrusted(&gateway).await?,
            };
            eprint!("Token for this computer: ");
            std::io::stderr().flush()?;
            let mut token = String::new();
            std::io::stdin().lock().read_line(&mut token)?;
            let mut config = Config::load(&path)?;
            config.gateway = gateway;
            config.fingerprint = fingerprint;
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

/// For an `https://` gateway whose certificate the system does not trust (a self-signed one on
/// the LAN): shows its fingerprint and asks whether to pin it. Empty when no pin is needed.
async fn pin_if_untrusted(gateway: &str) -> anyhow::Result<String> {
    let Some(rest) = gateway.strip_prefix("https://") else {
        return Ok(String::new());
    };
    let authority = rest.split('/').next().unwrap_or(rest);
    let (host, port) = match authority.rsplit_once(':') {
        Some((h, p)) if p.parse::<u16>().is_ok() => (h.to_string(), p.parse().unwrap()),
        _ => (authority.to_string(), 443),
    };
    let system = tls::client_config("")?;
    let tcp = tokio::net::TcpStream::connect((host.as_str(), port))
        .await
        .with_context(|| format!("connecting to {host}:{port}"))?;
    let name = rustls::pki_types::ServerName::try_from(host.clone()).context("gateway host name")?;
    if tokio_rustls::TlsConnector::from(system)
        .connect(name, tcp)
        .await
        .is_ok()
    {
        return Ok(String::new());
    }
    let seen = tls::peek_fingerprint(&host, port).await?;
    eprintln!("The gateway's certificate is not one this computer trusts (expected on the LAN). Its fingerprint:");
    eprintln!("  {seen}");
    eprintln!("It must match what the cluster reports (`helm status atomic-usb-remote -n atomic-usb` shows how).");
    eprint!("Trust this certificate? [y/N] ");
    std::io::stderr().flush()?;
    let mut answer = String::new();
    std::io::stdin().lock().read_line(&mut answer)?;
    anyhow::ensure!(matches!(answer.trim(), "y" | "Y" | "yes"), "not trusted; nothing saved");
    Ok(seen)
}
