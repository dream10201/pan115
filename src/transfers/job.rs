//! The work behind a single transfer. Runs on the I/O runtime and reports
//! progress through a shared [`Meter`].

use std::fs::File;
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicU8, AtomicU64, Ordering};

use bytes::Bytes;
use futures::{Stream, StreamExt};
use reqwest::StatusCode;
use reqwest::header::RANGE;
use tokio::io::{AsyncWriteExt, BufWriter};
use tokio::sync::{Semaphore, mpsc};

use crate::api::upload::{self, Open, ReadSeek};
use crate::api::{self, Client, Entry, Error, Result, oss};
use crate::crypt::{self, Cipher, Decryptor, HEADER_LEN, Keyring, Mode, Sealed, pack};

#[derive(Debug, Clone)]
pub enum Job {
    Download { entry: Entry, dest: PathBuf },
    /// `size` is what goes over the wire.
    Upload { name: String, content: Content, folder: String, size: u64 },
}

/// What an upload sends.
#[derive(Debug, Clone)]
pub enum Content {
    Plain(PathBuf),
    Sealed(PathBuf),
    Pack(Arc<pack::Layout>),
}

#[derive(Debug, Clone)]
pub enum Outcome {
    Saved(PathBuf),
    Decrypted(PathBuf),
    /// An encrypted file saved as downloaded because it could not be opened.
    Locked(PathBuf, crypt::Error),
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
            Self::Upload { name, .. } => name.clone(),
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

    pub fn is_encrypted(&self) -> bool {
        matches!(self, Self::Upload { content: Content::Sealed(_) | Content::Pack(_), .. })
    }

    /// Waits for a free slot, then performs the transfer. Downloads are opened with
    /// `decrypt` when they turn out to be encrypted.
    pub async fn run(
        self,
        client: Client,
        meter: Arc<Meter>,
        slots: Arc<Semaphore>,
        keyring: Arc<Keyring>,
        decrypt: bool,
    ) -> Result<Outcome> {
        let _slot = slots
            .acquire_owned()
            .await
            .map_err(|error| Error::Local(error.to_string()))?;
        match self {
            Self::Download { entry, dest } => {
                meter.enter(Phase::Transferring);
                download(&client, &entry, &dest, decrypt.then_some(keyring), &meter.bytes).await
            }
            Self::Upload { name, content, folder, .. } => upload(&client, &name, content, &folder, keyring, &meter).await,
        }
    }
}

type Body = Pin<Box<dyn Stream<Item = reqwest::Result<Bytes>> + Send>>;

