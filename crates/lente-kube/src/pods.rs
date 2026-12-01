use std::{collections::HashSet, time::Duration};

use http_body_util::{BodyExt, LengthLimitError, Limited};
use k8s_openapi::{
    api::core::v1::{Pod, PodStatus},
    apimachinery::pkg::apis::meta::v1::OwnerReference,
};
use kube::{
    Client, Config,
    api::{ListParams, ObjectList, Request, Resource},
};
use thiserror::Error;

use crate::{
    kubeconfig::{ExecTrustError, credential_refresh_error, has_credential_command},
    resources::{
        MAX_PAGES, MAX_TOTAL_ITEMS, dns_subdomain, valid_resource_uid, validate_continue_token,
        validate_namespace,
    },
    watch_stream::checked_version,
};

pub(crate) const MAX_PODS: u32 = 500;
pub(crate) const MAX_PODS_SNAPSHOT: usize = MAX_TOTAL_ITEMS;
const MAX_RESPONSE_BYTES: usize = 8 * 1024 * 1024;
const REQUEST_TIMEOUT: Duration = Duration::from_secs(10);

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PodSummary {
    pub name: String,
    pub uid: Option<String>,
    pub namespace: String,
    pub status: String,
    pub restarts: u32,
}

#[derive(Debug, Error, Clone, Copy)]
pub enum PodListError {
    #[error("Enter a valid Kubernetes namespace name.")]
    InvalidNamespace,
    #[error(
        "This context requires a credential command. Select a context with static credentials."
    )]
    CredentialCommandRequiresApproval,
    #[error("The configured proxy is unsupported. Check the proxy settings for this context.")]
    UnsupportedProxy,
    #[error("Could not configure the Kubernetes client. Check the server URL and TLS settings.")]
    ClientSetup,
    #[error("Could not load the configured Kubernetes credentials. Check the selected context.")]
    Credentials,
    #[error("Could not refresh Kubernetes credentials. {0}")]
    CredentialRefresh(ExecTrustError),
    #[error("The pod list request timed out. Check cluster connectivity and retry.")]
    Timeout,
    #[error("Could not reach the Kubernetes API. Check cluster connectivity and TLS settings.")]
    Connection,
    #[error("The Kubernetes API rejected the credentials. Refresh them and retry.")]
    Unauthorized,
    #[error(
        "Permission denied. The selected credentials need permission to list pods in this namespace."
    )]
    Forbidden,
    #[error(
        "The Kubernetes API could not find the namespace or pods endpoint. Check the namespace and server URL."
    )]
    NotFound,
    #[error("The Kubernetes API is rate limiting pod requests. Wait briefly and retry.")]
    RateLimited,
    #[error(
        "The Kubernetes API returned HTTP {0} while listing pods. Check the cluster and retry."
    )]
    Api(u16),
    #[error("The Kubernetes API returned an invalid pod list. Check the server URL.")]
    InvalidResponse,
    #[error("The pod snapshot exceeded its size limit. Choose a smaller namespace.")]
    SnapshotTooLarge,
}

pub async fn list_pods(config: Config) -> Result<Vec<PodSummary>, PodListError> {
    list_with_client(&pod_client(config)?).await
}

pub(crate) fn pod_client(mut config: Config) -> Result<Client, PodListError> {
    validate_namespace(&config.default_namespace).map_err(|_| PodListError::InvalidNamespace)?;
    if has_credential_command(&config.auth_info) {
        return Err(PodListError::CredentialCommandRequiresApproval);
    }
    config.default_retry = false;
    Client::try_from(config).map_err(|err| match err {
        kube::Error::Auth(_) => PodListError::Credentials,
        kube::Error::ProxyProtocolUnsupported { .. }
        | kube::Error::ProxyProtocolDisabled { .. } => PodListError::UnsupportedProxy,
        _ => PodListError::ClientSetup,
    })
}

pub(crate) async fn list_with_client(client: &Client) -> Result<Vec<PodSummary>, PodListError> {
    summaries(fetch_snapshot(client).await?, client.default_namespace())
}

pub(crate) async fn fetch_snapshot(client: &Client) -> Result<ObjectList<Pod>, PodListError> {
    fetch_snapshot_scoped(client, Some(client.default_namespace())).await
}

