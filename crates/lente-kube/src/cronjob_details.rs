use std::cmp::Reverse;

use http::StatusCode;
use k8s_openapi::{
    api::batch::v1::{CronJob, Job},
    jiff::Timestamp,
    serde::Deserialize,
};
use kube::{
    Client, Config,
    api::{GetParams, Request, Resource},
};
use serde_json::Value;
use thiserror::Error;

use crate::{
    generic_resources::GenericObjectSummary,
    resources::{
        ResourceListError, client, dns_subdomain, list, request_json_with_status,
        valid_resource_uid, validate_namespace,
    },
};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CronJobDetails {
    pub name: String,
    pub namespace: String,
    pub uid: String,
    pub schedule: String,
    pub time_zone: Option<String>,
    pub suspended: bool,
    pub last_schedule_time: Option<Timestamp>,
    pub last_successful_time: Option<Timestamp>,
    pub jobs: Result<Vec<OwnedJobSummary>, CronJobJobsError>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OwnedJobSummary {
    pub name: String,
    pub uid: String,
    pub created_at: Option<Timestamp>,
    pub completed_at: Option<Timestamp>,
    pub active_pods: i32,
    pub succeeded_pods: i32,
    pub failed_pods: i32,
}

#[derive(Debug, Error, Clone, PartialEq, Eq)]
pub enum CronJobJobsError {
    #[error(
        "Permission denied. The selected credentials need permission to list jobs in this namespace."
    )]
    Forbidden,
    #[error("The related Jobs list was incomplete or exceeded the snapshot limit.")]
    Incomplete,
    #[error("The Kubernetes API returned an invalid or out-of-scope Jobs list.")]
    InvalidResponse,
    #[error("The related Jobs list is unavailable. Refresh to try again.")]
    Unavailable,
}

#[derive(Debug, Error)]
pub enum CronJobDetailsError {
    #[error("Select a valid CronJob with a UID in the active namespace. Refresh the CronJob list.")]
    InvalidSelection,
    #[error(
        "The Kubernetes API returned a CronJob that did not match the selected identity. Refresh the CronJob list."
    )]
    InvalidIdentity,
    #[error("The Kubernetes API returned an invalid CronJob response.")]
    InvalidResponse,
    #[error(
        "Permission denied. The selected credentials need permission to get cronjobs in this namespace."
    )]
    Forbidden,
    #[error("The selected CronJob was not found in this namespace. Refresh the CronJob list.")]
    NotFound,
    #[error(transparent)]
    Request(#[from] ResourceListError),
}

pub async fn describe_cronjob(
    config: Config,
    selected: &GenericObjectSummary,
) -> Result<CronJobDetails, CronJobDetailsError> {
    describe(&client(config)?, selected).await
}

pub(crate) async fn describe(
    client: &Client,
    selected: &GenericObjectSummary,
) -> Result<CronJobDetails, CronJobDetailsError> {
    let namespace = client.default_namespace();
    validate_namespace(namespace)?;
    let name = selected.name.as_str();
    let uid = selected
        .uid
        .as_deref()
        .filter(|uid| valid_resource_uid(uid))
        .ok_or(CronJobDetailsError::InvalidSelection)?;
    if selected.namespace.as_deref() != Some(namespace) || !dns_subdomain(name) {
        return Err(CronJobDetailsError::InvalidSelection);
    }
    let request = Request::new(CronJob::url_path(&(), Some(namespace)))
        .get(name, &GetParams::default())
        .map_err(|_| CronJobDetailsError::InvalidSelection)?;
    let (status, manifest): (_, Value) = request_json_with_status(client, request, "cronjobs")
        .await
        .map_err(|err| match err {
            ResourceListError::Api { status: 403, .. } => CronJobDetailsError::Forbidden,
            ResourceListError::Api { status: 404, .. } => CronJobDetailsError::NotFound,
            ResourceListError::InvalidResponse(_) => CronJobDetailsError::InvalidResponse,
            err => err.into(),
        })?;
    if status != StatusCode::OK {
        return Err(CronJobDetailsError::InvalidResponse);
    }
    if manifest["apiVersion"] != "batch/v1" || manifest["kind"] != "CronJob" {
        return Err(CronJobDetailsError::InvalidIdentity);
    }
    let cronjob =
        CronJob::deserialize(manifest).map_err(|_| CronJobDetailsError::InvalidResponse)?;
    if cronjob.metadata.name.as_deref() != Some(name)
        || cronjob.metadata.namespace.as_deref() != Some(namespace)
        || cronjob.metadata.uid.as_deref() != Some(uid)
    {
        return Err(CronJobDetailsError::InvalidIdentity);
    }
    let spec = cronjob
        .spec
        .filter(|spec| !spec.schedule.trim().is_empty())
        .ok_or(CronJobDetailsError::InvalidResponse)?;
    let status = cronjob.status.unwrap_or_default();
    let jobs = related_jobs(client, namespace, name, uid).await;
    Ok(CronJobDetails {
        name: name.into(),
        namespace: namespace.into(),
        uid: uid.into(),
        schedule: spec.schedule,
        time_zone: spec.time_zone,
        suspended: spec.suspend.unwrap_or_default(),
        last_schedule_time: status.last_schedule_time.map(|time| time.0),
        last_successful_time: status.last_successful_time.map(|time| time.0),
        jobs,
    })
}

