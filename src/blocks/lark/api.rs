//! Calls to the open platform: access token, rate limits, errors.

use super::{Bot, Lark, TITLE};
use crate::{Error, Result, app::SharedApp, util};
use reqwest::{Method, RequestBuilder, Response, StatusCode};
use serde_json::{Value, json};
use std::time::Duration;

const WAIT: Duration = Duration::from_secs(10);
const MAX_BODY: usize = 8 << 20;
/// Pauses before the second and third attempt when Lark names none.
const PAUSES: [f64; 2] = [1.0, 2.0];
const MAX_PAUSE: f64 = 60.0;
/// The access token is renewed this long before it ends.
const EARLY: f64 = 300.0;
const EXPIRED: i64 = 99991663;
const LIMITED: [i64; 2] = [99991400, 230020];

struct Answer {
    status: StatusCode,
    /// Lark's own result; 0 is success.
    code: i64,
    pause: Option<f64>,
    body: Value,
}

impl Answer {
    fn is_ok(&self) -> bool {
        self.status.is_success() && self.code == 0
    }
    fn is_limited(&self) -> bool {
        self.status == StatusCode::TOO_MANY_REQUESTS || LIMITED.contains(&self.code)
    }
    fn is_expired(&self) -> bool {
        self.status == StatusCode::UNAUTHORIZED || self.code == EXPIRED
    }
    fn result(self) -> Result<Value> {
        if self.is_ok() {
            return Ok(self.body);
        }
        let code = if self.code == 0 { i64::from(self.status.as_u16()) } else { self.code };
        Err(Error::upstream(format!("Lark API error {code}")))
    }
}

impl Lark {
    /// Calls `/open-apis/<path>` and returns the whole answer.
    pub(super) async fn call(
        &self,
        app: &SharedApp,
        method: Method,
        path: &str,
        body: Option<&Value>,
    ) -> Result<Value> {
        let mut renewed = false;
        loop {
            let token = self.access(app).await?;
            let request = |r: RequestBuilder| r.bearer_auth(&token);
            let answer = self.attempt(app, &method, path, body, request).await?;
            if !answer.is_expired() || renewed {
                return answer.result();
            }
            renewed = true;
            let mut live = self.live();
            if live.access.as_ref().is_some_and(|(used, _)| *used == token) {
                live.access = None;
            }
        }
    }

    async fn access(&self, app: &SharedApp) -> Result<String> {
        if let Some((token, _)) = self.live().access.as_ref().filter(|(_, until)| *until > util::now()) {
            return Ok(token.clone());
        }
        let credentials = self.credentials(app).filter(|_| self.connects());
        let credentials =
            credentials.ok_or_else(|| Error::conflict("Lark is not connected. Save its credentials first."))?;
        let body = json!({"app_id": credentials.app_id, "app_secret": credentials.app_secret});
        let path = "auth/v3/tenant_access_token/internal";
        let answer = self.attempt(app, &Method::POST, path, Some(&body), |r| r).await?;
        self.live().refused = !answer.is_ok() && !answer.is_limited() && !answer.status.is_server_error();
        let answer = answer.result()?;
        let token = answer["tenant_access_token"].as_str().filter(|t| !t.is_empty());
        let token = token.ok_or_else(|| Error::upstream("Lark gave no access token."))?.to_string();
        let until = util::now() + answer["expire"].as_f64().unwrap_or(0.0) - EARLY;
        // Credentials that were replaced meanwhile must not leave their token behind.
        if self.credentials(app).is_some_and(|now| now == credentials) {
            self.live().access = Some((token.clone(), until));
        }
        Ok(token)
    }

    /// One request, sent again while Lark asks to slow down.
    async fn attempt(
        &self,
        app: &SharedApp,
        method: &Method,
        path: &str,
        body: Option<&Value>,
        sign: impl Fn(RequestBuilder) -> RequestBuilder,
    ) -> Result<Answer> {
        let url = format!("{}/open-apis/{path}", self.base.as_str().trim_end_matches('/'));
        let mut pauses = PAUSES.into_iter();
        loop {
            let mut request = sign(app.net.api.request(method.clone(), &url).timeout(WAIT));
            if let Some(body) = body {
                request = request.json(body);
            }
            let answer = match request.send().await {
                Ok(response) => read(response).await,
                Err(_) => None,
            };
            let Some(answer) = answer.filter(|a| !a.status.is_server_error()) else {
                self.health.failed(app, &self.cfg.name, TITLE);
                return Err(Error::upstream("Lark did not answer. Try again later."));
            };
            self.health.ok(app, &self.cfg.name);
            match pauses.next().filter(|_| answer.is_limited()) {
                Some(pause) => tokio::time::sleep(Duration::from_secs_f64(answer.pause.unwrap_or(pause))).await,
                None => return Ok(answer),
            }
        }
    }

    pub(super) async fn identify(&self, app: &SharedApp) -> Result<Bot> {
        let info = self.call(app, Method::GET, "bot/v3/info", None).await?;
        let bot = &info["bot"];
        let open_id = bot["open_id"].as_str().filter(|id| !id.is_empty());
        let open_id =
            open_id.ok_or_else(|| Error::upstream("Lark did not say which bot this is. Turn on the app's bot."))?;
        Ok(Bot { open_id: open_id.into(), name: bot["app_name"].as_str().unwrap_or_default().into() })
    }
}

/// `None` when the answer breaks off, is too large, or is a success without JSON.
async fn read(mut response: Response) -> Option<Answer> {
    let status = response.status();
    let pause = ["x-ogw-ratelimit-reset", "retry-after"].iter().find_map(|name| {
        let seconds = response.headers().get(*name)?.to_str().ok()?.trim().parse::<f64>().ok()?;
        (0.0..=MAX_PAUSE).contains(&seconds).then_some(seconds)
    });
    let mut raw = vec![];
    while let Some(chunk) = response.chunk().await.ok()? {
        if raw.len() + chunk.len() > MAX_BODY {
            return None;
        }
        raw.extend_from_slice(&chunk);
    }
    let body: Option<Value> = serde_json::from_slice(&raw).ok();
    if body.is_none() && status.is_success() {
        return None;
    }
    let body = body.unwrap_or_default();
    Some(Answer { status, code: body["code"].as_i64().unwrap_or(0), pause, body })
}
