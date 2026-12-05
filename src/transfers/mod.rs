//! Upload and download queue shared by the whole workspace.

mod job;
mod view;

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64;
use gpui_kit::{AsyncApp, Context, EventEmitter, SharedString, Task, WeakEntity};
use tokio::sync::Semaphore;

use crate::api::{Client, Entry, Error};
use crate::config::{Config, Encryption};
use crate::crypt::{self, Keyring, pack};
use crate::runtime;

pub use job::{Job, Outcome, Phase};
use job::{Content, Meter};
pub use view::TransfersView;

const CONCURRENCY: usize = 3;
const TICK: Duration = Duration::from_millis(250);

pub type TransferId = u64;

pub struct Transfers {
    client: Client,
    items: Vec<Transfer>,
    next_id: TransferId,
    slots: Arc<Semaphore>,
    download_dir: PathBuf,
    encryption: Encryption,
    keyring: Arc<Keyring>,
    uploaded_to: Vec<String>,
    ticking: bool,
    _ticker: Option<Task<()>>,
}

pub struct Transfer {
    id: TransferId,
    job: Job,
    status: Status,
    meter: Arc<Meter>,
    speed: f64,
    sample: Option<(Instant, u64)>,
    _task: Option<Task<()>>,
}

#[derive(Debug, Clone)]
pub enum Status {
    Queued,
    Hashing,
    Running,
    Done(Outcome),
    Failed(SharedString),
    Canceled,
}

pub enum TransfersEvent {
    /// The last running upload finished; `folders` received files since the previous one.
    UploadsSettled { folders: Vec<String> },
    /// Links and special files left out of an archive.
    Skipped(usize),
    Failed(Error),
}

impl EventEmitter<TransfersEvent> for Transfers {}

impl Status {
    pub fn is_active(&self) -> bool {
        matches!(self, Self::Queued | Self::Hashing | Self::Running)
    }
}

impl Transfer {
    pub fn id(&self) -> TransferId {
        self.id
    }

    pub fn job(&self) -> &Job {
        &self.job
    }

    pub fn status(&self) -> &Status {
        &self.status
    }

    pub fn bytes(&self) -> u64 {
        match self.status {
            Status::Done(_) => self.job.size(),
            _ => self.meter.bytes(),
        }
    }

    /// Bytes per second, smoothed.
    pub fn speed(&self) -> f64 {
        self.speed
    }

    /// Refreshes status and speed from the meter. Returns whether the job is still active.
    fn sample(&mut self, now: Instant) -> bool {
        if !self.status.is_active() {
            return false;
        }
        let phase = self.meter.phase();
        let bytes = self.meter.bytes();
        let status = match phase {
            Phase::Queued => Status::Queued,
            Phase::Hashing => Status::Hashing,
            Phase::Transferring => Status::Running,
        };
        if std::mem::discriminant(&status) != std::mem::discriminant(&self.status) {
            self.sample = None;
            self.speed = 0.0;
        }
        self.status = status;
        match self.sample {
            Some((at, before)) if (now - at).as_secs_f64() >= 0.75 => {
                let elapsed = (now - at).as_secs_f64();
                let current = bytes.saturating_sub(before) as f64 / elapsed;
                self.speed = if self.speed == 0.0 { current } else { self.speed * 0.6 + current * 0.4 };
                self.sample = Some((now, bytes));
            }
            None => self.sample = Some((now, bytes)),
            Some(_) => {}
        }
        true
    }
}

impl Transfers {
    pub fn new(client: Client, config: &Config) -> Self {
        Self {
            client,
            items: Vec::new(),
            next_id: 0,
            slots: Arc::new(Semaphore::new(CONCURRENCY)),
            download_dir: config.download_dir(),
            keyring: Arc::new(keyring(&config.encryption)),
            encryption: config.encryption.clone(),
            uploaded_to: Vec::new(),
            ticking: false,
            _ticker: None,
        }
    }

    pub fn items(&self) -> &[Transfer] {
        &self.items
    }

    pub fn download_dir(&self) -> &Path {
        &self.download_dir
    }

    pub fn encryption(&self) -> &Encryption {
        &self.encryption
    }

    /// Saves new encryption settings; transfers already running keep the old ones.
    pub fn set_encryption(&mut self, encryption: Encryption, cx: &mut Context<Self>) -> std::io::Result<()> {
        let saved = encryption.clone();
        Config::update(|config| config.encryption = saved)?;
        self.keyring = Arc::new(keyring(&encryption));
        self.encryption = encryption;
        cx.notify();
        Ok(())
    }

