//! Where devices come from. In the cluster that is atomic-usb ([`crate::kube_backend`]); tests plug
//! in a simulated device instead.

use std::future::Future;
use std::time::Duration;

use api::DeviceSummary;
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::sync::mpsc;

pub trait Duplex: AsyncRead + AsyncWrite + Send + Unpin + 'static {}
impl<T: AsyncRead + AsyncWrite + Send + Unpin + 'static> Duplex for T {}

/// A leased device whose usbredir stream is open. Dropping it ends the session and gives the
/// device back (deletes the claim).
pub struct Session {
    /// The usbredir host's side of the stream (atomic-usb's exporter, past its handshake).
    pub stream: Box<dyn Duplex>,
    pub device: DeviceSummary,
    pub _release: Option<Box<dyn Send + Sync>>,
}

#[derive(Debug, thiserror::Error)]
pub enum OpenError {
    #[error("no device named {0}")]
    NotFound(String),
    /// Someone else holds it; worth waiting for.
    #[error("{0}")]
    Busy(String),
    /// Unplugged or its node is unreachable; worth waiting for.
    #[error("{0}")]
    Unavailable(String),
    /// Will not get better by waiting.
    #[error("{0}")]
    Failed(String),
}

impl OpenError {
    pub fn code(&self) -> api::ErrorCode {
        match self {
            OpenError::NotFound(_) => api::ErrorCode::NotFound,
            OpenError::Busy(_) => api::ErrorCode::Busy,
            OpenError::Unavailable(_) => api::ErrorCode::Unavailable,
            OpenError::Failed(_) => api::ErrorCode::Internal,
        }
    }
}

pub trait Backend: Send + Sync + 'static {
    /// Every device published in the cluster.
    fn devices(&self) -> impl Future<Output = anyhow::Result<Vec<DeviceSummary>>> + Send;

    /// Leases `name` for `computer` and opens its usbredir stream, waiting up to `wait` (or for as
    /// long as the future is polled) for whoever holds it, and sending what it is waiting for to
    /// `progress` whenever that changes.
    fn open(
        &self,
        name: &str,
        computer: &str,
        wait: Option<Duration>,
        progress: &mpsc::UnboundedSender<String>,
    ) -> impl Future<Output = Result<Session, OpenError>> + Send;
}
