//! Upload scheduling: hashing, instant-upload check and object-storage credentials.

use std::io::{self, Read, Seek, SeekFrom};
use std::sync::{Arc, Mutex};
use std::sync::atomic::{AtomicU64, Ordering};

use serde::Deserialize;
use sha1::{Digest as _, Sha1};

use super::model::de;
use super::oss::{Credentials, Target};
use super::{Client, Error, Result, decode, params};

const PREID_LEN: u64 = 128 * 1024;

pub trait ReadSeek: Read + Seek + Send {}
impl<T: Read + Seek + Send> ReadSeek for T {}

/// Opens a fresh reader over the bytes to upload. Blocking.
pub type Open = Arc<dyn Fn() -> io::Result<Box<dyn ReadSeek>> + Send + Sync>;
const TOKEN_MARGIN: i64 = 15 * 60;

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
    #[serde(rename = "Expiration", default)]
    expiration: String,
    #[serde(default)]
    transfer_config: TransferConfig,
}

/// Upload credentials shared by consecutive uploads until shortly before they expire.
#[derive(Default)]
pub(super) struct TokenCache(Mutex<Option<(i64, String, Credentials)>>);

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
            endpoint: bucket_endpoint(endpoint, &self.bucket),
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
        let cached = &self.session.upload_token.0;
        if let Some((expires_at, endpoint, credentials)) = &*cached.lock().unwrap()
            && expires_at - super::now() > TOKEN_MARGIN
        {
            return Ok((endpoint.clone(), credentials.clone()));
        }
        let token: Token =
            decode(&self.get("/upload/get_token", params! { "upload_v2" => 1 }).await?["data"])?;
        let credentials = Credentials {
            key_id: token.key_id,
            key_secret: token.key_secret,
            security_token: token.security_token,
            rate: (token.transfer_config.rate > 0).then_some(token.transfer_config.rate),
        };
        *cached.lock().unwrap() =
            expiry(&token.expiration).map(|expires_at| (expires_at, token.endpoint.clone(), credentials.clone()));
        Ok((token.endpoint, credentials))
    }
}

/// The host serving `bucket`: Aliyun regional endpoints take the bucket as a
/// subdomain, while 115's upload domains are already bound to one.
fn bucket_endpoint(endpoint: &str, bucket: &str) -> String {
    let endpoint = endpoint.trim_end_matches('/');
    match endpoint.split_once("://") {
        Some((scheme, host))
            if !bucket.is_empty() && host.ends_with(".aliyuncs.com") && !host.starts_with(&format!("{bucket}.")) =>
        {
            format!("{scheme}://{bucket}.{host}")
        }
        _ => endpoint.to_owned(),
    }
}

/// Unix time of an `Expiration` value. Zone-less times are read as China Standard Time,
/// which errs early if they turn out to be UTC.
fn expiry(value: &str) -> Option<i64> {
    let value = value.trim();
    if let Ok(seconds) = value.parse::<i64>() {
        return Some(seconds);
    }
    if let Ok(time) = chrono::DateTime::parse_from_rfc3339(value) {
        return Some(time.timestamp());
    }
    let time = chrono::NaiveDateTime::parse_from_str(value, "%Y-%m-%d %H:%M:%S").ok()?;
    Some(time.and_utc().timestamp() - 8 * 3600)
}

/// Hashes `content`, adding every processed byte to `progress`. Blocking.
pub fn digest(mut content: impl Read, progress: &AtomicU64) -> io::Result<Digest> {
    let mut whole = Sha1::new();
    let mut head = Sha1::new();
    let mut seen = 0u64;
    let mut buffer = vec![0; 1 << 20];
    loop {
        let read = content.read(&mut buffer)?;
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
pub fn range_sha1(mut content: impl Read + Seek, range: &str) -> Result<String> {
    let invalid = || Error::Local(format!("无效的校验范围：{range}"));
    let (start, end) = range.split_once('-').ok_or_else(invalid)?;
    let start: u64 = start.trim().parse().map_err(|_| invalid())?;
    let end: u64 = end.trim().parse().map_err(|_| invalid())?;
    if end < start {
        return Err(invalid());
    }
    content.seek(SeekFrom::Start(start))?;
    let mut bytes = Vec::new();
    content.take(end - start + 1).read_to_end(&mut bytes)?;
    Ok(hex(&Sha1::digest(&bytes)))
}

pub(crate) fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02X}")).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn puts_the_bucket_in_aliyun_hosts_only() {
        let bound = "https://fhnfile.oss-cn-shenzhen.aliyuncs.com";
        assert_eq!(bucket_endpoint("https://oss-cn-shenzhen.aliyuncs.com/", "fhnfile"), bound);
        assert_eq!(bucket_endpoint(bound, "fhnfile"), bound);
        assert_eq!(bucket_endpoint("https://up-file.115.com", "fhnfile"), "https://up-file.115.com");
    }

    #[test]
    fn digests_match_reference_values() {
        let content = io::Cursor::new(b"hello world");
        let progress = AtomicU64::new(0);
        let digest = digest(content.clone(), &progress).unwrap();
        assert_eq!(digest.sha1, "2AAE6C35C94FCFB415DBE95F408B9CE91EE846ED");
        assert_eq!(digest.preid, digest.sha1);
        assert_eq!(progress.load(Ordering::Relaxed), 11);
        assert_eq!(range_sha1(content, "0-4").unwrap(), hex(&Sha1::digest(b"hello")));
    }

    #[test]
    fn reads_credential_expiry() {
        assert_eq!(expiry("2026-12-04T08:00:00Z"), Some(1_796_371_200));
        assert_eq!(expiry("2026-12-04 16:00:00"), Some(1_796_371_200));
        assert_eq!(expiry("1796371200"), Some(1_796_371_200));
        assert_eq!(expiry(""), None);
    }
}