async fn download(
    client: &Client,
    entry: &Entry,
    dest: &Path,
    keyring: Option<Arc<Keyring>>,
    bytes: &AtomicU64,
) -> Result<Outcome> {
    let partial = with_suffix(dest, ".part");
    let resume_from = tokio::fs::metadata(&partial).await.map_or(0, |meta| meta.len());
    if resume_from == entry.size && resume_from > 0 {
        let target = place(&partial, dest).await?;
        bytes.store(entry.size, Ordering::Relaxed);
        return Ok(Outcome::Saved(target));
    }

    let url = client.download_url(&entry.pick_code).await?;
    if let Some(dir) = dest.parent() {
        tokio::fs::create_dir_all(dir).await?;
    }
    if let Some(keyring) = keyring
        && resume_from == 0
        && entry.size >= HEADER_LEN as u64
    {
        return download_sealed(&url, entry.size, dest, keyring, bytes).await;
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
    save(file, &[], Box::pin(response.bytes_stream()), bytes).await?;
    let target = place(&partial, dest).await?;
    bytes.store(entry.size, Ordering::Relaxed);
    Ok(Outcome::Saved(target))
}

/// Downloads a file that may be encrypted, deciding by its first bytes. Decrypted
/// content is resumed from `<dest>.dec.part` at a chunk boundary.
async fn download_sealed(url: &str, size: u64, dest: &Path, keyring: Arc<Keyring>, bytes: &AtomicU64) -> Result<Outcome> {
    let partial = with_suffix(dest, ".dec.part");
    let existing = tokio::fs::metadata(&partial).await.map_or(0, |meta| meta.len());
    let mut resume = None;
    if existing > 0 {
        let head = fetch_head(url).await?;
        if let Ok(cipher) = open(&keyring, head).await?
            && cipher.mode() == Mode::File
            && let Some(total) = cipher.plain_len(size)
        {
            if existing == total {
                let target = place(&partial, dest).await?;
                bytes.store(size, Ordering::Relaxed);
                return Ok(Outcome::Decrypted(target));
            }
            if existing < total {
                resume = Some((existing / cipher.chunk(), cipher));
            }
        }
    }

    let mut request = api::http().get(url);
    if let Some((index, cipher)) = &resume {
        request = request.header(RANGE, format!("bytes={}-", cipher.offset(*index)));
    }
    let response = request.send().await?.error_for_status()?;
    let resume = resume.filter(|_| response.status() == StatusCode::PARTIAL_CONTENT);
    let mut body: Body = Box::pin(response.bytes_stream());

    let (index, cipher, leftover) = match resume {
        Some((index, cipher)) => {
            bytes.store(cipher.offset(index), Ordering::Relaxed);
            (index, cipher, Bytes::new())
        }
        None => {
            if existing > 0 {
                tokio::fs::remove_file(&partial).await?;
            }
            bytes.store(0, Ordering::Relaxed);
            let (head, leftover) = read_head(&mut body, bytes).await?;
            let opened = if crypt::is_sealed(&head) { Some(open(&keyring, head.clone()).await?) } else { None };
            match opened {
                Some(Ok(cipher)) if cipher.mode() == Mode::Pack => {
                    return extract(cipher, leftover, body, dest, size, bytes).await;
                }
                Some(Ok(cipher)) => (0, cipher, leftover),
                unopened => {
                    let raw = with_suffix(dest, ".part");
                    let file = tokio::fs::File::create(&raw).await?;
                    save(file, &[head.as_slice(), &leftover].concat(), body, bytes).await?;
                    let target = place(&raw, dest).await?;
                    return Ok(match unopened {
                        Some(Err(reason)) => Outcome::Locked(target, reason),
                        _ => Outcome::Saved(target),
                    });
                }
            }
        }
    };

    let file = if index > 0 {
        let file = tokio::fs::OpenOptions::new().append(true).open(&partial).await?;
        file.set_len(index * cipher.chunk()).await?;
        file
    } else {
        tokio::fs::File::create(&partial).await?
    };
    let mut writer = BufWriter::with_capacity(1 << 20, file);
    pump(Decryptor::new(cipher, index), leftover, body, bytes, &mut Sink::File(&mut writer)).await?;
    writer.flush().await?;
    writer.into_inner().sync_all().await?;
    let target = place(&partial, dest).await?;
    bytes.store(size, Ordering::Relaxed);
    Ok(Outcome::Decrypted(target))
}

/// Decrypts an archive while it downloads and unpacks it into a new folder named
/// after it. The folder only appears once every chunk has been authenticated.
async fn extract(
    cipher: Cipher,
    leftover: Bytes,
    body: Body,
    dest: &Path,
    size: u64,
    bytes: &AtomicU64,
) -> Result<Outcome> {
    let is_tar = dest.extension().is_some_and(|extension| extension.eq_ignore_ascii_case("tar"));
    let root = available(&if is_tar { dest.with_extension("") } else { dest.to_path_buf() });
    let staging = with_suffix(&root, ".part");
    if tokio::fs::try_exists(&staging).await? {
        tokio::fs::remove_dir_all(&staging).await?;
    }
    tokio::fs::create_dir_all(&staging).await?;

    let (sender, receiver) = mpsc::channel::<Vec<u8>>(16);
    let worker = {
        let staging = staging.clone();
        tokio::task::spawn_blocking(move || pack::extract(ChannelReader::new(receiver), &staging))
    };
    let mut sink = Sink::Channel { sender, closed: false };
    let pumped = pump(Decryptor::new(cipher, 0), leftover, body, bytes, &mut sink).await;
    let closed = matches!(sink, Sink::Channel { closed: true, .. });
    drop(sink);
    let extracted = worker.await.map_err(|error| Error::Local(error.to_string()))?;
    let result = match (pumped, extracted) {
        (Ok(()), Ok(())) => Ok(()),
        (Err(_), Err(error)) if closed => Err(Error::Local(format!("解包失败：{error}"))),
        (Err(error), _) => Err(error),
        (Ok(()), Err(error)) => Err(Error::Local(format!("解包失败：{error}"))),
    };
    if let Err(error) = result {
        let _ = tokio::fs::remove_dir_all(&staging).await;
        return Err(error);
    }
    tokio::fs::rename(&staging, &root).await?;
    bytes.store(size, Ordering::Relaxed);
    Ok(Outcome::Decrypted(root))
}

/// Where decrypted content goes.
enum Sink<'a> {
    File(&'a mut BufWriter<tokio::fs::File>),
    /// To the archive extractor; `closed` records that it stopped reading.
    Channel { sender: mpsc::Sender<Vec<u8>>, closed: bool },
}

impl Sink<'_> {
    async fn put(&mut self, plain: Vec<u8>) -> Result<()> {
        match self {
            Self::File(writer) => Ok(writer.write_all(&plain).await?),
            Self::Channel { sender, closed } => sender.send(plain).await.map_err(|_| {
                *closed = true;
                Error::Local("解包已中止".into())
            }),
        }
    }
}

