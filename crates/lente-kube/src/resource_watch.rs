//! Bounded Kubernetes list/watch streams for built-in resources (Deployments,
//! Services, Namespaces, Nodes, Secret metadata, and Helm release metadata)
//! with bookmark resumption, expired-version relist, and 60-second polling
//! fallback when watch is denied or unsupported.

use std::{collections::BTreeMap, future::Future, sync::Arc, time::Duration};

use k8s_openapi::{
    ListableResource,
    api::{
        apps::v1::Deployment,
        core::v1::{Namespace, Node, Secret, Service},
    },
    serde::de::DeserializeOwned,
};
use kube::{
    Client, Config,
    api::{ListParams, Request, Resource, WatchEvent, WatchParams},
};
use thiserror::Error;
use tokio::{sync::watch, time::Instant};

use crate::{
    helm_inventory::{self, HelmReleaseRevision},
    node_inventory::{self, NodeSummary},
    resources::{
        self, DeploymentSummary, MAX_TOTAL_ITEMS, NamespaceSummary, ResourceListError,
        ServiceSummary, bounded_snapshot, client, dns_subdomain, validate_namespace,
    },
    secret_metadata::{self, SecretMetadata, SecretMetadataError},
    watch_stream::{
        self, MAX_BACKOFF, MIN_BACKOFF, OPEN_TIMEOUT, TransportError, WATCH_SECONDS,
        checked_version,
    },
};

pub type WatchConfig = Config;
pub const POLL_FALLBACK_INTERVAL: Duration = Duration::from_secs(60);

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub enum ResourceWatchStatus {
    #[default]
    Loading,
    /// Connected watch applying live events with bookmark resumption.
    Live,
    /// Watch is denied or unsupported; refreshing bounded snapshots periodically.
    PollingFallback(String),
    /// Last snapshot remains visible while reconnecting or relisting.
    Reconnecting(String),
    /// Terminal failure; last snapshot (if any) remains visible.
    Failed(String),
}

impl ResourceWatchStatus {
    pub fn label(&self) -> &'static str {
        match self {
            Self::Loading => "Loading…",
            Self::Live => "Live",
            Self::PollingFallback(_) => "Polling (60s)",
            Self::Reconnecting(_) => "Reconnecting…",
            Self::Failed(_) => "Watch stopped",
        }
    }

    pub fn message(&self) -> Option<&str> {
        match self {
            Self::PollingFallback(msg) | Self::Reconnecting(msg) | Self::Failed(msg) => {
                Some(msg.as_str())
            }
            Self::Loading | Self::Live => None,
        }
    }

    pub fn is_failed(&self) -> bool {
        matches!(self, Self::Failed(_))
    }
}

#[derive(Debug, Clone)]
pub struct ResourceWatchState<T> {
    pub items: Option<Arc<[T]>>,
    pub status: ResourceWatchStatus,
}

impl<T> Default for ResourceWatchState<T> {
    fn default() -> Self {
        Self {
            items: None,
            status: ResourceWatchStatus::Loading,
        }
    }
}

#[derive(Debug, Error)]
enum WatchStepError {
    #[error("The Kubernetes API disconnected the watch.")]
    Disconnected,
    #[error("The watch request timed out.")]
    Timeout,
    #[error("The watch version expired. Reloading snapshot.")]
    Expired,
    #[error("Permission denied to watch this resource; falling back to periodic refresh.")]
    WatchForbidden,
    #[error(
        "The server does not support watching this resource; falling back to periodic refresh."
    )]
    WatchUnsupported,
    #[error("The Kubernetes API returned an invalid watch update.")]
    InvalidResponse,
    #[error("The watch exceeded the browser's snapshot limit.")]
    Limit,
    #[error("The Kubernetes API rejected the credentials. Refresh them and retry.")]
    Unauthorized,
    #[error("The Kubernetes API returned HTTP {0} for the watch.")]
    Api(u16),
    #[error("Could not load Kubernetes credentials.")]
    Credentials,
    #[error("Could not refresh Kubernetes credentials. {0}")]
    CredentialRefresh(crate::kubeconfig::ExecTrustError),
}

