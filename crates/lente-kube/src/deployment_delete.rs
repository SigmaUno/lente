use std::{fmt, sync::Arc};

use k8s_openapi::{
    api::apps::v1::Deployment, apimachinery::pkg::apis::meta::v1::ObjectMeta, serde::Deserialize,
};
pub use kube::api::PropagationPolicy;
use kube::{
    Client, Config,
    api::{DeleteParams, GetParams, Preconditions, Request, Resource},
    core::Status,
};
use serde_json::Value;
use thiserror::Error;

use crate::resources::{
    ResourceListError, client, dns_label, request_json, request_json_with_status,
    validate_namespace,
};

#[derive(Clone)]
pub struct DeploymentDeleter {
    client: Arc<Client>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct DeleteChange {
    pub namespace: String,
    pub name: String,
    pub uid: String,
    pub resource_version: String,
    pub propagation_policy: PropagationPolicy,
}

pub struct DeleteReview {
    client: Arc<Client>,
    change: DeleteChange,
}

impl DeleteReview {
    pub fn change(&self) -> &DeleteChange {
        &self.change
    }
}

impl fmt::Debug for DeleteReview {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("DeleteReview")
            .field("change", &self.change)
            .finish_non_exhaustive()
    }
}

#[derive(Debug, PartialEq)]
pub struct DeletionAccepted {
    pub change: DeleteChange,
}

#[derive(Debug, Error)]
pub enum DeploymentDeleteError {
    #[error("Select a Deployment with a valid name and UID.")]
    InvalidTarget,
    #[error(
        "This delete review belongs to another client scope. Start a new review in the current scope."
    )]
    ScopeMismatch,
    #[error(
        "Permission denied. The selected credentials need permission to {0} deployments in this namespace."
    )]
    Forbidden(&'static str),
    #[error("The selected Deployment was not found. Refresh the Deployment list.")]
    NotFound,
    #[error("The Deployment is already being deleted.")]
    AlreadyDeleting,
    #[error("The Deployment changed or was replaced. Refresh it and review a new deletion.")]
    Conflict,
    #[error(
        "The Kubernetes API rejected the Deployment deletion. Review the propagation policy and admission requirements."
    )]
    Rejected,
    #[error("The Kubernetes API returned an invalid Deployment delete response.")]
    InvalidResponse,
    #[error(
        "The server's acceptance of the reviewed deletion could not be confirmed. Refresh the Deployment list before taking further action."
    )]
    ApplyUnconfirmed,
    #[error(transparent)]
    Request(#[from] ResourceListError),
}

impl DeploymentDeleter {
    /// Create on Tokio from the current context and namespace config.
    pub fn new(config: Config) -> Result<Self, DeploymentDeleteError> {
        Self::from_client(client(config)?)
    }

    pub(crate) fn from_client(client: Client) -> Result<Self, DeploymentDeleteError> {
        validate_namespace(client.default_namespace())?;
        Ok(Self {
            client: Arc::new(client),
        })
    }

    pub async fn preview(
        &self,
        name: &str,
        uid: &str,
        propagation_policy: PropagationPolicy,
    ) -> Result<DeleteReview, DeploymentDeleteError> {
        if name.len() > 253 || !name.split('.').all(dns_label) || !valid_token(uid) {
            return Err(DeploymentDeleteError::InvalidTarget);
        }
        let namespace = self.client.default_namespace();
        let request = Request::new(Deployment::url_path(&(), Some(namespace)))
            .get(name, &GetParams::default())
            .map_err(|_| DeploymentDeleteError::InvalidTarget)?;
        let target: DeploymentIdentity = request_json(&self.client, request, "Deployment deletion")
            .await
            .map_err(|err| request_error(err, "get"))?;
        let resource_version = target.resource_version(namespace, name, uid)?.to_owned();
        if target.metadata.deletion_timestamp.is_some() {
            return Err(DeploymentDeleteError::AlreadyDeleting);
        }
        let change = DeleteChange {
            namespace: namespace.into(),
            name: name.into(),
            uid: uid.into(),
            resource_version,
            propagation_policy,
        };
        self.delete(&change, true).await?;
        Ok(DeleteReview {
            client: self.client.clone(),
            change,
        })
    }

