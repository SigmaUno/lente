use std::{collections::BTreeMap, sync::Arc};

use k8s_openapi::{api::core::v1::Event, jiff::Timestamp};
use kube::{
    Client, Config,
    api::{Request, Resource, WatchEvent, WatchParams},
};
use thiserror::Error;
use tokio::{sync::watch, time::Instant};

use crate::{
    resources::{
        EventSummary, MAX_EVENT_ITEMS, MAX_ITEMS, MAX_RESPONSE_BYTES, ResourceListError, client,
        dns_subdomain, event_summary, event_watch_seed, sort_event_summaries, valid_resource_uid,
        validate_namespace,
    },
    watch_stream::{
        self, MAX_BACKOFF, MIN_BACKOFF, OPEN_TIMEOUT, TransportError, WATCH_SECONDS,
        checked_version,
    },
};

#[derive(Clone, Default)]
pub struct EventWatchState {
    pub rows: Option<Arc<[EventSummary]>>,
    pub live: bool,
    pub stale: Option<String>,
    pub stale_revision: u64,
}

#[derive(Debug, Error)]
pub enum EventWatchError {
    #[error(transparent)]
    List(#[from] ResourceListError),
    #[error("The Events watch disconnected.")]
    Disconnected,
    #[error("The Events watch timed out.")]
    Timeout,
    #[error("The Events watch needs a fresh snapshot.")]
    Expired,
    #[error("The Kubernetes API returned an invalid Events watch update.")]
    InvalidUpdate,
    #[error("The Events watch exceeded the browser's limits.")]
    Limit,
    #[error("Permission denied for the Events watch.")]
    Forbidden,
    #[error("The Kubernetes API returned HTTP {0} for the Events watch.")]
    Api(u16),
}

impl From<TransportError> for EventWatchError {
    fn from(error: TransportError) -> Self {
        match error {
            TransportError::Disconnected => Self::Disconnected,
            TransportError::Timeout => Self::Timeout,
            TransportError::FrameTooLarge => Self::Limit,
            TransportError::Credentials => Self::List(ResourceListError::Credentials),
            TransportError::CredentialRefresh(error) => {
                Self::List(ResourceListError::CredentialRefresh(error))
            }
        }
    }
}

/// Watch exactly the requested scope. Closing all receivers cancels the seed or watch.
pub async fn watch_events(
    config: Config,
    all_namespaces: bool,
    updates: watch::Sender<EventWatchState>,
) -> Result<(), EventWatchError> {
    watch_with_client(&client(config)?, all_namespaces, updates).await
}

pub(crate) async fn watch_with_client(
    client: &Client,
    all_namespaces: bool,
    updates: watch::Sender<EventWatchState>,
) -> Result<(), EventWatchError> {
    let namespace = (!all_namespaces).then(|| client.default_namespace());
    if let Some(namespace) = namespace {
        validate_namespace(namespace)?;
    }
    tokio::select! {
        biased;
        () = updates.closed() => Ok(()),
        result = run(client, namespace, &updates) => {
            if let Err(error) = &result {
                mark_stale(&updates, error);
            }
            result
        },
    }
}

struct Entry {
    uid: String,
    row: (Option<Timestamp>, EventSummary),
    bytes: usize,
}

#[derive(Default)]
struct Cache {
    entries: BTreeMap<(String, String), Entry>,
    bytes: usize,
}

impl Cache {
    fn publish(&self, updates: &watch::Sender<EventWatchState>) {
        let rows = sort_event_summaries(
            self.entries
                .values()
                .map(|entry| entry.row.clone())
                .collect(),
        );
        updates.send_modify(|state| state.rows = Some(rows.into()));
    }