pub(crate) async fn fetch_snapshot_scoped(
    client: &Client,
    namespace: Option<&str>,
) -> Result<ObjectList<Pod>, PodListError> {
    let mut params = ListParams::default().limit(MAX_PODS);
    let mut resource_version: Option<Option<String>> = None;
    let mut tokens = HashSet::new();
    let mut remaining_bytes = MAX_RESPONSE_BYTES;
    let mut combined: Option<ObjectList<Pod>> = None;

    for _ in 0..MAX_PAGES {
        let request = Request::new(Pod::url_path(&(), namespace))
            .list(&params)
            .map_err(|_| PodListError::InvalidNamespace)?;

        let (status, bytes) = tokio::time::timeout(REQUEST_TIMEOUT, async {
            let response = client
                .send(request.map(Into::into))
                .await
                .map_err(|err| match err {
                    kube::Error::Auth(_) => PodListError::Credentials,
                    err => credential_refresh_error(&err)
                        .map_or(PodListError::Connection, PodListError::CredentialRefresh),
                })?;
            let status = response.status();
            if !status.is_success() {
                return Err(match status.as_u16() {
                    401 => PodListError::Unauthorized,
                    403 => PodListError::Forbidden,
                    404 => PodListError::NotFound,
                    429 => PodListError::RateLimited,
                    code => PodListError::Api(code),
                });
            }
            Limited::new(response.into_body(), remaining_bytes)
                .collect()
                .await
                .map(|body| (status, body.to_bytes()))
                .map_err(|err| {
                    if err.is::<LengthLimitError>() {
                        PodListError::SnapshotTooLarge
                    } else {
                        PodListError::Connection
                    }
                })
        })
        .await
        .map_err(|_| PodListError::Timeout)??;

        remaining_bytes -= bytes.len();
        let page = decode_page(&bytes)?;
        let token = page
            .metadata
            .continue_
            .clone()
            .filter(|token| !token.is_empty());
        let remaining = usize::try_from(page.metadata.remaining_item_count.unwrap_or(0))
            .map_err(|_| PodListError::InvalidResponse)?;
        let loaded = combined.as_ref().map_or(0, |list| list.items.len()) + page.items.len();
        if status != http::StatusCode::OK
            || loaded > MAX_PODS_SNAPSHOT
            || remaining > MAX_PODS_SNAPSHOT - loaded
            || (remaining > 0 && token.is_none())
        {
            return Err(PodListError::SnapshotTooLarge);
        }

        let version = page
            .metadata
            .resource_version
            .clone()
            .filter(|version| !version.is_empty());
        if let Some(version) = &version
            && checked_version(Some(version.clone())).is_none()
        {
            return Err(PodListError::InvalidResponse);
        }
        match &resource_version {
            None => resource_version = Some(version),
            Some(expected) if expected != &version => return Err(PodListError::InvalidResponse),
            Some(_) => {}
        }

        match &mut combined {
            None => combined = Some(page),
            Some(list) => list.items.extend(page.items),
        }

        let Some(token) = token else {
            let mut list = combined.expect("at least one page loaded");
            list.metadata.continue_ = None;
            list.metadata.remaining_item_count = None;
            return Ok(list);
        };
        if !validate_continue_token(&token, &mut tokens) {
            return Err(PodListError::InvalidResponse);
        }
        if loaded == MAX_PODS_SNAPSHOT || remaining_bytes == 0 {
            return Err(PodListError::SnapshotTooLarge);
        }
        params = ListParams::default().limit(MAX_PODS).continue_token(&token);
    }

    Err(PodListError::SnapshotTooLarge)
}

fn decode_page(bytes: &[u8]) -> Result<ObjectList<Pod>, PodListError> {
    let list: ObjectList<Pod> =
        serde_json::from_slice(bytes).map_err(|_| PodListError::InvalidResponse)?;
    if list.items.len() > MAX_PODS as usize {
        return Err(PodListError::SnapshotTooLarge);
    }
    Ok(list)
}

fn summaries(list: ObjectList<Pod>, namespace: &str) -> Result<Vec<PodSummary>, PodListError> {
    let mut pods = list
        .items
        .into_iter()
        .map(|pod| summarize_pod(pod, namespace))
        .collect::<Result<Vec<_>, _>>()?;
    pods.sort_unstable_by(|left, right| left.name.cmp(&right.name));
    Ok(pods)
}

