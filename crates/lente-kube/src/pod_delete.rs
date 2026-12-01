use std::{fmt, sync::Arc};

use http::StatusCode;
use k8s_openapi::{
    api::core::v1::Pod, apimachinery::pkg::apis::meta::v1::Time, serde::Deserialize,
};
use kube::{
    Client, Config,
    api::{DeleteParams, GetParams, Preconditions, Request, Resource},
    core::Status,
};
use serde_json::Value;
use thiserror::Error;

use crate::resources::{
    ResourceListError, client, dns_subdomain, request_json_with_status, valid_resource_uid,
    validate_namespace,
};

#[derive(Clone)]
pub struct PodDeleter {
    client: Arc<Client>,
}

#[derive(Debug, PartialEq, Eq)]
pub struct PodDeleteChange {
    pub namespace: String,
    pub name: String,
    pub uid: String,
    pub resource_version: String,
    pub configured_grace_period_seconds: Option<u64>,
    pub finalizers: usize,
}

pub struct PodDeleteReview {
    client: Arc<Client>,
    change: PodDeleteChange,
    previewed: PodDeletionProgress,
}

impl PodDeleteReview {
    pub fn change(&self) -> &PodDeleteChange {
        &self.change
    }

    pub fn previewed(&self) -> PodDeletionProgress {
        self.previewed
    }
}

impl fmt::Debug for PodDeleteReview {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PodDeleteReview")
            .field("change", &self.change)
            .field("previewed", &self.previewed)
            .finish_non_exhaustive()
    }
}

#[derive(Debug, PartialEq, Eq)]
pub struct PodDeletionAccepted {
    pub change: PodDeleteChange,
    pub progress: PodDeletionProgress,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PodDeletionProgress {
    Accepted,
    Terminating {
        grace_period_seconds: Option<u64>,
        finalizers: usize,
    },
}

#[derive(Debug, Error)]
pub enum PodDeleteError {
    #[error("Select a Pod with a valid namespace, name, and UID.")]
    InvalidTarget,
    #[error("This Pod or delete review belongs to another client scope. Start a new review.")]
    ScopeMismatch,
    #[error(
        "Permission denied. The selected credentials need permission to {0} pods in this namespace."
    )]
    Forbidden(&'static str),
    #[error("The selected Pod was not found. Refresh the Pod list.")]
    NotFound,
    #[error("The selected Pod is already terminating.")]
    Terminating,
    #[error("The selected Pod changed or was replaced. Refresh it and review a new deletion.")]
    Conflict,
    #[error("The Kubernetes API rejected the Pod deletion.")]
    Rejected,
    #[error("The Kubernetes API returned an invalid Pod response.")]
    InvalidResponse,
    #[error(
        "Deletion acceptance could not be confirmed. Refresh the Pod list before taking further action."
    )]
    ApplyUnconfirmed,
    #[error(transparent)]
    Request(#[from] ResourceListError),
}

impl PodDeleter {
    pub fn new(config: Config) -> Result<Self, PodDeleteError> {
        Self::from_client(client(config)?)
    }

    pub(crate) fn from_client(client: Client) -> Result<Self, PodDeleteError> {
        validate_namespace(client.default_namespace())?;
        Ok(Self {
            client: Arc::new(client),
        })
    }

    pub async fn preview(
        &self,
        namespace: &str,
        name: &str,
        uid: &str,
    ) -> Result<PodDeleteReview, PodDeleteError> {
        if validate_namespace(namespace).is_err()
            || !dns_subdomain(name)
            || !valid_resource_uid(uid)
        {
            return Err(PodDeleteError::InvalidTarget);
        }
        if namespace != self.client.default_namespace() {
            return Err(PodDeleteError::ScopeMismatch);
        }
        let request = Request::new(Pod::url_path(&(), Some(namespace)))
            .get(name, &GetParams::default())
            .map_err(|_| PodDeleteError::InvalidTarget)?;
        let (status, pod): (_, PodIdentity) =
            request_json_with_status(&self.client, request, "Pod deletion")
                .await
                .map_err(|error| request_error(error, "get"))?;
        if status != StatusCode::OK {
            return Err(PodDeleteError::InvalidResponse);
        }
        pod.verify(namespace, name, uid)?;
        let metadata = pod.metadata;
        if metadata.deletion_timestamp.is_some() {
            return Err(PodDeleteError::Terminating);
        }
        let finalizers = metadata.finalizer_count();
        let change = PodDeleteChange {
            namespace: namespace.into(),
            name: name.into(),
            uid: uid.into(),
            resource_version: metadata.resource_version,
            configured_grace_period_seconds: pod
                .spec
                .and_then(|spec| spec.termination_grace_period_seconds),
            finalizers,
        };
        let previewed = self.delete(&change, true).await?;
        Ok(PodDeleteReview {
            client: self.client.clone(),
            change,
            previewed,
        })
    }

