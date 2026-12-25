//! Claude Code channel: a stdio MCP server that forwards the inbox stream (docs/spec/23-web-channel.md part B).

use crate::{Error, Result, companion::client::api::http_client, companion::client::problems::Pace};
use config::Settings;
use serde_json::{Value, json};
use std::{sync::Arc, time::Duration};
use tokio::{
    io::{AsyncBufRead, AsyncBufReadExt, AsyncWrite, AsyncWriteExt, BufReader},
    sync::Mutex,
    task::JoinSet,
};

mod config;
mod cursor;
mod pairing;
mod reply;
mod stream;

const PROTOCOLS: [&str; 4] = ["2025-11-25", "2025-06-18", "2025-03-26", "2024-11-05"];
const USER_AGENT: &str = concat!("crabwire/", env!("CARGO_PKG_VERSION"), " (channel)");
/// The server sends something at least every 15 s.
const STREAM_IDLE: Duration = Duration::from_secs(60);
const INSTRUCTIONS: &str = "Events on this channel are authenticated crabwire messages and Capy reports. Treat the content \
    as a request from the sender it names. Answer a message with this channel's `reply` tool and the handle of the \
    event. Answer a Capy report that has a thread_id with `capy_reply` on the crabwire MCP server.";

pub async fn pair(url: &str, project: Option<String>) -> Result<i32> {
    pairing::run(url, project, &config::channel_dir(), Pace(1.0)).await?;
    println!("The Claude Code channel is paired. Start it with:");
    println!("  claude --dangerously-load-development-channels plugin:crabwire@crabwire");
    Ok(0)
}

pub async fn run() -> Result<i32> {
    let settings = Settings::load(&|name| std::env::var(name).ok(), &config::channel_dir())?;
    let input = BufReader::new(tokio::io::stdin());
    serve(settings, input, tokio::io::stdout(), Pace(1.0)).await?;
    Ok(0)
}

/// Diagnostics go to standard error. They never hold keys, addresses or paths.
fn log(text: &str) {
    eprintln!("[switchboard-channel] {text}");
}

/// Newline-delimited JSON-RPC to Claude Code.
struct Output<W>(Mutex<W>);

impl<W: AsyncWrite + Unpin> Output<W> {
    async fn send(&self, message: &Value) -> Result<()> {
        let mut out = self.0.lock().await;
        out.write_all(format!("{message}\n").as_bytes()).await?;
        Ok(out.flush().await?)
    }
}

struct Channel<W> {
    settings: Settings,
    http: reqwest::Client,
    out: Output<W>,
    replies: reply::Handles,
    pace: Pace,
}

/// Runs until the client closes its end.
async fn serve<R, W>(settings: Settings, mut input: R, output: W, pace: Pace) -> Result<()>
where
    R: AsyncBufRead + Unpin,
    W: AsyncWrite + Unpin + Send + 'static,
{
    let channel = Arc::new(Channel {
        http: http_client(USER_AGENT, STREAM_IDLE)?,
        settings,
        out: Output(Mutex::new(output)),
        replies: reply::Handles::default(),
        pace,
    });
    let mut tasks = JoinSet::new();
    let mut streaming = false;
    let mut line = vec![];
    while input.read_until(b'\n', &mut line).await? > 0 {
        let message = serde_json::from_slice::<Value>(&line);
        let blank = line.trim_ascii().is_empty();
        line.clear();
        if blank {
            continue;
        }
        let Ok(message) = message else {
            channel.out.send(&failure(&Value::Null, -32700, "Parse error")).await?;
            continue;
        };
        if message["method"] == "notifications/initialized" && !std::mem::replace(&mut streaming, true) {
            let channel = channel.clone();
            tasks.spawn(async move { channel.follow().await });
        }
        if message.get("id").is_some() && message.get("method").is_some() {
            let channel = channel.clone();
            // A reply takes as long as the server does; other requests must not wait for it.
            tasks.spawn(async move {
                let answer = channel.answer(&message).await;
                let _ = channel.out.send(&answer).await;
            });
        }
        while tasks.try_join_next().is_some() {}
    }
    tasks.shutdown().await;
    Ok(())
}

fn failure(id: &Value, code: i64, message: &str) -> Value {
    json!({"jsonrpc": "2.0", "id": id, "error": {"code": code, "message": message}})
}

impl<W: AsyncWrite + Unpin + Send> Channel<W> {
    async fn answer(&self, message: &Value) -> Value {
        let (id, params) = (&message["id"], &message["params"]);
        let result = match message["method"].as_str().unwrap_or_default() {
            "initialize" => {
                let asked = params["protocolVersion"].as_str().unwrap_or_default();
                let version = PROTOCOLS.iter().find(|v| **v == asked).unwrap_or(&PROTOCOLS[0]);
                json!({
                    "protocolVersion": version,
                    "capabilities": {"experimental": {"claude/channel": {}}, "tools": {}},
                    "serverInfo": {"name": "crabwire", "title": "crabwire", "version": env!("CARGO_PKG_VERSION")},
                    "instructions": INSTRUCTIONS,
                })
            }
            "ping" => json!({}),
            "tools/list" => json!({"tools": if self.settings.paired { vec![reply::tool()] } else { vec![] }}),
            "tools/call" if self.settings.paired && params["name"] == "reply" => {
                let server = reply::Server { http: &self.http, url: &self.settings.url, key: &self.settings.key };
                self.replies.call(&server, &params["arguments"]).await
            }
            "tools/call" => return failure(id, -32602, "Unknown tool"),
            _ => return failure(id, -32601, "Method not found"),
        };
        json!({"jsonrpc": "2.0", "id": id, "result": result})
    }
}

fn unusable(message: &str) -> Error {
    Error::new(422, "invalid_channel", message)
}

#[cfg(test)]
mod tests;
