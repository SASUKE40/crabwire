//! A signed-in console for the tests of the API.

use crate::{app::SharedApp, http};
use axum::{
    Router,
    body::{Body, to_bytes},
    http::{HeaderMap, Request, header},
};
use serde_json::{Value, json};
use tower::ServiceExt;

pub const ORIGIN: &str = "https://crabwire.example.com";

pub struct Console {
    pub router: Router,
    cookie: String,
    csrf: String,
}

/// An answer; `body` is null when it is not JSON.
pub struct Got {
    pub status: u16,
    pub headers: HeaderMap,
    pub bytes: Vec<u8>,
    pub text: String,
    pub body: Value,
}

impl Console {
    /// Signs in with a one-time link, as `crabwire open` does.
    pub async fn new(app: &SharedApp) -> Self {
        let router = http::router(app.clone());
        let (url, _) = http::login::create_link(app).unwrap();
        let token = url.rsplit_once("#t=").unwrap().1;
        let post = Request::post("/auth/link").header("origin", ORIGIN).header("content-type", "application/json");
        let made = raw(&router, post.body(json!({"token": token}).to_string().into()).unwrap()).await;
        let cookie = made.headers[header::SET_COOKIE].to_str().unwrap().split(';').next().unwrap().to_string();
        let session = Request::get("/auth/session").header("cookie", &cookie).body(Body::empty()).unwrap();
        let csrf = raw(&router, session).await.body["csrf"].as_str().unwrap().to_string();
        Self { router, cookie, csrf }
    }

    pub fn request(&self, method: &str, path: &str) -> axum::http::request::Builder {
        let request = Request::builder().method(method).uri(format!("/api{path}"));
        request.header("cookie", &self.cookie).header("x-csrf-token", &self.csrf)
    }

    pub async fn send(&self, request: Request<Body>) -> Got {
        raw(&self.router, request).await
    }

    /// Status and body of a read.
    pub async fn get(&self, path: &str) -> (u16, Value) {
        let got = self.send(self.request("GET", path).body(Body::empty()).unwrap()).await;
        (got.status, got.body)
    }

    /// Status and body of a write; a null body is left out.
    pub async fn call(&self, method: &str, path: &str, body: Value) -> (u16, Value) {
        let request = self.request(method, path);
        let got = match body {
            Value::Null => self.send(request.body(Body::empty()).unwrap()).await,
            body => {
                let request = request.header("content-type", "application/json; charset=utf-8");
                self.send(request.body(body.to_string().into()).unwrap()).await
            }
        };
        (got.status, got.body)
    }
}

pub async fn raw(router: &Router, request: Request<Body>) -> Got {
    let res = router.clone().oneshot(request).await.unwrap();
    let (parts, body) = res.into_parts();
    let bytes = to_bytes(body, usize::MAX).await.unwrap().to_vec();
    let body = serde_json::from_slice(&bytes).unwrap_or_default();
    let text = String::from_utf8_lossy(&bytes).into_owned();
    Got { status: parts.status.as_u16(), headers: parts.headers, bytes, text, body }
}

/// `{"error": code}`
pub fn error(code: &str) -> Value {
    json!({"error": code})
}
