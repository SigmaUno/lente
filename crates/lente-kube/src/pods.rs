use std::time::Duration;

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
    resources::{dns_subdomain, valid_resource_uid, validate_namespace},
};

pub(crate) const MAX_PODS: u32 = 500;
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
    let namespace = client.default_namespace();
    let request = Request::new(Pod::url_path(&(), Some(namespace)))
        .list(&ListParams::default().limit(MAX_PODS))
        .map_err(|_| PodListError::InvalidNamespace)?;

    let bytes = tokio::time::timeout(REQUEST_TIMEOUT, async {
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
        Limited::new(response.into_body(), MAX_RESPONSE_BYTES)
            .collect()
            .await
            .map(|body| body.to_bytes())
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

    decode_snapshot(&bytes)
}

fn decode_snapshot(bytes: &[u8]) -> Result<ObjectList<Pod>, PodListError> {
    let list: ObjectList<Pod> =
        serde_json::from_slice(bytes).map_err(|_| PodListError::InvalidResponse)?;
    // simplify: one page per snapshot. Use bounded continuation requests if larger namespaces are needed.
    if list.items.len() > MAX_PODS as usize
        || list
            .metadata
            .continue_
            .as_ref()
            .is_some_and(|token| !token.is_empty())
    {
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
    use super::{PodListError, PodSummary, decode_snapshot, summaries};

    fn decode_summaries(bytes: &[u8], namespace: &str) -> Result<Vec<PodSummary>, PodListError> {
        summaries(decode_snapshot(bytes)?, namespace)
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
