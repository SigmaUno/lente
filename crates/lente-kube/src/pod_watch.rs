use std::{collections::BTreeMap, sync::Arc};

use k8s_openapi::api::core::v1::Pod;
use kube::{
    Client, Config,
    api::{Request, Resource, WatchEvent, WatchParams},
};
use thiserror::Error;
use tokio::{sync::watch, time::Instant};

use crate::{
    kubeconfig::ExecTrustError,
    pods::{
        MAX_PODS_SNAPSHOT, PodListError, PodSummary, fetch_snapshot_scoped, pod_client,
        summarize_pod,
    },
    resources::{dns_subdomain, validate_namespace},
    watch_stream::{self, MAX_BACKOFF, MIN_BACKOFF, OPEN_TIMEOUT, TransportError, WATCH_SECONDS},
};

const MAX_STATUS_BYTES: usize = 256;
const MAX_UID_BYTES: usize = 256;

#[derive(Debug, Clone, Default)]
pub struct PodWatchState {
    pub pods: Arc<[PodSummary]>,
    pub status: PodWatchStatus,
}

#[derive(Debug, Clone, Copy, Default)]
pub enum PodWatchStatus {
    #[default]
    Loading,
    /// The watch is connected and applying events from the snapshot or resume version.
    Live,
    /// The last snapshot remains visible while the watch reconnects or relists.
    Stale(PodWatchError),
    /// The last snapshot remains visible and the watch has stopped.
    Failed(PodWatchError),
}

#[derive(Debug, Clone, Copy, Error)]
pub enum PodWatchError {
    #[error(transparent)]
    Snapshot(#[from] PodListError),
    #[error("The Kubernetes API disconnected the pod watch.")]
    Disconnected,
    #[error("The pod watch timed out.")]
    Timeout,
    #[error("The pod watch version expired. Reloading pods.")]
    Expired,
    #[error("The Kubernetes API returned an invalid pod watch response.")]
    InvalidResponse,
    #[error("A pod watch frame or event exceeded its size limit.")]
    FrameTooLarge,
    #[error("The pod watch exceeded its pod limit. Choose a smaller namespace.")]
    TooManyPods,
    #[error("The Kubernetes API rejected the credentials. Refresh them and retry.")]
    Unauthorized,
    #[error(
        "Permission denied. The selected credentials need permission to watch pods in this namespace."
    )]
    Forbidden,
    #[error("The Kubernetes API returned HTTP {0} for the pod watch.")]
    Api(u16),
    #[error("Could not load the configured Kubernetes credentials. Check the selected context.")]
    Credentials,
    #[error("Could not refresh Kubernetes credentials. {0}")]
    CredentialRefresh(ExecTrustError),
}

