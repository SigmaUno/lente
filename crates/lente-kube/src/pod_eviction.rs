use std::{fmt, sync::Arc};

use http::{StatusCode, header};
use k8s_openapi::{
    api::{core::v1::Pod, policy::v1::Eviction},
    apimachinery::pkg::apis::meta::v1::{DeleteOptions, ObjectMeta, Preconditions},
};
use kube::{
    Client, Config,
    api::{GetParams, Request, Resource},
    core::Status,
};
use serde_json::Value;
use thiserror::Error;

use crate::resources::{
    ResourceListError, client, dns_subdomain, request_body_with_status, request_json_with_status,
    valid_resource_uid, validate_namespace,
};

#[derive(Clone)]
pub struct PodEvictor {
    client: Arc<Client>,
}

#[derive(Debug, PartialEq, Eq)]
pub struct EvictionTarget {
    pub namespace: String,
    pub name: String,
    pub uid: String,
    pub resource_version: String,
}

pub struct EvictionReview {
    client: Arc<Client>,
    target: EvictionTarget,
}

impl EvictionReview {
    pub fn target(&self) -> &EvictionTarget {
        &self.target
    }
}

impl fmt::Debug for EvictionReview {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("EvictionReview")
            .field("target", &self.target)
            .finish_non_exhaustive()
    }
}

#[derive(Debug, Error, Clone, Copy, PartialEq, Eq)]
pub enum PodProtection {
    #[error("Pod is in kube-system.")]
    SystemNamespace,
    #[error("Pod mirrors a static Pod.")]
    Mirror,
    #[error("Pod is controlled by a DaemonSet.")]
    DaemonSet,
    #[error("Pod has a system-critical priority class.")]
    CriticalPriority,
}

pub(crate) fn pod_protections(pod: &Pod, namespace: &str) -> impl Iterator<Item = PodProtection> {
    let metadata = &pod.metadata;
    [
        (namespace == "kube-system").then_some(PodProtection::SystemNamespace),
        metadata
            .annotations
            .as_ref()
            .is_some_and(|annotations| annotations.contains_key("kubernetes.io/config.mirror"))
            .then_some(PodProtection::Mirror),
        metadata
            .owner_references
            .iter()
            .flatten()
            .any(|owner| owner.controller == Some(true) && owner.kind == "DaemonSet")
            .then_some(PodProtection::DaemonSet),
        matches!(
            pod.spec
                .as_ref()
                .and_then(|spec| spec.priority_class_name.as_deref()),
            Some("system-cluster-critical" | "system-node-critical")
        )
        .then_some(PodProtection::CriticalPriority),
    ]
    .into_iter()
    .flatten()
}

#[derive(Debug, Error)]
pub enum PodEvictionError {
    #[error("Select a Pod with a valid namespace, name, and UID.")]
    InvalidTarget,
    #[error("The Pod or eviction review belongs to another scope. Start a new review.")]
    ScopeMismatch,
    #[error("The selected credentials need permission to get pods in this namespace.")]
    GetForbidden,
    #[error(
        "The selected credentials need permission to create pods/eviction in this namespace, and admission must allow it."
    )]
    EvictionForbidden,
    #[error("The Pod or policy/v1 eviction endpoint was not found. Refresh before trying again.")]
    NotFound,
    #[error("The Pod is already terminating.")]
    Terminating,
    #[error("This action excludes system, critical, mirror, and DaemonSet Pods.")]
    ProtectedPod,
    #[error(
        "A PodDisruptionBudget denied eviction. Refresh and review again when disruption is allowed."
    )]
    DisruptionBudget,
    #[error("The Pod changed or was replaced. Refresh it and review a new eviction.")]
    Conflict,
    #[error("The Kubernetes API rejected the eviction request.")]
    Rejected,
    #[error("The Kubernetes API returned an invalid Pod eviction response.")]
    InvalidResponse,
    #[error("Eviction acceptance could not be confirmed. Refresh the Pod before trying again.")]
    ApplyUnconfirmed,
    #[error(transparent)]
    Request(#[from] ResourceListError),
}

impl PodEvictor {
    pub fn new(config: Config) -> Result<Self, PodEvictionError> {
        Self::from_client(client(config)?)
    }

