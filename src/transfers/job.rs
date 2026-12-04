//! The work behind a single transfer. Runs on the I/O runtime and reports
//! progress through a shared [`Meter`].

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU8, AtomicU64, Ordering};

use futures::StreamExt;
use reqwest::StatusCode;
use reqwest::header::RANGE;
use tokio::io::{AsyncWriteExt, BufWriter};
use tokio::sync::Semaphore;

use crate::api::{self, Client, Entry, Error, Result, oss, upload};

#[derive(Debug, Clone)]
pub enum Job {
    Download { entry: Entry, dest: PathBuf },
    Upload { path: PathBuf, folder: String, size: u64 },
}

#[derive(Debug, Clone)]
pub enum Outcome {
    Saved(PathBuf),
    Uploaded,
    Instant,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Phase {
    Queued,
    Hashing,
    Transferring,
}

/// Progress shared between a running job and the UI.
#[derive(Default)]
pub struct Meter {
    phase: AtomicU8,
    bytes: Arc<AtomicU64>,
}

impl Meter {
    pub fn phase(&self) -> Phase {
        match self.phase.load(Ordering::Relaxed) {
            0 => Phase::Queued,
            1 => Phase::Hashing,
            _ => Phase::Transferring,
        }
    }

    pub fn bytes(&self) -> u64 {
        self.bytes.load(Ordering::Relaxed)
    }

    fn enter(&self, phase: Phase) {
        self.bytes.store(0, Ordering::Relaxed);
        self.phase.store(phase as u8, Ordering::Relaxed);
    }
}

impl Job {
    pub fn name(&self) -> String {
        match self {
            Self::Download { entry, .. } => entry.name.clone(),
            Self::Upload { path, .. } => file_name(path),
        }
    }

    pub fn size(&self) -> u64 {
        match self {
            Self::Download { entry, .. } => entry.size,
            Self::Upload { size, .. } => *size,
        }
    }

    pub fn is_upload(&self) -> bool {
        matches!(self, Self::Upload { .. })
    }

    /// Waits for a free slot, then performs the transfer.
    pub async fn run(self, client: Client, meter: Arc<Meter>, slots: Arc<Semaphore>) -> Result<Outcome> {
        let _slot = slots
            .acquire_owned()
            .await
            .map_err(|error| Error::Local(error.to_string()))?;
        match self {
            Self::Download { entry, dest } => {
                meter.enter(Phase::Transferring);
                download(&client, &entry, &dest, &meter.bytes).await
            }
            Self::Upload { path, folder, .. } => upload(&client, &path, &folder, &meter).await,
        }
    }
}

async fn download(client: &Client, entry: &Entry, dest: &Path, bytes: &AtomicU64) -> Result<Outcome> {
    let partial = PathBuf::from(format!("{}.part", dest.display()));
    let resume_from = tokio::fs::metadata(&partial).await.map_or(0, |meta| meta.len());

    if !(resume_from == entry.size && resume_from > 0) {
        let url = client.download_url(&entry.pick_code).await?;
        if let Some(dir) = dest.parent() {
            tokio::fs::create_dir_all(dir).await?;
        }
        let mut request = api::http().get(&url);
        if resume_from > 0 && resume_from < entry.size {
            request = request.header(RANGE, format!("bytes={resume_from}-"));
        }
        let response = request.send().await?.error_for_status()?;
        let resumed = response.status() == StatusCode::PARTIAL_CONTENT;
        let file = if resumed {
            tokio::fs::OpenOptions::new().append(true).open(&partial).await?
        } else {
            tokio::fs::File::create(&partial).await?
        };
        bytes.store(if resumed { resume_from } else { 0 }, Ordering::Relaxed);

        let mut writer = BufWriter::with_capacity(1 << 20, file);
        let mut body = response.bytes_stream();
        while let Some(chunk) = body.next().await {
            let chunk = chunk?;
            writer.write_all(&chunk).await?;
            bytes.fetch_add(chunk.len() as u64, Ordering::Relaxed);
        }
        writer.flush().await?;
        writer.into_inner().sync_all().await?;
    }

    let target = available(dest);
    tokio::fs::rename(&partial, &target).await?;
    bytes.store(entry.size, Ordering::Relaxed);
    Ok(Outcome::Saved(target))
}

async fn upload(client: &Client, path: &Path, folder: &str, meter: &Meter) -> Result<Outcome> {
    let size = tokio::fs::metadata(path).await?.len();
    let name = file_name(path);

    meter.enter(Phase::Hashing);
    let digest = {
        let (path, bytes) = (path.to_path_buf(), meter.bytes.clone());
        blocking(move || upload::digest(&path, &bytes).map_err(Error::from)).await?
    };

    let mut init = client.upload_init(&name, size, folder, &digest, None).await?;
    for _ in 0..3 {
        if !init.needs_signature() {
            break;
        }
        let (path, range) = (path.to_path_buf(), init.sign_check.clone());
        let value = blocking(move || upload::range_sha1(&path, &range)).await?;
        let key = init.sign_key.clone();
        init = client.upload_init(&name, size, folder, &digest, Some((&key, &value))).await?;
    }
    if init.is_instant() {
        return Ok(Outcome::Instant);
    }
    if init.status != 1 || init.object.is_empty() {
        return Err(Error::Local(format!("上传调度失败（status {}）", init.status)));
    }

    meter.enter(Phase::Transferring);
    let (endpoint, credentials) = client.upload_credentials().await?;
    oss::upload(path, size, &init.target(&endpoint), &credentials, &meter.bytes).await?;
    Ok(Outcome::Uploaded)
}

async fn blocking<T: Send + 'static>(work: impl FnOnce() -> Result<T> + Send + 'static) -> Result<T> {
    tokio::task::spawn_blocking(work)
        .await
        .map_err(|error| Error::Local(error.to_string()))?
}

/// `dest`, or `name (n).ext` when `dest` already exists.
fn available(dest: &Path) -> PathBuf {
    if !dest.exists() {
        return dest.to_path_buf();
    }
    let stem = dest.file_stem().unwrap_or_default().to_string_lossy();
    let extension = dest
        .extension()
        .map(|extension| format!(".{}", extension.to_string_lossy()))
        .unwrap_or_default();
    (1..)
        .map(|n| dest.with_file_name(format!("{stem} ({n}){extension}")))
        .find(|candidate| !candidate.exists())
        .expect("unbounded search")
}

pub fn file_name(path: &Path) -> String {
    path.file_name()
        .map_or_else(|| path.display().to_string(), |name| name.to_string_lossy().into_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn picks_a_free_name() {
        let dir = std::env::temp_dir().join("pan115-available-test");
        std::fs::create_dir_all(&dir).unwrap();
        let taken = dir.join("report.pdf");
        std::fs::write(&taken, b"x").unwrap();
        assert_eq!(available(&taken), dir.join("report (1).pdf"));
        assert_eq!(available(&dir.join("new.txt")), dir.join("new.txt"));
        std::fs::remove_dir_all(dir).unwrap();
    }
}