/// Feeds `leftover` and then `body` through `decryptor`, handing authenticated
/// plaintext to `sink`.
async fn pump(
    mut decryptor: Decryptor,
    leftover: Bytes,
    mut body: Body,
    bytes: &AtomicU64,
    sink: &mut Sink<'_>,
) -> Result<()> {
    let mut plain = Vec::new();
    decryptor.update(&leftover, &mut plain)?;
    loop {
        if !plain.is_empty() {
            sink.put(std::mem::take(&mut plain)).await?;
        }
        let Some(chunk) = body.next().await else {
            break;
        };
        let chunk = chunk?;
        bytes.fetch_add(chunk.len() as u64, Ordering::Relaxed);
        decryptor.update(&chunk, &mut plain)?;
    }
    decryptor.finish(&mut plain)?;
    if !plain.is_empty() {
        sink.put(plain).await?;
    }
    Ok(())
}

/// Writes `head` and then `body` to `file`, counting the body in `bytes`.
async fn save(file: tokio::fs::File, head: &[u8], mut body: Body, bytes: &AtomicU64) -> Result<()> {
    let mut writer = BufWriter::with_capacity(1 << 20, file);
    writer.write_all(head).await?;
    while let Some(chunk) = body.next().await {
        let chunk = chunk?;
        writer.write_all(&chunk).await?;
        bytes.fetch_add(chunk.len() as u64, Ordering::Relaxed);
    }
    writer.flush().await?;
    writer.into_inner().sync_all().await?;
    Ok(())
}

/// The first [`HEADER_LEN`] bytes of `body` (fewer if it is shorter) and whatever
/// arrived with them.
async fn read_head(body: &mut Body, bytes: &AtomicU64) -> Result<(Vec<u8>, Bytes)> {
    let mut head = Vec::with_capacity(HEADER_LEN);
    while head.len() < HEADER_LEN {
        let Some(chunk) = body.next().await else {
            break;
        };
        let mut chunk = chunk?;
        bytes.fetch_add(chunk.len() as u64, Ordering::Relaxed);
        let take = (HEADER_LEN - head.len()).min(chunk.len());
        head.extend_from_slice(&chunk.split_to(take));
        if !chunk.is_empty() {
            return Ok((head, chunk));
        }
    }
    Ok((head, Bytes::new()))
}

async fn fetch_head(url: &str) -> Result<Vec<u8>> {
    let response = api::http()
        .get(url)
        .header(RANGE, format!("bytes=0-{}", HEADER_LEN - 1))
        .send()
        .await?
        .error_for_status()?;
    let mut body: Body = Box::pin(response.bytes_stream());
    Ok(read_head(&mut body, &AtomicU64::new(0)).await?.0)
}

/// Opens the header `head` on a blocking thread, since key derivation is slow.
async fn open(keyring: &Arc<Keyring>, head: Vec<u8>) -> Result<Result<Cipher, crypt::Error>> {
    let keyring = keyring.clone();
    blocking(move || Ok(keyring.open(&head))).await
}

/// Moves a finished partial file to `dest`, or to a free name next to it.
async fn place(partial: &Path, dest: &Path) -> Result<PathBuf> {
    let target = available(dest);
    tokio::fs::rename(partial, &target).await?;
    Ok(target)
}

/// Blocking reader over plaintext sent from the download task.
struct ChannelReader {
    receiver: mpsc::Receiver<Vec<u8>>,
    current: Vec<u8>,
    pos: usize,
}

impl ChannelReader {
    fn new(receiver: mpsc::Receiver<Vec<u8>>) -> Self {
        Self { receiver, current: Vec::new(), pos: 0 }
    }
}

impl Read for ChannelReader {
    fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
        while self.pos == self.current.len() {
            match self.receiver.blocking_recv() {
                Some(next) => (self.current, self.pos) = (next, 0),
                None => return Ok(0),
            }
        }
        let count = (self.current.len() - self.pos).min(out.len());
        out[..count].copy_from_slice(&self.current[self.pos..self.pos + count]);
        self.pos += count;
        Ok(count)
    }
}

