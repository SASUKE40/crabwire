//! Sliding-window counters for the companion endpoints, kept in memory.

use std::{
    collections::{HashMap, VecDeque},
    sync::Mutex,
    time::{Duration, Instant},
};

const MAX_KEYS: usize = 5000;

pub struct Window {
    max: usize,
    span: Duration,
    hits: Mutex<HashMap<String, VecDeque<Instant>>>,
}

impl Window {
    pub fn new(max: usize, seconds: u64) -> Self {
        Self { max, span: Duration::from_secs(seconds), hits: Mutex::default() }
    }

    /// Whole seconds until the key may try again, or `None` while it is under the limit.
    pub fn blocked(&self, key: &str) -> Option<u64> {
        self.blocked_at(key, Instant::now())
    }

    pub fn hit(&self, key: &str) {
        self.hit_at(key, Instant::now());
    }

    fn blocked_at(&self, key: &str, now: Instant) -> Option<u64> {
        let hits = self.hits.lock().unwrap_or_else(|e| e.into_inner());
        let hits = hits.get(key)?;
        let live = hits.iter().filter(|t| now.duration_since(**t) < self.span).count();
        // The window frees up when the oldest hit that still matters leaves it.
        let oldest = hits.get(hits.len().checked_sub(self.max)?).filter(|_| live >= self.max)?;
        let left = self.span.saturating_sub(now.duration_since(*oldest));
        Some((left.as_secs_f64().ceil() as u64).max(1))
    }

    fn hit_at(&self, key: &str, now: Instant) {
        let mut hits = self.hits.lock().unwrap_or_else(|e| e.into_inner());
        if !hits.contains_key(key) && hits.len() >= MAX_KEYS {
            hits.retain(|_, h| h.back().is_some_and(|t| now.duration_since(*t) < self.span));
            if hits.len() >= MAX_KEYS
                && let Some(idle) = hits.iter().min_by_key(|(_, h)| h.back().copied()).map(|(k, _)| k.clone())
            {
                hits.remove(&idle);
            }
        }
        let entry = hits.entry(key.to_string()).or_default();
        entry.push_back(now);
        if entry.len() > self.max {
            entry.pop_front();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn blocks_after_the_limit_and_recovers() {
        let w = Window::new(3, 600);
        let t = Instant::now();
        for i in 0..3 {
            assert_eq!(w.blocked_at("a", t), None);
            w.hit_at("a", t + Duration::from_secs(i));
        }
        assert_eq!(w.blocked_at("a", t + Duration::from_secs(10)), Some(590));
        assert_eq!(w.blocked_at("b", t), None);
        assert_eq!(w.blocked_at("a", t + Duration::from_millis(599_900)), Some(1));
        assert_eq!(w.blocked_at("a", t + Duration::from_secs(600)), None);
    }

    #[test]
    fn evicts_the_idlest_key() {
        let w = Window::new(1, 600);
        let t = Instant::now();
        for i in 0..=MAX_KEYS {
            w.hit_at(&i.to_string(), t + Duration::from_millis(i as u64));
        }
        assert_eq!(w.blocked_at("0", t), None);
        assert!(w.blocked_at("1", t + Duration::from_secs(10)).is_some());
    }
}
