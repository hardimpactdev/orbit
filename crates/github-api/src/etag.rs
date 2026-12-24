//! Bounded LRU cache of GitHub `ETag` responses for conditional `If-None-Match` reads.
//!
//! GitHub does not deduct conditional requests answered with `304 Not Modified` from the
//! installation's primary REST quota, so caching `ETag` values for idempotent `GET` endpoints
//! removes repeated quota burn without risking stale data.

use std::collections::{HashMap, VecDeque};
use std::sync::Arc;

use reqwest::header::HeaderMap;

/// Maximum number of cached conditional responses kept in memory.
pub(crate) const MAX_ENTRIES: usize = 512;

/// Maximum single response body size eligible for conditional `ETag` caching (512 KiB).
pub(crate) const MAX_BODY_BYTES: usize = 512 * 1024;

/// Maximum total cached body bytes across all entries (32 MiB).
pub(crate) const MAX_TOTAL_BYTES: usize = 32 * 1024 * 1024;

/// Cache identity separating authorization identity from quota identity so differently-scoped
/// tokens within the same installation never cross-share cached responses.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(crate) struct CacheKey {
    pub(crate) auth_key: String,
    pub(crate) url: String,
    pub(crate) accept: String,
}

#[derive(Debug, Clone)]
pub(crate) struct CachedEntry {
    pub(crate) etag: String,
    pub(crate) body: Arc<[u8]>,
    pub(crate) headers: HeaderMap,
}

#[derive(Debug, Default)]
pub(crate) struct EtagCache {
    entries: HashMap<CacheKey, CachedEntry>,
    order: VecDeque<CacheKey>,
    total_bytes: usize,
}

impl EtagCache {
    pub(crate) fn clear(&mut self) {
        self.entries.clear();
        self.order.clear();
        self.total_bytes = 0;
    }

    /// True LRU lookup: promotes `key` to most-recently-used and returns a cheap `Arc`-backed clone.
    pub(crate) fn get(&mut self, key: &CacheKey) -> Option<CachedEntry> {
        let entry = self.entries.get(key)?.clone();
        self.order.retain(|existing| existing != key);
        self.order.push_back(key.clone());
        Some(entry)
    }

    pub(crate) fn insert(&mut self, key: CacheKey, entry: CachedEntry) {
        let size = entry.body.len();
        if size > MAX_BODY_BYTES || entry.etag.is_empty() {
            return;
        }
        if let Some(prev) = self.entries.remove(&key) {
            self.total_bytes = self.total_bytes.saturating_sub(prev.body.len());
            self.order.retain(|existing| existing != &key);
        }
        while self.entries.len() >= MAX_ENTRIES
            || self.total_bytes.saturating_add(size) > MAX_TOTAL_BYTES
        {
            let Some(oldest) = self.order.pop_front() else {
                break;
            };
            if let Some(evicted) = self.entries.remove(&oldest) {
                self.total_bytes = self.total_bytes.saturating_sub(evicted.body.len());
            }
        }
        self.total_bytes = self.total_bytes.saturating_add(size);
        self.order.push_back(key.clone());
        self.entries.insert(key, entry);
    }

    #[cfg(test)]
    pub(crate) fn len(&self) -> usize {
        self.entries.len()
    }

    #[cfg(test)]
    pub(crate) fn total_bytes(&self) -> usize {
        self.total_bytes
    }
}