async fn upload(
    client: &Client,
    name: &str,
    content: Content,
    folder: &str,
    keyring: Arc<Keyring>,
    meter: &Meter,
) -> Result<Outcome> {
    meter.enter(Phase::Hashing);
    let (content, size) = blocking(move || prepare(content, &keyring)).await?;
    let digest = {
        let (content, bytes) = (content.clone(), meter.bytes.clone());
        blocking(move || upload::digest(content()?, &bytes).map_err(Error::from)).await?
    };

    let mut init = client.upload_init(name, size, folder, &digest, None).await?;
    for _ in 0..3 {
        if !init.needs_signature() {
            break;
        }
        let (content, range) = (content.clone(), init.sign_check.clone());
        let value = blocking(move || upload::range_sha1(content()?, &range)).await?;
        let key = init.sign_key.clone();
        init = client.upload_init(name, size, folder, &digest, Some((&key, &value))).await?;
    }
    if init.is_instant() {
        return Ok(Outcome::Instant);
    }
    if init.status != 1 || init.object.is_empty() {
        return Err(Error::Local(format!("上传调度失败（status {}）", init.status)));
    }

    meter.enter(Phase::Transferring);
    let (endpoint, credentials) = client.upload_credentials().await?;
    oss::upload(&content, size, &init.target(&endpoint), &credentials, &meter.bytes).await?;
    Ok(Outcome::Uploaded)
}

/// The bytes `content` uploads and their size. Every attempt seals under a fresh
/// file key, while the hashing and sending passes of one attempt see identical
/// bytes. Blocking: sealing may run key derivation.
fn prepare(content: Content, keyring: &Keyring) -> Result<(Open, u64)> {
    Ok(match content {
        Content::Plain(path) => {
            let size = std::fs::metadata(&path)?.len();
            let open: Open = Arc::new(move || Ok(Box::new(File::open(&path)?) as Box<dyn ReadSeek>));
            (open, size)
        }
        Content::Sealed(path) => {
            let plain = std::fs::metadata(&path)?.len();
            let cipher = keyring.seal(Mode::File)?;
            let open: Open = Arc::new(move || {
                let file = File::open(&path)?;
                if file.metadata()?.len() != plain {
                    return Err(io::Error::other(crypt::Error::Changed));
                }
                Ok(Box::new(Sealed::new(cipher.clone(), file, plain)) as Box<dyn ReadSeek>)
            });
            (open, crypt::sealed_len(plain))
        }
        Content::Pack(layout) => {
            let plain = layout.len();
            let cipher = keyring.seal(Mode::Pack)?;
            let open: Open =
                Arc::new(move || Ok(Box::new(Sealed::new(cipher.clone(), layout.reader(), plain)) as Box<dyn ReadSeek>));
            (open, crypt::sealed_len(plain))
        }
    })
}

async fn blocking<T: Send + 'static>(work: impl FnOnce() -> Result<T> + Send + 'static) -> Result<T> {
    tokio::task::spawn_blocking(work)
        .await
        .map_err(|error| Error::Local(error.to_string()))?
}

