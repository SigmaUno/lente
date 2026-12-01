use http::{StatusCode, header};
use k8s_openapi::{jiff::Timestamp, serde::Deserialize};
use kube::{Client, Config};
use serde_json::Value;
use thiserror::Error;

use crate::{
    resources::{
        MAX_ITEMS, ResourceListError, client, request_json_with_status, validate_namespace,
    },
    service_proxy::{ServiceProxy, ServiceProxyError},
};

const MAX_WINDOW_SECONDS: i64 = 7 * 24 * 60 * 60;

pub use crate::service_proxy::ServiceProxySource as OpenCostService;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(crate = "k8s_openapi::serde")]
pub struct AllocationWindow {
    pub start: Timestamp,
    pub end: Timestamp,
}

#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(crate = "k8s_openapi::serde", rename_all = "camelCase")]
pub struct AllocationCosts {
    pub total_cost: Option<f64>,
    pub cpu_cost: Option<f64>,
    pub gpu_cost: Option<f64>,
    pub ram_cost: Option<f64>,
    pub pv_cost: Option<f64>,
    pub network_cost: Option<f64>,
    pub load_balancer_cost: Option<f64>,
    pub shared_cost: Option<f64>,
    pub external_cost: Option<f64>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct NamespaceAllocation {
    pub namespace: String,
    pub window: AllocationWindow,
    pub costs: AllocationCosts,
}

#[derive(Debug, Error)]
pub enum OpenCostError {
    #[error("Select a Kubernetes Service with a valid namespace, name, UID, and TCP port.")]
    InvalidSource,
    #[error("Choose a time window from one minute to seven days using whole seconds.")]
    InvalidWindow,
    #[error("The selected OpenCost Service was not found. Refresh the Service selection.")]
    ServiceNotFound,
    #[error("The selected Service changed or was replaced. Refresh the Service selection.")]
    ServiceChanged,
    #[error("The selected credentials need permission to get the OpenCost Service.")]
    ServiceForbidden,
    #[error("Access to the OpenCost proxy was denied. Check permission to get services/proxy.")]
    ProxyForbidden,
    #[error("The selected OpenCost Service or its allocation endpoint is unavailable.")]
    Unavailable,
    #[error("The OpenCost allocation response is malformed or does not match the query.")]
    Malformed,
    #[error("The OpenCost response exceeded the size or namespace limit.")]
    Oversized,
    #[error(transparent)]
    Request(#[from] ResourceListError),
}

pub async fn namespace_allocations(
    config: Config,
    source: &OpenCostService,
    window: AllocationWindow,
) -> Result<Vec<NamespaceAllocation>, OpenCostError> {
    allocations(&client(config)?, source, window).await
}

pub(crate) async fn allocations(
    client: &Client,
    source: &OpenCostService,
    window: AllocationWindow,
) -> Result<Vec<NamespaceAllocation>, OpenCostError> {
    let service = ServiceProxy::new(source)?;
    if !(60..=MAX_WINDOW_SECONDS).contains(
        &window
            .end
            .as_second()
            .saturating_sub(window.start.as_second()),
    ) || window.start.subsec_nanosecond() != 0
        || window.end.subsec_nanosecond() != 0
    {
        return Err(OpenCostError::InvalidWindow);
    }

    service.verify(client).await?;
    let path = service.path();
    let request = http::Request::get(format!(
        "{path}/allocation/compute?window={}%2C{}&aggregate=namespace",
        window.start, window.end
    ))
    .header(header::ACCEPT, "application/json")
    .body(Vec::new())
    .map_err(|_| ResourceListError::ClientSetup)?;
    let (status, response): (_, Value) =
        request_json_with_status(client, request, "OpenCost allocations")
            .await
            .map_err(proxy_error)?;
    if status != StatusCode::OK {
        return Err(OpenCostError::Malformed);
    }
    let result = parse_allocations(&response, window)?;
    // The proxy addresses the Service by name, so check its identity again before returning data.
    service.verify(client).await?;
    Ok(result)
}

impl From<ServiceProxyError> for OpenCostError {
    fn from(error: ServiceProxyError) -> Self {
        match error {
            ServiceProxyError::InvalidSource => Self::InvalidSource,
            ServiceProxyError::NotFound => Self::ServiceNotFound,
            ServiceProxyError::Changed => Self::ServiceChanged,
            ServiceProxyError::Forbidden => Self::ServiceForbidden,
            ServiceProxyError::Unavailable => Self::Unavailable,
            ServiceProxyError::Malformed => Self::Malformed,
            ServiceProxyError::Request(error) => proxy_error(error),
        }
    }
}

fn proxy_error(error: ResourceListError) -> OpenCostError {
    match error {
        ResourceListError::Api { status: 403, .. } => OpenCostError::ProxyForbidden,
        ResourceListError::Api { .. }
        | ResourceListError::Connection
        | ResourceListError::Timeout(_) => OpenCostError::Unavailable,
        ResourceListError::SnapshotTooLarge(_) => OpenCostError::Oversized,
        ResourceListError::InvalidResponse(_) => OpenCostError::Malformed,
        error => error.into(),
    }
}

fn parse_allocations(
    response: &Value,
    requested: AllocationWindow,
) -> Result<Vec<NamespaceAllocation>, OpenCostError> {
    match response["code"].as_u64() {
        Some(200) => {}
        Some(400..=599) => return Err(OpenCostError::Unavailable),
        _ => return Err(OpenCostError::Malformed),
    }
    let sets = response["data"]
        .as_array()
        .ok_or(OpenCostError::Malformed)?;
    let set = match sets.as_slice() {
        [] => return Ok(Vec::new()),
        [set] => set.as_object().ok_or(OpenCostError::Malformed)?,
        _ => return Err(OpenCostError::Malformed),
    };
    let mut allocations = Vec::new();
    for (namespace, value) in set {
        if matches!(
            namespace.as_str(),
            "__external__" | "__idle__" | "__shared__" | "__unallocated__" | "__unmounted__"
        ) {
            continue;
        }
        if allocations.len() == MAX_ITEMS as usize {
            return Err(OpenCostError::Oversized);
        }
        if validate_namespace(namespace).is_err()
            || !value.is_object()
            || !value["window"].is_object()
            || (!value["name"].is_null() && value["name"] != namespace.as_str())
            || (!value["properties"].is_null() && !value["properties"].is_object())
            || (!value["properties"]["namespace"].is_null()
                && value["properties"]["namespace"] != namespace.as_str())
        {
            return Err(OpenCostError::Malformed);
        }
        let window = AllocationWindow::deserialize(&value["window"])
            .map_err(|_| OpenCostError::Malformed)?;
        if window.start < requested.start
            || window.end > requested.end
            || window.start >= window.end
        {
            return Err(OpenCostError::Malformed);
        }
        let costs = AllocationCosts::deserialize(value).map_err(|_| OpenCostError::Malformed)?;
        allocations.push(NamespaceAllocation {
            namespace: namespace.clone(),
            window,
            costs,
        });
    }
    Ok(allocations)
}

#[cfg(test)]
mod tests {
    use std::{collections::VecDeque, convert::Infallible, future};