    pub fn active_count(&self) -> usize {
        self.items.iter().filter(|item| item.status.is_active()).count()
    }

    pub fn set_download_dir(&mut self, dir: PathBuf, cx: &mut Context<Self>) {
        let saved = dir.clone();
        let _ = Config::update(|config| config.download_dir = Some(saved));
        self.download_dir = dir;
        cx.notify();
    }

    /// Queues downloads; folders are expanded into their files first.
    pub fn download(&mut self, entries: Vec<Entry>, cx: &mut Context<Self>) {
        let dir = self.download_dir.clone();
        let (folders, files): (Vec<_>, Vec<_>) = entries.into_iter().partition(|entry| entry.is_dir);
        self.client.expect_downloads(files.iter().map(|entry| entry.pick_code.clone()));
        self.enqueue(
            files
                .into_iter()
                .map(|entry| Job::Download { dest: dir.join(&entry.name), entry })
                .collect(),
            cx,
        );
        for folder in folders {
            let client = self.client.clone();
            let walk = runtime::spawn(async move { client.walk(&folder).await });
            let dir = dir.clone();
            cx.spawn(async move |this: WeakEntity<Self>, cx: &mut AsyncApp| {
                let result = walk.await;
                this.update(cx, |this, cx| match result {
                    Ok(files) => {
                        this.client.expect_downloads(files.iter().map(|(_, entry)| entry.pick_code.clone()));
                        this.enqueue(
                            files
                                .into_iter()
                                .map(|(path, entry)| Job::Download { dest: dir.join(path), entry })
                                .collect(),
                            cx,
                        );
                    }
                    Err(error) => cx.emit(TransfersEvent::Failed(error)),
                })
                .ok();
            })
            .detach();
        }
    }

    /// Queues uploads into `folder`, returning how many items were skipped. Plain and
    /// one-by-one encrypted uploads take regular files only; encrypted archives take
    /// files and folders and are laid out in the background.
    pub fn upload(&mut self, paths: Vec<PathBuf>, folder: &str, encrypt: bool, cx: &mut Context<Self>) -> usize {
        if encrypt && self.encryption.pack {
            self.upload_pack(paths, folder.to_owned(), cx);
            return 0;
        }
        let mut skipped = 0;
        let jobs = paths
            .into_iter()
            .filter_map(|path| match std::fs::metadata(&path) {
                Ok(meta) if meta.is_file() => Some(Job::Upload {
                    name: job::file_name(&path),
                    size: if encrypt { crypt::sealed_len(meta.len()) } else { meta.len() },
                    content: if encrypt { Content::Sealed(path) } else { Content::Plain(path) },
                    folder: folder.to_owned(),
                }),
                _ => {
                    skipped += 1;
                    None
                }
            })
            .collect();
        self.enqueue(jobs, cx);
        skipped
    }

    fn upload_pack(&mut self, paths: Vec<PathBuf>, folder: String, cx: &mut Context<Self>) {
        let Some(name) = pack_name(&paths) else {
            return;
        };
        let scan = runtime::spawn(async move {
            tokio::task::spawn_blocking(move || pack::Layout::scan(&paths))
                .await
                .map_err(|error| Error::Local(error.to_string()))?
                .map_err(Error::from)
        });
        cx.spawn(async move |this: WeakEntity<Self>, cx: &mut AsyncApp| {
            let result = scan.await;
            this.update(cx, |this, cx| match result {
                Ok((layout, skipped)) => {
                    if skipped > 0 {
                        cx.emit(TransfersEvent::Skipped(skipped));
                    }
                    let size = crypt::sealed_len(layout.len());
                    this.enqueue(vec![Job::Upload { name, content: Content::Pack(Arc::new(layout)), folder, size }], cx);
                }
                Err(error) => cx.emit(TransfersEvent::Failed(error)),
            })
            .ok();
        })
        .detach();
    }

    fn enqueue(&mut self, jobs: Vec<Job>, cx: &mut Context<Self>) {
        if jobs.is_empty() {
            return;
        }
        for job in jobs {
            let id = self.next_id;
            self.next_id += 1;
            let mut transfer = Transfer {
                id,
                job,
                status: Status::Queued,
                meter: Arc::default(),
                speed: 0.0,
                sample: None,
                _task: None,
            };
            self.start(&mut transfer, cx);
            self.items.push(transfer);
        }
        self.ensure_ticking(cx);
        cx.notify();
    }

