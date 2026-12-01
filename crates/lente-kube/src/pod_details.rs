use std::{cmp::Reverse, collections::HashSet, fmt, time::Duration};

use http::StatusCode;
use http_body_util::{BodyExt, LengthLimitError, Limited};
use k8s_openapi::{
    api::core::v1::{Event, Pod, PodStatus},
    jiff::Timestamp,
    serde::{Deserialize, de::DeserializeOwned},
};
use kube::{
    Client, Config,
    api::{GetParams, ListParams, ObjectList, Request, Resource},
};
use serde_json::Value;
use thiserror::Error;

use crate::{
    kubeconfig::{ExecTrustError, credential_refresh_error, has_credential_command},
    pods::{pod_controller, pod_status},
    resources::{
        dns_label, event_time, manifest_yaml, valid_resource_uid, validate_continue_token,
        validate_namespace,
    },
    watch_stream::checked_version,
};

const REQUEST_TIMEOUT: Duration = Duration::from_secs(5);
const MAX_RESPONSE_BYTES: usize = 2 * 1024 * 1024;
const MAX_EVENTS: u32 = 100;
const MAX_EVENT_PAGES: usize = 5;
const MAX_TOTAL_EVENTS: usize = 500;
pub const POD_EVIDENCE_CONDITION_LIMIT: usize = 16;
pub const POD_EVIDENCE_EVENT_LIMIT: usize = 12;
const POD_EVIDENCE_EVENT_COUNT_LIMIT: u32 = 10_000;