impl From<TransportError> for WatchStepError {
    fn from(error: TransportError) -> Self {
        match error {
            TransportError::Disconnected => Self::Disconnected,
            TransportError::Timeout => Self::Timeout,
            TransportError::FrameTooLarge => Self::Limit,
            TransportError::Credentials => Self::Credentials,
            TransportError::CredentialRefresh(err) => Self::CredentialRefresh(err),
        }
    }
}

impl WatchStepError {
    fn retryable(&self) -> bool {
        matches!(
            self,
            Self::Disconnected | Self::Timeout | Self::Expired | Self::Api(429 | 500..=599)
        )
    }

    fn fallback_to_poll(&self) -> bool {
        matches!(self, Self::WatchForbidden | Self::WatchUnsupported)
    }
}

pub async fn watch_deployments(
    config: Config,
    updates: watch::Sender<ResourceWatchState<DeploymentSummary>>,
) {
    match client(config) {
        Ok(client) => watch_deployments_with_client(&client, updates).await,
        Err(err) => publish_failed(&updates, err.to_string()),
    }
}

pub async fn watch_deployments_all_namespaces(
    config: Config,
    updates: watch::Sender<ResourceWatchState<DeploymentSummary>>,
) {
    match client(config) {
        Ok(client) => watch_deployments_all_namespaces_with_client(&client, updates).await,
        Err(err) => publish_failed(&updates, err.to_string()),
    }
}

pub(crate) async fn watch_deployments_with_client(
    client: &Client,
    updates: watch::Sender<ResourceWatchState<DeploymentSummary>>,
) {
    let namespace = client.default_namespace().to_owned();
    watch_typed_resource::<Deployment, DeploymentSummary>(
        client,
        Some(&namespace),
        |item| Some(resources::deployment_summary(item)),
        POLL_FALLBACK_INTERVAL,
        updates,
    )
    .await;
}

pub(crate) async fn watch_deployments_all_namespaces_with_client(
    client: &Client,
    updates: watch::Sender<ResourceWatchState<DeploymentSummary>>,
) {
    watch_typed_resource::<Deployment, DeploymentSummary>(
        client,
        None,
        |item| Some(resources::deployment_summary(item)),
        POLL_FALLBACK_INTERVAL,
        updates,
    )
    .await;
}

pub async fn watch_services(
    config: Config,
    updates: watch::Sender<ResourceWatchState<ServiceSummary>>,
) {
    match client(config) {
        Ok(client) => watch_services_with_client(&client, updates).await,
        Err(err) => publish_failed(&updates, err.to_string()),
    }
}

pub async fn watch_services_all_namespaces(
    config: Config,
    updates: watch::Sender<ResourceWatchState<ServiceSummary>>,
) {
    match client(config) {
        Ok(client) => watch_services_all_namespaces_with_client(&client, updates).await,
        Err(err) => publish_failed(&updates, err.to_string()),
    }
}

pub(crate) async fn watch_services_with_client(
    client: &Client,
    updates: watch::Sender<ResourceWatchState<ServiceSummary>>,
) {
    let namespace = client.default_namespace().to_owned();
    watch_typed_resource::<Service, ServiceSummary>(
        client,
        Some(&namespace),
        |item| Some(resources::service_summary(item)),
        POLL_FALLBACK_INTERVAL,
        updates,
    )
    .await;
}

pub(crate) async fn watch_services_all_namespaces_with_client(
    client: &Client,
    updates: watch::Sender<ResourceWatchState<ServiceSummary>>,
) {
    watch_typed_resource::<Service, ServiceSummary>(
        client,
        None,
        |item| Some(resources::service_summary(item)),
        POLL_FALLBACK_INTERVAL,
        updates,
    )
    .await;
}

pub async fn watch_namespaces(
    config: Config,
    updates: watch::Sender<ResourceWatchState<NamespaceSummary>>,
) {
    match client(config) {
        Ok(client) => watch_namespaces_with_client(&client, updates).await,
        Err(err) => publish_failed(&updates, err.to_string()),
    }
}

pub(crate) async fn watch_namespaces_with_client(
    client: &Client,
    updates: watch::Sender<ResourceWatchState<NamespaceSummary>>,
) {
    watch_typed_resource::<Namespace, NamespaceSummary>(
        client,
        None,
        |item| Some(resources::namespace_summary(item)),
        POLL_FALLBACK_INTERVAL,
        updates,
    )
    .await;
}

