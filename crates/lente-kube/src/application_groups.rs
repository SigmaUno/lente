use std::collections::BTreeMap;

use k8s_openapi::api::{
    apps::v1::{DaemonSet, Deployment, StatefulSet},
    core::v1::Service,
};
use kube::{Client, Config, Resource};

use crate::{
    discovery::{ApiResource, DiscoveredResource, Scope, verbs},
    resources::{
        DeploymentSummary, ResourceListError, ServiceSummary, client, deployment_summary, list,
        service_summary, validate_namespace,
    },
};

#[derive(Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum ApplicationKey {
    PartOf(String),
    Name(String),
}

#[derive(Debug, PartialEq, Eq)]
pub enum ApplicationResource {
    Deployment {
        summary: DeploymentSummary,
        /// UID from the list response, when supplied by the API.
        uid: Option<String>,
    },
    Service(ServiceSummary),
    Workload(ApplicationWorkload),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ApplicationWorkloadKind {
    StatefulSet,
    DaemonSet,
}

impl ApplicationWorkloadKind {
    pub fn resource(self) -> DiscoveredResource {
        let api = match self {
            Self::StatefulSet => ApiResource::erase::<StatefulSet>(&()),
            Self::DaemonSet => ApiResource::erase::<DaemonSet>(&()),
        };
        DiscoveredResource {
            api,
            scope: Scope::Namespaced,
            read_verbs: vec![verbs::GET],
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
pub struct ApplicationWorkload {
    pub kind: ApplicationWorkloadKind,
    pub name: String,
    pub namespace: String,
    pub uid: Option<String>,
    pub ready: Option<u32>,
    pub desired: Option<u32>,
}

#[derive(Debug)]
pub struct ApplicationGroup {
    pub key: ApplicationKey,
    pub members: Vec<ApplicationResource>,
}

#[derive(Debug)]
pub struct ApplicationGrouping {
    pub namespace: String,
    pub groups: Vec<ApplicationGroup>,
    pub ungrouped: Vec<ApplicationResource>,
    /// When set, Deployment membership is unavailable for this snapshot.
    pub deployments_error: Option<ResourceListError>,
    /// When set, Service membership is unavailable for this snapshot.
    pub services_error: Option<ResourceListError>,
    pub stateful_sets_error: Option<ResourceListError>,
    pub daemon_sets_error: Option<ResourceListError>,
}

pub async fn list_application_groups(
    config: Config,
) -> Result<ApplicationGrouping, ResourceListError> {
    group(&client(config)?).await
}

pub(crate) async fn group(client: &Client) -> Result<ApplicationGrouping, ResourceListError> {
    let namespace = client.default_namespace();
    validate_namespace(namespace)?;
    let (deployments, services, stateful_sets, daemon_sets) = tokio::join!(
        list::<Deployment>(client, Some(namespace)),
        list::<Service>(client, Some(namespace)),
        list::<StatefulSet>(client, Some(namespace)),
        list::<DaemonSet>(client, Some(namespace)),
    );

    let mut groups = BTreeMap::new();
    let mut ungrouped = Vec::new();
    let deployments_error = add_members(
        &mut groups,
        &mut ungrouped,
        deployments,
        |mut deployment| {
            let uid = deployment.metadata.uid.take();
            ApplicationResource::Deployment {
                summary: deployment_summary(deployment),
                uid,
            }
        },
    )
    .err();
    let services_error = add_members(&mut groups, &mut ungrouped, services, |service| {
        ApplicationResource::Service(service_summary(service))
    })
    .err();
    let stateful_sets_error = add_members(&mut groups, &mut ungrouped, stateful_sets, |set| {
        ApplicationResource::Workload(ApplicationWorkload {
            kind: ApplicationWorkloadKind::StatefulSet,
            name: set.metadata.name.unwrap_or_default(),
            namespace: set.metadata.namespace.unwrap_or_default(),
            uid: set.metadata.uid,
            ready: count(set.status.and_then(|status| status.ready_replicas)),
            desired: count(set.spec.and_then(|spec| spec.replicas)),
        })
    })
    .err();
    let daemon_sets_error = add_members(&mut groups, &mut ungrouped, daemon_sets, |set| {
        let (ready, desired) = set.status.map_or((None, None), |status| {
            (
                count(Some(status.number_ready)),
                count(Some(status.desired_number_scheduled)),
            )
        });
        ApplicationResource::Workload(ApplicationWorkload {
            kind: ApplicationWorkloadKind::DaemonSet,
            name: set.metadata.name.unwrap_or_default(),
            namespace: set.metadata.namespace.unwrap_or_default(),
            uid: set.metadata.uid,
            ready,
            desired,
        })
    })
    .err();
    Ok(ApplicationGrouping {
        namespace: namespace.into(),
        groups: groups
            .into_iter()
            .map(|(key, members)| ApplicationGroup { key, members })
            .collect(),
        ungrouped,
        deployments_error,
        services_error,
        stateful_sets_error,
        daemon_sets_error,
    })
}

fn count(value: Option<i32>) -> Option<u32> {
    value.and_then(|value| u32::try_from(value).ok())
}

fn add_members<K>(
    groups: &mut BTreeMap<ApplicationKey, Vec<ApplicationResource>>,
    ungrouped: &mut Vec<ApplicationResource>,
    items: Result<Vec<K>, ResourceListError>,
    summarize: impl Fn(K) -> ApplicationResource,
) -> Result<(), ResourceListError>
where
    K: Resource<DynamicType = ()> + k8s_openapi::Resource,
{
    let items = items?;
    if items
        .windows(2)
        .any(|items| items[0].meta().name == items[1].meta().name)
    {
        return Err(ResourceListError::InvalidResponse(K::URL_PATH_SEGMENT));
    }
    for item in items {
        // Keep fallback names distinct from explicit part-of labels with the same value.
        let key = item.meta().labels.as_ref().and_then(|labels| {
            labels
                .get("app.kubernetes.io/part-of")
                .filter(|value| valid_label(value))
                .map(|value| ApplicationKey::PartOf(value.clone()))
                .or_else(|| {
                    labels
                        .get("app.kubernetes.io/name")
                        .filter(|value| valid_label(value))
                        .map(|value| ApplicationKey::Name(value.clone()))
                })
        });
        let member = summarize(item);
        if let Some(key) = key {
            groups.entry(key).or_default().push(member);
        } else {
            ungrouped.push(member);
        }
    }
    Ok(())
}

fn valid_label(value: &str) -> bool {
    let bytes = value.as_bytes();
    bytes.len() <= 63
        && bytes.first().is_some_and(u8::is_ascii_alphanumeric)
        && bytes.last().is_some_and(u8::is_ascii_alphanumeric)
        && bytes
            .iter()
            .all(|byte| byte.is_ascii_alphanumeric() || b"-_.".contains(byte))
}

#[cfg(test)]
mod tests {
    use std::{convert::Infallible, future};

    use http::{Method, Response, StatusCode};
    use kube::client::Body;
    use serde_json::{Value, json};
    use tower::service_fn;

    use super::*;

    fn fixture(
        namespace: &'static str,
        deployments: (StatusCode, Value),
        services: (StatusCode, Value),
    ) -> Client {
        fixture_with_workloads(
            namespace,
            deployments,
            services,
            stateful_sets(vec![]),
            daemon_sets(vec![]),
        )
    }

    fn fixture_with_workloads(
        namespace: &'static str,
        deployments: (StatusCode, Value),
        services: (StatusCode, Value),
        stateful_sets: (StatusCode, Value),
        daemon_sets: (StatusCode, Value),
    ) -> Client {
        let mut responses = BTreeMap::from([
            (
                format!("/apis/apps/v1/namespaces/{namespace}/deployments"),
                deployments,
            ),
            (format!("/api/v1/namespaces/{namespace}/services"), services),
            (
                format!("/apis/apps/v1/namespaces/{namespace}/statefulsets"),
                stateful_sets,
            ),
            (
                format!("/apis/apps/v1/namespaces/{namespace}/daemonsets"),
                daemon_sets,
            ),
        ]);
        Client::new(
            service_fn(move |request: http::Request<Body>| {
                assert_eq!(request.method(), Method::GET);
                assert_eq!(request.uri().query(), Some("&limit=500"));
                let path = request.uri().path();
                let (status, body) = responses.remove(path).expect("unexpected resource path");
                future::ready(Ok::<_, Infallible>(
                    Response::builder()
                        .status(status)
                        .body(Body::from(body.to_string().into_bytes()))
                        .unwrap(),
                ))
            }),
            namespace,
        )
    }

    fn row(name: &str, namespace: &str, uid: Option<&str>, labels: Value) -> Value {
        json!({"metadata":{"name":name,"namespace":namespace,"uid":uid,"labels":labels}})
    }

    fn deployments(items: Vec<Value>) -> (StatusCode, Value) {
        (
            StatusCode::OK,
            json!({"apiVersion":"apps/v1","kind":"DeploymentList","items":items}),
        )
    }

    fn services(items: Vec<Value>) -> (StatusCode, Value) {
        (
            StatusCode::OK,
            json!({"apiVersion":"v1","kind":"ServiceList","items":items}),
        )
    }

    fn stateful_sets(items: Vec<Value>) -> (StatusCode, Value) {
        (
            StatusCode::OK,
            json!({"apiVersion":"apps/v1","kind":"StatefulSetList","items":items}),
        )
    }

    fn daemon_sets(items: Vec<Value>) -> (StatusCode, Value) {
        (
            StatusCode::OK,
            json!({"apiVersion":"apps/v1","kind":"DaemonSetList","items":items}),
        )
    }

    #[tokio::test]
    async fn groups_stateful_sets_and_daemon_sets_with_existing_label_precedence() {
        let explicit =
            json!({"app.kubernetes.io/part-of":"suite","app.kubernetes.io/name":"fallback"});
        let mut stateful = row("web", "team", Some("stateful-uid"), explicit.clone());
        stateful["spec"] = json!({"replicas": 4});
        stateful["status"] = json!({"replicas":3,"readyReplicas":2});
        let mut daemon = row("web", "team", Some("daemon-uid"), explicit.clone());
        daemon["status"] = json!({"numberReady":0,"desiredNumberScheduled":3});
        let fallback = row(
            "logger",
            "team",
            Some("logger-uid"),
            json!({"app.kubernetes.io/part-of":"invalid/path","app.kubernetes.io/name":"suite"}),
        );
        let client = fixture_with_workloads(
            "team",
            deployments(vec![row("web", "team", Some("deployment-uid"), explicit)]),
            services(vec![]),
            stateful_sets(vec![stateful]),
            daemon_sets(vec![daemon, fallback]),
        );
        let grouping = group(&client).await.unwrap();
        assert!(grouping.stateful_sets_error.is_none() && grouping.daemon_sets_error.is_none());
        assert_eq!(
            grouping.groups[0].key,
            ApplicationKey::PartOf("suite".into())
        );
        assert_eq!(grouping.groups[1].key, ApplicationKey::Name("suite".into()));
        let [
            ApplicationResource::Deployment { .. },
            ApplicationResource::Workload(stateful),
            ApplicationResource::Workload(daemon),
        ] = grouping.groups[0].members.as_slice()
        else {
            panic!("expected one exact member of each workload kind");
        };
        assert_eq!(
            (
                stateful.kind,
                stateful.name.as_str(),
                stateful.namespace.as_str(),
                stateful.uid.as_deref(),
                stateful.ready,
                stateful.desired
            ),
            (
                ApplicationWorkloadKind::StatefulSet,
                "web",
                "team",
                Some("stateful-uid"),
                Some(2),
                Some(4)
            )
        );
        assert_eq!(
            (
                daemon.kind,
                daemon.name.as_str(),
                daemon.uid.as_deref(),
                daemon.ready,
                daemon.desired
            ),
            (
                ApplicationWorkloadKind::DaemonSet,
                "web",
                Some("daemon-uid"),
                Some(0),
                Some(3)
            )
        );
        assert!(matches!(grouping.groups[1].members.as_slice(),
            [ApplicationResource::Workload(workload)] if workload.ready.is_none() && workload.desired.is_none()));

        for workload in [stateful, daemon] {
            let resource = workload.kind.resource();
            assert!(crate::workload_summary::supports_workload_summary(
                &resource
            ));
            assert_eq!(resource.read_verbs, [verbs::GET]);
        }
    }

    #[tokio::test]
    async fn workload_inventory_failures_preserve_other_members() {
        let labels = json!({"app.kubernetes.io/name":"web"});
        let local = row("web", "team", Some("stateful-uid"), labels.clone());
        let foreign = row("web", "other", Some("foreign-uid"), labels.clone());
        let mut incomplete = stateful_sets(vec![local]);
        incomplete.1["metadata"] = json!({"remainingItemCount":1});
        for daemon_response in [
            (StatusCode::FORBIDDEN, json!({"message":"private"})),
            daemon_sets(vec![foreign]),
        ] {
            let status = daemon_response.0;
            let client = fixture_with_workloads(
                "team",
                deployments(vec![]),
                services(vec![row(
                    "web",
                    "team",
                    Some("service-uid"),
                    labels.clone(),
                )]),
                incomplete.clone(),
                daemon_response,
            );
            let grouping = group(&client).await.unwrap();
            assert!(matches!(
                grouping.stateful_sets_error,
                Some(ResourceListError::SnapshotTooLarge("statefulsets"))
            ));
            match status {
                StatusCode::FORBIDDEN => assert!(matches!(
                    grouping.daemon_sets_error,
                    Some(ResourceListError::Forbidden {
                        resource: "daemonsets",
                        ..
                    })
                )),
                _ => assert!(matches!(
                    grouping.daemon_sets_error,
                    Some(ResourceListError::InvalidResponse("daemonsets"))
                )),
            }
            assert!(grouping.services_error.is_none());
            assert!(matches!(
                grouping.groups[0].members.as_slice(),
                [ApplicationResource::Service(_)]
            ));
        }
    }

    #[tokio::test]
    async fn groups_by_explicit_label_precedence_and_preserves_member_identity() {
        let client = fixture(
            "team",
            deployments(vec![
                row(
                    "worker",
                    "team",
                    Some("deployment-worker"),
                    json!({
                        "app.kubernetes.io/part-of":"", "app.kubernetes.io/name":"suite"
                    }),
                ),
                row(
                    "api",
                    "team",
                    Some("deployment-api"),
                    json!({
                        "app.kubernetes.io/part-of":"suite", "app.kubernetes.io/name":"frontend"
                    }),
                ),
                row("legacy", "team", None, json!({"app":"suite"})),
            ]),
            services(vec![
                row(
                    "fallback",
                    "team",
                    Some("service-fallback"),
                    json!({
                        "app.kubernetes.io/part-of":"invalid/value", "app.kubernetes.io/name":"suite"
                    }),
                ),
                row(
                    "api",
                    "team",
                    Some("service-api"),
                    json!({
                        "app.kubernetes.io/part-of":"suite", "app.kubernetes.io/name":"backend"
                    }),
                ),
                row("legacy", "team", Some("service-legacy"), json!({})),
            ]),
        );
        let grouping = group(&client).await.unwrap();
        assert_eq!(grouping.namespace, "team");
        assert!(grouping.deployments_error.is_none());
        assert!(grouping.services_error.is_none());
        assert_eq!(grouping.groups.len(), 2);
        assert_eq!(
            grouping.groups[0].key,
            ApplicationKey::PartOf("suite".into())
        );
        assert_eq!(grouping.groups[1].key, ApplicationKey::Name("suite".into()));
        assert_eq!(grouping.groups[1].members.len(), 2);
        let [deployment, service] = grouping.groups[0].members.as_slice() else {
            panic!("expected a Deployment and a Service");
        };
        assert!(
            matches!(deployment, ApplicationResource::Deployment { summary, uid }
            if summary.name == "api" && summary.namespace == "team" && uid.as_deref() == Some("deployment-api"))
        );
        assert!(matches!(service, ApplicationResource::Service(summary)
            if summary.name == "api" && summary.namespace == "team" && summary.uid.as_deref() == Some("service-api")));
        let [deployment, service] = grouping.ungrouped.as_slice() else {
            panic!("expected two separate unlabeled members");
        };
        assert!(
            matches!(deployment, ApplicationResource::Deployment { summary, uid: None }
            if summary.name == "legacy")
        );
        assert!(
            matches!(service, ApplicationResource::Service(summary) if summary.name == "legacy")
        );
    }

    #[tokio::test]
    async fn keeps_available_members_and_identifies_denied_lists() {
        let denied = || {
            (
                StatusCode::FORBIDDEN,
                json!({"message":"private fixture text"}),
            )
        };
        let labels = json!({"app.kubernetes.io/name":"web"});
        let client = fixture(
            "team",
            denied(),
            services(vec![row("web", "team", Some("svc-web"), labels.clone())]),
        );
        let grouping = group(&client).await.unwrap();
        assert!(matches!(
            grouping.deployments_error,
            Some(ResourceListError::Forbidden {
                resource: "deployments",
                ..
            })
        ));
        assert!(grouping.services_error.is_none());
        assert!(matches!(
            grouping.groups[0].members.as_slice(),
            [ApplicationResource::Service(_)]
        ));
        assert!(!format!("{grouping:?}").contains("private fixture text"));

        let client = fixture(
            "team",
            deployments(vec![row("web", "team", Some("dep-web"), labels)]),
            denied(),
        );
        let grouping = group(&client).await.unwrap();
        assert!(grouping.deployments_error.is_none());
        assert!(matches!(
            grouping.services_error,
            Some(ResourceListError::Forbidden {
                resource: "services",
                ..
            })
        ));
        assert!(matches!(
            grouping.groups[0].members.as_slice(),
            [ApplicationResource::Deployment { .. }]
        ));

        let client = fixture("team", denied(), denied());
        let grouping = group(&client).await.unwrap();
        assert!(grouping.groups.is_empty());
        assert!(grouping.ungrouped.is_empty());
        assert!(grouping.deployments_error.is_some());
        assert!(grouping.services_error.is_some());

        let client = fixture("team", deployments(vec![]), services(vec![]));
        let grouping = group(&client).await.unwrap();
        assert!(grouping.groups.is_empty());
        assert!(grouping.ungrouped.is_empty());
        assert!(grouping.deployments_error.is_none());
        assert!(grouping.services_error.is_none());
    }

    #[tokio::test]
    async fn rejects_cross_namespace_duplicate_and_incomplete_sources() {
        let labels = json!({"app.kubernetes.io/name":"web"});
        let own = row("web", "team", Some("dep-web"), labels.clone());
        let elsewhere = row("web", "other", Some("other-web"), labels.clone());
        for source in [vec![own.clone(), elsewhere], vec![own.clone(), own]] {
            let client = fixture("team", deployments(source), services(vec![]));
            let grouping = group(&client).await.unwrap();
            assert!(grouping.groups.is_empty());
            assert!(grouping.ungrouped.is_empty());
            assert!(grouping.services_error.is_none());
            assert!(matches!(
                grouping.deployments_error,
                Some(ResourceListError::InvalidResponse("deployments"))
            ));
        }

        let mut partial = services(vec![row("web", "team", Some("svc-web"), labels)]);
        partial.1["metadata"] = json!({"remainingItemCount":1});
        let client = fixture("team", deployments(vec![]), partial);
        let grouping = group(&client).await.unwrap();
        assert!(grouping.groups.is_empty());
        assert!(matches!(
            grouping.services_error,
            Some(ResourceListError::SnapshotTooLarge("services"))
        ));
    }
}