#[derive(Clone)]
pub struct PodDetails {
    pub name: String,
    pub namespace: String,
    pub uid: String,
    pub status: String,
    pub evidence: PodEvidence,
    pub yaml: String,
    pub containers: Vec<String>,
    pub persistent_volume_claims: Vec<String>,
    pub events: Vec<PodEvent>,
    pub events_error: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PodEvidence {
    pub status: PodStatusEvidence,
    pub owner: PodOwnerEvidence,
    pub events: PodEventsEvidence,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PodOwnerEvidence {
    NoController,
    Controller { kind: &'static str, name: String },
    Unavailable,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PodEventsEvidence {
    Unavailable,
    Denied,
    Ready {
        events: Vec<PodEventEvidence>,
        truncated: bool,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PodEventEvidence {
    pub id: String,
    pub reason: &'static str,
    pub kind: Option<&'static str>,
    pub last_observed: Option<Timestamp>,
    pub count: Option<u32>,
    pub count_capped: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PodStatusEvidence {
    pub phase: Option<&'static str>,
    pub status_reason: Option<&'static str>,
    pub conditions: Vec<PodConditionEvidence>,
    pub conditions_truncated: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PodConditionEvidence {
    pub kind: &'static str,
    pub status: Option<&'static str>,
    pub last_transition_time: Option<Timestamp>,
}

impl fmt::Debug for PodDetails {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PodDetails").finish_non_exhaustive()
    }
}

#[derive(Clone)]
pub struct PodEvent {
    pub reason: String,
    pub message: String,
    pub kind: String,
    pub time: String,
}

#[derive(Debug, Error)]
pub enum PodDetailsError {
    #[error("Enter a valid Kubernetes namespace name.")]
    InvalidNamespace,
    #[error("Select a valid Kubernetes pod name.")]
    InvalidName,
    #[error(
        "This context requires a credential command. Select a context with static credentials."
    )]
    CredentialCommandRequiresApproval,
    #[error("The configured proxy is unsupported. Check the proxy settings for this context.")]
    UnsupportedProxy,
    #[error("Could not configure the Kubernetes client. Check the server URL and TLS settings.")]
    ClientSetup,
    #[error("Could not load the configured Kubernetes credentials. Check the selected context.")]
    Credentials,
    #[error("Could not refresh Kubernetes credentials. {0}")]
    CredentialRefresh(ExecTrustError),
    #[error(
        "Could not get the pod. The selected credentials need permission to get pods in this namespace."
    )]
    Forbidden,
    #[error("The selected pod was not found in this namespace. Refresh the pod list.")]
    NotFound,
    #[error("The Kubernetes API rejected the credentials. Refresh them and retry.")]
    Unauthorized,
    #[error("The Kubernetes API is rate limiting requests. Wait briefly and retry.")]
    RateLimited,
    #[error("The Kubernetes API returned HTTP {0}.")]
    Api(u16),
    #[error("The Kubernetes API request timed out.")]
    Timeout,
    #[error("Could not reach the Kubernetes API. Check cluster connectivity and TLS settings.")]
    Connection,
    #[error("The Kubernetes API returned an invalid response.")]
    InvalidResponse,
    #[error("The Kubernetes API response exceeded its size limit.")]
    ResponseTooLarge,
    #[error("Could not render the pod manifest within its size limit.")]
    Manifest,
}

pub async fn describe_pod(mut config: Config, pod: &str) -> Result<PodDetails, PodDetailsError> {
    validate_target(&config.default_namespace, pod)?;
    if has_credential_command(&config.auth_info) {
        return Err(PodDetailsError::CredentialCommandRequiresApproval);
    }
    config.default_retry = false;
    let client = Client::try_from(config).map_err(|err| match err {
        kube::Error::Auth(_) => PodDetailsError::Credentials,
        kube::Error::ProxyProtocolUnsupported { .. }
        | kube::Error::ProxyProtocolDisabled { .. } => PodDetailsError::UnsupportedProxy,
        _ => PodDetailsError::ClientSetup,
    })?;
    describe(&client, client.default_namespace(), pod).await
}

pub(crate) async fn describe_with_client(
    client: &Client,
    pod: &str,
) -> Result<PodDetails, PodDetailsError> {
    let namespace = client.default_namespace();
    validate_target(namespace, pod)?;
    describe(client, namespace, pod).await
}

fn validate_target(namespace: &str, pod: &str) -> Result<(), PodDetailsError> {
    validate_namespace(namespace).map_err(|_| PodDetailsError::InvalidNamespace)?;
    if pod.len() > 253 || !pod.split('.').all(dns_label) {
        return Err(PodDetailsError::InvalidName);
    }
    Ok(())
}

async fn describe(
    client: &Client,
    namespace: &str,
    name: &str,
) -> Result<PodDetails, PodDetailsError> {
    let request = Request::new(Pod::url_path(&(), Some(namespace)))
        .get(name, &GetParams::default())
        .map_err(|_| PodDetailsError::InvalidName)?;
    let manifest: Value = fetch(client, request).await.map_err(|err| match err {
        PodDetailsError::Api(403) => PodDetailsError::Forbidden,
        PodDetailsError::Api(404) => PodDetailsError::NotFound,
        err => err,
    })?;
    let pod = Pod::deserialize(&manifest).map_err(|_| PodDetailsError::InvalidResponse)?;
    if pod.metadata.name.as_deref() != Some(name)
        || pod.metadata.namespace.as_deref() != Some(namespace)
    {
        return Err(PodDetailsError::InvalidResponse);
    }
    let uid = pod
        .metadata
        .uid
        .filter(|uid| !uid.trim().is_empty() && !uid.chars().any(char::is_control))
        .ok_or(PodDetailsError::InvalidResponse)?;
    let yaml = manifest_yaml(&manifest).ok_or(PodDetailsError::Manifest)?;
    let mut claims: Vec<_> = pod
        .spec
        .iter()
        .flat_map(|spec| spec.volumes.iter().flatten())
        .filter_map(|volume| volume.persistent_volume_claim.as_ref())
        .map(|claim| claim.claim_name.as_str())
        .filter(|name| crate::resources::dns_subdomain(name))
        .collect();
    claims.sort_unstable();
    let persistent_volume_claims = claims
        .chunk_by(|left, right| left == right)
        .filter_map(|claims| match claims {
            [claim] => Some((*claim).to_owned()),
            _ => None,
        })
        .collect();

    let status = pod.status.unwrap_or_default();
    let mut details = PodDetails {
        name: name.into(),
        namespace: namespace.into(),
        uid,
        status: pod_status(&status).into(),
        evidence: PodEvidence {
            status: status_evidence(&status),
            owner: match pod_controller(pod.metadata.owner_references.as_deref()) {
                Ok(Some((_, kind, controller))) => PodOwnerEvidence::Controller {
                    kind,
                    name: controller.name.clone(),
                },
                Ok(None) => PodOwnerEvidence::NoController,
                Err(()) => PodOwnerEvidence::Unavailable,
            },
            events: PodEventsEvidence::Unavailable,
        },
        yaml,
        persistent_volume_claims,
        containers: pod
            .spec
            .into_iter()
            .flat_map(|spec| {
                spec.containers
                    .into_iter()
                    .chain(spec.init_containers.into_iter().flatten())
            })
            .map(|container| container.name)
            .collect(),
        events: Vec::new(),
        events_error: None,
    };
    match related_events(client, &details).await {
        Ok((events, truncated)) => {
            details.evidence.events = event_evidence(&events, &details.namespace, truncated);
            details.events = events
                .into_iter()
                .map(|event| {
                    let time = event_time(&event);
                    PodEvent {
                        reason: event.reason.unwrap_or_default(),
                        message: event.message.unwrap_or_default(),
                        kind: event.type_.unwrap_or_default(),
                        time: time.map(|time| time.to_string()).unwrap_or_default(),
                    }
                })
                .collect();
            if truncated {
                details.events_error =
                    Some("Additional pod events exceeded the browser's snapshot limit.".into());
            }
        }
        Err(PodDetailsError::Api(403)) => {
            details.evidence.events = PodEventsEvidence::Denied;
            details.events_error = Some(
                "Could not list pod events. The selected credentials need permission to list events in this namespace."
                    .into(),
            );
        }
        Err(err) => details.events_error = Some(format!("Could not list pod events. {err}")),
    }
    Ok(details)
}

fn status_evidence(status: &PodStatus) -> PodStatusEvidence {
    const PHASES: &[&str] = &["Pending", "Running", "Succeeded", "Failed", "Unknown"];
    const STATUS_REASONS: &[&str] = &[
        "CrashLoopBackOff",
        "ImagePullBackOff",
        "ErrImagePull",
        "ErrImageNeverPull",
        "InvalidImageName",
        "CreateContainerConfigError",
        "CreateContainerError",
        "RunContainerError",
        "ContainerCreating",
        "PodInitializing",
        "OOMKilled",
        "Evicted",
        "DeadlineExceeded",
        "NodeLost",
        "Shutdown",
        "Preempted",
    ];
    const CONDITION_TYPES: &[&str] = &[
        "PodScheduled",
        "PodReadyToStartContainers",
        "Initialized",
        "ContainersReady",
        "Ready",
        "DisruptionTarget",
        "PodResizePending",
        "PodResizeInProgress",
    ];
    let phase = status
        .phase
        .as_deref()
        .filter(|phase| !phase.is_empty())
        .map(|phase| {
            PHASES
                .iter()
                .copied()
                .find(|code| *code == phase)
                .unwrap_or("Unknown")
        });
    let observed = pod_status(status);
    let status_reason = STATUS_REASONS
        .iter()
        .copied()
        .find(|code| *code == observed);
    let mut reported = status.conditions.iter().flatten().filter_map(|condition| {
        let kind = CONDITION_TYPES
            .iter()
            .copied()
            .find(|kind| *kind == condition.type_)?;
        let status = match condition.status.as_str() {
            "True" => Some("True"),
            "False" => Some("False"),
            "" => None,
            _ => Some("Unknown"),
        };
        Some(PodConditionEvidence {
            kind,
            status,
            last_transition_time: condition.last_transition_time.as_ref().map(|time| time.0),
        })
    });
    let conditions = reported
        .by_ref()
        .take(POD_EVIDENCE_CONDITION_LIMIT)
        .collect();
    PodStatusEvidence {
        phase,
        status_reason,
        conditions,
        conditions_truncated: reported.next().is_some(),
    }
}

async fn related_events(
    client: &Client,
    pod: &PodDetails,
) -> Result<(Vec<Event>, bool), PodDetailsError> {
    let uid = pod
        .uid
        .replace('\\', "\\\\")
        .replace(',', "\\,")
        .replace('=', "\\=");
    let field_selector = format!("involvedObject.uid={uid}");
    let mut continue_token: Option<String> = None;
    let mut resource_version: Option<Option<String>> = None;
    let mut tokens = HashSet::new();
    let mut remaining_bytes = MAX_RESPONSE_BYTES;
    let mut all_events = Vec::new();
    let mut truncated = false;

    for page_index in 0..MAX_EVENT_PAGES {
        let mut params = ListParams::default()
            .limit(MAX_EVENTS)
            .fields(&field_selector);
        if let Some(token) = &continue_token {
            params = params.continue_token(token);
        }
        let request = Request::new(Event::url_path(&(), Some(&pod.namespace)))
            .list(&params)
            .map_err(|_| PodDetailsError::InvalidResponse)?;
        let (events, bytes) =
            match fetch_with_limit::<ObjectList<Event>>(client, request, remaining_bytes).await {
                Ok(result) => result,
                Err(_) if page_index > 0 => {
                    truncated = true;
                    break;
                }
                Err(err) => return Err(err),
            };
        if events.items.len() > MAX_EVENTS as usize {
            if page_index > 0 {
                truncated = true;
                break;
            }
            return Err(PodDetailsError::ResponseTooLarge);
        }
        remaining_bytes -= bytes;

        let version = events
            .metadata
            .resource_version
            .clone()
            .filter(|version| !version.is_empty());
        if let Some(version) = &version
            && checked_version(Some(version.clone())).is_none()
        {
            if page_index > 0 {
                truncated = true;
                break;
            }
            return Err(PodDetailsError::InvalidResponse);
        }
        match &resource_version {
            None => resource_version = Some(version),
            Some(expected) if expected != &version => {
                truncated = true;
                break;
            }
            Some(_) => {}
        }

        let token = events.metadata.continue_.filter(|token| !token.is_empty());
        let has_remaining = events
            .metadata
            .remaining_item_count
            .is_some_and(|count| count > 0);
        let available = MAX_TOTAL_EVENTS.saturating_sub(all_events.len());
        if events.items.len() > available {
            all_events.extend(events.items.into_iter().take(available));
            truncated = true;
            break;
        }
        all_events.extend(events.items);

        let Some(token) = token else {
            if has_remaining {
                truncated = true;
            }
            break;
        };
        if page_index + 1 == MAX_EVENT_PAGES
            || all_events.len() >= MAX_TOTAL_EVENTS
            || remaining_bytes == 0
            || !validate_continue_token(&token, &mut tokens)
        {
            truncated = true;
            break;
        }
        continue_token = Some(token);
    }

    let mut events: Vec<_> = all_events
        .into_iter()
        .filter(|event| {
            let object = &event.involved_object;
            object.uid.as_deref() == Some(&pod.uid)
                && object.kind.as_deref() == Some("Pod")
                && object.name.as_deref() == Some(&pod.name)
                && object.namespace.as_deref() == Some(&pod.namespace)
                && event
                    .metadata
                    .namespace
                    .as_deref()
                    .is_none_or(|namespace| namespace == pod.namespace)
        })
        .collect();
    events.sort_by_cached_key(|event| Reverse(event_time(event)));
    Ok((events, truncated))
}

fn event_evidence(events: &[Event], namespace: &str, source_truncated: bool) -> PodEventsEvidence {
    const REASONS: &[&str] = &[
        "Scheduled",
        "FailedScheduling",
        "FailedBinding",
        "Pulling",
        "Pulled",
        "Failed",
        "BackOff",
        "Created",
        "Started",
        "Killing",
        "Unhealthy",
        "FailedMount",
        "FailedAttachVolume",
        "FailedCreatePodSandBox",
        "SandboxChanged",
        "Evicted",
        "Preempted",
        "FailedKillPod",
        "FailedSync",
        "NodeNotReady",
        "FailedPostStartHook",
        "FailedPreStopHook",
    ];
    let mut events: Vec<_> = events
        .iter()
        .filter_map(|event| {
            if event.metadata.namespace.as_deref() != Some(namespace)
                || event
                    .involved_object
                    .api_version
                    .as_deref()
                    .is_some_and(|version| version != "v1")
            {
                return None;
            }
            let uid = event
                .metadata
                .uid
                .as_deref()
                .filter(|uid| valid_resource_uid(uid))?;
            let reason = REASONS
                .iter()
                .copied()
                .find(|reason| Some(*reason) == event.reason.as_deref())?;
            let kind = match event.type_.as_deref() {
                Some("Normal") => Some("Normal"),
                Some("Warning") => Some("Warning"),
                _ => None,
            };
            let count = event
                .series
                .as_ref()
                .and_then(|series| series.count)
                .filter(|count| *count > 0)
                .or(event.count.filter(|count| *count > 0))
                .and_then(|count| u32::try_from(count).ok());
            Some(PodEventEvidence {
                id: event_id(uid),
                reason,
                kind,
                last_observed: event_time(event),
                count: count.map(|count| count.min(POD_EVIDENCE_EVENT_COUNT_LIMIT)),
                count_capped: count.is_some_and(|count| count > POD_EVIDENCE_EVENT_COUNT_LIMIT),
            })
        })
        .collect();
    events.sort_by(|left, right| {
        right
            .last_observed
            .cmp(&left.last_observed)
            .then_with(|| left.id.cmp(&right.id))
    });
    let mut ids = HashSet::new();
    events.retain(|event| ids.insert(event.id.clone()));
    let truncated = source_truncated || events.len() > POD_EVIDENCE_EVENT_LIMIT;
    events.truncate(POD_EVIDENCE_EVENT_LIMIT);
    PodEventsEvidence::Ready { events, truncated }
}

fn event_id(uid: &str) -> String {
    let hash = uid.bytes().fold(0xcbf29ce484222325_u64, |hash, byte| {
        (hash ^ u64::from(byte)).wrapping_mul(0x100000001b3)
    });
    format!("event-{hash:016x}")
}

async fn fetch<T: DeserializeOwned>(
    client: &Client,
    request: http::Request<Vec<u8>>,
) -> Result<T, PodDetailsError> {
    fetch_with_limit(client, request, MAX_RESPONSE_BYTES)
        .await
        .map(|(value, _)| value)
}

async fn fetch_with_limit<T: DeserializeOwned>(
    client: &Client,
    request: http::Request<Vec<u8>>,
    byte_limit: usize,
) -> Result<(T, usize), PodDetailsError> {
    tokio::time::timeout(REQUEST_TIMEOUT, async {
        let response = client
            .send(request.map(Into::into))
            .await
            .map_err(|err| match err {
                kube::Error::Auth(_) => PodDetailsError::Credentials,
                err => credential_refresh_error(&err).map_or(
                    PodDetailsError::Connection,
                    PodDetailsError::CredentialRefresh,
                ),
            })?;
        match response.status() {
            StatusCode::UNAUTHORIZED => return Err(PodDetailsError::Unauthorized),
            StatusCode::TOO_MANY_REQUESTS => return Err(PodDetailsError::RateLimited),
            status if !status.is_success() => return Err(PodDetailsError::Api(status.as_u16())),
            _ => {}
        }
        let body = Limited::new(response.into_body(), byte_limit)
            .collect()
            .await
            .map_err(|err| {
                if err.is::<LengthLimitError>() {
                    PodDetailsError::ResponseTooLarge
                } else {
                    PodDetailsError::Connection
                }
            })?
            .to_bytes();
        let len = body.len();
        serde_json::from_slice(&body)
            .map(|value| (value, len))
            .map_err(|_| PodDetailsError::InvalidResponse)
    })
    .await
    .map_err(|_| PodDetailsError::Timeout)?
}

#[cfg(test)]
pub(crate) mod tests {
    use std::{collections::VecDeque, convert::Infallible, future};

    use http::{Method, Response};
    use kube::client::Body;
    use serde_json::json;
    use tower::service_fn;

    use super::*;

    const POD_PATH: &str = "/api/v1/namespaces/team/pods/example.pod";
    const EVENTS_PATH: &str = "/api/v1/namespaces/team/events";
    pub(crate) const POD: &str = r#"{
        "apiVersion":"v1","kind":"Pod",
        "metadata":{"name":"example.pod","namespace":"team","uid":"current-uid"},
        "spec":{"containers":[{"name":"app","image":"app"}],
                "volumes":[{"name":"data","persistentVolumeClaim":{"claimName":"files"}},
                           {"name":"alias-a","persistentVolumeClaim":{"claimName":"duplicated"}},
                           {"name":"alias-b","persistentVolumeClaim":{"claimName":"duplicated"}},
                           {"name":"scratch","emptyDir":{}}],
                "initContainers":[{"name":"init","image":"init"}],"futureField":true},
        "status":{"phase":"Failed","reason":"Evicted"}
    }"#;

    pub(crate) fn fixture(responses: impl IntoIterator<Item = (StatusCode, Vec<u8>)>) -> Client {
        let mut responses: VecDeque<_> = responses.into_iter().collect();
        let mut first = true;
        Client::new(
            service_fn(move |request: http::Request<Body>| {
                assert_eq!(request.method(), Method::GET);
                if first {
                    first = false;
                    assert_eq!(request.uri().path(), POD_PATH);
                    assert_eq!(request.uri().query(), None);
                } else {
                    assert_eq!(request.uri().path(), EVENTS_PATH);
                    let query = request.uri().query().unwrap();
                    assert!(query.split('&').any(|part| part == "limit=100"));
                    assert!(
                        query
                            .split('&')
                            .any(|part| part == "fieldSelector=involvedObject.uid%3Dcurrent-uid")
                    );
                }
                let (status, body) = responses.pop_front().expect("unexpected request");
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

    pub(crate) fn event(uid: &str, namespace: &str, reason: &str, time: &str) -> Value {
        json!({
            "metadata": {"namespace": "team"},
            "involvedObject": {"uid": uid, "namespace": namespace, "name": "example.pod", "kind": "Pod"},
            "type": "Warning", "reason": reason, "message": "fixture message", "lastTimestamp": time,
        })
    }

    #[tokio::test]
    async fn returns_the_manifest_and_only_events_for_the_current_pod() {
        let newest = "2026-11-30T09:02:00Z";
        let oldest = "2026-11-30T09:01:00Z";
        let list = json!({"items": [
            event("current-uid", "team", "Earlier", oldest),
            event("replaced-uid", "team", "Stale", newest),
            event("current-uid", "other", "Wrong namespace", newest),
            event("current-uid", "team", "Evicted", newest),
        ]});
        let client = fixture([
            (StatusCode::OK, POD.as_bytes().to_vec()),
            (StatusCode::OK, serde_json::to_vec(&list).unwrap()),
        ]);
        let details = describe(&client, "team", "example.pod").await.unwrap();
        assert_eq!(details.name, "example.pod");
        assert_eq!(details.namespace, "team");
        assert_eq!(details.uid, "current-uid");
        assert_eq!(details.status, "Evicted");
        assert_eq!(details.containers, ["app", "init"]);
        assert_eq!(details.persistent_volume_claims, ["files"]);
        assert!(details.yaml.contains("kind: Pod"));
        assert!(details.yaml.contains("futureField: true"));
        assert!(details.events_error.is_none());
        assert_eq!(details.events.len(), 2);
        assert_eq!(details.events[0].reason, "Evicted");
        assert_eq!(details.events[0].kind, "Warning");
        assert_eq!(details.events[0].message, "fixture message");
        assert_eq!(details.events[0].time, newest);
        assert_eq!(details.events[1].reason, "Earlier");
    }

    #[tokio::test]
    async fn evidence_is_a_bounded_projection_of_verified_pod_status() {
        let mut pod: Value = serde_json::from_str(POD).unwrap();
        pod["metadata"]["annotations"] = json!({"test/sensitive":"fixture-secret"});
        let mut conditions = vec![
            json!({
                "type":"Ready", "status":"False", "message":"fixture-secret",
                "reason":"fixture-secret", "lastTransitionTime":"2026-11-30T10:00:00Z"
            });
            POD_EVIDENCE_CONDITION_LIMIT + 1
        ];
        conditions.insert(
            0,
            json!({"type":"fixture-secret","status":"fixture-secret"}),
        );
        pod["status"]["message"] = json!("fixture-secret");
        pod["status"]["conditions"] = json!(conditions);
        let client = fixture([
            (StatusCode::OK, serde_json::to_vec(&pod).unwrap()),
            (StatusCode::OK, br#"{"items":[]}"#.to_vec()),
        ]);
        let evidence = describe(&client, "team", "example.pod")
            .await
            .unwrap()
            .evidence
            .status;
        assert_eq!(evidence.phase, Some("Failed"));
        assert_eq!(evidence.status_reason, Some("Evicted"));
        assert_eq!(evidence.conditions.len(), POD_EVIDENCE_CONDITION_LIMIT);
        assert_eq!(evidence.conditions[0].kind, "Ready");
        assert_eq!(evidence.conditions[0].status, Some("False"));
        assert_eq!(
            evidence.conditions[0].last_transition_time,
            Some("2026-11-30T10:00:00Z".parse().unwrap())
        );
        assert!(evidence.conditions_truncated);
        assert!(!format!("{evidence:?}").contains("fixture-secret"));

        let status = serde_json::from_value::<PodStatus>(json!({
            "reason":"fixture-secret", "conditions":[{"type":"Ready","status":"fixture-secret"}]
        }))
        .unwrap();
        let evidence = status_evidence(&status);
        assert_eq!(evidence.phase, None);
        assert_eq!(evidence.status_reason, None);
        assert_eq!(evidence.conditions[0].status, Some("Unknown"));
        assert!(!evidence.conditions_truncated);
    }

    #[tokio::test]
    async fn owner_and_events_use_only_verified_identity_and_curated_bounded_fields() {
        let mut pod: Value = serde_json::from_str(POD).unwrap();
        let owner = json!({"apiVersion":"apps/v1","kind":"ReplicaSet",
            "name":"web-rs","uid":"fixture-private-owner-uid","controller":true});
        pod["metadata"]["ownerReferences"] = json!([owner.clone()]);
        let make_event = |id: &str, pod_uid: &str, reason: &str, time: &str| {
            let mut event = event(pod_uid, "team", reason, time);
            event["metadata"]["uid"] = json!(id);
            event["message"] = json!("fixture-free-form-message");
            event
        };
        let oldest = "2026-11-30T09:00:00Z";
        let latest = "2026-11-30T09:15:00Z";
        let mut recent = make_event(
            "fixture-private-event-uid",
            "current-uid",
            "BackOff",
            oldest,
        );
        recent["count"] = json!(4);
        recent["series"] = json!({"count":20000,"lastObservedTime":latest});
        let mut events: Vec<_> = (1..=POD_EVIDENCE_EVENT_LIMIT)
            .map(|index| make_event(&format!("old-{index}"), "current-uid", "Started", oldest))
            .collect();
        events.push(recent);
        events.push(make_event("old-pod", "replaced", "BackOff", latest));
        let mut wrong_scope = make_event("wrong-scope", "current-uid", "BackOff", latest);
        wrong_scope["metadata"]["namespace"] = json!("other");
        events.push(wrong_scope);
        let mut wrong_name = make_event("wrong-name", "current-uid", "BackOff", latest);
        wrong_name["involvedObject"]["name"] = json!("other");
        events.push(wrong_name);
        events.push(make_event(
            "unrecognized",
            "current-uid",
            "fixture-private-reason",
            latest,
        ));
        events.push(event("current-uid", "team", "BackOff", latest));
        let read = |pod: &Value, events: Vec<Value>| {
            fixture([
                (StatusCode::OK, serde_json::to_vec(pod).unwrap()),
                (
                    StatusCode::OK,
                    serde_json::to_vec(&json!({"items":events})).unwrap(),
                ),
            ])
        };
        let client = read(&pod, events.clone());
        let details = describe(&client, "team", "example.pod").await.unwrap();
        assert_eq!(
            details.evidence.owner,
            PodOwnerEvidence::Controller {
                kind: "ReplicaSet",
                name: "web-rs".into()
            }
        );
        let report = format!("{:?}", details.evidence);
        for excluded in [
            "fixture-free-form-message",
            "fixture-private-event-uid",
            "fixture-private-owner-uid",
            "fixture-private-reason",
        ] {
            assert!(!report.contains(excluded));
        }
        assert!(
            details
                .events
                .iter()
                .any(|event| event.message == "fixture-free-form-message")
        );
        let PodEventsEvidence::Ready {
            events: projected,
            truncated,
        } = details.evidence.events
        else {
            panic!("expected event evidence");
        };
        assert!(truncated);
        assert_eq!(projected.len(), POD_EVIDENCE_EVENT_LIMIT);
        assert_eq!(projected[0].id, event_id("fixture-private-event-uid"));
        assert_eq!(projected[0].last_observed, Some(latest.parse().unwrap()));
        assert_eq!(projected[0].reason, "BackOff");
        assert_eq!(projected[0].count, Some(POD_EVIDENCE_EVENT_COUNT_LIMIT));
        assert!(projected[0].count_capped);
        assert!(projected[1..].iter().all(|event| event.reason == "Started"));
        assert!(
            projected[1..]
                .windows(2)
                .all(|pair| pair[0].id < pair[1].id)
        );

        events.reverse();
        let client = read(&pod, events);
        assert_eq!(
            describe(&client, "team", "example.pod")
                .await
                .unwrap()
                .evidence
                .events,
            PodEventsEvidence::Ready {
                events: projected,
                truncated: true
            }
        );
        let mut invalid = owner.clone();
        invalid["apiVersion"] = json!("other/v1");
        let mut invalid_uid = owner.clone();
        invalid_uid["uid"] = json!("");
        for owners in [
            json!([invalid]),
            json!([invalid_uid]),
            json!([owner.clone(), owner]),
        ] {
            pod["metadata"]["ownerReferences"] = owners;
            let client = read(&pod, Vec::new());
            let evidence = describe(&client, "team", "example.pod")
                .await
                .unwrap()
                .evidence;
            assert_eq!(evidence.owner, PodOwnerEvidence::Unavailable);
            assert_eq!(
                evidence.events,
                PodEventsEvidence::Ready {
                    events: Vec::new(),
                    truncated: false
                }
            );
        }
    }

    #[tokio::test]
    async fn keeps_pod_details_when_events_are_forbidden_or_truncated() {
        let list = json!({"metadata": {"remainingItemCount": 1}, "items": [
            event("current-uid", "team", "Evicted", "2026-11-30T09:02:00Z"),
        ]});
        for (status, body, count, message) in [
            (
                StatusCode::FORBIDDEN,
                b"synthetic-secret".to_vec(),
                0,
                "permission to list events",
            ),
            (
                StatusCode::OK,
                serde_json::to_vec(&list).unwrap(),
                1,
                "snapshot limit",
            ),
        ] {
            let client = fixture([(StatusCode::OK, POD.as_bytes().to_vec()), (status, body)]);
            let details = describe(&client, "team", "example.pod").await.unwrap();
            assert!(!details.yaml.is_empty());
            assert_eq!(details.events.len(), count);
            if status == StatusCode::FORBIDDEN {
                assert_eq!(details.evidence.events, PodEventsEvidence::Denied);
            } else {
                assert!(matches!(
                    details.evidence.events,
                    PodEventsEvidence::Ready {
                        truncated: true,
                        ..
                    }
                ));
            }

            let error = details.events_error.unwrap();
            assert!(error.contains(message));
            assert!(!error.contains("synthetic-secret"));
        }

        let page1 = json!({
            "metadata": {"resourceVersion": "5", "continue": "page-2"},
            "items": [event("current-uid", "team", "Pulled", "2026-11-30T09:01:00Z")]
        });
        let page2 = json!({
            "metadata": {"resourceVersion": "5"},
            "items": [event("current-uid", "team", "Started", "2026-11-30T09:02:00Z")]
        });
        let client = fixture([
            (StatusCode::OK, POD.as_bytes().to_vec()),
            (StatusCode::OK, serde_json::to_vec(&page1).unwrap()),
            (StatusCode::OK, serde_json::to_vec(&page2).unwrap()),
        ]);
        let details = describe(&client, "team", "example.pod").await.unwrap();
        assert_eq!(
            details
                .events
                .iter()
                .map(|event| event.reason.as_str())
                .collect::<Vec<_>>(),
            ["Started", "Pulled"]
        );
        assert!(details.events_error.is_none());
        assert!(matches!(
            details.evidence.events,
            PodEventsEvidence::Ready {
                truncated: false,
                ..
            }
        ));
    }

    #[tokio::test]
    async fn rejects_mismatched_pods_and_oversized_responses_before_listing_events() {
        for body in [
            POD.replace("example.pod", "another-pod"),
            POD.replace("team", "another-namespace"),
            POD.replace("current-uid", ""),
        ] {
            let client = fixture([(StatusCode::OK, body.into_bytes())]);
            assert!(matches!(
                describe(&client, "team", "example.pod").await,
                Err(PodDetailsError::InvalidResponse)
            ));
        }
        let client = fixture([(StatusCode::OK, vec![b' '; MAX_RESPONSE_BYTES + 1])]);
        assert!(matches!(
            describe(&client, "team", "example.pod").await,
            Err(PodDetailsError::ResponseTooLarge)
        ));
    }

    #[tokio::test(start_paused = true)]
    async fn times_out_a_stalled_event_request_and_keeps_the_pod() {
        let client = Client::new(
            service_fn(|request: http::Request<Body>| async move {
                if request.uri().path() == EVENTS_PATH {
                    future::pending().await
                } else {
                    assert_eq!(request.uri().path(), POD_PATH);
                    Ok::<_, Infallible>(Response::new(Body::from(POD.as_bytes().to_vec())))
                }
            }),
            "team",
        );
        let details = describe(&client, "team", "example.pod").await.unwrap();
        assert_eq!(details.uid, "current-uid");
        assert!(details.events_error.unwrap().contains("timed out"));
    }
}
