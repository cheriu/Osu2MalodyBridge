use std::collections::HashMap;
use std::hash::Hash;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use tokio::sync::{Mutex as AsyncMutex, OwnedMutexGuard};

struct LockEntry {
    mutex: Arc<AsyncMutex<()>>,
    users: AtomicUsize,
}

/// Per-key async mutexes. Entries are reference-counted for both holders and
/// waiters, so a waiter future cancelled while waiting still releases and
/// cleans up its map entry.
pub struct KeyedLocks<K> {
    map: Mutex<HashMap<K, Arc<LockEntry>>>,
}

impl<K> KeyedLocks<K>
where
    K: Clone + Eq + Hash,
{
    pub fn new() -> Self {
        Self {
            map: Mutex::new(HashMap::new()),
        }
    }

    fn acquire_entry(&self, key: &K) -> Arc<LockEntry> {
        let mut map = self.map.lock().unwrap_or_else(|e| e.into_inner());
        let entry = map.get(key).cloned().unwrap_or_else(|| {
            let entry = Arc::new(LockEntry {
                mutex: Arc::new(AsyncMutex::new(())),
                users: AtomicUsize::new(0),
            });
            map.insert(key.clone(), entry.clone());
            entry
        });
        entry.users.fetch_add(1, Ordering::AcqRel);
        entry
    }

    fn release_entry(&self, key: &K, entry: &Arc<LockEntry>) {
        let mut map = self.map.lock().unwrap_or_else(|e| e.into_inner());
        if entry.users.fetch_sub(1, Ordering::AcqRel) == 1
            && map
                .get(key)
                .is_some_and(|existing| Arc::ptr_eq(existing, entry))
        {
            map.remove(key);
        }
    }

    pub async fn lock(&self, key: K) -> KeyedLockGuard<'_, K> {
        let entry = self.acquire_entry(&key);
        let mut pending = PendingWait {
            locks: self,
            key: key.clone(),
            entry: Some(entry),
        };
        let mutex = pending.entry.as_ref().expect("entry present").mutex.clone();
        let guard = mutex.lock_owned().await;
        let entry = pending.entry.take().expect("entry present");
        KeyedLockGuard {
            locks: self,
            key,
            entry,
            guard: Some(guard),
        }
    }
}

impl<K> Default for KeyedLocks<K>
where
    K: Clone + Eq + Hash,
{
    fn default() -> Self {
        Self::new()
    }
}

struct PendingWait<'a, K>
where
    K: Clone + Eq + Hash,
{
    locks: &'a KeyedLocks<K>,
    key: K,
    entry: Option<Arc<LockEntry>>,
}

impl<K> Drop for PendingWait<'_, K>
where
    K: Clone + Eq + Hash,
{
    fn drop(&mut self) {
        if let Some(entry) = self.entry.take() {
            self.locks.release_entry(&self.key, &entry);
        }
    }
}

pub struct KeyedLockGuard<'a, K>
where
    K: Clone + Eq + Hash,
{
    locks: &'a KeyedLocks<K>,
    key: K,
    entry: Arc<LockEntry>,
    guard: Option<OwnedMutexGuard<()>>,
}

impl<K> Drop for KeyedLockGuard<'_, K>
where
    K: Clone + Eq + Hash,
{
    fn drop(&mut self) {
        // Release the async mutex first, then drop the map entry when no
        // other holder/waiters remain.
        self.guard.take();
        self.locks.release_entry(&self.key, &self.entry);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[tokio::test]
    async fn serializes_same_key_and_cleans_up() {
        let locks = Arc::new(KeyedLocks::<String>::new());
        let active = Arc::new(AtomicUsize::new(0));
        let max_active = Arc::new(AtomicUsize::new(0));

        let mut tasks = Vec::new();
        for _ in 0..4 {
            let locks = locks.clone();
            let active = active.clone();
            let max_active = max_active.clone();
            tasks.push(tokio::spawn(async move {
                let _guard = locks.lock("same".to_string()).await;
                let now = active.fetch_add(1, Ordering::SeqCst) + 1;
                max_active.fetch_max(now, Ordering::SeqCst);
                tokio::task::yield_now().await;
                active.fetch_sub(1, Ordering::SeqCst);
            }));
        }
        for task in tasks {
            task.await.unwrap();
        }

        assert_eq!(max_active.load(Ordering::SeqCst), 1);
        assert!(locks.map.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn different_keys_run_concurrently() {
        let locks = Arc::new(KeyedLocks::<String>::new());
        let guard_a = locks.lock("a".to_string()).await;
        let guard_b = locks.lock("b".to_string()).await;
        drop(guard_a);
        drop(guard_b);
        assert!(locks.map.lock().unwrap().is_empty());
    }
}