    fn start(&self, transfer: &mut Transfer, cx: &mut Context<Self>) {
        let id = transfer.id;
        transfer.meter = Arc::default();
        transfer.status = Status::Queued;
        transfer.speed = 0.0;
        transfer.sample = None;
        let work = runtime::spawn(transfer.job.clone().run(
            self.client.clone(),
            transfer.meter.clone(),
            self.slots.clone(),
            self.keyring.clone(),
            self.encryption.auto_decrypt,
        ));
        transfer._task = Some(cx.spawn(async move |this: WeakEntity<Self>, cx: &mut AsyncApp| {
            let result = work.await;
            this.update(cx, |this, cx| this.finish(id, result, cx)).ok();
        }));
    }

    fn finish(&mut self, id: TransferId, result: crate::api::Result<Outcome>, cx: &mut Context<Self>) {
        let Some(transfer) = self.items.iter_mut().find(|item| item.id == id) else {
            return;
        };
        transfer.speed = 0.0;
        transfer.status = match result {
            Ok(outcome) => Status::Done(outcome),
            Err(error) => Status::Failed(error.to_string().into()),
        };
        let was_upload = transfer.job.is_upload();
        if let (Status::Done(_), Job::Upload { folder, .. }) = (&transfer.status, &transfer.job) {
            if !self.uploaded_to.contains(folder) {
                self.uploaded_to.push(folder.clone());
            }
            self.client.touch();
        }
        if was_upload && !self.items.iter().any(|item| item.job.is_upload() && item.status.is_active()) {
            let folders = std::mem::take(&mut self.uploaded_to);
            cx.emit(TransfersEvent::UploadsSettled { folders });
        }
        cx.notify();
    }

    pub fn cancel(&mut self, id: TransferId, cx: &mut Context<Self>) {
        if let Some(transfer) = self.items.iter_mut().find(|item| item.id == id && item.status.is_active()) {
            transfer._task = None;
            transfer.status = Status::Canceled;
            transfer.speed = 0.0;
            cx.notify();
        }
    }

    pub fn retry(&mut self, id: TransferId, cx: &mut Context<Self>) {
        let Some(index) = self.items.iter().position(|item| item.id == id) else {
            return;
        };
        let mut transfer = self.items.remove(index);
        self.start(&mut transfer, cx);
        self.items.insert(index, transfer);
        self.ensure_ticking(cx);
        cx.notify();
    }

    pub fn remove(&mut self, id: TransferId, cx: &mut Context<Self>) {
        self.items.retain(|item| item.id != id);
        cx.notify();
    }

    pub fn clear_finished(&mut self, cx: &mut Context<Self>) {
        self.items.retain(|item| item.status.is_active());
        cx.notify();
    }

    /// Polls the meters while anything is running.
    fn ensure_ticking(&mut self, cx: &mut Context<Self>) {
        if self.ticking {
            return;
        }
        self.ticking = true;
        self._ticker = Some(cx.spawn(async move |this: WeakEntity<Self>, cx: &mut AsyncApp| {
            loop {
                cx.background_executor().timer(TICK).await;
                let active = this
                    .update(cx, |this, cx| {
                        let now = Instant::now();
                        let active = this
                            .items
                            .iter_mut()
                            .fold(false, |active, item| item.sample(now) | active);
                        this.ticking = active;
                        cx.notify();
                        active
                    })
                    .unwrap_or(false);
                if !active {
                    break;
                }
            }
        }));
    }
}

/// Upload keys for `encryption`; a missing or damaged salt is replaced for this session.
fn keyring(encryption: &Encryption) -> Keyring {
    let salt = BASE64
        .decode(&encryption.salt)
        .ok()
        .and_then(|salt| <[u8; 16]>::try_from(salt).ok())
        .unwrap_or_else(rand::random);
    Keyring::new(&encryption.password, &encryption.retired, salt)
}

/// A fresh Argon2 salt in its stored form.
pub fn new_salt() -> String {
    BASE64.encode(rand::random::<[u8; 16]>())
}

/// Name of the archive holding `paths`.
fn pack_name(paths: &[PathBuf]) -> Option<String> {
    match paths {
        [] => None,
        [only] => Some(format!("{}.tar", job::file_name(only))),
        [first, ..] => Some(format!("{} 等 {} 项.tar", job::file_name(first), paths.len())),
    }
}