pub async fn watch_nodes(config: Config, updates: watch::Sender<ResourceWatchState<NodeSummary>>) {
    match client(config) {
        Ok(client) => watch_nodes_with_client(&client, updates).await,
        Err(err) => publish_failed(&updates, err.to_string()),
    }
}

pub(crate) async fn watch_nodes_with_client(
    client: &Client,
    updates: watch::Sender<ResourceWatchState<NodeSummary>>,
) {
    watch_typed_resource::<Node, NodeSummary>(
        client,
        None,
        |node| node_inventory::summarize_core_node(node).ok(),
        POLL_FALLBACK_INTERVAL,
        updates,
    )
    .await;
}

pub async fn watch_secret_metadata(
    config: Config,
    updates: watch::Sender<ResourceWatchState<SecretMetadata>>,
) {
    match client(config) {
        Ok(client) => watch_secret_metadata_with_client(&client, updates).await,
        Err(err) => publish_failed(&updates, err.to_string()),
    }
}

pub(crate) async fn watch_secret_metadata_with_client(
    client: &Client,
    updates: watch::Sender<ResourceWatchState<SecretMetadata>>,
) {
    watch_metadata_poll_or_stream(
        client,
        None,
        |client| async move { secret_metadata::list(&client).await },
        POLL_FALLBACK_INTERVAL,
        updates,
    )
    .await;
}

pub async fn watch_helm_revisions(
    config: Config,
    updates: watch::Sender<ResourceWatchState<HelmReleaseRevision>>,
) {
    match client(config) {
        Ok(client) => watch_helm_revisions_with_client(&client, updates).await,
        Err(err) => publish_failed(&updates, err.to_string()),
    }
}

pub(crate) async fn watch_helm_revisions_with_client(
    client: &Client,
    updates: watch::Sender<ResourceWatchState<HelmReleaseRevision>>,
) {
    watch_metadata_poll_or_stream(
        client,
        Some("owner=helm"),
        |client| async move { helm_inventory::list(&client).await },
        POLL_FALLBACK_INTERVAL,
        updates,
    )
    .await;
}

fn publish_failed<T>(updates: &watch::Sender<ResourceWatchState<T>>, message: String) {
    updates.send_modify(|state| state.status = ResourceWatchStatus::Failed(message));
}

fn list_error_retryable(error: &ResourceListError) -> bool {
    matches!(
        error,
        ResourceListError::Connection
            | ResourceListError::Timeout(_)
            | ResourceListError::RateLimited
            | ResourceListError::SnapshotExpired(_)
            | ResourceListError::Api {
                status: 408 | 410 | 429 | 500..=599,
                ..
            }
    )
}

fn secret_error_retryable(error: &SecretMetadataError) -> bool {
    matches!(
        error,
        SecretMetadataError::Timeout
            | SecretMetadataError::RateLimited
            | SecretMetadataError::Unavailable
    )
}

async fn watch_typed_resource<K, T>(
    client: &Client,
    namespace: Option<&str>,
    summarize: impl Fn(K) -> Option<T> + Copy,
    poll_interval: Duration,
    updates: watch::Sender<ResourceWatchState<T>>,
) where
    K: Resource<DynamicType = ()> + ListableResource + DeserializeOwned + Clone,
    T: Clone + PartialEq,
{
    if let Some(ns) = namespace
        && let Err(err) = validate_namespace(ns)
    {
        publish_failed(&updates, err.to_string());
        return;
    }

    tokio::select! {
        biased;
        () = updates.closed() => {}
        () = run_typed_watch::<K, T>(client, namespace, summarize, poll_interval, &updates) => {}
    }
}

