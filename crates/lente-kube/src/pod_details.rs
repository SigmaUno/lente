use std::{fmt, time::Duration};

use http::StatusCode;
use http_body_util::{BodyExt, LengthLimitError, Limited};
use k8s_openapi::{
    api::core::v1::{Event, Pod},
    serde::{Deserialize, de::DeserializeOwned},
};
use kube::{
    Client, Config,
    api::{GetParams, ListParams, ObjectList, Request, Resource},
};
use serde_json::Value;
use thiserror::Error;

use crate::{kubeconfig::has_credential_command, pods::pod_status};

const REQUEST_TIMEOUT: Duration = Duration::from_secs(5);
const MAX_RESPONSE_BYTES: usize = 2 * 1024 * 1024;
const MAX_MANIFEST_BYTES: usize = 4 * 1024 * 1024;
const MAX_EVENTS: u32 = 100;

#[derive(Clone)]
pub struct PodDetails {
    pub name: String,
    pub namespace: String,
    pub uid: String,
    pub status: String,
    pub yaml: String,
    pub containers: Vec<String>,
    pub events: Vec<PodEvent>,
    pub events_error: Option<String>,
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
    let namespace = config.default_namespace.clone();
    if !dns_label(&namespace) || namespace.len() > 63 {
        return Err(PodDetailsError::InvalidNamespace);
    }
    if pod.len() > 253 || !pod.split('.').all(dns_label) {
        return Err(PodDetailsError::InvalidName);
    }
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
    describe(&client, &namespace, pod).await
}

fn dns_label(value: &str) -> bool {
    !value.is_empty()
        && !value.starts_with('-')
        && !value.ends_with('-')
        && value
            .bytes()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == b'-')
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
    let mut yaml = ManifestBuffer(String::new());
    serde_saphyr::to_fmt_writer(&mut yaml, &manifest).map_err(|_| PodDetailsError::Manifest)?;

    let status = pod.status.unwrap_or_default();
    let mut details = PodDetails {
        name: name.into(),
        namespace: namespace.into(),
        uid,
        status: pod_status(&status).into(),
        yaml: yaml.0,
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
            details.events = events;
            if truncated {
                details.events_error = Some("Only the first page of pod events is shown.".into());
            }
        }
        Err(PodDetailsError::Api(403)) => {
            details.events_error = Some(
                "Could not list pod events. The selected credentials need permission to list events in this namespace."
                    .into(),
            );
        }
        Err(err) => details.events_error = Some(format!("Could not list pod events. {err}")),
    }
    Ok(details)
}

struct ManifestBuffer(String);

impl fmt::Write for ManifestBuffer {
    fn write_str(&mut self, text: &str) -> fmt::Result {
        if text.len() > MAX_MANIFEST_BYTES - self.0.len() {
            return Err(fmt::Error);
        }
        self.0.push_str(text);
        Ok(())
    }
}

async fn related_events(
    client: &Client,
    pod: &PodDetails,
) -> Result<(Vec<PodEvent>, bool), PodDetailsError> {
    let uid = pod
        .uid
        .replace('\\', "\\\\")
        .replace(',', "\\,")
        .replace('=', "\\=");
    let request = Request::new(Event::url_path(&(), Some(&pod.namespace)))
        .list(
            &ListParams::default()
                .limit(MAX_EVENTS)
                .fields(&format!("involvedObject.uid={uid}")),
        )
        .map_err(|_| PodDetailsError::InvalidResponse)?;
    let events: ObjectList<Event> = fetch(client, request).await?;
    if events.items.len() > MAX_EVENTS as usize {
        return Err(PodDetailsError::ResponseTooLarge);
    }
    // simplify: Report one page; use bounded pagination to show additional events.
    let truncated = events
        .metadata
        .continue_
        .is_some_and(|token| !token.is_empty());
    let mut events: Vec<_> = events
        .items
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
        .map(|event| {
            let time = event
                .series
                .and_then(|series| series.last_observed_time.map(|time| time.0))
                .or(event.last_timestamp.map(|time| time.0))
                .or(event.event_time.map(|time| time.0))
                .or(event.first_timestamp.map(|time| time.0))
                .or(event.metadata.creation_timestamp.map(|time| time.0));
            (
                time,
                PodEvent {
                    reason: event.reason.unwrap_or_default(),
                    message: event.message.unwrap_or_default(),
                    kind: event.type_.unwrap_or_default(),
                    time: time.map(|time| time.to_string()).unwrap_or_default(),
                },
            )
        })
        .collect();
    events.sort_by_key(|(time, _)| std::cmp::Reverse(*time));
    Ok((
        events.into_iter().map(|(_, event)| event).collect(),
        truncated,
    ))
}

async fn fetch<T: DeserializeOwned>(
    client: &Client,
    request: http::Request<Vec<u8>>,
) -> Result<T, PodDetailsError> {
    tokio::time::timeout(REQUEST_TIMEOUT, async {
        let response = client
            .send(request.map(Into::into))
            .await
            .map_err(|err| match err {
                kube::Error::Auth(_) => PodDetailsError::Credentials,
                _ => PodDetailsError::Connection,
            })?;
        match response.status() {
            StatusCode::UNAUTHORIZED => return Err(PodDetailsError::Unauthorized),
            StatusCode::TOO_MANY_REQUESTS => return Err(PodDetailsError::RateLimited),
            status if !status.is_success() => return Err(PodDetailsError::Api(status.as_u16())),
            _ => {}
        }
        let body = Limited::new(response.into_body(), MAX_RESPONSE_BYTES)
            .collect()
            .await
            .map_err(|err| {
                if err.is::<LengthLimitError>() {
                    PodDetailsError::ResponseTooLarge
                } else {
                    PodDetailsError::Connection
                }
            })?;
        serde_json::from_slice(&body.to_bytes()).map_err(|_| PodDetailsError::InvalidResponse)
    })
    .await
    .map_err(|_| PodDetailsError::Timeout)?
}

#[cfg(test)]
mod tests {
    use std::{collections::VecDeque, convert::Infallible, future};

    use http::{Method, Response};
    use kube::client::Body;
    use serde_json::json;
    use tower::service_fn;

    use super::*;

    const POD_PATH: &str = "/api/v1/namespaces/team/pods/example.pod";
    const EVENTS_PATH: &str = "/api/v1/namespaces/team/events";
    const POD: &str = r#"{
        "apiVersion":"v1","kind":"Pod",
        "metadata":{"name":"example.pod","namespace":"team","uid":"current-uid"},
        "spec":{"containers":[{"name":"app","image":"app"}],
                "initContainers":[{"name":"init","image":"init"}],"futureField":true},
        "status":{"phase":"Failed","reason":"Evicted"}
    }"#;

    fn fixture(responses: impl IntoIterator<Item = (StatusCode, Vec<u8>)>) -> Client {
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

    fn event(uid: &str, namespace: &str, reason: &str, time: &str) -> Value {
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
    async fn keeps_pod_details_when_events_are_forbidden_or_truncated() {
        let list = json!({"metadata": {"continue": "opaque"}, "items": [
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
                "first page",
            ),
        ] {
            let client = fixture([(StatusCode::OK, POD.as_bytes().to_vec()), (status, body)]);
            let details = describe(&client, "team", "example.pod").await.unwrap();
            assert!(!details.yaml.is_empty());
            assert_eq!(details.events.len(), count);
            let error = details.events_error.unwrap();
            assert!(error.contains(message));
            assert!(!error.contains("synthetic-secret"));
        }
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
