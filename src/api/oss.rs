//! Minimal Aliyun OSS client (V1 signatures with STS credentials and upload callbacks).

use std::collections::BTreeMap;
use std::io::{Read, Seek, SeekFrom};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use base64::Engine;
use base64::engine::general_purpose::STANDARD as BASE64;
use bytes::Bytes;
use futures::{StreamExt, TryStreamExt, stream};
use hmac::{Hmac, KeyInit, Mac};
use reqwest::header::{AUTHORIZATION, CONTENT_LENGTH, CONTENT_TYPE, DATE, ETAG};
use reqwest::{Body, Method, RequestBuilder, Response, StatusCode};
use sha1::Sha1;
use super::upload::Open;
use super::{Error, Result, check, http};

const SINGLE_MAX: u64 = 64 << 20;
const MIN_PART: u64 = 16 << 20;
const MAX_PARTS: u64 = 9_000;
const PARALLEL_PARTS: usize = 3;
const CHUNK: usize = 256 << 10;
const RETRIES: u32 = 3;
const OCTET_STREAM: &str = "application/octet-stream";

#[derive(Debug, Clone)]
pub struct Target {
    pub endpoint: String,
    pub bucket: String,
    pub object: String,
    pub callback: String,
    pub callback_var: String,
}

#[derive(Debug, Clone)]
pub struct Credentials {
    pub key_id: String,
    pub key_secret: String,
    pub security_token: String,
    /// Per-connection limit in bytes per second.
    pub rate: Option<u64>,
}

/// Uploads the `size` bytes of `content` to `target`, adding transferred bytes to `progress`.
pub async fn upload(
    content: &Open,
    size: u64,
    target: &Target,
    credentials: &Credentials,
    progress: &Arc<AtomicU64>,
) -> Result<()> {
    let oss = Oss { target, credentials };
    if size <= SINGLE_MAX {
        let bytes = read(content, 0, size).await?;
        let mut headers = oss.callback();
        headers.extend(oss.traffic_limit());
        let response = oss.send(Method::PUT, "", &headers, bytes, progress).await?;
        verify_callback(&finish(response).await?)
    } else {
        oss.multipart(content, size, progress).await
    }
}

struct Oss<'a> {
    target: &'a Target,
    credentials: &'a Credentials,
}