    use http::{Method, Response};
    use kube::client::Body;
    use serde_json::json;
    use tower::service_fn;

    use super::*;

    const START: &str = "2026-11-01T10:00:00Z";
    const END: &str = "2026-11-01T11:00:00Z";
    const SERVICE: &str = "/api/v1/namespaces/cost-system/services/opencost";
    const PROXY: &str =
        "/api/v1/namespaces/cost-system/services/opencost:9003/proxy/allocation/compute";

    fn source() -> OpenCostService {
        OpenCostService {
            namespace: "cost-system".into(),
            name: "opencost".into(),
            uid: "uid-opencost".into(),
            port: 9003,
        }
    }

    fn window() -> AllocationWindow {
        AllocationWindow {
            start: START.parse().unwrap(),
            end: END.parse().unwrap(),
        }
    }

    fn service() -> Value {
        json!({
            "apiVersion":"v1", "kind":"Service",
            "metadata":{"namespace":"cost-system","name":"opencost","uid":"uid-opencost"},
            "spec":{"ports":[{"port":9003,"name":"api","protocol":"TCP"},{"port":9090,"name":"ui"}]}
        })
    }

    fn fixture(steps: impl IntoIterator<Item = (&'static str, StatusCode, Vec<u8>)>) -> Client {
        let mut steps = VecDeque::from_iter(steps);
        Client::new(
            service_fn(move |request: http::Request<Body>| {
                let (path, status, body) = steps.pop_front().expect("unexpected request");
                assert_eq!(request.method(), Method::GET);
                assert_eq!(request.uri().path(), path);
                if path == PROXY {
                    assert_eq!(
                        request.uri().query(),
                        Some(
                            "window=2026-11-01T10:00:00Z%2C2026-11-01T11:00:00Z&aggregate=namespace"
                        )
                    );
                    assert_eq!(request.headers()[header::ACCEPT], "application/json");
                } else {
                    assert!(request.uri().query().is_none());
                }
                let mut response = Response::builder().status(status);
                if status.is_redirection() {
                    response =
                        response.header(header::LOCATION, "https://fixture.invalid/another-path");
                }
                future::ready(Ok::<_, Infallible>(
                    response.body(Body::from(body)).unwrap(),
                ))
            }),
            "browsed-namespace",
        )
    }

    fn reply(
        path: &'static str,
        status: StatusCode,
        value: Value,
    ) -> (&'static str, StatusCode, Vec<u8>) {
        (path, status, serde_json::to_vec(&value).unwrap())
    }

    fn service_ok() -> (&'static str, StatusCode, Vec<u8>) {
        reply(SERVICE, StatusCode::OK, service())
    }

    #[tokio::test]
    async fn uses_only_the_verified_service_and_returns_curated_namespace_data() {
        let result = json!({"code":200,"data":[{
            "web":{
                "name":"web",
                "properties":{"namespace":"web","labels":{"private-label":"private-value"}},
                "window":{"start":START,"end":END},
                "totalCost":2.75,"cpuCost":1.25,"gpuCost":null,"ramCost":0.0,"pvCost":0.5,
                "networkCost":0.75,"loadBalancerCost":0.25,"sharedCost":0.125,"externalCost":-0.125,
                "providerMetadata":"private-value"
            },
            "__idle__":{"private-field":"ignored"},
            "__unmounted__":{"private-field":"ignored"}
        }]});
        let client = fixture([
            service_ok(),
            reply(PROXY, StatusCode::OK, result),
            service_ok(),
        ]);
        let rows = allocations(&client, &source(), window()).await.unwrap();
        let [row] = rows.as_slice() else {
            panic!("expected one namespace")
        };
        assert_eq!(row.namespace, "web");
        assert_eq!(row.window, window());
        assert_eq!(row.costs.total_cost, Some(2.75));
        assert_eq!(row.costs.cpu_cost, Some(1.25));
        assert_eq!(row.costs.gpu_cost, None);
        assert_eq!(row.costs.ram_cost, Some(0.0));
        assert_eq!(row.costs.pv_cost, Some(0.5));
        assert_eq!(row.costs.network_cost, Some(0.75));
        assert_eq!(row.costs.load_balancer_cost, Some(0.25));
        assert_eq!(row.costs.shared_cost, Some(0.125));
        assert_eq!(row.costs.external_cost, Some(-0.125));
        assert!(!format!("{rows:?}").contains("private"));
    }

    #[tokio::test]
    async fn fails_closed_when_source_window_or_port_is_invalid() {
        for source in [
            OpenCostService {
                name: "opencost:9003/../other".into(),
                ..source()
            },
            OpenCostService {
                namespace: "other?anything".into(),
                ..source()
            },
            OpenCostService {
                uid: "".into(),
                ..source()
            },
            OpenCostService {
                port: 0,
                ..source()
            },
        ] {
            assert!(matches!(
                allocations(&fixture([]), &source, window()).await,
                Err(OpenCostError::InvalidSource)
            ));
        }
        for end in [
            START,
            "2026-11-01T09:00:00Z",
            "2026-11-01T10:00:01Z",
            "2026-11-09T10:00:00Z",
            "2026-11-01T11:00:00.5Z",
        ] {
            let window = AllocationWindow {
                end: end.parse().unwrap(),
                ..window()
            };
            assert!(matches!(
                allocations(&fixture([]), &source(), window).await,
                Err(OpenCostError::InvalidWindow)
            ));
        }
        for field in ["namespace", "name", "uid"] {
            let mut changed = service();
            changed["metadata"][field] = json!("replacement");
            let client = fixture([reply(SERVICE, StatusCode::OK, changed)]);
            assert!(matches!(
                allocations(&client, &source(), window()).await,
                Err(OpenCostError::ServiceChanged)
            ));
        }

        let mut duplicate = service();
        duplicate["spec"]["ports"][1]["port"] = json!(9003);
        duplicate["spec"]["ports"][1]["protocol"] = json!("UDP");
        let mut udp = service();
        udp["spec"]["ports"][0]["protocol"] = json!("UDP");
        let mut wrong_port = service();
        wrong_port["spec"]["ports"][0]["port"] = json!(9004);
        for invalid in [duplicate, udp, wrong_port] {
            let client = fixture([reply(SERVICE, StatusCode::OK, invalid)]);
            assert!(matches!(
                allocations(&client, &source(), window()).await,
                Err(OpenCostError::InvalidSource)
            ));
        }

        let mut external = service();
        external["spec"]["type"] = json!("ExternalName");
        external["spec"]["externalName"] = json!("fixture.invalid");
        let client = fixture([reply(SERVICE, StatusCode::OK, external)]);
        assert!(matches!(
            allocations(&client, &source(), window()).await,
            Err(OpenCostError::Unavailable)
        ));
    }

    #[tokio::test]
    async fn distinguishes_empty_denied_missing_and_unavailable() {
        let empty = json!({"code":200,"data":[{}]});
        let client = fixture([
            service_ok(),
            reply(PROXY, StatusCode::OK, empty.clone()),
            service_ok(),
        ]);
        assert!(
            allocations(&client, &source(), window())
                .await
                .unwrap()
                .is_empty()
        );

        let mut changed = service();
        changed["metadata"]["uid"] = json!("replacement");
        let client = fixture([
            service_ok(),
            reply(PROXY, StatusCode::OK, empty),
            reply(SERVICE, StatusCode::OK, changed),
        ]);
        assert!(matches!(
            allocations(&client, &source(), window()).await,
            Err(OpenCostError::ServiceChanged)
        ));

        for (path, status, expected) in [
            (
                SERVICE,
                StatusCode::NOT_FOUND,
                OpenCostError::ServiceNotFound,
            ),
            (
                SERVICE,
                StatusCode::FORBIDDEN,
                OpenCostError::ServiceForbidden,
            ),
            (PROXY, StatusCode::FORBIDDEN, OpenCostError::ProxyForbidden),
            (PROXY, StatusCode::NOT_FOUND, OpenCostError::Unavailable),
            (
                PROXY,
                StatusCode::SERVICE_UNAVAILABLE,
                OpenCostError::Unavailable,
            ),
            (PROXY, StatusCode::FOUND, OpenCostError::Unavailable),
        ] {
            let error = reply(path, status, json!({"message":"private-fixture"}));
            let client = if path == SERVICE {
                fixture(vec![error])
            } else {
                fixture(vec![service_ok(), error])
            };
            let result = allocations(&client, &source(), window()).await.unwrap_err();
            assert_eq!(
                std::mem::discriminant(&result),
                std::mem::discriminant(&expected)
            );
            assert!(!format!("{result:?} {result}").contains("private-fixture"));
        }
    }

    #[tokio::test]
    async fn rejects_malformed_and_oversized_responses_without_partial_results() {
        let valid_window = json!({"start":START,"end":END});
        for body in [
            json!({"code":200}),
            json!({"code":200,"data":[{},{}]}),
            json!({"code":200,"data":[{"web":{"window":valid_window,"totalCost":"private-cost"}}]}),
            json!({"code":200,"data":[{"web":{"window":valid_window,"properties":{"namespace":"other"}}}]}),
            json!({"code":200,"data":[{"web":{"window":{"start":"2026-10-31T10:00:00Z","end":END}}}]}),
        ] {
            let client = fixture([service_ok(), reply(PROXY, StatusCode::OK, body)]);
            let result = allocations(&client, &source(), window()).await.unwrap_err();
            assert!(matches!(result, OpenCostError::Malformed));
            assert!(!format!("{result:?} {result}").contains("private-cost"));
        }
        let large = (PROXY, StatusCode::OK, vec![b' '; 8 * 1024 * 1024 + 1]);
        let client = fixture([service_ok(), large]);
        assert!(matches!(
            allocations(&client, &source(), window()).await,
            Err(OpenCostError::Oversized)
        ));

        let rows: serde_json::Map<String, Value> = (0..=MAX_ITEMS)
            .map(|index| (format!("namespace-{index}"), json!({"window":valid_window})))
            .collect();
        let client = fixture([
            service_ok(),
            reply(PROXY, StatusCode::OK, json!({"code":200,"data":[rows]})),
        ]);
        assert!(matches!(
            allocations(&client, &source(), window()).await,
            Err(OpenCostError::Oversized)
        ));
    }
}