impl From<TransportError> for PodWatchError {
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

impl PodWatchError {
    fn retryable(self) -> bool {
        matches!(
            self,
            Self::Disconnected
                | Self::Timeout
                | Self::Expired
                | Self::Api(429 | 500..=599)
                | Self::Snapshot(
                    PodListError::Connection
                        | PodListError::Timeout
                        | PodListError::RateLimited
                        | PodListError::Api(410 | 500..=599)
                )
        )
    }
}

pub async fn watch_pods_from_config(
    config: Config,
    updates: watch::Sender<PodWatchState>,
) -> Result<(), PodWatchError> {
    match pod_client(config) {
        Ok(client) => watch_pods(&client, updates).await,
        Err(error) => {
            let error = PodWatchError::Snapshot(error);
            updates.send_modify(|state| state.status = PodWatchStatus::Failed(error));
            Err(error)
        }
    }
}

pub async fn watch_pods_all_namespaces_from_config(
    config: Config,
    updates: watch::Sender<PodWatchState>,
) -> Result<(), PodWatchError> {
    match pod_client(config) {
        Ok(client) => watch_pods_all_namespaces(&client, updates).await,
        Err(error) => {
            let error = PodWatchError::Snapshot(error);
            updates.send_modify(|state| state.status = PodWatchStatus::Failed(error));
            Err(error)
        }
    }
}

/// Run one watch for the client's default namespace on Tokio. Create a fresh channel with
/// `watch::channel(PodWatchState::default())` for each active scope and share its receiver.
/// Each publication contains the entire latest snapshot, so subscribers may skip intermediate
/// publications. Clone the state before awaiting again. Drop all receivers or cancel the task
/// when leaving the scope. Terminal errors are published and returned.
pub async fn watch_pods(
    client: &Client,
    updates: watch::Sender<PodWatchState>,
) -> Result<(), PodWatchError> {
    watch_pods_scoped(client, Some(client.default_namespace()), updates).await
}

pub async fn watch_pods_all_namespaces(
    client: &Client,
    updates: watch::Sender<PodWatchState>,
) -> Result<(), PodWatchError> {
    watch_pods_scoped(client, None, updates).await
}

async fn watch_pods_scoped(
    client: &Client,
    namespace: Option<&str>,
    updates: watch::Sender<PodWatchState>,
) -> Result<(), PodWatchError> {
    tokio::select! {
        biased;
        () = updates.closed() => Ok(()),
        result = run(client, namespace, &updates) => {
            if let Err(error) = result {
                updates.send_modify(|state| state.status = PodWatchStatus::Failed(error));
            }
            result
        }
    }
}

#[derive(Default)]
struct Cache {
    pods: BTreeMap<String, PodSummary>,
    version: Option<String>,
}

impl Cache {
    fn publish(&self, updates: &watch::Sender<PodWatchState>) {
        let pods = self.pods.values().cloned().collect();
        updates.send_modify(|state| state.pods = pods);
    }
}

fn pod_cache_key(summary: &PodSummary) -> String {
    format!("{}/{}", summary.namespace, summary.name)
}

async fn run(
    client: &Client,
    namespace: Option<&str>,
    updates: &watch::Sender<PodWatchState>,
) -> Result<(), PodWatchError> {
    if let Some(ns) = namespace {
        validate_namespace(ns)
            .map_err(|_| PodWatchError::Snapshot(PodListError::InvalidNamespace))?;
    }
    let mut cache = Cache::default();
    let mut backoff = MIN_BACKOFF;
    loop {
        let started = Instant::now();
        let error = watch_once(client, namespace, &mut cache, updates)
            .await
            .err()
            .unwrap_or(PodWatchError::Disconnected);
        if !error.retryable() {
            return Err(error);
        }
        if matches!(error, PodWatchError::Expired) {
            cache.version = None;
        }
        if started.elapsed() >= OPEN_TIMEOUT {
            backoff = MIN_BACKOFF;
        }
        updates.send_modify(|state| state.status = PodWatchStatus::Stale(error));
        tokio::time::sleep(backoff).await;
        backoff = (backoff * 2).min(MAX_BACKOFF);
    }
}

async fn watch_once(
    client: &Client,
    namespace: Option<&str>,
    cache: &mut Cache,
    updates: &watch::Sender<PodWatchState>,
) -> Result<(), PodWatchError> {
    if cache.version.is_none() {
        let list = fetch_snapshot_scoped(client, namespace).await?;
        if list.types.kind != "PodList" || list.types.api_version != "v1" {
            return Err(PodWatchError::InvalidResponse);
        }
        let version = checked_version(list.metadata.resource_version)?;
        let mut pods = BTreeMap::new();
        for pod in list.items {
            let summary = checked_summary(pod, namespace)?;
            let key = pod_cache_key(&summary);
            if pods.insert(key, summary).is_some() {
                return Err(PodWatchError::InvalidResponse);
            }
        }
        *cache = Cache {
            pods,
            version: Some(version),
        };
        cache.publish(updates);
    }

    let version = cache
        .version
        .as_deref()
        .ok_or(PodWatchError::InvalidResponse)?;
    let request = Request::new(Pod::url_path(&(), namespace))
        .watch(&WatchParams::default().timeout(WATCH_SECONDS), version)
        .map_err(|_| PodWatchError::InvalidResponse)?;
    let response = watch_stream::open(client, request).await?;
    if !response.status().is_success() {
        return Err(status_error(response.status().as_u16()));
    }
    updates.send_modify(|state| state.status = PodWatchStatus::Live);
    watch_stream::read_events(response.into_body(), |line| {
        apply_event(line, namespace, cache, updates)
    })
    .await
}

fn apply_event(
    line: &[u8],
    namespace: Option<&str>,
    cache: &mut Cache,
    updates: &watch::Sender<PodWatchState>,
) -> Result<(), PodWatchError> {
    let event: WatchEvent<Pod> =
        serde_json::from_slice(line).map_err(|_| PodWatchError::InvalidResponse)?;
    let (mut pod, deleted) = match event {
        WatchEvent::Added(pod) | WatchEvent::Modified(pod) => (pod, false),
        WatchEvent::Deleted(pod) => (pod, true),
        WatchEvent::Bookmark(bookmark) => {
            cache.version = Some(checked_version(Some(bookmark.metadata.resource_version))?);
            return Ok(());
        }
        WatchEvent::Error(status)
            if status.code == 0 && matches!(status.reason.as_str(), "Expired" | "Gone") =>
        {
            return Err(PodWatchError::Expired);
        }
        WatchEvent::Error(status) => return Err(status_error(status.code)),
    };
    let version = checked_version(pod.metadata.resource_version.take())?;
    let summary = checked_summary(pod, namespace)?;
    let key = pod_cache_key(&summary);
    let changed = if deleted {
        cache.pods.remove(&key).is_some()
    } else if cache.pods.get(&key) != Some(&summary) {
        if cache.pods.len() >= MAX_PODS_SNAPSHOT && !cache.pods.contains_key(&key) {
            return Err(PodWatchError::TooManyPods);
        }
        cache.pods.insert(key, summary);
        true
    } else {
        false
    };
    cache.version = Some(version);
    if changed {
        cache.publish(updates);
    }
    Ok(())
}

fn checked_summary(
    pod: Pod,
    expected_namespace: Option<&str>,
) -> Result<PodSummary, PodWatchError> {
    let actual_ns = pod
        .metadata
        .namespace
        .as_deref()
        .filter(|ns| !ns.is_empty())
        .ok_or(PodWatchError::InvalidResponse)?
        .to_owned();
    if let Some(expected) = expected_namespace {
        if actual_ns != expected {
            return Err(PodWatchError::InvalidResponse);
        }
    } else if validate_namespace(&actual_ns).is_err() {
        return Err(PodWatchError::InvalidResponse);
    }
    if pod
        .metadata
        .uid
        .as_ref()
        .is_some_and(|uid| uid.len() > MAX_UID_BYTES)
        || pod
            .metadata
            .name
            .as_deref()
            .is_none_or(|name| !dns_subdomain(name))
    {
        return Err(PodWatchError::InvalidResponse);
    }
    let mut summary = summarize_pod(pod, &actual_ns)?;
    if summary.status.len() > MAX_STATUS_BYTES {
        summary.status =
            summary.status[..summary.status.floor_char_boundary(MAX_STATUS_BYTES)].into();
    }
    Ok(summary)
}

fn checked_version(version: Option<String>) -> Result<String, PodWatchError> {
    watch_stream::checked_version(version).ok_or(PodWatchError::InvalidResponse)
}

fn status_error(code: u16) -> PodWatchError {
    match code {
        0 => PodWatchError::InvalidResponse,
        401 => PodWatchError::Unauthorized,
        403 => PodWatchError::Forbidden,
        410 => PodWatchError::Expired,
        code => PodWatchError::Api(code),
    }
}

#[cfg(test)]
mod tests {
    use std::{collections::VecDeque, convert::Infallible, future, time::Duration};

