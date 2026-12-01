//! Context- and scope-keyed shared watch cache.
//!
//! Multiple subscribers requesting the same `(context, namespace, resource)`
//! share one upstream Kubernetes watch task via cloned `tokio::sync::watch`
//! receivers. Dropping the last subscriber or calling `clear_context` /
//! `clear_all` cancels the shared task immediately and prevents stale
//! cross-context publications.

use std::{
    any::Any,
    collections::HashMap,
    future::Future,
    sync::{Arc, Mutex, Weak},
};

use tokio::sync::watch;

use crate::resource_watch::ResourceWatchState;

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum WatchedResource {
    Deployments,
    Services,
    Namespaces,
    Nodes,
    Secrets,
    Helm,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct WatchScopeKey {
    pub context: String,
    pub namespace: Option<String>,
    pub resource: WatchedResource,
}

impl WatchScopeKey {
    pub fn namespaced(
        context: impl Into<String>,
        namespace: impl Into<String>,
        resource: WatchedResource,
    ) -> Self {
        Self {
            context: context.into(),
            namespace: Some(namespace.into()),
            resource,
        }
    }

    pub fn cluster(context: impl Into<String>, resource: WatchedResource) -> Self {
        Self {
            context: context.into(),
            namespace: None,
            resource,
        }
    }

    pub fn all_namespaces(context: impl Into<String>, resource: WatchedResource) -> Self {
        Self {
            context: context.into(),
            namespace: Some("*".into()),
            resource,
        }
    }
}

struct SharedEntry {
    task: tokio::task::JoinHandle<()>,
    receiver: Box<dyn Any + Send + Sync>,
    cache: Weak<Mutex<HashMap<WatchScopeKey, Weak<SharedEntry>>>>,
    key: WatchScopeKey,
}

impl Drop for SharedEntry {
    fn drop(&mut self) {
        self.task.abort();
        if let Some(map) = self.cache.upgrade()
            && let Ok(mut guard) = map.lock()
            && guard
                .get(&self.key)
                .is_some_and(|weak| weak.strong_count() == 0)
        {
            guard.remove(&self.key);
        }
    }
}

/// Active subscription to a shared cached resource watch.
///
/// Cloning keeps the shared upstream watch alive; dropping the last
/// subscription for a key cancels the background watch task immediately.
pub struct WatchSubscription<T: Send + Sync + 'static> {
    _entry: Arc<SharedEntry>,
    receiver: watch::Receiver<ResourceWatchState<T>>,
}

impl<T: Send + Sync + 'static> Clone for WatchSubscription<T> {
    fn clone(&self) -> Self {
        Self {
            _entry: Arc::clone(&self._entry),
            receiver: self.receiver.clone(),
        }
    }
}

impl<T: Send + Sync + 'static> WatchSubscription<T> {
    pub fn receiver(&mut self) -> &mut watch::Receiver<ResourceWatchState<T>> {
        &mut self.receiver
    }

    pub fn latest(&self) -> ResourceWatchState<T>
    where
        T: Clone,
    {
        self.receiver.borrow().clone()
    }
}

#[derive(Clone, Default)]
pub struct WatchCache {
    entries: Arc<Mutex<HashMap<WatchScopeKey, Weak<SharedEntry>>>>,
}

impl WatchCache {
    pub fn new() -> Self {
        Self::default()
    }

    /// Subscribe to a shared watch for `key`, spawning `runner` only if no
    /// active non-failed stream currently exists for that exact scope key.
    pub fn subscribe<T, Fut>(
        &self,
        key: WatchScopeKey,
        runner: impl FnOnce(watch::Sender<ResourceWatchState<T>>) -> Fut,
    ) -> WatchSubscription<T>
    where
        T: Clone + Send + Sync + 'static,
        Fut: Future<Output = ()> + Send + 'static,
    {
        let mut guard = self.entries.lock().expect("watch cache lock");
        if let Some(existing) = guard.get(&key).and_then(Weak::upgrade)
            && let Some(receiver) = existing
                .receiver
                .downcast_ref::<watch::Receiver<ResourceWatchState<T>>>()
                .filter(|rx| !rx.borrow().status.is_failed())
                .cloned()
        {
            return WatchSubscription {
                _entry: existing,
                receiver,
            };
        }

        let (tx, rx) = watch::channel(ResourceWatchState::<T>::default());
        let task = tokio::spawn(runner(tx));
        let entry = Arc::new(SharedEntry {
            task,
            receiver: Box::new(rx.clone()),
            cache: Arc::downgrade(&self.entries),
            key: key.clone(),
        });
        guard.insert(key, Arc::downgrade(&entry));

        WatchSubscription {
            _entry: entry,
            receiver: rx,
        }
    }

