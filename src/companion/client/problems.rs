//! Health problems and how often to try again (sections 5 and 7).

use super::api::{Api, Failure};
use serde_json::json;
use std::{
    collections::{BTreeMap, BTreeSet},
    sync::{Mutex, MutexGuard, PoisonError},
    time::Duration,
};
use tokio::sync::Notify;

/// Problems a device may report, with the sentence `status` prints.
pub const KNOWN: [(&str, &str); 5] = [
    ("capability_loop", "A local connection stopped and is being restarted."),
    ("hook_queue", "Local agent hooks sent more events than the companion could take."),
    ("progress_post", "Progress of a running job did not reach the server."),
    ("reply_retry", "An answer from a local agent could not be delivered."),
    ("result_post", "The result of a job did not reach the server."),
];

/// Length of one second; tests make it shorter.
#[derive(Clone, Copy)]
pub struct Pace(pub f64);

impl Pace {
    pub fn secs(self, seconds: f64) -> Duration {
        Duration::from_secs_f64(seconds * self.0)
    }
}

/// Delays of 1, 2, 4 ... `max` seconds.
pub struct Backoff {
    base: f64,
    max: f64,
}

impl Backoff {
    pub fn new(max: f64) -> Self {
        Self { base: 1.0, max }
    }
    pub fn reset(&mut self) {
        self.base = 1.0;
    }
    pub fn wait(&mut self) -> f64 {
        let delay = self.base;
        self.base = (delay * 2.0).min(self.max);
        delay
    }
    /// Spreads reconnects of many devices.
    pub fn jittered(&mut self) -> f64 {
        let max = self.max;
        (self.wait() * rand::random_range(0.8..=1.2)).clamp(1.0, max)
    }
}

#[derive(Default)]
pub struct Problems {
    inner: Mutex<Inner>,
    changed: Notify,
}

#[derive(Default)]
struct Inner {
    /// Last observation per key. A key that was never observed is never posted.
    seen: BTreeMap<&'static str, bool>,
    failing_loops: BTreeSet<String>,
    /// What the server believes is failing.
    reported: BTreeSet<String>,
}

impl Problems {
    fn lock(&self) -> MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Records an observation. Returns whether the set of current problems changed.
    pub fn set(&self, key: &'static str, failed: bool) -> bool {
        let before = self.lock().seen.insert(key, failed);
        self.changed.notify_one();
        before.unwrap_or(false) != failed
    }

    /// `capability_loop` lasts until no loop is failing.
    pub fn set_loop(&self, name: &str, failed: bool) -> bool {
        let any = {
            let mut inner = self.lock();
            if failed {
                inner.failing_loops.insert(name.into());
            } else {
                inner.failing_loops.remove(name);
            }
            !inner.failing_loops.is_empty()
        };
        self.set("capability_loop", any)
    }

    pub fn is_loop_failing(&self, name: &str) -> bool {
        self.lock().failing_loops.contains(name)
    }

    pub fn current(&self) -> Vec<String> {
        self.lock().seen.iter().filter(|(_, failed)| **failed).map(|(key, _)| key.to_string()).collect()
    }

    /// Posts every transition the server has not seen, starting from the list it gave in `hello`.
    pub async fn sync(&self, api: &Api, pace: Pace, reported: Vec<String>) -> Failure {
        self.lock().reported = reported.into_iter().collect();
        loop {
            let next = {
                let inner = self.lock();
                inner.seen.iter().map(|(k, f)| (*k, *f)).find(|(k, f)| inner.reported.contains(*k) != *f)
            };
            let Some((key, failed)) = next else {
                self.changed.notified().await;
                continue;
            };
            match api.post("health", &json!({"problem": key, "failed": failed})).await {
                Ok(_) if failed => {
                    self.lock().reported.insert(key.into());
                }
                Ok(_) => {
                    self.lock().reported.remove(key);
                }
                Err(Failure::Revoked) => return Failure::Revoked,
                Err(_) => tokio::time::sleep(pace.secs(5.0)).await,
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn delays_double_up_to_the_limit() {
        let mut backoff = Backoff::new(60.0);
        let delays: Vec<f64> = (0..8).map(|_| backoff.wait()).collect();
        assert_eq!(delays, [1.0, 2.0, 4.0, 8.0, 16.0, 32.0, 60.0, 60.0]);
        backoff.reset();
        assert_eq!(backoff.wait(), 1.0);
        for _ in 0..200 {
            assert!((1.0..=60.0).contains(&backoff.jittered()));
        }
    }

    #[test]
    fn all_loops_must_recover() {
        let problems = Problems::default();
        assert!(problems.set_loop("codex", true));
        assert!(!problems.set_loop("rex", true));
        assert!(!problems.set_loop("codex", false));
        assert_eq!(problems.current(), ["capability_loop"]);
        assert!(problems.set_loop("rex", false));
        assert!(problems.current().is_empty());
    }
}
