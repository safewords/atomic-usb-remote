//! Devices from atomic-usb: `UsbDevice` objects, leased through external `UsbDeviceClaim`s
//! (atomic-usb 0.3.0 and later) and reached through the exporter on whichever node the device is
//! plugged into.

use std::path::PathBuf;
use std::time::Duration;

use api::DeviceSummary;
use k8s_openapi::apimachinery::pkg::apis::meta::v1::{ObjectMeta, OwnerReference};
use kube::api::{Api, ApiResource, DeleteParams, DynamicObject, ListParams, PostParams};
use kube::core::TypeMeta;
use kube::{Client, ResourceExt};
use serde_json::{Value, json};
use tokio::net::TcpStream;
use tokio::sync::mpsc;
use tracing::{debug, info, warn};
use usbredir_guest::atomic::{self, ClaimRef};

use crate::backend::{Backend, OpenError, Session};

pub const MANAGED_BY: &str = "atomic-usb-remote";
pub const LABEL_COMPUTER: &str = "remote.atomicusb.safewords.io/computer";
const POLL: Duration = Duration::from_millis(500);
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);

fn devices_resource() -> ApiResource {
    ApiResource {
        group: "atomicusb.safewords.io".into(),
        version: "v1alpha1".into(),
        api_version: "atomicusb.safewords.io/v1alpha1".into(),
        kind: "UsbDevice".into(),
        plural: "usbdevices".into(),
    }
}

fn claims_resource() -> ApiResource {
    ApiResource {
        group: "atomicusb.safewords.io".into(),
        version: "v1alpha1".into(),
        api_version: "atomicusb.safewords.io/v1alpha1".into(),
        kind: "UsbDeviceClaim".into(),
        plural: "usbdeviceclaims".into(),
    }
}

#[derive(Clone, Debug)]
pub struct KubeConfig {
    /// Where claims are created: the gateway's own namespace.
    pub namespace: String,
    /// atomic-usb's pre-shared key, read on every session so a rotation takes effect.
    pub psk_file: PathBuf,
    /// The gateway's pod, which owns its claims so they go away with it.
    pub pod_name: Option<String>,
    pub pod_uid: Option<String>,
}

pub struct KubeBackend {
    devices: Api<DynamicObject>,
    claims: Api<DynamicObject>,
    config: KubeConfig,
}

impl KubeBackend {
    pub fn new(client: Client, config: KubeConfig) -> Self {
        Self {
            devices: Api::all_with(client.clone(), &devices_resource()),
            claims: Api::namespaced_with(client, &config.namespace, &claims_resource()),
            config,
        }
    }

    /// Deletes claims left behind by a previous run of the gateway (a crash mid-job), which
    /// would otherwise keep their devices leased forever.
    pub async fn delete_stale_claims(&self) -> anyhow::Result<()> {
        let stale = self
            .claims
            .list(&ListParams::default().labels(&format!("app.kubernetes.io/managed-by={MANAGED_BY}")))
            .await?;
        for claim in stale {
            info!(claim = %claim.name_any(), "deleting a claim left by a previous run");
            delete(&self.claims, &claim.name_any()).await;
        }
        Ok(())
    }

    fn owner(&self) -> Vec<OwnerReference> {
        match (&self.config.pod_name, &self.config.pod_uid) {
            (Some(name), Some(uid)) => vec![OwnerReference {
                api_version: "v1".into(),
                kind: "Pod".into(),
                name: name.clone(),
                uid: uid.clone(),
                ..Default::default()
            }],
            _ => Vec::new(),
        }
    }
}

fn status(o: &DynamicObject) -> &Value {
    o.data.get("status").unwrap_or(&Value::Null)
}

fn str_at<'a>(v: &'a Value, path: &[&str]) -> Option<&'a str> {
    path.iter().try_fold(v, |v, key| v.get(key))?.as_str()
}

pub fn summarize(device: &DynamicObject) -> DeviceSummary {
    let spec = device.data.get("spec").unwrap_or(&Value::Null);
    let st = status(device);
    let leased_to =
        st.get("attachedTo")
            .filter(|a| !a.is_null())
            .map(|a| match a.get("consumer").and_then(Value::as_str) {
                Some(consumer) => consumer.to_string(),
                None => format!(
                    "VM {}/{}",
                    str_at(a, &["namespace"]).unwrap_or("?"),
                    str_at(a, &["vmName"]).unwrap_or("?")
                ),
            });
    DeviceSummary {
        name: device.name_any(),
        vendor_id: str_at(spec, &["vendorId"]).unwrap_or_default().to_string(),
        product_id: str_at(spec, &["productId"]).unwrap_or_default().to_string(),
        manufacturer: str_at(spec, &["manufacturer"]).map(String::from),
        product: str_at(spec, &["product"]).map(String::from),
        serial: str_at(spec, &["serial"]).map(String::from),
        device_class: str_at(st, &["deviceClass"]).map(String::from),
        interface_classes: st["interfaceClasses"]
            .as_array()
            .map(|a| a.iter().filter_map(|c| c.as_str().map(String::from)).collect())
            .unwrap_or_default(),
        node: str_at(st, &["node"]).map(String::from),
        available: str_at(st, &["phase"]) == Some("Available") && st.get("exporter").is_some_and(|e| !e.is_null()),
        leased_to,
    }
}

