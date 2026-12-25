//! What the endpoints share: answers, strict bodies and query parameters.

use crate::{Error, app::SharedApp, http::guard};
use axum::{
    Json,
    body::Bytes,
    extract::{FromRequest, FromRequestParts, Request},
    http::{StatusCode, header, request::Parts},
    response::{IntoResponse, Response},
};
use guard::Form;
use serde::de::DeserializeOwned;
use serde_json::{Value, json};
use std::{convert::Infallible, ops::RangeInclusive};

pub type Answer<T = Value> = Result<Json<T>, Failure>;

/// An error in the shape of the console API: `{"error": code, "detail"?: sentence}`.
#[derive(Debug, Clone, PartialEq)]
pub struct Failure {
    pub status: u16,
    pub code: String,
    pub detail: Option<String>,
}

impl Failure {
    pub fn new(status: u16, code: impl Into<String>) -> Self {
        Self { status, code: code.into(), detail: None }
    }
    pub fn detail(self, detail: impl Into<String>) -> Self {
        Self { detail: Some(detail.into()), ..self }
    }
    /// Body or parameters that do not fit the endpoint.
    pub fn invalid() -> Self {
        Self::new(400, "invalid_request")
    }
    /// A read parameter that cannot be used.
    pub fn param(name: &str) -> Self {
        Self::new(400, format!("invalid {name}"))
    }
    /// The sentence itself in `error`, for endpoints whose failures the console shows as they are.
    pub fn sentence(e: Error) -> Self {
        match e.status {
            500 => e.into(),
            413 => Self::new(413, e.code),
            status => Self::new(status, e.message),
        }
    }
}

impl From<Error> for Failure {
    fn from(e: Error) -> Self {
        if e.status == 500 {
            tracing::error!(code = e.code, "{}", e.message);
            return Self::new(500, "internal_server_error");
        }
        Self::new(e.status, e.code)
    }
}

impl IntoResponse for Failure {
    fn into_response(self) -> Response {
        let mut body = json!({"error": self.code});
        if let Some(detail) = self.detail {
            body["detail"] = detail.into();
        }
        guard::reply(self.status, body)
    }
}

/// Strict JSON body: the right content type, an object, no unknown fields (`T` must deny them), no coercion.
pub struct Body<T>(pub T);

impl<T: DeserializeOwned> FromRequest<SharedApp> for Body<T> {
    type Rejection = Failure;

    async fn from_request(req: Request, app: &SharedApp) -> Result<Self, Failure> {
        let kind = req.headers().get(header::CONTENT_TYPE).and_then(|v| v.to_str().ok()).unwrap_or_default();
        if !essence(kind).eq_ignore_ascii_case("application/json") {
            return Err(Failure::invalid());
        }
        let bytes = bytes(req, app).await?;
        // A struct would also accept its fields as an array.
        if bytes.trim_ascii_start().first() != Some(&b'{') {
            return Err(Failure::invalid());
        }
        serde_json::from_slice(&bytes).map(Self).map_err(|_| Failure::invalid())
    }
}

/// Media type without its parameters.
pub fn essence(content_type: &str) -> &str {
    content_type.split(';').next().unwrap_or_default().trim()
}

pub async fn bytes(req: Request, app: &SharedApp) -> Result<Bytes, Failure> {
    Bytes::from_request(req, app).await.map_err(|e| match e.into_response().status() {
        StatusCode::PAYLOAD_TOO_LARGE => Failure::new(413, "request_too_large"),
        _ => Failure::invalid(),
    })
}

/// Query string of a read.
pub struct Params(pub Form);

impl<S: Send + Sync> FromRequestParts<S> for Params {
    type Rejection = Infallible;

    async fn from_request_parts(parts: &mut Parts, _: &S) -> Result<Self, Infallible> {
        Ok(Self(Form::parse(parts.uri.query().unwrap_or_default().as_bytes())))
    }
}

impl Params {
    /// A parameter that has a value. An empty one counts as not given.
    pub fn text(&self, name: &str) -> Option<&str> {
        self.0.find(name).filter(|v| !v.is_empty())
    }

    /// As `text`, for values of at most `max` characters without NUL.
    pub fn short(&self, name: &str, max: usize) -> Result<Option<&str>, Failure> {
        match self.text(name) {
            Some(v) if v.chars().count() > max || v.contains('\0') => Err(Failure::param(name)),
            v => Ok(v),
        }
    }

    /// Plain decimal digits inside `range`.
    pub fn int(&self, name: &str, range: RangeInclusive<i64>) -> Result<Option<i64>, Failure> {
        let Some(text) = self.0.find(name) else { return Ok(None) };
        let plain = (1..=19).contains(&text.len()) && text.bytes().all(|b| b.is_ascii_digit());
        let number = plain.then(|| text.parse().ok()).flatten().filter(|n| range.contains(n));
        number.map(Some).ok_or_else(|| Failure::param(name))
    }

    /// Exactly `true` or `false`.
    pub fn switch(&self, name: &str) -> Result<bool, Failure> {
        match self.0.find(name) {
            None | Some("false") => Ok(false),
            Some("true") => Ok(true),
            Some(_) => Err(Failure::param(name)),
        }
    }
}