    pub(crate) fn from_client(client: Client) -> Result<Self, PodEvictionError> {
        validate_namespace(client.default_namespace())?;
        Ok(Self::from_shared_client(Arc::new(client)))
    }

    pub(crate) fn from_shared_client(client: Arc<Client>) -> Self {
        Self { client }
    }

    pub async fn preview(
        &self,
        namespace: &str,
        name: &str,
        uid: &str,
    ) -> Result<EvictionReview, PodEvictionError> {
        Self::validate_target(namespace, name, uid)?;
        if namespace != self.client.default_namespace() {
            return Err(PodEvictionError::ScopeMismatch);
        }
        self.preview_in_namespace(namespace, name, uid, |_| Ok(()))
            .await
    }

    pub(crate) async fn preview_for_drain(
        &self,
        namespace: &str,
        name: &str,
        uid: &str,
        check: impl FnOnce(&Pod) -> Result<(), PodEvictionError>,
    ) -> Result<EvictionReview, PodEvictionError> {
        Self::validate_target(namespace, name, uid)?;
        self.preview_in_namespace(namespace, name, uid, check).await
    }

    fn validate_target(namespace: &str, name: &str, uid: &str) -> Result<(), PodEvictionError> {
        if validate_namespace(namespace).is_err()
            || !dns_subdomain(name)
            || !valid_resource_uid(uid)
        {
            return Err(PodEvictionError::InvalidTarget);
        }
        Ok(())
    }

    async fn preview_in_namespace(
        &self,
        namespace: &str,
        name: &str,
        uid: &str,
        check: impl FnOnce(&Pod) -> Result<(), PodEvictionError>,
    ) -> Result<EvictionReview, PodEvictionError> {
        let request = Request::new(Pod::url_path(&(), Some(namespace)))
            .get(name, &GetParams::default())
            .map_err(|_| ResourceListError::ClientSetup)?;
        let (status, document): (_, Value) = request_json_with_status(&self.client, request, "Pod")
            .await
            .map_err(|error| request_error(error, PodEvictionError::GetForbidden))?;
        if status != StatusCode::OK || document["apiVersion"] != "v1" || document["kind"] != "Pod" {
            return Err(PodEvictionError::InvalidResponse);
        }
        let pod: Pod =
            serde_json::from_value(document).map_err(|_| PodEvictionError::InvalidResponse)?;
        let metadata = &pod.metadata;
        if metadata.namespace.as_deref() != Some(namespace)
            || metadata.name.as_deref() != Some(name)
        {
            return Err(PodEvictionError::InvalidResponse);
        }
        let returned_uid = metadata
            .uid
            .as_deref()
            .filter(|uid| valid_resource_uid(uid))
            .ok_or(PodEvictionError::InvalidResponse)?;
        if returned_uid != uid {
            return Err(PodEvictionError::Conflict);
        }
        let resource_version = metadata
            .resource_version
            .as_deref()
            .filter(|version| valid_resource_uid(version) && version.parse::<u64>().ok() != Some(0))
            .ok_or(PodEvictionError::InvalidResponse)?;
        if metadata.deletion_timestamp.is_some() {
            return Err(PodEvictionError::Terminating);
        }
        if pod_protections(&pod, namespace).next().is_some() {
            return Err(PodEvictionError::ProtectedPod);
        }
        check(&pod)?;
        let target = EvictionTarget {
            namespace: namespace.into(),
            name: name.into(),
            uid: uid.into(),
            resource_version: resource_version.into(),
        };
        self.evict(&target, true).await?;
        Ok(EvictionReview {
            client: self.client.clone(),
            target,
        })
    }

    /// A successful response confirms acceptance. The Pod may still be terminating.
    pub async fn apply(&self, review: EvictionReview) -> Result<EvictionTarget, PodEvictionError> {
        if !Arc::ptr_eq(&self.client, &review.client) {
            return Err(PodEvictionError::ScopeMismatch);
        }
        self.evict(&review.target, false)
            .await
            .map_err(|error| match error {
                PodEvictionError::InvalidResponse
                | PodEvictionError::Request(
                    ResourceListError::Connection
                    | ResourceListError::Timeout(_)
                    | ResourceListError::SnapshotTooLarge(_)
                    | ResourceListError::Api {
                        status: 408 | 500..=599,
                        ..
                    },
                ) => PodEvictionError::ApplyUnconfirmed,
                error => error,
            })?;
        Ok(review.target)
    }