    pub async fn apply(
        &self,
        review: DeleteReview,
    ) -> Result<DeletionAccepted, DeploymentDeleteError> {
        if !Arc::ptr_eq(&self.client, &review.client) {
            return Err(DeploymentDeleteError::ScopeMismatch);
        }
        self.delete(&review.change, false)
            .await
            .map_err(|err| match err {
                DeploymentDeleteError::InvalidResponse
                | DeploymentDeleteError::Request(
                    ResourceListError::Connection
                    | ResourceListError::Timeout(_)
                    | ResourceListError::SnapshotTooLarge(_)
                    | ResourceListError::Api {
                        status: 408 | 500..=599,
                        ..
                    },
                ) => DeploymentDeleteError::ApplyUnconfirmed,
                err => err,
            })?;
        Ok(DeletionAccepted {
            change: review.change,
        })
    }

    async fn delete(
        &self,
        change: &DeleteChange,
        dry_run: bool,
    ) -> Result<(), DeploymentDeleteError> {
        let params = DeleteParams {
            dry_run,
            propagation_policy: Some(change.propagation_policy.clone()),
            preconditions: Some(Preconditions {
                uid: Some(change.uid.clone()),
                resource_version: Some(change.resource_version.clone()),
            }),
            ..DeleteParams::default()
        };
        let request = Request::new(Deployment::url_path(&(), Some(&change.namespace)))
            .delete(&change.name, &params)
            .map_err(|_| ResourceListError::ClientSetup)?;
        let (status, response): (_, Value) =
            request_json_with_status(&self.client, request, "Deployment deletion")
                .await
                .map_err(|err| request_error(err, "delete"))?;
        if !matches!(status, http::StatusCode::OK | http::StatusCode::ACCEPTED) {
            return Err(DeploymentDeleteError::InvalidResponse);
        }
        confirm_delete(&response, change)
    }
}

#[derive(Deserialize)]
#[serde(crate = "k8s_openapi::serde", rename_all = "camelCase")]
struct DeploymentIdentity {
    api_version: String,
    kind: String,
    metadata: ObjectMeta,
}

impl DeploymentIdentity {
    fn resource_version(
        &self,
        namespace: &str,
        name: &str,
        uid: &str,
    ) -> Result<&str, DeploymentDeleteError> {
        if self.api_version != "apps/v1"
            || self.kind != "Deployment"
            || self.metadata.namespace.as_deref() != Some(namespace)
            || self.metadata.name.as_deref() != Some(name)
        {
            return Err(DeploymentDeleteError::InvalidResponse);
        }
        let returned_uid = self
            .metadata
            .uid
            .as_deref()
            .filter(|uid| valid_token(uid))
            .ok_or(DeploymentDeleteError::InvalidResponse)?;
        if returned_uid != uid {
            return Err(DeploymentDeleteError::Conflict);
        }
        self.metadata
            .resource_version
            .as_deref()
            .filter(|version| valid_token(version) && version.parse::<u64>().ok() != Some(0))
            .ok_or(DeploymentDeleteError::InvalidResponse)
    }
}

fn confirm_delete(response: &Value, change: &DeleteChange) -> Result<(), DeploymentDeleteError> {
    let invalid = || DeploymentDeleteError::InvalidResponse;
    match response["kind"].as_str() {
        Some("Deployment") => {
            let target = DeploymentIdentity::deserialize(response).map_err(|_| invalid())?;
            target
                .resource_version(&change.namespace, &change.name, &change.uid)
                .map_err(|_| invalid())?;
        }
        Some("Status") if response["apiVersion"] == "v1" => {
            let status = Status::deserialize(response).map_err(|_| invalid())?;
            if status.is_failure() {
                return Err(if status.is_conflict() {
                    DeploymentDeleteError::Conflict
                } else {
                    DeploymentDeleteError::Rejected
                });
            }
            if !status.is_success()
                || (status.code != 0 && !(200..300).contains(&status.code))
                || status.details.is_some_and(|details| {
                    (!details.name.is_empty() && details.name != change.name)
                        || (!details.uid.is_empty() && details.uid != change.uid)
                        || (!details.group.is_empty() && details.group != "apps")
                        || !matches!(details.kind.as_str(), "" | "Deployment" | "deployments")
                })
            {
                return Err(invalid());
            }
        }
        _ => return Err(invalid()),
    }
    Ok(())
}

