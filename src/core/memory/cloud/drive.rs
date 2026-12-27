//! Google Drive: folders and Markdown files.

use super::{Fail, Made, Service, Step, address, send};
use crate::{app::SharedApp, core::memory::archive, core::memory::entry::Entry, util};
use reqwest::{Method, Response};
use serde_json::{Value, json};

const HOST: &str = "www.googleapis.com";
const FOLDER: &str = "application/vnd.google-apps.folder";
const FILES: &str = "/drive/v3/files";
const UPLOAD: &str = "/upload/drive/v3/files";

pub struct File {
    pub name: String,
    pub kind: &'static str,
    pub bytes: Vec<u8>,
}

impl File {
    pub fn note(e: &Entry) -> Self {
        let name = e.title.split(|c: char| c.is_control() || "/\\".contains(c)).collect::<Vec<_>>().join(" ");
        Self { name: format!("{}.md", name.trim()), kind: "text/markdown", bytes: archive::markdown(e).into_bytes() }
    }
}

pub struct Link {
    app: SharedApp,
}

async fn answer(response: Response) -> Step<Value> {
    let status = response.status().as_u16();
    let body: Value = response.json().await.unwrap_or_default();
    match status {
        200..300 => Ok(body),
        404 => Err(Fail::Gone),
        _ => {
            let why = body["error"]["message"].as_str().unwrap_or("no reason given");
            let text = format!("Google Drive answered with status {status}: {}", util::clip(why, 200));
            // 403 covers the storage being full and the interface being switched off, so nothing else works either.
            Err(if status == 403 { Fail::Broken(text) } else { Fail::Refused(text) })
        }
    }
}

fn made(body: &Value) -> Step<Made> {
    let id = body["id"].as_str().ok_or_else(|| Fail::Broken("Google Drive sent an unexpected answer.".into()))?;
    Ok(Made { id: id.into(), url: body["webViewLink"].as_str().map(str::to_string) })
}

impl Link {
    pub fn new(app: &SharedApp) -> Self {
        Self { app: app.clone() }
    }

    async fn json(&self, method: Method, path: &str, body: Option<Value>) -> Step<Value> {
        let url = address(&self.app, HOST, path);
        let response = send(&self.app, Service::Drive, |http| {
            let request = http.request(method.clone(), &url);
            if let Some(body) = &body { request.json(body) } else { request }
        });
        answer(response.await?).await
    }

    /// Name and content in one request.
    async fn upload(&self, method: Method, path: &str, about: Value, file: &File) -> Step<Value> {
        let edge = format!("crabwire-{}", util::token(18));
        let head = format!(
            "--{edge}\r\nContent-Type: application/json; charset=UTF-8\r\n\r\n{about}\r\n--{edge}\r\nContent-Type: {}\r\n\r\n",
            file.kind
        );
        let body = [head.as_bytes(), &file.bytes, format!("\r\n--{edge}--\r\n").as_bytes()].concat();
        let url = address(&self.app, HOST, &format!("{UPLOAD}{path}?uploadType=multipart&fields=id"));
        let response = send(&self.app, Service::Drive, |http| {
            http.request(method.clone(), &url)
                .header("content-type", format!("multipart/related; boundary={edge}"))
                .body(body.clone())
        });
        answer(response.await?).await
    }

    pub async fn alive(&self, id: &str) -> Step<bool> {
        match self.json(Method::GET, &format!("{FILES}/{id}?fields=id,trashed"), None).await {
            Ok(body) => Ok(body["trashed"] != true),
            Err(Fail::Gone) => Ok(false),
            Err(e) => Err(e),
        }
    }

    pub async fn folder(&self, parent: Option<&str>, name: &str) -> Step<Made> {
        let mut about = json!({"name": name, "mimeType": FOLDER});
        if let Some(parent) = parent {
            about["parents"] = json!([parent]);
        }
        made(&self.json(Method::POST, &format!("{FILES}?fields=id,webViewLink"), Some(about)).await?)
    }

    pub async fn rename(&self, id: &str, name: &str) -> Step<()> {
        self.json(Method::PATCH, &format!("{FILES}/{id}?fields=id"), Some(json!({"name": name}))).await.map(drop)
    }

    pub async fn create(&self, parent: &str, file: &File) -> Step<Made> {
        let about = json!({"name": file.name, "mimeType": file.kind, "parents": [parent]});
        made(&self.upload(Method::POST, "", about, file).await?)
    }

    pub async fn replace(&self, id: &str, file: &File) -> Step<()> {
        self.upload(Method::PATCH, &format!("/{id}"), json!({"name": file.name}), file).await.map(drop)
    }

    /// Into the bin, where the owner can still get it back.
    pub async fn remove(&self, id: &str) -> Step<()> {
        self.json(Method::PATCH, &format!("{FILES}/{id}?fields=id"), Some(json!({"trashed": true}))).await.map(drop)
    }
}