async fn related_jobs(
    client: &Client,
    namespace: &str,
    name: &str,
    uid: &str,
) -> Result<Vec<OwnedJobSummary>, CronJobJobsError> {
    let jobs = list::<Job>(client, Some(namespace))
        .await
        .map_err(|err| match err {
            ResourceListError::Forbidden { .. } => CronJobJobsError::Forbidden,
            ResourceListError::SnapshotTooLarge(_) => CronJobJobsError::Incomplete,
            ResourceListError::InvalidResponse(_) => CronJobJobsError::InvalidResponse,
            _ => CronJobJobsError::Unavailable,
        })?;
    let mut jobs = jobs
        .into_iter()
        .filter(|job| {
            job.metadata.owner_references.iter().flatten().any(|owner| {
                owner.controller == Some(true)
                    && owner.kind == "CronJob"
                    && owner.name == name
                    && owner.uid == uid
                    && owner
                        .api_version
                        .split_once('/')
                        .is_some_and(|(group, version)| group == "batch" && !version.is_empty())
            })
        })
        .map(|job| {
            let name = job
                .metadata
                .name
                .filter(|name| dns_subdomain(name))
                .ok_or(CronJobJobsError::InvalidResponse)?;
            let uid = job
                .metadata
                .uid
                .filter(|uid| valid_resource_uid(uid))
                .ok_or(CronJobJobsError::InvalidResponse)?;
            let status = job.status.unwrap_or_default();
            Ok(OwnedJobSummary {
                name,
                uid,
                created_at: job.metadata.creation_timestamp.map(|time| time.0),
                completed_at: status.completion_time.map(|time| time.0),
                active_pods: status.active.unwrap_or_default(),
                succeeded_pods: status.succeeded.unwrap_or_default(),
                failed_pods: status.failed.unwrap_or_default(),
            })
        })
        .collect::<Result<Vec<_>, _>>()?;
    jobs.sort_by_key(|job| Reverse(job.created_at));
    Ok(jobs)
}

#[cfg(test)]
mod tests {
    use std::{collections::VecDeque, convert::Infallible};

    use http::{Method, Response};
    use kube::client::Body;
    use serde_json::json;
    use tower::service_fn;

    use super::*;

    const CRONJOB_PATH: &str = "/apis/batch/v1/namespaces/team/cronjobs/nightly";
    const JOBS_PATH: &str = "/apis/batch/v1/namespaces/team/jobs";

