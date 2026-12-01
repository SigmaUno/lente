use k8s_openapi::{
    apimachinery::pkg::{
        api::resource::Quantity,
        apis::meta::v1::{ListMeta, ObjectMeta, Time},
    },
    jiff::{SignedDuration, Timestamp},
    serde::{Deserialize, de::DeserializeOwned},
};
use kube::{
    Client, Config,
    api::{ListParams, Request},
};
use thiserror::Error;

use crate::resources::{
    MAX_ITEMS, ResourceListError, client, dns_subdomain, request_json, validate_namespace,
};

const API_VERSION: &str = "metrics.k8s.io/v1beta1";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResourceMetric {
    pub name: String,
    pub namespace: Option<String>,
    pub timestamp: Timestamp,
    pub window: String,
    pub usage: ResourceUsage,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ResourceUsage {
    pub cpu_nanocores: u64,
    pub memory_bytes: u64,
}

#[derive(Debug, Error)]
pub enum MetricsError {
    #[error("The cluster does not serve the Kubernetes Metrics API endpoint.")]
    ApiAbsent,
    #[error("The Kubernetes Metrics API is temporarily unavailable.")]
    ApiUnavailable,
    #[error(
        "Permission denied. The selected credentials need permission to list {0} in the metrics.k8s.io API group."
    )]
    Forbidden(&'static str),
    #[error("The Kubernetes Metrics API returned invalid {0} metrics.")]
    InvalidResponse(&'static str),
    #[error("The {0} metrics snapshot exceeds the browser's single-page limit.")]
    IncompleteSnapshot(&'static str),
    #[error(transparent)]
    Request(#[from] ResourceListError),
}

pub async fn list_pod_metrics(config: Config) -> Result<Vec<ResourceMetric>, MetricsError> {
    pod_metrics(&client(config)?).await
}

pub async fn list_node_metrics(config: Config) -> Result<Vec<ResourceMetric>, MetricsError> {
    node_metrics(&client(config)?).await
}

pub(crate) async fn pod_metrics(client: &Client) -> Result<Vec<ResourceMetric>, MetricsError> {
    snapshot(client, Some(client.default_namespace()), |pod: PodUsage| {
        if pod.containers.is_empty() {
            return None;
        }
        pod.containers
            .into_iter()
            .try_fold(ResourceUsage::default(), |total, container| {
                let usage = usage(container.usage)?;
                Some(ResourceUsage {
                    cpu_nanocores: total.cpu_nanocores.checked_add(usage.cpu_nanocores)?,
                    memory_bytes: total.memory_bytes.checked_add(usage.memory_bytes)?,
                })
            })
    })
    .await
}

pub(crate) async fn node_metrics(client: &Client) -> Result<Vec<ResourceMetric>, MetricsError> {
    snapshot(client, None, |node: UsageSample| usage(node.usage)).await
}

#[derive(Deserialize)]
#[serde(crate = "k8s_openapi::serde", rename_all = "camelCase")]
struct MetricsList<T> {
    api_version: String,
    kind: String,
    #[serde(default)]
    metadata: ListMeta,
    items: Vec<MetricsItem<T>>,
}

#[derive(Deserialize)]
#[serde(crate = "k8s_openapi::serde", rename_all = "camelCase")]
struct MetricsItem<T> {
    api_version: Option<String>,
    kind: Option<String>,
    metadata: ObjectMeta,
    timestamp: Time,
    window: String,
    #[serde(flatten)]
    data: T,
}

#[derive(Deserialize)]
#[serde(crate = "k8s_openapi::serde")]
struct PodUsage {
    containers: Vec<UsageSample>,
}

#[derive(Deserialize)]
#[serde(crate = "k8s_openapi::serde")]
struct UsageSample {
    usage: UsageQuantities,
}

#[derive(Deserialize)]
#[serde(crate = "k8s_openapi::serde")]
struct UsageQuantities {
    cpu: Quantity,
    memory: Quantity,
}

async fn snapshot<T: DeserializeOwned>(
    client: &Client,
    namespace: Option<&str>,
    usage: impl Fn(T) -> Option<ResourceUsage>,
) -> Result<Vec<ResourceMetric>, MetricsError> {
    let (resource, kind, list_kind, path) = if let Some(namespace) = namespace {
        validate_namespace(namespace)?;
        (
            "pods",
            "PodMetrics",
            "PodMetricsList",
            format!("/apis/{API_VERSION}/namespaces/{namespace}/pods"),
        )
    } else {
        (
            "nodes",
            "NodeMetrics",
            "NodeMetricsList",
            format!("/apis/{API_VERSION}/nodes"),
        )
    };
    let request = Request::new(path)
        .list(&ListParams::default().limit(MAX_ITEMS))
        .map_err(|_| ResourceListError::ClientSetup)?;
    let list: MetricsList<T> = request_json(client, request, "Kubernetes resource metrics")
        .await
        .map_err(|err| match err {
            ResourceListError::Api { status: 404, .. } => MetricsError::ApiAbsent,
            ResourceListError::Api { status: 503, .. } => MetricsError::ApiUnavailable,
            ResourceListError::Api { status: 403, .. } => MetricsError::Forbidden(resource),
            ResourceListError::InvalidResponse(_) => MetricsError::InvalidResponse(resource),
            err => err.into(),
        })?;
    let invalid = || MetricsError::InvalidResponse(resource);
    if list.api_version != API_VERSION || list.kind != list_kind {
        return Err(invalid());
    }
    // simplify: Require one complete page; use bounded pagination for larger snapshots.
    if list.items.len() > MAX_ITEMS as usize
        || list
            .metadata
            .continue_
            .is_some_and(|token| !token.is_empty())
    {
        return Err(MetricsError::IncompleteSnapshot(resource));
    }
    let mut samples = Vec::with_capacity(list.items.len());
    for item in list.items {
        let declared_namespace = item.metadata.namespace.filter(|ns| !ns.is_empty());
        if declared_namespace.as_deref() != namespace
            || item
                .api_version
                .as_deref()
                .is_some_and(|value| value != API_VERSION)
            || item.kind.as_deref().is_some_and(|value| value != kind)
            || !item
                .window
                .parse::<SignedDuration>()
                .is_ok_and(|window| !window.is_negative())
        {
            return Err(invalid());
        }
        let name = item
            .metadata
            .name
            .filter(|name| dns_subdomain(name))
            .ok_or_else(invalid)?;
        samples.push(ResourceMetric {
            name,
            namespace: declared_namespace,
            timestamp: item.timestamp.0,
            window: item.window,
            usage: usage(item.data).ok_or_else(invalid)?,
        });
    }
    samples.sort_unstable_by(|left, right| left.name.cmp(&right.name));
    if samples.windows(2).any(|pair| pair[0].name == pair[1].name) {
        return Err(invalid());
    }
    Ok(samples)
}

fn usage(usage: UsageQuantities) -> Option<ResourceUsage> {
    Some(ResourceUsage {
        cpu_nanocores: scaled_quantity(&usage.cpu.0, 9)?,
        memory_bytes: scaled_quantity(&usage.memory.0, 0)?,
    })
}

pub(crate) fn scaled_quantity(quantity: &str, decimal_places: i32) -> Option<u64> {
    u64::try_from(scaled_quantity_wide(quantity, decimal_places)?).ok()
}

pub(crate) fn scaled_quantity_wide(quantity: &str, decimal_places: i32) -> Option<u128> {
    let unsigned = quantity.strip_prefix('+').unwrap_or(quantity);
    let suffix_at = unsigned
        .find(|c: char| !c.is_ascii_digit() && c != '.')
        .unwrap_or(unsigned.len());
    let (number, suffix) = unsigned.split_at(suffix_at);
    let (whole, fraction) = number.split_once('.').unwrap_or((number, ""));
    if (whole.is_empty() && fraction.is_empty()) || !fraction.bytes().all(|c| c.is_ascii_digit()) {
        return None;
    }
    let fraction = fraction.trim_end_matches('0');
    let mantissa = whole
        .bytes()
        .chain(fraction.bytes())
        .try_fold(0_u128, |value, digit| {
            value.checked_mul(10)?.checked_add(u128::from(digit - b'0'))
        })?;
    let (decimal, binary): (i32, u32) = match suffix {
        "" => (0, 0),
        "n" => (-9, 0),
        "u" => (-6, 0),
        "m" => (-3, 0),
        "k" => (3, 0),
        "M" => (6, 0),
        "G" => (9, 0),
        "T" => (12, 0),
        "P" => (15, 0),
        "E" => (18, 0),
        "Ki" => (0, 10),
        "Mi" => (0, 20),
        "Gi" => (0, 30),
        "Ti" => (0, 40),
        "Pi" => (0, 50),
        "Ei" => (0, 60),
        exponent => (exponent.strip_prefix(['e', 'E'])?.parse().ok()?, 0),
    };
    if mantissa == 0 {
        return Some(0);
    }
    let exponent = decimal
        .checked_add(decimal_places)?
        .checked_sub(i32::try_from(fraction.len()).ok()?)?;
    let mantissa = mantissa.checked_mul(1_u128 << binary)?;
    let value = if exponent >= 0 {
        mantissa.checked_mul(10_u128.checked_pow(exponent as u32)?)?
    } else if let Some(divisor) = 10_u128.checked_pow(exponent.unsigned_abs()) {
        mantissa.div_ceil(divisor)
    } else {
        1
    };
    Some(value)
}

#[cfg(test)]
mod tests {
    use std::{convert::Infallible, future};

    use http::{Method, Request, Response, StatusCode};
    use kube::client::Body;
    use serde_json::{Value, json};
    use tower::service_fn;

    use super::*;

    const PODS: &str = "/apis/metrics.k8s.io/v1beta1/namespaces/team/pods";
    const NODES: &str = "/apis/metrics.k8s.io/v1beta1/nodes";
    const TIMESTAMP: &str = "2026-11-30T09:02:00.123456789Z";

    fn fixture(namespace: &str, path: &'static str, status: StatusCode, body: Value) -> Client {
        let mut body = Some(body.to_string().into_bytes());
        Client::new(
            service_fn(move |request: Request<Body>| {
                assert_eq!(request.method(), Method::GET);
                assert_eq!(request.uri().path(), path);
                assert_eq!(request.uri().query(), Some("&limit=500"));
                future::ready(Ok::<_, Infallible>(
                    Response::builder()
                        .status(status)
                        .body(Body::from(body.take().expect("unexpected metrics request")))
                        .unwrap(),
                ))
            }),
            namespace,
        )
    }

    fn node() -> Value {
        json!({"metadata":{"name":"worker-1"},"timestamp":TIMESTAMP,"window":"30s",
            "usage":{"cpu":"1.25e0","memory":"8Gi"}})
    }

    fn node_list(items: Vec<Value>) -> Value {
        json!({"apiVersion":API_VERSION,"kind":"NodeMetricsList","items":items})
    }

    #[tokio::test]
    async fn reads_scoped_usage_and_preserves_sample_time_and_window() {
        let client = fixture(
            "team",
            PODS,
            StatusCode::OK,
            json!({
                "apiVersion":API_VERSION,"kind":"PodMetricsList","items":[{
                    "metadata":{"name":"app","namespace":"team"},"timestamp":TIMESTAMP,"window":"1m30.5s",
                    "containers":[
                        {"name":"app","usage":{"cpu":"0.1255","memory":"1.5Mi"},
                         "resources":{"requests":{"cpu":"4","memory":"1Gi"}}},
                        {"name":"sidecar","usage":{"cpu":"250000n","memory":"512Ki"}}
                    ]
                }]
            }),
        );
        let timestamp = TIMESTAMP.parse().unwrap();
        assert_eq!(
            pod_metrics(&client).await.unwrap(),
            [ResourceMetric {
                name: "app".into(),
                namespace: Some("team".into()),
                timestamp,
                window: "1m30.5s".into(),
                usage: ResourceUsage {
                    cpu_nanocores: 125_750_000,
                    memory_bytes: 2_097_152
                },
            }]
        );

        let client = fixture(
            "ignored/namespace",
            NODES,
            StatusCode::OK,
            node_list(vec![node()]),
        );
        assert_eq!(
            node_metrics(&client).await.unwrap(),
            [ResourceMetric {
                name: "worker-1".into(),
                namespace: None,
                timestamp,
                window: "30s".into(),
                usage: ResourceUsage {
                    cpu_nanocores: 1_250_000_000,
                    memory_bytes: 8_589_934_592
                },
            }]
        );
    }

    #[tokio::test]
    async fn distinguishes_missing_denied_empty_and_invalid_snapshots() {
        let private = json!({"message":"synthetic-secret"});
        let missing = fixture("team", NODES, StatusCode::NOT_FOUND, private.clone());
        assert!(matches!(
            node_metrics(&missing).await,
            Err(MetricsError::ApiAbsent)
        ));
        let unavailable = fixture(
            "team",
            NODES,
            StatusCode::SERVICE_UNAVAILABLE,
            private.clone(),
        );
        assert!(matches!(
            node_metrics(&unavailable).await,
            Err(MetricsError::ApiUnavailable)
        ));
        let denied = fixture("team", PODS, StatusCode::FORBIDDEN, private);
        let error = pod_metrics(&denied).await.unwrap_err();
        assert!(matches!(error, MetricsError::Forbidden("pods")));
        assert!(!error.to_string().contains("synthetic-secret"));
        let empty = fixture("team", NODES, StatusCode::OK, node_list(Vec::new()));
        assert!(node_metrics(&empty).await.unwrap().is_empty());
        let mut incomplete = node_list(Vec::new());
        incomplete["metadata"] = json!({"continue":"opaque"});
        let client = fixture("team", NODES, StatusCode::OK, incomplete);
        assert!(matches!(
            node_metrics(&client).await,
            Err(MetricsError::IncompleteSnapshot("nodes"))
        ));

        for (path, replacement) in [
            ("/usage/cpu", json!("-7m")),
            ("/usage/memory", json!("2MiB")),
            ("/usage/memory", Value::Null),
            ("/timestamp", json!("yesterday")),
            ("/window", json!("invalid")),
        ] {
            let mut item = node();
            *item.pointer_mut(path).unwrap() = replacement;
            let client = fixture("team", NODES, StatusCode::OK, node_list(vec![item]));
            assert!(matches!(
                node_metrics(&client).await,
                Err(MetricsError::InvalidResponse("nodes"))
            ));
        }
    }

    #[test]
    fn scales_quantities_without_floating_point_or_wrapping() {
        for (value, decimals, expected) in [
            ("1m", 9, Some(1_000_000)),
            (".5u", 9, Some(500)),
            ("+1.25e-3", 9, Some(1_250_000)),
            ("7n", 9, Some(7)),
            ("1.5G", 0, Some(1_500_000_000)),
            ("100m", 0, Some(1)),
            ("0", 0, Some(0)),
            ("18446744073709551615", 0, Some(u64::MAX)),
            ("18446744073709551616", 0, None),
            ("1e40", 0, None),
            ("1.2.3Mi", 0, None),
        ] {
            assert_eq!(scaled_quantity(value, decimals), expected, "{value}");
        }
    }
}