async fn run_typed_watch<K, T>(
    client: &Client,
    namespace: Option<&str>,
    summarize: impl Fn(K) -> Option<T> + Copy,
    poll_interval: Duration,
    updates: &watch::Sender<ResourceWatchState<T>>,
) where
    K: Resource<DynamicType = ()> + ListableResource + DeserializeOwned + Clone,
    T: Clone + PartialEq,
{
    let mut cache: BTreeMap<String, T> = BTreeMap::new();
    let mut version: Option<String> = None;
    let mut backoff = MIN_BACKOFF;

    loop {
        if version.is_none() {
            match bounded_snapshot::<K>(client, namespace, ListParams::default()).await {
                Ok(snapshot) => {
                    let mut next_cache = BTreeMap::new();
                    for item in snapshot.items {
                        let Some(name) = checked_object_name(&item, namespace) else {
                            publish_failed(
                                updates,
                                ResourceListError::InvalidResponse(K::URL_PATH_SEGMENT).to_string(),
                            );
                            return;
                        };
                        let Some(summary) = summarize(item) else {
                            publish_failed(
                                updates,
                                ResourceListError::InvalidResponse(K::URL_PATH_SEGMENT).to_string(),
                            );
                            return;
                        };
                        next_cache.insert(name, summary);
                    }
                    cache = next_cache;
                    version = checked_version(snapshot.metadata.resource_version);
                    let rows: Arc<[T]> = cache.values().cloned().collect::<Vec<_>>().into();
                    updates.send_modify(|state| {
                        state.items = Some(rows);
                        if version.is_some() {
                            state.status = ResourceWatchStatus::Live;
                        }
                    });
                    backoff = MIN_BACKOFF;

                    if version.is_none() {
                        poll_typed_loop::<K, T>(
                            client,
                            namespace,
                            summarize,
                            poll_interval,
                            "The server omitted a watch resourceVersion; refreshing periodically."
                                .into(),
                            updates,
                        )
                        .await;
                        return;
                    }
                }
                Err(error) if list_error_retryable(&error) => {
                    updates.send_modify(|state| {
                        state.status = ResourceWatchStatus::Reconnecting(error.to_string());
                    });
                    tokio::time::sleep(backoff).await;
                    backoff = (backoff * 2).min(MAX_BACKOFF);
                    continue;
                }
                Err(error) => {
                    publish_failed(updates, error.to_string());
                    return;
                }
            }
        }

        let current_version = version.clone().expect("version checked above");
        let started = Instant::now();
        match stream_typed_watch::<K, T>(
            client,
            namespace,
            &current_version,
            summarize,
            &mut cache,
            &mut version,
            updates,
        )
        .await
        {
            Ok(()) => {
                backoff = MIN_BACKOFF;
            }
            Err(error) if error.fallback_to_poll() => {
                poll_typed_loop::<K, T>(
                    client,
                    namespace,
                    summarize,
                    poll_interval,
                    error.to_string(),
                    updates,
                )
                .await;
                return;
            }
            Err(error) if error.retryable() => {
                if matches!(error, WatchStepError::Expired) {
                    version = None;
                }
                if started.elapsed() >= OPEN_TIMEOUT {
                    backoff = MIN_BACKOFF;
                }
                updates.send_modify(|state| {
                    state.status = ResourceWatchStatus::Reconnecting(error.to_string());
                });
                tokio::time::sleep(backoff).await;
                backoff = (backoff * 2).min(MAX_BACKOFF);
            }
            Err(error) => {
                publish_failed(updates, error.to_string());
                return;
            }
        }
    }
}

async fn poll_typed_loop<K, T>(
    client: &Client,
    namespace: Option<&str>,
    summarize: impl Fn(K) -> Option<T> + Copy,
    poll_interval: Duration,
    reason: String,
    updates: &watch::Sender<ResourceWatchState<T>>,
) where
    K: Resource<DynamicType = ()> + ListableResource + DeserializeOwned + Clone,
    T: Clone + PartialEq,
{
    updates.send_modify(|state| {
        state.status = ResourceWatchStatus::PollingFallback(reason.clone());
    });
    loop {
        tokio::time::sleep(poll_interval).await;
        match bounded_snapshot::<K>(client, namespace, ListParams::default()).await {
            Ok(snapshot) => {
                let mut next = BTreeMap::new();
                for item in snapshot.items {
                    let Some(name) = checked_object_name(&item, namespace) else {
                        publish_failed(
                            updates,
                            ResourceListError::InvalidResponse(K::URL_PATH_SEGMENT).to_string(),
                        );
                        return;
                    };
                    let Some(summary) = summarize(item) else {
                        publish_failed(
                            updates,
                            ResourceListError::InvalidResponse(K::URL_PATH_SEGMENT).to_string(),
                        );
                        return;
                    };
                    next.insert(name, summary);
                }
                let rows: Arc<[T]> = next.into_values().collect::<Vec<_>>().into();
                updates.send_modify(|state| {
                    state.items = Some(rows);
                    state.status = ResourceWatchStatus::PollingFallback(reason.clone());
                });
            }
            Err(error) if list_error_retryable(&error) => {
                updates.send_modify(|state| {
                    state.status = ResourceWatchStatus::Reconnecting(error.to_string());
                });
            }
            Err(error) => {
                publish_failed(updates, error.to_string());
                return;
            }
        }
    }
}

