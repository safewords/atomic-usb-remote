//! The handshake atomic-usb's exporter expects before it starts `usbredirect` (`atomic-usb/1`,
//! from kubevirt-atomic-usb's `src/proto.rs`; this must stay byte-for-byte compatible with it).
//!
//! ```text
//! consumer -> exporter: {"protocol":"atomic-usb/1","device":...,"claim":{...},"timestamp":...,"nonce":...,"mac":...}\n
//! exporter -> consumer: {"ok":true}\n        (or {"ok":false,"error":"..."}\n and close)
//! <usbredir protocol in both directions>
//! ```
//!
//! The exporter checks the MAC (HMAC-SHA256 with atomic-usb's pre-shared key) and then that the
//! device is leased to the named claim, so only the current lease holder gets the device.

use hmac::{Hmac, KeyInit, Mac};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use sha2::Sha256;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

pub const PROTOCOL: &str = "atomic-usb/1";
const MAX_LINE_BYTES: usize = 16 * 1024;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClaimRef {
    pub namespace: String,
    pub name: String,
    pub uid: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Hello {
    pub protocol: String,
    pub device: String,
    pub claim: ClaimRef,
    pub timestamp: i64,
    pub nonce: String,
    pub mac: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Reply {
    pub ok: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

impl Hello {
    pub fn new(psk: &[u8], device: &str, claim: ClaimRef, timestamp: i64) -> Self {
        let mut hello = Hello {
            protocol: PROTOCOL.to_string(),
            device: device.to_string(),
            claim,
            timestamp,
            nonce: hex::encode(rand::random::<[u8; 16]>()),
            mac: String::new(),
        };
        hello.mac = hex::encode(hello.mac_for(psk).finalize().into_bytes());
        hello
    }

    fn mac_for(&self, psk: &[u8]) -> Hmac<Sha256> {
        let mut mac = <Hmac<Sha256> as KeyInit>::new_from_slice(psk).expect("HMAC accepts keys of any length");
        for field in [
            self.protocol.as_str(),
            self.device.as_str(),
            self.claim.namespace.as_str(),
            self.claim.name.as_str(),
            self.claim.uid.as_str(),
            &self.timestamp.to_string(),
            self.nonce.as_str(),
        ] {
            mac.update(&(field.len() as u64).to_be_bytes());
            mac.update(field.as_bytes());
        }
        mac
    }

    /// Checks the MAC only; used by tests standing in for the exporter.
    pub fn mac_is_valid(&self, psk: &[u8]) -> bool {
        hex::decode(&self.mac).is_ok_and(|m| self.mac_for(psk).verify_slice(&m).is_ok())
    }
}

/// Sends the hello and waits for the exporter's verdict. On success the stream carries usbredir.
pub async fn handshake<S: AsyncRead + AsyncWrite + Unpin>(stream: &mut S, hello: &Hello) -> Result<(), String> {
    write_line(stream, hello)
        .await
        .map_err(|e| format!("sending handshake: {e}"))?;
    let reply: Reply = read_line(stream)
        .await
        .map_err(|e| format!("reading the exporter's reply: {e}"))?;
    if reply.ok {
        Ok(())
    } else {
        Err(reply.error.unwrap_or_else(|| "rejected without a reason".into()))
    }
}

pub async fn write_line<W: AsyncWrite + Unpin, T: Serialize>(w: &mut W, value: &T) -> std::io::Result<()> {
    let mut line = serde_json::to_vec(value).map_err(std::io::Error::other)?;
    line.push(b'\n');
    w.write_all(&line).await?;
    w.flush().await
}

/// Reads one JSON line byte by byte, so no byte of the usbredir stream after it is consumed.
pub async fn read_line<R: AsyncRead + Unpin, T: DeserializeOwned>(r: &mut R) -> std::io::Result<T> {
    let mut line = Vec::with_capacity(256);
    loop {
        let byte = r.read_u8().await?;
        if byte == b'\n' {
            break;
        }
        if line.len() >= MAX_LINE_BYTES {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "handshake line too long",
            ));
        }
        line.push(byte);
    }
    serde_json::from_slice(&line).map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A MAC computed by kubevirt-atomic-usb 0.2.0's `Hello::mac_for` for these exact fields
    /// (key `secret`, device `dev`, claim default/usb-claim/4f0c, timestamp 1000, nonce `00`). If
    /// this changes, the exporter rejects every session.
    #[test]
    fn mac_matches_atomic_usb() {
        let hello = Hello {
            protocol: PROTOCOL.into(),
            device: "dev".into(),
            claim: ClaimRef {
                namespace: "default".into(),
                name: "usb-claim".into(),
                uid: "4f0c".into(),
            },
            timestamp: 1000,
            nonce: "00".into(),
            mac: String::new(),
        };
        let mac = hex::encode(hello.mac_for(b"secret").finalize().into_bytes());
        assert_eq!(mac, include_str!("../tests/atomic-usb-mac.txt").trim());
    }

    #[tokio::test]
    async fn rejection_carries_the_reason() {
        let (mut client, mut server) = tokio::io::duplex(4096);
        let exporter = tokio::spawn(async move {
            let hello: Hello = read_line(&mut server).await.unwrap();
            assert!(hello.mac_is_valid(b"k"));
            write_line(
                &mut server,
                &Reply {
                    ok: false,
                    error: Some("device is leased to claim a/b".into()),
                },
            )
            .await
            .unwrap();
        });
        let hello = Hello::new(
            b"k",
            "dev",
            ClaimRef {
                namespace: "n".into(),
                name: "c".into(),
                uid: "u".into(),
            },
            1,
        );
        assert_eq!(
            handshake(&mut client, &hello).await,
            Err("device is leased to claim a/b".into())
        );
        exporter.await.unwrap();
    }
}