    async fn evict(&self, target: &EvictionTarget, dry_run: bool) -> Result<(), PodEvictionError> {
        let eviction = Eviction {
            metadata: ObjectMeta {
                namespace: Some(target.namespace.clone()),
                name: Some(target.name.clone()),
                ..ObjectMeta::default()
            },
            delete_options: Some(DeleteOptions {
                dry_run: dry_run.then(|| vec!["All".into()]),
                preconditions: Some(Preconditions {
                    uid: Some(target.uid.clone()),
                    resource_version: Some(target.resource_version.clone()),
                }),
                ..DeleteOptions::default()
            }),
        };
        let collection = Pod::url_path(&(), Some(&target.namespace));
        let suffix = if dry_run { "?dryRun=All" } else { "" };
        let data = serde_json::to_vec(&eviction).map_err(|_| ResourceListError::ClientSetup)?;
        let request = http::Request::post(format!("{collection}/{}/eviction{suffix}", target.name))
            .header(header::CONTENT_TYPE, "application/json")
            .header(header::ACCEPT, "application/json")
            .body(data)
            .map_err(|_| ResourceListError::ClientSetup)?;
        let (status, body) = request_body_with_status(
            &self.client,
            request,
            "Pod eviction",
            Some(StatusCode::TOO_MANY_REQUESTS),
        )
        .await
        .map_err(|error| request_error(error, PodEvictionError::EvictionForbidden))?;
        let response = serde_json::from_slice::<Value>(body.as_ref());
        if status == StatusCode::TOO_MANY_REQUESTS {
            if response.ok().is_some_and(|response| {
                response["kind"] == "Status"
                    && response["apiVersion"] == "v1"
                    && response["details"]["causes"]
                        .as_array()
                        .is_some_and(|causes| {
                            causes
                                .iter()
                                .any(|cause| cause["reason"] == "DisruptionBudget")
                        })
            }) {
                return Err(PodEvictionError::DisruptionBudget);
            }
            return Err(ResourceListError::RateLimited.into());
        }
        let response = response.map_err(|_| PodEvictionError::InvalidResponse)?;
        if !matches!(
            status,
            StatusCode::OK | StatusCode::CREATED | StatusCode::ACCEPTED
        ) || response["apiVersion"] != "v1"
            || response["kind"] != "Status"
        {
            return Err(PodEvictionError::InvalidResponse);
        }
        let status: Status =
            serde_json::from_value(response).map_err(|_| PodEvictionError::InvalidResponse)?;
        if !status.is_success()
            || (status.code != 0 && !(200..300).contains(&status.code))
            || status.details.is_some_and(|details| {
                (!details.name.is_empty() && details.name != target.name)
                    || (!details.uid.is_empty() && details.uid != target.uid)
            })
        {
            return Err(PodEvictionError::InvalidResponse);
        }
        Ok(())
    }
}

fn request_error(error: ResourceListError, forbidden: PodEvictionError) -> PodEvictionError {
    match error {
        ResourceListError::Api { status: 403, .. } => forbidden,
        ResourceListError::Api { status: 404, .. } => PodEvictionError::NotFound,
        ResourceListError::Api { status: 409, .. } => PodEvictionError::Conflict,
        ResourceListError::Api {
            status: 400 | 405 | 422,
            ..
        } => PodEvictionError::Rejected,
        ResourceListError::InvalidResponse(_) => PodEvictionError::InvalidResponse,
        error => error.into(),
    }
}

#[cfg(test)]
mod tests {
    use std::{collections::VecDeque, convert::Infallible};

    use http::{Method, Response};
    use http_body_util::BodyExt;
    use kube::client::Body;
    use serde_json::json;
    use tower::service_fn;

    use super::*;

    const NS: &str = "team";
    const NAME: &str = "web-1";
    const UID: &str = "pod-uid";
    const VERSION: &str = "501";

    enum Operation {
        Get,
        Evict { dry_run: bool },
    }

