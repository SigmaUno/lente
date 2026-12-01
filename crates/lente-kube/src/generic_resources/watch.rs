use std::{
    collections::{BTreeMap, HashMap},
    sync::Arc,
};

use k8s_openapi::serde::Deserialize;
use kube::{
    Client, Config,
    api::{Request, WatchParams},
    discovery::{Scope, verbs},
};
use serde_json::Value;
use thiserror::Error;
use tokio::{sync::watch, time::Instant};

use crate::{
    discovery::DiscoveredResource,
    kubeconfig::ExecTrustError,
    resources::{ResourceListError, client},
    watch_stream::{self, MAX_BACKOFF, MIN_BACKOFF, OPEN_TIMEOUT, TransportError, WATCH_SECONDS},
};

use super::{
    GenericObjectSummary, GenericResourceError, ListSnapshot, MAX_METADATA_BYTES, MAX_TOTAL_ITEMS,
    ObjectDisplayMeta, ObjectIdentity, collection_scoped, extract_display_meta, list_snapshot,
    object_display_key, summarize_scoped,
};

#[derive(Debug, Clone, Default)]
pub struct ObjectWatchState {
    pub objects: Option<Arc<[GenericObjectSummary]>>,
    pub display: Arc<HashMap<String, ObjectDisplayMeta>>,
    pub status: ObjectWatchStatus,
}

#[derive(Debug, Clone, Default)]
pub enum ObjectWatchStatus {
    #[default]
    Loading,
    Live,
    Stale(Arc<ObjectWatchError>),
    Failed(Arc<ObjectWatchError>),
}

#[derive(Debug, Error)]
pub enum ObjectWatchError {
    #[error(transparent)]
    Snapshot(#[from] GenericResourceError),
    #[error("The Kubernetes API disconnected the resource watch.")]
    Disconnected,
    #[error("The resource watch timed out.")]
    Timeout,
    #[error("The resource watch needs a new snapshot.")]
    Expired,
    #[error("The Kubernetes API returned an invalid resource watch response.")]
    InvalidResponse,
    #[error("A watch frame or event exceeded its size limit.")]
    FrameTooLarge,
    #[error("The resource watch exceeded the browser's snapshot limits.")]
    SnapshotTooLarge,
    #[error("Permission denied. The selected credentials need permission to watch this resource.")]
    Forbidden,
    #[error("The Kubernetes API rejected the credentials. Refresh them and retry.")]
    Unauthorized,
    #[error("The Kubernetes API returned HTTP {0} for the resource watch.")]
    Api(u16),
    #[error("Could not load the configured Kubernetes credentials. Check the selected context.")]
    Credentials,
    #[error("Could not refresh Kubernetes credentials. {0}")]
    CredentialRefresh(ExecTrustError),
}

impl From<TransportError> for ObjectWatchError {
    fn from(error: TransportError) -> Self {
        match error {
            TransportError::Disconnected => Self::Disconnected,
            TransportError::Timeout => Self::Timeout,
            TransportError::FrameTooLarge => Self::FrameTooLarge,
            TransportError::Credentials => Self::Credentials,
            TransportError::CredentialRefresh(error) => Self::CredentialRefresh(error),
        }
    }
}

impl ObjectWatchError {
    fn retryable(&self) -> bool {
        matches!(
            self,
            Self::Disconnected
                | Self::Timeout
                | Self::Expired
                | Self::Api(408 | 429 | 500..=599)
                | Self::Snapshot(GenericResourceError::ListExpired)
                | Self::Snapshot(GenericResourceError::Request(
                    ResourceListError::Connection
                        | ResourceListError::Timeout(_)
                        | ResourceListError::RateLimited
                        | ResourceListError::Api {
                            status: 408 | 429 | 500..=599,
                            ..
                        }
                ))
        )
    }
}

/// Watch one descriptor returned by discovery for the selected kubeconfig scope.
/// Use a fresh channel per selection. Dropping all receivers stops the watch.
/// States contain complete metadata snapshots. A terminal watch error retains the last
/// snapshot, so callers can fall back to listing objects when watch permission is denied.
pub async fn watch_objects(
    config: Config,
    resource: &DiscoveredResource,
    updates: watch::Sender<ObjectWatchState>,
) -> Result<(), Arc<ObjectWatchError>> {
    match client(config) {
        Ok(client) => watch_with_client(&client, resource, updates).await,
        Err(error) => Err(fail(&updates, GenericResourceError::from(error).into())),
    }
}

pub async fn watch_objects_all_namespaces(
    config: Config,
    resource: &DiscoveredResource,
    updates: watch::Sender<ObjectWatchState>,
) -> Result<(), Arc<ObjectWatchError>> {
    match client(config) {
        Ok(client) => watch_all_namespaces_with_client(&client, resource, updates).await,
        Err(error) => Err(fail(&updates, GenericResourceError::from(error).into())),
    }
}

fn fail(
    updates: &watch::Sender<ObjectWatchState>,
    error: ObjectWatchError,
) -> Arc<ObjectWatchError> {
    let error = Arc::new(error);
    updates.send_modify(|state| state.status = ObjectWatchStatus::Failed(error.clone()));
    error
}

pub(crate) async fn watch_with_client(
    client: &Client,
    resource: &DiscoveredResource,
    updates: watch::Sender<ObjectWatchState>,
) -> Result<(), Arc<ObjectWatchError>> {
    watch_scoped_with_client(client, resource, false, updates).await
}

pub(crate) async fn watch_all_namespaces_with_client(
    client: &Client,
    resource: &DiscoveredResource,
    updates: watch::Sender<ObjectWatchState>,
) -> Result<(), Arc<ObjectWatchError>> {
    watch_scoped_with_client(client, resource, true, updates).await
}

async fn watch_scoped_with_client(
    client: &Client,
    resource: &DiscoveredResource,
    all_namespaces: bool,
    updates: watch::Sender<ObjectWatchState>,
) -> Result<(), Arc<ObjectWatchError>> {
    tokio::select! {
        biased;
        () = updates.closed() => Ok(()),
        result = run(client, resource, all_namespaces, &updates) => {
            result.map_err(|error| fail(&updates, error))
        }
    }
}

#[derive(Default)]
struct Cache {
    objects: BTreeMap<String, GenericObjectSummary>,
    display: HashMap<String, ObjectDisplayMeta>,
    version: Option<String>,
    metadata_bytes: usize,
}

impl Cache {
    fn from_list(snapshot: ListSnapshot) -> Result<Self, ObjectWatchError> {
        let version = checked_version(snapshot.resource_version)?;
        if snapshot.objects.iter().any(|object| object.uid.is_none()) {
            return Err(ObjectWatchError::InvalidResponse);
        }
        Ok(Self {
            objects: snapshot
                .objects
                .into_iter()
                .map(|object| {
                    let key = object_display_key(object.namespace.as_deref(), &object.name);
                    (key, object)
                })
                .collect(),
            display: snapshot.display,
            version: Some(version),
            metadata_bytes: snapshot.metadata_bytes,
        })
    }

