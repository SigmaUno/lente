use std::fmt::Write;

use http::{StatusCode, header};
use k8s_openapi::{api::core::v1::Pod, jiff::Timestamp};
use kube::{
    Client, Config,
    api::{GetParams, Request, Resource},
};
use serde_json::Value;
use thiserror::Error;

use crate::{
    resources::{
        ResourceListError, client, dns_subdomain, request_json_with_status, valid_resource_uid,
        validate_namespace,
    },
    service_proxy::ServiceProxy,
};

pub use crate::service_proxy::{ServiceProxyError, ServiceProxySource};

const LOOKBACK_SECONDS: i64 = 5 * 60;
const MAX_RANGE_SECONDS: i64 = 24 * 60 * 60;
const MAX_POINTS: i64 = 1001;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PodHistoryTarget {
    pub namespace: String,
    pub name: String,
    pub uid: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HistoryRange {
    pub start: Timestamp,
    pub end: Timestamp,
    pub step_seconds: u32,
}

#[derive(Debug, Clone, PartialEq)]
pub struct HistoryPoint {
    pub at: Timestamp,
    /// Five-minute CPU counter rate, in cores.
    pub cpu_cores: Option<f64>,
    /// Latest reported working set in the five-minute interval, in bytes.
    pub memory_working_set_bytes: Option<f64>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct PodHistory {
    pub source: ServiceProxySource,
    pub pod: PodHistoryTarget,
    pub pod_created_at: Timestamp,
    pub range: HistoryRange,
    /// One entry per evaluation step. A missing metric is represented by None.
    pub points: Vec<HistoryPoint>,
}

#[derive(Debug, Error)]
pub enum PodHistoryError {
    #[error("Select a Pod with a valid name and UID in the active namespace.")]
    InvalidPod,
    #[error("The selected Pod was not found. Refresh the Pod list.")]
    PodNotFound,
    #[error("The selected credentials need permission to get this Pod.")]
    PodForbidden,
    #[error("The selected Pod changed or was replaced. Refresh the Pod list.")]
    PodChanged,
    #[error("The Kubernetes API returned invalid Pod identity or creation time.")]
    InvalidPodResponse,
    #[error(
        "Choose a whole-second range of at most 24 hours, a step of 15 to 3600 seconds, and at most 1001 points."
    )]
    InvalidRange,
    #[error(transparent)]
    Source(#[from] ServiceProxyError),
    #[error("Access to Prometheus was denied. Check access to services/proxy.")]
    ProxyForbidden,
    #[error("The selected Prometheus query endpoint is unavailable.")]
    Unavailable,
    #[error("Prometheus reported warnings for this query. No history was returned.")]
    Incomplete,
    #[error("The Prometheus response did not match the requested Pod or evaluation steps.")]
    Malformed,
    #[error("The Prometheus response exceeded the size or sample limit.")]
    Oversized,
    #[error(transparent)]
    Request(#[from] ResourceListError),
}

/// The selected Service must provide a trusted single-cluster cAdvisor view with one
/// scrape per container series. Prometheus attributes these metrics by namespace and
/// Pod name. Kubernetes UID checks and the creation-time cutoff guard Pod replacement
/// but cannot authenticate which cluster or Pod generated a Prometheus sample.
pub async fn pod_history(
    config: Config,
    source: &ServiceProxySource,
    pod: &PodHistoryTarget,
    range: HistoryRange,
) -> Result<PodHistory, PodHistoryError> {
    history(&client(config)?, source, pod, range).await
}

pub(crate) async fn history(
    client: &Client,
    source: &ServiceProxySource,
    pod: &PodHistoryTarget,
    range: HistoryRange,
) -> Result<PodHistory, PodHistoryError> {
    let service = ServiceProxy::new(source)?;
    let start = range.start.as_second();
    let end = range.end.as_second();
    let step = i64::from(range.step_seconds);
    let span = end - start;
    if !(15..=3600).contains(&step)
        || !(step..=MAX_RANGE_SECONDS).contains(&span)
        || span / step + 1 > MAX_POINTS
        || range.start.subsec_nanosecond() != 0
        || range.end.subsec_nanosecond() != 0
    {
        return Err(PodHistoryError::InvalidRange);
    }
    if validate_namespace(&pod.namespace).is_err()
        || pod.namespace != client.default_namespace()
        || !dns_subdomain(&pod.name)
        || !valid_resource_uid(&pod.uid)
    {
        return Err(PodHistoryError::InvalidPod);
    }

    let pod_request = Request::new(Pod::url_path(&(), Some(&pod.namespace)))
        .get(&pod.name, &GetParams::default())
        .map_err(|_| PodHistoryError::InvalidPod)?;
    let created = verify_pod(client, pod_request.clone(), pod).await?;
    service.verify(client).await?;

    let mut points = (start..=end)
        .step_by(step as usize)
        .map(|time| {
            Ok(HistoryPoint {
                at: Timestamp::from_second(time).map_err(|_| PodHistoryError::InvalidRange)?,
                cpu_cores: None,
                memory_working_set_bytes: None,
            })
        })
        .collect::<Result<Vec<_>, PodHistoryError>>()?;
    // Keep both lookbacks within the verified Pod's lifetime without shifting the requested grid.
    let eligible =
        created.as_second() + LOOKBACK_SECONDS + i64::from(created.subsec_nanosecond() > 0);
    if let Some(first) = points
        .iter()
        .position(|point| point.at.as_second() >= eligible)
    {
        let query_start = points[first].at.as_second();
        let path = service.path();
        let labels = format!(
            r#"namespace="{}",pod="{}",container!="",container!="POD""#,
            pod.namespace, pod.name
        );
        let cpu = format!(
            "sum by (namespace,pod) (rate(container_cpu_usage_seconds_total{{{labels}}}[5m]))"
        );
        let memory = format!(
            "sum by (namespace,pod) (last_over_time(container_memory_working_set_bytes{{{labels}}}[5m]))"
        );
        for (query, is_cpu) in [(cpu, true), (memory, false)] {
            let request = http::Request::get(format!(
                "{path}/api/v1/query_range?query={}&start={query_start}&end={end}&step={step}&timeout=5s",
                encode_query(&query)
            ))
            .header(header::ACCEPT, "application/json")
            .body(Vec::new())
            .map_err(|_| ResourceListError::ClientSetup)?;
            let (status, data): (_, Value) =
                request_json_with_status(client, request, "Prometheus Pod history")
                    .await
                    .map_err(query_error)?;
            if status != StatusCode::OK {
                return Err(PodHistoryError::Malformed);
            }
            for (index, value) in parse_series(&data, pod, query_start, end, step)? {
                let point = &mut points[first + index];
                if is_cpu {
                    point.cpu_cores = Some(value);
                } else {
                    point.memory_working_set_bytes = Some(value);
                }
            }
        }
        service.verify(client).await?;
        if verify_pod(client, pod_request, pod).await? != created {
            return Err(PodHistoryError::PodChanged);
        }
    }
    Ok(PodHistory {
        source: source.clone(),
        pod: pod.clone(),
        pod_created_at: created,
        range,
        points,
    })
}

async fn verify_pod(
    client: &Client,
    request: http::Request<Vec<u8>>,
    pod: &PodHistoryTarget,
) -> Result<Timestamp, PodHistoryError> {
    let (status, data): (_, Value) = request_json_with_status(client, request, "history Pod")
        .await
        .map_err(|error| match error {
            ResourceListError::Api { status: 403, .. } => PodHistoryError::PodForbidden,
            ResourceListError::Api { status: 404, .. } => PodHistoryError::PodNotFound,
            ResourceListError::InvalidResponse(_) => PodHistoryError::InvalidPodResponse,
            error => error.into(),
        })?;
    if status != StatusCode::OK || data["apiVersion"] != "v1" || data["kind"] != "Pod" {
        return Err(PodHistoryError::InvalidPodResponse);
    }
    let metadata = &data["metadata"];
    if metadata["namespace"] != pod.namespace
        || metadata["name"] != pod.name
        || metadata["uid"] != pod.uid
    {
        return Err(PodHistoryError::PodChanged);
    }
    metadata["creationTimestamp"]
        .as_str()
        .and_then(|time| time.parse().ok())
        .ok_or(PodHistoryError::InvalidPodResponse)
}

fn query_error(error: ResourceListError) -> PodHistoryError {
    match error {
        ResourceListError::Api { status: 403, .. } => PodHistoryError::ProxyForbidden,
        ResourceListError::Api { .. }
        | ResourceListError::Connection
        | ResourceListError::Timeout(_) => PodHistoryError::Unavailable,
        ResourceListError::SnapshotTooLarge(_) => PodHistoryError::Oversized,
        ResourceListError::InvalidResponse(_) => PodHistoryError::Malformed,
        error => error.into(),
    }
}

fn parse_series(
    response: &Value,
    pod: &PodHistoryTarget,
    start: i64,
    end: i64,
    step: i64,
) -> Result<Vec<(usize, f64)>, PodHistoryError> {
    match response["status"].as_str() {
        Some("success") => {}
        Some("error") => return Err(PodHistoryError::Unavailable),
        _ => return Err(PodHistoryError::Malformed),
    }
    if let Some(warnings) = response.get("warnings") {
        if !warnings.is_array() {
            return Err(PodHistoryError::Malformed);
        }
        if warnings
            .as_array()
            .is_some_and(|warnings| !warnings.is_empty())
        {
            return Err(PodHistoryError::Incomplete);
        }
    }
    let data = &response["data"];
    if data["resultType"] != "matrix" {
        return Err(PodHistoryError::Malformed);
    }
    let series = data["result"]
        .as_array()
        .ok_or(PodHistoryError::Malformed)?;
    let series = match series.as_slice() {
        [] => return Ok(Vec::new()),
        [series] => series,
        _ => return Err(PodHistoryError::Malformed),
    };
    let labels = series["metric"]
        .as_object()
        .ok_or(PodHistoryError::Malformed)?;
    if labels.len() != 2
        || series["metric"]["namespace"] != pod.namespace
        || series["metric"]["pod"] != pod.name
        || series.get("histograms").is_some()
    {
        return Err(PodHistoryError::Malformed);
    }
    let values = series["values"]
        .as_array()
        .ok_or(PodHistoryError::Malformed)?;
    if values.len() > ((end - start) / step + 1) as usize {
        return Err(PodHistoryError::Oversized);
    }
    let mut samples = Vec::new();
    let mut previous = None;
    for entry in values {
        let Some([time, value]) = entry.as_array().map(Vec::as_slice) else {
            return Err(PodHistoryError::Malformed);
        };
        let time = time
            .as_f64()
            .filter(|time| time.fract() == 0.0 && *time >= start as f64 && *time <= end as f64)
            .ok_or(PodHistoryError::Malformed)? as i64;
        if (time - start) % step != 0 || previous.is_some_and(|previous| time <= previous) {
            return Err(PodHistoryError::Malformed);
        }
        previous = Some(time);
        let value = value.as_str().ok_or(PodHistoryError::Malformed)?;
        if matches!(value, "NaN" | "+Inf" | "-Inf" | "Inf") {
            continue;
        }
        let value = value
            .parse::<f64>()
            .ok()
            .filter(|value| value.is_finite() && *value >= 0.0)
            .ok_or(PodHistoryError::Malformed)?;
        samples.push((((time - start) / step) as usize, value));
    }
    Ok(samples)
}

fn encode_query(value: &str) -> String {
    let mut encoded = String::new();
    for byte in value.bytes() {
        if byte.is_ascii_alphanumeric() || b"-._~".contains(&byte) {
            encoded.push(char::from(byte));
        } else {
            write!(encoded, "%{byte:02X}").expect("write to String");
        }
    }
    encoded
}

#[cfg(test)]
mod tests {
    use std::{collections::VecDeque, convert::Infallible, future};

    use http::{Method, Response};
    use kube::client::Body;
    use serde_json::json;
    use tower::service_fn;

    use super::*;

    const POD: &str = "/api/v1/namespaces/team/pods/web-1";
    const SERVICE: &str = "/api/v1/namespaces/monitoring/services/prometheus";
    const QUERY: &str =
        "/api/v1/namespaces/monitoring/services/prometheus:9090/proxy/api/v1/query_range";
    const START: i64 = 1_800_000_000;

    fn target() -> PodHistoryTarget {
        PodHistoryTarget {
            namespace: "team".into(),
            name: "web-1".into(),
            uid: "pod-uid".into(),
        }
    }

    fn source() -> ServiceProxySource {
        ServiceProxySource {
            namespace: "monitoring".into(),
            name: "prometheus".into(),
            uid: "source-uid".into(),
            port: 9090,
        }
    }

    fn range() -> HistoryRange {
        HistoryRange {
            start: time(START),
            end: time(START + 360),
            step_seconds: 60,
        }
    }

    fn time(second: i64) -> Timestamp {
        Timestamp::from_second(second).unwrap()
    }

    enum Step {
        Pod(Value),
        Service(Value),
        Query(&'static str, StatusCode, Vec<u8>),
    }

    fn pod() -> Value {
        json!({"apiVersion":"v1","kind":"Pod","metadata":{
            "namespace":"team","name":"web-1","uid":"pod-uid","creationTimestamp":time(START).to_string()
        }})
    }

    fn service() -> Value {
        json!({"apiVersion":"v1","kind":"Service","metadata":{
            "namespace":"monitoring","name":"prometheus","uid":"source-uid"
        },"spec":{"ports":[{"port":9090,"protocol":"TCP"}]}})
    }

    fn query(metric: &'static str, value: Value) -> Step {
        Step::Query(metric, StatusCode::OK, serde_json::to_vec(&value).unwrap())
    }

    fn matrix(values: Value) -> Value {
        json!({"status":"success","data":{"resultType":"matrix","result":[
            {"metric":{"namespace":"team","pod":"web-1"},"values":values}
        ]}})
    }

    fn fixture(steps: impl IntoIterator<Item = Step>) -> Client {
        let mut steps = VecDeque::from_iter(steps);
        Client::new(
            service_fn(move |request: http::Request<Body>| {
                assert_eq!(request.method(), Method::GET);
                let (path, status, body) = match steps.pop_front().expect("unexpected request") {
                    Step::Pod(body) => (POD, StatusCode::OK, serde_json::to_vec(&body).unwrap()),
                    Step::Service(body) => {
                        (SERVICE, StatusCode::OK, serde_json::to_vec(&body).unwrap())
                    }
                    Step::Query(metric, status, body) => {
                        let expression = match metric {
                            "cpu" => {
                                "sum%20by%20%28namespace%2Cpod%29%20%28rate%28container_cpu_usage_seconds_total"
                            }
                            "memory" => {
                                "sum%20by%20%28namespace%2Cpod%29%20%28last_over_time%28container_memory_working_set_bytes"
                            }
                            _ => panic!("unexpected metric"),
                        };
                        let suffix = "%7Bnamespace%3D%22team%22%2Cpod%3D%22web-1%22%2Ccontainer%21%3D%22%22%2Ccontainer%21%3D%22POD%22%7D%5B5m%5D%29%29";
                        assert_eq!(
                            request.uri().query().unwrap(),
                            format!(
                                "query={expression}{suffix}&start={}&end={}&step=60&timeout=5s",
                                START + 300,
                                START + 360
                            )
                        );
                        assert_eq!(request.headers()[header::ACCEPT], "application/json");
                        (QUERY, status, body)
                    }
                };
                assert_eq!(request.uri().path(), path);
                if path != QUERY {
                    assert!(request.uri().query().is_none());
                }
                future::ready(Ok::<_, Infallible>(
                    Response::builder()
                        .status(status)
                        .body(Body::from(body))
                        .unwrap(),
                ))
            }),
            "team",
        )
    }

    #[tokio::test]
    async fn uses_fixed_queries_and_preserves_real_zeroes_and_gaps() {
        let cpu = matrix(json!([[START + 300, "0"], [START + 360, "NaN"]]));
        let memory = matrix(json!([[START + 360, "4096"]]));
        let client = fixture([
            Step::Pod(pod()),
            Step::Service(service()),
            query("cpu", cpu),
            query("memory", memory),
            Step::Service(service()),
            Step::Pod(pod()),
        ]);
        let history = history(&client, &source(), &target(), range())
            .await
            .unwrap();
        assert_eq!(history.points.len(), 7);
        assert!(
            history.points[..5]
                .iter()
                .all(|point| point.cpu_cores.is_none() && point.memory_working_set_bytes.is_none())
        );
        assert_eq!(
            (history.points[5].at, history.points[5].cpu_cores),
            (time(START + 300), Some(0.0))
        );
        assert_eq!(history.points[5].memory_working_set_bytes, None);
        assert_eq!(
            (
                history.points[6].cpu_cores,
                history.points[6].memory_working_set_bytes
            ),
            (None, Some(4096.0))
        );
        assert_eq!(history.pod, target());
        assert_eq!(history.source, source());
    }

    #[tokio::test]
    async fn rejects_invalid_scope_range_and_replacement_before_querying() {
        let bad = PodHistoryTarget {
            name: "web\"or".into(),
            ..target()
        };
        assert!(matches!(
            history(&fixture([]), &source(), &bad, range()).await,
            Err(PodHistoryError::InvalidPod)
        ));
        let bad = PodHistoryTarget {
            namespace: "other".into(),
            ..target()
        };
        assert!(matches!(
            history(&fixture([]), &source(), &bad, range()).await,
            Err(PodHistoryError::InvalidPod)
        ));
        for invalid in [
            HistoryRange {
                step_seconds: 0,
                ..range()
            },
            HistoryRange {
                start: time(START + 500),
                ..range()
            },
            HistoryRange {
                end: time(START + 86_401),
                ..range()
            },
            HistoryRange {
                end: time(START + 18_000),
                step_seconds: 15,
                ..range()
            },
        ] {
            assert!(matches!(
                history(&fixture([]), &source(), &target(), invalid).await,
                Err(PodHistoryError::InvalidRange)
            ));
        }
        let mut replaced = pod();
        replaced["metadata"]["uid"] = json!("replacement");
        assert!(matches!(
            history(
                &fixture([Step::Pod(replaced)]),
                &source(),
                &target(),
                range()
            )
            .await,
            Err(PodHistoryError::PodChanged)
        ));
        let mut wrong_service = service();
        wrong_service["metadata"]["uid"] = json!("replacement");
        assert!(matches!(
            history(
                &fixture([Step::Pod(pod()), Step::Service(wrong_service)]),
                &source(),
                &target(),
                range()
            )
            .await,
            Err(PodHistoryError::Source(ServiceProxyError::Changed))
        ));
    }

    #[tokio::test]
    async fn rejects_out_of_scope_or_partial_data_and_never_returns_raw_body() {
        let mut foreign = matrix(json!([[START + 300, "1"]]));
        foreign["data"]["result"][0]["metric"]["namespace"] = json!("private-label");
        let mut warned = matrix(json!([]));
        warned["warnings"] = json!(["private-warning"]);
        for (body, expected) in [
            (foreign, PodHistoryError::Malformed),
            (warned, PodHistoryError::Incomplete),
            (
                matrix(json!([[START + 301, "1"]])),
                PodHistoryError::Malformed,
            ),
            (
                matrix(json!([[START + 300, "1"], [START + 300, "1"]])),
                PodHistoryError::Malformed,
            ),
            (
                matrix(json!([[START + 300, "private-value"]])),
                PodHistoryError::Malformed,
            ),
            (
                matrix(json!([
                    [START + 300, "0"],
                    [START + 360, "0"],
                    [START + 360, "0"]
                ])),
                PodHistoryError::Oversized,
            ),
        ] {
            let client = fixture([
                Step::Pod(pod()),
                Step::Service(service()),
                query("cpu", body),
            ]);
            let error = history(&client, &source(), &target(), range())
                .await
                .unwrap_err();
            assert_eq!(
                std::mem::discriminant(&error),
                std::mem::discriminant(&expected)
            );
            assert!(!format!("{error:?} {error}").contains("private"));
        }

        let client = fixture([
            Step::Pod(pod()),
            Step::Service(service()),
            Step::Query("cpu", StatusCode::FORBIDDEN, b"private".to_vec()),
        ]);
        assert!(matches!(
            history(&client, &source(), &target(), range()).await,
            Err(PodHistoryError::ProxyForbidden)
        ));

        let client = fixture([
            Step::Pod(pod()),
            Step::Service(service()),
            Step::Query("cpu", StatusCode::OK, vec![b' '; 8 * 1024 * 1024 + 1]),
        ]);
        assert!(matches!(
            history(&client, &source(), &target(), range()).await,
            Err(PodHistoryError::Oversized)
        ));
    }

    #[tokio::test]
    async fn skips_pre_lifetime_queries_and_discards_results_on_replacement() {
        let client = fixture([Step::Pod(pod()), Step::Service(service())]);
        let early = HistoryRange {
            end: time(START + 240),
            ..range()
        };
        let result = history(&client, &source(), &target(), early).await.unwrap();
        assert!(
            result
                .points
                .iter()
                .all(|point| point.cpu_cores.is_none() && point.memory_working_set_bytes.is_none())
        );

        let mut replaced = pod();
        replaced["metadata"]["uid"] = json!("replacement");
        let empty = json!({"status":"success","data":{"resultType":"matrix","result":[]}});
        let client = fixture([
            Step::Pod(pod()),
            Step::Service(service()),
            query("cpu", empty.clone()),
            query("memory", empty),
            Step::Service(service()),
            Step::Pod(replaced),
        ]);
        assert!(matches!(
            history(&client, &source(), &target(), range()).await,
            Err(PodHistoryError::PodChanged)
        ));
    }
}