    fn fixture(
        namespace: &'static str,
        steps: impl IntoIterator<Item = (Operation, StatusCode, Value)>,
    ) -> PodEvictor {
        let mut steps = VecDeque::from_iter(steps);
        PodEvictor::from_client(Client::new(
            service_fn(move |request: http::Request<Body>| {
                let (op, status, response) = steps.pop_front().expect("unexpected request");
                async move {
                    let path = format!("/api/v1/namespaces/{namespace}/pods/{NAME}");
                    match op {
                        Operation::Get => {
                            assert_eq!(request.method(), Method::GET);
                            assert_eq!(request.uri().path(), path);
                            assert!(request.uri().query().is_none());
                        }
                        Operation::Evict { dry_run } => {
                            assert_eq!(request.method(), Method::POST);
                            assert_eq!(request.uri().path(), format!("{path}/eviction"));
                            assert_eq!(request.uri().query(), dry_run.then_some("dryRun=All"));
                            assert_eq!(request.headers()[header::CONTENT_TYPE], "application/json");
                            let body = request.into_body().collect().await.unwrap().to_bytes();
                            let mut expected = json!({
                                "apiVersion":"policy/v1",
                                "kind":"Eviction",
                                "metadata":{"namespace":namespace,"name":NAME},
                                "deleteOptions":{"preconditions":{"uid":UID,"resourceVersion":VERSION}}
                            });
                            if dry_run {
                                expected["deleteOptions"]["dryRun"] = json!(["All"]);
                            }
                            assert_eq!(serde_json::from_slice::<Value>(&body).unwrap(), expected);
                        }
                    }
                    Ok::<_, Infallible>(
                        Response::builder()
                            .status(status)
                            .body(Body::from(response.to_string().into_bytes()))
                            .unwrap(),
                    )
                }
            }),
            namespace,
        ))
        .unwrap()
    }

    fn pod(namespace: &str) -> Value {
        json!({
            "apiVersion":"v1","kind":"Pod",
            "metadata":{"namespace":namespace,"name":NAME,"uid":UID,"resourceVersion":VERSION},
            "spec":{"containers":[{"name":"web","image":"fixture"}]}
        })
    }

    fn accepted() -> Value {
        json!({"apiVersion":"v1","kind":"Status","status":"Success","code":201})
    }

    fn budget_denied() -> Value {
        json!({
            "apiVersion":"v1","kind":"Status","status":"Failure","reason":"TooManyRequests",
            "message":"private fixture text","code":429,
            "details":{"causes":[{"reason":"DisruptionBudget","message":"private budget name"}]}
        })
    }

    #[tokio::test]
    async fn dry_run_and_apply_send_only_the_reviewed_eviction_with_both_preconditions() {
        let evictor = fixture(
            NS,
            [
                (Operation::Get, StatusCode::OK, pod(NS)),
                (
                    Operation::Evict { dry_run: true },
                    StatusCode::CREATED,
                    accepted(),
                ),
                (
                    Operation::Evict { dry_run: false },
                    StatusCode::CREATED,
                    accepted(),
                ),
            ],
        );
        let review = evictor.clone().preview(NS, NAME, UID).await.unwrap();
        assert_eq!(review.target().namespace, NS);
        assert_eq!(review.target().name, NAME);
        assert_eq!(review.target().uid, UID);
        assert_eq!(review.target().resource_version, VERSION);
        let applied = evictor.apply(review).await.unwrap();
        assert_eq!(applied.resource_version, VERSION);

        let origin = fixture(
            NS,
            [
                (Operation::Get, StatusCode::OK, pod(NS)),
                (
                    Operation::Evict { dry_run: true },
                    StatusCode::CREATED,
                    accepted(),
                ),
            ],
        );
        let review = origin.preview(NS, NAME, UID).await.unwrap();
        assert!(matches!(
            fixture(NS, []).apply(review).await,
            Err(PodEvictionError::ScopeMismatch)
        ));
    }