    /// Evict a specific key so the next subscriber starts a fresh watch.
    pub fn invalidate(&self, key: &WatchScopeKey) {
        let mut guard = self.entries.lock().expect("watch cache lock");
        if let Some(entry) = guard.remove(key).and_then(|weak| weak.upgrade()) {
            entry.task.abort();
        }
    }

    /// Cancel and evict all active watches belonging to `context`.
    pub fn clear_context(&self, context: &str) {
        let mut guard = self.entries.lock().expect("watch cache lock");
        let matching: Vec<_> = guard
            .keys()
            .filter(|key| key.context == context)
            .cloned()
            .collect();
        for key in matching {
            if let Some(entry) = guard.remove(&key).and_then(|weak| weak.upgrade()) {
                entry.task.abort();
            }
        }
    }

    /// Cancel and evict every active watch in the cache.
    pub fn clear_all(&self) {
        let mut guard = self.entries.lock().expect("watch cache lock");
        for (_, weak) in guard.drain() {
            if let Some(entry) = weak.upgrade() {
                entry.task.abort();
            }
        }
    }

    pub fn active_count(&self) -> usize {
        let guard = self.entries.lock().expect("watch cache lock");
        guard
            .values()
            .filter(|weak| weak.strong_count() > 0)
            .count()
    }
}

#[cfg(test)]
mod tests {
    use std::{
        sync::atomic::{AtomicUsize, Ordering},
        time::Duration,
    };

    use super::*;
    use crate::resource_watch::ResourceWatchStatus;

    #[tokio::test]
    async fn shares_one_stream_across_subscribers_and_tears_down_on_last_drop() {
        let cache = WatchCache::new();
        let starts = Arc::new(AtomicUsize::new(0));
        let key = WatchScopeKey::namespaced("prod", "team", WatchedResource::Deployments);

        let starts_1 = Arc::clone(&starts);
        let mut sub_a = cache.subscribe::<String, _>(key.clone(), move |tx| async move {
            starts_1.fetch_add(1, Ordering::SeqCst);
            tx.send_modify(|state| {
                state.items = Some(vec!["api".to_owned()].into());
                state.status = ResourceWatchStatus::Live;
            });
            tx.closed().await;
        });

        let starts_2 = Arc::clone(&starts);
        let mut sub_b = cache.subscribe::<String, _>(key.clone(), move |tx| async move {
            starts_2.fetch_add(1, Ordering::SeqCst);
            tx.closed().await;
        });

        tokio::time::timeout(Duration::from_secs(2), async {
            while sub_a.latest().items.is_none() {
                sub_a.receiver().changed().await.unwrap();
            }
            while sub_b.latest().items.is_none() {
                sub_b.receiver().changed().await.unwrap();
            }
        })
        .await
        .unwrap();

        assert_eq!(starts.load(Ordering::SeqCst), 1);
        assert_eq!(cache.active_count(), 1);
        assert_eq!(sub_b.latest().items.unwrap().as_ref(), ["api"]);

        // Dropping one subscriber keeps the shared stream alive
        drop(sub_a);
        assert_eq!(cache.active_count(), 1);

        // Dropping the final subscriber cancels and evicts the stream
        drop(sub_b);
        assert_eq!(cache.active_count(), 0);
    }

    #[tokio::test]
    async fn isolates_contexts_and_cancels_prior_context_on_clear() {
        let cache = WatchCache::new();
        let key_a = WatchScopeKey::namespaced("ctx-a", "default", WatchedResource::Services);
        let key_b = WatchScopeKey::namespaced("ctx-b", "default", WatchedResource::Services);

        let sub_a = cache.subscribe::<String, _>(key_a, |tx| async move {
            tx.send_modify(|state| {
                state.items = Some(vec!["svc-a".to_owned()].into());
                state.status = ResourceWatchStatus::Live;
            });
            std::future::pending::<()>().await;
        });
        let sub_b = cache.subscribe::<String, _>(key_b, |tx| async move {
            tx.send_modify(|state| {
                state.items = Some(vec!["svc-b".to_owned()].into());
                state.status = ResourceWatchStatus::Live;
            });
            std::future::pending::<()>().await;
        });

        assert_eq!(cache.active_count(), 2);
        cache.clear_context("ctx-a");
        assert_eq!(cache.active_count(), 1);
        drop(sub_a);
        drop(sub_b);
        assert_eq!(cache.active_count(), 0);
    }
}
