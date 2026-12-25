//! Sliding-window counters, in memory. Buckets are independent: filling one never evicts keys of another.

use std::{
    collections::{HashMap, VecDeque},
    sync::{LazyLock, Mutex},
    time::Instant,
};

const MAX_KEYS: usize = 5000;

/// `(hits, window in seconds)` of a bucket. Names ignore case, `_`, `-` and a trailing "failure".
fn rule(name: &str) -> (usize, f64) {
    match name {
        "register" => (20, 3600.0),
        "token" => (120, 600.0),
        "authorize" | "passkey options" => (60, 600.0),
        "bearer" | "companion bearer" | "pairing request" | "webhook" | "webhook unknown" => (20, 600.0),
        "companion update report" => (6, 1800.0),
        "owner setup" => (8, 600.0),
        "owner setup all" => (120, 600.0),
        "sign in refusal audit" => (1, 60.0),
        "missing bearer audit" | "webhook duplicate audit" | "device key audit" | "large body audit" => (1, 600.0),
        "hook state" => (300, 600.0),
        // pairing, companion pair, login link, passkey and hook failures
        _ => (10, 600.0),
    }
}

/// The canonical spelling, also used in audit rows and refusals.
pub fn canonical(bucket: &str) -> String {
    let name = bucket.to_lowercase().replace(['_', '-'], " ");
    let name = name.strip_suffix(" failures").or(name.strip_suffix(" failure")).unwrap_or(&name);
    match name {
        "connect" => "pairing",
        "connect register" => "pairing request",
        "login" => "login link",
        "setup" => "owner setup",
        _ => name,
    }
    .to_string()
}

#[derive(Default)]
struct Bucket {
    keys: HashMap<String, Hits>,
    /// Latest time seen; time never runs backwards inside a bucket.
    now: f64,
    swept: f64,
    seq: u64,
}

#[derive(Default)]
struct Hits {
    at: VecDeque<f64>,
    seq: u64,
}

impl Bucket {
    /// Seconds until `key` may try again, or `None` when it is below the limit.
    fn full(&mut self, key: &str, (max, window): (usize, f64), now: f64) -> Option<u64> {
        self.now = self.now.max(now);
        let hits = self.keys.get_mut(key)?;
        while hits.at.front().is_some_and(|t| t + window <= self.now) {
            hits.at.pop_front();
        }
        let oldest = hits.at.front().filter(|_| hits.at.len() >= max)?;
        Some(((oldest + window - self.now).ceil() as u64).max(1))
    }

    fn add(&mut self, key: &str, (max, window): (usize, f64), now: f64) {
        self.now = self.now.max(now);
        if self.now - self.swept > window {
            self.swept = self.now;
            self.keys.retain(|_, h| h.at.back().is_some_and(|t| t + window > self.now));
        }
        if self.keys.len() >= MAX_KEYS && !self.keys.contains_key(key) {
            let oldest = self.keys.iter().min_by_key(|(_, h)| h.seq).map(|(k, _)| k.clone());
            oldest.and_then(|k| self.keys.remove(&k));
        }
        self.seq += 1;
        let hits = self.keys.entry(key.to_string()).or_default();
        hits.seq = self.seq;
        hits.at.push_back(self.now);
        if hits.at.len() > max {
            hits.at.pop_front();
        }
    }
}

#[derive(Default)]
pub struct Limiter {
    buckets: Mutex<HashMap<String, Bucket>>,
}

impl Limiter {
    fn bucket<T>(&self, name: &str, f: impl FnOnce(&mut Bucket, (usize, f64)) -> T) -> T {
        let name = canonical(name);
        let rule = rule(&name);
        let mut buckets = self.buckets.lock().unwrap_or_else(|e| e.into_inner());
        f(buckets.entry(name).or_default(), rule)
    }

    /// Seconds to wait when the key has used up its hits. Counts nothing.
    pub fn full(&self, bucket: &str, key: &str) -> Option<u64> {
        self.bucket(bucket, |b, rule| b.full(key, rule, now()))
    }

    pub fn add(&self, bucket: &str, key: &str) {
        self.bucket(bucket, |b, rule| b.add(key, rule, now()));
    }

    /// Counts a hit, or returns the seconds to wait. A refused hit is not counted.
    pub fn hit(&self, bucket: &str, key: &str) -> Result<(), u64> {
        self.bucket(bucket, |b, rule| {
            let now = now();
            match b.full(key, rule, now) {
                Some(wait) => Err(wait),
                None => {
                    b.add(key, rule, now);
                    Ok(())
                }
            }
        })
    }
}

/// Monotonic seconds.
fn now() -> f64 {
    static START: LazyLock<Instant> = LazyLock::new(Instant::now);
    START.elapsed().as_secs_f64()
}

#[cfg(test)]
mod tests {
    use super::*;

    const RULE: (usize, f64) = (2, 10.0);

    #[test]
    fn window_slides_and_refusals_do_not_count() {
        let mut b = Bucket::default();
        b.add("a", RULE, 100.0);
        assert_eq!(b.full("a", RULE, 101.0), None);
        b.add("a", RULE, 105.0);
        assert_eq!(b.full("a", RULE, 105.5), Some(5));
        assert_eq!(b.full("a", RULE, 109.99), Some(1));
        assert_eq!(b.full("b", RULE, 109.0), None);
        assert_eq!(b.full("a", RULE, 110.0), None);
    }

    #[test]
    fn a_clock_that_steps_back_does_not_extend_the_lock() {
        let mut b = Bucket::default();
        b.add("a", RULE, 100.0);
        b.add("a", RULE, 50.0);
        assert_eq!(b.full("a", RULE, 40.0), Some(10));
        assert_eq!(b.full("a", RULE, 110.0), None);
    }

    #[test]
    fn eviction_takes_the_least_recently_hit_key() {
        let mut b = Bucket::default();
        for i in 0..MAX_KEYS {
            b.add(&i.to_string(), RULE, 1.0);
        }
        b.add("0", RULE, 2.0);
        b.add("new", RULE, 2.0);
        assert_eq!(b.keys.len(), MAX_KEYS);
        assert!(b.keys.contains_key("0") && b.keys.contains_key("new") && !b.keys.contains_key("1"));
        b.add("later", RULE, 100.0);
        assert_eq!(b.keys.len(), 1);
    }

    #[test]
    fn bucket_names_are_forgiving_and_separate() {
        let l = Limiter::default();
        for _ in 0..20 {
            l.hit("bearer failure", "ip").unwrap();
        }
        assert!(l.hit("BEARER", "ip").is_err());
        assert!(l.full("bearer_failures", "ip").is_some());
        assert!(l.hit("companion-bearer", "ip").is_ok());
        assert_eq!(canonical("connect"), "pairing");
    }
}
