//! Talking to the gateway: listing devices, and the attach WebSocket turned into a byte stream
//! that carries usbredir.

use std::time::Duration;

use anyhow::Context;
use api::{AttachEvent, DeviceList, DeviceSummary, ErrorCode};
use futures::{SinkExt, StreamExt};
use tokio::io::{AsyncReadExt, AsyncWriteExt, DuplexStream};
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;

use crate::config::Config;

/// Plain HTTP would send the token in the clear, so it is allowed only to this computer itself
/// (for testing against a local gateway).
pub fn check_url(base: &str) -> Result<(), String> {
    if base.starts_with("https://") {
        return Ok(());
    }
    let host = base
        .strip_prefix("http://")
        .map(|rest| rest.split(['/', '?']).next().unwrap_or(""));
    let loopback = host.is_some_and(|h| {
        let h = h
            .rsplit_once(':')
            .filter(|(_, p)| p.parse::<u16>().is_ok())
            .map_or(h, |(h, _)| h);
        matches!(h, "localhost" | "127.0.0.1" | "[::1]")
    });
    if loopback {
        Ok(())
    } else {
        Err(format!("gateway URL {base:?} must start with https://"))
    }
}

pub async fn list(config: &Config) -> anyhow::Result<Vec<DeviceSummary>> {
    config.require_login()?;
    check_url(&config.gateway).map_err(anyhow::Error::msg)?;
    let url = format!("{}/v1/devices", config.gateway.trim_end_matches('/'));
    let tls = crate::tls::client_config(&config.fingerprint)?;
    let response = reqwest::Client::builder()
        .use_preconfigured_tls((*tls).clone())
        .build()?
        .get(&url)
        .bearer_auth(&config.token)
        .timeout(Duration::from_secs(30))
        .send()
        .await
        .with_context(|| format!("GET {url}"))?;
    let status = response.status();
    if !status.is_success() {
        let body = response.text().await.unwrap_or_default();
        let message = serde_json::from_str::<api::ApiError>(&body)
            .map(|e| e.error)
            .unwrap_or(body);
        anyhow::bail!("gateway answered {status}: {message}");
    }
    Ok(response.json::<DeviceList>().await?.devices)
}

#[derive(Debug, thiserror::Error)]
pub enum AttachError {
    /// Waiting cannot help: no access, no such device, bad token.
    #[error("{0}")]
    Permanent(String),
    #[error("{0}")]
    Retry(String),
}

/// An attached device: its description and the usbredir stream.
pub struct Attached {
    pub device: DeviceSummary,
    pub node: Option<String>,
    pub stream: DuplexStream,
}

/// Opens the attach WebSocket and waits (reporting through `progress`) until the gateway has the
/// device, then hands back the usbredir stream.
pub async fn attach(config: &Config, device: &str, progress: impl Fn(String)) -> Result<Attached, AttachError> {
    let base = config.gateway.trim_end_matches('/');
    check_url(base).map_err(AttachError::Permanent)?;
    let ws_base = if let Some(rest) = base.strip_prefix("https://") {
        format!("wss://{rest}")
    } else if let Some(rest) = base.strip_prefix("http://") {
        format!("ws://{rest}")
    } else {
        return Err(AttachError::Permanent(format!(
            "gateway URL {base:?} must start with https://"
        )));
    };
    let mut request = format!("{ws_base}/v1/devices/{device}/attach")
        .into_client_request()
        .map_err(|e| AttachError::Permanent(e.to_string()))?;
    request.headers_mut().insert(
        "Authorization",
        format!("Bearer {}", config.token)
            .parse()
            .map_err(|_| AttachError::Permanent("the token is not a valid header value".into()))?,
    );
    let tls = crate::tls::client_config(&config.fingerprint).map_err(|e| AttachError::Permanent(format!("{e:#}")))?;
    let connector = tokio_tungstenite::Connector::Rustls(tls);
    let connecting = tokio_tungstenite::connect_async_tls_with_config(request, None, false, Some(connector));
    let (mut ws, _) = connecting.await.map_err(|e| match e {
        tokio_tungstenite::tungstenite::Error::Http(r) if matches!(r.status().as_u16(), 401 | 403 | 404) => {
            let body = r
                .body()
                .as_deref()
                .and_then(|b| serde_json::from_slice::<api::ApiError>(b).ok())
                .map(|e| e.error)
                .unwrap_or_default();
            AttachError::Permanent(format!("gateway refused ({}): {body}", r.status()))
        }
        other => AttachError::Retry(format!("connecting to the gateway: {other}")),
    })?;

    loop {
        match ws.next().await {
            Some(Ok(Message::Text(text))) => match serde_json::from_str::<AttachEvent>(&text) {
                Ok(AttachEvent::Waiting { message }) => progress(message),
                Ok(AttachEvent::Attached { device, node }) => {
                    return Ok(Attached {
                        device: *device,
                        node,
                        stream: bridge(ws),
                    });
                }
                Ok(AttachEvent::Failed { code, error }) => {
                    return Err(if code.retryable() || code == ErrorCode::NotFound {
                        // A device that is not published right now may be plugged in later.
                        AttachError::Retry(error)
                    } else {
                        AttachError::Permanent(error)
                    });
                }
                Err(err) => {
                    return Err(AttachError::Retry(format!(
                        "unexpected message from the gateway: {err}"
                    )));
                }
            },
            Some(Ok(Message::Ping(_) | Message::Pong(_))) => {}
            Some(Ok(other)) => {
                return Err(AttachError::Retry(format!(
                    "unexpected frame before attaching: {other:?}"
                )));
            }
            Some(Err(err)) => return Err(AttachError::Retry(format!("gateway connection: {err}"))),
            None => return Err(AttachError::Retry("the gateway closed the connection".into())),
        }
    }
}

/// Binary frames to and from an in-memory stream, which the usbredir guest reads and writes.
fn bridge<S>(ws: tokio_tungstenite::WebSocketStream<S>) -> DuplexStream
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + Send + 'static,
{
    let (local, mut remote) = tokio::io::duplex(1 << 20);
    tokio::spawn(async move {
        let (mut tx, mut rx) = ws.split();
        let mut buf = vec![0u8; 64 * 1024];
        loop {
            tokio::select! {
                frame = rx.next() => match frame {
                    Some(Ok(Message::Binary(b))) => {
                        if remote.write_all(&b).await.is_err() {
                            break;
                        }
                    }
                    Some(Ok(Message::Close(_))) | None | Some(Err(_)) => break,
                    // tungstenite answers pings itself.
                    Some(Ok(_)) => {}
                },
                read = remote.read(&mut buf) => match read {
                    Ok(0) | Err(_) => break,
                    Ok(n) => {
                        if tx.send(Message::Binary(buf[..n].to_vec().into())).await.is_err() {
                            break;
                        }
                    }
                },
            }
        }
        let _ = tx.send(Message::Close(None)).await;
    });
    local
}

#[cfg(test)]
mod tests {
    use super::check_url;

    #[test]
    fn plain_http_only_to_loopback() {
        assert!(check_url("https://usb.example.com").is_ok());
        assert!(check_url("http://127.0.0.1:8080").is_ok());
        assert!(check_url("http://localhost").is_ok());
        assert!(check_url("http://[::1]:80/").is_ok());
        assert!(check_url("http://usb.example.com").is_err());
        assert!(check_url("http://127.0.0.1.evil.com").is_err());
        assert!(check_url("ftp://x").is_err());
    }
}
