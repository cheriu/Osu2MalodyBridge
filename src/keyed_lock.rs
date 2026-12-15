use std::collections::HashMap;
use std::hash::Hash;
use std::sync::{Arc, Mutex};

use tokio::sync::{Mutex as AsyncMutex, OwnedMutexGuard};

/// Per-key async mutexes. Entries are removed when the last holder/waiters
/// for a key are gone, so the map does not grow with historical keys.
pub struct KeyedLocks<K> {
    map: Mutex<HashMap<K, Arc<AsyncMutex<()>>>>,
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

    pub async fn lock(&self, key: K) -> KeyedLockGuard<'_, K> {
        let mutex = {
            let mut map = self.map.lock().unwrap_or_else(|e| e.into_inner());
            map.get(&key).cloned().unwrap_or_else(|| {
                let mutex = Arc::new(AsyncMutex::new(()));
                map.insert(key.clone(), mutex.clone());
                mutex
            })
        };
        let guard = mutex.clone().lock_owned().await;
        KeyedLockGuard {
            locks: self,
            key,
            mutex,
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

pub struct KeyedLockGuard<'a, K>
where
    K: Clone + Eq + Hash,
{
    locks: &'a KeyedLocks<K>,
    key: K,
    mutex: Arc<AsyncMutex<()>>,
    guard: Option<OwnedMutexGuard<()>>,
}

impl<K> Drop for KeyedLockGuard<'_, K>
where
    K: Clone + Eq + Hash,
{
    fn drop(&mut self) {
        // Release the async mutex first, then drop any map entry that has no
        // other waiters/holders. Check under the map lock so a concurrent
        // lock() cannot clone the entry between the count check and removal.
        self.guard.take();
        let mut map = self.locks.map.lock().unwrap_or_else(|e| e.into_inner());
        if Arc::strong_count(&self.mutex) == 2
            && map
                .get(&self.key)
                .is_some_and(|existing| Arc::ptr_eq(existing, &self.mutex))
        {
            map.remove(&self.key);
        }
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