pub(crate) fn summarize_pod(pod: Pod, namespace: &str) -> Result<PodSummary, PodListError> {
    if pod
        .metadata
        .namespace
        .as_deref()
        .is_some_and(|declared| declared != namespace)
    {
        return Err(PodListError::InvalidResponse);
    }
    let name = pod
        .metadata
        .name
        .filter(|name| !name.is_empty())
        .ok_or(PodListError::InvalidResponse)?;
    let status = pod.status.unwrap_or_default();
    let restarts = status
        .init_container_statuses
        .iter()
        .flatten()
        .chain(status.container_statuses.iter().flatten())
        .chain(status.ephemeral_container_statuses.iter().flatten())
        .map(|container| u32::try_from(container.restart_count).unwrap_or_default())
        .fold(0, u32::saturating_add);
    Ok(PodSummary {
        name,
        uid: pod.metadata.uid.filter(|uid| !uid.is_empty()),
        namespace: namespace.into(),
        status: pod_status(&status).into(),
        restarts,
    })
}

pub(crate) fn pod_controller(
    references: Option<&[OwnerReference]>,
) -> Result<Option<(&'static str, &'static str, &OwnerReference)>, ()> {
    let mut controllers = references
        .unwrap_or_default()
        .iter()
        .filter(|reference| reference.controller == Some(true));
    let Some(controller) = controllers.next() else {
        return Ok(None);
    };
    if controllers.next().is_some()
        || !dns_subdomain(&controller.name)
        || !valid_resource_uid(&controller.uid)
    {
        return Err(());
    }
    let (api_version, kind) = match (controller.api_version.as_str(), controller.kind.as_str()) {
        ("apps/v1", "ReplicaSet") => ("apps/v1", "ReplicaSet"),
        ("apps/v1", "DaemonSet") => ("apps/v1", "DaemonSet"),
        ("apps/v1", "StatefulSet") => ("apps/v1", "StatefulSet"),
        ("batch/v1", "Job") => ("batch/v1", "Job"),
        ("v1", "ReplicationController") => ("v1", "ReplicationController"),
        _ => return Err(()),
    };
    Ok(Some((api_version, kind, controller)))
}

pub(crate) fn pod_status(status: &PodStatus) -> &str {
    status
        .reason
        .as_deref()
        .filter(|reason| !reason.is_empty())
        .or_else(|| {
            status
                .init_container_statuses
                .iter()
                .flatten()
                .chain(status.container_statuses.iter().flatten())
                .filter_map(|container| {
                    let state = container.state.as_ref()?;
                    state
                        .waiting
                        .as_ref()
                        .and_then(|waiting| waiting.reason.as_deref())
                        .or_else(|| {
                            state
                                .terminated
                                .as_ref()
                                .filter(|terminated| terminated.exit_code != 0)
                                .and_then(|terminated| terminated.reason.as_deref())
                        })
                })
                .filter(|reason| !reason.is_empty())
                .min_by_key(|reason| matches!(*reason, "ContainerCreating" | "PodInitializing"))
        })
        .or(status.phase.as_deref())
        .unwrap_or("Unknown")
}

#[cfg(test)]
mod tests {
    use std::{
        collections::VecDeque,
        convert::Infallible,
        sync::{Arc, Mutex},
    };

    use http::{Request, Response, StatusCode};
    use kube::{Client, client::Body};
    use tower::service_fn;

    use super::{PodListError, PodSummary, decode_page, list_with_client, summaries};

    fn decode_summaries(bytes: &[u8], namespace: &str) -> Result<Vec<PodSummary>, PodListError> {
        summaries(decode_page(bytes)?, namespace)
    }

    fn sequence_fixture(
        namespace: &'static str,
        responses: Vec<(&'static str, StatusCode, &'static [u8])>,
    ) -> Client {
        let queue = Arc::new(Mutex::new(VecDeque::from(responses)));
        Client::new(
            service_fn(move |request: Request<Body>| {
                let queue = Arc::clone(&queue);
                async move {
                    let (expected_query, status, body) = queue
                        .lock()
                        .unwrap()
                        .pop_front()
                        .expect("unexpected request");
                    assert_eq!(
                        request.uri().path(),
                        format!("/api/v1/namespaces/{namespace}/pods")
                    );
                    assert_eq!(request.uri().query().unwrap_or_default(), expected_query);
                    Ok::<_, Infallible>(
                        Response::builder()
                            .status(status)
                            .body(Body::from(body.to_vec()))
                            .unwrap(),
                    )
                }
            }),
            namespace,
        )
    }

