use k8s_openapi::api::{apps::v1::Deployment, core::v1::Pod};
use kube::{Client, Config};

use crate::{
    node_inventory::{self, NodeInventoryError, NodeReadyState},
    resource_metrics::{MetricsError, ResourceMetric, node_metrics},
    resources::{self, ResourceListError, client, validate_namespace},
};

#[derive(Debug)]
pub struct ClusterOverview {
    pub namespace: String,
    pub pods: Result<Readiness, ResourceListError>,
    pub deployments: Result<DeploymentTotals, ResourceListError>,
    pub nodes: Result<Readiness, NodeInventoryError>,
    pub node_metrics: Result<Vec<ResourceMetric>, MetricsError>,
}

#[derive(Debug, Default, PartialEq, Eq)]
pub struct Readiness {
    pub total: usize,
    pub ready: usize,
    pub not_ready: usize,
    pub unknown: usize,
}

impl Readiness {
    fn count(states: impl IntoIterator<Item = Option<bool>>) -> Self {
        let mut totals = Self::default();
        for ready in states {
            totals.total += 1;
            match ready {
                Some(true) => totals.ready += 1,
                Some(false) => totals.not_ready += 1,
                None => totals.unknown += 1,
            }
        }
        totals
    }
}

#[derive(Debug, Default, PartialEq, Eq)]
pub struct DeploymentTotals {
    pub total: usize,
    pub ready: usize,
    pub not_ready: usize,
    pub unknown: usize,
    pub desired_zero: usize,
    pub desired_replicas: u64,
    pub ready_replicas: Option<u64>,
}

pub async fn load_overview(config: Config) -> Result<ClusterOverview, ResourceListError> {
    load(&client(config)?).await
}

pub(crate) async fn load(client: &Client) -> Result<ClusterOverview, ResourceListError> {
    let namespace = client.default_namespace();
    validate_namespace(namespace)?;
    let (pods, deployments, nodes, node_metrics) = tokio::join!(
        resources::list::<Pod>(client, Some(namespace)),
        resources::list::<Deployment>(client, Some(namespace)),
        node_inventory::list(client),
        node_metrics(client),
    );
    Ok(ClusterOverview {
        namespace: namespace.into(),
        pods: pods.and_then(pod_totals),
        deployments: deployments.and_then(deployment_totals),
        nodes: nodes.map(|rows| {
            Readiness::count(rows.iter().map(|node| match node.ready {
                NodeReadyState::Ready => Some(true),
                NodeReadyState::NotReady => Some(false),
                NodeReadyState::Unknown => None,
            }))
        }),
        node_metrics,
    })
}

fn pod_totals(pods: Vec<Pod>) -> Result<Readiness, ResourceListError> {
    if pods
        .windows(2)
        .any(|pair| pair[0].metadata.name == pair[1].metadata.name)
    {
        return Err(ResourceListError::InvalidResponse("pods"));
    }
    Ok(Readiness::count(pods.iter().map(|pod| {
        let mut conditions = pod
            .status
            .as_ref()?
            .conditions
            .as_ref()?
            .iter()
            .filter(|condition| condition.type_ == "Ready");
        match (conditions.next()?.status.as_str(), conditions.next()) {
            ("True", None) => Some(true),
            ("False", None) => Some(false),
            _ => None,
        }
    })))
}

