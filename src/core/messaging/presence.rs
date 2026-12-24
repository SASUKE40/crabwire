//! Who is reading right now: open waits and streams, recent reads, and the live Claude Code channel.

use crate::{app::SharedApp, util::now};
use std::{
    collections::HashMap,
    sync::{Mutex, MutexGuard},
};

/// An agent counts as offline this long after its last read.
const OFFLINE_AFTER_S: f64 = 300.0;

#[derive(Default)]
pub struct State {
    readers: Mutex<HashMap<String, Reader>>,
    /// Open channel streams by agent and project.
    channels: Mutex<HashMap<(String, Option<String>), usize>>,
    /// Conversations whose answers are being relayed.
    pub(super) relaying: Mutex<std::collections::HashSet<String>>,
}

#[derive(Default)]
struct Reader {
    open: usize,
    last: f64,
}

pub(super) fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

impl State {
    /// Marks the agent as reading until the guard is dropped.
    pub(crate) fn reading(app: &SharedApp, agent: &str) -> Reading {
        lock(&app.messaging.readers).entry(agent.to_string()).or_default().open += 1;
        Reading { app: app.clone(), agent: agent.to_string() }
    }
    /// Notes a single read.
    pub(crate) fn touch(app: &SharedApp, agent: &str) {
        lock(&app.messaging.readers).entry(agent.to_string()).or_default().last = now();
    }
    pub(super) fn is_online(&self, agent: &str) -> bool {
        lock(&self.readers).get(agent).is_some_and(|r| r.open > 0 || r.last > now() - OFFLINE_AFTER_S)
    }
    /// Marks a live channel for the agent and project until the guard is dropped.
    pub(crate) fn channel(app: &SharedApp, agent: &str, project: Option<&str>) -> Channel {
        let key = (agent.to_string(), project.map(str::to_string));
        *lock(&app.messaging.channels).entry(key.clone()).or_default() += 1;
        Channel { app: app.clone(), key }
    }
    pub(super) fn has_channel(&self, agent: &str, project: Option<&str>) -> bool {
        lock(&self.channels).contains_key(&(agent.to_string(), project.map(str::to_string)))
    }
}

pub(crate) struct Reading {
    app: SharedApp,
    agent: String,
}

impl Drop for Reading {
    fn drop(&mut self) {
        if let Some(r) = lock(&self.app.messaging.readers).get_mut(&self.agent) {
            r.open -= 1;
            r.last = now();
        }
    }
}

pub(crate) struct Channel {
    app: SharedApp,
    key: (String, Option<String>),
}

impl Drop for Channel {
    fn drop(&mut self) {
        let mut channels = lock(&self.app.messaging.channels);
        if let Some(n) = channels.get_mut(&self.key) {
            *n -= 1;
            if *n == 0 {
                channels.remove(&self.key);
            }
        }
    }
}
