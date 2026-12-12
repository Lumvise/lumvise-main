//! Process-local FIFO for derived search inputs. Bounds cover payloads and keys,
//! with an entry cap for small values. Callers authorize the source before lookup.

use std::{
    collections::{HashMap, VecDeque},
    sync::{Arc, Mutex},
};

pub(crate) struct SearchCache<T, const BYTES: usize>(Mutex<Entries<T>>);

struct Entries<T> {
    rows: HashMap<Arc<str>, (Arc<T>, usize)>,
    order: VecDeque<Arc<str>>,
    bytes: usize,
}

impl<T, const BYTES: usize> Default for SearchCache<T, BYTES> {
    fn default() -> Self {
        Self(Mutex::new(Entries {
            rows: HashMap::new(),
            order: VecDeque::new(),
            bytes: 0,
        }))
    }
}

impl<T, const BYTES: usize> SearchCache<T, BYTES> {
    pub(crate) fn get(&self, key: &str) -> Option<Arc<T>> {
        let entries = self.0.lock().ok()?;
        entries.rows.get(key).map(|(value, _)| Arc::clone(value))
    }

    pub(crate) fn insert(&self, key: &str, value: Arc<T>, heap_bytes: usize) {
        let Ok(mut entries) = self.0.lock() else {
            return;
        };
        let weight = heap_bytes + key.len() + size_of::<T>();
        if weight > BYTES && !entries.rows.contains_key(key) {
            return;
        }
        let key = Arc::<str>::from(key);
        if let Some((_, previous)) = entries.rows.insert(key.clone(), (value, weight)) {
            entries.bytes -= previous;
        } else {
            entries.order.push_back(key);
        }
        entries.bytes += weight;
        while entries.bytes > BYTES || entries.rows.len() > 20_000 {
            let oldest = entries.order.pop_front().expect("queued search record");
            entries.bytes -= entries
                .rows
                .remove(&oldest)
                .expect("stored search record")
                .1;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn replacement_and_eviction_keep_the_newest_values_within_budget() {
        let cache = SearchCache::<u8, 10>::default();
        cache.insert("a", Arc::new(1), 3);
        cache.insert("b", Arc::new(2), 3);
        cache.insert("b", Arc::new(3), 3);
        assert_eq!(cache.get("a").as_deref(), Some(&1));
        cache.insert("c", Arc::new(4), 3);
        cache.insert("too-large", Arc::new(5), 10);
        assert!(cache.get("a").is_none());
        assert_eq!(cache.get("b").as_deref(), Some(&3));
        assert_eq!(cache.get("c").as_deref(), Some(&4));
        assert!(cache.get("too-large").is_none());
    }
}