fn deployment_totals(deployments: Vec<Deployment>) -> Result<DeploymentTotals, ResourceListError> {
    if deployments
        .windows(2)
        .any(|pair| pair[0].metadata.name == pair[1].metadata.name)
    {
        return Err(ResourceListError::InvalidResponse("deployments"));
    }
    let mut totals = DeploymentTotals {
        total: deployments.len(),
        ready_replicas: Some(0),
        ..DeploymentTotals::default()
    };
    for deployment in deployments {
        let desired = deployment.spec.and_then(|spec| spec.replicas).unwrap_or(1);
        let desired = u64::try_from(desired)
            .map_err(|_| ResourceListError::InvalidResponse("deployments"))?;
        totals.desired_replicas += desired;

        let ready = deployment
            .status
            .filter(|status| {
                deployment.metadata.generation.is_none_or(|generation| {
                    status
                        .observed_generation
                        .is_some_and(|observed| observed >= generation)
                })
            })
            .map(|status| status.ready_replicas.unwrap_or(0));
        let ready = ready
            .map(u64::try_from)
            .transpose()
            .map_err(|_| ResourceListError::InvalidResponse("deployments"))?;
        totals.ready_replicas = totals
            .ready_replicas
            .zip(ready)
            .map(|(total, ready)| total + ready);
        match (desired, ready) {
            (0, _) => totals.desired_zero += 1,
            (_, Some(ready)) if ready >= desired => totals.ready += 1,
            (_, Some(_)) => totals.not_ready += 1,
            (_, None) => totals.unknown += 1,
        }
    }
    Ok(totals)
}

#[cfg(test)]
mod tests {
    use std::{collections::HashMap, convert::Infallible, future};

    use http::{Method, Request, Response, StatusCode};
    use kube::client::Body;
    use serde_json::{Value, json};
    use tower::service_fn;

    use super::*;

    const PODS: &str = "/api/v1/namespaces/team/pods";
    const DEPLOYMENTS: &str = "/apis/apps/v1/namespaces/team/deployments";
    const NODES: &str = "/api/v1/nodes";
    const NODE_METRICS: &str = "/apis/metrics.k8s.io/v1beta1/nodes";