    pub async fn apply(
        &self,
        review: PodDeleteReview,
    ) -> Result<PodDeletionAccepted, PodDeleteError> {
        if !Arc::ptr_eq(&self.client, &review.client) {
            return Err(PodDeleteError::ScopeMismatch);
        }
        let progress = self
            .delete(&review.change, false)
            .await
            .map_err(|error| match error {
                PodDeleteError::InvalidResponse
                | PodDeleteError::Request(
                    ResourceListError::Connection
                    | ResourceListError::Timeout(_)
                    | ResourceListError::SnapshotTooLarge(_)
                    | ResourceListError::Api {
                        status: 408 | 500..=599,
                        ..
                    },
                ) => PodDeleteError::ApplyUnconfirmed,
                error => error,
            })?;
        Ok(PodDeletionAccepted {
            change: review.change,
            progress,
        })
    }

    async fn delete(
        &self,
        change: &PodDeleteChange,
        dry_run: bool,
    ) -> Result<PodDeletionProgress, PodDeleteError> {
        let params = DeleteParams {
            dry_run,
            preconditions: Some(Preconditions {
                uid: Some(change.uid.clone()),
                resource_version: Some(change.resource_version.clone()),
            }),
            ..DeleteParams::default()
        };
        let request = Request::new(Pod::url_path(&(), Some(&change.namespace)))
            .delete(&change.name, &params)
            .map_err(|_| ResourceListError::ClientSetup)?;
        let (status, body): (_, Value) =
            request_json_with_status(&self.client, request, "Pod deletion")
                .await
                .map_err(|error| request_error(error, "delete"))?;
        if !matches!(status, StatusCode::OK | StatusCode::ACCEPTED) || body["apiVersion"] != "v1" {
            return Err(PodDeleteError::InvalidResponse);
        }
        confirm_delete(body, change)
    }
}

#[derive(Deserialize)]
#[serde(crate = "k8s_openapi::serde", rename_all = "camelCase")]
struct PodIdentity {
    api_version: String,
    kind: String,
    metadata: PodMetadata,
    spec: Option<PodTerminationSpec>,
}

#[derive(Deserialize)]
#[serde(crate = "k8s_openapi::serde", rename_all = "camelCase")]
struct PodMetadata {
    namespace: String,
    name: String,
    uid: String,
    resource_version: String,
    deletion_timestamp: Option<Time>,
    deletion_grace_period_seconds: Option<u64>,
    finalizers: Option<Vec<String>>,
}

impl PodMetadata {
    fn finalizer_count(&self) -> usize {
        self.finalizers.as_ref().map_or(0, Vec::len)
    }
}

#[derive(Deserialize)]
#[serde(crate = "k8s_openapi::serde", rename_all = "camelCase")]
struct PodTerminationSpec {
    termination_grace_period_seconds: Option<u64>,
}

impl PodIdentity {
    fn verify(&self, namespace: &str, name: &str, uid: &str) -> Result<(), PodDeleteError> {
        let meta = &self.metadata;
        if self.api_version != "v1"
            || self.kind != "Pod"
            || meta.namespace != namespace
            || meta.name != name
            || !valid_resource_uid(&meta.uid)
            || !valid_resource_uid(&meta.resource_version)
            || meta.resource_version.parse::<u64>().ok() == Some(0)
        {
            return Err(PodDeleteError::InvalidResponse);
        }
        if meta.uid != uid {
            return Err(PodDeleteError::Conflict);
        }
        Ok(())
    }
}

