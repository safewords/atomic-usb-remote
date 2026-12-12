//! What the gateway and the remote agent say to each other.
//!
//! - `GET /v1/devices` lists the devices a computer may attach.
//! - `GET /v1/devices/{name}/attach` upgrades to a WebSocket. The gateway sends [`AttachEvent`]s
//!   as text frames while it leases the device and connects to it; after
//!   [`AttachEvent::Attached`], binary frames carry the usbredir stream in both directions, with
//!   the gateway as the usbredir host's mouthpiece and the agent as the guest. The socket closes
//!   when the device goes away; the agent attaches again, wherever the device turns up.
//!
//! Both are authenticated with `Authorization: Bearer <token>`.

use serde::{Deserialize, Serialize};

pub const AUTH_SCHEME: &str = "Bearer";

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DeviceSummary {
    /// The atomic-usb `UsbDevice` name, which follows the device across ports and nodes.
    pub name: String,
    pub vendor_id: String,
    pub product_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub manufacturer: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub product: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub serial: Option<String>,
    /// Device class, two hex digits (`00` means "see the interfaces").
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub device_class: Option<String>,
    /// Interface classes, two hex digits each (`07` printer, `08` storage, `03` HID, ...).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub interface_classes: Vec<String>,
    /// The node it is plugged into.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub node: Option<String>,
    /// Plugged in, and its node's agent is healthy.
    pub available: bool,
    /// Who holds it right now (a VM's claim, or a computer), if anyone.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub leased_to: Option<String>,
}

impl DeviceSummary {
    /// A short human description, e.g. `Brother HL-L2350DW series (04f9:0042)`.
    pub fn describe(&self) -> String {
        let text = match (&self.manufacturer, &self.product) {
            (Some(m), Some(p)) if !p.starts_with(m.as_str()) => format!("{m} {p}"),
            (_, Some(p)) => p.clone(),
            (Some(m), None) => m.clone(),
            (None, None) => "USB device".into(),
        };
        format!("{text} ({}:{})", self.vendor_id, self.product_id)
    }

    /// A rough kind, from the USB class codes.
    pub fn kind(&self) -> &'static str {
        let classes: Vec<&str> = std::iter::once(self.device_class.as_deref().unwrap_or("00"))
            .chain(self.interface_classes.iter().map(String::as_str))
            .collect();
        for (class, kind) in [
            ("07", "printer"),
            ("08", "storage"),
            ("0e", "camera"),
            ("01", "audio"),
            ("03", "input"),
            ("0b", "smart card"),
            ("e0", "wireless"),
            ("02", "communications"),
            ("0a", "communications"),
            ("ff", "vendor-specific"),
        ] {
            if classes.contains(&class) {
                return kind;
            }
        }
        "other"
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeviceList {
    pub devices: Vec<DeviceSummary>,
}

/// Text frames the gateway sends on the attach WebSocket.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "event", rename_all = "camelCase")]
pub enum AttachEvent {
    /// Still waiting: someone else holds the device, or it is unplugged.
    #[serde(rename_all = "camelCase")]
    Waiting { message: String },
    /// The usbredir stream follows in binary frames.
    #[serde(rename_all = "camelCase")]
    Attached {
        device: Box<DeviceSummary>,
        node: Option<String>,
    },
    /// The attach failed; the socket closes after this.
    #[serde(rename_all = "camelCase")]
    Failed { code: ErrorCode, error: String },
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ApiError {
    pub error: String,
    pub code: ErrorCode,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum ErrorCode {
    Unauthorized,
    Forbidden,
    NotFound,
    /// Someone else (a VM or another computer) holds the device.
    Busy,
    /// Unplugged, or its node is unreachable.
    Unavailable,
    BadRequest,
    Internal,
}

impl ErrorCode {
    /// Whether trying again later may succeed.
    pub fn retryable(&self) -> bool {
        matches!(self, ErrorCode::Busy | ErrorCode::Unavailable | ErrorCode::Internal)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn device() -> DeviceSummary {
        DeviceSummary {
            name: "usb-04f9-0042-e78123".into(),
            vendor_id: "04f9".into(),
            product_id: "0042".into(),
            manufacturer: Some("Brother".into()),
            product: Some("HL-L2350DW series".into()),
            serial: None,
            device_class: Some("00".into()),
            interface_classes: vec!["07".into()],
            node: Some("pve-thin-5".into()),
            available: true,
            leased_to: None,
        }
    }

    #[test]
    fn descriptions_and_kinds() {
        let d = device();
        assert_eq!(d.describe(), "Brother HL-L2350DW series (04f9:0042)");
        assert_eq!(d.kind(), "printer");
        let radio = DeviceSummary {
            interface_classes: vec!["ff".into()],
            manufacturer: None,
            product: Some("USB Serial".into()),
            ..device()
        };
        assert_eq!(radio.kind(), "vendor-specific");
        assert_eq!(radio.describe(), "USB Serial (04f9:0042)");
    }

    #[test]
    fn events_are_tagged() {
        let e = AttachEvent::Failed {
            code: ErrorCode::Busy,
            error: "in use by VM hass/home-assistant".into(),
        };
        assert_eq!(
            serde_json::to_string(&e).unwrap(),
            r#"{"event":"failed","code":"busy","error":"in use by VM hass/home-assistant"}"#
        );
        let w: AttachEvent = serde_json::from_str(r#"{"event":"waiting","message":"x"}"#).unwrap();
        assert_eq!(w, AttachEvent::Waiting { message: "x".into() });
        assert!(ErrorCode::Busy.retryable() && !ErrorCode::Forbidden.retryable());
    }
}