async fn stream_typed_watch<K, T>(
    client: &Client,
    namespace: Option<&str>,
    resource_version: &str,
    summarize: impl Fn(K) -> Option<T> + Copy,
    cache: &mut BTreeMap<String, T>,
    version: &mut Option<String>,
    updates: &watch::Sender<ResourceWatchState<T>>,
) -> Result<(), WatchStepError>
where
    K: Resource<DynamicType = ()> + ListableResource + DeserializeOwned + Clone,
    T: Clone + PartialEq,
{
    let params = WatchParams::default().timeout(WATCH_SECONDS);
    let request = Request::new(K::url_path(&(), namespace))
        .watch(&params, resource_version)
        .map_err(|_| WatchStepError::InvalidResponse)?;
    let response = watch_stream::open(client, request).await?;
    let status = response.status();
    if !status.is_success() {
        return Err(match status.as_u16() {
            401 => WatchStepError::Unauthorized,
            403 => WatchStepError::WatchForbidden,
            404 | 405 | 501 => WatchStepError::WatchUnsupported,
            410 => WatchStepError::Expired,
            code => WatchStepError::Api(code),
        });
    }
    updates.send_modify(|state| state.status = ResourceWatchStatus::Live);

    watch_stream::read_events(response.into_body(), |line| {
        let event: WatchEvent<K> =
            serde_json::from_slice(line).map_err(|_| WatchStepError::InvalidResponse)?;
        match event {
            WatchEvent::Added(item) | WatchEvent::Modified(item) => {
                let rv = checked_version(item.meta().resource_version.clone())
                    .ok_or(WatchStepError::InvalidResponse)?;
                let name =
                    checked_object_name(&item, namespace).ok_or(WatchStepError::InvalidResponse)?;
                let summary = summarize(item).ok_or(WatchStepError::InvalidResponse)?;
                if !cache.contains_key(&name) && cache.len() >= MAX_TOTAL_ITEMS {
                    return Err(WatchStepError::Limit);
                }
                let changed = cache.get(&name) != Some(&summary);
                if changed {
                    cache.insert(name, summary);
                    let rows: Arc<[T]> = cache.values().cloned().collect::<Vec<_>>().into();
                    updates.send_modify(|state| {
                        state.items = Some(rows);
                        state.status = ResourceWatchStatus::Live;
                    });
                }
                *version = Some(rv);
            }
            WatchEvent::Deleted(item) => {
                let rv = checked_version(item.meta().resource_version.clone())
                    .ok_or(WatchStepError::InvalidResponse)?;
                let name =
                    checked_object_name(&item, namespace).ok_or(WatchStepError::InvalidResponse)?;
                if cache.remove(&name).is_some() {
                    let rows: Arc<[T]> = cache.values().cloned().collect::<Vec<_>>().into();
                    updates.send_modify(|state| {
                        state.items = Some(rows);
                        state.status = ResourceWatchStatus::Live;
                    });
                }
                *version = Some(rv);
            }
            WatchEvent::Bookmark(bookmark) => {
                if let Some(rv) = checked_version(Some(bookmark.metadata.resource_version)) {
                    *version = Some(rv);
                }
            }
            WatchEvent::Error(err) => {
                return Err(match err.code {
                    401 => WatchStepError::Unauthorized,
                    403 => WatchStepError::WatchForbidden,
                    410 => WatchStepError::Expired,
                    code => WatchStepError::Api(code),
                });
            }
        }
        Ok(())
    })
    .await
}

fn checked_object_name<K: Resource>(item: &K, expected_namespace: Option<&str>) -> Option<String> {
    let meta = item.meta();
    let name = meta
        .name
        .as_deref()
        .filter(|name| !name.is_empty() && dns_subdomain(name))?;
    let declared_ns = meta.namespace.as_deref().filter(|ns| !ns.is_empty());
    match (expected_namespace, declared_ns) {
        (Some(expected), Some(actual)) if expected == actual => Some(name.to_owned()),
        (Some(_), _) => None,
        (None, Some(actual)) => {
            validate_namespace(actual).ok()?;
            Some(format!("{actual}/{name}"))
        }
        (None, None) => Some(name.to_owned()),
    }
}

