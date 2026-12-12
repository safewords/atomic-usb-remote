//! Which computers may use the gateway, and which devices each may attach.
//!
//! The file is YAML, normally a mounted Secret, and is read again whenever it changes, so adding a
//! computer needs no restart:
//!
//! ```yaml
//! computers:
//!   - name: office-mac
//!     # sha256 of the token, hex: `printf %s "$TOKEN" | sha256sum`
//!     tokenSha256: 9f86d081884c7d659a2feaa0c55ad015a3bf4f1b2b0b822cd15d6c15b0f00a08
//!     devices: ["*"]               # UsbDevice names; `*` matches any run of characters
//! ```
//!
//! Only hashes are stored, so reading the Secret does not hand out tokens.

use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::SystemTime;

use serde::Deserialize;
use sha2::{Digest, Sha256};

#[derive(Clone, Debug, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct Computer {
    pub name: String,
    pub token_sha256: String,
    /// `UsbDevice` names this computer may attach; `*` matches any run of characters.
    #[serde(default = "nothing")]
    pub devices: Vec<String>,
}

/// A computer listed without `devices` may list nothing and attach nothing: access is granted,
/// never assumed.
fn nothing() -> Vec<String> {
    Vec::new()
}

#[derive(Clone, Debug, Default, Deserialize)]
struct File {
    #[serde(default)]
    computers: Vec<Computer>,
}

impl Computer {
    pub fn may_use(&self, device: &str) -> bool {
        self.devices.iter().any(|pattern| glob(pattern, device))
    }
}

pub struct Computers {
    path: PathBuf,
    cache: Mutex<(Option<SystemTime>, Vec<Computer>)>,
}

impl Computers {
    pub fn new(path: PathBuf) -> anyhow::Result<Self> {
        let this = Self {
            path,
            cache: Mutex::new((None, Vec::new())),
        };
        this.reload()?;
        Ok(this)
    }

    fn reload(&self) -> anyhow::Result<()> {
        let modified = std::fs::metadata(&self.path).and_then(|m| m.modified()).ok();
        let mut cache = self.cache.lock().unwrap();
        if cache.0.is_some() && cache.0 == modified {
            return Ok(());
        }
        let computers = load(&self.path)?;
        *cache = (modified, computers);
        Ok(())
    }

    /// The computer a bearer token belongs to.
    pub fn authenticate(&self, token: &str) -> Option<Computer> {
        if let Err(err) = self.reload() {
            // Keep serving with the last good file rather than locking everyone out.
            tracing::warn!("reading the computers file: {err:#}");
        }
        let digest = hex::encode(Sha256::digest(token.as_bytes()));
        let cache = self.cache.lock().unwrap();
        // Compare against every entry so the time taken does not say which one matched.
        let mut found = None;
        for computer in &cache.1 {
            if constant_time_eq(computer.token_sha256.to_ascii_lowercase().as_bytes(), digest.as_bytes()) {
                found = Some(computer.clone());
            }
        }
        found
    }
}

fn load(path: &Path) -> anyhow::Result<Vec<Computer>> {
    let text = std::fs::read_to_string(path).map_err(|e| anyhow::anyhow!("{}: {e}", path.display()))?;
    let file: File = serde_yaml::from_str(&text).map_err(|e| anyhow::anyhow!("{}: {e}", path.display()))?;
    for c in &file.computers {
        anyhow::ensure!(
            c.token_sha256.len() == 64 && hex::decode(&c.token_sha256).is_ok(),
            "computer {}: tokenSha256 must be 64 hex digits",
            c.name
        );
        anyhow::ensure!(!c.name.is_empty(), "a computer has no name");
    }
    Ok(file.computers)
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len() && a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

/// `*` matches any run of characters; everything else matches itself.
pub fn glob(pattern: &str, text: &str) -> bool {
    let parts: Vec<&str> = pattern.split('*').collect();
    if parts.len() == 1 {
        return pattern == text;
    }
    let (first, last) = (parts[0], parts[parts.len() - 1]);
    if !text.starts_with(first) || text.len() < first.len() + last.len() || !text.ends_with(last) {
        return false;
    }
    let mut rest = &text[first.len()..text.len() - last.len()];
    for part in &parts[1..parts.len() - 1] {
        match rest.find(part) {
            Some(at) => rest = &rest[at + part.len()..],
            None => return false,
        }
    }
    true
}

#[cfg(test)]
mod tests {
    use std::io::Write;

    use super::*;

    #[test]
    fn globs() {
        assert!(glob("*", "usb-04f9-0042-abc"));
        assert!(glob("usb-04f9-*", "usb-04f9-0042-abc"));
        assert!(!glob("usb-04f9-*", "usb-03f0-0042-abc"));
        assert!(glob("*-abc", "usb-04f9-0042-abc"));
        assert!(glob("usb-*-0042-*", "usb-04f9-0042-abc"));
        assert!(!glob("usb-*-0043-*", "usb-04f9-0042-abc"));
        assert!(glob("exact", "exact") && !glob("exact", "exactly"));
        assert!(!glob("ab*ba", "aba"), "prefix and suffix must not overlap");
    }

    #[test]
    fn tokens_are_checked_against_hashes_and_the_file_is_reloaded() {
        let mut file = tempfile::NamedTempFile::new().unwrap();
        let hash = hex::encode(Sha256::digest(b"office-token"));
        write!(
            file,
            "computers:\n  - name: office-mac\n    tokenSha256: {hash}\n    devices: [\"usb-04f9-*\"]\n"
        )
        .unwrap();
        let computers = Computers::new(file.path().to_path_buf()).unwrap();
        let c = computers.authenticate("office-token").unwrap();
        assert_eq!(c.name, "office-mac");
        assert!(c.may_use("usb-04f9-0042-x") && !c.may_use("usb-03f0-1"));
        assert!(computers.authenticate("wrong").is_none());
        assert!(computers.authenticate("").is_none());

        // A rewritten file takes effect (mtime granularity can be a second).
        std::thread::sleep(std::time::Duration::from_millis(1100));
        let hash2 = hex::encode(Sha256::digest(b"other"));
        std::fs::write(
            file.path(),
            format!("computers:\n  - name: den-pc\n    tokenSha256: {hash2}\n    devices: [\"*\"]\n"),
        )
        .unwrap();
        assert!(computers.authenticate("office-token").is_none());
        assert!(computers.authenticate("other").unwrap().may_use("anything"));
    }

    #[test]
    fn malformed_hashes_are_rejected() {
        let mut file = tempfile::NamedTempFile::new().unwrap();
        write!(file, "computers:\n  - name: x\n    tokenSha256: plaintext-token\n").unwrap();
        assert!(Computers::new(file.path().to_path_buf()).is_err());
    }
}
