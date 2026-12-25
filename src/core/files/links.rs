//! Signed single-use links: `GET /files/get/{id}` and `PUT /files/put/{id}`.

use super::{Row, SealedFile, blocking, finish, note_read, readable, settings, too_large};
use crate::{Error, Result, app::SharedApp, core::access, types::Caller, util};
use axum::{
    Json, Router,
    body::{Body, Bytes},
    extract::{Path, Query, State},
    http::{HeaderMap, Method, StatusCode, header},
    response::{IntoResponse, Response},
    routing::{get, put},
};
use futures::StreamExt;
use rusqlite::{OptionalExtension, params};
use serde::Deserialize;
use serde_json::{Value, json};
use std::{
    io::{self, Read, Seek, SeekFrom, Write},
    ops::Range,
};
use tokio::sync::mpsc;
use tokio_stream::wrappers::ReceiverStream;

pub fn routes() -> Router<SharedApp> {
    Router::new().route("/files/get/{id}", get(download)).route("/files/put/{id}", put(upload))
}

pub(super) fn base(app: &SharedApp) -> Result<String> {
    app.cfg.public_url().ok_or_else(|| {
        Error::invalid(
            "File links need a public URL. Use file_upload and file_read, or ask the owner to set public_url.",
        )
    })
}

/// Key of the link signatures, made on first use and stored sealed.
fn link_key(app: &SharedApp) -> Result<Vec<u8>> {
    const CONTEXT: &str = "file-link-key";
    let mut cached = app.files.link_key.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(key) = &*cached {
        return Ok(key.clone());
    }
    let key = match app.store.kv_get("files", CONTEXT)?.and_then(|s| util::b64_decode(&s)) {
        Some(sealed) => app.file_sealer.open(CONTEXT, &sealed)?,
        None => {
            let key = util::random_bytes::<32>();
            app.store.kv_set("files", CONTEXT, &util::b64(app.file_sealer.seal(CONTEXT, &key)))?;
            key.to_vec()
        }
    };
    *cached = Some(key.clone());
    Ok(key)
}

/// A link to one file for one caller. `kind` is `get` or `put`.
pub(super) fn mint(app: &SharedApp, who: &Caller, kind: &str, file: &str, base: &str, ttl: u64) -> Result<String> {
    let nonce = hex::encode(util::random_bytes::<16>());
    let expires = util::now() as u64 + ttl;
    let payload = json!({"k": kind, "f": file, "r": who.agent, "o": u8::from(who.owner), "e": expires, "n": nonce});
    let payload = util::b64url(payload.to_string());
    let signature = util::b64url(util::hmac_sha256(&link_key(app)?, payload.as_bytes()));
    let caller = serde_json::to_string(who)?;
    app.store
        .with(|c| Ok(c.execute("INSERT INTO file_links VALUES (?1,?2,?3)", params![nonce, caller, expires as f64])?))?;
    Ok(format!("{base}/files/{kind}/{file}?t={payload}.{signature}"))
}

fn closed() -> Error {
    Error::new(404, "link_closed", "This link was used, has expired or is not valid. Ask for a new one.")
}

/// Uses the link up and returns its caller with the rights it has now.
fn redeem(app: &SharedApp, kind: &str, file: &str, token: &str) -> Result<Caller> {
    let (payload, signature) = token.split_once('.').ok_or_else(closed)?;
    let expected = util::hmac_sha256(&link_key(app)?, payload.as_bytes());
    let signature = util::b64url_decode(signature).ok_or_else(closed)?;
    if !util::ct_eq(expected, signature) {
        return Err(closed());
    }
    let claims: Value =
        util::b64url_decode(payload).and_then(|p| serde_json::from_slice(&p).ok()).ok_or_else(closed)?;
    let expired = claims["e"].as_f64().is_none_or(|e| util::now() > e);
    if claims["k"] != kind || claims["f"] != file || expired {
        return Err(closed());
    }
    let caller: Option<String> = app.store.with(|c| {
        let nonce = claims["n"].as_str();
        Ok(c.query_row("DELETE FROM file_links WHERE nonce=?1 RETURNING caller", [nonce], |r| r.get(0)).optional()?)
    })?;
    let caller: Caller = serde_json::from_str(&caller.ok_or_else(closed)?)?;
    access::current(app, &caller)?.ok_or_else(closed)
}