    fn fixture(responses: impl IntoIterator<Item = (&'static str, StatusCode, Value)>) -> Client {
        let mut responses: VecDeque<_> = responses.into_iter().collect();
        Client::new(
            service_fn(move |request: http::Request<Body>| {
                let (path, status, body) = responses.pop_front().expect("unexpected request");
                assert_eq!(request.method(), Method::GET);
                assert_eq!(request.uri().path(), path);
                let query = (path == JOBS_PATH).then_some("&limit=500");
                assert_eq!(request.uri().query(), query);
                assert!(request.headers().get("content-type").is_none());
                async move {
                    Ok::<_, Infallible>(
                        Response::builder()
                            .status(status)
                            .body(Body::from(body.to_string().into_bytes()))
                            .unwrap(),
                    )
                }
            }),
            "team",
        )
    }

    fn selected() -> GenericObjectSummary {
        GenericObjectSummary {
            name: "nightly".into(),
            namespace: Some("team".into()),
            uid: Some("cron-current".into()),
        }
    }

    fn cronjob() -> Value {
        json!({
            "apiVersion": "batch/v1",
            "kind": "CronJob",
            "metadata": {"namespace": "team", "name": "nightly", "uid": "cron-current"},
            "spec": {
                "schedule": "0 3 * * *",
                "jobTemplate": {},
                "timeZone": "Etc/UTC",
                "suspend": true
            },
            "status": {
                "lastScheduleTime": "2026-01-02T03:00:00Z",
                "lastSuccessfulTime": "2026-01-02T03:01:00Z"
            }
        })
    }

    fn job(name: &str, owner_uid: &str, controller: bool) -> Value {
        json!({
            "apiVersion": "batch/v1",
            "kind": "Job",
            "metadata": {
                "namespace": "team",
                "name": name,
                "uid": format!("{name}-uid"),
                "labels": {"app": "nightly"},
                "ownerReferences": [{
                    "apiVersion": "batch/v1",
                    "kind": "CronJob",
                    "name": "nightly",
                    "uid": owner_uid,
                    "controller": controller
                }]
            },
            "status": {"active": 1, "succeeded": 2, "failed": 3}
        })
    }

    #[tokio::test]
    async fn returns_schedule_and_only_jobs_owned_by_the_selected_controller() {
        let mut unrelated = job("unrelated", "cron-current", true);
        unrelated["metadata"]
            .as_object_mut()
            .unwrap()
            .remove("ownerReferences");
        let mut wrong_kind = job("wrong-kind", "cron-current", true);
        wrong_kind["metadata"]["ownerReferences"][0]["kind"] = json!("Job");
        let mut recent = job("owned", "cron-current", true);
        recent["metadata"]["creationTimestamp"] = json!("2026-01-02T03:00:00Z");
        recent["status"]["completionTime"] = json!("2026-01-02T03:01:00Z");
        let response = json!({
            "apiVersion": "batch/v1", "kind": "JobList", "metadata": {},
            "items": [
                job("older", "cron-current", true),
                recent,
                job("stale", "cron-old", true),
                job("non-controller", "cron-current", false),
                unrelated,
                wrong_kind
            ]
        });
        let client = fixture([
            (CRONJOB_PATH, StatusCode::OK, cronjob()),
            (JOBS_PATH, StatusCode::OK, response),
        ]);

        let details = describe(&client, &selected()).await.unwrap();
        assert_eq!(details.name, "nightly");
        assert_eq!(details.namespace, "team");
        assert_eq!(details.uid, "cron-current");
        assert_eq!(details.schedule, "0 3 * * *");
        assert_eq!(details.time_zone.as_deref(), Some("Etc/UTC"));
        assert!(details.suspended);
        assert_eq!(
            details.last_schedule_time,
            Some("2026-01-02T03:00:00Z".parse().unwrap())
        );
        assert_eq!(
            details.last_successful_time,
            Some("2026-01-02T03:01:00Z".parse().unwrap())
        );
        assert_eq!(
            details.jobs.unwrap(),
            [
                OwnedJobSummary {
                    name: "owned".into(),
                    uid: "owned-uid".into(),
                    created_at: Some("2026-01-02T03:00:00Z".parse().unwrap()),
                    completed_at: Some("2026-01-02T03:01:00Z".parse().unwrap()),
                    active_pods: 1,
                    succeeded_pods: 2,
                    failed_pods: 3,
                },
                OwnedJobSummary {
                    name: "older".into(),
                    uid: "older-uid".into(),
                    created_at: None,
                    completed_at: None,
                    active_pods: 1,
                    succeeded_pods: 2,
                    failed_pods: 3,
                }
            ]
        );
    }

    #[tokio::test]
    async fn rejects_out_of_scope_selection_and_replaced_or_mismatched_cronjob() {
        let mut selection = selected();
        selection.namespace = Some("other".into());
        assert!(matches!(
            describe(&fixture([]), &selection).await,
            Err(CronJobDetailsError::InvalidSelection)
        ));
        selection = selected();
        selection.uid = None;
        assert!(matches!(
            describe(&fixture([]), &selection).await,
            Err(CronJobDetailsError::InvalidSelection)
        ));

        for (field, value) in [
            ("namespace", "other"),
            ("name", "other"),
            ("uid", "cron-old"),
        ] {
            let mut response = cronjob();
            response["metadata"][field] = json!(value);
            let client = fixture([(CRONJOB_PATH, StatusCode::OK, response)]);
            assert!(matches!(
                describe(&client, &selected()).await,
                Err(CronJobDetailsError::InvalidIdentity)
            ));
        }
    }

    #[tokio::test]
    async fn preserves_details_for_denied_incomplete_and_out_of_scope_job_lists() {
        let cronjob = json!({
            "apiVersion": "batch/v1",
            "kind": "CronJob",
            "metadata": {"namespace": "team", "name": "nightly", "uid": "cron-current"},
            "spec": {"schedule": "0 3 * * *", "jobTemplate": {}}
        });
        let mut out_of_scope = job("other", "cron-current", true);
        out_of_scope["metadata"]["namespace"] = json!("other");
        for (status, metadata, items, expected) in [
            (
                StatusCode::FORBIDDEN,
                json!({}),
                json!([]),
                Err(CronJobJobsError::Forbidden),
            ),
            (
                StatusCode::OK,
                json!({"remainingItemCount": 1}),
                json!([]),
                Err(CronJobJobsError::Incomplete),
            ),
            (
                StatusCode::OK,
                json!({}),
                json!([out_of_scope]),
                Err(CronJobJobsError::InvalidResponse),
            ),
            (StatusCode::OK, json!({}), json!([]), Ok(Vec::new())),
        ] {
            let list = json!({
                "apiVersion": "batch/v1", "kind": "JobList", "metadata": metadata, "items": items
            });
            let client = fixture([
                (CRONJOB_PATH, StatusCode::OK, cronjob.clone()),
                (JOBS_PATH, status, list),
            ]);
            let details = describe(&client, &selected()).await.unwrap();
            assert_eq!(details.schedule, "0 3 * * *");
            assert_eq!(details.time_zone, None);
            assert!(!details.suspended);
            assert_eq!(details.last_schedule_time, None);
            assert_eq!(details.last_successful_time, None);
            assert_eq!(details.jobs, expected);
        }
    }
}
