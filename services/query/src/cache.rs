//! Result cache.
//!
//! Answers are cached by tenant, the exact request (after it was checked),
//! whether personal columns are masked for the caller, and the version of
//! the data the answer was read from. The data version is part of the key,
//! so an entry can never be stale: new data means a new version, and the old
//! entries are simply never asked for again and age out.
//!
//! The cache is per copy of the service and bounded by bytes. Old entries go
//! first (first in, first out), which is close enough to least recently used
//! for answers that are all equally cheap to rebuild. The time limit only
//! returns memory; it is not needed for correctness.

use std::collections::{HashMap, VecDeque};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use sha2::{Digest, Sha256};

/// A cache key: a SHA-256 over every part that changes the answer.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Key([u8; 32]);

impl Key {
    /// Builds a key from its parts. Each part is length-prefixed, so no two
    /// different lists of parts give the same bytes.
    pub fn new(parts: &[&[u8]]) -> Self {
        let mut h = Sha256::new();
        for p in parts {
            h.update((p.len() as u64).to_le_bytes());
            h.update(p);
        }
        Self(h.finalize().into())
    }
}

struct Entry<V> {
    value: V,
    bytes: usize,
    at: Instant,
}

struct Inner<V> {
    map: HashMap<Key, Entry<V>>,
    order: VecDeque<Key>,
    bytes: usize,
}

pub struct ResultCache<V> {
    inner: Mutex<Inner<V>>,
    max_bytes: usize,
    ttl: Duration,
}

impl<V: Clone> ResultCache<V> {
    /// A cache holding at most `max_bytes` of answers, each for at most
    /// `ttl`. A zero for either turns the cache off.
    pub fn new(max_bytes: usize, ttl: Duration) -> Self {
        Self {
            inner: Mutex::new(Inner {
                map: HashMap::new(),
                order: VecDeque::new(),
                bytes: 0,
            }),
            max_bytes,
            ttl,
        }
    }

    pub fn enabled(&self) -> bool {
        self.max_bytes > 0 && !self.ttl.is_zero()
    }

    pub fn get(&self, key: &Key) -> Option<V> {
        if !self.enabled() {
            return None;
        }
        let inner = self.inner.lock().ok()?;
        let hit = inner
            .map
            .get(key)
            .filter(|e| e.at.elapsed() < self.ttl)
            .map(|e| e.value.clone());
        metrics::counter!("cdq_query_cache_total", "result" => if hit.is_some() { "hit" } else { "miss" })
            .increment(1);
        hit
    }

    /// Stores an answer of about `bytes` bytes. An answer bigger than an
    /// eighth of the cache is not kept, so one large answer cannot empty it.
    pub fn put(&self, key: Key, value: V, bytes: usize) {
        if !self.enabled() || bytes > self.max_bytes / 8 {
            return;
        }
        let Ok(mut inner) = self.inner.lock() else {
            return;
        };
        if let Some(old) = inner.map.remove(&key) {
            inner.bytes -= old.bytes;
            inner.order.retain(|k| k != &key);
        }
        while inner.bytes + bytes > self.max_bytes {
            let Some(oldest) = inner.order.pop_front() else {
                break;
            };
            if let Some(e) = inner.map.remove(&oldest) {
                inner.bytes -= e.bytes;
            }
        }
        inner.bytes += bytes;
        inner.order.push_back(key);
        inner.map.insert(
            key,
            Entry {
                value,
                bytes,
                at: Instant::now(),
            },
        );
        metrics::gauge!("cdq_query_cache_bytes").set(inner.bytes as f64);
    }

    #[cfg(test)]
    pub(crate) fn len(&self) -> usize {
        self.inner.lock().unwrap().map.len()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keys_separate_their_parts() {
        assert_ne!(Key::new(&[b"ab", b"c"]), Key::new(&[b"a", b"bc"]));
        assert_eq!(Key::new(&[b"a", b"b"]), Key::new(&[b"a", b"b"]));
    }

    #[test]
    fn hits_misses_and_eviction() {
        let c = ResultCache::new(800, Duration::from_secs(60));
        let k = |i: u8| Key::new(&[&[i]]);
        assert!(c.get(&k(1)).is_none());
        c.put(k(1), 1u32, 100);
        assert_eq!(c.get(&k(1)), Some(1));
        for i in 2..=8 {
            c.put(k(i), u32::from(i), 100);
        }
        // 8 x 100 bytes fit; the ninth pushes out the first.
        assert_eq!(c.len(), 8);
        c.put(k(9), 9, 100);
        assert!(c.get(&k(1)).is_none());
        assert_eq!(c.get(&k(9)), Some(9));
        // Too big for the cache: not kept.
        c.put(k(10), 10, 101);
        assert!(c.get(&k(10)).is_none());
        // Replacing a key does not count it twice.
        c.put(k(9), 99, 100);
        assert_eq!(c.get(&k(9)), Some(99));
        assert_eq!(c.len(), 8);
    }

    #[test]
    fn expired_and_disabled() {
        let c = ResultCache::new(1000, Duration::from_millis(1));
        let k = Key::new(&[b"x"]);
        c.put(k, 1u8, 1);
        std::thread::sleep(Duration::from_millis(5));
        assert!(c.get(&k).is_none());
        let off = ResultCache::new(0, Duration::from_secs(1));
        off.put(k, 1u8, 1);
        assert!(off.get(&k).is_none());
    }
}