    #[tokio::test]
    async fn rejects_invalid_changed_protected_and_terminating_pods_before_eviction() {
        assert!(matches!(
            fixture(NS, []).preview("other", NAME, UID).await,
            Err(PodEvictionError::ScopeMismatch)
        ));
        assert!(matches!(
            fixture(NS, []).preview(NS, "../other", UID).await,
            Err(PodEvictionError::InvalidTarget)
        ));

        let mut mirror = pod(NS);
        mirror["metadata"]["annotations"] = json!({"kubernetes.io/config.mirror":"mirror"});
        let mut critical = pod(NS);
        critical["spec"]["priorityClassName"] = json!("system-node-critical");
        let mut daemon = pod(NS);
        daemon["metadata"]["ownerReferences"] = json!([
            {"apiVersion":"apps/v1","kind":"DaemonSet","name":"ds","uid":"ds-uid","controller":true}
        ]);
        for (namespace, pod) in [
            (NS, mirror),
            (NS, critical),
            (NS, daemon),
            ("kube-system", pod("kube-system")),
        ] {
            assert!(matches!(
                fixture(namespace, [(Operation::Get, StatusCode::OK, pod)])
                    .preview(namespace, NAME, UID)
                    .await,
                Err(PodEvictionError::ProtectedPod)
            ));
        }

        for (key, value, expected) in [
            ("namespace", "other", PodEvictionError::InvalidResponse),
            ("name", "other", PodEvictionError::InvalidResponse),
            ("uid", "replacement", PodEvictionError::Conflict),
            ("resourceVersion", "0", PodEvictionError::InvalidResponse),
            (
                "deletionTimestamp",
                "2026-01-01T00:00:00Z",
                PodEvictionError::Terminating,
            ),
        ] {
            let mut changed = pod(NS);
            changed["metadata"][key] = json!(value);
            let error = fixture(NS, [(Operation::Get, StatusCode::OK, changed)])
                .preview(NS, NAME, UID)
                .await
                .unwrap_err();
            assert_eq!(
                std::mem::discriminant(&error),
                std::mem::discriminant(&expected)
            );
        }
    }

    #[tokio::test]
    async fn preview_distinguishes_budget_denial_throttling_and_rbac() {
        let private = json!({"message":"private fixture text"});
        assert!(matches!(
            fixture(
                NS,
                [(Operation::Get, StatusCode::FORBIDDEN, private.clone())]
            )
            .preview(NS, NAME, UID)
            .await,
            Err(PodEvictionError::GetForbidden)
        ));
        for (status, response, expected) in [
            (
                StatusCode::FORBIDDEN,
                private.clone(),
                PodEvictionError::EvictionForbidden,
            ),
            (
                StatusCode::TOO_MANY_REQUESTS,
                budget_denied(),
                PodEvictionError::DisruptionBudget,
            ),
            (
                StatusCode::TOO_MANY_REQUESTS,
                private,
                ResourceListError::RateLimited.into(),
            ),
        ] {
            let evictor = fixture(
                NS,
                [
                    (Operation::Get, StatusCode::OK, pod(NS)),
                    (Operation::Evict { dry_run: true }, status, response),
                ],
            );
            let error = evictor.preview(NS, NAME, UID).await.unwrap_err();
            assert_eq!(error.to_string(), expected.to_string());
            assert!(!format!("{error:?} {error}").contains("private"));
        }
    }

    #[tokio::test]
    async fn apply_distinguishes_budget_denial_conflict_and_unknown_outcome_without_retrying() {
        for (status, response, expected) in [
            (
                StatusCode::TOO_MANY_REQUESTS,
                budget_denied(),
                PodEvictionError::DisruptionBudget,
            ),
            (
                StatusCode::CONFLICT,
                json!({"message":"private fixture text"}),
                PodEvictionError::Conflict,
            ),
            (
                StatusCode::GATEWAY_TIMEOUT,
                json!({}),
                PodEvictionError::ApplyUnconfirmed,
            ),
            (
                StatusCode::OK,
                json!({}),
                PodEvictionError::ApplyUnconfirmed,
            ),
        ] {
            let evictor = fixture(
                NS,
                [
                    (Operation::Get, StatusCode::OK, pod(NS)),
                    (
                        Operation::Evict { dry_run: true },
                        StatusCode::CREATED,
                        accepted(),
                    ),
                    (Operation::Evict { dry_run: false }, status, response),
                ],
            );
            let review = evictor.preview(NS, NAME, UID).await.unwrap();
            let error = evictor.apply(review).await.unwrap_err();
            assert_eq!(error.to_string(), expected.to_string());
            assert!(!format!("{error:?} {error}").contains("private"));
        }
    }
}
