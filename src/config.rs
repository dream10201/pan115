//! Persistent settings. Every write re-reads the file so concurrent updates
//! (e.g. token rotation from a background request) are never lost.

use std::path::PathBuf;
use std::sync::Mutex;
use std::{fs, io};

use serde::{Deserialize, Serialize};

use crate::api::Tokens;

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Config {
    pub app_id: String,
    pub tokens: Option<Tokens>,
    pub download_dir: Option<PathBuf>,
    pub dark: bool,
    pub encryption: Encryption,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct Encryption {
    /// Seals encrypted uploads; empty disables encrypted uploads.
    pub password: String,
    /// Earlier passwords, still tried when opening downloads.
    pub retired: Vec<String>,
    /// Base64 Argon2 salt for new uploads, renewed with the password.
    pub salt: String,
    /// Encrypted uploads are archived into one tar instead of sealed one by one.
    pub pack: bool,
    pub auto_decrypt: bool,
}

impl Encryption {
    /// Minimum length of a new password, in characters.
    pub const MIN_PASSWORD: usize = 12;

    /// Replaces the password, keeping the old one for opening earlier uploads and
    /// renewing the key-derivation salt.
    pub fn change_password(&mut self, password: String, salt: String) {
        if password == self.password {
            return;
        }
        let old = std::mem::replace(&mut self.password, password);
        self.retired.retain(|retired| *retired != self.password && *retired != old);
        if !old.is_empty() {
            self.retired.insert(0, old);
        }
        self.salt = salt;
    }
}

impl Default for Encryption {
    fn default() -> Self {
        Self {
            password: String::new(),
            retired: Vec::new(),
            salt: String::new(),
            pack: false,
            auto_decrypt: true,
        }
    }
}

static LOCK: Mutex<()> = Mutex::new(());

impl Config {
    pub fn load() -> Self {
        let _guard = LOCK.lock().unwrap_or_else(|poison| poison.into_inner());
        Self::read().unwrap_or_default()
    }

    pub fn update(change: impl FnOnce(&mut Self)) -> io::Result<()> {
        let _guard = LOCK.lock().unwrap_or_else(|poison| poison.into_inner());
        let mut config = Self::read().unwrap_or_default();
        change(&mut config);
        config.write()
    }

    pub fn download_dir(&self) -> PathBuf {
        self.download_dir
            .clone()
            .or_else(|| directories::UserDirs::new()?.download_dir().map(PathBuf::from))
            .or_else(|| directories::UserDirs::new().map(|dirs| dirs.home_dir().to_path_buf()))
            .unwrap_or_else(|| PathBuf::from("."))
    }

    fn path() -> io::Result<PathBuf> {
        directories::ProjectDirs::from("", "", "pan115")
            .map(|dirs| dirs.config_dir().join("config.json"))
            .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "no config directory"))
    }

    fn read() -> io::Result<Self> {
        let bytes = fs::read(Self::path()?)?;
        serde_json::from_slice(&bytes).map_err(io::Error::other)
    }

    fn write(&self) -> io::Result<()> {
        let path = Self::path()?;
        if let Some(dir) = path.parent() {
            fs::create_dir_all(dir)?;
        }
        let staging = path.with_extension("json.tmp");
        let json = serde_json::to_vec_pretty(self).map_err(io::Error::other)?;
        write_private(&staging, &json)?;
        fs::rename(staging, path)
    }
}

#[cfg(unix)]
fn write_private(path: &std::path::Path, bytes: &[u8]) -> io::Result<()> {
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt;
    fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .open(path)?
        .write_all(bytes)
}

#[cfg(not(unix))]
fn write_private(path: &std::path::Path, bytes: &[u8]) -> io::Result<()> {
    fs::write(path, bytes)
}

#[cfg(test)]
mod tests {
    use super::Encryption;

    #[test]
    fn retires_changed_passwords() {
        let mut encryption = Encryption::default();
        encryption.change_password("first password".into(), "s1".into());
        encryption.change_password("second password".into(), "s2".into());
        encryption.change_password("first password".into(), "s3".into());
        assert_eq!(encryption.password, "first password");
        assert_eq!(encryption.retired, ["second password"]);
        assert_eq!(encryption.salt, "s3");
        encryption.change_password("first password".into(), "s4".into());
        assert_eq!(encryption.salt, "s3");
    }
}