#[derive(Deserialize)]
struct Token {
    #[serde(default)]
    t: String,
}

async fn download(
    State(app): State<SharedApp>,
    method: Method,
    Path(id): Path<String>,
    Query(token): Query<Token>,
    headers: HeaderMap,
) -> Result<Response> {
    // A HEAD request must not use the link up.
    if method != Method::GET {
        return Ok(StatusCode::METHOD_NOT_ALLOWED.into_response());
    }
    let (at, file) = (app.clone(), id.clone());
    let row = blocking(move || {
        let who = redeem(&at, "get", &file, &token.t)?;
        let row = readable(&at, &who, &file).map_err(|_| closed())?;
        note_read(&at, &who, &row);
        super::audited(&at, &who, "download", &row);
        Ok(row)
    })
    .await?;
    serve(&app, row, &headers).await
}

/// The bytes of any finished file with download headers, for the owner's console. Honours `Range`.
pub async fn content(app: &SharedApp, id: &str, headers: &HeaderMap) -> Result<Response> {
    let row = app.store.with(|c| Row::select(c, id))?.filter(Row::done);
    serve(app, row.ok_or_else(|| Error::not_found("This file does not exist or has expired."))?, headers).await
}

/// Checks the whole file before the first byte leaves, then streams it part by part.
async fn serve(app: &SharedApp, row: Row, headers: &HeaderMap) -> Result<Response> {
    let range = headers.get(header::RANGE).and_then(|v| v.to_str().ok()).and_then(|v| parse_range(v, row.size));
    let (status, range) = match range {
        None => (StatusCode::OK, 0..row.size),
        Some(Some(range)) => (StatusCode::PARTIAL_CONTENT, range),
        Some(None) => {
            let all = format!("bytes */{}", row.size);
            return Ok((StatusCode::RANGE_NOT_SATISFIABLE, [(header::CONTENT_RANGE, all)]).into_response());
        }
    };
    let (opened, checked, start) = (app.clone(), row.clone(), range.start);
    let file = blocking(move || {
        checked.verify(&opened)?;
        let mut file = checked.open(&opened)?;
        file.seek(SeekFrom::Start(start))?;
        Ok(file)
    })
    .await?;
    let name: String = row.name.chars().filter(|c| matches!(c, ' '..='~') && !matches!(c, '"' | '\\')).collect();
    let name = if name.trim().is_empty() { "file".into() } else { name };
    let mut response = Response::builder()
        .status(status)
        .header(header::CONTENT_TYPE, "application/octet-stream")
        .header(header::CONTENT_LENGTH, range.end - range.start)
        .header(header::ACCEPT_RANGES, "bytes")
        .header("x-crabwire-sha256", &row.sha256)
        .header(header::CONTENT_DISPOSITION, format!("attachment; filename=\"{name}\""))
        .header(header::CACHE_CONTROL, "no-store")
        .header(header::REFERRER_POLICY, "no-referrer")
        .header(header::X_CONTENT_TYPE_OPTIONS, "nosniff");
    if status == StatusCode::PARTIAL_CONTENT {
        let place = format!("bytes {}-{}/{}", range.start, range.end - 1, row.size);
        response = response.header(header::CONTENT_RANGE, place);
    }
    response
        .body(Body::from_stream(stream(file, range.end - range.start)))
        .map_err(|e| Error::internal(format!("download response: {e}")))
}