/// Metadata-only Secret/Helm watch that NEVER requests full Secret payloads.
/// Uses `Request::watch_metadata` (`PartialObjectMetadata`) to detect changes
/// and refreshes bounded metadata-only snapshots on events or 60s fallback.
async fn watch_metadata_poll_or_stream<T, Fut>(
    client: &Client,
    label_selector: Option<&'static str>,
    list_fn: impl Fn(Client) -> Fut,
    poll_interval: Duration,
    updates: watch::Sender<ResourceWatchState<T>>,
) where
    T: Clone + PartialEq,
    Fut: Future<Output = Result<Vec<T>, SecretMetadataError>>,
{
    let namespace = client.default_namespace().to_owned();
    if let Err(err) = validate_namespace(&namespace) {
        publish_failed(&updates, err.to_string());
        return;
    }

    tokio::select! {
        biased;
        () = updates.closed() => {}
        () = run_metadata_watch(client, &namespace, label_selector, list_fn, poll_interval, &updates) => {}
    }
}

async fn run_metadata_watch<T, Fut>(
    client: &Client,
    namespace: &str,
    label_selector: Option<&'static str>,
    list_fn: impl Fn(Client) -> Fut,
    poll_interval: Duration,
    updates: &watch::Sender<ResourceWatchState<T>>,
) where
    T: Clone + PartialEq,
    Fut: Future<Output = Result<Vec<T>, SecretMetadataError>>,
{
    let mut backoff = MIN_BACKOFF;
    loop {
        match list_fn(client.clone()).await {
            Ok(rows) => {
                let rows: Arc<[T]> = rows.into();
                updates.send_modify(|state| {
                    state.items = Some(rows);
                    state.status = ResourceWatchStatus::Live;
                });
                backoff = MIN_BACKOFF;
            }
            Err(error) if secret_error_retryable(&error) => {
                updates.send_modify(|state| {
                    state.status = ResourceWatchStatus::Reconnecting(error.to_string());
                });
                tokio::time::sleep(backoff).await;
                backoff = (backoff * 2).min(MAX_BACKOFF);
                continue;
            }
            Err(error) => {
                publish_failed(updates, error.to_string());
                return;
            }
        }

        // Open a metadata-only watch to detect adds/modifies/deletes without ever
        // fetching Secret data; on any metadata event, trigger a clean bounded
        // metadata-only list refresh.
        let mut params = WatchParams::default().timeout(WATCH_SECONDS);
        if let Some(selector) = label_selector {
            params = params.labels(selector);
        }
        let Ok(request) =
            Request::new(Secret::url_path(&(), Some(namespace))).watch_metadata(&params, "")
        else {
            publish_failed(updates, "Could not prepare Secret metadata watch.".into());
            return;
        };
        let response = match watch_stream::open(client, request).await {
            Ok(resp) => resp,
            Err(err) => {
                let err = WatchStepError::from(err);
                if err.retryable() {
                    updates.send_modify(|state| {
                        state.status = ResourceWatchStatus::Reconnecting(err.to_string());
                    });
                    tokio::time::sleep(backoff).await;
                    backoff = (backoff * 2).min(MAX_BACKOFF);
                    continue;
                }
                publish_failed(updates, err.to_string());
                return;
            }
        };

        let status = response.status();
        if !status.is_success() {
            match status.as_u16() {
                403 | 404 | 405 | 406 | 415 | 501 => {
                    let reason = if status.as_u16() == 403 {
                        WatchStepError::WatchForbidden.to_string()
                    } else {
                        WatchStepError::WatchUnsupported.to_string()
                    };
                    updates.send_modify(|state| {
                        state.status = ResourceWatchStatus::PollingFallback(reason.clone());
                    });
                    loop {
                        tokio::time::sleep(poll_interval).await;
                        match list_fn(client.clone()).await {
                            Ok(rows) => {
                                let rows: Arc<[T]> = rows.into();
                                updates.send_modify(|state| {
                                    state.items = Some(rows);
                                    state.status =
                                        ResourceWatchStatus::PollingFallback(reason.clone());
                                });
                            }
                            Err(err) if secret_error_retryable(&err) => {
                                updates.send_modify(|state| {
                                    state.status =
                                        ResourceWatchStatus::Reconnecting(err.to_string());
                                });
                            }
                            Err(err) => {
                                publish_failed(updates, err.to_string());
                                return;
                            }
                        }
                    }
                }
                401 => {
                    publish_failed(updates, WatchStepError::Unauthorized.to_string());
                    return;
                }
                _ => {
                    updates.send_modify(|state| {
                        state.status = ResourceWatchStatus::Reconnecting(
                            WatchStepError::Api(status.as_u16()).to_string(),
                        );
                    });
                    tokio::time::sleep(backoff).await;
                    backoff = (backoff * 2).min(MAX_BACKOFF);
                    continue;
                }
            }
        }

        // Verify metadata-only watch events and trigger a clean reload when a
        // Secret metadata event arrives.
        let mut needs_reload = false;
        let read_res = watch_stream::read_events::<WatchStepError>(response.into_body(), |line| {
            let value: serde_json::Value =
                serde_json::from_slice(line).map_err(|_| WatchStepError::InvalidResponse)?;
            let kind = value.pointer("/object/kind").and_then(|v| v.as_str());
            let event_type = value.get("type").and_then(|v| v.as_str());
            match event_type {
                Some("ADDED" | "MODIFIED" | "DELETED") => {
                    if kind != Some("PartialObjectMetadata") {
                        return Err(WatchStepError::InvalidResponse);
                    }
                    needs_reload = true;
                    // Return Expired to break cleanly and refresh the bounded metadata snapshot.
                    Err(WatchStepError::Expired)
                }
                Some("BOOKMARK") => Ok(()),
                Some("ERROR") => {
                    let code = value
                        .pointer("/object/code")
                        .and_then(|v| v.as_u64())
                        .unwrap_or(500) as u16;
                    Err(match code {
                        401 => WatchStepError::Unauthorized,
                        403 => WatchStepError::WatchForbidden,
                        410 => WatchStepError::Expired,
                        c => WatchStepError::Api(c),
                    })
                }
                _ => Err(WatchStepError::InvalidResponse),
            }
        })
        .await;

        if needs_reload {
            continue;
        }
        if let Err(err) = read_res {
            if err.retryable() {
                updates.send_modify(|state| {
                    state.status = ResourceWatchStatus::Reconnecting(err.to_string());
                });
                tokio::time::sleep(backoff).await;
                backoff = (backoff * 2).min(MAX_BACKOFF);
                continue;
            }
            publish_failed(updates, err.to_string());
            return;
        }
    }
}