    fn fixture(entries: [(&'static str, StatusCode, Value); 4]) -> Client {
        let mut entries: HashMap<_, _> = entries
            .into_iter()
            .map(|(path, status, body)| (path, (status, body)))
            .collect();
        Client::new(
            service_fn(move |request: Request<Body>| {
                assert_eq!(request.method(), Method::GET);
                assert_eq!(request.uri().query(), Some("&limit=500"));
                let (status, body) = entries
                    .remove(request.uri().path())
                    .expect("unexpected request");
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

    fn pod(name: &str, ready: Option<&str>) -> Value {
        let mut pod = json!({"metadata":{"name":name,"namespace":"team"}});
        if let Some(ready) = ready {
            pod["status"] =
                json!({"conditions":[{"type":"Ready","status":ready}],"phase":"Running"});
        }
        pod
    }

    fn deployment(name: &str, desired: u32, ready: Option<u32>, observed: u32) -> Value {
        let mut deployment = json!({
            "metadata":{"name":name,"namespace":"team","generation":2},
            "spec":{"replicas":desired,"selector":{},"template":{}},
            "status":{"replicas":desired,"observedGeneration":observed}
        });
        if let Some(ready) = ready {
            deployment["status"]["readyReplicas"] = json!(ready);
        }
        deployment
    }

    fn node(name: &str, ready: &str) -> Value {
        json!({"metadata":{"name":name,"uid":format!("uid-{name}")},
            "status":{"conditions":[{"type":"Ready","status":ready}]}})
    }

    fn list(version: &str, kind: &str, items: Vec<Value>) -> Value {
        json!({"apiVersion":version,"kind":kind,"items":items})
    }

    #[tokio::test]
    async fn counts_scoped_workload_readiness_and_cluster_nodes() {
        let client = fixture([
            (
                PODS,
                StatusCode::OK,
                list(
                    "v1",
                    "PodList",
                    vec![
                        pod("a", Some("True")),
                        pod("b", Some("False")),
                        pod("c", None),
                    ],
                ),
            ),
            (
                DEPLOYMENTS,
                StatusCode::OK,
                list(
                    "apps/v1",
                    "DeploymentList",
                    vec![
                        deployment("a", 2, Some(2), 2),
                        deployment("b", 2, None, 2),
                        deployment("c", 0, Some(0), 2),
                    ],
                ),
            ),
            (
                NODES,
                StatusCode::OK,
                list(
                    "v1",
                    "NodeList",
                    vec![node("a", "True"), node("b", "Unknown")],
                ),
            ),
            (
                NODE_METRICS,
                StatusCode::OK,
                list(
                    "metrics.k8s.io/v1beta1",
                    "NodeMetricsList",
                    vec![json!({
                        "metadata": {"name": "a"},
                        "timestamp": "2026-01-02T03:04:05Z",
                        "window": "30s",
                        "usage": {"cpu": "250m", "memory": "512Mi"}
                    })],
                ),
            ),
        ]);
        let overview = load(&client).await.unwrap();
        assert_eq!(overview.namespace, "team");
        let metrics = overview.node_metrics.unwrap();
        assert_eq!(metrics.len(), 1);
        assert_eq!(metrics[0].usage.cpu_nanocores, 250_000_000);
        assert_eq!(metrics[0].usage.memory_bytes, 512 * 1_048_576);
        assert_eq!(
            overview.pods.unwrap(),
            Readiness {
                total: 3,
                ready: 1,
                not_ready: 1,
                unknown: 1
            }
        );
        assert_eq!(
            overview.deployments.unwrap(),
            DeploymentTotals {
                total: 3,
                ready: 1,
                not_ready: 1,
                unknown: 0,
                desired_zero: 1,
                desired_replicas: 4,
                ready_replicas: Some(2)
            }
        );
        assert_eq!(
            overview.nodes.unwrap(),
            Readiness {
                total: 2,
                ready: 1,
                not_ready: 0,
                unknown: 1
            }
        );
    }

    #[tokio::test]
    async fn permission_errors_and_incomplete_reads_do_not_hide_known_zeroes() {
        let mut nodes = list("v1", "NodeList", vec![node("a", "True")]);
        nodes["metadata"]["continue"] = json!("private-token");
        let client = fixture([
            (
                PODS,
                StatusCode::FORBIDDEN,
                json!({"message":"private-message"}),
            ),
            (
                DEPLOYMENTS,
                StatusCode::OK,
                list("apps/v1", "DeploymentList", vec![]),
            ),
            (NODES, StatusCode::OK, nodes),
            (NODE_METRICS, StatusCode::NOT_FOUND, json!({})),
        ]);
        let overview = load(&client).await.unwrap();
        assert!(!format!("{overview:?}").contains("private"));
        assert!(matches!(
            overview.pods,
            Err(ResourceListError::Forbidden {
                resource: "pods",
                ..
            })
        ));
        assert_eq!(overview.deployments.unwrap().ready_replicas, Some(0));
        assert!(matches!(
            overview.node_metrics,
            Err(MetricsError::ApiAbsent)
        ));
        assert!(matches!(
            overview.nodes,
            Err(NodeInventoryError::IncompleteSnapshot)
        ));
    }

    #[tokio::test]
    async fn stale_deployment_status_and_cross_namespace_pods_fail_closed() {
        let mut other = pod("a", Some("True"));
        other["metadata"]["namespace"] = json!("other");
        let client = fixture([
            (PODS, StatusCode::OK, list("v1", "PodList", vec![other])),
            (
                DEPLOYMENTS,
                StatusCode::OK,
                list(
                    "apps/v1",
                    "DeploymentList",
                    vec![
                        deployment("a", 2, Some(2), 1),
                        deployment("b", 1, Some(1), 2),
                    ],
                ),
            ),
            (NODES, StatusCode::FORBIDDEN, json!({})),
            (NODE_METRICS, StatusCode::FORBIDDEN, json!({})),
        ]);
        let overview = load(&client).await.unwrap();
        assert!(matches!(
            overview.pods,
            Err(ResourceListError::InvalidResponse("pods"))
        ));
        assert!(matches!(overview.nodes, Err(NodeInventoryError::Forbidden)));
        let deployments = overview.deployments.unwrap();
        assert_eq!(
            (
                deployments.ready,
                deployments.unknown,
                deployments.desired_replicas
            ),
            (1, 1, 3)
        );
        assert_eq!(deployments.ready_replicas, None);
    }
}