fn stream(file: SealedFile, length: u64) -> ReceiverStream<io::Result<Bytes>> {
    let (tx, rx) = mpsc::channel(2);
    tokio::task::spawn_blocking(move || {
        let mut file = file.take(length);
        loop {
            let mut chunk = Vec::with_capacity(256 << 10);
            let read = (&mut file).take(256 << 10).read_to_end(&mut chunk);
            let last = !matches!(read, Ok(n) if n > 0);
            if matches!(read, Ok(0)) || tx.blocking_send(read.map(|_| chunk.into())).is_err() || last {
                return;
            }
        }
    });
    ReceiverStream::new(rx)
}

/// A single byte range. `None` ignores the header, `Some(None)` cannot be satisfied.
fn parse_range(value: &str, size: u64) -> Option<Option<Range<u64>>> {
    let (from, to) = value.trim().strip_prefix("bytes=")?.split_once('-')?;
    let number = |s: &str| if s.is_empty() { Some(None) } else { s.parse::<u64>().ok().map(Some) };
    let range = match (number(from)?, number(to)?) {
        (Some(from), Some(to)) if from > to => return None,
        (Some(from), to) => from..to.map_or(size, |t| t.saturating_add(1).min(size)),
        (None, Some(last)) => size.saturating_sub(last)..size,
        (None, None) => return None,
    };
    Some(Some(range).filter(|r| !r.is_empty()))
}

async fn upload(
    State(app): State<SharedApp>,
    Path(id): Path<String>,
    Query(token): Query<Token>,
    headers: HeaderMap,
    body: Body,
) -> Result<Response> {
    let (at, file) = (app.clone(), id.clone());
    let (who, row, limit) = blocking(move || {
        let who = redeem(&at, "put", &file, &token.t)?;
        let row = at.store.with(|c| Row::select(c, &file))?;
        let row = row.filter(|r| r.status == "waiting" && r.uploader == who.agent).ok_or_else(closed)?;
        let limit = settings(&at)?.max_file_bytes.min(row.want_size.unwrap_or(u64::MAX));
        Ok((who, row, limit))
    })
    .await?;
    let announced = headers.get(header::CONTENT_LENGTH).and_then(|v| v.to_str().ok()?.parse::<u64>().ok());
    let received = if announced.is_some_and(|n| n > limit) {
        Err(too_large(limit))
    } else {
        receive(&app, &row, body, limit).await
    };
    match received {
        Ok(done) => {
            super::audited(&app, &who, "upload", &done);
            Ok(Json(json!({"file": done.record()})).into_response())
        }
        Err(e) => {
            blocking(move || {
                super::discard(&app, &row.id);
                Ok(())
            })
            .await?;
            if e.status >= 500 {
                return Err(e);
            }
            let status = if e.status == 413 { StatusCode::PAYLOAD_TOO_LARGE } else { StatusCode::UNPROCESSABLE_ENTITY };
            Ok((status, Json(json!({"error": "upload_refused", "detail": e.message}))).into_response())
        }
    }
}

/// Hands the body to a blocking writer chunk by chunk.
async fn receive(app: &SharedApp, row: &Row, body: Body, limit: u64) -> Result<Row> {
    let (tx, mut rx) = mpsc::channel::<Bytes>(4);
    let (at, row) = (app.clone(), row.clone());
    let writer = tokio::spawn(blocking(move || {
        let mut file = row.create(&at)?;
        while let Some(chunk) = rx.blocking_recv() {
            if file.len() + chunk.len() as u64 > limit {
                return Err(too_large(limit));
            }
            file.write_all(&chunk)?;
        }
        Ok((at, row, file))
    }));
    let mut body = body.into_data_stream();
    let mut complete = true;
    while let Some(chunk) = body.next().await {
        let Ok(chunk) = chunk else {
            complete = false;
            break;
        };
        // The writer stops early only to report an error.
        if tx.send(chunk).await.is_err() {
            break;
        }
    }
    drop(tx);
    let (app, row, mut file) = writer.await.map_err(|_| Error::internal("a file task stopped"))??;
    if !complete {
        return Err(Error::invalid("The upload was interrupted. Ask for a new link and send the file again."));
    }
    blocking(move || finish(&app, &row, &mut file)).await
}
