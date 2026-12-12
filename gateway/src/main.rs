//! atomic-usb-remote gateway: lets computers outside the cluster attach USB devices that
//! atomic-usb publishes, as if they were plugged in locally.

use atomic_usb_remote_gateway::{auth, http, kube_backend};

use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use anyhow::Context;
use clap::Parser;
use tracing::info;

#[derive(Parser, Debug)]
#[command(version, about)]
struct Args {
    #[arg(long, env = "GATEWAY_LISTEN", default_value = "0.0.0.0:8080")]
    listen: SocketAddr,
    /// Namespace the gateway runs in; its claims are created there.
    #[arg(long, env = "POD_NAMESPACE")]
    namespace: String,
    #[arg(long, env = "POD_NAME")]
    pod_name: Option<String>,
    #[arg(long, env = "POD_UID")]
    pod_uid: Option<String>,
    /// atomic-usb's pre-shared key (its `<release>-psk` Secret).
    #[arg(long, env = "ATOMIC_USB_PSK_FILE", default_value = "/etc/atomic-usb/psk")]
    psk_file: PathBuf,
    /// Which computers may attach which devices (see `auth.rs`).
    #[arg(
        long,
        env = "GATEWAY_COMPUTERS_FILE",
        default_value = "/etc/atomic-usb-remote/computers.yaml"
    )]
    computers_file: PathBuf,
    #[arg(long, env = "GATEWAY_LOG_FORMAT", default_value = "text")]
    log_format: String,
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let args = Args::parse();
    let filter = tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| "info".into());
    if args.log_format == "json" {
        tracing_subscriber::fmt().json().with_env_filter(filter).init();
    } else {
        tracing_subscriber::fmt().with_env_filter(filter).init();
    }

    let client = kube::Client::try_default()
        .await
        .context("connecting to the API server")?;
    let backend = kube_backend::KubeBackend::new(
        client,
        kube_backend::KubeConfig {
            namespace: args.namespace.clone(),
            psk_file: args.psk_file.clone(),
            pod_name: args.pod_name.clone(),
            pod_uid: args.pod_uid.clone(),
        },
    );
    backend
        .delete_stale_claims()
        .await
        .context("deleting claims left by a previous run")?;
    let app = Arc::new(http::App {
        backend,
        computers: auth::Computers::new(args.computers_file.clone())?,
        ping_every: Duration::from_secs(25),
    });

    let listener = tokio::net::TcpListener::bind(args.listen).await?;
    info!(listen = %args.listen, namespace = %args.namespace, "gateway listening");
    axum::serve(listener, http::router(app))
        .with_graceful_shutdown(async {
            let mut term = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()).expect("SIGTERM");
            tokio::select! { _ = term.recv() => {}, _ = tokio::signal::ctrl_c() => {} }
        })
        .await?;
    Ok(())
}
