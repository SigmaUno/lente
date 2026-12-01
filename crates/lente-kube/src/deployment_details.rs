use std::{collections::HashMap, fmt};

use k8s_openapi::{
    api::{
        apps::v1::{Deployment, ReplicaSet},
        core::v1::Pod,
    },
    apimachinery::pkg::apis::meta::v1::{ObjectMeta, OwnerReference},
    serde::Deserialize,
};
use kube::{
    Client, Config,
    api::{GetParams, Request, Resource},
};
use serde_json::Value;
use thiserror::Error;

use crate::{
    pods::pod_status,
    resources::{
        DeploymentSummary, ResourceListError, client, deployment_summary, dns_subdomain, list,
        manifest_yaml, request_json, valid_resource_uid, validate_namespace,
    },
};

#[derive(Clone)]
pub struct DeploymentDetails {
    pub summary: DeploymentSummary,
    pub uid: String,
    pub yaml: String,
    pub pods: Vec<OwnedPodSummary>,
    pub pods_error: Option<String>,
}

impl fmt::Debug for DeploymentDetails {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("DeploymentDetails").finish_non_exhaustive()
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OwnedPodSummary {
    pub name: String,
    pub namespace: String,
    pub uid: String,
    pub replica_set: String,
    pub status: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeploymentSelection {
    pub name: String,
    pub namespace: String,
    pub uid: String,
}

#[derive(Debug, Error)]
pub enum DeploymentDetailsError {
    #[error("Select a valid Kubernetes Deployment name.")]
    InvalidName,
    #[error("Select a Deployment with a valid UID in the active namespace.")]
    InvalidSelection,
    #[error("The Kubernetes API returned a Deployment that did not match the requested identity.")]
    InvalidIdentity,
    #[error(
        "Permission denied. The selected credentials need permission to get deployments in this namespace."
    )]
    Forbidden,
    #[error(
        "The selected Deployment was not found in this namespace. Refresh the deployment list."
    )]
    NotFound,
    #[error("Could not render the Deployment manifest within its size limit.")]
    Manifest,
    #[error(transparent)]
    Request(#[from] ResourceListError),
}

pub async fn describe_deployment(
    config: Config,
    name: &str,
) -> Result<DeploymentDetails, DeploymentDetailsError> {
    describe(&client(config)?, name).await
}

pub async fn describe_selected_deployment(
    config: Config,
    selection: &DeploymentSelection,
) -> Result<DeploymentDetails, DeploymentDetailsError> {
    describe_selected(&client(config)?, selection).await
}

pub(crate) async fn describe_selected(
    client: &Client,
    selection: &DeploymentSelection,
) -> Result<DeploymentDetails, DeploymentDetailsError> {
    validate_selection(client, selection)?;
    describe_with_uid(client, &selection.name, Some(&selection.uid)).await
}

pub(crate) fn validate_selection(
    client: &Client,
    selection: &DeploymentSelection,
) -> Result<(), DeploymentDetailsError> {
    if client.default_namespace() != selection.namespace || !valid_resource_uid(&selection.uid) {
        return Err(DeploymentDetailsError::InvalidSelection);
    }
    Ok(())
}

pub(crate) async fn describe(
    client: &Client,
    name: &str,
) -> Result<DeploymentDetails, DeploymentDetailsError> {
    describe_with_uid(client, name, None).await
}

async fn describe_with_uid(
    client: &Client,
    name: &str,
    expected_uid: Option<&str>,
) -> Result<DeploymentDetails, DeploymentDetailsError> {
    let namespace = client.default_namespace();
    let (manifest, deployment) = read_deployment(client, name, expected_uid).await?;
    let uid = deployment
        .metadata
        .uid
        .clone()
        .ok_or(DeploymentDetailsError::InvalidIdentity)?;
    let yaml = manifest_yaml(&manifest).ok_or(DeploymentDetailsError::Manifest)?;
    let summary = deployment_summary(deployment);

    let (pods, pods_error) = match pod_summaries(client, namespace, name, &uid).await {
        Ok(pods) => (pods, None),
        Err(err) => (
            Vec::new(),
            Some(format!("Could not load pods for this Deployment. {err}")),
        ),
    };
    Ok(DeploymentDetails {
        summary,
        uid,
        yaml,
        pods,
        pods_error,
    })
}

