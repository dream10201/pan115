//! OAuth 2.0 device-code flow with PKCE: the user scans a QR code with the 115 app.

use std::time::Duration;

use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use serde::Deserialize;
use serde_json::Value;
use sha2::{Digest, Sha256};

use super::model::de;
use super::{PASSPORT, Result, TIMEOUT, Tokens, check, decode, http, now};

const QR_STATUS: &str = "https://qrcodeapi.115.com/get/status/";
const LONG_POLL: Duration = Duration::from_secs(60);

/// A pending authorization: the QR code to show plus what is needed to finish it.
#[derive(Debug, Clone)]
pub struct DeviceLogin {
    qrcode: String,
    uid: String,
    time: i64,
    sign: String,
    verifier: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum QrStatus {
    Waiting,
    Scanned,
    Confirmed,
    Expired,
}

#[derive(Debug, Deserialize)]
struct DeviceCode {
    uid: String,
    #[serde(deserialize_with = "de::i64")]
    time: i64,
    qrcode: String,
    sign: String,
}

#[derive(Debug, Deserialize)]
struct Grant {
    access_token: String,
    refresh_token: String,
    #[serde(deserialize_with = "de::i64")]
    expires_in: i64,
}

impl From<Grant> for Tokens {
    fn from(grant: Grant) -> Self {
        Self {
            access_token: grant.access_token,
            refresh_token: grant.refresh_token,
            expires_at: now() + grant.expires_in,
        }
    }
}

impl DeviceLogin {
    pub fn qrcode(&self) -> &str {
        &self.qrcode
    }
}

/// Requests a device code for `app_id`.
pub async fn begin(app_id: String) -> Result<DeviceLogin> {
    let verifier = URL_SAFE_NO_PAD.encode(rand::random::<[u8; 48]>());
    let challenge = URL_SAFE_NO_PAD.encode(Sha256::digest(verifier.as_bytes()));
    let code: DeviceCode = passport(
        "/authDeviceCode",
        &[
            ("client_id", app_id.as_str()),
            ("code_challenge", &challenge),
            ("code_challenge_method", "sha256"),
        ],
    )
    .await?;
    Ok(DeviceLogin {
        qrcode: code.qrcode,
        uid: code.uid,
        time: code.time,
        sign: code.sign,
        verifier,
    })
}

/// Long-polls the QR code state; returns [`QrStatus::Waiting`] when the poll times out.
pub async fn poll(login: DeviceLogin) -> Result<QrStatus> {
    let response = http()
        .get(QR_STATUS)
        .query(&[("uid", login.uid.as_str()), ("time", &login.time.to_string()), ("sign", &login.sign)])
        .timeout(LONG_POLL)
        .send()
        .await;
    let body: Value = match response {
        Ok(response) => response.error_for_status()?.json().await?,
        Err(error) if error.is_timeout() => return Ok(QrStatus::Waiting),
        Err(error) => return Err(error.into()),
    };
    if de::to_i64(&body["state"]) == 0 {
        return Ok(QrStatus::Expired);
    }
    Ok(match de::to_i64(&body["data"]["status"]) {
        1 => QrStatus::Scanned,
        2 => QrStatus::Confirmed,
        status if status < 0 => QrStatus::Expired,
        _ => QrStatus::Waiting,
    })
}

/// Exchanges a confirmed device code for tokens.
pub async fn finish(login: DeviceLogin) -> Result<Tokens> {
    let grant: Grant = passport(
        "/deviceCodeToToken",
        &[("uid", login.uid.as_str()), ("code_verifier", &login.verifier)],
    )
    .await?;
    Ok(grant.into())
}

pub(super) async fn refresh(refresh_token: &str) -> Result<Tokens> {
    let grant: Grant = passport("/refreshToken", &[("refresh_token", refresh_token)]).await?;
    Ok(grant.into())
}

async fn passport<T: serde::de::DeserializeOwned>(path: &str, form: &[(&str, &str)]) -> Result<T> {
    let body: Value = http()
        .post(format!("{PASSPORT}{path}"))
        .form(form)
        .timeout(TIMEOUT)
        .send()
        .await?
        .error_for_status()?
        .json()
        .await?;
    check(&body)?;
    decode(&body["data"])
}
