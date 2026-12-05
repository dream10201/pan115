//! Client-side encryption: uploads are sealed before they leave the machine and
//! sealed downloads are recognized by their header and opened on the fly.
//!
//! A sealed stream is a [`HEADER_LEN`]-byte header followed by the content in
//! chunks of `1 << chunk_log2` bytes, each sealed with AES-256-GCM-SIV under a
//! per-file key. Chunk `i` uses the nonce `0^3 ‖ be64(i) ‖ last`, where `last` is 1
//! only for the final chunk, and authenticates the whole header as associated data.
//!
//! Header: magic (8) ‖ version (1) ‖ mode (1) ‖ cipher (1) ‖ chunk_log2 (1) ‖
//! Argon2id m_cost KiB (4, LE) ‖ t_cost (1) ‖ p_cost (1) ‖ reserved (2) ‖
//! Argon2 salt (16) ‖ file salt (32) ‖ key commitment (32).

pub mod pack;

use std::collections::HashMap;
use std::io::{self, Read, Seek, SeekFrom};
use std::sync::{Mutex, PoisonError};

use aes_gcm_siv::aead::{AeadInOut, KeyInit};
use aes_gcm_siv::{Aes256GcmSiv, Nonce, Tag};
use argon2::{Algorithm, Argon2, Params, Version};
use hkdf::Hkdf;
use sha2::Sha256;

pub const HEADER_LEN: usize = 100;
const MAGIC: [u8; 8] = *b"\x89P115E\r\n";
const VERSION: u8 = 1;
const AES_256_GCM_SIV: u8 = 1;
const CHUNK_LOG2: u8 = 16;
const CHUNK_LOG2_RANGE: std::ops::RangeInclusive<u8> = 12..=24;
const TAG_LEN: u64 = 16;
/// Argon2id cost for new uploads: 64 MiB, 3 passes, 4 lanes (RFC 9106, section 4).
const KDF_COST: (u32, u32, u32) = (64 * 1024, 3, 4);
/// Upper bounds accepted from downloaded headers.
const MAX_M_COST: u32 = 512 * 1024;
const MAX_T_COST: u32 = 10;
const MAX_P_COST: u32 = 16;

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum Error {
    #[error("未设置加密密码")]
    NoPassword,
    #[error("加密密码不匹配")]
    WrongPassword,
    #[error("不支持的加密格式")]
    Unsupported,
    #[error("加密数据已损坏或被篡改")]
    Tampered,
    #[error("文件在上传过程中被修改")]
    Changed,
    #[error("密钥派生失败：{0}")]
    Kdf(String),
}