    use http::{Method, Response, StatusCode};
    use http_body_util::{BodyExt, Either, Full, channel::Channel};
    use kube::client::Body;
    use tower::service_fn;

    use super::*;
    use crate::watch_stream::MAX_EVENT_BYTES;

    type FixtureBody = Either<Full<&'static [u8]>, Channel<&'static [u8]>>;

    const INITIAL: &[u8] = br#"{"apiVersion":"v1","kind":"PodList","metadata":{"resourceVersion":"10"},"items":[{"metadata":{"namespace":"team","name":"a"}}]}"#;
    const REPLACEMENT: &[u8] = br#"{"apiVersion":"v1","kind":"PodList","metadata":{"resourceVersion":"25"},"items":[{"metadata":{"namespace":"team","name":"c"}}]}"#;
    const EMPTY: &[u8] =
        br#"{"apiVersion":"v1","kind":"PodList","metadata":{"resourceVersion":"30"},"items":[]}"#;

    fn fixture(
        responses: impl IntoIterator<Item = (Option<&'static str>, StatusCode, FixtureBody)>,
    ) -> Client {
        let mut responses: VecDeque<_> = responses.into_iter().collect();
        Client::new(
            service_fn(move |request: http::Request<Body>| {
                let (version, status, body) = responses.pop_front().expect("unexpected request");
                assert_eq!(request.method(), Method::GET);
                assert_eq!(request.uri().path(), "/api/v1/namespaces/team/pods");
                let query = request.uri().query().unwrap();
                if let Some(version) = version {
                    assert_eq!(
                        query,
                        format!(
                            "&watch=true&timeoutSeconds=30&allowWatchBookmarks=true&resourceVersion={version}"
                        )
                    );
                } else {
                    assert_eq!(query, "&limit=500");
                }
                future::ready(Ok::<_, Infallible>(
                    Response::builder()
                        .status(status)
                        .body(body.map_frame(|frame| frame.map_data(Into::into)))
                        .unwrap(),
                ))
            }),
            "team",
        )
    }

    async fn observed(
        receiver: &mut watch::Receiver<PodWatchState>,
        matches: impl FnMut(&PodWatchState) -> bool,
    ) -> PodWatchState {
        tokio::time::timeout(Duration::from_secs(3), receiver.wait_for(matches))
            .await
            .expect("watch state timed out")
            .expect("watch stopped early")
            .clone()
    }

    #[tokio::test(start_paused = true)]
    async fn applies_events_resumes_at_bookmark_and_relists_expired_versions() {
        let (mut stream, body) = Channel::new(2);
        let (mut expired, expired_body) = Channel::new(1);
        let (mut last, last_body) = Channel::new(1);
        let client = fixture([
            (None, StatusCode::OK, Either::Left(Full::new(INITIAL))),
            (Some("10"), StatusCode::OK, Either::Right(body)),
            (
                Some("14"),
                StatusCode::GONE,
                Either::Left(Full::new(&b"private status"[..])),
            ),
            (None, StatusCode::OK, Either::Left(Full::new(REPLACEMENT))),
            (Some("25"), StatusCode::OK, Either::Right(expired_body)),
            (None, StatusCode::OK, Either::Left(Full::new(EMPTY))),
            (Some("30"), StatusCode::OK, Either::Right(last_body)),
        ]);
        let (updates, mut receiver) = watch::channel(PodWatchState::default());
        let task = tokio::spawn(async move { watch_pods(&client, updates).await });
        let state = observed(&mut receiver, |state| {
            matches!(state.status, PodWatchStatus::Live)
        })
        .await;
        assert_eq!(state.pods[0].name, "a");

        stream
            .send_data(br#"{"type":"ADDED","object":{"metadata":{"namespace":"team","name":"b","#)
            .await
            .unwrap();
        stream
            .send_data(b"\"resourceVersion\":\"11\"}}}\n")
            .await
            .unwrap();
        let state = observed(&mut receiver, |state| state.pods.len() == 2).await;
        assert_eq!(state.pods[1].name, "b");
        stream.send_data(concat!(
            r#"{"type":"MODIFIED","object":{"metadata":{"namespace":"team","name":"a","resourceVersion":"12"},"status":{"phase":"Running"}}}"#, "\n"
        ).as_bytes()).await.unwrap();
        observed(&mut receiver, |state| state.pods[0].status == "Running").await;
        stream.send_data(concat!(
            r#"{"type":"DELETED","object":{"metadata":{"namespace":"team","name":"b","resourceVersion":"13"}}}"#, "\n"
        ).as_bytes()).await.unwrap();
        observed(&mut receiver, |state| state.pods.len() == 1).await;
        stream.send_data(concat!(
            r#"{"type":"BOOKMARK","object":{"apiVersion":"v1","kind":"Pod","metadata":{"resourceVersion":"14"}}}"#, "\n",
            r#"{"type":"MODIFIED","object":"partial"#
        ).as_bytes()).await.unwrap();
        drop(stream);

        let state = observed(&mut receiver, |state| {
            matches!(
                state.status,
                PodWatchStatus::Stale(PodWatchError::Disconnected)
            )
        })
        .await;
        assert_eq!(state.pods[0].status, "Running");
        let state = observed(&mut receiver, |state| {
            matches!(state.status, PodWatchStatus::Stale(PodWatchError::Expired))
        })
        .await;
        assert_eq!(state.pods[0].name, "a");
        observed(&mut receiver, |state| {
            matches!(state.status, PodWatchStatus::Live)
                && state.pods.first().is_some_and(|pod| pod.name == "c")
        })
        .await;
        expired
            .send_data(
                concat!(
                    r#"{"type":"ERROR","object":{"code":410,"message":"private watch status"}}"#,
                    "\n"
                )
                .as_bytes(),
            )
            .await
            .unwrap();
        observed(&mut receiver, |state| {
            matches!(state.status, PodWatchStatus::Stale(PodWatchError::Expired))
        })
        .await;
        observed(&mut receiver, |state| {
            matches!(state.status, PodWatchStatus::Live) && state.pods.is_empty()
        })
        .await;
        drop(receiver);
        tokio::time::timeout(Duration::from_secs(1), task)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        assert!(last.send_data(b"closed").await.is_err());
    }

    #[tokio::test]
    async fn publishes_terminal_denial_and_keeps_the_snapshot() {
        let client = fixture([
            (None, StatusCode::OK, Either::Left(Full::new(INITIAL))),
            (
                Some("10"),
                StatusCode::FORBIDDEN,
                Either::Left(Full::new(&b"private status"[..])),
            ),
        ]);
        let (updates, receiver) = watch::channel(PodWatchState::default());
        let error = watch_pods(&client, updates).await.unwrap_err();
        assert!(matches!(error, PodWatchError::Forbidden));
        let state = receiver.borrow();
        assert!(matches!(
            state.status,
            PodWatchStatus::Failed(PodWatchError::Forbidden)
        ));
        assert_eq!(state.pods[0].name, "a");
        assert!(!format!("{state:?}").contains("private status"));
    }

    #[tokio::test]
    async fn rejects_incomplete_lists_oversized_frames_and_foreign_events() {
        const PARTIAL: &[u8] = br#"{"apiVersion":"v1","kind":"PodList","metadata":{"resourceVersion":"10","remainingItemCount":1},"items":[]}"#;
        let client = fixture([(None, StatusCode::OK, Either::Left(Full::new(PARTIAL)))]);
        let (updates, _receiver) = watch::channel(PodWatchState::default());
        assert!(matches!(
            watch_pods(&client, updates).await,
            Err(PodWatchError::Snapshot(PodListError::SnapshotTooLarge))
        ));

        let (updates, _receiver) = watch::channel(PodWatchState::default());
        let mut cache = Cache::default();
        let oversized = Body::from(vec![b'a'; MAX_EVENT_BYTES + 1]);
        assert!(matches!(
            watch_stream::read_events(oversized, |line| apply_event(
                line,
                Some("team"),
                &mut cache,
                &updates
            ))
            .await,
            Err(PodWatchError::FrameTooLarge)
        ));
        assert!(matches!(
            apply_event(
                br#"{"type":"ADDED","object":{"metadata":{"namespace":"other","name":"a","resourceVersion":"10"}}}"#,
                Some("team"),
                &mut cache,
                &updates,
            ),
            Err(PodWatchError::InvalidResponse)
        ));
        assert!(cache.pods.is_empty());

        for index in 0..MAX_PODS_SNAPSHOT {
            let name = format!("existing-{index}");
            cache.pods.insert(
                format!("team/{name}"),
                PodSummary {
                    name,
                    uid: None,
                    namespace: "team".into(),
                    status: "Running".into(),
                    restarts: 0,
                },
            );
        }
        assert!(matches!(
            apply_event(
                br#"{"type":"ADDED","object":{"metadata":{"namespace":"team","name":"extra","resourceVersion":"11"}}}"#,
                Some("team"),
                &mut cache,
                &updates,
            ),
            Err(PodWatchError::TooManyPods)
        ));
        assert_eq!(cache.pods.len(), MAX_PODS_SNAPSHOT);
        assert!(cache.version.is_none());
    }
}