    fn publish(&self, updates: &watch::Sender<ObjectWatchState>) {
        let objects = self.objects.values().cloned().collect();
        let display = Arc::new(self.display.clone());
        updates.send_modify(|state| {
            state.objects = Some(objects);
            state.display = display;
        });
    }

    fn apply(
        &mut self,
        change: Change,
        object: GenericObjectSummary,
        meta: ObjectDisplayMeta,
    ) -> Result<bool, ObjectWatchError> {
        let display_key = object_display_key(object.namespace.as_deref(), &object.name);
        let old = self.objects.get(&display_key);
        let same_identity = old == Some(&object);
        match change {
            Change::Deleted => {
                if !same_identity {
                    return Ok(false);
                }
                self.metadata_bytes -= object.metadata_bytes();
                self.objects.remove(&display_key);
                self.display.remove(&display_key);
            }
            Change::Modified => {
                return if same_identity {
                    if self.display.get(&display_key) != Some(&meta) {
                        self.display.insert(display_key, meta);
                        Ok(true)
                    } else {
                        Ok(false)
                    }
                } else {
                    Err(ObjectWatchError::Expired)
                };
            }
            Change::Added => {
                if same_identity {
                    if self.display.get(&display_key) != Some(&meta) {
                        self.display.insert(display_key, meta);
                        return Ok(true);
                    }
                    return Ok(false);
                }
                let metadata_bytes = self.metadata_bytes
                    - old.map_or(0, GenericObjectSummary::metadata_bytes)
                    + object.metadata_bytes();
                if (old.is_none() && self.objects.len() >= MAX_TOTAL_ITEMS)
                    || metadata_bytes > MAX_METADATA_BYTES
                {
                    return Err(ObjectWatchError::SnapshotTooLarge);
                }
                self.metadata_bytes = metadata_bytes;
                self.objects.insert(display_key.clone(), object);
                self.display.insert(display_key, meta);
            }
        }
        Ok(true)
    }
}

async fn run(
    client: &Client,
    resource: &DiscoveredResource,
    all_namespaces: bool,
    updates: &watch::Sender<ObjectWatchState>,
) -> Result<(), ObjectWatchError> {
    let (request, namespace) = collection_scoped(client, resource, verbs::WATCH, all_namespaces)?;
    if !resource.read_verbs.contains(&verbs::LIST) {
        return Err(GenericResourceError::UnsupportedVerb(verbs::LIST).into());
    }
    let mut cache = Cache::default();
    let mut backoff = MIN_BACKOFF;
    loop {
        let started = Instant::now();
        let error = watch_once(
            client,
            resource,
            &request,
            namespace,
            all_namespaces,
            &mut cache,
            updates,
        )
        .await
        .err()
        .unwrap_or(ObjectWatchError::Disconnected);
        if !error.retryable() {
            return Err(error);
        }
        if matches!(error, ObjectWatchError::Expired) {
            cache.version = None;
        }
        if started.elapsed() >= OPEN_TIMEOUT {
            backoff = MIN_BACKOFF;
        }
        updates.send_modify(|state| state.status = ObjectWatchStatus::Stale(Arc::new(error)));
        tokio::time::sleep(backoff).await;
        backoff = (backoff * 2).min(MAX_BACKOFF);
    }
}

async fn watch_once(
    client: &Client,
    resource: &DiscoveredResource,
    request: &Request,
    namespace: Option<&str>,
    all_namespaces: bool,
    cache: &mut Cache,
    updates: &watch::Sender<ObjectWatchState>,
) -> Result<(), ObjectWatchError> {
    if cache.version.is_none() {
        *cache = Cache::from_list(list_snapshot(client, resource, all_namespaces).await?)?;
        cache.publish(updates);
    }
    let version = cache
        .version
        .as_deref()
        .ok_or(ObjectWatchError::InvalidResponse)?;
    let request = request
        .watch(&WatchParams::default().timeout(WATCH_SECONDS), version)
        .map_err(|_| ObjectWatchError::InvalidResponse)?;
    let response = watch_stream::open(client, request).await?;
    if response.status() != http::StatusCode::OK {
        return Err(status_error(response.status().as_u16()));
    }
    updates.send_modify(|state| state.status = ObjectWatchStatus::Live);
    let any_namespace = all_namespaces && matches!(resource.scope, Scope::Namespaced);
    watch_stream::read_events(response.into_body(), |line| {
        apply_event(line, resource, namespace, any_namespace, cache, updates)
    })
    .await
}

#[derive(k8s_openapi::serde::Deserialize)]
#[serde(
    crate = "k8s_openapi::serde",
    tag = "type",
    content = "object",
    rename_all = "UPPERCASE"
)]
enum Event {
    Added(Value),
    Modified(Value),
    Deleted(Value),
    Bookmark(ObjectIdentity),
    Error(Status),
}

