//! The agent's configuration: which gateway, this computer's token, and which devices to keep
//! attached. The service re-reads it every few seconds, so `attach` and `detach` take effect
//! without a restart.

use std::path::{Path, PathBuf};

use anyhow::Context;
use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Config {
    /// e.g. `https://usb.example.com`
    #[serde(default)]
    pub gateway: String,
    #[serde(default)]
    pub token: String,
    /// SHA-256 of the gateway's certificate, pinned at login, for a gateway with a self-signed
    /// certificate (on the LAN). Empty: the system's trust store decides.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub fingerprint: String,
    /// Devices to keep attached, by `UsbDevice` name.
    #[serde(default, rename = "attach")]
    pub attachments: Vec<Attachment>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Attachment {
    pub device: String,
}

/// Where configuration and status live: readable by administrators only, because the token is in
/// there.
pub fn default_dir() -> PathBuf {
    if cfg!(windows) {
        let base = std::env::var_os("ProgramData").unwrap_or_else(|| "C:\\ProgramData".into());
        PathBuf::from(base).join("atomic-usb-remote")
    } else if cfg!(target_os = "macos") {
        PathBuf::from("/Library/Application Support/atomic-usb-remote")
    } else {
        PathBuf::from("/etc/atomic-usb-remote")
    }
}

impl Config {
    pub fn load(path: &Path) -> anyhow::Result<Self> {
        match std::fs::read_to_string(path) {
            Ok(text) => toml::from_str(&text).with_context(|| format!("parsing {}", path.display())),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Self::default()),
            Err(e) => Err(e).with_context(|| format!("reading {}", path.display())),
        }
    }

    /// Writes atomically and restricts the file to administrators.
    pub fn save(&self, path: &Path) -> anyhow::Result<()> {
        let dir = path.parent().context("config path has no directory")?;
        std::fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
        let tmp = path.with_extension("toml.tmp");
        std::fs::write(&tmp, toml::to_string_pretty(self)?).with_context(|| format!("writing {}", tmp.display()))?;
        restrict(&tmp)?;
        std::fs::rename(&tmp, path).with_context(|| format!("replacing {}", path.display()))?;
        Ok(())
    }

    pub fn require_login(&self) -> anyhow::Result<()> {
        anyhow::ensure!(
            !self.gateway.is_empty() && !self.token.is_empty(),
            "not logged in: run `atomic-usb-remote login --gateway URL` first"
        );
        Ok(())
    }
}

#[cfg(unix)]
fn restrict(path: &Path) -> anyhow::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))?;
    Ok(())
}

/// ProgramData lets every user read by default; keep only SYSTEM and Administrators.
#[cfg(windows)]
fn restrict(path: &Path) -> anyhow::Result<()> {
    let status = std::process::Command::new("icacls")
        .arg(path)
        .args([
            "/inheritance:r",
            "/grant:r",
            "*S-1-5-18:F",
            "/grant:r",
            "*S-1-5-32-544:F",
        ])
        .stdout(std::process::Stdio::null())
        .status()
        .context("running icacls")?;
    anyhow::ensure!(status.success(), "icacls could not restrict {}", path.display());
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trips_and_defaults() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("sub/config.toml");
        assert_eq!(Config::load(&path).unwrap(), Config::default());
        let config = Config {
            gateway: "https://usb.example.com".into(),
            token: "t".into(),
            fingerprint: String::new(),
            attachments: vec![Attachment {
                device: "usb-04f9-0042-x".into(),
            }],
        };
        config.save(&path).unwrap();
        assert_eq!(Config::load(&path).unwrap(), config);
        assert!(std::fs::read_to_string(&path).unwrap().contains("[[attach]]"));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(std::fs::metadata(&path).unwrap().permissions().mode() & 0o777, 0o600);
        }
    }
}
