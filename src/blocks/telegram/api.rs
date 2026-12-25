//! Calls of the Bot API. The token is part of every address, so no error may carry one.

use super::pause;
use crate::Error;
use serde_json::Value;
use std::time::Duration;

const TIMEOUT: Duration = Duration::from_secs(10);
const POLL_TIMEOUT: Duration = Duration::from_secs(60);
/// A longer wait than this is reported instead of waited for.
const LONGEST_WAIT_S: f64 = 60.0;
/// Largest picture that is downloaded.
const DOWNLOAD_MAX: usize = 10 << 20;

pub struct Api<'a> {
    pub http: &'a reqwest::Client,
    pub base: &'a str,
    pub token: &'a str,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Failure {
    /// None when Telegram could not be reached or its answer made no sense.
    pub code: Option<u16>,
    pub retry_after: Option<f64>,
}

impl Failure {
    const UNREACHABLE: Self = Self { code: None, retry_after: None };

    /// 401 from any method, or 404 from `getMe`.
    pub fn refuses_token(&self, method: &str) -> bool {
        self.code == Some(401) || (self.code == Some(404) && method == "getMe")
    }

    /// Telegram understood the call and said no.
    pub fn is_refusal(&self) -> bool {
        self.code.is_some_and(|c| (400..500).contains(&c) && c != 429)
    }
}

impl From<Failure> for Error {
    fn from(f: Failure) -> Self {
        Self::upstream(match f.code {
            Some(code) => format!("API error {code}"),
            None => "Telegram did not answer.".into(),
        })
    }
}

type Answer = std::result::Result<Value, Failure>;

impl Api<'_> {
    fn request(&self, method: &str) -> reqwest::RequestBuilder {
        let timeout = if method == "getUpdates" { POLL_TIMEOUT } else { TIMEOUT };
        self.http.post(format!("{}/bot{}/{method}", self.base, self.token)).timeout(timeout)
    }

    pub async fn call(&self, method: &str, body: &Value) -> Answer {
        read(self.request(method).json(body)).await
    }

    /// Waits once when Telegram asks for a pause.
    pub async fn call_patiently(&self, method: &str, body: &Value) -> Answer {
        match self.call(method, body).await {
            Err(Failure { code: Some(429), retry_after }) if retry_after.unwrap_or(1.0) <= LONGEST_WAIT_S => {
                pause(retry_after.unwrap_or(1.0)).await;
                self.call(method, body).await
            }
            other => other,
        }
    }

    pub async fn upload(&self, method: &str, form: reqwest::multipart::Form) -> Answer {
        read(self.request(method).multipart(form)).await
    }

    /// Content of a file that `getFile` named.
    pub async fn download(&self, path: &str) -> std::result::Result<Vec<u8>, Failure> {
        let url = format!("{}/file/bot{}/{path}", self.base, self.token);
        let mut res = self.http.get(url).timeout(TIMEOUT).send().await.map_err(|_| Failure::UNREACHABLE)?;
        if !res.status().is_success() {
            return Err(Failure { code: Some(res.status().as_u16()), retry_after: None });
        }
        let mut out = vec![];
        while let Some(chunk) = res.chunk().await.map_err(|_| Failure::UNREACHABLE)? {
            out.extend_from_slice(&chunk);
            if out.len() > DOWNLOAD_MAX {
                return Err(Failure::UNREACHABLE);
            }
        }
        Ok(out)
    }
}

/// Success needs a 2xx status, `ok: true` and a `result`.
async fn read(request: reqwest::RequestBuilder) -> Answer {
    let res = request.send().await.map_err(|_| Failure::UNREACHABLE)?;
    let status = res.status();
    let mut body: Value = match res.json().await {
        Ok(body) => body,
        Err(_) if status.is_success() => return Err(Failure::UNREACHABLE),
        Err(_) => Value::Null,
    };
    if status.is_success() && body["ok"] == true && !body["result"].is_null() {
        return Ok(body["result"].take());
    }
    let code = body["error_code"].as_u64().and_then(|c| u16::try_from(c).ok());
    let code = code.or((!status.is_success()).then_some(status.as_u16()));
    let retry_after = body["parameters"]["retry_after"].as_f64().filter(|s| *s >= 0.0);
    Err(Failure { code, retry_after })
}
