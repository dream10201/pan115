pub mod auth;
mod files;
mod model;
mod offline;
pub mod oss;
pub mod upload;

pub use files::{MAX_PAGE, PAGE, Sort, SortField};
pub use model::*;
pub use offline::Clear;

use std::sync::{Arc, LazyLock, RwLock};
use std::time::Duration;

use reqwest::Method;
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use serde_json::Value;

const API: &str = "https://proapi.115.com/open";
const PASSPORT: &str = "https://passportapi.115.com/open";
const TIMEOUT: Duration = Duration::from_secs(30);

pub const USER_AGENT: &str = concat!("pan115/", env!("CARGO_PKG_VERSION"));

/// Refresh-token failures that can only be resolved by authorizing again.
const TERMINAL_REFRESH: [i64; 6] = [40140114, 40140115, 40140116, 40140119, 40140120, 40140137];
const TOKEN_REJECTED: [i64; 2] = [40140125, 40140126];

pub type Result<T, E = Error> = std::result::Result<T, E>;
pub type Params = Vec<(&'static str, String)>;

#[derive(Debug, Clone, thiserror::Error)]
pub enum Error {
    #[error("网络错误：{0}")]
    Network(String),
    #[error("{message}（{code}）")]
    Api { code: i64, message: String },
    #[error("登录已失效，请重新授权")]
    Unauthorized,
    #[error("响应解析失败：{0}")]
    Decode(String),
    #[error("{0}")]
    Local(String),
}

impl From<reqwest::Error> for Error {
    fn from(error: reqwest::Error) -> Self {
        Self::Network(error.without_url().to_string())
    }
}

impl From<std::io::Error> for Error {
    fn from(error: std::io::Error) -> Self {
        Self::Local(error.to_string())
    }
}

macro_rules! params {
    ($($key:literal => $value:expr),* $(,)?) => {
        vec![$(($key, ($value).to_string())),*]
    };
}
pub(crate) use params;

pub(crate) fn http() -> &'static reqwest::Client {
    static HTTP: LazyLock<reqwest::Client> = LazyLock::new(|| {
        reqwest::Client::builder()
            .user_agent(USER_AGENT)
            .connect_timeout(Duration::from_secs(15))
            .read_timeout(Duration::from_secs(90))
            .build()
            .expect("HTTP client")
    });
    &HTTP
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Tokens {
    pub access_token: String,
    pub refresh_token: String,
    /// Unix timestamp (seconds) at which `access_token` expires.
    pub expires_at: i64,
}

type Persist = Box<dyn Fn(&Tokens) + Send + Sync>;

/// Authenticated API client. Cheap to clone; all clones share one token session.
#[derive(Clone)]
pub struct Client {
    session: Arc<Session>,
}

struct Session {
    tokens: RwLock<Tokens>,
    refreshing: tokio::sync::Mutex<()>,
    persist: Persist,
    cache: files::Cache,
    upload_token: upload::TokenCache,
}

impl std::fmt::Debug for Client {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Client")
    }
}

impl Client {
    /// `persist` is invoked with every rotated token pair so it can be stored atomically.
    pub fn new(tokens: Tokens, persist: impl Fn(&Tokens) + Send + Sync + 'static) -> Self {
        Self {
            session: Arc::new(Session {
                tokens: RwLock::new(tokens),
                refreshing: tokio::sync::Mutex::new(()),
                persist: Box::new(persist),
                cache: files::Cache::default(),
                upload_token: upload::TokenCache::default(),
            }),
        }
    }

    fn tokens(&self) -> Tokens {
        self.session.tokens.read().unwrap().clone()
    }

    async fn access_token(&self) -> Result<String> {
        let tokens = self.tokens();
        if tokens.expires_at - now() > 300 {
            Ok(tokens.access_token)
        } else {
            self.refresh(&tokens.access_token).await
        }
    }

    /// Rotates the token pair unless another caller already replaced `stale`.
    async fn refresh(&self, stale: &str) -> Result<String> {
        let _guard = self.session.refreshing.lock().await;
        let current = self.tokens();
        if current.access_token != stale {
            return Ok(current.access_token);
        }
        let fresh = auth::refresh(&current.refresh_token)
            .await
            .map_err(|error| match error {
                Error::Api { code, .. } if TERMINAL_REFRESH.contains(&code) => Error::Unauthorized,
                error => error,
            })?;
        *self.session.tokens.write().unwrap() = fresh.clone();
        (self.session.persist)(&fresh);
        Ok(fresh.access_token)
    }

    async fn call(&self, method: Method, path: &str, params: Params) -> Result<Value> {
        let url = format!("{API}{path}");
        let mut retried = false;
        loop {
            let token = self.access_token().await?;
            let request = if method == Method::GET {
                http().get(&url).query(&params)
            } else {
                let form = params
                    .iter()
                    .fold(reqwest::multipart::Form::new(), |form, (key, value)| {
                        form.text(*key, value.clone())
                    });
                http().request(method.clone(), &url).multipart(form)
            };
            let body = request.bearer_auth(&token).timeout(TIMEOUT).send().await?;
            let body: Value = body.error_for_status()?.json().await?;
            match check(&body) {
                Err(Error::Api { code, .. }) if TOKEN_REJECTED.contains(&code) && !retried => {
                    retried = true;
                    self.refresh(&token).await?;
                }
                result => return result.map(|()| body),
            }
        }
    }

    async fn get(&self, path: &str, params: Params) -> Result<Value> {
        self.call(Method::GET, path, params).await
    }

    async fn post(&self, path: &str, params: Params) -> Result<Value> {
        self.call(Method::POST, path, params).await
    }

    /// Posts a request that changes the drive's contents, invalidating cached listings
    /// whether or not it succeeded, since a failed batch may have been applied in part.
    async fn change(&self, path: &str, params: Params) -> Result<()> {
        let result = self.post(path, params).await.map(drop);
        self.touch();
        result
    }
}

/// Validates the common `{state, code, message}` envelope shared by all endpoints.
fn check(body: &Value) -> Result<()> {
    let state = match &body["state"] {
        Value::Bool(state) => *state,
        Value::Number(state) => state.as_i64() == Some(1),
        _ => true,
    };
    let code = model::de::to_i64(&body["code"]);
    if state && code == 0 {
        return Ok(());
    }
    let message = ["message", "error", "msg"]
        .iter()
        .filter_map(|key| body[key].as_str())
        .find(|message| !message.is_empty())
        .unwrap_or("请求失败")
        .to_owned();
    Err(Error::Api { code, message })
}

fn decode<T: DeserializeOwned>(value: &Value) -> Result<T> {
    T::deserialize(value).map_err(|error| Error::Decode(error.to_string()))
}

pub fn now() -> i64 {
    chrono::Utc::now().timestamp()
}