#[cfg(test)]
mod tests {
    use std::{
        collections::VecDeque,
        convert::Infallible,
        future,
        sync::{Arc, Mutex},
    };

    use http::{Request, Response, StatusCode};
    use kube::client::Body;
    use serde_json::json;
    use tower::service_fn;

    use super::*;

    fn scripted_client(namespace: &'static str, responses: Vec<(StatusCode, Vec<u8>)>) -> Client {
        let queue = Arc::new(Mutex::new(VecDeque::from(responses)));
        Client::new(
            service_fn(move |_request: Request<Body>| {
                let next = queue.lock().unwrap().pop_front();
                future::ready(Ok::<_, Infallible>(match next {
                    Some((status, body)) => Response::builder()
                        .status(status)
                        .body(Body::from(body))
                        .unwrap(),
                    None => Response::builder()
                        .status(StatusCode::FORBIDDEN)
                        .body(Body::from(Vec::new()))
                        .unwrap(),
                }))
            }),
            namespace,
        )
    }

    #[tokio::test]
    async fn applies_watch_add_modify_delete_and_relists_on_410_expiry() {
        let list_1 = json!({
            "apiVersion": "apps/v1",
            "kind": "DeploymentList",
            "metadata": {"resourceVersion": "10"},
            "items": [{
                "metadata": {"name": "api", "namespace": "team", "resourceVersion": "10"},
                "spec": {"replicas": 1},
                "status": {"readyReplicas": 1, "availableReplicas": 1}
            }]
        })
        .to_string()
        .into_bytes();

        let watch_1 = concat!(
            r#"{"type":"ADDED","object":{"apiVersion":"apps/v1","kind":"Deployment","metadata":{"name":"web","namespace":"team","resourceVersion":"11"},"spec":{"replicas":2},"status":{"readyReplicas":2,"availableReplicas":2}}}"#,
            "\n",
            r#"{"type":"BOOKMARK","object":{"apiVersion":"apps/v1","kind":"Deployment","metadata":{"resourceVersion":"12"}}}"#,
            "\n",
            r#"{"type":"DELETED","object":{"apiVersion":"apps/v1","kind":"Deployment","metadata":{"name":"api","namespace":"team","resourceVersion":"13"}}}"#,
            "\n",
            r#"{"type":"ERROR","object":{"kind":"Status","code":410,"reason":"Expired"}}"#,
            "\n"
        )
        .as_bytes()
        .to_vec();

        let list_2 = json!({
            "apiVersion": "apps/v1",
            "kind": "DeploymentList",
            "metadata": {"resourceVersion": "20"},
            "items": [{
                "metadata": {"name": "web", "namespace": "team", "resourceVersion": "20"},
                "spec": {"replicas": 3},
                "status": {"readyReplicas": 3, "availableReplicas": 3}
            }]
        })
        .to_string()
        .into_bytes();

        let client = scripted_client(
            "team",
            vec![
                (StatusCode::OK, list_1),
                (StatusCode::OK, watch_1),
                (StatusCode::OK, list_2),
                // Trigger polling fallback to stop further watch retries cleanly
                (StatusCode::FORBIDDEN, Vec::new()),
            ],
        );

        let (tx, mut rx) = watch::channel(ResourceWatchState::<DeploymentSummary>::default());
        let task = tokio::spawn(async move {
            watch_typed_resource::<Deployment, DeploymentSummary>(
                &client,
                Some("team"),
                |item| Some(resources::deployment_summary(item)),
                Duration::from_secs(60),
                tx,
            )
            .await;
        });

        tokio::time::timeout(Duration::from_secs(3), async {
            loop {
                {
                    let state = rx.borrow();
                    if let Some(items) = &state.items
                        && items.len() == 1
                        && items[0].name == "web"
                        && items[0].desired_replicas == 3
                        && matches!(state.status, ResourceWatchStatus::PollingFallback(_))
                    {
                        break;
                    }
                }
                rx.changed().await.unwrap();
            }
        })
        .await
        .unwrap();

        drop(rx);
        task.await.unwrap();
    }

