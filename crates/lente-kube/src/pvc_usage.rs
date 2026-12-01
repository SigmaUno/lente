use http::{StatusCode, header};
use k8s_openapi::{
    api::core::v1::{Node, PersistentVolumeClaim, Pod},
    jiff::Timestamp,
    serde::Deserialize,
};
use kube::{
    Client, Config,
    api::{GetParams, Request, Resource},
};
use serde_json::Value;
use thiserror::Error;

use crate::resources::{
    ResourceListError, client, dns_subdomain, request_json_with_status, valid_resource_uid,
    validate_namespace,
};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PodPvcSelection {
    pub namespace: String,
    pub pod: String,
    pub pod_uid: String,
    pub claim: String,
    pub claim_uid: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BoundPvc {
    pub namespace: String,
    pub name: String,
    pub uid: String,
}

pub async fn verify_bound_pvc(config: Config, name: &str) -> Result<BoundPvc, PvcUsageError> {
    verify_claim(&client(config)?, name).await
}

pub(crate) async fn verify_claim(client: &Client, name: &str) -> Result<BoundPvc, PvcUsageError> {
    let namespace = client.default_namespace();
    if validate_namespace(namespace).is_err() || !dns_subdomain(name) {
        return Err(PvcUsageError::InvalidSelection);
    }
    let (_, identity) = read_claim(client, namespace, name, None).await?;
    Ok(BoundPvc {
        namespace: namespace.into(),
        name: name.into(),
        uid: identity.uid,
    })
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PvcUsage {
    pub selection: PodPvcSelection,
    pub node: String,
    pub node_uid: String,
    pub volume: String,
    pub sample: Option<VolumeUsageSample>,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(crate = "k8s_openapi::serde", rename_all = "camelCase")]
pub struct VolumeUsageSample {
    #[serde(rename = "time")]
    pub observed_at: Timestamp,
    pub used_bytes: Option<u64>,
    pub capacity_bytes: Option<u64>,
    pub available_bytes: Option<u64>,
    pub inodes: Option<u64>,
    pub inodes_used: Option<u64>,
    pub inodes_free: Option<u64>,
}

#[derive(Debug, Error)]
pub enum PvcUsageError {
    #[error("Select a Pod and PVC with valid names and UIDs in the active namespace.")]
    InvalidSelection,
    #[error("The selected Pod does not declare this persistent volume claim.")]
    ClaimNotReferenced,
    #[error("The selected Pod has no scheduled Node.")]
    Unscheduled,
    #[error("The selected PVC has no bound persistent volume.")]
    Unbound,
    #[error("The selected {0} no longer exists. Refresh the selection.")]
    NotFound(&'static str),
    #[error("The selected credentials need permission to get {0}.")]
    Forbidden(&'static str),
    #[error("The selected {0} changed or was replaced. Refresh the selection.")]
    Changed(&'static str),
    #[error("Kubernetes returned a malformed {0} response.")]
    Malformed(&'static str),
    #[error("More than one Pod or volume entry could match the selected claim.")]
    Ambiguous,
    #[error("The kubelet sample predates the current Pod, PVC, or Node.")]
    StaleSample,
    #[error("The scheduled Node's kubelet Summary API is unavailable.")]
    SummaryUnavailable,
    #[error(transparent)]
    Request(#[from] ResourceListError),
}

/// The Summary API identifies PVCs by namespace and name. Matching the Pod UID,
/// checking Kubernetes identities around the proxy read, and rejecting samples
/// older than those identities constrain attribution to the current objects.
pub async fn pod_pvc_usage(
    config: Config,
    selected: &PodPvcSelection,
) -> Result<PvcUsage, PvcUsageError> {
    usage(&client(config)?, selected).await
}

pub(crate) async fn usage(
    client: &Client,
    selected: &PodPvcSelection,
) -> Result<PvcUsage, PvcUsageError> {
    if selected.namespace != client.default_namespace()
        || validate_namespace(&selected.namespace).is_err()
        || !dns_subdomain(&selected.pod)
        || !dns_subdomain(&selected.claim)
        || !valid_resource_uid(&selected.pod_uid)
        || !valid_resource_uid(&selected.claim_uid)
    {
        return Err(PvcUsageError::InvalidSelection);
    }
    let pod = read_pod(client, selected).await?;
    let claim = read_claim(
        client,
        &selected.namespace,
        &selected.claim,
        Some(&selected.claim_uid),
    )
    .await?;
    let (_, node) = read_object::<Node>(client, None, &pod.node, None).await?;
    let collection = Node::url_path(&(), None);
    let request = http::Request::get(format!("{collection}/{}/proxy/stats/summary", pod.node))
        .header(header::ACCEPT, "application/json")
        .body(Vec::new())
        .map_err(|_| ResourceListError::ClientSetup)?;
    let (status, summary): (_, Value) =
        request_json_with_status(client, request, "kubelet Summary API")
            .await
            .map_err(|error| match error {
                ResourceListError::Api { status: 403, .. } => {
                    PvcUsageError::Forbidden("nodes/proxy")
                }
                ResourceListError::Api { .. }
                | ResourceListError::Connection
                | ResourceListError::Timeout(_) => PvcUsageError::SummaryUnavailable,
                ResourceListError::InvalidResponse(_) => {
                    PvcUsageError::Malformed("kubelet summary")
                }
                error => error.into(),
            })?;
    if status != StatusCode::OK {
        return Err(PvcUsageError::Malformed("kubelet summary"));
    }
    let sample = project_sample(&summary, selected, &pod, claim.1.created.max(node.created))?;

    // The proxy route and the Summary API's PVC reference are name-based.
    if read_object::<Node>(client, None, &pod.node, Some(&node.uid))
        .await?
        .1
        != node
    {
        return Err(PvcUsageError::Changed("Node"));
    }
    if read_claim(
        client,
        &selected.namespace,
        &selected.claim,
        Some(&selected.claim_uid),
    )
    .await?
        != claim
    {
        return Err(PvcUsageError::Changed("PVC"));
    }
    if read_pod(client, selected).await? != pod {
        return Err(PvcUsageError::Changed("Pod"));
    }
    Ok(PvcUsage {
        selection: selected.clone(),
        node: pod.node,
        node_uid: node.uid,
        volume: pod.volume,
        sample,
    })
}

#[derive(PartialEq, Eq)]
struct Identity {
    uid: String,
    created: Timestamp,
}

async fn read_object<R>(
    client: &Client,
    namespace: Option<&str>,
    name: &str,
    uid: Option<&str>,
) -> Result<(Value, Identity), PvcUsageError>
where
    R: Resource<DynamicType = ()> + k8s_openapi::Resource,
{
    let kind = R::KIND;
    let request = Request::new(R::url_path(&(), namespace))
        .get(name, &GetParams::default())
        .map_err(|_| ResourceListError::ClientSetup)?;
    let (status, object): (_, Value) = request_json_with_status(client, request, kind)
        .await
        .map_err(|error| match error {
            ResourceListError::Api { status: 403, .. } => PvcUsageError::Forbidden(kind),
            ResourceListError::Api { status: 404, .. } => PvcUsageError::NotFound(kind),
            ResourceListError::InvalidResponse(_) => PvcUsageError::Malformed(kind),
            error => error.into(),
        })?;
    if status != StatusCode::OK || object["apiVersion"] != R::API_VERSION || object["kind"] != kind
    {
        return Err(PvcUsageError::Malformed(kind));
    }
    let metadata = &object["metadata"];
    let namespace_matches = match namespace {
        Some(namespace) => metadata["namespace"] == namespace,
        None => metadata["namespace"].is_null() || metadata["namespace"] == "",
    };
    let actual_uid = metadata["uid"]
        .as_str()
        .filter(|uid| valid_resource_uid(uid))
        .ok_or(PvcUsageError::Malformed(kind))?;
    if !namespace_matches
        || metadata["name"] != name
        || uid.is_some_and(|uid| actual_uid != uid)
        || !metadata["deletionTimestamp"].is_null()
    {
        return Err(PvcUsageError::Changed(kind));
    }
    let created = metadata["creationTimestamp"]
        .as_str()
        .and_then(|time| time.parse().ok())
        .ok_or(PvcUsageError::Malformed(kind))?;
    let identity = Identity {
        uid: actual_uid.into(),
        created,
    };
    Ok((object, identity))
}

#[derive(PartialEq, Eq)]
struct PodVolume {
    created: Timestamp,
    node: String,
    volume: String,
}

async fn read_pod(client: &Client, selected: &PodPvcSelection) -> Result<PodVolume, PvcUsageError> {
    let (object, identity) = read_object::<Pod>(
        client,
        Some(&selected.namespace),
        &selected.pod,
        Some(&selected.pod_uid),
    )
    .await?;
    let pod = Pod::deserialize(&object).map_err(|_| PvcUsageError::Malformed("Pod"))?;
    let spec = pod.spec.ok_or(PvcUsageError::Malformed("Pod"))?;
    let node = spec
        .node_name
        .filter(|name| !name.is_empty())
        .ok_or(PvcUsageError::Unscheduled)?;
    if !dns_subdomain(&node) {
        return Err(PvcUsageError::Malformed("Pod"));
    }
    let mut volumes = spec.volumes.into_iter().flatten().filter(|volume| {
        volume
            .persistent_volume_claim
            .as_ref()
            .is_some_and(|claim| claim.claim_name == selected.claim)
    });
    let volume = volumes
        .next()
        .ok_or(PvcUsageError::ClaimNotReferenced)?
        .name;
    if volumes.next().is_some() {
        return Err(PvcUsageError::Ambiguous);
    }
    if volume.len() > 63 || !crate::resources::dns_label(&volume) {
        return Err(PvcUsageError::Malformed("Pod"));
    }
    Ok(PodVolume {
        created: identity.created,
        node,
        volume,
    })
}

async fn read_claim(
    client: &Client,
    namespace: &str,
    name: &str,
    uid: Option<&str>,
) -> Result<(String, Identity), PvcUsageError> {
    let (object, identity) =
        read_object::<PersistentVolumeClaim>(client, Some(namespace), name, uid).await?;
    match &object["status"]["phase"] {
        Value::String(phase) if phase == "Bound" => {}
        Value::String(phase) if matches!(phase.as_str(), "Pending" | "Lost") => {
            return Err(PvcUsageError::Unbound);
        }
        Value::Null => return Err(PvcUsageError::Unbound),
        _ => return Err(PvcUsageError::Malformed("PVC")),
    }
    let volume = object["spec"]["volumeName"]
        .as_str()
        .filter(|volume| dns_subdomain(volume))
        .ok_or(PvcUsageError::Malformed("PVC"))?;
    Ok((volume.into(), identity))
}

fn project_sample(
    summary: &Value,
    selected: &PodPvcSelection,
    pod: &PodVolume,
    earliest: Timestamp,
) -> Result<Option<VolumeUsageSample>, PvcUsageError> {
    const MALFORMED: PvcUsageError = PvcUsageError::Malformed("kubelet summary");
    if summary["node"]["nodeName"] != pod.node {
        return Err(MALFORMED);
    }
    let pods = match summary.get("pods") {
        Some(Value::Null) => return Ok(None),
        Some(Value::Array(pods)) => pods,
        _ => return Err(MALFORMED),
    };
    if pods.iter().any(|entry| {
        let reference = &entry["podRef"];
        ["name", "namespace", "uid"].into_iter().any(|field| {
            !reference[field]
                .as_str()
                .is_some_and(|value| !value.is_empty())
        })
    }) {
        return Err(MALFORMED);
    }
    let mut candidates = pods.iter().filter(|entry| {
        let reference = &entry["podRef"];
        reference["uid"] == selected.pod_uid
            || (reference["name"] == selected.pod && reference["namespace"] == selected.namespace)
    });
    let Some(entry) = candidates.next() else {
        return Ok(None);
    };
    if candidates.next().is_some() {
        return Err(PvcUsageError::Ambiguous);
    }
    let reference = &entry["podRef"];
    if reference["uid"] != selected.pod_uid
        || reference["name"] != selected.pod
        || reference["namespace"] != selected.namespace
    {
        return Err(PvcUsageError::Changed("Pod"));
    }

    let entries = match &entry["volume"] {
        Value::Null => return Ok(None),
        Value::Array(entries) => entries,
        _ => return Err(MALFORMED),
    };
    let matches_claim = |volume: &Value| {
        volume["pvcRef"]["name"] == selected.claim
            && volume["pvcRef"]["namespace"] == selected.namespace
    };
    let mut candidates = entries
        .iter()
        .filter(|volume| volume["name"] == pod.volume || matches_claim(volume));
    let Some(volume) = candidates.next() else {
        return Ok(None);
    };
    if candidates.next().is_some() {
        return Err(PvcUsageError::Ambiguous);
    }
    if volume["pvcRef"].is_null() || volume["name"].is_null() {
        return Ok(None);
    }
    if !volume["name"].is_string()
        || !volume["pvcRef"]["name"].is_string()
        || !volume["pvcRef"]["namespace"].is_string()
    {
        return Err(MALFORMED);
    }
    if volume["name"] != pod.volume || !matches_claim(volume) {
        return Err(PvcUsageError::Ambiguous);
    }
    let sample = VolumeUsageSample::deserialize(volume).map_err(|_| MALFORMED)?;
    if sample.observed_at < earliest.max(pod.created) {
        return Err(PvcUsageError::StaleSample);
    }
    Ok(Some(sample))
}

#[cfg(test)]
mod tests {
    use std::{collections::VecDeque, convert::Infallible, future};

    use http::{Method, Response};
    use kube::client::Body;
    use serde_json::json;
    use tower::service_fn;

    use super::*;

    const POD: &str = "/api/v1/namespaces/team/pods/web";
    const CLAIM: &str = "/api/v1/namespaces/team/persistentvolumeclaims/files";
    const NODE: &str = "/api/v1/nodes/worker.example";
    const SUMMARY: &str = "/api/v1/nodes/worker.example/proxy/stats/summary";
    const CREATED: &str = "2026-11-01T10:00:00Z";
    const OBSERVED: &str = "2026-11-01T10:10:00Z";

    type Step = (&'static str, StatusCode, Vec<u8>);

    fn fixture(steps: impl IntoIterator<Item = Step>) -> Client {
        let mut steps = VecDeque::from_iter(steps);
        Client::new(
            service_fn(move |request: http::Request<Body>| {
                let (path, status, body) = steps.pop_front().expect("unexpected request");
                assert_eq!(request.method(), Method::GET);
                assert_eq!(request.uri().path(), path);
                assert!(request.uri().query().is_none());
                if path == SUMMARY {
                    assert_eq!(request.headers()[header::ACCEPT], "application/json");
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

    fn ok(path: &'static str, body: Value) -> Step {
        (path, StatusCode::OK, body.to_string().into_bytes())
    }

    fn select() -> PodPvcSelection {
        PodPvcSelection {
            namespace: "team".into(),
            pod: "web".into(),
            pod_uid: "pod-uid".into(),
            claim: "files".into(),
            claim_uid: "claim-uid".into(),
        }
    }

    fn pod() -> Value {
        json!({
            "kind":"Pod","apiVersion":"v1",
            "metadata":{"name":"web","namespace":"team","uid":"pod-uid","creationTimestamp":CREATED},
            "spec":{"nodeName":"worker.example","containers":[{"name":"web"}],
            "volumes":[{"name":"data","persistentVolumeClaim":{"claimName":"files"}}]}
        })
    }

    fn claim() -> Value {
        json!({
            "kind":"PersistentVolumeClaim","apiVersion":"v1",
            "metadata":{"name":"files","namespace":"team","uid":"claim-uid","creationTimestamp":CREATED},
            "spec":{"volumeName":"pv-test"},"status":{"phase":"Bound"}
        })
    }

    fn node() -> Value {
        json!({
            "kind":"Node","apiVersion":"v1",
            "metadata":{"name":"worker.example","uid":"node-uid","creationTimestamp":CREATED}
        })
    }

    fn summary() -> Value {
        json!({
            "node":{"nodeName":"worker.example","systemContainers":[{"name":"private-node-name"}]},
            "pods":[
                {"podRef":{"namespace":"other","name":"other","uid":"other-uid"},
                 "volume":[{"name":"data","usedBytes":9000,"note":"private-other-pod"}]},
                {"podRef":{"namespace":"team","name":"web","uid":"pod-uid"},"volume":[
                    {"name":"scratch","usedBytes":12000},
                    {"name":"data","pvcRef":{"namespace":"team","name":"files"},
                     "time":OBSERVED,"usedBytes":0,"capacityBytes":1024,"inodesUsed":6}
                ]}
            ]
        })
    }

    fn before() -> [Step; 3] {
        [ok(POD, pod()), ok(CLAIM, claim()), ok(NODE, node())]
    }

    fn after() -> [Step; 3] {
        [ok(NODE, node()), ok(CLAIM, claim()), ok(POD, pod())]
    }

    #[tokio::test]
    async fn verifies_only_the_named_bound_claim_before_usage_is_requested() {
        let client = fixture([ok(CLAIM, claim())]);
        let verified = verify_claim(&client, "files").await.unwrap();
        assert_eq!(
            (
                verified.namespace.as_str(),
                verified.name.as_str(),
                verified.uid.as_str()
            ),
            ("team", "files", "claim-uid")
        );
        let mut pending = claim();
        pending["status"]["phase"] = json!("Pending");
        let client = fixture([ok(CLAIM, pending)]);
        assert!(matches!(
            verify_claim(&client, "files").await,
            Err(PvcUsageError::Unbound)
        ));
    }

    #[tokio::test]
    async fn projects_only_exact_pod_claim_and_volume_with_reported_zero() {
        let client = fixture(
            before()
                .into_iter()
                .chain([ok(SUMMARY, summary())])
                .chain(after()),
        );
        let result = usage(&client, &select()).await.unwrap();
        assert_eq!(result.selection, select());
        assert_eq!(
            (result.node.as_str(), result.node_uid.as_str()),
            ("worker.example", "node-uid")
        );
        assert_eq!(result.volume, "data");
        assert!(!format!("{result:?}").contains("private"));
        let sample = result.sample.unwrap();
        assert_eq!(sample.observed_at, OBSERVED.parse().unwrap());
        assert_eq!(
            (
                sample.used_bytes,
                sample.capacity_bytes,
                sample.available_bytes
            ),
            (Some(0), Some(1024), None)
        );
        assert_eq!(
            (sample.inodes, sample.inodes_used, sample.inodes_free),
            (None, Some(6), None)
        );
    }

    #[tokio::test]
    async fn rejects_wrong_selection_or_unscheduled_pod_before_any_node_read() {
        let mut selected = select();
        selected.namespace = "other".into();
        assert!(matches!(
            usage(&fixture([]), &selected).await,
            Err(PvcUsageError::InvalidSelection)
        ));
        let mut selected = select();
        selected.claim = "other".into();
        assert!(matches!(
            usage(&fixture([ok(POD, pod())]), &selected).await,
            Err(PvcUsageError::ClaimNotReferenced)
        ));
        let mut unscheduled = pod();
        unscheduled["spec"]["nodeName"] = Value::Null;
        assert!(matches!(
            usage(&fixture([ok(POD, unscheduled)]), &select()).await,
            Err(PvcUsageError::Unscheduled)
        ));
        let mut wrong_claim = claim();
        wrong_claim["metadata"]["uid"] = json!("replacement");
        assert!(matches!(
            usage(
                &fixture([ok(POD, pod()), ok(CLAIM, wrong_claim)]),
                &select()
            )
            .await,
            Err(PvcUsageError::Changed("PersistentVolumeClaim"))
        ));
        let mut wrong_node = node();
        wrong_node["metadata"]["name"] = json!("other");
        let client = fixture([ok(POD, pod()), ok(CLAIM, claim()), ok(NODE, wrong_node)]);
        assert!(matches!(
            usage(&client, &select()).await,
            Err(PvcUsageError::Changed("Node"))
        ));
    }

    #[tokio::test]
    async fn missing_stats_are_distinct_from_malformed_ambiguous_and_old_stats() {
        let mut missing = summary();
        missing["pods"][1]["volume"][1]["pvcRef"] = Value::Null;
        let client = fixture(
            before()
                .into_iter()
                .chain([ok(SUMMARY, missing)])
                .chain(after()),
        );
        assert!(usage(&client, &select()).await.unwrap().sample.is_none());

        let mut wrong_node = summary();
        wrong_node["node"]["nodeName"] = json!("other");
        let mut malformed = summary();
        malformed["pods"][1]["volume"][1]["usedBytes"] = json!(-1);
        let mut ambiguous = summary();
        let duplicate = ambiguous["pods"][1]["volume"][1].clone();
        ambiguous["pods"][1]["volume"]
            .as_array_mut()
            .unwrap()
            .push(duplicate);
        let mut old = summary();
        old["pods"][1]["volume"][1]["time"] = json!("2026-11-01T09:59:00Z");
        for (body, expected) in [
            (wrong_node, PvcUsageError::Malformed("kubelet summary")),
            (malformed, PvcUsageError::Malformed("kubelet summary")),
            (ambiguous, PvcUsageError::Ambiguous),
            (old, PvcUsageError::StaleSample),
        ] {
            let client = fixture(before().into_iter().chain([ok(SUMMARY, body)]));
            let result = usage(&client, &select()).await.unwrap_err();
            assert_eq!(result.to_string(), expected.to_string());
        }
    }

    #[tokio::test]
    async fn denied_oversized_and_replaced_results_fail_closed() {
        let deny = (
            SUMMARY,
            StatusCode::FORBIDDEN,
            br#"{"message":"private-error"}"#.to_vec(),
        );
        let client = fixture(before().into_iter().chain([deny]));
        let error = usage(&client, &select()).await.unwrap_err();
        assert!(matches!(error, PvcUsageError::Forbidden("nodes/proxy")));
        assert!(!format!("{error:?} {error}").contains("private"));

        let large = (SUMMARY, StatusCode::OK, vec![b' '; 8 * 1024 * 1024 + 1]);
        let client = fixture(before().into_iter().chain([large]));
        assert!(matches!(
            usage(&client, &select()).await,
            Err(PvcUsageError::Request(ResourceListError::SnapshotTooLarge(
                _
            )))
        ));

        for (path, mut object, kind, prefix) in [
            (NODE, node(), "Node", vec![]),
            (
                CLAIM,
                claim(),
                "PersistentVolumeClaim",
                vec![ok(NODE, node())],
            ),
            (
                POD,
                pod(),
                "Pod",
                vec![ok(NODE, node()), ok(CLAIM, claim())],
            ),
        ] {
            object["metadata"]["uid"] = json!("replacement");
            let client = fixture(
                before()
                    .into_iter()
                    .chain([ok(SUMMARY, summary())])
                    .chain(prefix)
                    .chain([ok(path, object)]),
            );
            assert!(
                matches!(usage(&client, &select()).await, Err(PvcUsageError::Changed(value)) if value == kind)
            );
        }
    }
}
