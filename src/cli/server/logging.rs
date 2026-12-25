//! Logs go to stderr. They can be held back for a moment and shown later.

use crate::core::connect::issue::LogTail;
use std::{
    io::{IsTerminal, Write},
    sync::Mutex,
};
use tracing_subscriber::{EnvFilter, layer::SubscriberExt, util::SubscriberInitExt};

static HELD: Mutex<Option<Vec<u8>>> = Mutex::new(None);

struct Stderr;

impl Write for Stderr {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        match &mut *HELD.lock().unwrap_or_else(|e| e.into_inner()) {
            Some(held) => held.extend_from_slice(buf),
            None => std::io::stderr().write_all(buf)?,
        }
        Ok(buf.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        std::io::stderr().flush()
    }
}

/// Shows the held lines when dropped, also when start-up fails.
pub struct Hold(());

impl Drop for Hold {
    fn drop(&mut self) {
        if let Some(lines) = HELD.lock().unwrap_or_else(|e| e.into_inner()).take() {
            let _ = std::io::stderr().write_all(&lines);
        }
    }
}

pub fn hold() -> Hold {
    HELD.lock().unwrap_or_else(|e| e.into_inner()).get_or_insert_default();
    Hold(())
}

/// Sets up logging at a `LOG_LEVEL` name; `INFO` when absent or unknown. Other crates log warnings only.
pub fn init(level: Option<&str>) {
    let filter = EnvFilter::new(format!("warn,crabwire={}", directive(level)));
    let lines = tracing_subscriber::fmt::layer()
        .with_writer(|| Stderr)
        .with_ansi(std::io::stderr().is_terminal())
        .with_target(false);
    let set = tracing_subscriber::registry().with(filter).with(lines).with(LogTail).try_init();
    if set.is_err() {
        tracing::debug!("logging is set up already");
    }
}

fn directive(level: Option<&str>) -> &'static str {
    match level.unwrap_or_default().to_ascii_uppercase().as_str() {
        "TRACE" => "trace",
        "DEBUG" => "debug",
        "WARN" | "WARNING" => "warn",
        "ERROR" | "CRITICAL" | "FATAL" => "error",
        _ => "info",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn level_names() {
        assert_eq!(directive(None), "info");
        assert_eq!(directive(Some("warning")), "warn");
        assert_eq!(directive(Some("Critical")), "error");
        assert_eq!(directive(Some("loud")), "info");
    }

    #[test]
    fn held_lines_come_out_once() {
        let hold = hold();
        Stderr.write_all(b"early line\n").unwrap();
        assert_eq!(HELD.lock().unwrap().as_deref(), Some(&b"early line\n"[..]));
        drop(hold);
        assert!(HELD.lock().unwrap().is_none());
    }
}
