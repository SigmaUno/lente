use k8s_openapi::{
    api::core::v1::Pod,
    apimachinery::pkg::apis::meta::v1::{OwnerReference, Time},
    serde::{Deserialize, de::DeserializeOwned},
};
use kube::{Client, Config};
use serde_json::Value;

use crate::{
    discovery::{DiscoveredResource, Scope},
    generic_resources::{GenericObjectSummary, GenericResourceError, get_manifest},
    pods::{PodSummary, summarize_pod},
    resources::{ResourceListError, client, dns_subdomain, list, valid_resource_uid},
};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorkloadSummary {
    pub object: GenericObjectSummary,
    pub generation: Option<i64>,
    pub update_strategy: Option<String>,
    pub details: WorkloadDetails,
    pub pods: Result<Vec<PodSummary>, String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WorkloadDetails {
    StatefulSet {
        desired_replicas: Option<u32>,
        rolling_partition: Option<u32>,
        status: Option<StatefulSetStatus>,
    },
    DaemonSet(Option<DaemonSetStatus>),
    ReplicaSet {
        desired_replicas: Option<u32>,
        status: Option<ReplicaSetStatus>,
        controller: Option<ReportedController>,
    },
    Job {
        desired_completions: Option<u32>,
        status: Option<JobStatus>,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReportedController {
    pub api_version: String,
    pub kind: String,
    pub name: String,
    pub uid: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(crate = "k8s_openapi::serde", rename_all = "camelCase")]
pub struct ReplicaSetStatus {
    pub replicas: Option<u32>,
    pub ready_replicas: Option<u32>,
    pub available_replicas: Option<u32>,
    pub observed_generation: Option<i64>,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(crate = "k8s_openapi::serde", rename_all = "camelCase")]
pub struct StatefulSetStatus {
    pub replicas: Option<u32>,
    pub current_replicas: Option<u32>,
    pub ready_replicas: Option<u32>,
    pub available_replicas: Option<u32>,
    pub updated_replicas: Option<u32>,
    pub current_revision: Option<String>,
    pub update_revision: Option<String>,
    pub observed_generation: Option<i64>,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(crate = "k8s_openapi::serde", rename_all = "camelCase")]
pub struct DaemonSetStatus {
    pub desired_number_scheduled: Option<u32>,
    pub current_number_scheduled: Option<u32>,
    pub number_ready: Option<u32>,
    pub number_available: Option<u32>,
    pub updated_number_scheduled: Option<u32>,
    pub number_unavailable: Option<u32>,
    pub number_misscheduled: Option<u32>,
    pub observed_generation: Option<i64>,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(crate = "k8s_openapi::serde", rename_all = "camelCase")]
pub struct JobStatus {
    pub succeeded: Option<u32>,
    pub failed: Option<u32>,
    pub active: Option<u32>,
    pub start_time: Option<Time>,
    pub completion_time: Option<Time>,
    pub conditions: Option<Vec<JobCondition>>,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(crate = "k8s_openapi::serde")]
pub struct JobCondition {
    #[serde(rename = "type")]
    pub condition_type: String,
    pub status: String,
    pub reason: Option<String>,
}

pub fn supports_workload_summary(resource: &DiscoveredResource) -> bool {
    let api = &resource.api;
    resource.scope == Scope::Namespaced
        && api.version == "v1"
        && api.api_version.split_once('/') == Some((api.group.as_str(), api.version.as_str()))
        && matches!(
            (api.group.as_str(), api.kind.as_str(), api.plural.as_str()),
            ("apps", "StatefulSet", "statefulsets")
                | ("apps", "DaemonSet", "daemonsets")
                | ("apps", "ReplicaSet", "replicasets")
                | ("batch", "Job", "jobs")
        )
}

pub async fn describe_workload(
    config: Config,
    resource: &DiscoveredResource,
    selected: &GenericObjectSummary,
) -> Result<WorkloadSummary, GenericResourceError> {
    describe(&client(config)?, resource, selected).await
}

pub(crate) async fn describe(
    client: &Client,
    resource: &DiscoveredResource,
    selected: &GenericObjectSummary,
) -> Result<WorkloadSummary, GenericResourceError> {
    if !supports_workload_summary(resource) {
        return Err(GenericResourceError::InvalidDescriptor);
    }
    let uid = selected
        .uid
        .as_deref()
        .filter(|uid| valid_resource_uid(uid))
        .ok_or(GenericResourceError::InvalidSelection)?;
    let manifest = get_manifest(client, resource, selected).await?;
    let spec = &manifest["spec"];
    let status = &manifest["status"];
    if !spec.is_null() && !spec.is_object() {
        return Err(GenericResourceError::InvalidResponse);
    }
    let kind = resource.api.kind.as_str();
    let strategy = if matches!(kind, "StatefulSet" | "DaemonSet") {
        optional_object::<UpdateStrategy>(&spec["updateStrategy"])?
    } else {
        None
    };
    let details = match kind {
        "StatefulSet" => WorkloadDetails::StatefulSet {
            desired_replicas: optional(&spec["replicas"])?,
            rolling_partition: strategy
                .as_ref()
                .and_then(|strategy| strategy.rolling_update.as_ref())
                .and_then(|rolling| rolling.partition),
            status: optional_object(status)?,
        },
        "DaemonSet" => WorkloadDetails::DaemonSet(optional_object(status)?),
        "ReplicaSet" => WorkloadDetails::ReplicaSet {
            desired_replicas: optional(&spec["replicas"])?,
            status: optional_object(status)?,
            controller: reported_controller(&manifest["metadata"]["ownerReferences"])?,
        },
        "Job" => WorkloadDetails::Job {
            desired_completions: optional(&spec["completions"])?,
            status: optional_object(status)?,
        },
        _ => return Err(GenericResourceError::InvalidDescriptor),
    };
    let generation = optional(&manifest["metadata"]["generation"])?;
    let pods = owned_pods(client, &resource.api.api_version, kind, &selected.name, uid)
        .await
        .map_err(|error| match error {
            ResourceListError::SnapshotTooLarge(_) => {
                "The related Pod list was incomplete or exceeded its limit.".into()
            }
            error => error.to_string(),
        });
    Ok(WorkloadSummary {
        object: selected.clone(),
        generation,
        update_strategy: strategy.and_then(|strategy| strategy.kind),
        details,
        pods,
    })
}

fn reported_controller(value: &Value) -> Result<Option<ReportedController>, GenericResourceError> {
    let owners: Option<Vec<OwnerReference>> = optional(value)?;
    Ok(owners
        .into_iter()
        .flatten()
        .find(|owner| owner.controller == Some(true))
        .filter(|owner| {
            !owner.api_version.is_empty()
                && !owner.kind.is_empty()
                && !owner.name.is_empty()
                && valid_resource_uid(&owner.uid)
        })
        .map(|owner| ReportedController {
            api_version: owner.api_version,
            kind: owner.kind,
            name: owner.name,
            uid: owner.uid,
        }))
}

async fn owned_pods(
    client: &Client,
    api_version: &str,
    kind: &str,
    name: &str,
    uid: &str,
) -> Result<Vec<PodSummary>, ResourceListError> {
    let namespace = client.default_namespace();
    let pods = list::<Pod>(client, Some(namespace)).await?;
    let mut owned = Vec::new();
    for pod in pods {
        if !pod.metadata.owner_references.iter().flatten().any(|owner| {
            owner.controller == Some(true)
                && owner.api_version == api_version
                && owner.kind == kind
                && owner.name == name
                && owner.uid == uid
        }) {
            continue;
        }
        let pod = summarize_pod(pod, namespace)
            .map_err(|_| ResourceListError::InvalidResponse("pods"))?;
        if !dns_subdomain(&pod.name) || !pod.uid.as_deref().is_some_and(valid_resource_uid) {
            return Err(ResourceListError::InvalidResponse("pods"));
        }
        if owned
            .last()
            .is_some_and(|previous: &PodSummary| previous.name == pod.name)
        {
            return Err(ResourceListError::InvalidResponse("pods"));
        }
        owned.push(pod);
    }
    Ok(owned)
}

#[derive(Deserialize)]
#[serde(crate = "k8s_openapi::serde", rename_all = "camelCase")]
struct UpdateStrategy {
    #[serde(rename = "type")]
    kind: Option<String>,
    rolling_update: Option<RollingUpdate>,
}

#[derive(Deserialize)]
#[serde(crate = "k8s_openapi::serde")]
struct RollingUpdate {
    partition: Option<u32>,
}

fn optional_object<T: DeserializeOwned>(value: &Value) -> Result<Option<T>, GenericResourceError> {
    if !value.is_null() && !value.is_object() {
        return Err(GenericResourceError::InvalidResponse);
    }
    optional(value)
}

fn optional<T: DeserializeOwned>(value: &Value) -> Result<Option<T>, GenericResourceError> {
    Option::deserialize(value).map_err(|_| GenericResourceError::InvalidResponse)
}

#[cfg(test)]
mod tests {
    use std::{collections::VecDeque, convert::Infallible};

    use http::{Method, Request, Response, StatusCode};
    use kube::{
        client::Body,
        discovery::{ApiResource, verbs},
    };
    use serde_json::json;
    use tower::service_fn;

    use super::*;

    const STATEFULSET: &str = "/apis/apps/v1/namespaces/team/statefulsets/workload";
    const DAEMONSET: &str = "/apis/apps/v1/namespaces/team/daemonsets/workload";
    const REPLICASET: &str = "/apis/apps/v1/namespaces/team/replicasets/workload";
    const JOB: &str = "/apis/batch/v1/namespaces/team/jobs/workload";
    const PODS: &str = "/api/v1/namespaces/team/pods";

    fn fixture(path: &'static str, manifest: Option<Value>) -> Client {
        fixture_with_pods(path, manifest, StatusCode::OK, pod_list(Vec::new()))
    }

    fn fixture_with_pods(
        path: &'static str,
        manifest: Option<Value>,
        status: StatusCode,
        pods: Value,
    ) -> Client {
        let mut replies = VecDeque::new();
        if let Some(manifest) = manifest {
            replies.push_back((path, StatusCode::OK, manifest));
            replies.push_back((PODS, status, pods));
        }
        Client::new(
            service_fn(move |request: Request<Body>| {
                let (path, status, body) = replies.pop_front().expect("unexpected request");
                assert_eq!(request.method(), Method::GET);
                assert_eq!(request.uri().path(), path);
                assert_eq!(
                    request.uri().query(),
                    (path == PODS).then_some("&limit=500")
                );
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

    fn pod_list(items: Vec<Value>) -> Value {
        json!({"apiVersion": "v1", "kind": "PodList", "items": items})
    }

    fn pod(name: &str, kind: &str) -> Value {
        json!({
            "apiVersion": "v1", "kind": "Pod",
            "metadata": {
                "name": name, "namespace": "team", "uid": format!("{name}-uid"),
                "labels": {"app": "workload"},
                "ownerReferences": [{
                    "apiVersion": format!("{}/v1", group(kind)), "kind": kind, "name": "workload", "uid": "selected", "controller": true
                }]
            },
            "status": {"phase": "Running", "containerStatuses": [
                {"name": "app", "image": "fixture", "imageID": "", "ready": true, "restartCount": 2}
            ]}
        })
    }

    fn descriptor(kind: &str, plural: &str) -> DiscoveredResource {
        DiscoveredResource {
            api: ApiResource {
                group: group(kind).into(),
                version: "v1".into(),
                api_version: format!("{}/v1", group(kind)),
                kind: kind.into(),
                plural: plural.into(),
            },
            scope: Scope::Namespaced,
            read_verbs: vec![verbs::GET],
        }
    }

    fn group(kind: &str) -> &'static str {
        if kind == "Job" { "batch" } else { "apps" }
    }

    fn selection() -> GenericObjectSummary {
        GenericObjectSummary {
            name: "workload".into(),
            namespace: Some("team".into()),
            uid: Some("selected".into()),
        }
    }

    fn object(kind: &str) -> Value {
        json!({"apiVersion": format!("{}/v1", group(kind)), "kind": kind,
               "metadata": {"name": "workload", "namespace": "team", "uid": "selected", "generation": 4}})
    }

    #[tokio::test]
    async fn statefulset_separates_desired_total_and_current_revision_replicas() {
        let resource = descriptor("StatefulSet", "statefulsets");
        let mut manifest = object("StatefulSet");
        manifest["spec"] = json!({"replicas": 3, "updateStrategy": {"type": "RollingUpdate", "rollingUpdate": {"partition": 1}}});
        manifest["status"] = json!({
            "replicas": 2, "currentReplicas": 1, "updatedReplicas": 1, "readyReplicas": 0,
            "currentRevision": "revision-a", "updateRevision": "revision-b", "observedGeneration": 3
        });
        let client = fixture(STATEFULSET, Some(manifest));
        let summary = describe(&client, &resource, &selection()).await.unwrap();
        assert_eq!(summary.object, selection());
        assert_eq!(summary.generation, Some(4));
        assert_eq!(summary.update_strategy.as_deref(), Some("RollingUpdate"));
        assert_eq!(
            summary.details,
            WorkloadDetails::StatefulSet {
                desired_replicas: Some(3),
                rolling_partition: Some(1),
                status: Some(StatefulSetStatus {
                    replicas: Some(2),
                    current_replicas: Some(1),
                    ready_replicas: Some(0),
                    available_replicas: None,
                    updated_replicas: Some(1),
                    current_revision: Some("revision-a".into()),
                    update_revision: Some("revision-b".into()),
                    observed_generation: Some(3),
                }),
            }
        );
    }

    #[tokio::test]
    async fn daemonset_preserves_reported_scheduling_counts_and_omitted_fields() {
        let resource = descriptor("DaemonSet", "daemonsets");
        let mut manifest = object("DaemonSet");
        let client = fixture(DAEMONSET, Some(manifest.clone()));
        let summary = describe(&client, &resource, &selection()).await.unwrap();
        assert_eq!(summary.details, WorkloadDetails::DaemonSet(None));

        manifest["spec"] = json!({"updateStrategy": {"type": "OnDelete"}});
        manifest["status"] = json!({"desiredNumberScheduled": 5, "currentNumberScheduled": 4,
            "numberReady": 3, "numberAvailable": 0, "updatedNumberScheduled": 2, "numberMisscheduled": 1,
            "observedGeneration": 4});
        let client = fixture(DAEMONSET, Some(manifest));
        let summary = describe(&client, &resource, &selection()).await.unwrap();
        assert_eq!(summary.update_strategy.as_deref(), Some("OnDelete"));
        assert_eq!(
            summary.details,
            WorkloadDetails::DaemonSet(Some(DaemonSetStatus {
                desired_number_scheduled: Some(5),
                current_number_scheduled: Some(4),
                number_ready: Some(3),
                number_available: Some(0),
                updated_number_scheduled: Some(2),
                number_unavailable: None,
                number_misscheduled: Some(1),
                observed_generation: Some(4),
            }))
        );
    }

    #[tokio::test]
    async fn replicaset_reports_desired_and_observed_counts_and_controller_metadata() {
        let resource = descriptor("ReplicaSet", "replicasets");
        let mut manifest = object("ReplicaSet");
        let client = fixture(REPLICASET, Some(manifest.clone()));
        let summary = describe(&client, &resource, &selection()).await.unwrap();
        assert_eq!(
            summary.details,
            WorkloadDetails::ReplicaSet {
                desired_replicas: None,
                status: None,
                controller: None,
            }
        );

        manifest["spec"] = json!({"replicas": 0});
        manifest["status"] = json!({
            "replicas": 2, "readyReplicas": 1, "availableReplicas": 0, "observedGeneration": 3
        });
        manifest["metadata"]["ownerReferences"] = json!([
            {"apiVersion": "v1", "kind": "ConfigMap", "name": "other-owner", "uid": "other"},
            {"apiVersion": "apps/v1", "kind": "Deployment", "name": "web", "uid": "deployment-uid", "controller": true}
        ]);
        let client = fixture(REPLICASET, Some(manifest));
        let summary = describe(&client, &resource, &selection()).await.unwrap();
        assert_eq!(summary.object, selection());
        assert_eq!(summary.update_strategy, None);
        assert_eq!(
            summary.details,
            WorkloadDetails::ReplicaSet {
                desired_replicas: Some(0),
                status: Some(ReplicaSetStatus {
                    replicas: Some(2),
                    ready_replicas: Some(1),
                    available_replicas: Some(0),
                    observed_generation: Some(3),
                }),
                controller: Some(ReportedController {
                    api_version: "apps/v1".into(),
                    kind: "Deployment".into(),
                    name: "web".into(),
                    uid: "deployment-uid".into(),
                }),
            }
        );
        assert!(summary.pods.unwrap().is_empty());
    }

    #[tokio::test]
    async fn job_preserves_completions_counts_times_and_conditions() {
        let resource = descriptor("Job", "jobs");
        let mut manifest = object("Job");
        let client = fixture(JOB, Some(manifest.clone()));
        let summary = describe(&client, &resource, &selection()).await.unwrap();
        assert_eq!(
            summary.details,
            WorkloadDetails::Job {
                desired_completions: None,
                status: None
            }
        );

        manifest["spec"] = json!({"completions": 2});
        manifest["status"] = json!({
            "succeeded": 2, "active": 0,
            "startTime": "2026-01-02T03:00:00Z", "completionTime": "2026-01-02T03:05:00Z",
            "conditions": [{"type": "Complete", "status": "True", "reason": "CompletionsReached"}]
        });
        let client = fixture(JOB, Some(manifest));
        let summary = describe(&client, &resource, &selection()).await.unwrap();
        assert_eq!(summary.object, selection());
        assert_eq!(summary.update_strategy, None);
        assert_eq!(
            summary.details,
            WorkloadDetails::Job {
                desired_completions: Some(2),
                status: Some(JobStatus {
                    succeeded: Some(2),
                    failed: None,
                    active: Some(0),
                    start_time: Some(Time("2026-01-02T03:00:00Z".parse().unwrap())),
                    completion_time: Some(Time("2026-01-02T03:05:00Z".parse().unwrap())),
                    conditions: Some(vec![JobCondition {
                        condition_type: "Complete".into(),
                        status: "True".into(),
                        reason: Some("CompletionsReached".into()),
                    }]),
                }),
            }
        );
    }

    #[tokio::test]
    async fn a_job_selected_from_history_rejects_a_same_name_replacement() {
        let resource = descriptor("Job", "jobs");
        let mut replacement = object("Job");
        replacement["metadata"]["uid"] = json!("replacement");
        let client = fixture(JOB, Some(replacement));
        assert!(matches!(
            describe(&client, &resource, &selection()).await,
            Err(GenericResourceError::InvalidResponse)
        ));
    }

    #[tokio::test]
    async fn lists_only_pods_with_the_exact_controller_for_each_workload_kind() {
        for (kind, plural, path) in [
            ("StatefulSet", "statefulsets", STATEFULSET),
            ("DaemonSet", "daemonsets", DAEMONSET),
            ("ReplicaSet", "replicasets", REPLICASET),
            ("Job", "jobs", JOB),
        ] {
            let resource = descriptor(kind, plural);
            let mut items = vec![pod("owned", kind)];
            for (field, value) in [
                ("controller", json!(false)),
                ("uid", json!("old-owner")),
                ("name", json!("different-owner")),
                (
                    "apiVersion",
                    json!(if kind == "Job" { "apps/v1" } else { "batch/v1" }),
                ),
            ] {
                let mut unrelated = pod(&format!("other-{}", field.to_ascii_lowercase()), kind);
                unrelated["metadata"]["ownerReferences"][0][field] = value;
                items.push(unrelated);
            }
            let other_kind = if kind == "StatefulSet" {
                "DaemonSet"
            } else {
                "StatefulSet"
            };
            let mut unrelated = pod("other-kind", kind);
            unrelated["metadata"]["ownerReferences"][0]["kind"] = json!(other_kind);
            items.push(unrelated);
            let mut label_only = pod("label-only", kind);
            label_only["metadata"]["ownerReferences"] = json!([]);
            items.push(label_only);
            let client =
                fixture_with_pods(path, Some(object(kind)), StatusCode::OK, pod_list(items));
            let summary = describe(&client, &resource, &selection()).await.unwrap();
            assert_eq!(
                summary.pods.unwrap(),
                [PodSummary {
                    name: "owned".into(),
                    uid: Some("owned-uid".into()),
                    namespace: "team".into(),
                    status: "Running".into(),
                    restarts: 2,
                }]
            );
        }
    }

    #[tokio::test]
    async fn preserves_workload_details_when_related_pods_are_empty_or_unavailable() {
        let resource = descriptor("StatefulSet", "statefulsets");
        let mut other_namespace = pod("foreign", "StatefulSet");
        other_namespace["metadata"]["namespace"] = json!("other");
        let mut missing_uid = pod("unpinned", "StatefulSet");
        missing_uid["metadata"]
            .as_object_mut()
            .unwrap()
            .remove("uid");
        let mut incomplete = pod_list(Vec::new());
        incomplete["metadata"] = json!({"remainingItemCount": 1});
        for (http_status, response, expected_error) in [
            (StatusCode::OK, pod_list(Vec::new()), None),
            (StatusCode::FORBIDDEN, json!({}), Some("Permission denied")),
            (StatusCode::OK, incomplete, Some("incomplete")),
            (
                StatusCode::OK,
                pod_list(vec![other_namespace]),
                Some("invalid"),
            ),
            (StatusCode::OK, pod_list(vec![missing_uid]), Some("invalid")),
        ] {
            let mut manifest = object("StatefulSet");
            manifest["spec"] = json!({"replicas": 3});
            let client = fixture_with_pods(STATEFULSET, Some(manifest), http_status, response);
            let summary = describe(&client, &resource, &selection()).await.unwrap();
            assert!(matches!(
                summary.details,
                WorkloadDetails::StatefulSet {
                    desired_replicas: Some(3),
                    ..
                }
            ));
            if let Some(part) = expected_error {
                assert!(summary.pods.unwrap_err().contains(part));
            } else {
                assert!(summary.pods.unwrap().is_empty());
            }
        }
    }

    #[tokio::test]
    async fn rejects_wrong_scope_replaced_objects_and_malformed_counts() {
        let resource = descriptor("StatefulSet", "statefulsets");
        let mut invalid = resource.clone();
        invalid.scope = Scope::Cluster;
        assert!(matches!(
            describe(&fixture(STATEFULSET, None), &invalid, &selection()).await,
            Err(GenericResourceError::InvalidDescriptor)
        ));
        let mut selected = selection();
        selected.namespace = Some("other".into());
        assert!(matches!(
            describe(&fixture(STATEFULSET, None), &resource, &selected).await,
            Err(GenericResourceError::InvalidSelection)
        ));
        let mut replaced = object("StatefulSet");
        replaced["metadata"]["uid"] = json!("replacement");
        let mut malformed = object("StatefulSet");
        malformed["status"] = json!({"currentReplicas": "two"});
        for invalid in [replaced, malformed, object("DaemonSet")] {
            let client = fixture(STATEFULSET, Some(invalid));
            assert!(matches!(
                describe(&client, &resource, &selection()).await,
                Err(GenericResourceError::InvalidResponse)
            ));
        }
    }
}