fn confirm_delete(
    body: Value,
    change: &PodDeleteChange,
) -> Result<PodDeletionProgress, PodDeleteError> {
    match body["kind"].as_str() {
        Some("Pod") => {
            let pod: PodIdentity =
                serde_json::from_value(body).map_err(|_| PodDeleteError::InvalidResponse)?;
            pod.verify(&change.namespace, &change.name, &change.uid)
                .map_err(|_| PodDeleteError::InvalidResponse)?;
            if pod.metadata.deletion_timestamp.is_some() {
                return Ok(PodDeletionProgress::Terminating {
                    grace_period_seconds: pod.metadata.deletion_grace_period_seconds,
                    finalizers: pod.metadata.finalizer_count(),
                });
            }
        }
        Some("Status") => {
            let status: Status =
                serde_json::from_value(body).map_err(|_| PodDeleteError::InvalidResponse)?;
            if status.details.as_ref().is_some_and(|details| {
                (!details.name.is_empty() && details.name != change.name)
                    || (!details.uid.is_empty() && details.uid != change.uid)
                    || !details.group.is_empty()
                    || !matches!(details.kind.as_str(), "" | "Pod" | "pods")
            }) {
                return Err(PodDeleteError::InvalidResponse);
            }
            if status.is_failure() {
                return Err(match status.code {
                    403 => PodDeleteError::Forbidden("delete"),
                    404 => PodDeleteError::NotFound,
                    409 => PodDeleteError::Conflict,
                    400 | 405 | 422 => PodDeleteError::Rejected,
                    _ => PodDeleteError::InvalidResponse,
                });
            }
            if !status.is_success() || (status.code != 0 && !(200..300).contains(&status.code)) {
                return Err(PodDeleteError::InvalidResponse);
            }
        }
        _ => return Err(PodDeleteError::InvalidResponse),
    }
    Ok(PodDeletionProgress::Accepted)
}

fn request_error(error: ResourceListError, verb: &'static str) -> PodDeleteError {
    match error {
        ResourceListError::Api { status: 403, .. } => PodDeleteError::Forbidden(verb),
        ResourceListError::Api { status: 404, .. } => PodDeleteError::NotFound,
        ResourceListError::Api { status: 409, .. } => PodDeleteError::Conflict,
        ResourceListError::Api {
            status: 400 | 405 | 422,
            ..
        } => PodDeleteError::Rejected,
        ResourceListError::InvalidResponse(_) => PodDeleteError::InvalidResponse,
        error => error.into(),
    }
}

#[cfg(test)]
mod tests {
    use std::{collections::VecDeque, convert::Infallible, future};

    use http::{Method, Response, header::CONTENT_TYPE};
    use http_body_util::BodyExt;
    use kube::client::Body;
    use serde_json::json;
    use tower::service_fn;

    use super::*;

    const NAMESPACE: &str = "team";
    const NAME: &str = "web-1";
    const UID: &str = "pod-uid";
    const VERSION: &str = "501";
    const PATH: &str = "/api/v1/namespaces/team/pods/web-1";

    enum Operation {
        Get,
        Preview,
        Apply,
    }

    type Step = (Operation, Option<(StatusCode, Value)>);

    fn fixture(namespace: &'static str, steps: impl IntoIterator<Item = Step>) -> PodDeleter {
        let mut steps: VecDeque<_> = steps.into_iter().collect();
        PodDeleter::from_client(Client::new(
            service_fn(move |request: http::Request<Body>| {
                let (operation, result) = steps.pop_front().expect("unexpected Pod delete request");
                async move {
                    assert_eq!(request.uri().path(), PATH);
                    assert!(request.uri().query().unwrap_or_default().is_empty());
                    if matches!(operation, Operation::Get) {
                        assert_eq!(request.method(), Method::GET);
                    } else {
                        assert_eq!(request.method(), Method::DELETE);
                        assert_eq!(request.headers()[CONTENT_TYPE], "application/json");
                        let mut expected =
                            json!({"preconditions":{"uid":UID,"resourceVersion":VERSION}});
                        if matches!(operation, Operation::Preview) {
                            expected["dryRun"] = json!(["All"]);
                        }
                        let bytes = request.into_body().collect().await.unwrap().to_bytes();
                        assert_eq!(serde_json::from_slice::<Value>(&bytes).unwrap(), expected);
                    }
                    let (status, body) = match result {
                        Some(result) => result,
                        None => future::pending().await,
                    };
                    Ok::<_, Infallible>(
                        Response::builder()
                            .status(status)
                            .body(Body::from(body.to_string().into_bytes()))
                            .unwrap(),
                    )
                }
            }),
            namespace,
        ))
        .unwrap()
    }