impl From<Error> for crate::api::Error {
    fn from(error: Error) -> Self {
        Self::Local(error.to_string())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    /// A single file.
    File,
    /// A tar archive of files and folders.
    Pack,
}

/// Whether `head`, the first bytes of a file, starts like a sealed stream.
pub fn is_sealed(head: &[u8]) -> bool {
    head.starts_with(&MAGIC)
}

/// Size of `plain` bytes once sealed for upload.
pub fn sealed_len(plain: u64) -> u64 {
    let chunk = 1u64 << CHUNK_LOG2;
    HEADER_LEN as u64 + plain + plain.div_ceil(chunk).max(1) * TAG_LEN
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
struct Kdf {
    m_cost: u32,
    t_cost: u32,
    p_cost: u32,
    salt: [u8; 16],
}

struct Header {
    mode: Mode,
    chunk_log2: u8,
    kdf: Kdf,
    file_salt: [u8; 32],
    commitment: [u8; 32],
}

impl Header {
    fn encode(&self) -> [u8; HEADER_LEN] {
        let mut bytes = [0; HEADER_LEN];
        bytes[..8].copy_from_slice(&MAGIC);
        bytes[8] = VERSION;
        bytes[9] = match self.mode {
            Mode::File => 0,
            Mode::Pack => 1,
        };
        bytes[10] = AES_256_GCM_SIV;
        bytes[11] = self.chunk_log2;
        bytes[12..16].copy_from_slice(&self.kdf.m_cost.to_le_bytes());
        bytes[16] = self.kdf.t_cost as u8;
        bytes[17] = self.kdf.p_cost as u8;
        bytes[20..36].copy_from_slice(&self.kdf.salt);
        bytes[36..68].copy_from_slice(&self.file_salt);
        bytes[68..100].copy_from_slice(&self.commitment);
        bytes
    }

    /// Parses and bounds-checks a header read from an untrusted file.
    fn parse(bytes: &[u8]) -> Result<Self, Error> {
        let bytes: &[u8; HEADER_LEN] = bytes.get(..HEADER_LEN).and_then(|b| b.try_into().ok()).ok_or(Error::Unsupported)?;
        if !is_sealed(bytes) || bytes[8] != VERSION || bytes[10] != AES_256_GCM_SIV || bytes[18..20] != [0, 0] {
            return Err(Error::Unsupported);
        }
        let mode = match bytes[9] {
            0 => Mode::File,
            1 => Mode::Pack,
            _ => return Err(Error::Unsupported),
        };
        let chunk_log2 = bytes[11];
        let kdf = Kdf {
            m_cost: u32::from_le_bytes(bytes[12..16].try_into().expect("4 bytes")),
            t_cost: u32::from(bytes[16]),
            p_cost: u32::from(bytes[17]),
            salt: bytes[20..36].try_into().expect("16 bytes"),
        };
        let costs_ok = (1..=MAX_T_COST).contains(&kdf.t_cost)
            && (1..=MAX_P_COST).contains(&kdf.p_cost)
            && (8 * kdf.p_cost..=MAX_M_COST).contains(&kdf.m_cost);
        if !CHUNK_LOG2_RANGE.contains(&chunk_log2) || !costs_ok {
            return Err(Error::Unsupported);
        }
        Ok(Self {
            mode,
            chunk_log2,
            kdf,
            file_salt: bytes[36..68].try_into().expect("32 bytes"),
            commitment: bytes[68..100].try_into().expect("32 bytes"),
        })
    }
}

/// Passwords and the master keys derived from them.
pub struct Keyring {
    /// The current password first, then retired ones still accepted for opening.
    passwords: Vec<String>,
    can_seal: bool,
    salt: [u8; 16],
    masters: Mutex<HashMap<(usize, Kdf), [u8; 32]>>,
}

impl Keyring {
    /// `salt` is the Argon2 salt for new uploads.
    pub fn new(current: &str, retired: &[String], salt: [u8; 16]) -> Self {
        let mut passwords: Vec<String> = Vec::new();
        for password in std::iter::once(current).chain(retired.iter().map(String::as_str)) {
            if !password.is_empty() && !passwords.iter().any(|known| known == password) {
                passwords.push(password.to_owned());
            }
        }
        Self {
            passwords,
            can_seal: !current.is_empty(),
            salt,
            masters: Mutex::default(),
        }
    }

    /// A fresh per-file key under the current password. Blocking: may run Argon2.
    pub fn seal(&self, mode: Mode) -> Result<Cipher, Error> {
        if !self.can_seal {
            return Err(Error::NoPassword);
        }
        let (m_cost, t_cost, p_cost) = KDF_COST;
        let kdf = Kdf { m_cost, t_cost, p_cost, salt: self.salt };
        let master = self.master(0, &kdf)?;
        let file_salt: [u8; 32] = rand::random();
        let (key, commitment) = file_keys(&master, &file_salt);
        let header = Header { mode, chunk_log2: CHUNK_LOG2, kdf, file_salt, commitment };
        Ok(Cipher::new(&key, &header))
    }

    /// The cipher for the sealed stream starting with `head`, trying every known
    /// password. Blocking: may run Argon2.
    pub fn open(&self, head: &[u8]) -> Result<Cipher, Error> {
        let header = Header::parse(head)?;
        if self.passwords.is_empty() {
            return Err(Error::NoPassword);
        }
        for index in 0..self.passwords.len() {
            let master = self.master(index, &header.kdf)?;
            let (key, commitment) = file_keys(&master, &header.file_salt);
            if commitment == header.commitment {
                return Ok(Cipher::new(&key, &header));
            }
        }
        Err(Error::WrongPassword)
    }

    /// Argon2id of password `index`, cached. Holding the lock while deriving keeps
    /// concurrent transfers from repeating the same expensive derivation.
    fn master(&self, index: usize, kdf: &Kdf) -> Result<[u8; 32], Error> {
        let mut masters = self.masters.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(master) = masters.get(&(index, *kdf)) {
            return Ok(*master);
        }
        let params = Params::new(kdf.m_cost, kdf.t_cost, kdf.p_cost, Some(32)).map_err(|e| Error::Kdf(e.to_string()))?;
        let mut master = [0; 32];
        Argon2::new(Algorithm::Argon2id, Version::V0x13, params)
            .hash_password_into(self.passwords[index].as_bytes(), &kdf.salt, &mut master)
            .map_err(|e| Error::Kdf(e.to_string()))?;
        masters.insert((index, *kdf), master);
        Ok(master)
    }
}

/// Content key and key commitment of one file.
fn file_keys(master: &[u8; 32], file_salt: &[u8; 32]) -> ([u8; 32], [u8; 32]) {
    let hkdf = Hkdf::<Sha256>::new(Some(file_salt), master);
    let (mut key, mut commitment) = ([0; 32], [0; 32]);
    hkdf.expand(b"pan115 v1 content key", &mut key).expect("valid HKDF length");
    hkdf.expand(b"pan115 v1 key commitment", &mut commitment).expect("valid HKDF length");
    (key, commitment)
}

/// The key and header of one sealed stream.
#[derive(Clone)]
pub struct Cipher {
    aead: Aes256GcmSiv,
    header: [u8; HEADER_LEN],
    mode: Mode,
    chunk: u64,
}

impl Cipher {
    fn new(key: &[u8; 32], header: &Header) -> Self {
        Self {
            aead: Aes256GcmSiv::new_from_slice(key).expect("32-byte key"),
            header: header.encode(),
            mode: header.mode,
            chunk: 1 << header.chunk_log2,
        }
    }

    pub fn mode(&self) -> Mode {
        self.mode
    }

    /// Plaintext bytes per chunk.
    pub fn chunk(&self) -> u64 {
        self.chunk
    }

    fn stride(&self) -> u64 {
        self.chunk + TAG_LEN
    }

    /// Offset of sealed chunk `index` within the stream.
    pub fn offset(&self, index: u64) -> u64 {
        HEADER_LEN as u64 + index * self.stride()
    }

    /// Plaintext length of a well-formed sealed stream of `sealed` bytes.
    pub fn plain_len(&self, sealed: u64) -> Option<u64> {
        let body = sealed.checked_sub(HEADER_LEN as u64)?;
        let chunks = body.div_ceil(self.stride()).max(1);
        let last = body.checked_sub((chunks - 1) * self.stride())?;
        (last >= TAG_LEN).then(|| body - chunks * TAG_LEN)
    }

    fn seal_chunk(&self, index: u64, last: bool, buffer: &mut Vec<u8>) {
        let tag = self
            .aead
            .encrypt_inout_detached(&nonce(index, last), &self.header, buffer.as_mut_slice().into())
            .expect("chunk within AEAD limits");
        buffer.extend_from_slice(&tag);
    }

    /// Opens `sealed` in place, returning the length of the plaintext at its start.
    fn open_chunk(&self, index: u64, last: bool, sealed: &mut [u8]) -> Result<usize, Error> {
        let split = sealed.len().checked_sub(TAG_LEN as usize).ok_or(Error::Tampered)?;
        let (message, tag) = sealed.split_at_mut(split);
        let tag = Tag::try_from(&*tag).map_err(|_| Error::Tampered)?;
        self.aead
            .decrypt_inout_detached(&nonce(index, last), &self.header, message.into(), &tag)
            .map_err(|_| Error::Tampered)?;
        Ok(split)
    }
}

fn nonce(index: u64, last: bool) -> Nonce {
    let mut nonce = [0; 12];
    nonce[3..11].copy_from_slice(&index.to_be_bytes());
    nonce[11] = u8::from(last);
    Nonce::from(nonce)
}

/// The sealed form of `source`, readable at any offset. Chunks are sealed on
/// demand, so reading the same range twice yields the same bytes.
pub struct Sealed<R> {
    cipher: Cipher,
    source: R,
    plain_len: u64,
    len: u64,
    pos: u64,
    loaded: Option<u64>,
    buffer: Vec<u8>,
}

impl<R: Read + Seek> Sealed<R> {
    pub fn new(cipher: Cipher, source: R, plain_len: u64) -> Self {
        let chunks = plain_len.div_ceil(cipher.chunk).max(1);
        let len = HEADER_LEN as u64 + plain_len + chunks * TAG_LEN;
        Self { cipher, source, plain_len, len, pos: 0, loaded: None, buffer: Vec::new() }
    }

    fn load(&mut self, index: u64) -> io::Result<()> {
        if self.loaded == Some(index) {
            return Ok(());
        }
        let start = index * self.cipher.chunk;
        let length = self.cipher.chunk.min(self.plain_len - start);
        self.loaded = None;
        self.buffer.clear();
        self.buffer.resize(length as usize, 0);
        self.source.seek(SeekFrom::Start(start))?;
        self.source.read_exact(&mut self.buffer).map_err(|error| match error.kind() {
            io::ErrorKind::UnexpectedEof => io::Error::other(Error::Changed),
            _ => error,
        })?;
        self.cipher.seal_chunk(index, start + length == self.plain_len, &mut self.buffer);
        self.loaded = Some(index);
        Ok(())
    }
}

impl<R: Read + Seek> Read for Sealed<R> {
    fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
        if out.is_empty() || self.pos >= self.len {
            return Ok(0);
        }
        let available = if self.pos < HEADER_LEN as u64 {
            &self.cipher.header[self.pos as usize..]
        } else {
            let body = self.pos - HEADER_LEN as u64;
            let stride = self.cipher.stride();
            self.load(body / stride)?;
            &self.buffer[(body % stride) as usize..]
        };
        let count = available.len().min(out.len());
        out[..count].copy_from_slice(&available[..count]);
        self.pos += count as u64;
        Ok(count)
    }
}

impl<R> Seek for Sealed<R> {
    fn seek(&mut self, position: SeekFrom) -> io::Result<u64> {
        let target = match position {
            SeekFrom::Start(offset) => Some(offset),
            SeekFrom::Current(delta) => self.pos.checked_add_signed(delta),
            SeekFrom::End(delta) => self.len.checked_add_signed(delta),
        };
        self.pos = target.ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "seek before start"))?;
        Ok(self.pos)
    }
}