    fn apply(
        &mut self,
        mut event: Event,
        change: Change,
        namespace: Option<&str>,
    ) -> Result<bool, EventWatchError> {
        let name = event
            .metadata
            .name
            .as_deref()
            .filter(|name| dns_subdomain(name))
            .ok_or(EventWatchError::InvalidUpdate)?;
        let ns = event
            .metadata
            .namespace
            .as_deref()
            .filter(|ns| validate_namespace(ns).is_ok())
            .filter(|ns| namespace.is_none_or(|scope| scope == *ns))
            .ok_or(EventWatchError::InvalidUpdate)?;
        let key = (ns.to_owned(), name.to_owned());
        let uid = event
            .metadata
            .uid
            .take()
            .filter(|uid| valid_resource_uid(uid))
            .ok_or(EventWatchError::InvalidUpdate)?;
        let old = self.entries.get(&key);
        let same = old.is_some_and(|entry| entry.uid == uid);
        if matches!(change, Change::Delete) {
            if same && let Some(entry) = self.entries.remove(&key) {
                self.bytes -= entry.bytes;
                return Ok(true);
            }
            return Ok(false);
        }
        if matches!(change, Change::Modify) && !same {
            return Err(EventWatchError::Expired);
        }
        if matches!(change, Change::Seed) && old.is_some() {
            return Err(EventWatchError::InvalidUpdate);
        }
        let row = event_summary(event);
        if same && old.is_some_and(|entry| entry.row == row) {
            return Ok(false);
        }
        let summary = &row.1;
        let bytes = uid.len()
            + key.0.len()
            + key.1.len()
            + [
                &summary.name,
                &summary.namespace,
                &summary.reason,
                &summary.event_type,
                &summary.object_name,
                &summary.object_kind,
                &summary.message,
                &summary.time,
            ]
            .into_iter()
            .map(String::len)
            .sum::<usize>();
        let total = self.bytes - old.map_or(0, |entry| entry.bytes) + bytes;
        let cap = if namespace.is_some() {
            MAX_ITEMS as usize
        } else {
            MAX_EVENT_ITEMS
        };
        if total > MAX_RESPONSE_BYTES || (old.is_none() && self.entries.len() >= cap) {
            return Err(EventWatchError::Limit);
        }
        self.bytes = total;
        self.entries.insert(key, Entry { uid, row, bytes });
        Ok(true)
    }
}

enum Change {
    Seed,
    Add,
    Modify,
    Delete,
}

async fn run(
    client: &Client,
    namespace: Option<&str>,
    updates: &watch::Sender<EventWatchState>,
) -> Result<(), EventWatchError> {
    let collection = Request::new(Event::url_path(&(), namespace));
    let mut cache = Cache::default();
    let mut version = None;
    let mut backoff = MIN_BACKOFF;
    let mut short_failures = 0;
    loop {
        let mut opened_at = None;
        let result = async {
            if version.is_none() {
                let (events, rv) = event_watch_seed(client, namespace).await?;
                let mut seed = Cache::default();
                for event in events {
                    seed.apply(event, Change::Seed, namespace)?;
                }
                cache = seed;
                version = Some(rv);
                cache.publish(updates);
            }
            let request = collection
                .watch(
                    &WatchParams::default().timeout(WATCH_SECONDS),
                    version.as_deref().ok_or(EventWatchError::InvalidUpdate)?,
                )
                .map_err(|_| EventWatchError::InvalidUpdate)?;
            let response = watch_stream::open(client, request).await?;
            if response.status() != http::StatusCode::OK {
                return Err(status_error(response.status().as_u16()));
            }
            opened_at = Some(Instant::now());
            updates.send_modify(|state| {
                state.live = true;
                state.stale = None;
            });
            watch_stream::read_events(response.into_body(), |line| {
                apply_update(line, namespace, &mut cache, &mut version, updates)
            })
            .await
        }
        .await;
        let error = result.err().unwrap_or(EventWatchError::Disconnected);
        if !matches!(
            error,
            EventWatchError::Disconnected
                | EventWatchError::Timeout
                | EventWatchError::Expired
                | EventWatchError::Api(408 | 429 | 500 | 502..=599)
                | EventWatchError::List(
                    ResourceListError::SnapshotExpired(_)
                        | ResourceListError::Connection
                        | ResourceListError::Timeout(_)
                        | ResourceListError::RateLimited
                )
        ) {
            return Err(error);
        }
        if matches!(error, EventWatchError::Expired) {
            version = None;
        }
        if opened_at.is_some_and(|opened| opened.elapsed() >= OPEN_TIMEOUT) {
            short_failures = 0;
            backoff = MIN_BACKOFF;
        } else {
            short_failures += 1;
            if short_failures >= 4 {
                return Err(error);
            }
        }
        mark_stale(updates, &error);
        tokio::time::sleep(backoff).await;
        backoff = (backoff * 2).min(MAX_BACKOFF);
    }
}

fn mark_stale(updates: &watch::Sender<EventWatchState>, error: &EventWatchError) {
    updates.send_modify(|state| {
        state.live = false;
        state.stale = Some(error.to_string());
        state.stale_revision = state.stale_revision.wrapping_add(1);
    });
}

fn apply_update(
    line: &[u8],
    namespace: Option<&str>,
    cache: &mut Cache,
    version: &mut Option<String>,
    updates: &watch::Sender<EventWatchState>,
) -> Result<(), EventWatchError> {
    let (mut event, change) = match serde_json::from_slice::<WatchEvent<Event>>(line)
        .map_err(|_| EventWatchError::InvalidUpdate)?
    {
        WatchEvent::Added(event) => (event, Change::Add),
        WatchEvent::Modified(event) => (event, Change::Modify),
        WatchEvent::Deleted(event) => (event, Change::Delete),
        WatchEvent::Bookmark(bookmark) => {
            if bookmark.types.kind != "Event" || bookmark.types.api_version != "v1" {
                return Err(EventWatchError::InvalidUpdate);
            }
            *version = Some(
                checked_version(Some(bookmark.metadata.resource_version))
                    .ok_or(EventWatchError::InvalidUpdate)?,
            );
            return Ok(());
        }
        WatchEvent::Error(status)
            if status.code == 0 && matches!(status.reason.as_str(), "Expired" | "Gone") =>
        {
            return Err(EventWatchError::Expired);
        }
        WatchEvent::Error(status) => return Err(status_error(status.code)),
    };
    let rv = checked_version(event.metadata.resource_version.take())
        .ok_or(EventWatchError::InvalidUpdate)?;
    let changed = cache.apply(event, change, namespace)?;
    *version = Some(rv);
    if changed {
        cache.publish(updates);
    }
    Ok(())
}

fn status_error(code: u16) -> EventWatchError {
    match code {
        403 => EventWatchError::Forbidden,
        410 => EventWatchError::Expired,
        0 => EventWatchError::InvalidUpdate,
        code => EventWatchError::Api(code),
    }
}

#[cfg(test)]
mod tests;