    fn step(operation: Operation, status: StatusCode, body: Value) -> Step {
        (operation, Some((status, body)))
    }

    fn pod() -> Value {
        json!({"apiVersion":"v1","kind":"Pod",
            "metadata":{"namespace":NAMESPACE,"name":NAME,"uid":UID,"resourceVersion":VERSION}
        })
    }

    fn status_success() -> Value {
        json!({"apiVersion":"v1","kind":"Status","status":"Success",
            "details":{"name":NAME,"uid":UID,"kind":"pods"}
        })
    }

    fn accepted_preview() -> [Step; 2] {
        [
            step(Operation::Get, StatusCode::OK, pod()),
            step(Operation::Preview, StatusCode::OK, status_success()),
        ]
    }

    #[tokio::test]
    async fn previews_and_applies_only_preconditioned_default_grace_deletes() {
        let mut original = pod();
        original["spec"] = json!({"terminationGracePeriodSeconds":45});
        original["metadata"]["finalizers"] = json!(["fixture.test/one", "fixture.test/two"]);
        let mut terminating = original.clone();
        terminating["metadata"]["deletionTimestamp"] = json!("2026-11-30T12:00:00Z");
        terminating["metadata"]["deletionGracePeriodSeconds"] = json!(45);
        let mut applying = terminating.clone();
        applying["metadata"]["resourceVersion"] = json!("502");
        applying["metadata"]["deletionGracePeriodSeconds"] = json!(44);
        let deleter = fixture(
            NAMESPACE,
            [
                step(Operation::Get, StatusCode::OK, original),
                step(Operation::Preview, StatusCode::OK, terminating),
                step(Operation::Apply, StatusCode::ACCEPTED, applying),
            ],
        );

        let review = deleter.preview(NAMESPACE, NAME, UID).await.unwrap();
        let expected = PodDeleteChange {
            namespace: NAMESPACE.into(),
            name: NAME.into(),
            uid: UID.into(),
            resource_version: VERSION.into(),
            configured_grace_period_seconds: Some(45),
            finalizers: 2,
        };
        assert_eq!(review.change(), &expected);
        assert_eq!(
            review.previewed(),
            PodDeletionProgress::Terminating {
                grace_period_seconds: Some(45),
                finalizers: 2,
            }
        );
        assert_eq!(
            deleter.clone().apply(review).await.unwrap(),
            PodDeletionAccepted {
                change: expected,
                progress: PodDeletionProgress::Terminating {
                    grace_period_seconds: Some(44),
                    finalizers: 2
                },
            }
        );
    }

    #[tokio::test]
    async fn verifies_preview_scope_uid_and_version_before_deleting() {
        let client = fixture(NAMESPACE, []);
        assert!(matches!(
            client.preview("other", NAME, UID).await,
            Err(PodDeleteError::ScopeMismatch)
        ));
        assert!(matches!(
            client.preview(NAMESPACE, "wrong/name", UID).await,
            Err(PodDeleteError::InvalidTarget)
        ));

        let mut replaced = pod();
        replaced["metadata"]["uid"] = json!("replacement");
        let mut wrong_namespace = pod();
        wrong_namespace["metadata"]["namespace"] = json!("other");
        let mut no_version = pod();
        no_version["metadata"]["resourceVersion"] = json!("0");
        let mut terminating = pod();
        terminating["metadata"]["deletionTimestamp"] = json!("2026-11-30T12:00:00Z");
        for (body, expected) in [
            (replaced, PodDeleteError::Conflict),
            (wrong_namespace, PodDeleteError::InvalidResponse),
            (no_version, PodDeleteError::InvalidResponse),
            (terminating, PodDeleteError::Terminating),
        ] {
            let deleter = fixture(NAMESPACE, [step(Operation::Get, StatusCode::OK, body)]);
            assert_eq!(
                deleter
                    .preview(NAMESPACE, NAME, UID)
                    .await
                    .unwrap_err()
                    .to_string(),
                expected.to_string()
            );
        }
        let deleter = fixture(NAMESPACE, accepted_preview());
        let review = deleter.preview(NAMESPACE, NAME, UID).await.unwrap();
        assert!(matches!(
            fixture(NAMESPACE, []).apply(review).await,
            Err(PodDeleteError::ScopeMismatch)
        ));
    }