fn request_error(err: ResourceListError, verb: &'static str) -> DeploymentDeleteError {
    match err {
        ResourceListError::Api { status: 403, .. } => DeploymentDeleteError::Forbidden(verb),
        ResourceListError::Api { status: 404, .. } => DeploymentDeleteError::NotFound,
        ResourceListError::Api { status: 409, .. } => DeploymentDeleteError::Conflict,
        ResourceListError::Api {
            status: 400 | 405 | 422,
            ..
        } => DeploymentDeleteError::Rejected,
        ResourceListError::InvalidResponse(_) => DeploymentDeleteError::InvalidResponse,
        err => err.into(),
    }
}

fn valid_token(token: &str) -> bool {
    !token.is_empty() && !token.chars().any(|c| c.is_whitespace() || c.is_control())
}

#[cfg(test)]
mod tests {
    use std::{collections::VecDeque, convert::Infallible};

    use http::{Method, Response, StatusCode, header::CONTENT_TYPE};
    use http_body_util::BodyExt;
    use kube::client::Body;
    use serde_json::json;
    use tower::service_fn;

    use super::*;

    const PATH: &str = "/apis/apps/v1/namespaces/team/deployments/web";

    enum Operation {
        Get,
        Preview,
        Apply,
    }

    fn fixture(
        steps: impl IntoIterator<Item = (Operation, StatusCode, Value)>,
    ) -> DeploymentDeleter {
        let mut steps = VecDeque::from_iter(steps);
        let client = Client::new(
            service_fn(move |request: http::Request<Body>| {
                let (operation, status, response) =
                    steps.pop_front().expect("unexpected delete request");
                async move {
                    assert_eq!(request.uri().path(), PATH);
                    assert!(request.uri().query().unwrap_or_default().is_empty());
                    if matches!(operation, Operation::Get) {
                        assert_eq!(request.method(), Method::GET);
                    } else {
                        assert_eq!(request.method(), Method::DELETE);
                        assert_eq!(request.headers()[CONTENT_TYPE], "application/json");
                        let mut expected = json!({"propagationPolicy":"Foreground",
                        "preconditions":{"uid":"uid-web","resourceVersion":"10"}});
                        if matches!(operation, Operation::Preview) {
                            expected["dryRun"] = json!(["All"]);
                        }
                        let bytes = request.into_body().collect().await.unwrap().to_bytes();
                        assert_eq!(serde_json::from_slice::<Value>(&bytes).unwrap(), expected);
                    }
                    Ok::<_, Infallible>(
                        Response::builder()
                            .status(status)
                            .body(Body::from(response.to_string().into_bytes()))
                            .unwrap(),
                    )
                }
            }),
            "team",
        );
        DeploymentDeleter::from_client(client).unwrap()
    }

    fn deployment(uid: &str, version: &str) -> Value {
        json!({"apiVersion":"apps/v1","kind":"Deployment",
            "metadata":{"name":"web","namespace":"team","uid":uid,"resourceVersion":version}})
    }

    fn accepted_status() -> Value {
        json!({"apiVersion":"v1","kind":"Status","status":"Success",
            "details":{"name":"web","group":"apps","kind":"deployments","uid":"uid-web"}})
    }

