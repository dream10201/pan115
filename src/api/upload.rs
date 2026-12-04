//! Upload scheduling: hashing, instant-upload check and object-storage credentials.

use std::fs::File;
use std::io::{self, Read, Seek, SeekFrom};
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};

use serde::Deserialize;
use sha1::{Digest as _, Sha1};

use super::model::de;
use super::oss::{Credentials, Target};
use super::{Client, Error, Result, decode, params};

const PREID_LEN: u64 = 128 * 1024;

/// Upper-case SHA-1 of the whole file and of its first 128 KiB.
#[derive(Debug, Clone)]
pub struct Digest {
    pub sha1: String,
    pub preid: String,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct UploadInit {
    #[serde(deserialize_with = "de::i64")]
    pub status: i64,
    pub pick_code: String,
    pub bucket: String,
    pub object: String,
    pub endpoint: String,
    pub callback: Callback,
    pub sign_key: String,
    pub sign_check: String,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct Callback {
    pub callback: String,
    pub callback_var: String,
}

#[derive(Debug, Deserialize)]
struct Token {
    endpoint: String,
    #[serde(rename = "AccessKeyId")]
    key_id: String,
    #[serde(rename = "AccessKeySecret")]
    key_secret: String,
    #[serde(rename = "SecurityToken")]
    security_token: String,
    #[serde(default)]
    transfer_config: TransferConfig,
}

#[derive(Debug, Default, Deserialize)]
struct TransferConfig {
    #[serde(default, deserialize_with = "de::u64")]
    rate: u64,
}

impl UploadInit {
    pub fn is_instant(&self) -> bool {
        self.status == 2
    }

    pub fn needs_signature(&self) -> bool {
        (6..=8).contains(&self.status) && !self.sign_key.is_empty()
    }

    pub fn target(&self, fallback_endpoint: &str) -> Target {
        let endpoint = if self.endpoint.is_empty() { fallback_endpoint } else { &self.endpoint };
        Target {
            endpoint: endpoint.trim_end_matches('/').to_owned(),
            bucket: self.bucket.clone(),
            object: self.object.clone(),
            callback: self.callback.callback.clone(),
            callback_var: self.callback.callback_var.clone(),
        }
    }
}

impl Client {
    pub async fn upload_init(
        &self,
        name: &str,
        size: u64,
        folder: &str,
        digest: &Digest,
        signature: Option<(&str, &str)>,
    ) -> Result<UploadInit> {
        let mut params = params! {
            "file_name" => name,
            "file_size" => size,
            "target" => format!("U_1_{folder}"),
            "fileid" => &digest.sha1,
            "preid" => &digest.preid,
            "topupload" => 0,
            "upload_v2" => 1,
        };
        if let Some((key, value)) = signature {
            params.extend(params! { "sign_key" => key, "sign_val" => value });
        }
        decode(&self.post("/upload/init", params).await?["data"])
    }

    pub async fn upload_credentials(&self) -> Result<(String, Credentials)> {
        let token: Token =
            decode(&self.get("/upload/get_token", params! { "upload_v2" => 1 }).await?["data"])?;
        let credentials = Credentials {
            key_id: token.key_id,
            key_secret: token.key_secret,
            security_token: token.security_token,
            rate: (token.transfer_config.rate > 0).then_some(token.transfer_config.rate),
        };
        Ok((token.endpoint, credentials))
    }
}

/// Hashes `path`, adding every processed byte to `progress`. Blocking.
pub fn digest(path: &Path, progress: &AtomicU64) -> io::Result<Digest> {
    let mut file = File::open(path)?;
    let mut whole = Sha1::new();
    let mut head = Sha1::new();
    let mut seen = 0u64;
    let mut buffer = vec![0; 1 << 20];
    loop {
        let read = file.read(&mut buffer)?;
        if read == 0 {
            break;
        }
        let chunk = &buffer[..read];
        whole.update(chunk);
        if seen < PREID_LEN {
            head.update(&chunk[..chunk.len().min((PREID_LEN - seen) as usize)]);
        }
        seen += read as u64;
        progress.fetch_add(read as u64, Ordering::Relaxed);
    }
    Ok(Digest {
        sha1: hex(&whole.finalize()),
        preid: hex(&head.finalize()),
    })
}

/// Upper-case SHA-1 of the inclusive byte range `"start-end"` requested by the server. Blocking.
pub fn range_sha1(path: &Path, range: &str) -> Result<String> {
    let invalid = || Error::Local(format!("无效的校验范围：{range}"));
    let (start, end) = range.split_once('-').ok_or_else(invalid)?;
    let start: u64 = start.trim().parse().map_err(|_| invalid())?;
    let end: u64 = end.trim().parse().map_err(|_| invalid())?;
    if end < start {
        return Err(invalid());
    }
    let mut file = File::open(path)?;
    file.seek(SeekFrom::Start(start))?;
    let mut bytes = Vec::new();
    file.take(end - start + 1).read_to_end(&mut bytes)?;
    Ok(hex(&Sha1::digest(&bytes)))
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02X}")).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn digests_match_reference_values() {
        let path = std::env::temp_dir().join("pan115-digest-test");
        std::fs::write(&path, b"hello world").unwrap();
        let progress = AtomicU64::new(0);
        let digest = digest(&path, &progress).unwrap();
        assert_eq!(digest.sha1, "2AAE6C35C94FCFB415DBE95F408B9CE91EE846ED");
        assert_eq!(digest.preid, digest.sha1);
        assert_eq!(progress.load(Ordering::Relaxed), 11);
        assert_eq!(range_sha1(&path, "0-4").unwrap(), hex(&Sha1::digest(b"hello")));
        std::fs::remove_file(path).unwrap();
    }
}