    #[tokio::test]
    async fn paginates_pod_snapshots_and_rejects_expired_or_skewed_pages() {
        let client = sequence_fixture(
            "team",
            vec![
                (
                    "&limit=500",
                    StatusCode::OK,
                    br#"{"apiVersion":"v1","kind":"PodList","metadata":{"resourceVersion":"7","continue":"next","remainingItemCount":1},"items":[{"metadata":{"name":"zeta","namespace":"team"}}]}"#,
                ),
                (
                    "&limit=500&continue=next",
                    StatusCode::OK,
                    br#"{"apiVersion":"v1","kind":"PodList","metadata":{"resourceVersion":"7"},"items":[{"metadata":{"name":"alpha","namespace":"team"}}]}"#,
                ),
            ],
        );
        let pods = list_with_client(&client).await.unwrap();
        assert_eq!(
            pods.iter().map(|pod| pod.name.as_str()).collect::<Vec<_>>(),
            ["alpha", "zeta"]
        );

        let expired = sequence_fixture(
            "team",
            vec![
                (
                    "&limit=500",
                    StatusCode::OK,
                    br#"{"apiVersion":"v1","kind":"PodList","metadata":{"resourceVersion":"7","continue":"next"},"items":[]}"#,
                ),
                (
                    "&limit=500&continue=next",
                    StatusCode::GONE,
                    br#"{"message":"expired"}"#,
                ),
            ],
        );
        assert!(matches!(
            list_with_client(&expired).await,
            Err(PodListError::Api(410))
        ));

        let skewed = sequence_fixture(
            "team",
            vec![
                (
                    "&limit=500",
                    StatusCode::OK,
                    br#"{"apiVersion":"v1","kind":"PodList","metadata":{"resourceVersion":"7","continue":"next"},"items":[]}"#,
                ),
                (
                    "&limit=500&continue=next",
                    StatusCode::OK,
                    br#"{"apiVersion":"v1","kind":"PodList","metadata":{"resourceVersion":"8"},"items":[]}"#,
                ),
            ],
        );
        assert!(matches!(
            list_with_client(&skewed).await,
            Err(PodListError::InvalidResponse)
        ));
    }

    #[test]
    fn reports_pod_and_container_reasons_before_phase() {
        let result = decode_summaries(
            br#"{"items":[
            {"metadata":{"name":"crashing"},"status":{"phase":"Running","containerStatuses":[
                {"name":"starting","image":"app","imageID":"","ready":false,"restartCount":0,
                    "state":{"waiting":{"reason":"ContainerCreating"}}},
                {"name":"app","image":"app","imageID":"","ready":false,"restartCount":3,
                    "state":{"waiting":{"reason":"CrashLoopBackOff"}}}
            ]}},
            {"metadata":{"name":"pulling"},"status":{"phase":"Running","containerStatuses":[
                {"name":"app","image":"app","imageID":"","ready":false,"restartCount":0,
                    "state":{"waiting":{"reason":"ImagePullBackOff"}}}
            ]}},
            {"metadata":{"name":"evicted"},"status":{"phase":"Failed","reason":"Evicted"}}
        ]}"#,
            "test-namespace",
        )
        .unwrap();
        let summaries: Vec<_> = result
            .iter()
            .map(|pod| (pod.name.as_str(), pod.status.as_str(), pod.restarts))
            .collect();
        assert_eq!(
            summaries,
            [
                ("crashing", "CrashLoopBackOff", 3),
                ("evicted", "Evicted", 0),
                ("pulling", "ImagePullBackOff", 0),
            ]
        );
    }

    #[test]
    fn rejects_pods_outside_the_requested_namespace() {
        assert!(matches!(
            decode_summaries(
                br#"{"items":[
                {"metadata":{"name":"in-scope","namespace":"test-namespace"}},
                {"metadata":{"name":"out-of-scope","namespace":"other"}}
            ]}"#,
                "test-namespace",
            ),
            Err(PodListError::InvalidResponse)
        ));
    }
}