type Headers = Vec<(&'static str, String)>;

impl Oss<'_> {
    async fn multipart(&self, content: &Open, size: u64, progress: &Arc<AtomicU64>) -> Result<()> {
        let response = self
            .request(Method::POST, "?uploads", OCTET_STREAM, &[])
            .send()
            .await?;
        let body = finish(response).await?;
        let upload_id = xml_value(&body, "UploadId")
            .ok_or_else(|| Error::Decode("缺少 UploadId".into()))?
            .to_owned();

        let part_size = MIN_PART.max(size.div_ceil(MAX_PARTS));
        let parts: Vec<(u64, String)> = stream::iter(1..=size.div_ceil(part_size))
            .map(|number| {
                let offset = (number - 1) * part_size;
                let length = part_size.min(size - offset);
                self.part(content, number, offset, length, &upload_id, progress)
            })
            .buffered(PARALLEL_PARTS)
            .try_collect()
            .await?;

        let manifest: String = parts
            .iter()
            .map(|(number, etag)| format!("<Part><PartNumber>{number}</PartNumber><ETag>{etag}</ETag></Part>"))
            .collect();
        let response = self
            .request(Method::POST, &format!("?uploadId={upload_id}"), "application/xml", &self.callback())
            .body(format!("<CompleteMultipartUpload>{manifest}</CompleteMultipartUpload>"))
            .send()
            .await?;
        verify_callback(&finish(response).await?)
    }

    async fn part(
        &self,
        content: &Open,
        number: u64,
        offset: u64,
        length: u64,
        upload_id: &str,
        progress: &Arc<AtomicU64>,
    ) -> Result<(u64, String)> {
        let bytes = read(content, offset, length).await?;
        let query = format!("?partNumber={number}&uploadId={upload_id}");
        let response = self
            .send(Method::PUT, &query, &self.traffic_limit(), bytes, progress)
            .await?;
        let etag = response
            .headers()
            .get(ETAG)
            .and_then(|etag| etag.to_str().ok())
            .map(str::to_owned);
        finish(response).await?;
        Ok((number, etag.ok_or_else(|| Error::Decode("缺少 ETag".into()))?))
    }

    /// Sends `bytes`, retrying network and server errors and rolling `progress`
    /// back for every failed attempt.
    async fn send(
        &self,
        method: Method,
        query: &str,
        headers: &[(&'static str, String)],
        bytes: Bytes,
        progress: &Arc<AtomicU64>,
    ) -> Result<Response> {
        let mut attempt = 0;
        loop {
            let sent = Arc::new(AtomicU64::new(0));
            let result = self
                .request(method.clone(), query, OCTET_STREAM, headers)
                .header(CONTENT_LENGTH, bytes.len())
                .body(counted(bytes.clone(), progress.clone(), sent.clone()))
                .send()
                .await;
            if result.as_ref().is_ok_and(|response| response.status().is_success()) {
                return Ok(result?);
            }
            progress.fetch_sub(sent.load(Ordering::Relaxed), Ordering::Relaxed);
            let retryable = result.as_ref().map_or(true, |response| response.status().is_server_error());
            attempt += 1;
            if !retryable || attempt > RETRIES {
                return Ok(result?);
            }
            tokio::time::sleep(Duration::from_secs(u64::from(attempt))).await;
        }
    }

    fn request(&self, method: Method, query: &str, content_type: &str, extra: &[(&'static str, String)]) -> RequestBuilder {
        let Target { endpoint, bucket, object, .. } = self.target;
        let date = chrono::Utc::now().format("%a, %d %b %Y %H:%M:%S GMT").to_string();

        let mut headers: BTreeMap<&str, &str> = extra.iter().map(|(k, v)| (*k, v.as_str())).collect();
        headers.insert("x-oss-security-token", &self.credentials.security_token);
        let resource = format!("/{bucket}/{object}{query}");
        let signature = sign(&self.credentials.key_secret, &method, content_type, &date, &headers, &resource);

        headers
            .into_iter()
            .fold(
                http().request(method, format!("{endpoint}/{}{query}", encode_object(object))),
                |request, (key, value)| request.header(key, value),
            )
            .header(DATE, date)
            .header(CONTENT_TYPE, content_type)
            .header(AUTHORIZATION, format!("OSS {}:{signature}", self.credentials.key_id))
    }

    fn callback(&self) -> Headers {
        [("x-oss-callback", &self.target.callback), ("x-oss-callback-var", &self.target.callback_var)]
            .into_iter()
            .filter(|(_, value)| !value.is_empty())
            .map(|(key, value)| (key, BASE64.encode(value)))
            .collect()
    }

    fn traffic_limit(&self) -> Headers {
        self.credentials
            .rate
            .map(|rate| ("x-oss-traffic-limit", (rate * 8).clamp(819_200, 838_860_800).to_string()))
            .into_iter()
            .collect()
    }
}

/// OSS V1 request signature: `base64(hmac_sha1(secret, string_to_sign))`.
fn sign(
    secret: &str,
    method: &Method,
    content_type: &str,
    date: &str,
    oss_headers: &BTreeMap<&str, &str>,
    resource: &str,
) -> String {
    let canonical: String = oss_headers.iter().map(|(k, v)| format!("{k}:{v}\n")).collect();
    let to_sign = format!("{method}\n\n{content_type}\n{date}\n{canonical}{resource}");
    let mut mac = Hmac::<Sha1>::new_from_slice(secret.as_bytes()).expect("HMAC accepts keys of any length");
    mac.update(to_sign.as_bytes());
    BASE64.encode(mac.finalize().into_bytes())
}

fn counted(bytes: Bytes, progress: Arc<AtomicU64>, sent: Arc<AtomicU64>) -> Body {
    let chunks = (0..bytes.len())
        .step_by(CHUNK)
        .map(move |start| bytes.slice(start..bytes.len().min(start + CHUNK)));
    Body::wrap_stream(stream::iter(chunks).map(move |chunk| {
        let length = chunk.len() as u64;
        progress.fetch_add(length, Ordering::Relaxed);
        sent.fetch_add(length, Ordering::Relaxed);
        Ok::<_, std::io::Error>(chunk)
    }))
}

async fn read(content: &Open, offset: u64, length: u64) -> Result<Bytes> {
    let open = content.clone();
    let buffer = tokio::task::spawn_blocking(move || {
        let mut reader = open()?;
        reader.seek(SeekFrom::Start(offset))?;
        let mut buffer = Vec::with_capacity(length as usize);
        reader.take(length).read_to_end(&mut buffer)?;
        Ok::<_, std::io::Error>(buffer)
    })
    .await
    .map_err(|error| Error::Local(error.to_string()))??;
    if buffer.len() as u64 != length {
        return Err(Error::Local("文件在上传过程中被修改".into()));
    }
    Ok(buffer.into())
}

async fn finish(response: Response) -> Result<String> {
    let status = response.status();
    let body = response.text().await?;
    // 203 means the object was stored but the upload callback failed.
    if status.is_success() && status != StatusCode::NON_AUTHORITATIVE_INFORMATION {
        return Ok(body);
    }
    let message = xml_value(&body, "Message").unwrap_or(&body);
    Err(Error::Api {
        code: i64::from(status.as_u16()),
        message: format!("上传失败：{}", message.chars().take(200).collect::<String>()),
    })
}

fn verify_callback(body: &str) -> Result<()> {
    serde_json::from_str(body).map_or(Ok(()), |value| check(&value))
}

fn xml_value<'a>(xml: &'a str, tag: &str) -> Option<&'a str> {
    let start = xml.find(&format!("<{tag}>"))? + tag.len() + 2;
    let end = start + xml[start..].find(&format!("</{tag}>"))?;
    Some(&xml[start..end])
}

fn encode_object(object: &str) -> String {
    object
        .bytes()
        .map(|byte| match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' | b'/' => {
                char::from(byte).to_string()
            }
            _ => format!("%{byte:02X}"),
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extracts_xml_values() {
        let xml = "<InitiateMultipartUploadResult><UploadId>abc123</UploadId></InitiateMultipartUploadResult>";
        assert_eq!(xml_value(xml, "UploadId"), Some("abc123"));
        assert_eq!(xml_value(xml, "Missing"), None);
    }

    #[test]
    fn encodes_object_keys() {
        assert_eq!(encode_object("a/b c+d.txt"), "a/b%20c%2Bd.txt");
    }

    #[test]
    fn signs_canonical_request() {
        let headers = BTreeMap::from([("x-oss-security-token", "tok"), ("x-oss-callback", "Y2I=")]);
        let signature = sign(
            "secret",
            &Method::PUT,
            "application/octet-stream",
            "Thu, 17 Nov 2005 18:49:58 GMT",
            &headers,
            "/bucket/dir/obj?partNumber=1&uploadId=u1",
        );
        assert_eq!(signature, "2s9LdvjUQTNntaDlJIKR4lIskFM=");
    }
}