pub(crate) async fn read_deployment(
    client: &Client,
    name: &str,
    expected_uid: Option<&str>,
) -> Result<(Value, Deployment), DeploymentDetailsError> {
    let namespace = client.default_namespace();
    validate_namespace(namespace)?;
    if !dns_subdomain(name) {
        return Err(DeploymentDetailsError::InvalidName);
    }
    let request = Request::new(Deployment::url_path(&(), Some(namespace)))
        .get(name, &GetParams::default())
        .map_err(|_| DeploymentDetailsError::InvalidName)?;
    let manifest: Value = request_json(client, request, "deployments")
        .await
        .map_err(|err| match err {
            ResourceListError::Api { status: 403, .. } => DeploymentDetailsError::Forbidden,
            ResourceListError::Api { status: 404, .. } => DeploymentDetailsError::NotFound,
            err => err.into(),
        })?;
    let deployment = Deployment::deserialize(&manifest)
        .map_err(|_| ResourceListError::InvalidResponse("deployments"))?;
    if deployment.metadata.name.as_deref() != Some(name)
        || deployment.metadata.namespace.as_deref() != Some(namespace)
    {
        return Err(DeploymentDetailsError::InvalidIdentity);
    }
    if !object_uid(&deployment.metadata)
        .is_some_and(|uid| expected_uid.is_none_or(|expected| expected == uid))
    {
        return Err(DeploymentDetailsError::InvalidIdentity);
    }
    Ok((manifest, deployment))
}

pub(crate) async fn owned_pods(
    client: &Client,
    namespace: &str,
    deployment: &str,
    deployment_uid: &str,
) -> Result<Vec<(Pod, String)>, ResourceListError> {
    let sets = list::<ReplicaSet>(client, Some(namespace)).await?;
    let mut owned = HashMap::new();
    for set in sets {
        if controller(&set.metadata, "Deployment")
            .is_some_and(|owner| owner.uid == deployment_uid && owner.name == deployment)
        {
            let uid = object_uid(&set.metadata)
                .ok_or(ResourceListError::InvalidResponse("replicasets"))?
                .to_owned();
            let name = set.metadata.name.unwrap_or_default();
            if owned.insert(uid, name).is_some() {
                return Err(ResourceListError::InvalidResponse("replicasets"));
            }
        }
    }
    if owned.is_empty() {
        return Ok(Vec::new());
    }
    Ok(list::<Pod>(client, Some(namespace))
        .await?
        .into_iter()
        .filter_map(|pod| {
            let owner = controller(&pod.metadata, "ReplicaSet")?;
            let replica_set = owned.get(&owner.uid)?;
            (replica_set == &owner.name).then(|| (pod, replica_set.clone()))
        })
        .collect())
}

async fn pod_summaries(
    client: &Client,
    namespace: &str,
    deployment: &str,
    deployment_uid: &str,
) -> Result<Vec<OwnedPodSummary>, ResourceListError> {
    owned_pods(client, namespace, deployment, deployment_uid)
        .await?
        .into_iter()
        .map(|(pod, replica_set)| {
            let Some(uid) = object_uid(&pod.metadata).map(str::to_owned) else {
                return Err(ResourceListError::InvalidResponse("pods"));
            };
            Ok(OwnedPodSummary {
                name: pod.metadata.name.unwrap_or_default(),
                namespace: pod.metadata.namespace.unwrap_or_default(),
                uid,
                replica_set,
                status: pod_status(&pod.status.unwrap_or_default()).into(),
            })
        })
        .collect()
}

fn controller<'a>(metadata: &'a ObjectMeta, kind: &str) -> Option<&'a OwnerReference> {
    metadata.owner_references.as_deref()?.iter().find(|owner| {
        owner.controller == Some(true) && owner.api_version == "apps/v1" && owner.kind == kind
    })
}

fn object_uid(metadata: &ObjectMeta) -> Option<&str> {
    metadata
        .uid
        .as_deref()
        .filter(|uid| !uid.is_empty() && !uid.chars().any(|c| c.is_whitespace() || c.is_control()))
}

#[cfg(test)]
mod tests {
    use std::{collections::VecDeque, convert::Infallible, future};

    use http::{Method, Request, Response, StatusCode};
    use kube::client::Body;
    use serde_json::json;
    use tower::service_fn;

    use super::*;

    const DEPLOYMENT_PATH: &str = "/apis/apps/v1/namespaces/team/deployments/web";
    const SETS_PATH: &str = "/apis/apps/v1/namespaces/team/replicasets";
    const PODS_PATH: &str = "/api/v1/namespaces/team/pods";

