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