/// The computer's name as a DNS-1123 label fragment (also a valid label value).
pub fn computer_label(computer: &str) -> String {
    let mut s: String = computer
        .to_ascii_lowercase()
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
        .collect();
    s.truncate(40);
    let s = s.trim_matches('-');
    if s.is_empty() { "computer".into() } else { s.into() }
}

/// For `generateName`; the API server appends five characters.
pub fn claim_prefix(computer: &str) -> String {
    format!("remote-{}-", computer_label(computer))
}

async fn delete(claims: &Api<DynamicObject>, name: &str) {
    match claims.delete(name, &DeleteParams::default()).await {
        Ok(_) => debug!(claim = %name, "claim deleted"),
        Err(kube::Error::Api(e)) if e.code == 404 => {}
        Err(err) => warn!(claim = %name, "deleting claim: {err}"),
    }
}

/// Deletes the claim when the session ends, which releases the device.
struct ClaimGuard {
    claims: Api<DynamicObject>,
    name: String,
}

impl Drop for ClaimGuard {
    fn drop(&mut self) {
        let (claims, name) = (self.claims.clone(), std::mem::take(&mut self.name));
        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            handle.spawn(async move { delete(&claims, &name).await });
        }
    }
}

impl Backend for KubeBackend {
    async fn devices(&self) -> anyhow::Result<Vec<DeviceSummary>> {
        let devices = self.devices.list(&ListParams::default()).await?;
        let mut summaries: Vec<DeviceSummary> = devices.iter().map(summarize).collect();
        summaries.sort_by(|a, b| a.name.cmp(&b.name));
        Ok(summaries)
    }

