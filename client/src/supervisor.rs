//! Keeps the configured devices attached: one task per device that attaches it through the
//! gateway, plugs it in, and attaches it again when it comes back (replugged, moved to another
//! node, freed by whoever held it, or after the network dropped).

use std::collections::{BTreeMap, HashMap};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use tokio::sync::watch;
use tracing::{info, warn};
use usbredir_guest::Device;

use crate::config::Config;
use crate::gateway::{self, AttachError};

/// How often the configuration is re-read and the status file refreshed.
const RELOAD_EVERY: Duration = Duration::from_secs(1);
const BACKOFF_MIN: Duration = Duration::from_secs(2);
const BACKOFF_MAX: Duration = Duration::from_secs(60);

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DeviceStatus {
    pub state: State,
    pub message: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub node: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum State {
    Connecting,
    Waiting,
    Attached,
    Retrying,
    Error,
}

pub type Statuses = Arc<Mutex<BTreeMap<String, DeviceStatus>>>;

pub fn status_path(config_path: &std::path::Path) -> PathBuf {
    config_path.with_file_name("status.json")
}

fn set(
    statuses: &Statuses,
    device: &str,
    state: State,
    message: impl Into<String>,
    node: Option<String>,
    description: Option<String>,
) {
    let mut s = statuses.lock().unwrap();
    let previous = s.get(device);
    let description = description.or_else(|| previous.and_then(|p| p.description.clone()));
    s.insert(
        device.to_string(),
        DeviceStatus {
            state,
            message: message.into(),
            node,
            description,
        },
    );
}

/// Runs until `shutdown` turns true.
pub async fn run(config_path: PathBuf, mut shutdown: watch::Receiver<bool>) -> anyhow::Result<()> {
    let statuses: Statuses = Arc::default();
    let mut tasks: HashMap<String, (watch::Sender<bool>, tokio::task::JoinHandle<()>)> = HashMap::new();
    let status_file = status_path(&config_path);
    let mut written = String::new();
    info!(config = %config_path.display(), "agent running");
    loop {
        let config = match Config::load(&config_path) {
            Ok(c) => c,
            Err(err) => {
                warn!("{err:#}");
                Config::default()
            }
        };
        let wanted: Vec<String> = if config.require_login().is_ok() {
            config.attachments.iter().map(|a| a.device.clone()).collect()
        } else {
            Vec::new()
        };
        // Stop what is no longer wanted.
        tasks.retain(|device, (stop, handle)| {
            let keep = wanted.contains(device) && !handle.is_finished();
            if !keep {
                let _ = stop.send(true);
                statuses.lock().unwrap().remove(device);
                info!(%device, "detaching");
            }
            keep
        });
        for device in wanted {
            if let std::collections::hash_map::Entry::Vacant(slot) = tasks.entry(device.clone()) {
                let (stop_tx, stop_rx) = watch::channel(false);
                let handle = tokio::spawn(keep_attached(config.clone(), device, statuses.clone(), stop_rx));
                slot.insert((stop_tx, handle));
            }
        }
        let snapshot = serde_json::to_string_pretty(&*statuses.lock().unwrap())?;
        if snapshot != written {
            if let Err(err) = std::fs::write(&status_file, &snapshot) {
                warn!(file = %status_file.display(), "writing status: {err}");
            }
            written = snapshot;
        }
        tokio::select! {
            _ = tokio::time::sleep(RELOAD_EVERY) => {}
            _ = shutdown.changed() => break,
        }
    }
    for (_, (stop, handle)) in tasks {
        let _ = stop.send(true);
        let _ = tokio::time::timeout(Duration::from_secs(10), handle).await;
    }
    let _ = std::fs::remove_file(&status_file);
    Ok(())
}

async fn keep_attached(config: Config, device: String, statuses: Statuses, mut stop: watch::Receiver<bool>) {
    let mut backoff = BACKOFF_MIN;
    loop {
        set(
            &statuses,
            &device,
            State::Connecting,
            "connecting to the gateway",
            None,
            None,
        );
        let progress = {
            let (statuses, device) = (statuses.clone(), device.clone());
            move |message: String| set(&statuses, &device, State::Waiting, message, None, None)
        };
        let attached = tokio::select! {
            a = gateway::attach(&config, &device, progress) => a,
            _ = stop.changed() => return,
        };
        let started = tokio::time::Instant::now();
        let outcome = match attached {
            Ok(attached) => {
                let node = attached.node.clone();
                let description = attached.device.describe();
                match Device::connect(attached.stream).await {
                    Ok(redirected) => {
                        set(
                            &statuses,
                            &device,
                            State::Attached,
                            format!("plugged in from {}", node.as_deref().unwrap_or("the cluster")),
                            node.clone(),
                            Some(description),
                        );
                        info!(%device, node = node.as_deref().unwrap_or("?"), "attached");
                        crate::host::run(redirected, &device, stop.clone())
                            .await
                            .map_err(|e| format!("{e:#}"))
                    }
                    Err(err) => Err(format!("usbredir handshake: {err}")),
                }
            }
            Err(AttachError::Permanent(message)) => {
                set(&statuses, &device, State::Error, message.clone(), None, None);
                warn!(%device, %message, "cannot attach");
                Err(message)
            }
            Err(AttachError::Retry(message)) => Err(message),
        };
        if *stop.borrow() {
            return;
        }
        let message = match outcome {
            Ok(why) => {
                info!(%device, %why, "unplugged");
                why
            }
            Err(why) => {
                warn!(%device, %why, "attach failed");
                why
            }
        };
        if started.elapsed() > Duration::from_secs(30) {
            backoff = BACKOFF_MIN;
        }
        if statuses.lock().unwrap().get(&device).map(|s| s.state) != Some(State::Error) {
            set(
                &statuses,
                &device,
                State::Retrying,
                format!("{message}; trying again in {}s", backoff.as_secs()),
                None,
                None,
            );
        }
        tokio::select! {
            _ = tokio::time::sleep(backoff) => {}
            _ = stop.changed() => return,
        }
        backoff = (backoff * 2).min(BACKOFF_MAX);
    }
}
