//! Bounded LRU cache of GitHub `ETag` responses for conditional `If-None-Match` reads.
//!
//! GitHub does not deduct conditional requests answered with `304 Not Modified` from the
//! installation's primary REST quota, so caching `ETag` values for idempotent `GET` endpoints
//! removes repeated quota burn without risking stale data.

use std::collections::{HashMap, VecDeque};

use reqwest::header::HeaderMap;

/// Maximum number of cached conditional responses kept in memory.
pub(crate) const MAX_ENTRIES: usize = 512;

/// Maximum response body size eligible for conditional `ETag` caching (512 KiB).
pub(crate) const MAX_BODY_BYTES: usize = 512 * 1024;

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(crate) struct CacheKey {
    pub(crate) scope: String,
    pub(crate) url: String,
    pub(crate) accept: String,
}

#[derive(Debug, Clone)]
pub(crate) struct CachedEntry {
    pub(crate) etag: String,
    pub(crate) body: Vec<u8>,
    pub(crate) headers: HeaderMap,
}

#[derive(Debug, Default)]
pub(crate) struct EtagCache {
    entries: HashMap<CacheKey, CachedEntry>,
    order: VecDeque<CacheKey>,
}

impl EtagCache {
    pub(crate) fn clear(&mut self) {
        self.entries.clear();
        self.order.clear();
    }

    pub(crate) fn get(&self, key: &CacheKey) -> Option<&CachedEntry> {
        self.entries.get(key)
    }

    pub(crate) fn insert(&mut self, key: CacheKey, entry: CachedEntry) {
        if entry.body.len() > MAX_BODY_BYTES || entry.etag.is_empty() {
            return;
        }
        if self.entries.contains_key(&key) {
            self.order.retain(|existing| existing != &key);
        } else {
            while self.entries.len() >= MAX_ENTRIES {
                let Some(oldest) = self.order.pop_front() else {
                    break;
                };
                self.entries.remove(&oldest);
            }
        }
        self.order.push_back(key.clone());
        self.entries.insert(key, entry);
    }

    #[cfg(test)]
    pub(crate) fn len(&self) -> usize {
        self.entries.len()
    }
}