    async fn open(
        &self,
        name: &str,
        computer: &str,
        wait: Option<Duration>,
        progress: &mpsc::UnboundedSender<String>,
    ) -> Result<Session, OpenError> {
        self.devices
            .get_opt(name)
            .await
            .map_err(|e| OpenError::Unavailable(format!("reading UsbDevice {name}: {e}")))?
            .ok_or_else(|| OpenError::NotFound(name.to_string()))?;

        let claim = DynamicObject {
            types: Some(TypeMeta {
                api_version: "atomicusb.safewords.io/v1alpha1".into(),
                kind: "UsbDeviceClaim".into(),
            }),
            metadata: ObjectMeta {
                generate_name: Some(claim_prefix(computer)),
                labels: Some(
                    [
                        ("app.kubernetes.io/managed-by".to_string(), MANAGED_BY.to_string()),
                        (LABEL_COMPUTER.to_string(), computer_label(computer)),
                    ]
                    .into(),
                ),
                owner_references: Some(self.owner()).filter(|o| !o.is_empty()),
                ..Default::default()
            },
            data: json!({
                "spec": {
                    "external": { "consumer": format!("{MANAGED_BY}/{computer}") },
                    "selector": { "deviceName": name },
                }
            }),
        };
        let created = self.claims.create(&PostParams::default(), &claim).await.map_err(|e| {
            let text = e.to_string();
            if text.contains("vmName") {
                OpenError::Failed(
                    "atomic-usb's CRDs predate external claims: install atomic-usb 0.3.0 or later and apply its CRDs"
                        .into(),
                )
            } else {
                OpenError::Unavailable(format!("creating a claim: {text}"))
            }
        })?;
        let guard = ClaimGuard {
            claims: self.claims.clone(),
            name: created.name_any(),
        };
        let uid = created.uid().unwrap_or_default();
        let deadline = wait.map(|w| tokio::time::Instant::now() + w);

        // Wait for the controller to lease the device to this claim. One claim for the whole
        // wait keeps this computer's place in line: the controller serves claims oldest first.
        let mut reported = String::new();
        loop {
            let current = self
                .claims
                .get_opt(&guard.name)
                .await
                .map_err(|e| OpenError::Unavailable(format!("reading claim {}: {e}", guard.name)))?
                .ok_or_else(|| OpenError::Unavailable(format!("claim {} disappeared", guard.name)))?;
            let st = status(&current);
            let phase = str_at(st, &["phase"]).unwrap_or_default().to_string();
            let message = str_at(st, &["message"]).unwrap_or_default().to_string();
            if phase == "Leased" && str_at(st, &["deviceName"]) == Some(name) {
                break;
            }
            if phase == "Invalid" {
                return Err(OpenError::Failed(format!("claim rejected: {message}")));
            }
            let waiting = match phase.as_str() {
                "Pending" => OpenError::Busy(match self.devices.get_opt(name).await.ok().flatten() {
                    Some(d) => match summarize(&d).leased_to {
                        Some(holder) => format!("in use by {holder}"),
                        None => message,
                    },
                    None => message,
                }),
                "DeviceUnavailable" => OpenError::Unavailable(message),
                "" => OpenError::Unavailable(
                    "waiting for atomic-usb's controller to pick up the claim (atomic-usb 0.3.0 or later is required)"
                        .into(),
                ),
                _ => OpenError::Unavailable(format!("{phase}: {message}")),
            };
            if deadline.is_some_and(|d| tokio::time::Instant::now() >= d) {
                return Err(waiting);
            }
            let text = waiting.to_string();
            if text != reported {
                let _ = progress.send(text.clone());
                reported = text;
            }
            tokio::time::sleep(POLL).await;
        }

        // Leased: find the exporter and open the stream.
        let device = self
            .devices
            .get(name)
            .await
            .map_err(|e| OpenError::Unavailable(format!("reading UsbDevice {name}: {e}")))?;
        let st = status(&device);
        let node = str_at(st, &["node"]).map(String::from);
        let exporter = match (str_at(st, &["exporter", "address"]), st["exporter"]["port"].as_u64()) {
            (Some(addr), Some(port)) if addr.contains(':') => format!("[{addr}]:{port}"),
            (Some(addr), Some(port)) => format!("{addr}:{port}"),
            _ => return Err(OpenError::Unavailable(format!("{name} has no exporter (unplugged?)"))),
        };
        // Trimmed the way atomic-usb's agents read it (`watch::read_psk`).
        let psk = std::fs::read(&self.config.psk_file)
            .map_err(|e| OpenError::Failed(format!("reading atomic-usb's pre-shared key: {e}")))?;
        let hello = atomic::Hello::new(
            psk.trim_ascii(),
            name,
            ClaimRef {
                namespace: self.config.namespace.clone(),
                name: guard.name.clone(),
                uid,
            },
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_secs() as i64)
                .unwrap_or(0),
        );
        let mut stream = tokio::time::timeout(CONNECT_TIMEOUT, TcpStream::connect(&exporter))
            .await
            .map_err(|_| OpenError::Unavailable(format!("connecting to the exporter at {exporter} timed out")))?
            .map_err(|e| OpenError::Unavailable(format!("connecting to the exporter at {exporter}: {e}")))?;
        let _ = stream.set_nodelay(true);
        atomic::handshake(&mut stream, &hello)
            .await
            .map_err(|e| OpenError::Unavailable(format!("exporter on {}: {e}", node.as_deref().unwrap_or("?"))))?;
        info!(device = %name, %computer, claim = %guard.name, node = node.as_deref().unwrap_or("?"), "device opened");
        Ok(Session {
            stream: Box::new(stream),
            device: summarize(&device),
            _release: Some(Box::new(guard)),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn claim_names_are_dns_labels() {
        assert_eq!(claim_prefix("Office Mac"), "remote-office-mac-");
        assert_eq!(claim_prefix("--"), "remote-computer-");
        assert!(claim_prefix(&"x".repeat(100)).len() <= 63 - 5);
    }

    #[test]
    fn devices_are_summarized() {
        let d: DynamicObject = serde_json::from_value(json!({
            "apiVersion": "atomicusb.safewords.io/v1alpha1",
            "kind": "UsbDevice",
            "metadata": { "name": "usb-04f9-0042-e78123" },
            "spec": { "vendorId": "04f9", "productId": "0042", "product": "HL-L2350DW series", "identity": "Serial" },
            "status": {
                "phase": "Available",
                "node": "pve-thin-5",
                "interfaceClasses": ["07"],
                "exporter": { "address": "10.0.0.5", "port": 7575, "pod": "a" },
                "attachedTo": { "namespace": "atomic-usb", "claim": "remote-x-abc", "claimUid": "u", "vmName": "", "consumer": "atomic-usb-remote/office", "since": "t" }
            }
        }))
        .unwrap();
        let s = summarize(&d);
        assert_eq!(s.interface_classes, vec!["07".to_string()]);
        assert!(s.available);
        assert_eq!(s.leased_to.as_deref(), Some("atomic-usb-remote/office"));
        assert_eq!(s.node.as_deref(), Some("pve-thin-5"));

        let mut radio = d.clone();
        radio.data["status"]["interfaceClasses"] = json!(["ff"]);
        radio.data["status"]["attachedTo"] =
            json!({"namespace": "hass", "claim": "zigbee", "claimUid": "u", "vmName": "home-assistant", "since": "t"});
        assert_eq!(summarize(&radio).leased_to.as_deref(), Some("VM hass/home-assistant"));
    }
}