fn with_suffix(path: &Path, suffix: &str) -> PathBuf {
    let mut name = path.as_os_str().to_owned();
    name.push(suffix);
    PathBuf::from(name)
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
    use std::io::Write as _;

    use super::*;

    /// Serves `content` over HTTP/1.1 on loopback, honoring `Range: bytes=a-[b]`.
    fn serve(content: Vec<u8>) -> String {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        std::thread::spawn(move || {
            for socket in listener.incoming() {
                let Ok(mut socket) = socket else { continue };
                let mut request = Vec::new();
                let mut buffer = [0; 1024];
                while !request.ends_with(b"\r\n\r\n") {
                    match socket.read(&mut buffer) {
                        Ok(0) | Err(_) => break,
                        Ok(read) => request.extend_from_slice(&buffer[..read]),
                    }
                }
                let request = String::from_utf8_lossy(&request).to_ascii_lowercase();
                let range = request.lines().find_map(|line| line.strip_prefix("range: bytes=")).map(|range| {
                    let (start, end) = range.trim().split_once('-').unwrap();
                    let end = end.parse::<usize>().map_or(content.len(), |end| (end + 1).min(content.len()));
                    start.parse::<usize>().unwrap()..end
                });
                let (status, body) = match range {
                    Some(range) => ("206 Partial Content", &content[range]),
                    None => ("200 OK", &content[..]),
                };
                let head = format!("HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", body.len());
                let _ = socket.write_all(head.as_bytes()).and_then(|()| socket.write_all(body));
            }
        });
        format!("http://{address}/file")
    }

    fn scratch(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("pan115-job-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn sealed(content: Content, keyring: &Keyring) -> Vec<u8> {
        let (open, size) = prepare(content, keyring).unwrap();
        let (mut first, mut second) = (Vec::new(), Vec::new());
        open().unwrap().read_to_end(&mut first).unwrap();
        open().unwrap().read_to_end(&mut second).unwrap();
        assert_eq!(first, second, "both upload passes must see the same bytes");
        assert_eq!(first.len() as u64, size);
        first
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn downloads_are_decrypted_by_content() {
        let dir = scratch("decrypt");
        let keyring = Arc::new(Keyring::new("correct horse battery", &[], [3; 16]));
        let plain: Vec<u8> = (0..200_000u32).map(|i| (i % 251) as u8).collect();
        let source = dir.join("source.bin");
        std::fs::write(&source, &plain).unwrap();
        let sealed = sealed(Content::Sealed(source), &keyring);
        let size = sealed.len() as u64;
        let url = serve(sealed.clone());
        let bytes = AtomicU64::new(0);

        let dest = dir.join("fresh.bin");
        let outcome = download_sealed(&url, size, &dest, keyring.clone(), &bytes).await.unwrap();
        assert!(matches!(outcome, Outcome::Decrypted(ref path) if *path == dest));
        assert_eq!(std::fs::read(&dest).unwrap(), plain);
        assert_eq!(bytes.load(Ordering::Relaxed), size);

        let dest = dir.join("resumed.bin");
        std::fs::write(with_suffix(&dest, ".dec.part"), &plain[..70_000]).unwrap();
        let outcome = download_sealed(&url, size, &dest, keyring.clone(), &bytes).await.unwrap();
        assert!(matches!(outcome, Outcome::Decrypted(_)));
        assert_eq!(std::fs::read(&dest).unwrap(), plain);

        let dest = dir.join("locked.bin");
        let stranger = Arc::new(Keyring::new("another password", &[], [4; 16]));
        let outcome = download_sealed(&url, size, &dest, stranger, &bytes).await.unwrap();
        assert!(matches!(outcome, Outcome::Locked(_, crypt::Error::WrongPassword)));
        assert_eq!(std::fs::read(&dest).unwrap(), sealed);

        let dest = dir.join("plain.bin");
        let outcome = download_sealed(&serve(plain.clone()), plain.len() as u64, &dest, keyring, &bytes).await.unwrap();
        assert!(matches!(outcome, Outcome::Saved(_)));
        assert_eq!(std::fs::read(&dest).unwrap(), plain);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn archives_are_unpacked_once_authenticated() {
        let dir = scratch("unpack");
        let keyring = Arc::new(Keyring::new("correct horse battery", &[], [3; 16]));
        let source = dir.join("photos");
        std::fs::create_dir_all(source.join("trip")).unwrap();
        std::fs::write(source.join("a.txt"), b"hello").unwrap();
        std::fs::write(source.join("trip").join("b.bin"), vec![7u8; 150_000]).unwrap();
        let (layout, _) = pack::Layout::scan(std::slice::from_ref(&source)).unwrap();
        let sealed = sealed(Content::Pack(Arc::new(layout)), &keyring);
        let bytes = AtomicU64::new(0);
        let downloads = dir.join("downloads");
        std::fs::create_dir_all(&downloads).unwrap();

        let dest = downloads.join("photos.tar");
        let outcome = download_sealed(&serve(sealed.clone()), sealed.len() as u64, &dest, keyring.clone(), &bytes)
            .await
            .unwrap();
        let root = downloads.join("photos");
        assert!(matches!(outcome, Outcome::Decrypted(ref path) if *path == root));
        assert_eq!(std::fs::read(root.join("a.txt")).unwrap(), b"hello");
        assert_eq!(std::fs::read(root.join("trip").join("b.bin")).unwrap(), vec![7u8; 150_000]);

        let mut damaged = sealed.clone();
        damaged[sealed.len() - 100] ^= 1;
        let dest = downloads.join("damaged.tar");
        let result = download_sealed(&serve(damaged), sealed.len() as u64, &dest, keyring, &bytes).await;
        assert!(result.is_err());
        assert!(!downloads.join("damaged").exists());
        assert!(!downloads.join("damaged.part").exists());
        std::fs::remove_dir_all(dir).unwrap();
    }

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