    #[tokio::test]
    async fn dry_runs_and_applies_only_the_reviewed_target_and_policy() {
        let mut terminating = deployment("uid-web", "11");
        terminating["metadata"]["deletionTimestamp"] = json!("2026-11-30T12:29:00Z");
        let deleter = fixture([
            (Operation::Get, StatusCode::OK, deployment("uid-web", "10")),
            (Operation::Preview, StatusCode::OK, accepted_status()),
            (Operation::Apply, StatusCode::ACCEPTED, terminating),
        ]);
        let review = deleter
            .preview("web", "uid-web", PropagationPolicy::Foreground)
            .await
            .unwrap();
        let expected = DeleteChange {
            namespace: "team".into(),
            name: "web".into(),
            uid: "uid-web".into(),
            resource_version: "10".into(),
            propagation_policy: PropagationPolicy::Foreground,
        };
        assert_eq!(review.change(), &expected);
        assert_eq!(
            deleter.clone().apply(review).await.unwrap(),
            DeletionAccepted { change: expected }
        );
    }

    #[tokio::test]
    async fn refuses_replaced_or_terminating_targets_and_foreign_review_handles() {
        let replaced = fixture([(Operation::Get, StatusCode::OK, deployment("new-uid", "10"))]);
        assert!(matches!(
            replaced
                .preview("web", "uid-web", PropagationPolicy::Foreground)
                .await,
            Err(DeploymentDeleteError::Conflict)
        ));
        let invalid = fixture([(Operation::Get, StatusCode::OK, deployment("uid-web", ""))]);
        assert!(matches!(
            invalid
                .preview("web", "uid-web", PropagationPolicy::Foreground)
                .await,
            Err(DeploymentDeleteError::InvalidResponse)
        ));
        let mut terminating = deployment("uid-web", "10");
        terminating["metadata"]["deletionTimestamp"] = json!("2026-11-30T12:29:00Z");
        let terminating = fixture([(Operation::Get, StatusCode::OK, terminating)]);
        assert!(matches!(
            terminating
                .preview("web", "uid-web", PropagationPolicy::Foreground)
                .await,
            Err(DeploymentDeleteError::AlreadyDeleting)
        ));

        let deleter = fixture([
            (Operation::Get, StatusCode::OK, deployment("uid-web", "10")),
            (Operation::Preview, StatusCode::OK, accepted_status()),
        ]);
        let review = deleter
            .preview("web", "uid-web", PropagationPolicy::Foreground)
            .await
            .unwrap();
        assert!(matches!(
            fixture([]).apply(review).await,
            Err(DeploymentDeleteError::ScopeMismatch)
        ));
    }

    #[tokio::test]
    async fn distinguishes_conflict_rejection_and_unconfirmed_acceptance() {
        let private = json!({"message":"synthetic-secret"});
        for (status, expected) in [
            (StatusCode::CONFLICT, DeploymentDeleteError::Conflict),
            (
                StatusCode::FORBIDDEN,
                DeploymentDeleteError::Forbidden("delete"),
            ),
            (
                StatusCode::UNPROCESSABLE_ENTITY,
                DeploymentDeleteError::Rejected,
            ),
            (
                StatusCode::SERVICE_UNAVAILABLE,
                DeploymentDeleteError::ApplyUnconfirmed,
            ),
            (
                StatusCode::PARTIAL_CONTENT,
                DeploymentDeleteError::ApplyUnconfirmed,
            ),
            (StatusCode::OK, DeploymentDeleteError::ApplyUnconfirmed),
        ] {
            let deleter = fixture([
                (Operation::Get, StatusCode::OK, deployment("uid-web", "10")),
                (Operation::Preview, StatusCode::OK, accepted_status()),
                (
                    Operation::Apply,
                    status,
                    if status == StatusCode::PARTIAL_CONTENT {
                        accepted_status()
                    } else {
                        private.clone()
                    },
                ),
            ]);
            let review = deleter
                .preview("web", "uid-web", PropagationPolicy::Foreground)
                .await
                .unwrap();
            let error = deleter.apply(review).await.unwrap_err();
            assert_eq!(error.to_string(), expected.to_string());
            assert!(!format!("{error:?} {error}").contains("synthetic-secret"));
        }
    }
}