    #[tokio::test]
    async fn watch_403_denial_falls_back_to_periodic_polling_and_preserves_snapshot() {
        let list_1 = json!({
            "apiVersion": "v1",
            "kind": "ServiceList",
            "metadata": {"resourceVersion": "5"},
            "items": [{"metadata": {"name": "svc-a", "namespace": "team"}, "spec": {"type": "ClusterIP"}}]
        })
        .to_string()
        .into_bytes();
        let list_2 = json!({
            "apiVersion": "v1",
            "kind": "ServiceList",
            "metadata": {"resourceVersion": "6"},
            "items": [
                {"metadata": {"name": "svc-a", "namespace": "team"}, "spec": {"type": "ClusterIP"}},
                {"metadata": {"name": "svc-b", "namespace": "team"}, "spec": {"type": "NodePort"}}
            ]
        })
        .to_string()
        .into_bytes();

        let client = scripted_client(
            "team",
            vec![
                (StatusCode::OK, list_1),
                (StatusCode::FORBIDDEN, Vec::new()),
                (StatusCode::OK, list_2),
            ],
        );

        let (tx, mut rx) = watch::channel(ResourceWatchState::<ServiceSummary>::default());
        let task = tokio::spawn(async move {
            watch_typed_resource::<Service, ServiceSummary>(
                &client,
                Some("team"),
                |item| Some(resources::service_summary(item)),
                Duration::from_millis(20),
                tx,
            )
            .await;
        });

        tokio::time::timeout(Duration::from_secs(3), async {
            loop {
                {
                    let state = rx.borrow();
                    if matches!(state.status, ResourceWatchStatus::PollingFallback(_))
                        && state.items.as_ref().is_some_and(|rows| rows.len() == 2)
                    {
                        break;
                    }
                }
                rx.changed().await.unwrap();
            }
        })
        .await
        .unwrap();

        drop(rx);
        task.await.unwrap();
    }
}