/// Opens a sealed stream incrementally, releasing each chunk's plaintext only
/// once it has been authenticated.
pub struct Decryptor {
    cipher: Cipher,
    index: u64,
    pending: Vec<u8>,
}

impl Decryptor {
    /// Starts at sealed chunk `index`; the stream must be fed from [`Cipher::offset`].
    pub fn new(cipher: Cipher, index: u64) -> Self {
        Self { cipher, index, pending: Vec::new() }
    }

    /// Feeds sealed bytes, appending the plaintext of every completed chunk to `out`.
    pub fn update(&mut self, data: &[u8], out: &mut Vec<u8>) -> Result<(), Error> {
        self.pending.extend_from_slice(data);
        let stride = self.cipher.stride() as usize;
        let mut start = 0;
        // A full chunk is only known not to be the last once more data follows it.
        while self.pending.len() - start > stride {
            let sealed = &mut self.pending[start..start + stride];
            let length = self.cipher.open_chunk(self.index, false, sealed)?;
            out.extend_from_slice(&sealed[..length]);
            self.index += 1;
            start += stride;
        }
        self.pending.drain(..start);
        Ok(())
    }

    /// Opens the final chunk; fails if the stream was truncated or extended.
    pub fn finish(mut self, out: &mut Vec<u8>) -> Result<(), Error> {
        let length = self.cipher.open_chunk(self.index, true, &mut self.pending)?;
        out.extend_from_slice(&self.pending[..length]);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::io::Cursor;

    use super::*;

    fn keyring(password: &str) -> Keyring {
        Keyring::new(password, &[], [7; 16])
    }

    fn seal(cipher: &Cipher, plain: &[u8]) -> Vec<u8> {
        let mut sealed = Vec::new();
        Sealed::new(cipher.clone(), Cursor::new(plain), plain.len() as u64).read_to_end(&mut sealed).unwrap();
        sealed
    }

    fn open(cipher: Cipher, sealed: &[u8], feed: usize) -> Result<Vec<u8>, Error> {
        let mut decryptor = Decryptor::new(cipher, 0);
        let mut out = Vec::new();
        for piece in sealed[HEADER_LEN..].chunks(feed) {
            decryptor.update(piece, &mut out)?;
        }
        decryptor.finish(&mut out)?;
        Ok(out)
    }

    #[test]
    fn round_trips_every_chunk_boundary() {
        let keys = keyring("correct horse battery");
        let cipher = keys.seal(Mode::File).unwrap();
        let chunk = cipher.chunk() as usize;
        for size in [0, 1, chunk - 1, chunk, chunk + 1, 3 * chunk, 3 * chunk + 17] {
            let plain: Vec<u8> = (0..size).map(|i| (i * 31 % 251) as u8).collect();
            let sealed = seal(&cipher, &plain);
            assert_eq!(sealed.len() as u64, sealed_len(size as u64), "size {size}");
            assert!(is_sealed(&sealed));
            assert_eq!(cipher.plain_len(sealed.len() as u64), Some(size as u64));
            let opened = keys.open(&sealed[..HEADER_LEN]).unwrap();
            assert_eq!(open(opened.clone(), &sealed, 1000).unwrap(), plain, "size {size}");
            assert_eq!(open(opened, &sealed, sealed.len()).unwrap(), plain, "size {size}");
        }
    }

    #[test]
    fn random_access_matches_sequential_output() {
        let cipher = keyring("correct horse battery").seal(Mode::File).unwrap();
        let plain = vec![42u8; 200_000];
        let sealed = seal(&cipher, &plain);
        let mut reader = Sealed::new(cipher, Cursor::new(&plain), plain.len() as u64);
        for (start, length) in [(0, 10), (95, 10), (65_600, 70_000), (sealed.len() as u64 - 5, 5)] {
            reader.seek(SeekFrom::Start(start)).unwrap();
            let mut range = Vec::new();
            (&mut reader).take(length).read_to_end(&mut range).unwrap();
            assert_eq!(range, sealed[start as usize..(start + length) as usize]);
        }
    }

    #[test]
    fn rejects_wrong_password_and_damage() {
        let cipher = keyring("correct horse battery").seal(Mode::File).unwrap();
        let plain = vec![1u8; 150_000];
        let sealed = seal(&cipher, &plain);

        assert_eq!(keyring("wrong password!!").open(&sealed).err(), Some(Error::WrongPassword));
        assert_eq!(keyring("").open(&sealed).err(), Some(Error::NoPassword));
        let retired = Keyring::new("new password here", &["correct horse battery".into()], [9; 16]);
        assert!(retired.open(&sealed).is_ok());

        let opened = || keyring("correct horse battery").open(&sealed).unwrap();
        let mut flipped = sealed.clone();
        flipped[HEADER_LEN + 70_000] ^= 1;
        assert_eq!(open(opened(), &flipped, 4096).err(), Some(Error::Tampered));
        let truncated = &sealed[..cipher.offset(2) as usize];
        assert_eq!(open(opened(), truncated, 4096).err(), Some(Error::Tampered));
        let mut extended = sealed.clone();
        extended.extend_from_slice(&[0; 32]);
        assert_eq!(open(opened(), &extended, 4096).err(), Some(Error::Tampered));

        let mut relabeled = sealed.clone();
        relabeled[9] = 1;
        let opened = keyring("correct horse battery").open(&relabeled).unwrap();
        assert_eq!(opened.mode(), Mode::Pack);
        assert_eq!(open(opened, &relabeled, 4096).err(), Some(Error::Tampered));
    }

    #[test]
    fn rejects_hostile_headers() {
        let cipher = keyring("correct horse battery").seal(Mode::File).unwrap();
        let header = cipher.header;
        let mut huge_memory = header;
        huge_memory[12..16].copy_from_slice(&u32::MAX.to_le_bytes());
        assert!(matches!(Header::parse(&huge_memory), Err(Error::Unsupported)));
        let mut future = header;
        future[8] = 2;
        assert!(matches!(Header::parse(&future), Err(Error::Unsupported)));
        assert!(matches!(Header::parse(&header[..50]), Err(Error::Unsupported)));
        assert!(!is_sealed(b"PK\x03\x04"));
    }

    #[test]
    fn resumes_from_a_chunk() {
        let keys = keyring("correct horse battery");
        let cipher = keys.seal(Mode::File).unwrap();
        let plain: Vec<u8> = (0..300_000u32).map(|i| i as u8).collect();
        let sealed = seal(&cipher, &plain);
        let mut decryptor = Decryptor::new(keys.open(&sealed).unwrap(), 2);
        let mut out = Vec::new();
        decryptor.update(&sealed[cipher.offset(2) as usize..], &mut out).unwrap();
        decryptor.finish(&mut out).unwrap();
        assert_eq!(out, plain[2 * cipher.chunk() as usize..]);
    }
}
