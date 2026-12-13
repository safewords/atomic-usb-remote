//! TLS to the gateway.
//!
//! A gateway on a public hostname has a certificate the operating system trusts, and is checked
//! the usual way. A gateway on the LAN (`https://usb.local`) has a self-signed certificate, so the
//! agent pins it instead: `login` shows its SHA-256 fingerprint, the person logging in compares it
//! with the one the cluster reports, and from then on only that exact certificate is accepted.

use std::sync::{Arc, Mutex, Once};

use anyhow::Context;
use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::crypto::{CryptoProvider, verify_tls12_signature, verify_tls13_signature};
use rustls::pki_types::{CertificateDer, ServerName, UnixTime};
use rustls::{ClientConfig, DigitallySignedStruct, SignatureScheme};
use sha2::{Digest, Sha256};

fn provider() -> Arc<CryptoProvider> {
    static INSTALL: Once = Once::new();
    INSTALL.call_once(|| {
        // ring, as the gateway uses: no C toolchain beyond the platform's own on Windows.
        #[allow(
            deprecated,
            reason = "ring lacks post-quantum key exchange; the pinned LAN case does not need it"
        )]
        let provider = rustls::crypto::ring::default_provider();
        let _ = provider.install_default();
    });
    CryptoProvider::get_default().expect("installed above").clone()
}

/// `AB:CD:…` (64 hex digits), as `openssl x509 -fingerprint -sha256` prints it.
pub fn fingerprint_of(cert: &[u8]) -> String {
    let hex = hex::encode_upper(Sha256::digest(cert));
    hex.as_bytes()
        .chunks(2)
        .map(|c| std::str::from_utf8(c).unwrap())
        .collect::<Vec<_>>()
        .join(":")
}

/// Accepts `AB:CD:…`, `abcd…`, with or without a `sha256:`/`SHA256 Fingerprint=` prefix.
pub fn normalize(fingerprint: &str) -> Option<String> {
    let tail = fingerprint.rsplit(['=', ' ']).next().unwrap_or(fingerprint);
    let tail = tail.strip_prefix("sha256:").unwrap_or(tail);
    let hex: String = tail
        .chars()
        .filter(|c| *c != ':')
        .collect::<String>()
        .to_ascii_uppercase();
    (hex.len() == 64 && hex.chars().all(|c| c.is_ascii_hexdigit())).then(|| {
        hex.as_bytes()
            .chunks(2)
            .map(|c| std::str::from_utf8(c).unwrap())
            .collect::<Vec<_>>()
            .join(":")
    })
}

/// The TLS settings for talking to the gateway: pinned to `fingerprint` when there is one,
/// otherwise the operating system's trust store.
pub fn client_config(fingerprint: &str) -> anyhow::Result<Arc<ClientConfig>> {
    let provider = provider();
    let config = if fingerprint.is_empty() {
        use rustls_platform_verifier::ConfigVerifierExt;
        ClientConfig::with_platform_verifier().context("loading the system's trusted certificates")?
    } else {
        let wanted = normalize(fingerprint).context("the configured gateway fingerprint is malformed")?;
        ClientConfig::builder_with_provider(provider.clone())
            .with_safe_default_protocol_versions()?
            .dangerous()
            .with_custom_certificate_verifier(Arc::new(Pinned {
                wanted: Some(wanted),
                seen: Mutex::default(),
                provider,
            }))
            .with_no_client_auth()
    };
    Ok(Arc::new(config))
}

/// Connects to `host:port` and returns the fingerprint of the certificate it presents, accepting
/// whatever it is (for `login` to show, never for sending anything).
pub async fn peek_fingerprint(host: &str, port: u16) -> anyhow::Result<String> {
    let provider = provider();
    let verifier = Arc::new(Pinned {
        wanted: None,
        seen: Mutex::default(),
        provider: provider.clone(),
    });
    let config = ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()?
        .dangerous()
        .with_custom_certificate_verifier(verifier.clone())
        .with_no_client_auth();
    let tcp = tokio::net::TcpStream::connect((host, port))
        .await
        .with_context(|| format!("connecting to {host}:{port}"))?;
    let name = ServerName::try_from(host.to_string()).context("gateway host name")?;
    tokio_rustls::TlsConnector::from(Arc::new(config))
        .connect(name, tcp)
        .await
        .with_context(|| format!("TLS handshake with {host}:{port}"))?;
    let seen = verifier.seen.lock().unwrap().clone();
    seen.context("the gateway presented no certificate")
}

/// For an `https://` gateway whose certificate the system does not trust (a self-signed one on
/// the LAN): the certificate's fingerprint, to show before pinning it. `None` when the system
/// trusts it, or the gateway is not `https://`.
pub async fn untrusted_fingerprint(gateway: &str) -> anyhow::Result<Option<String>> {
    let Some(rest) = gateway.strip_prefix("https://") else {
        return Ok(None);
    };
    let authority = rest.split('/').next().unwrap_or(rest);
    let (host, port) = match authority.rsplit_once(':') {
        Some((h, p)) if p.parse::<u16>().is_ok() => (h.to_string(), p.parse().unwrap()),
        _ => (authority.to_string(), 443),
    };
    let system = client_config("")?;
    let tcp = tokio::net::TcpStream::connect((host.as_str(), port))
        .await
        .with_context(|| format!("connecting to {host}:{port}"))?;
    let name = ServerName::try_from(host.clone()).context("gateway host name")?;
    if tokio_rustls::TlsConnector::from(system)
        .connect(name, tcp)
        .await
        .is_ok()
    {
        return Ok(None);
    }
    peek_fingerprint(&host, port).await.map(Some)
}

/// Accepts exactly one certificate (by SHA-256 of its DER), or with `wanted: None` anything,
/// remembering what it saw. Handshake signatures are still verified, so whoever answers holds the
/// certificate's private key.
#[derive(Debug)]
struct Pinned {
    wanted: Option<String>,
    seen: Mutex<Option<String>>,
    provider: Arc<CryptoProvider>,
}

impl ServerCertVerifier for Pinned {
    fn verify_server_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _server_name: &ServerName<'_>,
        _ocsp: &[u8],
        _now: UnixTime,
    ) -> Result<ServerCertVerified, rustls::Error> {
        let got = fingerprint_of(end_entity);
        *self.seen.lock().unwrap() = Some(got.clone());
        match &self.wanted {
            Some(wanted) if *wanted != got => Err(rustls::Error::General(format!(
                "the gateway's certificate changed: expected {wanted}, got {got}. If the gateway was reinstalled, log in again"
            ))),
            _ => Ok(ServerCertVerified::assertion()),
        }
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        verify_tls12_signature(message, cert, dss, &self.provider.signature_verification_algorithms)
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        verify_tls13_signature(message, cert, dss, &self.provider.signature_verification_algorithms)
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.provider.signature_verification_algorithms.supported_schemes()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fingerprints_normalize() {
        let fp = fingerprint_of(b"certificate");
        assert_eq!(fp.len(), 95);
        assert_eq!(normalize(&fp).as_deref(), Some(fp.as_str()));
        let plain = fp.replace(':', "").to_lowercase();
        assert_eq!(normalize(&plain).as_deref(), Some(fp.as_str()));
        assert_eq!(
            normalize(&format!("sha256 Fingerprint={fp}")).as_deref(),
            Some(fp.as_str())
        );
        assert_eq!(normalize(&format!("sha256:{plain}")).as_deref(), Some(fp.as_str()));
        assert_eq!(normalize("abcd"), None);
    }
}
