use moka::sync::Cache;
use rosu_v2::model::beatmap::{BeatmapsetExtended, BeatmapsetSearchResult};
use std::sync::{Arc, Mutex};

use crate::keyed_lock::{KeyedLockGuard, KeyedLocks};
use std::time::Duration;

/// Caches beatmap metadata by beatmap ID to avoid repeated osu!api calls.
pub struct BeatmapCache {
    cache: Cache<u32, BeatmapCacheEntry>,
}

#[derive(Clone)]
pub struct BeatmapCacheEntry {
    pub map_id: u32,
    pub mapset_id: u32,
    pub checksum: String,
    pub version: String,
    pub stars: f32,
    pub seconds_total: u32,
    pub creator_id: u32,
}

impl Default for BeatmapCache {
    fn default() -> Self {
        Self::new()
    }
}

impl BeatmapCache {
    pub fn new() -> Self {
        let cache = Cache::builder()
            .max_capacity(2000)
            .time_to_live(Duration::from_secs(60 * 60))
            .build();
        Self { cache }
    }

    pub fn get(&self, beatmap_id: u32) -> Option<BeatmapCacheEntry> {
        self.cache.get(&beatmap_id)
    }

    pub fn put(&self, beatmap_id: u32, entry: BeatmapCacheEntry) {
        self.cache.insert(beatmap_id, entry);
    }
}

/// Caches full beatmapset metadata by mapset ID.
pub struct BeatmapsetCache {
    cache: Cache<u32, BeatmapsetExtended>,
}

impl Default for BeatmapsetCache {
    fn default() -> Self {
        Self::new()
    }
}

impl BeatmapsetCache {
    pub fn new() -> Self {
        let cache = Cache::builder()
            .max_capacity(2000)
            .time_to_live(Duration::from_secs(60 * 60))
            .build();
        Self { cache }
    }

    pub fn get(&self, mapset_id: u32) -> Option<BeatmapsetExtended> {
        self.cache.get(&mapset_id)
    }

    pub fn put(&self, mapset_id: u32, mapset: BeatmapsetExtended) {
        self.cache.insert(mapset_id, mapset);
    }
}

// ---------------------------------------------------------------------------
// Search chain cache — maps search params to a sequence of paginated pages.
// Uses rosu-v2's internal cursor handling via get_next().
// ---------------------------------------------------------------------------

/// A chain of search result pages for a single query.
/// Pages[0] = page 1, Pages[1] = page 2, etc.
/// Each entry is the result for that page (which also contains the cursor
/// for the NEXT page).
#[derive(Clone)]
pub struct SearchChain {
    pages: Vec<BeatmapsetSearchResult>,
}

impl SearchChain {
    pub fn new(first_page: BeatmapsetSearchResult) -> Self {
        Self {
            pages: vec![first_page],
        }
    }

    pub fn last(&self) -> &BeatmapsetSearchResult {
        self.pages.last().unwrap()
    }

    pub fn push(&mut self, page: BeatmapsetSearchResult) {
        self.pages.push(page);
    }

    pub fn get(&self, index: usize) -> Option<&BeatmapsetSearchResult> {
        self.pages.get(index)
    }

    pub fn has_more(&self) -> bool {
        self.last().has_more()
    }
}

/// Thread-safe search chain cache.
pub struct SearchChainCache {
    cache: Cache<String, Arc<Mutex<SearchChain>>>,
    key_locks: KeyedLocks<String>,
}

impl Default for SearchChainCache {
    fn default() -> Self {
        Self::new()
    }
}

impl SearchChainCache {
    pub fn new() -> Self {
        let cache = Cache::builder()
            .max_capacity(2000)
            .time_to_live(Duration::from_secs(60 * 60))
            .build();
        Self {
            cache,
            key_locks: KeyedLocks::new(),
        }
    }

    /// Acquire the per-search-key lock. Hold this across cache inspection and
    /// osu! API fetches so concurrent requests for the same search cannot
    /// duplicate pages in the chain.
    pub async fn lock_key(&self, key: &str) -> KeyedLockGuard<'_, String> {
        self.key_locks.lock(key.to_string()).await
    }

    /// Get a cached page by search key and page index.
    pub fn get_page(&self, key: &str, page: usize) -> Option<BeatmapsetSearchResult> {
        self.cache.get(key)?.lock().ok()?.get(page).cloned()
    }

    /// Put a new chain (first page) into the cache.
    pub fn put_chain(&self, key: String, chain: SearchChain) {
        self.cache.insert(key, Arc::new(Mutex::new(chain)));
    }

    /// Returns the chain's last page cursor so the caller can call get_next().
    pub fn get_chain_last(&self, key: &str) -> Option<BeatmapsetSearchResult> {
        let chain_arc = self.cache.get(key)?;
        let guard = chain_arc.lock().ok()?;
        Some(guard.last().clone())
    }

    /// Get the full chain (all pages) for a search key.
    pub fn get_full_chain(&self, key: &str) -> Vec<BeatmapsetSearchResult> {
        let Some(chain_arc) = self.cache.get(key) else {
            return vec![];
        };
        let Ok(guard) = chain_arc.lock() else {
            return vec![];
        };
        guard.pages.clone()
    }

    /// Add a page to the chain.
    pub fn push_page(&self, key: &str, page: BeatmapsetSearchResult) {
        if let Some(chain) = self.cache.get(key) {
            if let Ok(mut chain) = chain.lock() {
                chain.push(page);
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Cache key builders
// ---------------------------------------------------------------------------
//
// Keys are structured strings rather than hashes, so different searches can
// never collide. `org`, `beta`, and `from` are excluded because they do not
// change the osu! search result set (`org` only affects title rendering,
// `from` is handled by walking the cached chain). `lvge`/`lvle` are folded
// into `query` by `build_search_query`.

/// Build a cache key from the effective search query (word plus the
/// `star>`/`star<` filters derived from `lvge`/`lvle`) and mode.
pub fn list_search_key(query: &str, mode: crate::models::MalodyMode) -> String {
    format!("list:{}:{}", mode as i32, query)
}

pub fn promote_search_key(params: &crate::models::PromoteQueryParams) -> String {
    format!("promote:{}", params.mode as i32)
}

pub fn friend_search_key(_params: &crate::models::FriendQueryParams) -> String {
    "friend".to_string()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::models::{FriendQueryParams, MalodyMode, PromoteQueryParams};

    #[test]
    fn list_keys_distinguish_mode_and_query() {
        assert_ne!(
            list_search_key("a", MalodyMode::Key),
            list_search_key("a", MalodyMode::Taiko)
        );
        assert_ne!(
            list_search_key("a:b", MalodyMode::Key),
            list_search_key("a", MalodyMode::Key)
        );
        assert_eq!(
            list_search_key("same", MalodyMode::Catch),
            list_search_key("same", MalodyMode::Catch)
        );
    }

    #[test]
    fn promote_and_friend_keys_are_stable() {
        let p = PromoteQueryParams {
            mode: MalodyMode::Catch,
            ..Default::default()
        };
        assert_eq!(promote_search_key(&p), "promote:3");
        assert_ne!(
            promote_search_key(&p),
            promote_search_key(&PromoteQueryParams::default())
        );
        assert_eq!(friend_search_key(&FriendQueryParams::default()), "friend");
    }
}