#[derive(k8s_openapi::serde::Deserialize)]
#[serde(crate = "k8s_openapi::serde")]
struct Status {
    #[serde(default)]
    code: u16,
    reason: Option<String>,
}

enum Change {
    Added,
    Modified,
    Deleted,
}

fn apply_event(
    line: &[u8],
    resource: &DiscoveredResource,
    namespace: Option<&str>,
    any_namespace: bool,
    cache: &mut Cache,
    updates: &watch::Sender<ObjectWatchState>,
) -> Result<(), ObjectWatchError> {
    let event = serde_json::from_slice(line).map_err(|_| ObjectWatchError::InvalidResponse)?;
    let (change, raw) = match event {
        Event::Added(raw) => (Change::Added, raw),
        Event::Modified(raw) => (Change::Modified, raw),
        Event::Deleted(raw) => (Change::Deleted, raw),
        Event::Bookmark(item) => {
            if item.api_version.as_deref() != Some(resource.api.api_version.as_str())
                || item.kind.as_deref() != Some(resource.api.kind.as_str())
                || (!any_namespace
                    && item
                        .metadata
                        .namespace
                        .as_deref()
                        .is_some_and(|ns| Some(ns) != namespace))
            {
                return Err(ObjectWatchError::InvalidResponse);
            }
            cache.version = Some(checked_version(item.metadata.resource_version)?);
            return Ok(());
        }
        Event::Error(status) => {
            return Err(
                if status.code == 0 && matches!(status.reason.as_deref(), Some("Expired" | "Gone"))
                {
                    ObjectWatchError::Expired
                } else {
                    status_error(status.code)
                },
            );
        }
    };
    let mut item =
        ObjectIdentity::deserialize(&raw).map_err(|_| ObjectWatchError::InvalidResponse)?;
    let version = checked_version(item.metadata.resource_version.take())?;
    let object = summarize_scoped(item, &resource.api, namespace, any_namespace, false)
        .map_err(|_| ObjectWatchError::InvalidResponse)?;
    if object.uid.is_none() {
        return Err(ObjectWatchError::InvalidResponse);
    }
    let meta = extract_display_meta(&resource.api, &raw);
    let changed = cache.apply(change, object, meta)?;
    cache.version = Some(version);
    if changed {
        cache.publish(updates);
    }
    Ok(())
}

fn checked_version(version: Option<String>) -> Result<String, ObjectWatchError> {
    watch_stream::checked_version(version).ok_or(ObjectWatchError::InvalidResponse)
}

fn status_error(code: u16) -> ObjectWatchError {
    match code {
        0 => ObjectWatchError::InvalidResponse,
        401 => ObjectWatchError::Unauthorized,
        403 => ObjectWatchError::Forbidden,
        410 => ObjectWatchError::Expired,
        code => ObjectWatchError::Api(code),
    }
}

#[cfg(test)]
mod tests;
