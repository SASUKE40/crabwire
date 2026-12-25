//! Agent processes the companion keeps, at most one per key.

use crate::{
    Result,
    companion::caps::{fail, shared::lock},
};
use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
};
use tokio::time::Instant;

/// `(agent, conversation root)`; the root is empty for processes shared by all roots.
pub type Key = (&'static str, String);

pub trait Running: Send + Sync + 'static {
    fn closed(&self) -> bool;
    fn stop(&self);
    /// When the last work ended; `None` while there is any.
    fn idle_since(&self) -> Option<Instant>;
}

/// Held while its process starts, so that processes with other keys do not wait.
type Slot<T> = Arc<tokio::sync::Mutex<Option<Arc<T>>>>;

pub struct Slots<T>(Mutex<HashMap<Key, Slot<T>>>);

impl<T> Default for Slots<T> {
    fn default() -> Self {
        Self(Mutex::default())
    }
}

impl<T: Running> Slots<T> {
    /// The live process of `key`, or a new one. Among the keys that `counted` selects at most `limit` are kept;
    /// the one idle for longest makes room.
    pub async fn get(
        &self,
        key: Key,
        limit: usize,
        counted: impl Fn(&Key) -> bool,
        start: impl Future<Output = Result<Arc<T>>>,
    ) -> Result<Arc<T>> {
        let slot = self.slot(key, limit, counted)?;
        let mut slot = slot.lock().await;
        if let Some(process) = slot.as_ref().filter(|p| !p.closed()) {
            return Ok(process.clone());
        }
        let process = start.await?;
        *slot = Some(process.clone());
        Ok(process)
    }

    fn slot(&self, key: Key, limit: usize, counted: impl Fn(&Key) -> bool) -> Result<Slot<T>> {
        let mut slots = lock(&self.0);
        let live = |s: &Slot<T>| s.try_lock().map_or(true, |p| p.as_ref().is_some_and(|p| !p.closed()));
        slots.retain(|_, s| Arc::strong_count(s) > 1 || live(s));
        if !slots.contains_key(&key) && slots.keys().filter(|k| counted(k)).count() >= limit {
            let idle = slots.iter().filter(|(k, s)| counted(k) && Arc::strong_count(s) == 1).filter_map(|(k, s)| {
                let process = s.try_lock().ok()?;
                let process = process.as_ref().filter(|p| Arc::strong_count(p) == 1)?;
                Some((process.idle_since()?, k.clone()))
            });
            let (_, oldest) =
                idle.min_by_key(|i| i.0).ok_or_else(|| fail("Too many agents are working. Try again later."))?;
            if let Some(process) = slots.remove(&oldest).and_then(|s| s.try_lock().ok()?.take()) {
                process.stop();
            }
        }
        Ok(slots.entry(key).or_default().clone())
    }

    /// Stops every process, also one that is still starting.
    pub fn stop_all(&self) {
        let slots = std::mem::take(&mut *lock(&self.0));
        for slot in slots.into_values() {
            let stop = |process: Option<Arc<T>>| process.iter().for_each(|p| p.stop());
            if let Ok(mut process) = slot.try_lock() {
                stop(process.take());
                continue;
            }
            if let Ok(runtime) = tokio::runtime::Handle::try_current() {
                runtime.spawn(async move { stop(slot.lock().await.take()) });
            }
        }
    }

    #[cfg(test)]
    pub fn is_empty(&self) -> bool {
        lock(&self.0).is_empty()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicBool, Ordering};

    struct Fake {
        stopped: AtomicBool,
        since: Option<Instant>,
    }
    impl Running for Fake {
        fn closed(&self) -> bool {
            self.stopped.load(Ordering::SeqCst)
        }
        fn stop(&self) {
            self.stopped.store(true, Ordering::SeqCst);
        }
        fn idle_since(&self) -> Option<Instant> {
            self.since
        }
    }

    #[tokio::test]
    async fn the_longest_idle_process_makes_room() {
        let slots = Slots::default();
        let now = Instant::now();
        let get = |root: &str, since: Option<Instant>| {
            let start = async move { Ok(Arc::new(Fake { stopped: false.into(), since })) };
            slots.get(("fx", root.to_string()), 2, |_| true, start)
        };
        get("busy", None).await.unwrap();
        let second = Arc::downgrade(&get("old", Some(now)).await.unwrap());
        get("new", Some(now)).await.unwrap();
        assert!(second.upgrade().is_none());
        let kept = get("new", None).await.unwrap();
        assert!(kept.since.is_some(), "the same process");
        assert!(get("more", None).await.is_err(), "both are in use");
        slots.stop_all();
        assert!(kept.closed() && slots.is_empty());
    }
}