    #[tokio::test]
    async fn distinguishes_denial_conflict_rejection_and_unconfirmed_responses() {
        let private = json!({"message":"synthetic-secret"});
        for (steps, expected) in [
            (
                vec![step(Operation::Get, StatusCode::FORBIDDEN, private.clone())],
                PodDeleteError::Forbidden("get"),
            ),
            (
                vec![
                    step(Operation::Get, StatusCode::OK, pod()),
                    step(Operation::Preview, StatusCode::FORBIDDEN, private.clone()),
                ],
                PodDeleteError::Forbidden("delete"),
            ),
        ] {
            let deleter = fixture(NAMESPACE, steps);
            let error = deleter.preview(NAMESPACE, NAME, UID).await.unwrap_err();
            assert_eq!(error.to_string(), expected.to_string());
            assert!(!format!("{error:?} {error}").contains("synthetic-secret"));
        }

        let mut wrong_object = pod();
        wrong_object["metadata"]["uid"] = json!("replacement");
        let mut wrong_status = status_success();
        wrong_status["details"]["uid"] = json!("replacement");
        for (status, body, expected) in [
            (
                StatusCode::FORBIDDEN,
                private.clone(),
                PodDeleteError::Forbidden("delete"),
            ),
            (
                StatusCode::CONFLICT,
                private.clone(),
                PodDeleteError::Conflict,
            ),
            (
                StatusCode::NOT_FOUND,
                private.clone(),
                PodDeleteError::NotFound,
            ),
            (
                StatusCode::UNPROCESSABLE_ENTITY,
                private.clone(),
                PodDeleteError::Rejected,
            ),
            (
                StatusCode::SERVICE_UNAVAILABLE,
                private.clone(),
                PodDeleteError::ApplyUnconfirmed,
            ),
            (
                StatusCode::PARTIAL_CONTENT,
                status_success(),
                PodDeleteError::ApplyUnconfirmed,
            ),
            (
                StatusCode::OK,
                private.clone(),
                PodDeleteError::ApplyUnconfirmed,
            ),
            (
                StatusCode::OK,
                wrong_object,
                PodDeleteError::ApplyUnconfirmed,
            ),
            (
                StatusCode::OK,
                wrong_status,
                PodDeleteError::ApplyUnconfirmed,
            ),
        ] {
            let deleter = fixture(
                NAMESPACE,
                accepted_preview()
                    .into_iter()
                    .chain([step(Operation::Apply, status, body)]),
            );
            let review = deleter.preview(NAMESPACE, NAME, UID).await.unwrap();
            let error = deleter.apply(review).await.unwrap_err();
            assert_eq!(error.to_string(), expected.to_string());
            assert!(!format!("{error:?} {error}").contains("synthetic-secret"));
        }
    }

    #[tokio::test(start_paused = true)]
    async fn times_out_without_retry_and_does_not_claim_gone_on_success() {
        let timed_out = fixture(
            NAMESPACE,
            accepted_preview()
                .into_iter()
                .chain([(Operation::Apply, None)]),
        );
        let review = timed_out.preview(NAMESPACE, NAME, UID).await.unwrap();
        assert!(matches!(
            timed_out.apply(review).await,
            Err(PodDeleteError::ApplyUnconfirmed)
        ));

        let accepted = fixture(
            NAMESPACE,
            accepted_preview().into_iter().chain([step(
                Operation::Apply,
                StatusCode::OK,
                status_success(),
            )]),
        );
        let review = accepted.preview(NAMESPACE, NAME, UID).await.unwrap();
        assert_eq!(review.previewed(), PodDeletionProgress::Accepted);
        assert_eq!(
            accepted.apply(review).await.unwrap().progress,
            PodDeletionProgress::Accepted
        );
    }
}