    fn fixture(responses: impl IntoIterator<Item = (&'static str, StatusCode, Value)>) -> Client {
        let mut responses: VecDeque<_> = responses.into_iter().collect();
        Client::new(
            service_fn(move |request: Request<Body>| {
                let (path, status, body) = responses.pop_front().expect("unexpected request");
                assert_eq!(request.method(), Method::GET);
                assert_eq!(request.uri().path(), path);
                assert_eq!(
                    request.uri().query(),
                    (path != DEPLOYMENT_PATH).then_some("&limit=500")
                );
                future::ready(Ok::<_, Infallible>(
                    Response::builder()
                        .status(status)
                        .body(Body::from(body.to_string().into_bytes()))
                        .unwrap(),
                ))
            }),
            "team",
        )
    }

    fn deployment() -> Value {
        json!({"apiVersion": "apps/v1", "kind": "Deployment",
            "metadata": {"name": "web", "namespace": "team", "uid": "deployment-new"},
            "spec": {"replicas": 3, "selector": {"matchLabels": {"app": "web"}}, "template": {}, "futureField": true},
            "status": {"readyReplicas": 1}})
    }

    fn item(
        name: &str,
        uid: &str,
        kind: &str,
        owner: &str,
        owner_uid: &str,
        controller: bool,
    ) -> Value {
        json!({"metadata": {"name": name, "namespace": "team", "uid": uid, "labels": {"app": "web"},
            "ownerReferences": [{"apiVersion": "apps/v1", "kind": kind, "name": owner,
                "uid": owner_uid, "controller": controller}]}})
    }

    fn set_list(items: Vec<Value>) -> Value {
        json!({"apiVersion": "apps/v1", "kind": "ReplicaSetList", "items": items})
    }

    #[tokio::test]
    async fn checks_the_selected_namespace_and_uid_before_related_reads() {
        let selection = DeploymentSelection {
            name: "web".into(),
            namespace: "team".into(),
            uid: "deployment-new".into(),
        };
        let different_scope = DeploymentSelection {
            namespace: "other".into(),
            ..selection.clone()
        };
        assert!(matches!(
            describe_selected(&fixture([]), &different_scope).await,
            Err(DeploymentDetailsError::InvalidSelection)
        ));
        let invalid_uid = DeploymentSelection {
            uid: "invalid uid".into(),
            ..selection.clone()
        };
        assert!(matches!(
            describe_selected(&fixture([]), &invalid_uid).await,
            Err(DeploymentDetailsError::InvalidSelection)
        ));

        for (field, value) in [
            ("uid", json!("recreated")),
            ("uid", Value::Null),
            ("namespace", json!("other")),
        ] {
            let mut body = deployment();
            body["metadata"][field] = value;
            let client = fixture([(DEPLOYMENT_PATH, StatusCode::OK, body)]);
            assert!(matches!(
                describe_selected(&client, &selection).await,
                Err(DeploymentDetailsError::InvalidIdentity)
            ));
        }

        let client = fixture([
            (DEPLOYMENT_PATH, StatusCode::OK, deployment()),
            (SETS_PATH, StatusCode::OK, set_list(vec![])),
        ]);
        let details = describe_selected(&client, &selection).await.unwrap();
        assert_eq!(details.uid, selection.uid);
        assert_eq!(details.summary.namespace, selection.namespace);
    }

    #[tokio::test]
    async fn joins_only_same_namespace_controller_uids_across_rollouts() {
        let sets = set_list(vec![
            item(
                "web-canary",
                "canary-uid",
                "Deployment",
                "web",
                "deployment-new",
                true,
            ),
            item(
                "web-current",
                "set-new",
                "Deployment",
                "web",
                "deployment-new",
                true,
            ),
            item(
                "web-old",
                "set-old",
                "Deployment",
                "web",
                "deployment-old",
                true,
            ),
            item(
                "same-label",
                "unrelated-set",
                "Deployment",
                "another",
                "another-deployment",
                true,
            ),
            item(
                "listener",
                "listener-set",
                "Deployment",
                "web",
                "deployment-new",
                false,
            ),
        ]);
        let mut failing = item(
            "web-failing",
            "pod-failing",
            "ReplicaSet",
            "web-current",
            "set-new",
            true,
        );
        failing["status"] = json!({"phase": "Running", "containerStatuses": [{
            "name": "app", "image": "app", "imageID": "", "ready": false, "restartCount": 3,
            "state": {"waiting": {"reason": "CrashLoopBackOff"}}
        }]});
        let pods = json!({"apiVersion": "v1", "kind": "PodList", "items": [
            failing,
            item("web-canary-pod", "pod-canary", "ReplicaSet", "web-canary", "canary-uid", true),
            item("stale-deployment", "pod-old", "ReplicaSet", "web-old", "set-old", true),
            item("stale-set", "pod-stale", "ReplicaSet", "web-current", "set-deleted", true),
            item("unrelated-pod", "pod-unrelated", "ReplicaSet", "same-label", "unrelated-set", true),
            item("wrong-name", "pod-wrong-name", "ReplicaSet", "old-name", "set-new", true),
            item("non-controller", "pod-non-controller", "ReplicaSet", "web-current", "set-new", false),
            item("non-controller-set", "pod-listener", "ReplicaSet", "listener", "listener-set", true),
        ]});
        let client = fixture([
            (DEPLOYMENT_PATH, StatusCode::OK, deployment()),
            (SETS_PATH, StatusCode::OK, sets),
            (PODS_PATH, StatusCode::OK, pods),
        ]);
        let details = describe(&client, "web").await.unwrap();
        assert_eq!(details.uid, "deployment-new");
        assert_eq!(details.summary.name, "web");
        assert_eq!(details.summary.desired_replicas, 3);
        assert_eq!(details.summary.ready_replicas, 1);
        assert!(details.yaml.contains("futureField: true"));
        assert!(details.pods_error.is_none());
        assert_eq!(details.pods.len(), 2);
        assert_eq!(details.pods[0].name, "web-canary-pod");
        assert_eq!(
            details.pods[1],
            OwnedPodSummary {
                name: "web-failing".into(),
                namespace: "team".into(),
                uid: "pod-failing".into(),
                replica_set: "web-current".into(),
                status: "CrashLoopBackOff".into(),
            }
        );
    }

    #[tokio::test]
    async fn keeps_details_when_related_lists_are_denied_or_outside_the_namespace() {
        let owned = item(
            "web-set",
            "set-uid",
            "Deployment",
            "web",
            "deployment-new",
            true,
        );
        let mut other = item(
            "web-pod",
            "pod-uid",
            "ReplicaSet",
            "web-set",
            "set-uid",
            true,
        );
        other["metadata"]["namespace"] = json!("other");
        let private = json!({"message": "synthetic-secret"});
        for (responses, error) in [
            (
                vec![(SETS_PATH, StatusCode::FORBIDDEN, private.clone())],
                "list replicasets",
            ),
            (
                vec![
                    (SETS_PATH, StatusCode::OK, set_list(vec![owned.clone()])),
                    (PODS_PATH, StatusCode::FORBIDDEN, private),
                ],
                "list pods",
            ),
            (
                vec![
                    (SETS_PATH, StatusCode::OK, set_list(vec![owned])),
                    (
                        PODS_PATH,
                        StatusCode::OK,
                        json!({"apiVersion": "v1", "kind": "PodList", "items": [other]}),
                    ),
                ],
                "invalid response for pods",
            ),
        ] {
            let client = fixture(
                [(DEPLOYMENT_PATH, StatusCode::OK, deployment())]
                    .into_iter()
                    .chain(responses),
            );
            let details = describe(&client, "web").await.unwrap();
            assert_eq!(details.summary.namespace, "team");
            assert!(details.yaml.contains("kind: Deployment"));
            assert!(details.pods.is_empty());
            let message = details.pods_error.unwrap();
            assert!(message.contains(error));
            assert!(!message.contains("synthetic-secret"));
        }
    }

    #[tokio::test]
    async fn validates_deployment_identity_before_loading_related_resources() {
        for (key, value) in [
            ("name", json!("another")),
            ("namespace", json!("other")),
            ("uid", Value::Null),
        ] {
            let mut body = deployment();
            body["metadata"][key] = value;
            let client = fixture([(DEPLOYMENT_PATH, StatusCode::OK, body)]);
            assert!(matches!(
                describe(&client, "web").await,
                Err(DeploymentDetailsError::InvalidIdentity)
            ));
        }
        let client = fixture([
            (DEPLOYMENT_PATH, StatusCode::OK, deployment()),
            (SETS_PATH, StatusCode::OK, set_list(Vec::new())),
        ]);
        let details = describe(&client, "web").await.unwrap();
        assert!(details.pods.is_empty());
        assert!(details.pods_error.is_none());
    }
}
