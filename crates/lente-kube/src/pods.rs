use std::time::Duration;

use http_body_util::{BodyExt, LengthLimitError, Limited};
use k8s_openapi::api::core::v1::Pod;
use kube::{
    Client, Config,
    api::{ListParams, ObjectList, Request, Resource},
};
use thiserror::Error;

use crate::kubeconfig::has_credential_command;

const MAX_PODS: u32 = 500;
const MAX_RESPONSE_BYTES: usize = 8 * 1024 * 1024;
const REQUEST_TIMEOUT: Duration = Duration::from_secs(10);

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PodSummary {
    pub name: String,
    pub namespace: String,
    pub status: String,
    pub restarts: u32,
}

#[derive(Debug, Error)]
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

pub async fn list_pods(mut config: Config) -> Result<Vec<PodSummary>, PodListError> {
    let namespace = config.default_namespace.clone();
    if namespace.is_empty()
        || namespace.len() > 63
        || namespace.starts_with('-')
        || namespace.ends_with('-')
        || !namespace
            .bytes()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == b'-')
    {
        return Err(PodListError::InvalidNamespace);
    }
    if has_credential_command(&config.auth_info) {
        return Err(PodListError::CredentialCommandRequiresApproval);
    }
    config.default_retry = false;
    let client = Client::try_from(config).map_err(|err| match err {
        kube::Error::Auth(_) => PodListError::Credentials,
        kube::Error::ProxyProtocolUnsupported { .. }
        | kube::Error::ProxyProtocolDisabled { .. } => PodListError::UnsupportedProxy,
        _ => PodListError::ClientSetup,
    })?;

    let request = Request::new(Pod::url_path(&(), Some(&namespace)))
        .list(&ListParams::default().limit(MAX_PODS))
        .map_err(|_| PodListError::InvalidNamespace)?;

    let bytes = tokio::time::timeout(REQUEST_TIMEOUT, async {
        let response = client
            .send(request.map(Into::into))
            .await
            .map_err(|err| match err {
                kube::Error::Auth(_) => PodListError::Credentials,
                _ => PodListError::Connection,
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

    decode_snapshot(&bytes, &namespace)
}

fn decode_snapshot(bytes: &[u8], namespace: &str) -> Result<Vec<PodSummary>, PodListError> {
    let list: ObjectList<Pod> =
        serde_json::from_slice(bytes).map_err(|_| PodListError::InvalidResponse)?;
    // simplify: one page per snapshot. Use bounded continuation requests if larger namespaces are needed.
    if list.items.len() > MAX_PODS as usize
        || list
            .metadata
            .continue_
            .is_some_and(|token| !token.is_empty())
    {
        return Err(PodListError::SnapshotTooLarge);
    }
    let mut pods = list
        .items
        .into_iter()
        .map(|pod| {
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
            let containers = status
                .init_container_statuses
                .iter()
                .flatten()
                .chain(status.container_statuses.iter().flatten());
            let reason = status
                .reason
                .as_deref()
                .filter(|reason| !reason.is_empty())
                .or_else(|| {
                    containers
                        .clone()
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
                        .min_by_key(|reason| {
                            matches!(*reason, "ContainerCreating" | "PodInitializing")
                        })
                });
            let restarts = containers
                .chain(status.ephemeral_container_statuses.iter().flatten())
                .map(|container| u32::try_from(container.restart_count).unwrap_or_default())
                .fold(0, u32::saturating_add);
            Ok(PodSummary {
                name,
                namespace: namespace.into(),
                status: reason
                    .or(status.phase.as_deref())
                    .unwrap_or("Unknown")
                    .into(),
                restarts,
            })
        })
        .collect::<Result<Vec<_>, _>>()?;
    pods.sort_unstable_by(|left, right| left.name.cmp(&right.name));
    Ok(pods)
}

#[cfg(test)]
mod tests {
    use super::{PodListError, decode_snapshot};

    #[test]
    fn reports_pod_and_container_reasons_before_phase() {
        let result = decode_snapshot(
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
            decode_snapshot(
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
